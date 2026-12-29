//! Managed Google Colab CLI runtime lifecycle: authentication & usage checks,
//! isolated session provisioning, remote inference server bootstrapping
//! (`llama-server`, `vLLM`, `SGLang`, `vLLM-TPU`, `SGLang-JAX`, `Ollama`),
//! authenticated loopback bridge management (OpenSSH `-L` tunnel with automatic
//! Jupyter kernel proxy fallback), health probing, cross-process locking, and
//! measured throughput benchmarking.
use super::{
    accelerators::{
        default_preset_for_accelerator, default_t4_gguf_spec, merge_colab_presets,
        preset_from_hf_safetensors, rank_models_for_colab, ColabAccelerator, ColabAuthMode,
        ColabBridgeKind, ColabPresetModel, ColabServingEngine,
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
use sha2::{Digest, Sha256};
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
        Arc, OnceLock, RwLock,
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

fn tpu_assign_req_timeout_secs(
    accel: ColabAccelerator,
    in_cooldown: bool,
    is_primary_target: bool,
) -> u64 {
    if is_primary_target {
        if in_cooldown {
            90
        } else {
            match accel {
                ColabAccelerator::TpuV6e1 => 150,
                ColabAccelerator::TpuV5e1 => 150,
                _ => 150,
            }
        }
    } else if in_cooldown {
        35
    } else {
        55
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

const SSH_BLACKLIST_TTL_SECS: u64 = 60 * 60;
static SSH_FAILED_ENDPOINTS: OnceLock<std::sync::Mutex<HashMap<String, u64>>> = OnceLock::new();

fn ssh_blacklist_path() -> Option<PathBuf> {
    super::state_dir().map(|d| d.join("ssh-blacklist.json"))
}

fn load_ssh_blacklist_map() -> HashMap<String, u64> {
    ssh_blacklist_path()
        .and_then(|p| read_private_file_capped(&p, 64 * 1024, false).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn is_ssh_blacklisted_for_endpoint(endpoint_id: Option<&str>) -> bool {
    let Some(ep) = endpoint_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let now = now_unix();
    let lock = SSH_FAILED_ENDPOINTS.get_or_init(|| std::sync::Mutex::new(load_ssh_blacklist_map()));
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
    let lock = SSH_FAILED_ENDPOINTS.get_or_init(|| std::sync::Mutex::new(load_ssh_blacklist_map()));
    let snapshot = {
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, ts| now.saturating_sub(*ts) < SSH_BLACKLIST_TTL_SECS);
        map.insert(ep.to_owned(), now);
        map.clone()
    };
    if let Some(path) = ssh_blacklist_path() {
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let _ = write_file_atomic_private(&path, &bytes);
        }
    }
}

fn dispatch_remote_prefetch_blocking(
    url: String,
    api_key: String,
    body: String,
) -> Result<(), String> {
    let run = move || -> Result<(), String> {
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
                let mut req = client
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(body);
                if !api_key.is_empty() {
                    req = req.bearer_auth(&api_key);
                }
                let _ = req.send().await;
            }
        });
        Ok(())
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::Builder::new()
            .name("colab-prefetch".into())
            .spawn(run)
            .map_err(|e| format!("Failed spawning Colab prefetch thread: {e}"))?
            .join()
            .map_err(|_| "Colab prefetch thread panicked".to_owned())?
    } else {
        run()
    }
}

/// Best-effort remote model weight prefetch notification over the live loopback bridge.
/// Returns `Ok(())` when acknowledged or silently skips if the remote listener doesn't expose `/_ap/prefetch`.
/// Safe to call from both synchronous threads and inside an active Tokio runtime.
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
    let body = serde_json::json!({
        "model_id": model_id,
        "hf_repo": hf_repo,
        "hf_file": hf_file,
    });
    dispatch_remote_prefetch_blocking(url, api_key, body.to_string())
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
    pub bootstrap_stage: Option<String>,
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
    pub requested_model_id: Option<String>,
    #[serde(default)]
    pub fallback_note: Option<String>,
    #[serde(default)]
    pub prefix_caching: Option<bool>,
    #[serde(default)]
    pub kv_cache_dtype: Option<String>,
    #[serde(default)]
    pub proxy_script_sha256: Option<String>,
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
    #[serde(default)]
    pub busy_but_alive: bool,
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
    #[serde(default)]
    pub allow_low_tier_fallback: bool,
    #[serde(default)]
    pub allow_fallback_model_reselect: bool,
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
    if port == 0 {
        return Err("Colab loopback endpoint port must be between 1 and 65535.".into());
    }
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

fn save_pending_provision_to(path: &Path, record: &PendingProvisionRecord) {
    if let Ok(bytes) = serde_json::to_vec_pretty(record) {
        let _ = write_file_atomic_private(path, &bytes);
    }
}

fn save_pending_provision(record: &PendingProvisionRecord) {
    let Some(path) = pending_provision_path() else {
        return;
    };
    save_pending_provision_to(&path, record);
}

fn load_pending_provision_from(path: &Path) -> Option<PendingProvisionRecord> {
    let bytes = read_private_file_capped(path, 64 * 1024, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn load_pending_provision() -> Option<PendingProvisionRecord> {
    let path = pending_provision_path()?;
    load_pending_provision_from(&path)
}

fn remove_pending_provision_at(path: &Path) {
    let _ = fs::remove_file(path);
}

fn remove_pending_provision() {
    if let Some(path) = pending_provision_path() {
        remove_pending_provision_at(&path);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopIfOwnedTarget {
    None,
    ManagedState { stop_remote_vm: bool },
    PendingProvision,
}

fn decide_stop_if_owned_target(
    state: Option<&ManagedColabState>,
    pending: Option<&PendingProvisionRecord>,
    pid: u32,
) -> StopIfOwnedTarget {
    if let Some(st) = state {
        if can_own_state(st.owner_pid, pid) {
            return StopIfOwnedTarget::ManagedState {
                stop_remote_vm: st.auto_stop_on_exit,
            };
        }
        return StopIfOwnedTarget::None;
    }
    if let Some(p) = pending {
        if can_own_state(p.owner_pid, pid) {
            return StopIfOwnedTarget::PendingProvision;
        }
    }
    StopIfOwnedTarget::None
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
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(format!(
                "Colab CLI state directory {} is not owned by the current user.",
                dir.display()
            ));
        }
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(dir)
            .map_err(|e| format!("Failed opening colab-cli state dir without following symlinks: {e}"))?;
        dir_file
            .set_permissions(fs::Permissions::from_mode(0o700))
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
            if let Ok(target_meta) = fs::symlink_metadata(path) {
                if crate::platform::is_reparse_or_symlink(&target_meta) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!(
                        "Refusing to overwrite symlinked state file {}",
                        path.display()
                    ));
                }
            }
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

const LIVE_COLAB_STATE_CACHE_TTL: Duration = Duration::from_millis(1500);

#[derive(Clone)]
struct LiveColabStateCacheEntry {
    path: PathBuf,
    checked_at: Instant,
    state: Option<ManagedColabState>,
}

static LIVE_COLAB_STATE_CACHE: OnceLock<RwLock<Option<LiveColabStateCacheEntry>>> = OnceLock::new();

fn invalidate_live_colab_state_cache() {
    if let Some(lock) = LIVE_COLAB_STATE_CACHE.get() {
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

fn save_colab_state(state: &ManagedColabState) -> Result<(), String> {
    let path = session_state_path().ok_or("Could not resolve colab-cli state directory.")?;
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    let res = write_file_atomic_private(&path, &bytes);
    invalidate_live_colab_state_cache();
    res
}

fn remove_colab_state() {
    if let Some(path) = session_state_path() {
        let _ = fs::remove_file(path);
    }
    invalidate_live_colab_state_cache();
}

pub fn load_colab_state() -> Option<ManagedColabState> {
    let path = session_state_path()?;
    let bytes = read_private_file_capped(&path, 256 * 1024, false).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[derive(Clone, Debug, Default)]
struct LiveUsageSnapshot {
    balance_cu: Option<f64>,
    rate_hourly: Option<f64>,
    active_assignments: Option<u32>,
    updated_unix: u64,
}

static LIVE_USAGE_SNAPSHOT: OnceLock<RwLock<LiveUsageSnapshot>> = OnceLock::new();

/// Record a freshly probed Colab Compute Unit balance / hourly burn rate in
/// process memory and best-effort persist it into `session.json` when a live
/// managed session exists, so per-call receipts and Settings never stay frozen
/// on an hours-old boot snapshot.
pub fn record_live_usage_snapshot(
    balance_cu: Option<f64>,
    rate_hourly: Option<f64>,
    active_assignments: Option<u32>,
) {
    let clean_balance = balance_cu.filter(|b| b.is_finite() && *b >= 0.0);
    let clean_rate = rate_hourly.filter(|r| r.is_finite() && *r > 0.0);
    if clean_balance.is_none() && clean_rate.is_none() && active_assignments.is_none() {
        return;
    }
    let now = now_unix();
    {
        let lock = LIVE_USAGE_SNAPSHOT.get_or_init(|| RwLock::new(LiveUsageSnapshot::default()));
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        if let Some(bal) = clean_balance {
            guard.balance_cu = Some(bal);
        }
        if let Some(rate) = clean_rate {
            if active_assignments.is_none_or(|n| n <= 1) {
                guard.rate_hourly = Some(rate);
            }
        }
        if let Some(active) = active_assignments {
            guard.active_assignments = Some(active);
        }
        guard.updated_unix = now;
    }

    if let Some(_lock) = CrossProcessLock::try_acquire() {
        if let Some(mut live) = load_live_colab_state() {
            let mut dirty = false;
            if let Some(bal) = clean_balance {
                if live
                    .cu_balance_snapshot
                    .is_none_or(|prev| (prev - bal).abs() > 1e-6)
                {
                    live.cu_balance_snapshot = Some(bal);
                    dirty = true;
                }
            }
            if active_assignments.is_none_or(|n| n <= 1) {
                if let Some(rate) = clean_rate {
                    if !live.cu_rate_is_live
                        || live
                            .cu_rate_hourly
                            .is_none_or(|prev| (prev - rate).abs() > 1e-6)
                    {
                        live.cu_rate_hourly = Some(rate);
                        live.cu_rate_is_live = true;
                        dirty = true;
                    }
                }
            }
            if dirty {
                let _ = save_colab_state(&live);
            }
        }
    }
}

fn current_live_usage_snapshot() -> LiveUsageSnapshot {
    LIVE_USAGE_SNAPSHOT
        .get()
        .map(|lock| lock.read().unwrap_or_else(|e| e.into_inner()).clone())
        .unwrap_or_default()
}

fn compiled_kernel_proxy_sha256() -> String {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST
        .get_or_init(|| {
            let mut hasher = Sha256::new();
            hasher.update(remote_server::KERNEL_PROXY_PY.as_bytes());
            hex::encode(hasher.finalize())
        })
        .clone()
}

fn ensure_kernel_proxy_script(state_dir: &Path) -> Result<PathBuf, String> {
    let target = state_dir.join("kernel_proxy.py");
    if let Ok(meta) = fs::symlink_metadata(&target) {
        let is_safe_file = !crate::platform::is_reparse_or_symlink(&meta) && meta.is_file();
        #[cfg(unix)]
        let perms_ok = {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o777) == 0o700
        };
        #[cfg(not(unix))]
        let perms_ok = true;
        if is_safe_file && perms_ok && meta.len() == remote_server::KERNEL_PROXY_PY.len() as u64 {
            if let Ok(bytes) = fs::read(&target) {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                if hex::encode(hasher.finalize())
                    .eq_ignore_ascii_case(&compiled_kernel_proxy_sha256())
                {
                    return Ok(target);
                }
            }
        }
    }
    remote_server::write_kernel_proxy_script(state_dir)
}

fn kernel_proxy_script_matches_compiled(state: &ManagedColabState) -> bool {
    if state.bridge_kind != ColabBridgeKind::KernelProxy {
        return true;
    }
    let expected = compiled_kernel_proxy_sha256();
    let Some(recorded) = state
        .proxy_script_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if !recorded.eq_ignore_ascii_case(&expected) {
        return false;
    }
    let Some(state_dir) = super::state_dir() else {
        return true;
    };
    let on_disk = state_dir.join("kernel_proxy.py");
    let Ok(bytes) = fs::read(&on_disk) else {
        return false;
    };
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hex::encode(hasher.finalize()).eq_ignore_ascii_case(&expected)
}

fn colab_sessions_file_lacks_session(
    config_path: &Path,
    session_name: &str,
    endpoint_id: Option<&str>,
) -> bool {
    if !config_path.is_file() {
        return false;
    }
    let Ok(bytes) = read_private_file_capped(config_path, 512 * 1024, false) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    let Some(root) = val.as_object() else {
        return false;
    };
    let entries = root
        .get("sessions")
        .and_then(Value::as_object)
        .unwrap_or(root);
    let target_name = session_name.trim();
    let target_ep = endpoint_id.map(str::trim).filter(|s| !s.is_empty());
    for (key, entry) in entries {
        if !target_name.is_empty() && key.trim() == target_name {
            return false;
        }
        if let Some(obj) = entry.as_object() {
            if !target_name.is_empty()
                && obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    == Some(target_name)
            {
                return false;
            }
            if let Some(ep) = target_ep {
                if obj
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    == Some(ep)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn load_live_colab_state_uncached(path: &Path) -> Option<ManagedColabState> {
    if !path.exists() {
        return None;
    }
    let state = load_colab_state()?;
    if !bridge_process_alive(state.bridge_pid, state.bridge_kind) {
        return None;
    }
    if !is_prior_state_potentially_live(&state) {
        return None;
    }
    let config_path = if !state.colab_config_path.trim().is_empty() {
        Some(PathBuf::from(state.colab_config_path.trim()))
    } else {
        super::sessions_config_path()
    };
    if let Some(cfg_path) = config_path {
        if !state.colab_session_name.trim().is_empty()
            && colab_sessions_file_lacks_session(
                &cfg_path,
                &state.colab_session_name,
                state.colab_endpoint_id.as_deref(),
            )
        {
            return None;
        }
    }
    Some(state)
}

/// Read-only liveness check for managed Colab state (never mutates/unlinks files without lock).
/// Cached briefly (1.5s TTL, invalidated on `save_colab_state`/`remove_colab_state`) to avoid
/// repeated disk and `/proc` probes across every LLM turn.
pub fn load_live_colab_state() -> Option<ManagedColabState> {
    let path = session_state_path()?;
    let lock = LIVE_COLAB_STATE_CACHE.get_or_init(|| RwLock::new(None));
    {
        let guard = lock.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.as_ref() {
            if entry.path == path && entry.checked_at.elapsed() < LIVE_COLAB_STATE_CACHE_TTL {
                return entry.state.clone();
            }
        }
    }
    let fresh = load_live_colab_state_uncached(&path);
    {
        let mut guard = lock.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(LiveColabStateCacheEntry {
            path,
            checked_at: Instant::now(),
            state: fresh.clone(),
        });
    }
    fresh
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
/// `AttemptReceipt.colab_runtime` from an already-loaded live managed state.
pub fn receipt_metadata_from_state(
    state: &ManagedColabState,
    endpoint_url: Option<&str>,
) -> Option<Value> {
    let target = endpoint_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| default_endpoint_base(DEFAULT_COLAB_CLI_PORT));
    if !endpoint_matches_managed(state, &target) {
        return None;
    }
    let memory_gb = state
        .remote_vram_gb
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| state.accelerator.accelerator_memory_gb(state.high_mem));
    let system_ram_gb = state.accelerator.system_ram_gb(state.high_mem);
    let live_usage = current_live_usage_snapshot();
    let live_usage_single = live_usage.active_assignments.is_none_or(|n| n <= 1);
    let live_snap_rate = live_usage.rate_hourly.filter(|r| {
        live_usage_single
            && live_usage.updated_unix >= state.started_unix
            && r.is_finite()
            && *r > 0.0
    });
    let cu_rate_is_live = live_snap_rate.is_some()
        || (state.cu_rate_is_live
            && state
                .cu_rate_hourly
                .is_some_and(|r| r.is_finite() && r > 0.0));
    let cu_rate_per_hour = live_snap_rate
        .or_else(|| {
            state
                .cu_rate_hourly
                .filter(|r| r.is_finite() && *r > 0.0)
        })
        .unwrap_or_else(|| state.accelerator.ref_cu_per_hour(state.high_mem));
    let cu_balance_snapshot = live_usage
        .balance_cu
        .filter(|b| {
            b.is_finite()
                && *b >= 0.0
                && (state.cu_balance_snapshot.is_none()
                    || live_usage.updated_unix >= state.started_unix)
        })
        .or(state.cu_balance_snapshot);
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
        "cu_balance_snapshot": cu_balance_snapshot,
        "gpu_name": state.remote_gpu_name,
        "requested_accelerator": state.requested_accelerator.map(|a| a.colab_name()),
        "requested_model_id": state.requested_model_id,
        "fallback_note": state.fallback_note,
        "prefix_caching": state.prefix_caching,
        "kv_cache_dtype": state.kv_cache_dtype,
        "started_unix": state.started_unix,
        "uptime_secs": uptime_secs,
    }))
}

/// Builds compact, secret-free Google Colab runtime metadata JSON for
/// `AttemptReceipt.colab_runtime` when a live managed Colab bridge matches `endpoint_url`.
pub fn live_receipt_metadata(endpoint_url: Option<&str>) -> Option<Value> {
    let state = load_live_colab_state()?;
    receipt_metadata_from_state(&state, endpoint_url)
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
            let has_local_fwd = args
                .iter()
                .any(|a| a == "-L" || a.starts_with("-L127.0.0.1:"));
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

#[cfg(target_os = "linux")]
fn linux_proc_status_matches_uid_and_alive(status: &str, expected_euid: libc::uid_t) -> bool {
    let mut uid_ok = false;
    let mut state_alive = true;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut fields = rest.split_whitespace();
            let real_uid = fields.next().and_then(|s| s.parse::<libc::uid_t>().ok());
            let eff_uid = fields.next().and_then(|s| s.parse::<libc::uid_t>().ok());
            uid_ok = real_uid == Some(expected_euid) && eff_uid == Some(expected_euid);
        } else if let Some(rest) = line.strip_prefix("State:") {
            if let Some(ch) = rest.trim_start().chars().next() {
                if matches!(ch, 'Z' | 'X' | 'x') {
                    state_alive = false;
                }
            }
        }
    }
    uid_ok && state_alive
}

#[cfg(target_os = "linux")]
fn linux_cmdline_matches_bridge_on_port(cmdline: &[u8], port: u16) -> Option<ColabBridgeKind> {
    if port == 0 {
        return None;
    }
    let args: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| String::from_utf8_lossy(seg).into_owned())
        .collect();
    if args.is_empty() {
        return None;
    }
    if linux_cmdline_matches_bridge(cmdline, ColabBridgeKind::KernelProxy) {
        let port_str = port.to_string();
        let eq_flag = format!("--listen-port={port_str}");
        let has_port = args
            .windows(2)
            .any(|w| w[0] == "--listen-port" && w[1] == port_str)
            || args.iter().any(|a| a == &eq_flag);
        if has_port {
            return Some(ColabBridgeKind::KernelProxy);
        }
    }
    if linux_cmdline_matches_bridge(cmdline, ColabBridgeKind::SshTunnel) {
        let fwd_prefix = format!("127.0.0.1:{port}:127.0.0.1:");
        let matches_fwd = |spec: &str| {
            spec.strip_prefix(&fwd_prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        };
        let has_port = args.windows(2).any(|w| w[0] == "-L" && matches_fwd(&w[1]))
            || args
                .iter()
                .any(|a| a.strip_prefix("-L").is_some_and(matches_fwd));
        if has_port {
            return Some(ColabBridgeKind::SshTunnel);
        }
    }
    None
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

fn owner_process_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }

    #[cfg(target_os = "linux")]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        }
        if let Ok(stat) = fs::read_to_string(format!("/proc/{raw_pid}/stat")) {
            if let Some(after_comm) = stat.rfind(')').and_then(|idx| stat.get(idx + 1..)) {
                if let Some(state_ch) = after_comm.trim_start().chars().next() {
                    if matches!(state_ch, 'Z' | 'X' | 'x') {
                        return false;
                    }
                }
            }
        }
        true
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        let rc = unsafe { libc::kill(raw_pid, 0) };
        if rc != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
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
        true
    }

    #[cfg(target_os = "windows")]
    {
        let ps_script = format!(
            "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ 'ALIVE' }}"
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
        if let Some(out) = run_cmd_with_timeout(&mut ps_cmd, Duration::from_secs(5)) {
            if out.status.success() {
                return String::from_utf8_lossy(&out.stdout).contains("ALIVE");
            }
        }
        false
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        false
    }
}

fn can_own_state(owner_pid: Option<u32>, pid: u32) -> bool {
    match owner_pid {
        Some(existing) if existing == pid => true,
        Some(existing) => !owner_process_alive(existing),
        None => true,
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

/// Safely locate and terminate any orphaned `ai-personas` Colab bridge process
/// (`kernel_proxy.py` or our OpenSSH tunnel) owned by the current user that is
/// bound to `127.0.0.1:{port}`, even if `session.json` was overwritten or deleted.
fn stop_orphaned_colab_bridges_on_port(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = fs::read_dir("/proc") else {
            return false;
        };
        let my_euid = unsafe { libc::geteuid() };
        let mut candidates: Vec<(u32, ColabBridgeKind)> = Vec::new();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = name_str.parse::<u32>() else {
                continue;
            };
            if validated_unix_pid(pid).is_none() {
                continue;
            }
            let proc_dir = entry.path();
            let Ok(status) = fs::read_to_string(proc_dir.join("status")) else {
                continue;
            };
            if !linux_proc_status_matches_uid_and_alive(&status, my_euid) {
                continue;
            }
            let Ok(cmdline) = fs::read(proc_dir.join("cmdline")) else {
                continue;
            };
            if let Some(kind) = linux_cmdline_matches_bridge_on_port(&cmdline, port) {
                candidates.push((pid, kind));
            }
        }
        let mut stopped_any = false;
        for (pid, kind) in candidates {
            if stop_bridge_pid(pid, kind) {
                stopped_any = true;
            }
        }
        stopped_any
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = port;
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

    fn try_acquire() -> Option<Self> {
        let (_, file) = Self::open_lock_file().ok()??;
        match crate::platform::try_lock_exclusive(&file) {
            Ok(true) => Some(Self { file }),
            _ => None,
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
    port: u16,
    fallback_state: Option<ManagedColabState>,
}

impl StateCleanupGuard {
    fn new(port: u16, fallback_state: Option<ManagedColabState>) -> Self {
        Self {
            armed_degraded: false,
            port,
            fallback_state,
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
            let saved = load_colab_state().or_else(|| self.fallback_state.clone());
            let _ = stop_local_bridge_process_only_for_port(
                Some(self.port),
                self.fallback_state.as_ref(),
            );
            if let Some(mut st) = saved {
                st.bridge_pid = 0;
                st.status = "degraded".into();
                st.bootstrap_stage = None;
                let _ = save_colab_state(&st);
            }
        }
    }
}

static COLAB_PROBE_HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn colab_probe_http_client() -> Option<&'static reqwest::Client> {
    if let Some(client) = COLAB_PROBE_HTTP_CLIENT.get() {
        return Some(client);
    }
    let built = reqwest::Client::builder()
        .no_proxy()
        .tcp_nodelay(true)
        .pool_max_idle_per_host(4)
        .pool_idle_timeout(Some(Duration::from_secs(30)))
        .build()
        .ok()?;
    let _ = COLAB_PROBE_HTTP_CLIENT.set(built);
    COLAB_PROBE_HTTP_CLIENT.get()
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
                busy_but_alive: false,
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

    let Some(client) = colab_probe_http_client() else {
        return ColabServerStatus {
            endpoint_base: base,
            healthy: false,
            busy_but_alive: false,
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

    let probe_timeout = Duration::from_secs(10);
    let mut served_models = Vec::new();
    let mut models_unauthorized = false;
    let mut models_timed_out = false;
    let mut models_req = client.get(&models_url).timeout(probe_timeout);
    if force_live_probe {
        models_req = models_req.header("X-Colab-Force-Live-Probe", "1");
    }
    if let Some(token) = bearer_token {
        models_req = models_req.bearer_auth(token);
    }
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
        Ok(resp) if resp.status().as_u16() == 503 => {
            let body_txt = resp.text().await.unwrap_or_default();
            if body_txt.contains("colab_session_terminated")
                || body_txt.to_ascii_lowercase().contains("terminated remotely")
            {
                return ColabServerStatus {
                    endpoint_base: base,
                    healthy: false,
                    busy_but_alive: false,
                    managed: false,
                    active_model: None,
                    served_models: Vec::new(),
                    managed_state: None,
                    detail: "Remote Colab session was terminated.".into(),
                };
            }
            false
        }
        Err(e) if e.is_timeout() => {
            models_timed_out = true;
            false
        }
        _ => false,
    };

    // Only fall back to `/health` when `/v1/models` did not succeed with a
    // non-empty model list (e.g. timeout while busy, 503 loading/terminated,
    // or connection error), cutting healthy steady-state probes in half.
    let mut health_ok = models_ok && !served_models.is_empty();
    if !health_ok && !models_unauthorized {
        let mut health_req = client.get(&health_url).timeout(probe_timeout);
        if force_live_probe {
            health_req = health_req.header("X-Colab-Force-Live-Probe", "1");
        }
        if let Ok(resp) = health_req.send().await {
            health_ok = resp.status().is_success();
            if resp.status().as_u16() == 503 {
                let body_txt = resp.text().await.unwrap_or_default();
                let terminated = body_txt.contains("colab_session_terminated")
                    || body_txt.to_ascii_lowercase().contains("terminated remotely");
                return ColabServerStatus {
                    endpoint_base: base,
                    healthy: false,
                    busy_but_alive: false,
                    managed: if terminated { false } else { managed },
                    active_model: saved
                        .as_ref()
                        .filter(|_| managed && !terminated)
                        .map(|s| s.model_id.clone()),
                    served_models: Vec::new(),
                    managed_state: if managed && !terminated { saved } else { None },
                    detail: if terminated {
                        "Remote Colab session was terminated.".into()
                    } else {
                        "Colab LLM server is loading model weights…".into()
                    },
                };
            }
        }
    }

    // While kernel slots stream long completions, `/v1/models` can queue behind
    // them and time out even though `/health` responded. Never fabricate
    // `served_models` from on-disk `session.json` or force `models_ok = true`:
    // leave `served_models` empty and `healthy = false` with an honest detail.
    let busy_but_alive = models_timed_out
        && health_ok
        && managed
        && saved
            .as_ref()
            .is_some_and(|s| bridge_process_alive(s.bridge_pid, s.bridge_kind));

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
        if let Some(state) = saved.as_ref().filter(|_| managed) {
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
    } else if busy_but_alive {
        "Bridge alive; /v1/models probe timed out while inference busy (unverified)".into()
    } else if models_timed_out && health_ok {
        "Endpoint alive; /v1/models probe timed out (unverified)".into()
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
        busy_but_alive,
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
            busy_but_alive: false,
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
                busy_but_alive: false,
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

/// Stop any managed or orphaned local Colab bridge processes recorded in
/// `session.json`, an optional pre-boot `prior` snapshot, and/or bound to
/// `target_port`, without removing `session.json` or `server.key`.
fn stop_local_bridge_processes(
    target_port: Option<u16>,
    prior: Option<&ManagedColabState>,
) -> bool {
    let mut stopped = false;
    let mut ports_to_reclaim: Vec<u16> = Vec::new();
    if let Some(p) = target_port.filter(|p| *p > 0) {
        ports_to_reclaim.push(p);
    }
    if let Some(state) = load_colab_state() {
        if state.bridge_pid > 1 {
            stopped |= stop_bridge_pid(state.bridge_pid, state.bridge_kind);
        }
        if state.port > 0 && !ports_to_reclaim.contains(&state.port) {
            ports_to_reclaim.push(state.port);
        }
    }
    if let Some(prior_st) = prior {
        if prior_st.bridge_pid > 1 {
            stopped |= stop_bridge_pid(prior_st.bridge_pid, prior_st.bridge_kind);
        }
        if prior_st.port > 0 && !ports_to_reclaim.contains(&prior_st.port) {
            ports_to_reclaim.push(prior_st.port);
        }
    }
    for p in ports_to_reclaim {
        stopped |= stop_orphaned_colab_bridges_on_port(p);
    }
    stopped
}

/// Kill only the previous local bridge process (including any prior-state PID
/// or orphaned Colab bridge holding the recorded/requested port) and remove
/// `session.json`, preserving any newly written `server.key` during bridge restart.
fn stop_local_bridge_process_only_for_port(
    target_port: Option<u16>,
    prior: Option<&ManagedColabState>,
) -> bool {
    let stopped = stop_local_bridge_processes(target_port, prior);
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

fn is_prior_state_potentially_live(state: &ManagedColabState) -> bool {
    let lower = state.status.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "stop_failed" || lower == "rollback_failed" {
        return true;
    }
    !(lower.contains("stop")
        || lower.contains("term")
        || lower.contains("dead")
        || lower.contains("expired"))
}

fn read_local_colab_session_entries(config_path: &Path) -> Vec<ColabSessionEntry> {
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
    let mut out = Vec::new();
    for (key, entry) in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let endpoint = obj
            .get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if endpoint.is_empty() || !looks_like_colab_endpoint_id(endpoint) {
            continue;
        }
        let raw_name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(key.trim());
        if raw_name.is_empty() {
            continue;
        }
        let Ok(name) = validate_session_name(raw_name) else {
            continue;
        };
        if out.iter().any(|existing: &ColabSessionEntry| {
            existing.endpoint == endpoint || existing.name == name
        }) {
            continue;
        }
        let raw_accel = obj
            .get("accelerator")
            .or_else(|| obj.get("hardware"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let hardware = if raw_accel.is_empty() || raw_accel.eq_ignore_ascii_case("NONE") {
            "CPU".to_owned()
        } else {
            raw_accel.to_owned()
        };
        let shape = obj
            .get("machine_shape")
            .or_else(|| obj.get("shape"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("STANDARD")
            .to_owned();
        let raw_variant = obj
            .get("variant")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let variant = match raw_variant.to_ascii_uppercase().as_str() {
            "DEFAULT" | "CPU" => "DEFAULT".to_owned(),
            "GPU" => "GPU".to_owned(),
            "TPU" => "TPU".to_owned(),
            _ => ColabAccelerator::parse(&hardware)
                .map(|a| a.variant_str().to_owned())
                .unwrap_or_else(|| "DEFAULT".to_owned()),
        };
        out.push(ColabSessionEntry {
            name,
            endpoint: endpoint.to_owned(),
            hardware,
            shape,
            variant,
            status: Some("RUNNING".to_owned()),
            is_orphan: false,
        });
    }
    out
}

fn synthesize_session_entry_from_prior_state(
    prior: &ManagedColabState,
    is_orphan: bool,
) -> Option<ColabSessionEntry> {
    if !is_prior_state_potentially_live(prior) {
        return None;
    }
    let endpoint = prior
        .colab_endpoint_id
        .as_deref()
        .map(str::trim)
        .filter(|&ep| looks_like_colab_endpoint_id(ep))?;
    let raw_name = prior.colab_session_name.trim();
    if raw_name.is_empty() {
        return None;
    }
    let name = validate_session_name(raw_name).ok()?;
    let high_mem = prior.high_mem && prior.accelerator.supports_high_mem();
    Some(ColabSessionEntry {
        name,
        endpoint: endpoint.to_owned(),
        hardware: prior.accelerator.colab_name().to_owned(),
        shape: if high_mem {
            "HIGH_RAM".to_owned()
        } else {
            "STANDARD".to_owned()
        },
        variant: prior.accelerator.variant_str().to_owned(),
        status: Some("RUNNING".to_owned()),
        is_orphan,
    })
}

fn merge_local_session_fallbacks(
    existing_sessions: &mut Vec<ColabSessionEntry>,
    config_path: &Path,
    prior_state: Option<&ManagedColabState>,
    list_sessions_failed: bool,
    prior_bridge_alive: bool,
    usage_active_assignments: Option<u32>,
) {
    // 1. Merge entries still present in local `colab-sessions.json`.
    //    When `colab sessions` succeeds authoritatively it prunes dead local entries,
    //    so any entry still on disk with a non-empty endpoint that is absent from
    //    `existing_sessions` indicates a failed/timed-out listing or an omitted session.
    for local in read_local_colab_session_entries(config_path) {
        if let Some(existing) = existing_sessions
            .iter_mut()
            .find(|s| s.endpoint.trim() == local.endpoint.trim())
        {
            if existing.is_orphan {
                existing.name = local.name;
                existing.is_orphan = false;
            }
            if existing.status.is_none() {
                existing.status = Some("RUNNING".to_owned());
            }
        } else {
            existing_sessions.push(local);
        }
    }

    // 2. Merge `prior_state` (`session.json`) when its endpoint is non-empty and
    //    potentially live.
    if let Some(prior) = prior_state {
        if let Some(prior_entry) = synthesize_session_entry_from_prior_state(prior, false) {
            if let Some(existing) = existing_sessions
                .iter_mut()
                .find(|s| s.endpoint.trim() == prior_entry.endpoint.trim())
            {
                // If the server reported our own prior VM as an orphan `[?] <ep>`
                // (e.g. because `colab-sessions.json` lost its name mapping), restore
                // its session name while keeping `is_orphan = true` so same-hardware
                // reuse still goes through `adopt_orphan_session` and mismatched
                // switches still recognize it as `same_name_mismatched_entry`.
                if existing.is_orphan {
                    existing.name = prior_entry.name;
                }
            } else {
                let server_omitted_active = list_sessions_failed
                    || prior_bridge_alive
                    || usage_active_assignments
                        .is_some_and(|n| (n as usize) > existing_sessions.len());
                if server_omitted_active {
                    let mut entry = prior_entry;
                    // Not present in `colab-sessions.json` (step 1), so keep
                    // `is_orphan = true` while preserving `name` and `"RUNNING"`:
                    // - Mismatched hardware switches still match `same_name_mismatched_entry`
                    //   and `preserved_old_vm` (never overwriting the session name).
                    // - Same-hardware restarts go through `adopt_orphan_session` instead of
                    //   failing `colab exec -s <name>` against a missing local store entry.
                    entry.is_orphan = true;
                    existing_sessions.push(entry);
                }
            }
        }
    }
}

fn stop_colab_session_locked(stop_remote_vm: bool) -> Result<ColabStopOutcome, String> {
    let _critical = crate::process_control::enter_critical_cleanup();
    let Some(mut state) = load_colab_state() else {
        let stopped_orphan_bridge = stop_orphaned_colab_bridges_on_port(DEFAULT_COLAB_CLI_PORT);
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
                    if let Some(ref pending) = pending_provision {
                        let p_name = pending.session_name.trim();
                        let marked_inactive = inactive_names.iter().any(|n| n == p_name);
                        if !p_name.is_empty()
                            && !marked_inactive
                            && !managed_names.iter().any(|n| n == p_name)
                        {
                            managed_names.push(p_name.to_owned());
                        }
                    }

                    let mut stopped_labels: Vec<String> = Vec::new();
                    let mut failures: Vec<String> = Vec::new();

                    if (config_exists || pending_provision.is_some()) && !managed_names.is_empty() {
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
                    let pending_age_note = pending_provision
                        .as_ref()
                        .filter(|p| p.started_unix > 0)
                        .map(|p| {
                            format!(
                                " (mid-provision cleanup after {}s)",
                                now_unix().saturating_sub(p.started_unix)
                            )
                        })
                        .unwrap_or_default();
                    remove_pending_provision();
                    if !stopped_labels.is_empty() {
                        return Ok(ColabStopOutcome {
                            stopped: true,
                            remote_vm_stopped: true,
                            message: if stopped_orphan_bridge {
                                format!(
                                    "Stopped orphaned local Colab bridge and terminated active remote Colab session(s): {}{}.",
                                    stopped_labels.join(", "),
                                    pending_age_note
                                )
                            } else {
                                format!(
                                    "Terminated active remote Colab session(s): {}{}.",
                                    stopped_labels.join(", "),
                                    pending_age_note
                                )
                            },
                        });
                    }
                }
            }
        }
        if stopped_orphan_bridge {
            return Ok(ColabStopOutcome {
                stopped: true,
                remote_vm_stopped: false,
                message: format!(
                    "Stopped orphaned local Colab bridge on 127.0.0.1:{DEFAULT_COLAB_CLI_PORT} (no active remote session state found)."
                ),
            });
        }
        return Ok(ColabStopOutcome {
            stopped: false,
            remote_vm_stopped: false,
            message: "No managed Google Colab session is currently active.".into(),
        });
    };

    let mut stopped_bridge = stop_bridge_pid(state.bridge_pid, state.bridge_kind);
    if state.port > 0 {
        stopped_bridge |= stop_orphaned_colab_bridges_on_port(state.port);
    }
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
                // `colab stop -s <name>` can return "not found" if `colab-sessions.json`
                // was cleared or desynchronized while the remote VM endpoint is STILL active
                // on Google's backend. Query `list_sessions` and adopt-and-stop `ep` before
                // claiming `remote_vm_stopped: true`.
                let mut stopped_active_ep: Option<String> = None;
                if let Some(ep) = state
                    .colab_endpoint_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| looks_like_colab_endpoint_id(s))
                    .map(ToOwned::to_owned)
                {
                    let sessions_res = cli_bridge::list_sessions(
                        bin_override,
                        state.auth_mode,
                        Some(&config_path),
                    );
                    let active_match = match &sessions_res {
                        Ok(list) => list
                            .iter()
                            .find(|s| s.endpoint.trim() == ep.as_str() && is_entry_status_active(s)),
                        Err(_) => None,
                    };
                    let should_attempt_ep_stop = sessions_res.is_err() || active_match.is_some();
                    if should_attempt_ep_stop {
                        let mut ep_stopped = false;
                        if let Some(entry) = active_match {
                            if !entry.is_orphan
                                && !entry.name.trim().is_empty()
                                && entry.name.trim() != state.colab_session_name
                            {
                                match cli_bridge::stop_session(
                                    bin_override,
                                    state.auth_mode,
                                    &config_path,
                                    entry.name.trim(),
                                ) {
                                    Ok(_) => {
                                        ep_stopped = true;
                                        stopped_active_ep = Some(ep.clone());
                                    }
                                    Err(e) if is_session_already_gone_error(&e) => {
                                        ep_stopped = true;
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        if !ep_stopped {
                            if let Some(parent) = config_path.parent() {
                                let _ = ensure_private_state_dir(parent);
                            }
                            const ORPHAN_STOP_SESSION: &str = "colab-pending-cleanup";
                            match cli_bridge::adopt_orphan_session(
                                bin_override,
                                state.auth_mode,
                                &config_path,
                                ORPHAN_STOP_SESSION,
                                &ep,
                                None,
                            ) {
                                Ok(_) => match cli_bridge::stop_session(
                                    bin_override,
                                    state.auth_mode,
                                    &config_path,
                                    ORPHAN_STOP_SESSION,
                                ) {
                                    Ok(_) => {
                                        stopped_active_ep = Some(ep.clone());
                                    }
                                    Err(stop_err) if is_session_already_gone_error(&stop_err) => {}
                                    Err(stop_err) => {
                                        state.bridge_pid = 0;
                                        state.status = "stop_failed".into();
                                        let _ = save_colab_state(&state);
                                        return Err(format!(
                                            "Stopped local Colab bridge, but failed terminating still-active remote Colab endpoint '{ep}': {stop_err}"
                                        ));
                                    }
                                },
                                Err(adopt_err) if is_session_already_gone_error(&adopt_err) => {}
                                Err(adopt_err) => {
                                    state.bridge_pid = 0;
                                    state.status = "stop_failed".into();
                                    let _ = save_colab_state(&state);
                                    return Err(format!(
                                        "Stopped local Colab bridge, but failed adopting still-active remote Colab endpoint '{ep}' to stop it: {adopt_err}"
                                    ));
                                }
                            }
                        }
                    }
                }
                cleanup_staging_siblings(&state.colab_session_name);
                remove_pending_provision();
                remove_colab_state();
                if let Some(ep) = stopped_active_ep {
                    Ok(ColabStopOutcome {
                        stopped: true,
                        remote_vm_stopped: true,
                        message: format!(
                            "Stopped local Colab bridge{} and adopted/terminated still-active remote Colab endpoint '{ep}' (session '{}').",
                            if stopped_bridge { "" } else { " (already exited)" },
                            state.colab_session_name
                        ),
                    })
                } else {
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
/// owned by the current process (or unowned / whose recorded owner PID is dead)
/// exists, adopting ownership when necessary while holding the cross-process lock.
pub fn update_live_auto_stop_on_exit(auto_stop_on_exit: bool) {
    let Ok(_lock) = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(5))) else {
        return;
    };
    let Some(mut state) = load_colab_state() else {
        return;
    };
    let my_pid = std::process::id();
    if !can_own_state(state.owner_pid, my_pid) {
        return;
    }
    let mut dirty = false;
    if state.owner_pid != Some(my_pid) {
        state.owner_pid = Some(my_pid);
        dirty = true;
    }
    if state.auto_stop_on_exit != auto_stop_on_exit {
        state.auto_stop_on_exit = auto_stop_on_exit;
        dirty = true;
    }
    if dirty {
        let _ = save_colab_state(&state);
    }
}

/// Stop the managed Colab bridge (and remote VM if `auto_stop_on_exit` is `true`)
/// when `session.json` records `owner_pid == Some(pid)`, `owner_pid == None`, or a
/// dead `owner_pid` (adopting ownership so closing Studio never silently no-ops),
/// OR when a mid-provision VM is recorded in `pending_provision.json` for `pid`
/// (preventing CU leaks if provisioning is cancelled or crashes before `session.json`
/// is written), while preserving sessions actively owned by another live process.
pub fn stop_if_owned_by_pid(pid: u32) -> Result<bool, String> {
    let signalled = if pid == std::process::id() {
        cancel_in_flight_colab_boot()
    } else {
        false
    };
    if !signalled {
        let state = load_colab_state();
        let pending = load_pending_provision();
        if decide_stop_if_owned_target(state.as_ref(), pending.as_ref(), pid)
            == StopIfOwnedTarget::None
        {
            return Ok(false);
        }
    }
    let timeout = if signalled {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    let _lock = CrossProcessLock::acquire_blocking(Some(timeout))?;
    let mut current_opt = load_colab_state();
    let pending_opt = load_pending_provision();
    match decide_stop_if_owned_target(current_opt.as_ref(), pending_opt.as_ref(), pid) {
        StopIfOwnedTarget::None => Ok(false),
        StopIfOwnedTarget::ManagedState { stop_remote_vm } => {
            if let Some(ref mut current) = current_opt {
                if current.owner_pid != Some(pid) {
                    current.owner_pid = Some(pid);
                    let _ = save_colab_state(current);
                }
            }
            let _ = stop_colab_session_locked(stop_remote_vm)?;
            if pending_opt
                .as_ref()
                .is_some_and(|p| can_own_state(p.owner_pid, pid))
            {
                remove_pending_provision();
            }
            Ok(true)
        }
        StopIfOwnedTarget::PendingProvision => {
            let _ = stop_colab_session_locked(true)?;
            remove_pending_provision();
            Ok(true)
        }
    }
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

fn bootstrap_strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

fn bootstrap_strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    s.get(split..)
        .filter(|tail| tail.eq_ignore_ascii_case(suffix))
        .map(|_| &s[..split])
}

fn short_bootstrap_model_name(model_id: &str) -> String {
    let mut s = model_id.trim();
    if s.is_empty() {
        return "model".to_owned();
    }
    for prefix in [
        "https://huggingface.co/",
        "http://huggingface.co/",
        "hf.co/",
        "hf/",
        "hf:",
        "ollama:",
    ] {
        if let Some(rest) = bootstrap_strip_prefix_ci(s, prefix) {
            s = rest.trim_start_matches('/');
            break;
        }
    }
    if let Some((_, tail)) = s.rsplit_once('/') {
        if !tail.is_empty() {
            s = tail;
        }
    }
    if let Some((head, _)) = s.split_once(':') {
        if !head.is_empty() {
            s = head;
        }
    }
    loop {
        let next = bootstrap_strip_suffix_ci(s, ".gguf")
            .or_else(|| bootstrap_strip_suffix_ci(s, "-gguf"))
            .or_else(|| bootstrap_strip_suffix_ci(s, "_gguf"));
        match next {
            Some(trimmed) if !trimmed.is_empty() => s = trimmed,
            _ => break,
        }
    }
    if s.chars().count() > 18 {
        for suffix in ["-instruct", "_instruct", "-chat", "_chat"] {
            if let Some(trimmed) = bootstrap_strip_suffix_ci(s, suffix) {
                if !trimmed.is_empty() {
                    s = trimmed;
                    break;
                }
            }
        }
    }
    if s.chars().count() > 20 {
        let mut out: String = s.chars().take(19).collect();
        while out.ends_with(['-', '_', '.', ' ']) {
            out.pop();
        }
        out.push('…');
        out
    } else {
        s.to_owned()
    }
}

fn engine_bootstrap_label(engine: ColabServingEngine) -> &'static str {
    match engine {
        ColabServingEngine::LlamaServer => "llama-server",
        ColabServingEngine::Vllm => "vLLM",
        ColabServingEngine::Sglang => "SGLang",
        ColabServingEngine::VllmTpu => "vLLM-TPU",
        ColabServingEngine::SglangJax => "SGLang-JAX",
        ColabServingEngine::Ollama => "Ollama",
        ColabServingEngine::Auto => "runtime",
    }
}

enum RemoteStageSignal {
    Stage {
        rank: u8,
        label: String,
        force: bool,
    },
    PrefetchDone,
}

fn classify_remote_bootstrap_stage(
    line: &str,
    engine: ColabServingEngine,
    short_model: &str,
    is_tpu: bool,
) -> Option<RemoteStageSignal> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let eng = engine_bootstrap_label(engine);

    if low.contains("ready (pid=") {
        return Some(RemoteStageSignal::Stage {
            rank: 70,
            label: "Starting bridge".to_owned(),
            force: true,
        });
    }
    if low.starts_with("pre-download complete") {
        return Some(RemoteStageSignal::PrefetchDone);
    }
    if low.contains("falling back cleanly to vllm") {
        return Some(RemoteStageSignal::Stage {
            rank: 25,
            label: if is_tpu {
                "Installing vLLM-TPU".to_owned()
            } else {
                "Installing vLLM".to_owned()
            },
            force: true,
        });
    }

    let phase_tail = trimmed
        .split_once(" | ")
        .map(|(_, tail)| tail.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if low.contains("warming up")
        || low.contains("warmup")
        || phase_tail.contains("capturing cuda graph")
        || phase_tail.contains("graph capturing")
        || phase_tail.contains("warming up")
        || phase_tail.contains("initializing slots")
        || phase_tail.contains("tpu kv cache size:")
        || phase_tail.contains("available kv cache memory")
    {
        return Some(RemoteStageSignal::Stage {
            rank: 60,
            label: "Warming slots".to_owned(),
            force: false,
        });
    }

    if !phase_tail.is_empty()
        && (phase_tail.contains("compiling fx graph")
            || phase_tail.contains("compiling a graph")
            || phase_tail.contains("compiling model backbone")
            || phase_tail.contains("precompile")
            || phase_tail.contains("starting torch.compile")
            || phase_tail.contains("compiling "))
    {
        let label = if is_tpu {
            format!("XLA compiling {short_model}")
        } else {
            format!("Compiling {short_model}")
        };
        return Some(RemoteStageSignal::Stage {
            rank: 50,
            label,
            force: false,
        });
    }

    if !phase_tail.is_empty()
        && (phase_tail.contains("fetching ") || phase_tail.contains("downloading "))
    {
        return Some(RemoteStageSignal::Stage {
            rank: 30,
            label: format!("Downloading {short_model}"),
            force: false,
        });
    }

    if !phase_tail.is_empty()
        && (phase_tail.contains("loading safetensors")
            || phase_tail.contains("loading weights")
            || phase_tail.contains("starting to load model")
            || phase_tail.contains("llm_load_tensors")
            || phase_tail.contains("load_tensors:"))
    {
        return Some(RemoteStageSignal::Stage {
            rank: 40,
            label: format!("Loading {short_model}"),
            force: false,
        });
    }

    if low.starts_with("starting llama-server")
        || low.starts_with("starting vllm")
        || low.starts_with("starting sglang")
        || low.starts_with("starting ollama")
        || low.starts_with("waiting for ")
    {
        return Some(RemoteStageSignal::Stage {
            rank: 40,
            label: format!("Loading {short_model}"),
            force: false,
        });
    }

    if low.starts_with("pre-downloading ")
        || low.starts_with("pulling ollama model ")
        || low.starts_with("pre-pulling ollama model ")
    {
        return Some(RemoteStageSignal::Stage {
            rank: 30,
            label: format!("Downloading {short_model}"),
            force: false,
        });
    }

    if low.starts_with("downloading ") {
        let is_engine_archive = low.contains(".tar.gz")
            || low.contains(".tgz")
            || low.contains("cudart-llama-")
            || low.contains("ollama-linux-")
            || (low.contains("llama-") && low.contains("-bin-"));
        if is_engine_archive {
            return Some(RemoteStageSignal::Stage {
                rank: 25,
                label: format!("Installing {eng}"),
                force: false,
            });
        }
        return Some(RemoteStageSignal::Stage {
            rank: 30,
            label: format!("Downloading {short_model}"),
            force: false,
        });
    }

    if low.starts_with("installing ")
        || low.starts_with("creating uv ")
        || low.starts_with("creating python venv")
        || low.starts_with("recreating clean venv")
        || low.starts_with("combined ")
    {
        let install_target = if low.contains("vllm-torchtpu")
            || low.contains("vllm-tpu")
            || low.contains("libibverbs")
        {
            "vLLM-TPU"
        } else if low.contains("sglang-jax") {
            "SGLang-JAX"
        } else if low.contains("sglang") {
            "SGLang"
        } else if low.contains("vllm") {
            "vLLM"
        } else if low.contains("ollama") {
            "Ollama"
        } else {
            eng
        };
        return Some(RemoteStageSignal::Stage {
            rank: 25,
            label: format!("Installing {install_target}"),
            force: false,
        });
    }

    if low.starts_with("reusing cached ") && !low.contains("llama-server") {
        return Some(RemoteStageSignal::Stage {
            rank: 35,
            label: format!("Loading {short_model}"),
            force: false,
        });
    }

    if low.starts_with("hardware probed:")
        || low.starts_with("probed ")
        || low.starts_with("reusing cached llama-server")
        || low.starts_with("reusing warm ollama")
        || low.starts_with("installed llama-server")
    {
        return Some(RemoteStageSignal::Stage {
            rank: 20,
            label: format!("Checking {eng}"),
            force: false,
        });
    }

    None
}

fn update_session_bootstrap_stage(session_name: &str, stage: Option<&str>) {
    if let Some(mut st) = load_colab_state() {
        if st.colab_session_name == session_name && st.bootstrap_stage.as_deref() != stage {
            st.bootstrap_stage = stage.map(str::to_owned);
            let _ = save_colab_state(&st);
        }
    }
}

struct BootstrapStageTracker {
    session_name: String,
    current_stage: Option<String>,
    current_rank: u8,
    last_written_at: Option<Instant>,
    prefetch_completed: bool,
}

impl BootstrapStageTracker {
    fn new(session_name: impl Into<String>, initial: Option<(u8, String)>) -> Self {
        let (current_rank, current_stage, last_written_at) = match initial {
            Some((rank, label)) => (rank, Some(label), Some(Instant::now())),
            None => (0, None, None),
        };
        Self {
            session_name: session_name.into(),
            current_stage,
            current_rank,
            last_written_at,
            prefetch_completed: false,
        }
    }

    fn set_stage(&mut self, rank: u8, stage: impl Into<String>, force: bool) {
        let next = stage.into();
        let trimmed = next.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.current_stage.as_deref() == Some(trimmed) {
            if rank > self.current_rank {
                self.current_rank = rank;
            }
            return;
        }
        if !force && rank < self.current_rank {
            let install_resumed_after_prefetch =
                self.prefetch_completed && rank == 25 && self.current_rank == 30;
            let stale_enough = self
                .last_written_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(12));
            if !install_resumed_after_prefetch && !stale_enough {
                return;
            }
        }
        self.current_rank = rank;
        self.current_stage = Some(trimmed.to_owned());
        self.last_written_at = Some(Instant::now());
        update_session_bootstrap_stage(&self.session_name, Some(trimmed));
    }

    fn apply_remote_line(
        &mut self,
        line: &str,
        engine: ColabServingEngine,
        short_model: &str,
        is_tpu: bool,
    ) {
        if let Some(sig) = classify_remote_bootstrap_stage(line, engine, short_model, is_tpu) {
            match sig {
                RemoteStageSignal::PrefetchDone => {
                    self.prefetch_completed = true;
                }
                RemoteStageSignal::Stage { rank, label, force } => {
                    self.set_stage(rank, label, force);
                }
            }
        }
    }
}

struct ClearBootstrapStageGuard {
    armed: bool,
    session_name: String,
}

impl ClearBootstrapStageGuard {
    fn new(session_name: impl Into<String>) -> Self {
        Self {
            armed: true,
            session_name: session_name.into(),
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClearBootstrapStageGuard {
    fn drop(&mut self) {
        if self.armed {
            update_session_bootstrap_stage(&self.session_name, None);
        }
    }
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
        let token_exact = tokens.contains(&req_hw.as_str())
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
    let is_llama_engine = engine == ColabServingEngine::LlamaServer
        || (engine == ColabServingEngine::Auto && accelerator == ColabAccelerator::T4);
    let parallel_slots: u32 = if is_llama_engine {
        if !uses_host_ram {
            if effective_mem_gb >= 90.0 {
                // G4 96GB Blackwell
                10
            } else if effective_mem_gb >= 64.0 {
                // A100 80GB / H100 80GB
                8
            } else if effective_mem_gb >= 36.0 {
                // A100 40GB
                6
            } else if effective_mem_gb >= 22.0 {
                // L4 24GB
                6
            } else if effective_mem_gb >= 14.5 {
                // Colab T4 reports 15.0 GiB post-ECC usable VRAM. Unlock up to 4 unified-KV
                // slots so compact / hybrid-KV GGUFs (e.g. Qwen3.5-9B, Qwen3-4B, Qwen2.5-7B)
                // batch all 4 personas concurrently; larger GGUFs step down cleanly below.
                4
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
            // A100 80GB / H100 80GB / G4 96GB
            16
        } else if effective_mem_gb >= 38.0 {
            // A100 40GB
            12
        } else if effective_mem_gb >= 20.0 {
            // L4 24GB
            8
        } else {
            4
        }
    } else if matches!(
        engine,
        ColabServingEngine::VllmTpu | ColabServingEngine::SglangJax
    ) || (engine == ColabServingEngine::Auto && accelerator.is_tpu())
    {
        match accelerator {
            ColabAccelerator::TpuV6e1 => 8,
            ColabAccelerator::TpuV5e1 => 4,
            _ => 4,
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

        if is_llama_engine {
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
            } else if effective_mem_gb >= 90.0 {
                327_680
            } else if effective_mem_gb >= 64.0 {
                262_144
            } else if effective_mem_gb >= 36.0 {
                196_608
            } else if effective_mem_gb >= 22.0 {
                163_840
            } else if effective_mem_gb >= 14.5 {
                114_688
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
                    && ((slots <= 4 && max_rounded >= unified_min)
                        || (slots == 2 && max_rounded >= t4_unified_min));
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
                    let required_unified = if t4_unified_ok && slots == 2 {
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
                        // Matches remote_server.rs hybrid `--fit on` rescue (`parallel_slots <= 2`).
                        return (single_ctx, parallel_slots.clamp(1, 2));
                    }
                }
            }
            return (single_ctx, 1);
        }

        let mut ctx_size = desired_per_slot.clamp(min_desired, 32_768u32.min(max_model_ctx));
        if engine == ColabServingEngine::Ollama && parallel_slots > 1 {
            // Compute true per-slot KV capacity from total VRAM/RAM headroom rather than
            // dividing an already-per-slot context window (remote_server.rs passes ctx_size
            // straight to OLLAMA_CONTEXT_LENGTH with zero double-division).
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
            let max_total_tokens = ((usable_gb * 1_073_741_824.0) / f16_bpt.max(1024.0)) as u64;
            let kv_per_slot = (max_total_tokens / u64::from(parallel_slots)).min(u64::from(ctx_size));
            let rounded = ((kv_per_slot / 4_096) * 4_096) as u32;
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
    let kv_bpt_f16 = crate::local_llm::hardware::estimate_fallback_kv_bytes_per_token_f16(
        params_b,
        active_params_b,
    );
    // Remote vLLM / SGLang / vLLM-TPU enable FP8 KV cache on FP8-capable accelerators
    // (L4, H100, G4, TPU v6e-1) for non-hybrid architectures, halving KV bytes per token.
    let fp8_kv_unsafe = preset.is_some_and(|p| {
        let id_low = p.model_id.to_ascii_lowercase();
        let repo_low = p.hf_repo.to_ascii_lowercase();
        id_low.contains("qwen3.5")
            || id_low.contains("qwen3_5")
            || repo_low.contains("qwen3.5")
            || repo_low.contains("qwen3_5")
    });
    let uses_fp8_kv = (engine.is_vllm_or_sglang()
        || (engine == ColabServingEngine::Auto && !accelerator.is_cpu()))
        && accelerator.supports_fp8()
        && !fp8_kv_unsafe;
    let kv_bpt = if uses_fp8_kv {
        kv_bpt_f16 * 0.5
    } else {
        kv_bpt_f16
    };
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
            // TPU v6e-1 Trillium (31.25 GB HBM, FP8 KV) holds ~262K+ FP8 KV tokens for
            // Qwen3-8B-FP8; allow full 40K context across 8 concurrent slots.
            40_960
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
            // 80–96 GB flagship GPUs (A100 80GB, H100 80GB, G4 96GB): let real KV headroom
            // (`kv_fit_ctx`) drive context up to 65,536 instead of an artificial 25 GB cliff.
            65_536
        } else if effective_mem_gb >= 36.0 {
            if model_size <= 20.0 {
                40_960
            } else {
                32_768
            }
        } else if effective_mem_gb >= 20.0 {
            if model_size <= 10.5 {
                40_960
            } else if model_size <= 12.0 {
                32_768
            } else {
                24_576
            }
        } else if effective_mem_gb >= 13.0 {
            if model_size <= 8.5 {
                24_576
            } else {
                16_384
            }
        } else {
            8_192
        };
        kv_fit_ctx.min(tier_cap)
    } else if effective_mem_gb >= 64.0 {
        kv_fit_ctx.min(65_536)
    } else if effective_mem_gb >= 36.0 {
        if model_size <= 20.0 {
            40_960
        } else {
            32_768
        }
    } else if effective_mem_gb >= 20.0 {
        if model_size <= 10.5 {
            40_960
        } else if model_size <= 12.0 {
            32_768
        } else {
            24_576
        }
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

    // Ollama multiplies `OLLAMA_NUM_PARALLEL * OLLAMA_CONTEXT_LENGTH` for total KV allocation;
    // pass the per-slot `ctx_size` cleanly (derived from `max_kv_tokens / parallel_slots`) so
    // `remote_server.rs` passes `ctx_size` directly to `OLLAMA_CONTEXT_LENGTH` with zero double-division.
    if engine == ColabServingEngine::Ollama {
        if parallel_slots > 1 {
            let kv_per_slot =
                (max_kv_tokens / u64::from(parallel_slots)).min(u64::from(ctx_size));
            let rounded = (((kv_per_slot / 4_096) * 4_096) as u32).clamp(8_192, 32_768);
            ctx_size = rounded;
        } else {
            ctx_size = ctx_size.min(kv_fit_ctx).min(32_768);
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

    let raw_trimmed_model_id = req.model_id.trim();
    let trimmed_model_id = if raw_trimmed_model_id.eq_ignore_ascii_case("auto") {
        ""
    } else {
        raw_trimmed_model_id
    };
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
                if req.accelerator == ColabAccelerator::T4 {
                    if let Some(t4_spec) = default_t4_gguf_spec() {
                        t4_spec
                    } else {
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
                    }
                } else {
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
                }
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

            validate_quant_for_accelerator(
                req.accelerator,
                high_mem,
                &hf_repo,
                &model_id,
                chosen_preset.as_ref().map(|p| p.quant.as_str()),
                inspected_fp8,
            )?;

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

/// Reject FP8, NVFP4, and MXFP4 checkpoints upfront before allocating a Colab VM
/// or downloading multi-GB weights on accelerators lacking hardware support.
fn validate_quant_for_accelerator(
    accelerator: ColabAccelerator,
    high_mem: bool,
    hf_repo: &str,
    model_id: &str,
    preset_quant: Option<&str>,
    inspected_fp8: bool,
) -> Result<(), String> {
    if (inspected_fp8
        || super::accelerators::model_looks_fp8(hf_repo, preset_quant)
        || super::accelerators::model_looks_fp8(model_id, preset_quant))
        && !accelerator.supports_fp8()
    {
        return Err(format!(
            "Model '{hf_repo}' uses FP8 quantization, which is not supported on Google Colab {}. Choose a BF16 or GGUF model (via llama-server), or switch to an FP8-capable accelerator (L4, G4, H100, or Cloud TPU v6e-1).",
            accelerator.display_label(high_mem)
        ));
    }
    if (preset_quant.is_some_and(super::accelerators::model_looks_nvfp4)
        || super::accelerators::model_looks_nvfp4(hf_repo)
        || super::accelerators::model_looks_nvfp4(model_id))
        && !accelerator.supports_nvfp4()
    {
        return Err(format!(
            "Model '{hf_repo}' uses NVFP4 quantization, which requires an NVIDIA Blackwell GPU (G4) and is not supported on Google Colab {}. Choose a BF16/FP8/GGUF model or switch to Colab G4.",
            accelerator.display_label(high_mem)
        ));
    }
    if (preset_quant.is_some_and(super::accelerators::model_looks_mxfp4)
        || super::accelerators::model_looks_mxfp4(hf_repo)
        || super::accelerators::model_looks_mxfp4(model_id))
        && !accelerator.supports_mxfp4()
    {
        return Err(format!(
            "Model '{hf_repo}' uses MXFP4 quantization, which requires an Ampere/Ada/Hopper/Blackwell GPU (L4, A100, H100, or G4) and is not supported on Google Colab {}. Choose a BF16/GGUF model or switch to a supported GPU tier.",
            accelerator.display_label(high_mem)
        ));
    }
    Ok(())
}

async fn wait_for_port_available(
    port: u16,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<(), String> {
    let mut deadline = Instant::now() + Duration::from_secs(3);
    let mut attempted_orphan_reclaim = false;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Cancelled starting Colab loopback bridge.".into());
        }
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => {
                drop(listener);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && !attempted_orphan_reclaim => {
                attempted_orphan_reclaim = true;
                let reclaimed = tokio::task::spawn_blocking(move || {
                    stop_orphaned_colab_bridges_on_port(port)
                })
                .await
                .unwrap_or(false);
                if reclaimed {
                    deadline = Instant::now() + Duration::from_secs(3);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else if Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else {
                    return Err(format!(
                        "Port 127.0.0.1:{port} is already in use by another process ({e}). Stop the conflicting process or choose a different Colab bridge port."
                    ));
                }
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
    let extra: Vec<&str> = if secret.is_empty() {
        Vec::new()
    } else {
        vec![secret]
    };
    let live = crate::secret_hygiene::collect_live_secrets(&extra);
    let tail = crate::secret_hygiene::redact_text(&tail, &live).text;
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
fn spawn_ssh_tunnel_watchdog(
    colab_python: &Path,
    colab_bin: &Path,
    proxy_script: &Path,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    endpoint_id: Option<&str>,
    local_key_path: &Path,
    local_port: u16,
    ssh_pid: u32,
    log_path: &Path,
    parent_pid: Option<u32>,
    auto_stop_default: bool,
) -> Result<Child, String> {
    let log_file = open_bridge_log(log_path, true, Some("OpenSSH tunnel watchdog launch"))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("Failed cloning bridge log handle: {e}"))?;

    let mut cmd = Command::new(colab_python);
    cmd.arg(proxy_script)
        .arg("--ssh-watchdog")
        .arg("--watch-pid")
        .arg(ssh_pid.to_string())
        .arg("--listen-port")
        .arg(local_port.to_string())
        .arg("--session")
        .arg(session_name)
        .arg("--config")
        .arg(config_path)
        .arg("--auth")
        .arg(auth_mode.cli_value())
        .arg("--local-key-file")
        .arg(local_key_path)
        .arg("--vm-idle-stop-secs")
        .arg("1800")
        .arg("--colab-bin")
        .arg(colab_bin);
    if let Some(ep) = endpoint_id.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--endpoint-id").arg(ep);
    }
    if let Some(ppid) = parent_pid {
        cmd.arg("--parent-pid")
            .arg(ppid.to_string())
            .arg("--stop-session-on-parent-exit");
        if auto_stop_default {
            cmd.arg("--auto-stop-default");
        }
    }
    super::cli_bridge::apply_bridge_subprocess_env(&mut cmd);
    cmd.env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    configure_detached_process(&mut cmd);

    cmd.spawn()
        .map_err(|e| format!("Failed launching OpenSSH tunnel watchdog: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn spawn_kernel_proxy(
    colab_python: &Path,
    colab_bin: &Path,
    proxy_script: &Path,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    session_name: &str,
    endpoint_id: Option<&str>,
    local_key_path: &Path,
    local_port: u16,
    remote_port: u16,
    max_kernels: u32,
    default_model: &str,
    log_path: &Path,
    append_log: bool,
    fresh_kernel: bool,
    parent_pid: Option<u32>,
    auto_stop_default: bool,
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
    if cli_bridge::is_ws_exec_fallback_active() {
        cmd.env("AI_PERSONAS_COLAB_HTTPS_RPC", "1");
    }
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
        .arg(max_kernels.clamp(2, 16).to_string())
        .arg("--max-streams-per-kernel")
        .arg("16")
        .arg("--idle-timeout")
        .arg("900")
        .arg("--exec-timeout")
        .arg("1860")
        .arg("--vm-idle-stop-secs")
        .arg("1800")
        .arg("--colab-bin")
        .arg(colab_bin);
    if let Some(ep) = endpoint_id.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--endpoint-id").arg(ep);
    }
    if let Some(ppid) = parent_pid {
        cmd.arg("--parent-pid")
            .arg(ppid.to_string())
            .arg("--stop-session-on-parent-exit");
        if auto_stop_default {
            cmd.arg("--auto-stop-default");
        }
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
    timeout: Duration,
) -> ModelsCheckOutcome {
    match client
        .get(models_url)
        .timeout(timeout)
        .header("X-Colab-Force-Live-Probe", "1")
        .bearer_auth(api_key)
        .send()
        .await
    {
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

fn request_model_is_auto(req: &ColabStartRequest) -> bool {
    let req_model_trimmed = req.model_id.trim();
    (req_model_trimmed.is_empty() || req_model_trimmed.eq_ignore_ascii_case("auto"))
        && req
            .hf_repo
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
        && req
            .hf_file
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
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
    let exact_accel_matches = state.accelerator == req.accelerator && state.high_mem == high_mem;
    let fallback_policy_allows_state = req.allow_low_tier_fallback
        || !req.accelerator.is_high_end()
        || state.accelerator.is_high_end();
    let state_is_running =
        state.status.is_empty() || state.status.eq_ignore_ascii_case("running");
    let fallback_accel_matches = !exact_accel_matches
        && fallback_policy_allows_state
        && state_is_running
        && state.requested_accelerator == Some(req.accelerator)
        && state
            .requested_high_mem
            .is_none_or(|rhm| (rhm && req.accelerator.supports_high_mem()) == high_mem);
    let accel_matches = exact_accel_matches || fallback_accel_matches;
    if !state.auth_enabled
        || state.port != port
        || !accel_matches
        || !session_name_matches(&state.colab_session_name, &session_name)
        || state.auth_mode != req.auth_mode
    {
        return false;
    }
    let effective_req_engine = if fallback_accel_matches
        && !req.engine.supports_accelerator(state.accelerator)
    {
        match req.engine {
            ColabServingEngine::Sglang if state.accelerator.is_tpu() => {
                ColabServingEngine::SglangJax
            }
            ColabServingEngine::SglangJax if state.accelerator.is_gpu() => {
                ColabServingEngine::Sglang
            }
            ColabServingEngine::Vllm if state.accelerator.is_tpu() => ColabServingEngine::VllmTpu,
            ColabServingEngine::VllmTpu if state.accelerator.is_gpu() => ColabServingEngine::Vllm,
            _ => ColabServingEngine::Auto,
        }
    } else {
        req.engine
    };
    let engine_matches = effective_req_engine == ColabServingEngine::Auto
        || state.engine == effective_req_engine
        || engine_fallback_compatible(
            effective_req_engine,
            state.engine,
            state.fallback_note.as_deref(),
        );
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

    // Only allow fallback accelerator reuse without matching `state.model_id` when
    // the operator opted into automatic model selection (`"auto"`, no explicit repo/file).
    // When the operator requested a specific non-empty/non-`"auto"` model, never treat
    // a different `state.model_id` as matching `req.model_id`.
    if fallback_accel_matches
        && req_model.eq_ignore_ascii_case("auto")
        && raw_repo.is_none()
        && raw_file.is_none()
        && !state.model_id.trim().is_empty()
    {
        return true;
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
                return file_matches
                    || (state.model_id.eq_ignore_ascii_case(&cur.model_id)
                        && state.hf_file.is_none());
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
                    return file_matches || (id_matches_cur && state.hf_file.is_none());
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
                    && cand_accel.usable_accelerator_memory_gb(cand_hm) >= preset.min_memory_gb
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

const MIN_COMFORTABLE_FALLBACK_CTX: u32 = 24_576;

fn fallback_effective_engine(
    engine: ColabServingEngine,
    cand_accel: ColabAccelerator,
) -> ColabServingEngine {
    if engine.supports_accelerator(cand_accel) {
        engine
    } else {
        match engine {
            ColabServingEngine::Sglang if cand_accel.is_tpu() => ColabServingEngine::SglangJax,
            ColabServingEngine::SglangJax if cand_accel.is_gpu() => ColabServingEngine::Sglang,
            ColabServingEngine::Vllm if cand_accel.is_tpu() => ColabServingEngine::VllmTpu,
            ColabServingEngine::VllmTpu if cand_accel.is_gpu() => ColabServingEngine::Vllm,
            _ => ColabServingEngine::Auto,
        }
    }
}

/// Evaluate whether `launch` fits comfortably on fallback `(cand_accel, cand_hm)`
/// with at least `min(24_576, model_native_ctx)` tokens of context headroom.
/// Returns `(comfortable, estimated_ctx_size)`.
fn launch_fits_comfortably_on_fallback(
    cand_accel: ColabAccelerator,
    cand_hm: bool,
    launch: &ResolvedColabLaunch,
) -> (bool, u32) {
    if !candidate_fits_launch(cand_accel, cand_hm, launch) {
        return (false, 0);
    }
    let eff_engine = fallback_effective_engine(launch.engine, cand_accel);
    let local_spec = launch
        .resolved_local_spec
        .as_ref()
        .cloned()
        .or_else(|| find_curated_model(&launch.model_id))
        .or_else(|| find_curated_model(&launch.hf_repo));
    let preset = launch
        .resolved_preset
        .as_ref()
        .cloned()
        .or_else(|| find_matching_preset(&launch.model_id, Some(&launch.hf_repo)));
    let (est_ctx, _est_slots) = compute_colab_ctx_and_slots(
        cand_accel,
        cand_hm,
        eff_engine,
        local_spec.as_ref(),
        preset.as_ref(),
    );
    let native_ctx = local_spec
        .as_ref()
        .map(|s| s.context_length)
        .or_else(|| preset.as_ref().map(|p| p.context_length))
        .unwrap_or(MIN_COMFORTABLE_FALLBACK_CTX);
    let required_ctx = MIN_COMFORTABLE_FALLBACK_CTX.min(native_ctx.max(4_096));
    let comfortable = est_ctx >= required_ctx
        && preset.as_ref().is_none_or(|p| {
            !eff_engine.is_vllm_or_sglang()
                || super::accelerators::preset_fits_multi_seq_on_accelerator(
                    p, cand_accel, cand_hm,
                )
        });
    (comfortable, est_ctx)
}

fn candidate_fits_launch_for_request(
    req: &ColabStartRequest,
    cand_accel: ColabAccelerator,
    cand_hm: bool,
    launch: &ResolvedColabLaunch,
) -> bool {
    if candidate_fits_launch(cand_accel, cand_hm, launch) {
        return true;
    }
    // Allow re-resolving a different model checkpoint on accelerator fallback
    // when the operator opted into automatic model selection (empty or `"auto"`,
    // with no explicit `hf_repo` or `hf_file`), OR when `allow_fallback_model_reselect`
    // permits switching a high-end model to T4's optimal GGUF on T4 fallback.
    let can_reselect_model = request_model_is_auto(req)
        || (req.allow_fallback_model_reselect
            && req.accelerator.is_high_end()
            && cand_accel == ColabAccelerator::T4);
    if !can_reselect_model {
        return false;
    }
    let cand_is_accel = cand_accel.is_gpu() || cand_accel == ColabAccelerator::TpuV6e1;
    if !cand_is_accel || (!cand_accel.is_high_end() && !req.allow_low_tier_fallback) {
        return false;
    }
    if !(launch.engine.is_vllm_or_sglang()
        || (cand_accel == ColabAccelerator::T4
            && launch.engine == ColabServingEngine::LlamaServer
            && req.allow_fallback_model_reselect
            && req.accelerator.is_high_end()))
    {
        return false;
    }
    let (adapted, _) = request_for_fallback(req, cand_accel, cand_hm, Some(launch));
    if cand_accel == ColabAccelerator::T4
        && (adapted.engine == ColabServingEngine::LlamaServer
            || adapted.engine == ColabServingEngine::Auto)
    {
        return default_t4_gguf_spec().is_some_and(|s| {
            cand_accel
                .synthetic_hardware_profile(adapted.high_mem)
                .estimate_spec(&s)
                .fit
                .runnable()
        });
    }
    if !adapted.engine.is_vllm_or_sglang() && adapted.engine != ColabServingEngine::Auto {
        return false;
    }
    default_preset_for_accelerator(cand_accel, adapted.high_mem, adapted.engine).is_some()
}

fn request_for_fallback(
    req: &ColabStartRequest,
    accel: ColabAccelerator,
    high_mem: bool,
    prev_launch: Option<&ResolvedColabLaunch>,
) -> (ColabStartRequest, Option<String>) {
    let mut adapted = req.clone();
    adapted.accelerator = accel;
    adapted.high_mem = high_mem && accel.supports_high_mem();
    adapted.allow_low_tier_fallback = req.allow_low_tier_fallback;
    adapted.allow_fallback_model_reselect = req.allow_fallback_model_reselect;
    adapted.engine = fallback_effective_engine(adapted.engine, accel);

    if accel.is_cpu() || adapted.engine == ColabServingEngine::Ollama {
        return (adapted, None);
    }

    // When a high-end GPU/TPU (L4/A100/H100/G4/TPU) falls back to T4, re-evaluate
    // whether the requested model fits comfortably with >=24K ctx on T4. If not
    // (e.g., Qwen/Qwen3-14B-AWQ dropping to 4K–8K ctx on T4, or an FP8 checkpoint),
    // switch to T4's optimal LlamaServer + GGUF model and return an explicit warning.
    if accel == ColabAccelerator::T4
        && req.accelerator != ColabAccelerator::T4
        && (request_model_is_auto(req) || req.allow_fallback_model_reselect)
    {
        let (comfortable, est_ctx) = prev_launch
            .map(|l| launch_fits_comfortably_on_fallback(accel, adapted.high_mem, l))
            .unwrap_or((false, 0));
        if request_model_is_auto(req) || !comfortable {
            if let Some(t4_spec) = default_t4_gguf_spec() {
                let prev_name = prev_launch
                    .map(|l| l.model_id.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(req.model_id.as_str());
                let reason = if !request_model_is_auto(req) {
                    Some(if est_ctx > 0 && est_ctx < MIN_COMFORTABLE_FALLBACK_CTX {
                        format!(
                            "{prev_name} only fits ~{}K ctx on fallback T4 (<24K); switched to T4-optimal llama-server + {}",
                            est_ctx / 1024,
                            t4_spec.model_id
                        )
                    } else if est_ctx > 0 {
                        format!(
                            "{prev_name} lacks multi-slot KV headroom on fallback T4; switched to T4-optimal llama-server + {}",
                            t4_spec.model_id
                        )
                    } else {
                        format!(
                            "{prev_name} is incompatible with fallback T4 VRAM/precision; switched to T4-optimal llama-server + {}",
                            t4_spec.model_id
                        )
                    })
                } else {
                    None
                };
                adapted.engine = ColabServingEngine::LlamaServer;
                adapted.model_id = t4_spec.model_id;
                adapted.hf_repo = Some(t4_spec.hf_repo);
                adapted.hf_file = Some(t4_spec.hf_file);
                return (adapted, reason);
            }
        }
    }

    // Non-T4 fallback with non-auto model keeps the operator's requested checkpoint.
    (adapted, None)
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
    _allow_low_tier_fallback: bool,
) -> cli_bridge::ColabAssignBudget {
    if accel.is_tpu() {
        cli_bridge::ColabAssignBudget {
            accelerator: accel,
            high_mem,
            req_timeout_secs: Some(tpu_assign_req_timeout_secs(accel, tpu_in_cooldown, true)),
            // Single-shot 150s POST paired with parallel GET /tun/m/assignments polling
            // avoids 8-minute double-240s Google GFE 502 waits while adopting allocated
            // TPUs within ~12s of boot even if the POST socket hangs.
            assign_retries: Some(0),
        }
    } else {
        // Single direct GPU/CPU requests: fast-fail with COLAB_CLI_ASSIGN_RETRIES=1 and
        // COLAB_CLI_RETRY_BACKOFF=2 (applied by cli_bridge unless explicitly overridden by
        // user env vars) instead of google-colab-cli 0.8.1's 190s 3-retry default.
        cli_bridge::ColabAssignBudget {
            accelerator: accel,
            high_mem,
            req_timeout_secs: None,
            assign_retries: Some(1),
        }
    }
}

fn fallback_assign_budget(
    cand_accel: ColabAccelerator,
    cand_hm: bool,
    is_primary_target: bool,
    _allow_low_tier_fallback: bool,
) -> cli_bridge::ColabAssignBudget {
    if cand_accel.is_tpu() {
        let in_cd = is_tpu_in_capacity_cooldown(cand_accel);
        cli_bridge::ColabAssignBudget {
            accelerator: cand_accel,
            high_mem: cand_hm,
            req_timeout_secs: Some(tpu_assign_req_timeout_secs(
                cand_accel,
                in_cd,
                is_primary_target,
            )),
            assign_retries: Some(0),
        }
    } else {
        cli_bridge::ColabAssignBudget {
            accelerator: cand_accel,
            high_mem: cand_hm,
            req_timeout_secs: Some(60),
            // Parallel race waves always pass COLAB_CLI_ASSIGN_RETRIES=0 (unless the user
            // explicitly overrode it) so A100/H100 30s HTTP 503 timeouts fast-fail cleanly
            // instead of stalling for 190s.
            assign_retries: Some(0),
        }
    }
}

const PARALLEL_FALLBACK_WAVE_SIZE: usize = 3;
const PARALLEL_FALLBACK_BETTER_TIER_GRACE: Duration = Duration::from_secs(8);
const PARALLEL_FALLBACK_DRAIN_TIMEOUT: Duration = Duration::from_secs(6);
static RACE_WAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Rank a Colab accelerator tier for parallel fallback "keep the best, stop the rest"
/// selection (higher = better to keep).
fn colab_accelerator_keep_rank(
    accel: ColabAccelerator,
    high_mem: bool,
    requested: ColabAccelerator,
) -> u32 {
    if accel == requested {
        return 1000;
    }
    let hm = high_mem && accel.supports_high_mem();
    match (accel, hm) {
        (ColabAccelerator::H100, _) => 900,
        (ColabAccelerator::G4, _) => 880,
        (ColabAccelerator::A100, true) => 850,
        (ColabAccelerator::A100, false) => 800,
        (ColabAccelerator::TpuV6e1, _) => 780,
        (ColabAccelerator::L4, _) => 700,
        (ColabAccelerator::TpuV5e1, _) => 600,
        (ColabAccelerator::T4, true) => 500,
        (ColabAccelerator::T4, false) => 450,
        (ColabAccelerator::Cpu, true) => 200,
        (ColabAccelerator::Cpu, false) => 100,
    }
}

/// Group fallback candidates into bounded concurrent waves of at most
/// `PARALLEL_FALLBACK_WAVE_SIZE` (3), preserving priority order.
fn chunk_fallback_waves(
    candidates: &[(ColabAccelerator, bool)],
) -> Vec<Vec<(ColabAccelerator, bool)>> {
    candidates
        .chunks(PARALLEL_FALLBACK_WAVE_SIZE)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// Accelerators affected by the `google-colab-cli 0.8.1` 30s `POST /tun/m/assign` HTTP 503
/// timeout bug (`colabtools #6417` / `google-colab-cli #292`).
fn is_503_prone_accelerator(accel: ColabAccelerator) -> bool {
    matches!(accel, ColabAccelerator::A100 | ColabAccelerator::H100)
}

/// Reliable fast-provisioning accelerators that typically allocate in 3–8 seconds and are
/// raced concurrently alongside 503-prone `A100`/`H100` requests.
fn is_reliable_fast_accelerator(accel: ColabAccelerator) -> bool {
    matches!(
        accel,
        ColabAccelerator::L4
            | ColabAccelerator::TpuV6e1
            | ColabAccelerator::TpuV5e1
            | ColabAccelerator::G4
            | ColabAccelerator::T4
    )
}

/// Broadly available fast-provisioning accelerators (excluding entitlement-gated `G4`) used
/// as a guaranteed fast companion whenever `G4` is also raced alongside `A100`/`H100`.
fn is_broadly_available_fast_accelerator(accel: ColabAccelerator) -> bool {
    matches!(
        accel,
        ColabAccelerator::L4
            | ColabAccelerator::TpuV6e1
            | ColabAccelerator::TpuV5e1
            | ColabAccelerator::T4
    )
}

/// Build an initial parallel race wave for a 503-prone primary request (`A100`/`H100`) by
/// pairing the primary target (keep rank 1000) with up to 2 reliable fast-provisioning
/// fallback companions (`G4`, `L4`, `TpuV6e1`, `TpuV5e1`, `T4`).
///
/// Returns `None` when the primary is not 503-prone or no reliable companion is viable
/// (caller then executes the single direct request with `COLAB_CLI_ASSIGN_RETRIES=1`).
fn should_race_primary_on_503(accel: ColabAccelerator) -> bool {
    matches!(
        accel,
        ColabAccelerator::A100
            | ColabAccelerator::H100
            | ColabAccelerator::G4
            | ColabAccelerator::L4
    )
}

fn build_primary_503_race_wave(
    primary: (ColabAccelerator, bool),
    viable_fallbacks: &[(ColabAccelerator, bool)],
) -> Option<Vec<(ColabAccelerator, bool)>> {
    if !should_race_primary_on_503(primary.0) {
        return None;
    }
    let reliable: Vec<(ColabAccelerator, bool)> = viable_fallbacks
        .iter()
        .copied()
        .filter(|&(a, _)| a != primary.0 && is_reliable_fast_accelerator(a))
        .collect();
    if reliable.is_empty() {
        return None;
    }
    let mut wave = Vec::with_capacity(PARALLEL_FALLBACK_WAVE_SIZE);
    wave.push(primary);
    let first = reliable[0];
    wave.push(first);
    let second = if first.0 == ColabAccelerator::G4 {
        reliable
            .iter()
            .skip(1)
            .copied()
            .find(|&(a, _)| is_broadly_available_fast_accelerator(a))
            .or_else(|| reliable.get(1).copied())
    } else {
        reliable.get(1).copied()
    };
    if let Some(sec) = second {
        if !wave.contains(&sec) {
            wave.push(sec);
        }
    }
    Some(wave)
}

/// Group fallback candidates into bounded waves of at most `PARALLEL_FALLBACK_WAVE_SIZE` (3),
/// guaranteeing that any wave containing a 503-prone GPU (`A100`/`H100`) is paired with a
/// reliable fast-provisioning accelerator (`L4`, `TpuV6e1`, `TpuV5e1`, `G4`, `T4`) whenever
/// one remains in the queue.
fn arrange_fallback_waves_with_reliable_companions(
    candidates: &[(ColabAccelerator, bool)],
) -> Vec<Vec<(ColabAccelerator, bool)>> {
    if !candidates.iter().any(|&(a, _)| is_503_prone_accelerator(a)) {
        return chunk_fallback_waves(candidates);
    }
    let mut remaining: Vec<(ColabAccelerator, bool)> = candidates.to_vec();
    let mut waves = Vec::new();
    while !remaining.is_empty() {
        let take_n = remaining.len().min(PARALLEL_FALLBACK_WAVE_SIZE);
        let mut wave: Vec<(ColabAccelerator, bool)> = remaining.drain(..take_n).collect();
        let has_503_prone = wave.iter().any(|&(a, _)| is_503_prone_accelerator(a));
        if has_503_prone {
            let has_broad_fast = wave
                .iter()
                .any(|&(a, _)| is_broadly_available_fast_accelerator(a));
            let has_any_fast = wave.iter().any(|&(a, _)| is_reliable_fast_accelerator(a));
            if !has_any_fast {
                if let Some(pos) = remaining
                    .iter()
                    .position(|&(a, _)| is_reliable_fast_accelerator(a))
                {
                    let fast = remaining.remove(pos);
                    if wave.len() == PARALLEL_FALLBACK_WAVE_SIZE {
                        if let Some(evict_idx) =
                            wave.iter().rposition(|&(a, _)| is_503_prone_accelerator(a))
                        {
                            let evicted = wave.remove(evict_idx);
                            remaining.insert(0, evicted);
                        }
                    }
                    wave.push(fast);
                }
            } else if !has_broad_fast
                && wave
                    .iter()
                    .filter(|&&(a, _)| is_503_prone_accelerator(a))
                    .count()
                    >= 2
            {
                if let Some(pos) = remaining
                    .iter()
                    .position(|&(a, _)| is_broadly_available_fast_accelerator(a))
                {
                    let fast = remaining.remove(pos);
                    if let Some(evict_idx) =
                        wave.iter().rposition(|&(a, _)| is_503_prone_accelerator(a))
                    {
                        let evicted = wave.remove(evict_idx);
                        remaining.insert(0, evicted);
                    }
                    wave.push(fast);
                }
            }
        }
        waves.push(wave);
    }
    waves
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FallbackWaveWinner {
    /// Original index in `fallback_order` (deterministic tie-breaker).
    order_idx: usize,
    accelerator: ColabAccelerator,
    high_mem: bool,
    /// Isolated worker session name (empty if discovered only via post-wave `list_sessions`).
    worker_session_name: String,
    /// Isolated temporary worker config path (absent if discovered only via post-wave `list_sessions`).
    worker_config_path: Option<PathBuf>,
    /// Authoritative Colab server-side assignment endpoint ID.
    endpoint: String,
}

/// Select the single highest-ranked winner by `colab_accelerator_keep_rank`
/// (tie-breaking by earlier index in `fallback_order`), returning `(best, losers_to_stop)`.
fn select_best_wave_winner(
    mut winners: Vec<FallbackWaveWinner>,
    requested: ColabAccelerator,
) -> Option<(FallbackWaveWinner, Vec<FallbackWaveWinner>)> {
    if winners.is_empty() {
        return None;
    }
    winners.sort_by(|a, b| {
        let rank_a = colab_accelerator_keep_rank(a.accelerator, a.high_mem, requested);
        let rank_b = colab_accelerator_keep_rank(b.accelerator, b.high_mem, requested);
        rank_b.cmp(&rank_a).then_with(|| a.order_idx.cmp(&b.order_idx))
    });
    let best = winners.remove(0);
    Some((best, winners))
}

/// Decide whether still-running workers in a parallel fallback wave should be cancelled:
/// - Returns `true` immediately when the best winner so far already has rank
///   `>= max(keep_rank)` of all still-running workers in this wave.
/// - Grants `grace_window` (e.g. 8s) when a lower-ranked worker wins while a
///   higher-ranked worker is still running, returning `true` once `grace_window` elapses.
fn should_cancel_remaining_wave_workers(
    best_winner_rank: Option<u32>,
    still_running_ranks: &[u32],
    since_first_winner: Option<Duration>,
    grace_window: Duration,
) -> bool {
    let Some(best_rank) = best_winner_rank else {
        return false;
    };
    let Some(&max_running_rank) = still_running_ranks.iter().max() else {
        return false;
    };
    if best_rank >= max_running_rank {
        return true;
    }
    since_first_winner.is_some_and(|elapsed| elapsed >= grace_window)
}

fn build_wave_worker_session_name(base: &str, idx: usize) -> String {
    let suffix = format!("-r{idx}");
    let direct = format!("{base}{suffix}");
    if direct.len() <= 64 && validate_session_name(&direct).is_ok() {
        return direct;
    }
    let max_stem = 64usize.saturating_sub(suffix.len());
    let clipped: String = base.chars().take(max_stem).collect();
    let trimmed = clipped.trim_end_matches(['-', '.']);
    let safe_stem = if trimmed.is_empty() { "ai" } else { trimmed };
    let candidate = format!("{safe_stem}{suffix}");
    if candidate.len() <= 64 && validate_session_name(&candidate).is_ok() {
        candidate
    } else {
        format!("ai-personas{suffix}")
    }
}

fn looks_like_colab_endpoint_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s.len() <= 160
        && !s
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
}

fn read_endpoint_from_worker_config(config_path: &Path, session_name: &str) -> Option<String> {
    let bytes = read_private_file_capped(config_path, 512 * 1024, false).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let root = val.as_object()?;
    let entries = root
        .get("sessions")
        .and_then(Value::as_object)
        .unwrap_or(root);
    let extract_ep = |obj: &serde_json::Map<String, Value>| -> Option<String> {
        obj.get("endpoint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| looks_like_colab_endpoint_id(s))
            .map(str::to_owned)
    };
    if let Some(ep) = entries
        .get(session_name)
        .and_then(Value::as_object)
        .and_then(extract_ep)
    {
        return Some(ep);
    }
    entries
        .values()
        .filter_map(Value::as_object)
        .find_map(extract_ep)
}

fn remove_temp_config_and_lock(path: &Path) {
    let _ = fs::remove_file(path);
    let mut lock_os = path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let _ = fs::remove_file(PathBuf::from(lock_os));
}

struct WaveTempConfigsGuard {
    wave_cancel: Arc<AtomicBool>,
    paths: Vec<PathBuf>,
    poll_handle: Option<tokio::task::JoinHandle<Vec<ColabSessionEntry>>>,
}

impl Drop for WaveTempConfigsGuard {
    fn drop(&mut self) {
        self.wave_cancel.store(true, Ordering::Release);
        if let Some(ph) = self.poll_handle.take() {
            ph.abort();
        }
        for p in &self.paths {
            remove_temp_config_and_lock(p);
        }
    }
}

/// Immediately release an extra/losing Colab runtime allocated during a parallel
/// fallback wave. Stops directly via its isolated worker config when available,
/// falling back to adopt-and-stop in an ephemeral temporary config so the main
/// `colab-sessions.json` stays clean and zero VMs/CUs are leaked.
async fn stop_wave_extra_session(
    bin_str: String,
    auth_mode: ColabAuthMode,
    state_dir: PathBuf,
    endpoint: String,
    worker_session: Option<(PathBuf, String)>,
) {
    let _ = tokio::task::spawn_blocking(move || {
        let mut stopped = false;
        if let Some((worker_cfg, worker_name)) = worker_session {
            if !worker_name.is_empty() && worker_cfg.is_file() {
                match cli_bridge::stop_session(
                    Some(bin_str.as_str()),
                    auth_mode,
                    &worker_cfg,
                    &worker_name,
                ) {
                    Ok(_) => stopped = true,
                    Err(err) if is_session_already_gone_error(&err) => stopped = true,
                    Err(_) => {}
                }
            }
        }
        if stopped || !looks_like_colab_endpoint_id(&endpoint) {
            return;
        }
        let pid = std::process::id();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let seq = RACE_WAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_cfg = state_dir.join(format!("colab-race-stop-{pid}-{ts}-{seq}.json"));
        struct TmpCfgCleanup(PathBuf);
        impl Drop for TmpCfgCleanup {
            fn drop(&mut self) {
                remove_temp_config_and_lock(&self.0);
            }
        }
        let _cleanup = TmpCfgCleanup(tmp_cfg.clone());
        if write_file_atomic_private(&tmp_cfg, b"{}").is_err() {
            return;
        }
        let stop_sess_name = format!("colab-race-stop-{seq}");
        if cli_bridge::adopt_orphan_session(
            Some(bin_str.as_str()),
            auth_mode,
            &tmp_cfg,
            &stop_sess_name,
            &endpoint,
            None,
        )
        .is_ok()
        {
            let _ = cli_bridge::stop_session(
                Some(bin_str.as_str()),
                auth_mode,
                &tmp_cfg,
                &stop_sess_name,
            );
        }
    })
    .await;
}

/// Spawn a detached delayed (+20s) orphan sweep after a parallel fallback wave
/// to adopt-and-stop any losing wave VM that materialized on Google's backend
/// after its assign worker was cancelled or timed out.
#[allow(clippy::too_many_arguments)]
fn spawn_delayed_wave_orphan_sweep(
    bin_str: String,
    auth_mode: ColabAuthMode,
    state_dir: PathBuf,
    config_path: PathBuf,
    mut protected_endpoints: std::collections::HashSet<String>,
    kept_winner_endpoint: Option<String>,
    preserved_old_vm_name: Option<String>,
    wave_targets: Vec<(ColabAccelerator, bool)>,
) {
    if wave_targets.is_empty() {
        return;
    }
    if let Some(ep) = kept_winner_endpoint {
        if !ep.trim().is_empty() {
            protected_endpoints.insert(ep.trim().to_owned());
        }
    }
    let _ = std::thread::Builder::new()
        .name("colab-wave-orphan-sweep".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_secs(20));

            // Refresh protected endpoints from current on-disk state so we never
            // terminate a VM adopted or started after this wave completed.
            if let Some(live) = load_colab_state() {
                if let Some(ep) = live.colab_endpoint_id.as_deref().map(str::trim) {
                    if !ep.is_empty() {
                        protected_endpoints.insert(ep.to_owned());
                    }
                }
            }
            if let Some(pending) = load_pending_provision() {
                if let Some(ep) = pending.endpoint.as_deref().map(str::trim) {
                    if !ep.is_empty() {
                        protected_endpoints.insert(ep.to_owned());
                    }
                }
            }
            for local_entry in read_local_colab_session_entries(&config_path) {
                let ep = local_entry.endpoint.trim();
                if !ep.is_empty() {
                    protected_endpoints.insert(ep.to_owned());
                }
            }

            let mut sessions_opt: Option<Vec<ColabSessionEntry>> = None;
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                if let Ok(list) = cli_bridge::list_sessions(
                    Some(bin_str.as_str()),
                    auth_mode,
                    Some(&config_path),
                ) {
                    sessions_opt = Some(list);
                    break;
                }
            }
            let Some(sessions) = sessions_opt else {
                return;
            };

            for entry in sessions {
                let ep = entry.endpoint.trim();
                if !looks_like_colab_endpoint_id(ep)
                    || !is_entry_status_active(&entry)
                    || !entry.is_orphan
                    || protected_endpoints.contains(ep)
                    || preserved_old_vm_name
                        .as_deref()
                        .is_some_and(|n| entry.name == n)
                {
                    continue;
                }
                if !wave_targets
                    .iter()
                    .any(|&(a, hm)| session_matches_request(&entry, a, hm, true))
                {
                    continue;
                }
                let pid = std::process::id();
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                let seq = RACE_WAVE_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_cfg =
                    state_dir.join(format!("colab-race-delayed-{pid}-{ts}-{seq}.json"));
                struct DelayedTmpCleanup(PathBuf);
                impl Drop for DelayedTmpCleanup {
                    fn drop(&mut self) {
                        remove_temp_config_and_lock(&self.0);
                    }
                }
                let _cleanup = DelayedTmpCleanup(tmp_cfg.clone());
                if write_file_atomic_private(&tmp_cfg, b"{}").is_err() {
                    continue;
                }
                let stop_sess_name = format!("colab-race-stop-{seq}");
                if cli_bridge::adopt_orphan_session(
                    Some(bin_str.as_str()),
                    auth_mode,
                    &tmp_cfg,
                    &stop_sess_name,
                    ep,
                    None,
                )
                .is_ok()
                {
                    let _ = cli_bridge::stop_session(
                        Some(bin_str.as_str()),
                        auth_mode,
                        &tmp_cfg,
                        &stop_sess_name,
                    );
                }
            }
        });
}

enum FallbackWaveOutcome {
    Allocated {
        accelerator: ColabAccelerator,
        high_mem: bool,
        endpoint: String,
    },
    Unavailable {
        saw_412: bool,
        first_412_err: Option<String>,
        last_err: Option<String>,
    },
    Fatal(String),
    Cancelled,
}

/// Race a bounded wave (up to `PARALLEL_FALLBACK_WAVE_SIZE = 3`) of fallback Colab
/// accelerators in parallel using isolated per-worker config files, keeping the single
/// highest-ranked allocated runtime and immediately stopping every losing or late-allocated VM.
#[allow(clippy::too_many_arguments)]
async fn provision_fallback_wave<F>(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    state_dir: &Path,
    config_path: &Path,
    provision_session_name: &str,
    requested_accel: ColabAccelerator,
    allow_low_tier_fallback: bool,
    wave: &[(usize, ColabAccelerator, bool)],
    existing_endpoints: &std::collections::HashSet<String>,
    preserved_old_vm_name: Option<&str>,
    preserved_old_vm_endpoint: Option<&str>,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut F,
) -> FallbackWaveOutcome
where
    F: FnMut(ColabProgress),
{
    if wave.is_empty() {
        return FallbackWaveOutcome::Unavailable {
            saw_412: false,
            first_412_err: None,
            last_err: None,
        };
    }
    if cancel.load(Ordering::Acquire) {
        return FallbackWaveOutcome::Cancelled;
    }

    struct WaveWorkerOutcome {
        worker_idx: usize,
        order_idx: usize,
        accelerator: ColabAccelerator,
        high_mem: bool,
        worker_session_name: String,
        worker_config_path: PathBuf,
        result: Result<Option<String>, String>,
        cancelled_by_wave: bool,
    }

    struct RunningWorkerMeta {
        order_idx: usize,
        accelerator: ColabAccelerator,
        high_mem: bool,
        rank: u32,
        worker_session_name: String,
        worker_config_path: PathBuf,
        finished: bool,
        polled_winner_detected: bool,
    }

    let wave_cancel = Arc::new(AtomicBool::new(false));
    let mut guard = WaveTempConfigsGuard {
        wave_cancel: Arc::clone(&wave_cancel),
        paths: Vec::with_capacity(wave.len()),
        poll_handle: None,
    };

    let pid = std::process::id();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let wave_seq = RACE_WAVE_SEQ.fetch_add(1, Ordering::Relaxed);

    let mut running_meta: Vec<RunningWorkerMeta> = Vec::with_capacity(wave.len());
    for (worker_idx, &(order_idx, cand_accel, cand_hm)) in wave.iter().enumerate() {
        let worker_cfg_path =
            state_dir.join(format!("colab-race-{pid}-{ts}-{wave_seq}-{worker_idx}.json"));
        if let Err(err) = write_file_atomic_private(&worker_cfg_path, b"{}") {
            return FallbackWaveOutcome::Fatal(format!(
                "Failed initializing isolated Colab worker config: {err}"
            ));
        }
        guard.paths.push(worker_cfg_path.clone());
        let worker_session_name =
            build_wave_worker_session_name(provision_session_name, worker_idx);
        let rank = colab_accelerator_keep_rank(cand_accel, cand_hm, requested_accel);
        running_meta.push(RunningWorkerMeta {
            order_idx,
            accelerator: cand_accel,
            high_mem: cand_hm,
            rank,
            worker_session_name,
            worker_config_path: worker_cfg_path,
            finished: false,
            polled_winner_detected: false,
        });
    }

    if wave.len() > 1 {
        let wave_labels: Vec<&str> = wave
            .iter()
            .map(|&(_, a, hm)| a.short_label(hm))
            .collect();
        let includes_primary = wave.iter().any(|&(_, a, _)| a == requested_accel);
        let msg = if includes_primary {
            format!(
                "Racing {} Colab accelerators in parallel ({})…",
                wave.len(),
                wave_labels.join(", ")
            )
        } else {
            format!(
                "Racing {} fallback Colab accelerators in parallel: {}…",
                wave.len(),
                wave_labels.join(", ")
            )
        };
        emit_progress(
            on_progress,
            if includes_primary {
                "session"
            } else {
                "session_fallback"
            },
            msg,
            Some(0.28),
            None,
        );
    } else {
        let (_, cand_accel, cand_hm) = wave[0];
        emit_progress(
            on_progress,
            "session_fallback",
            format!(
                "Trying fallback Google Colab {} runtime '{}'…",
                cand_accel.display_label(cand_hm),
                provision_session_name
            ),
            Some(0.28),
            None,
        );
    }

    save_pending_provision(&PendingProvisionRecord {
        session_name: provision_session_name.to_owned(),
        endpoint: None,
        auth_mode,
        colab_binary: bin_str.to_owned(),
        started_unix: now_unix(),
        owner_pid: Some(std::process::id()),
    });

    let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel::<WaveWorkerOutcome>();
    for (worker_idx, meta) in running_meta.iter().enumerate() {
        let fb_budget = fallback_assign_budget(
            meta.accelerator,
            meta.high_mem,
            meta.accelerator == requested_accel,
            allow_low_tier_fallback,
        );
        let bin_w = bin_str.to_owned();
        let cfg_w = meta.worker_config_path.clone();
        let sess_w = meta.worker_session_name.clone();
        let wave_cancel_w = Arc::clone(&wave_cancel);
        let tx_w = done_tx.clone();
        let order_idx = meta.order_idx;
        let cand_accel = meta.accelerator;
        let cand_hm = meta.high_mem;

        tokio::task::spawn_blocking(move || {
            let res = cli_bridge::create_session_with_budget(
                Some(bin_w.as_str()),
                auth_mode,
                &cfg_w,
                &sess_w,
                fb_budget,
                Some(&wave_cancel_w),
            );
            let outcome = match res {
                Ok(out) => {
                    let ep = read_endpoint_from_worker_config(&cfg_w, &sess_w)
                        .or_else(|| {
                            let t = out.trim();
                            (looks_like_colab_endpoint_id(t) && t != sess_w).then(|| t.to_owned())
                        })
                        .or_else(|| {
                            cli_bridge::list_sessions(
                                Some(bin_w.as_str()),
                                auth_mode,
                                Some(&cfg_w),
                            )
                            .ok()
                            .and_then(|list| {
                                list.into_iter()
                                    .find(|s| {
                                        s.name == sess_w
                                            && looks_like_colab_endpoint_id(&s.endpoint)
                                    })
                                    .map(|s| s.endpoint.trim().to_owned())
                            })
                        });
                    WaveWorkerOutcome {
                        worker_idx,
                        order_idx,
                        accelerator: cand_accel,
                        high_mem: cand_hm,
                        worker_session_name: sess_w,
                        worker_config_path: cfg_w,
                        result: Ok(ep),
                        cancelled_by_wave: false,
                    }
                }
                Err(err) => {
                    // Catch an assignment that completed right as the child was cancelled/timed out.
                    if let Some(ep) = read_endpoint_from_worker_config(&cfg_w, &sess_w) {
                        WaveWorkerOutcome {
                            worker_idx,
                            order_idx,
                            accelerator: cand_accel,
                            high_mem: cand_hm,
                            worker_session_name: sess_w,
                            worker_config_path: cfg_w,
                            result: Ok(Some(ep)),
                            cancelled_by_wave: false,
                        }
                    } else {
                        let was_cancelled = wave_cancel_w.load(Ordering::Acquire);
                        WaveWorkerOutcome {
                            worker_idx,
                            order_idx,
                            accelerator: cand_accel,
                            high_mem: cand_hm,
                            worker_session_name: sess_w,
                            worker_config_path: cfg_w,
                            result: Err(err),
                            cancelled_by_wave: was_cancelled,
                        }
                    }
                }
            };
            let _ = tx_w.send(outcome);
        });
    }
    drop(done_tx);

    let mut winners: Vec<FallbackWaveWinner> = Vec::new();
    let mut succeeded_without_endpoint: Vec<(usize, ColabAccelerator, bool, String, PathBuf)> =
        Vec::new();
    let mut failures: Vec<(usize, ColabAccelerator, bool, String, bool)> = Vec::new();

    let best_rank_so_far = |wins: &[FallbackWaveWinner],
                            no_ep: &[(usize, ColabAccelerator, bool, String, PathBuf)]|
     -> Option<u32> {
        wins.iter()
            .map(|w| colab_accelerator_keep_rank(w.accelerator, w.high_mem, requested_accel))
            .chain(
                no_ep
                    .iter()
                    .map(|&(_, a, hm, _, _)| colab_accelerator_keep_rank(a, hm, requested_accel)),
            )
            .max()
    };

    let started = Instant::now();
    let mut first_winner_at: Option<Instant> = None;
    let mut wave_cancel_triggered_at: Option<Instant> = None;
    let mut grace_notice_emitted = false;
    let mut user_cancelled = false;
    let mut last_poll_at: Option<Instant> = None;
    let mut last_progress_secs: u64 = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let record_worker_outcome = |outcome: WaveWorkerOutcome,
                                     running_meta: &mut [RunningWorkerMeta],
                                     winners: &mut Vec<FallbackWaveWinner>,
                                     succeeded_without_endpoint: &mut Vec<(
        usize,
        ColabAccelerator,
        bool,
        String,
        PathBuf,
    )>,
                                     failures: &mut Vec<(
        usize,
        ColabAccelerator,
        bool,
        String,
        bool,
    )>,
                                     first_winner_at: &mut Option<Instant>| {
        if let Some(meta) = running_meta.get_mut(outcome.worker_idx) {
            meta.finished = true;
        }
        match outcome.result {
            Ok(Some(ep)) => {
                first_winner_at.get_or_insert_with(Instant::now);
                if let Some(existing) = winners.iter_mut().find(|w| w.endpoint == ep) {
                    if existing.worker_config_path.is_none() {
                        existing.worker_session_name = outcome.worker_session_name;
                        existing.worker_config_path = Some(outcome.worker_config_path);
                    }
                } else {
                    winners.push(FallbackWaveWinner {
                        order_idx: outcome.order_idx,
                        accelerator: outcome.accelerator,
                        high_mem: outcome.high_mem,
                        worker_session_name: outcome.worker_session_name,
                        worker_config_path: Some(outcome.worker_config_path),
                        endpoint: ep,
                    });
                }
            }
            Ok(None) => {
                first_winner_at.get_or_insert_with(Instant::now);
                succeeded_without_endpoint.push((
                    outcome.order_idx,
                    outcome.accelerator,
                    outcome.high_mem,
                    outcome.worker_session_name,
                    outcome.worker_config_path,
                ));
            }
            Err(err) => {
                failures.push((
                    outcome.order_idx,
                    outcome.accelerator,
                    outcome.high_mem,
                    err,
                    outcome.cancelled_by_wave,
                ));
            }
        }
    };

    loop {
        // Consume any completed parallel `list_sessions` poll (catches hung TPU/GPU POSTs).
        let maybe_poll_done = if guard.poll_handle.as_ref().is_some_and(|ph| ph.is_finished()) {
            if let Some(finished) = guard.poll_handle.take() {
                Some(finished.await.unwrap_or_default())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(polled_sessions) = maybe_poll_done {
            for entry in &polled_sessions {
                let ep = entry.endpoint.trim();
                if !looks_like_colab_endpoint_id(ep)
                    || !is_entry_status_active(entry)
                    || existing_endpoints.contains(ep)
                    || preserved_old_vm_endpoint == Some(ep)
                    || preserved_old_vm_name
                        .is_some_and(|n| !entry.is_orphan && entry.name == n)
                    || winners.iter().any(|w| w.endpoint == ep)
                {
                    continue;
                }
                if let Some(meta) = running_meta.iter_mut().find(|m| {
                    !m.finished
                        && !m.polled_winner_detected
                        && session_matches_request(entry, m.accelerator, m.high_mem, true)
                }) {
                    meta.polled_winner_detected = true;
                    first_winner_at.get_or_insert_with(Instant::now);
                    winners.push(FallbackWaveWinner {
                        order_idx: meta.order_idx,
                        accelerator: meta.accelerator,
                        high_mem: meta.high_mem,
                        worker_session_name: String::new(),
                        worker_config_path: None,
                        endpoint: ep.to_owned(),
                    });
                }
            }
            let best_rank = best_rank_so_far(&winners, &succeeded_without_endpoint);
            let still_running_ranks: Vec<u32> = running_meta
                .iter()
                .filter(|m| !m.finished && !m.polled_winner_detected)
                .map(|m| m.rank)
                .collect();
            let all_resolved = running_meta
                .iter()
                .all(|m| m.finished || m.polled_winner_detected);
            if ((all_resolved && !winners.is_empty())
                || should_cancel_remaining_wave_workers(
                    best_rank,
                    &still_running_ranks,
                    first_winner_at.map(|t| t.elapsed()),
                    PARALLEL_FALLBACK_BETTER_TIER_GRACE,
                ))
                && !wave_cancel.swap(true, Ordering::AcqRel)
            {
                wave_cancel_triggered_at = Some(Instant::now());
            }
        }

        tokio::select! {
            biased;
            maybe_outcome = done_rx.recv() => {
                match maybe_outcome {
                    Some(outcome) => {
                        record_worker_outcome(
                            outcome,
                            &mut running_meta,
                            &mut winners,
                            &mut succeeded_without_endpoint,
                            &mut failures,
                            &mut first_winner_at,
                        );
                        if !wave_cancel.load(Ordering::Acquire) {
                            let best_rank = best_rank_so_far(&winners, &succeeded_without_endpoint);
                            let still_running_ranks: Vec<u32> = running_meta
                                .iter()
                                .filter(|m| !m.finished && !m.polled_winner_detected)
                                .map(|m| m.rank)
                                .collect();
                            let all_resolved = running_meta
                                .iter()
                                .all(|m| m.finished || m.polled_winner_detected);
                            let any_unexited = running_meta.iter().any(|m| !m.finished);
                            if (all_resolved
                                && any_unexited
                                && (!winners.is_empty() || !succeeded_without_endpoint.is_empty()))
                                || should_cancel_remaining_wave_workers(
                                    best_rank,
                                    &still_running_ranks,
                                    first_winner_at.map(|t| t.elapsed()),
                                    PARALLEL_FALLBACK_BETTER_TIER_GRACE,
                                )
                            {
                                if !wave_cancel.swap(true, Ordering::AcqRel) {
                                    wave_cancel_triggered_at = Some(Instant::now());
                                }
                            } else if let Some(b_rank) = best_rank {
                                if !grace_notice_emitted && !still_running_ranks.is_empty() {
                                    let higher_labels: Vec<&str> = running_meta
                                        .iter()
                                        .filter(|m| {
                                            !m.finished
                                                && !m.polled_winner_detected
                                                && m.rank > b_rank
                                        })
                                        .map(|m| m.accelerator.short_label(m.high_mem))
                                        .collect();
                                    if !higher_labels.is_empty() {
                                        grace_notice_emitted = true;
                                        let win_label = winners
                                            .iter()
                                            .max_by_key(|w| {
                                                colab_accelerator_keep_rank(
                                                    w.accelerator,
                                                    w.high_mem,
                                                    requested_accel,
                                                )
                                            })
                                            .map(|w| w.accelerator.short_label(w.high_mem))
                                            .unwrap_or("fallback");
                                        emit_progress(
                                            on_progress,
                                            "session_fallback",
                                            format!(
                                                "Fallback {win_label} allocated; waiting up to {}s for higher-ranked {}…",
                                                PARALLEL_FALLBACK_BETTER_TIER_GRACE.as_secs(),
                                                higher_labels.join(", ")
                                            ),
                                            Some(0.29),
                                            None,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        break;
                    }
                }
            }
            _ = tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    user_cancelled = true;
                    if !wave_cancel.swap(true, Ordering::AcqRel) {
                        wave_cancel_triggered_at = Some(Instant::now());
                    }
                }
                if !wave_cancel.load(Ordering::Acquire) {
                    let best_rank = best_rank_so_far(&winners, &succeeded_without_endpoint);
                    let still_running_ranks: Vec<u32> = running_meta
                        .iter()
                        .filter(|m| !m.finished && !m.polled_winner_detected)
                        .map(|m| m.rank)
                        .collect();
                    let all_resolved = running_meta
                        .iter()
                        .all(|m| m.finished || m.polled_winner_detected);
                    let any_unexited = running_meta.iter().any(|m| !m.finished);
                    if ((all_resolved
                        && any_unexited
                        && (!winners.is_empty() || !succeeded_without_endpoint.is_empty()))
                        || should_cancel_remaining_wave_workers(
                            best_rank,
                            &still_running_ranks,
                            first_winner_at.map(|t| t.elapsed()),
                            PARALLEL_FALLBACK_BETTER_TIER_GRACE,
                        ))
                        && !wave_cancel.swap(true, Ordering::AcqRel)
                    {
                        wave_cancel_triggered_at = Some(Instant::now());
                    }
                }
                if wave_cancel_triggered_at
                    .is_some_and(|t| t.elapsed() >= PARALLEL_FALLBACK_DRAIN_TIMEOUT)
                {
                    break;
                }
                let elapsed_s = started.elapsed().as_secs();
                if !wave_cancel.load(Ordering::Acquire) && elapsed_s >= last_progress_secs + 10 {
                    last_progress_secs = elapsed_s;
                    let active_labels: Vec<&str> = running_meta
                        .iter()
                        .filter(|m| !m.finished)
                        .map(|m| m.accelerator.short_label(m.high_mem))
                        .collect();
                    if !active_labels.is_empty() {
                        emit_progress(
                            on_progress,
                            "session_fallback",
                            format!(
                                "Racing fallback Colab accelerators ({})… ({elapsed_s}s)",
                                active_labels.join(", ")
                            ),
                            Some(0.285),
                            None,
                        );
                    }
                }
                let has_pollable_worker = running_meta.iter().any(|m| {
                    !m.finished
                        && !m.polled_winner_detected
                        && (m.accelerator.is_tpu() || m.accelerator.is_gpu())
                });
                if !wave_cancel.load(Ordering::Acquire)
                    && has_pollable_worker
                    && elapsed_s >= 4
                    && guard.poll_handle.is_none()
                    && last_poll_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(6))
                {
                    last_poll_at = Some(Instant::now());
                    let bin_poll = bin_str.to_owned();
                    let cfg_poll = config_path.to_path_buf();
                    guard.poll_handle = Some(tokio::task::spawn_blocking(move || {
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

    if let Some(ph) = guard.poll_handle.take() {
        ph.abort();
    }

    // Drain any buffered worker outcomes that finished right at exit.
    while let Ok(outcome) = done_rx.try_recv() {
        record_worker_outcome(
            outcome,
            &mut running_meta,
            &mut winners,
            &mut succeeded_without_endpoint,
            &mut failures,
            &mut first_winner_at,
        );
    }

    // Re-check every worker's isolated config file to catch any endpoint written right before cancel.
    for meta in &running_meta {
        if let Some(ep) =
            read_endpoint_from_worker_config(&meta.worker_config_path, &meta.worker_session_name)
        {
            if let Some(existing) = winners.iter_mut().find(|w| w.endpoint == ep) {
                if existing.worker_config_path.is_none() {
                    existing.worker_session_name = meta.worker_session_name.clone();
                    existing.worker_config_path = Some(meta.worker_config_path.clone());
                }
            } else {
                winners.push(FallbackWaveWinner {
                    order_idx: meta.order_idx,
                    accelerator: meta.accelerator,
                    high_mem: meta.high_mem,
                    worker_session_name: meta.worker_session_name.clone(),
                    worker_config_path: Some(meta.worker_config_path.clone()),
                    endpoint: ep,
                });
            }
        }
    }

    // Check `cli_bridge::list_sessions` (retrying on transient errors) against `existing_endpoints`
    // to catch any late-allocated orphan endpoint from a worker that was just cancelled or timed out.
    let bin_sweep = bin_str.to_owned();
    let cfg_sweep = config_path.to_path_buf();
    let post_sessions = tokio::task::spawn_blocking(move || {
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(1500 * attempt as u64));
            }
            match cli_bridge::list_sessions(
                Some(bin_sweep.as_str()),
                auth_mode,
                Some(&cfg_sweep),
            ) {
                Ok(sessions) => return sessions,
                Err(_) if attempt < 2 => continue,
                Err(_) => return Vec::new(),
            }
        }
        Vec::new()
    })
    .await
    .unwrap_or_default();

    let mut delayed_protected = existing_endpoints.clone();
    if let Some(ep) = preserved_old_vm_endpoint {
        delayed_protected.insert(ep.to_owned());
    }
    let wave_targets: Vec<(ColabAccelerator, bool)> =
        wave.iter().map(|&(_, a, hm)| (a, hm)).collect();

    let mut extra_late_endpoints_to_stop: Vec<String> = Vec::new();
    for entry in &post_sessions {
        let ep = entry.endpoint.trim();
        if !looks_like_colab_endpoint_id(ep)
            || !is_entry_status_active(entry)
            || existing_endpoints.contains(ep)
            || preserved_old_vm_endpoint == Some(ep)
            || preserved_old_vm_name.is_some_and(|n| !entry.is_orphan && entry.name == n)
            || winners.iter().any(|w| w.endpoint == ep)
        {
            continue;
        }
        if let Some(pos) = succeeded_without_endpoint
            .iter()
            .position(|&(_, a, hm, _, _)| session_matches_request(entry, a, hm, true))
        {
            let (order_idx, accel, hm, w_sess, w_cfg) = succeeded_without_endpoint.remove(pos);
            winners.push(FallbackWaveWinner {
                order_idx,
                accelerator: accel,
                high_mem: hm,
                worker_session_name: w_sess,
                worker_config_path: Some(w_cfg),
                endpoint: ep.to_owned(),
            });
        } else if let Some(meta) = running_meta.iter().find(|m| {
            !winners
                .iter()
                .any(|w| w.accelerator == m.accelerator && w.high_mem == m.high_mem)
                && session_matches_request(entry, m.accelerator, m.high_mem, true)
        }) {
            winners.push(FallbackWaveWinner {
                order_idx: meta.order_idx,
                accelerator: meta.accelerator,
                high_mem: meta.high_mem,
                worker_session_name: String::new(),
                worker_config_path: None,
                endpoint: ep.to_owned(),
            });
        } else {
            extra_late_endpoints_to_stop.push(ep.to_owned());
        }
    }

    // On outer user cancellation, immediately stop EVERY allocated or late-appearing VM so zero CUs leak.
    if user_cancelled || cancel.load(Ordering::Acquire) {
        let mut seen_eps = std::collections::HashSet::<String>::new();
        let mut stop_handles = Vec::new();
        for w in winners {
            if !seen_eps.insert(w.endpoint.clone()) {
                continue;
            }
            let worker_sess = w.worker_config_path.map(|cfg| (cfg, w.worker_session_name));
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                w.endpoint,
                worker_sess,
            )));
        }
        for (_, _, _, w_sess, w_cfg) in succeeded_without_endpoint {
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                String::new(),
                Some((w_cfg, w_sess)),
            )));
        }
        for late_ep in extra_late_endpoints_to_stop {
            if !seen_eps.insert(late_ep.clone()) {
                continue;
            }
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                late_ep,
                None,
            )));
        }
        for h in stop_handles {
            let _ = h.await;
        }
        spawn_delayed_wave_orphan_sweep(
            bin_str.to_owned(),
            auth_mode,
            state_dir.to_path_buf(),
            config_path.to_path_buf(),
            delayed_protected,
            None,
            preserved_old_vm_name.map(ToOwned::to_owned),
            wave_targets,
        );
        return FallbackWaveOutcome::Cancelled;
    }

    // Record cooldowns ONLY for workers that explicitly failed capacity/timeout
    // (never cancelled-by-winner and never sibling-induced HTTP 412 session-cap collisions).
    for &(_, cand_accel, cand_hm, ref fb_err, cancelled_by_wave) in &failures {
        if cancelled_by_wave
            || is_session_limit_412_error(fb_err)
            || winners
                .iter()
                .any(|w| w.accelerator == cand_accel && w.high_mem == cand_hm)
        {
            continue;
        }
        if cand_accel.is_tpu() && is_explicit_tpu_capacity_error(fb_err) {
            record_tpu_capacity_failure(cand_accel);
        } else if cand_accel.is_gpu()
            && cand_accel.is_high_end()
            && cli_bridge::is_assign_capacity_or_timeout_error(fb_err)
        {
            record_gpu_fallback_capacity_failure(cand_accel, cand_hm);
        }
    }

    if let Some((best, losers)) = select_best_wave_winner(winners, requested_accel) {
        let mut distinct_extras = std::collections::HashSet::<String>::new();
        for l in &losers {
            if l.endpoint != best.endpoint {
                distinct_extras.insert(l.endpoint.clone());
            }
        }
        for ep in &extra_late_endpoints_to_stop {
            if ep != &best.endpoint {
                distinct_extras.insert(ep.clone());
            }
        }
        let extra_count = distinct_extras.len();
        if extra_count > 0 {
            let mut allocated_sorted: Vec<&FallbackWaveWinner> =
                std::iter::once(&best).chain(losers.iter()).collect();
            allocated_sorted.sort_by_key(|w| w.order_idx);
            let mut allocated_labels: Vec<String> = allocated_sorted
                .iter()
                .map(|w| w.accelerator.short_label(w.high_mem).to_owned())
                .collect();
            let extra_unmatched = extra_late_endpoints_to_stop
                .iter()
                .filter(|ep| {
                    ep.as_str() != best.endpoint.as_str()
                        && !losers.iter().any(|l| l.endpoint == **ep)
                })
                .count();
            if extra_unmatched > 0 {
                allocated_labels.push(if extra_unmatched == 1 {
                    "1 late runtime".to_owned()
                } else {
                    format!("{extra_unmatched} late runtimes")
                });
            }
            let vm_word = if extra_count == 1 { "VM" } else { "VMs" };
            emit_progress(
                on_progress,
                "session_fallback",
                format!(
                    "Multiple Colab runtimes allocated ({}); keeping best ({}) and stopping {extra_count} extra {vm_word}…",
                    allocated_labels.join(", "),
                    best.accelerator.short_label(best.high_mem),
                ),
                Some(0.30),
                None,
            );
        }

        // Adopt the best winner into the real `config_path` under `provision_session_name`
        // (falling back to the next-best winner only if adoption fails because the best vanished).
        let mut ranked_candidates = Vec::with_capacity(1 + losers.len());
        ranked_candidates.push(best);
        ranked_candidates.extend(losers);

        let mut adopted: Option<FallbackWaveWinner> = None;
        let mut to_stop_winners: Vec<FallbackWaveWinner> = Vec::new();
        let mut adopt_error: Option<String> = None;

        for cand in ranked_candidates {
            if adopted.is_some() || cancel.load(Ordering::Acquire) {
                to_stop_winners.push(cand);
                continue;
            }
            save_pending_provision(&PendingProvisionRecord {
                session_name: provision_session_name.to_owned(),
                endpoint: Some(cand.endpoint.clone()),
                auth_mode,
                colab_binary: bin_str.to_owned(),
                started_unix: now_unix(),
                owner_pid: Some(std::process::id()),
            });
            let bin_ad = bin_str.to_owned();
            let cfg_ad = config_path.to_path_buf();
            let sess_ad = provision_session_name.to_owned();
            let ep_ad = cand.endpoint.clone();
            match run_cancellable_blocking_task(
                cancel,
                "adopting winning Colab fallback session",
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
                Ok(Ok(adopted_ep)) => {
                    let mut winner = cand;
                    winner.endpoint = adopted_ep;
                    adopted = Some(winner);
                }
                Ok(Err(err)) => {
                    adopt_error = Some(err);
                    to_stop_winners.push(cand);
                }
                Err(_) => {
                    to_stop_winners.push(cand);
                }
            }
        }

        // Immediately stop EVERY losing session + late-allocated orphan concurrently.
        let mut stop_seen_eps = std::collections::HashSet::<String>::new();
        if let Some(ref kept) = adopted {
            stop_seen_eps.insert(kept.endpoint.clone());
        }
        let mut stop_handles = Vec::new();
        for loser in to_stop_winners {
            if !stop_seen_eps.insert(loser.endpoint.clone()) {
                continue;
            }
            let worker_sess = loser
                .worker_config_path
                .map(|cfg| (cfg, loser.worker_session_name));
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                loser.endpoint,
                worker_sess,
            )));
        }
        for (_, _, _, w_sess, w_cfg) in succeeded_without_endpoint {
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                String::new(),
                Some((w_cfg, w_sess)),
            )));
        }
        for late_ep in extra_late_endpoints_to_stop {
            if !stop_seen_eps.insert(late_ep.clone()) {
                continue;
            }
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                late_ep,
                None,
            )));
        }
        for h in stop_handles {
            let _ = h.await;
        }

        if cancel.load(Ordering::Acquire) {
            if let Some(kept) = adopted {
                stop_wave_extra_session(
                    bin_str.to_owned(),
                    auth_mode,
                    state_dir.to_path_buf(),
                    kept.endpoint,
                    Some((config_path.to_path_buf(), provision_session_name.to_owned())),
                )
                .await;
            }
            spawn_delayed_wave_orphan_sweep(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                config_path.to_path_buf(),
                delayed_protected,
                None,
                preserved_old_vm_name.map(ToOwned::to_owned),
                wave_targets,
            );
            return FallbackWaveOutcome::Cancelled;
        }

        if let Some(kept) = adopted {
            if wave.len() > 1 || wave_cancel.load(Ordering::Acquire) {
                spawn_delayed_wave_orphan_sweep(
                    bin_str.to_owned(),
                    auth_mode,
                    state_dir.to_path_buf(),
                    config_path.to_path_buf(),
                    delayed_protected,
                    Some(kept.endpoint.clone()),
                    preserved_old_vm_name.map(ToOwned::to_owned),
                    wave_targets,
                );
            }
            clear_tpu_capacity_cooldown(kept.accelerator);
            clear_gpu_fallback_cooldown(kept.accelerator, kept.high_mem);
            return FallbackWaveOutcome::Allocated {
                accelerator: kept.accelerator,
                high_mem: kept.high_mem,
                endpoint: kept.endpoint,
            };
        }

        spawn_delayed_wave_orphan_sweep(
            bin_str.to_owned(),
            auth_mode,
            state_dir.to_path_buf(),
            config_path.to_path_buf(),
            delayed_protected,
            None,
            preserved_old_vm_name.map(ToOwned::to_owned),
            wave_targets,
        );
        return FallbackWaveOutcome::Unavailable {
            saw_412: false,
            first_412_err: None,
            last_err: adopt_error,
        };
    }

    // Zero winners in this wave: clean up any unrecognized newly appeared endpoints.
    if !extra_late_endpoints_to_stop.is_empty() || !succeeded_without_endpoint.is_empty() {
        let mut stop_seen_eps = std::collections::HashSet::<String>::new();
        let mut stop_handles = Vec::new();
        for (_, _, _, w_sess, w_cfg) in succeeded_without_endpoint {
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                String::new(),
                Some((w_cfg, w_sess)),
            )));
        }
        for late_ep in extra_late_endpoints_to_stop {
            if !stop_seen_eps.insert(late_ep.clone()) {
                continue;
            }
            stop_handles.push(tokio::spawn(stop_wave_extra_session(
                bin_str.to_owned(),
                auth_mode,
                state_dir.to_path_buf(),
                late_ep,
                None,
            )));
        }
        for h in stop_handles {
            let _ = h.await;
        }
    }
    if wave.len() > 1 || wave_cancel.load(Ordering::Acquire) {
        spawn_delayed_wave_orphan_sweep(
            bin_str.to_owned(),
            auth_mode,
            state_dir.to_path_buf(),
            config_path.to_path_buf(),
            delayed_protected,
            None,
            preserved_old_vm_name.map(ToOwned::to_owned),
            wave_targets,
        );
    }

    let mut saw_412 = false;
    let mut first_412_err: Option<String> = None;
    let mut last_err: Option<String> = None;
    for (_, _, _, fb_err, cancelled_by_wave) in failures {
        if cancelled_by_wave {
            continue;
        }
        if is_session_limit_412_error(&fb_err) {
            saw_412 = true;
            if first_412_err.is_none() {
                first_412_err = Some(fb_err.clone());
            }
            last_err = Some(fb_err);
            continue;
        }
        if !cli_bridge::is_assign_capacity_or_timeout_error(&fb_err) {
            return FallbackWaveOutcome::Fatal(fb_err);
        }
        last_err = Some(fb_err);
    }

    FallbackWaveOutcome::Unavailable {
        saw_412,
        first_412_err,
        last_err,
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
        let maybe_poll_done = if drop_guard
            .poll_handle
            .as_ref()
            .is_some_and(|ph| ph.is_finished())
        {
            if let Some(finished) = drop_guard.poll_handle.take() {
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

/// Stop a previous Colab session by name and guarantee teardown of its underlying
/// `old_endpoint_id` (when known and different from `new_endpoint_id`).
///
/// 1. When `old_session_name` is provided (and differs from `active_session_name`),
///    attempts `colab stop -s <old_session_name>` first.
/// 2. If `old_endpoint_id` is known and differs from `new_endpoint_id`:
///    - If stopping by name was skipped or returned an error (even a "Session '<name>'
///      not found" error, since the local store entry may have been overwritten or lost
///      while the remote VM remains orphaned as `[?] <old_endpoint_id>`), invokes
///      `colab stop -s <old_endpoint_id>` directly.
///    - Otherwise, when `verify_via_list` is true (or `pre_fetched_sessions` is supplied),
///      checks whether `old_endpoint_id` is still reported active in `colab sessions`
///      (for example as an orphaned `[?] <old_endpoint_id>`), and if so invokes
///      `colab stop -s <old_endpoint_id>` directly.
#[allow(clippy::too_many_arguments)]
async fn stop_colab_session_with_endpoint_fallback(
    bin_str: &str,
    auth_mode: ColabAuthMode,
    config_path: &Path,
    old_session_name: Option<&str>,
    old_endpoint_id: Option<&str>,
    active_session_name: Option<&str>,
    new_endpoint_id: Option<&str>,
    pre_fetched_sessions: Option<&Result<Vec<ColabSessionEntry>, String>>,
    verify_via_list: bool,
    cancel: &Arc<AtomicBool>,
) -> Result<Result<(), String>, String> {
    let target_name = old_session_name
        .map(str::trim)
        .filter(|&n| !n.is_empty() && active_session_name != Some(n));
    let target_ep = old_endpoint_id
        .map(str::trim)
        .filter(|&ep| looks_like_colab_endpoint_id(ep) && new_endpoint_id.map(str::trim) != Some(ep));

    if target_name.is_none() && target_ep.is_none() {
        return Ok(Ok(()));
    }

    let mut name_stop_attempted = false;
    let mut name_stop_err: Option<String> = None;

    if let Some(name) = target_name {
        name_stop_attempted = true;
        match stop_colab_session_by_name_cancellable(bin_str, auth_mode, config_path, name, cancel)
            .await?
        {
            Ok(_) => {}
            Err(err) => {
                name_stop_err = Some(err);
            }
        }
    }

    let Some(ep) = target_ep else {
        return match name_stop_err {
            None => Ok(Ok(())),
            Some(err) if is_session_already_gone_error(&err) => Ok(Ok(())),
            Some(err) => Ok(Err(err)),
        };
    };

    let mut need_ep_stop = false;
    let mut ep_confirmed_gone = false;

    if !name_stop_attempted {
        if let Some(list_res) = pre_fetched_sessions {
            match list_res {
                Ok(list) => {
                    if list
                        .iter()
                        .any(|s| s.endpoint.trim() == ep && is_entry_status_active(s))
                    {
                        need_ep_stop = true;
                    } else {
                        ep_confirmed_gone = true;
                    }
                }
                Err(_) => {
                    need_ep_stop = true;
                }
            }
        } else if verify_via_list {
            let bin_l = bin_str.to_owned();
            let cfg_l = config_path.to_path_buf();
            let list_res =
                run_blocking_cancellable(cancel, "verifying previous Colab session", move || {
                    Ok(cli_bridge::list_sessions(
                        Some(bin_l.as_str()),
                        auth_mode,
                        Some(&cfg_l),
                    ))
                })
                .await?;
            match list_res {
                Ok(list) => {
                    if list
                        .iter()
                        .any(|s| s.endpoint.trim() == ep && is_entry_status_active(s))
                    {
                        need_ep_stop = true;
                    } else {
                        ep_confirmed_gone = true;
                    }
                }
                Err(_) => {
                    need_ep_stop = true;
                }
            }
        } else {
            need_ep_stop = true;
        }
    } else if name_stop_err.is_some() {
        if target_name != Some(ep) {
            need_ep_stop = true;
        }
    } else if pre_fetched_sessions.is_some() || verify_via_list {
        let still_active = if let Some(list_res) = pre_fetched_sessions {
            match list_res {
                Ok(list) => list
                    .iter()
                    .any(|s| s.endpoint.trim() == ep && is_entry_status_active(s)),
                Err(_) => false,
            }
        } else {
            let bin_l = bin_str.to_owned();
            let cfg_l = config_path.to_path_buf();
            let list_res =
                run_blocking_cancellable(cancel, "verifying previous Colab session", move || {
                    Ok(cli_bridge::list_sessions(
                        Some(bin_l.as_str()),
                        auth_mode,
                        Some(&cfg_l),
                    ))
                })
                .await?;
            match list_res {
                Ok(list) => list
                    .iter()
                    .any(|s| s.endpoint.trim() == ep && is_entry_status_active(s)),
                Err(_) => false,
            }
        };
        if still_active {
            need_ep_stop = true;
        }
    }

    if ep_confirmed_gone {
        return Ok(Ok(()));
    }

    if !need_ep_stop {
        return match name_stop_err {
            None => Ok(Ok(())),
            Some(err) if is_session_already_gone_error(&err) => Ok(Ok(())),
            Some(err) => Ok(Err(err)),
        };
    }

    match stop_colab_session_by_name_cancellable(bin_str, auth_mode, config_path, ep, cancel)
        .await?
    {
        Ok(_) => Ok(Ok(())),
        Err(ep_err) if is_session_already_gone_error(&ep_err) => Ok(Ok(())),
        Err(ep_err) => {
            if let Some(prev_err) = name_stop_err {
                if !is_session_already_gone_error(&prev_err) {
                    return Ok(Err(format!(
                        "{prev_err}; endpoint stop '{ep}' also failed: {ep_err}"
                    )));
                }
            }
            Ok(Err(ep_err))
        }
    }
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
    allow_fallback_model_reselect: bool,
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
        allow_fallback_model_reselect: req.allow_fallback_model_reselect,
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

async fn restart_local_kernel_proxy_fast<F>(
    state: &mut ManagedColabState,
    req: &ColabStartRequest,
    on_progress: &mut F,
    cancel: &Arc<AtomicBool>,
) -> Result<ManagedColabState, String>
where
    F: FnMut(ColabProgress),
{
    let raw_state_dir =
        super::state_dir().ok_or("Could not resolve colab-cli state directory.")?;
    let state_dir = absolutize_path(&raw_state_dir)?;
    let key_path = server_key_path().ok_or("Could not resolve colab-cli key path.")?;
    let api_key =
        load_server_key().ok_or("Managed Colab server key unavailable for proxy reload.")?;
    let log_path = bridge_log_path().ok_or("Could not resolve colab-cli bridge log path.")?;
    let config_path = if !state.colab_config_path.trim().is_empty() {
        absolutize_path(Path::new(state.colab_config_path.trim()))?
    } else {
        let raw_cfg = super::sessions_config_path()
            .ok_or("Could not resolve colab-cli sessions config path.")?;
        absolutize_path(&raw_cfg)?
    };
    let colab_bin_override = (!state.colab_binary.trim().is_empty()
        && Path::new(state.colab_binary.trim()).exists())
    .then(|| state.colab_binary.trim().to_owned())
    .or_else(|| req.colab_binary.clone());
    let (colab_bin, colab_python) = run_blocking_cancellable(
        cancel,
        "locating Colab CLI Python interpreter",
        move || {
            let raw_bin = cli_bridge::ensure_colab_binary(colab_bin_override.as_deref())?;
            let bin = absolutize_path(&raw_bin)?;
            let raw_py = cli_bridge::find_colab_python(&bin).ok_or_else(|| {
                format!(
                    "Could not locate Python interpreter alongside Colab CLI ({}).",
                    bin.display()
                )
            })?;
            let py = absolutize_path(&raw_py)?;
            Ok((bin, py))
        },
    )
    .await?;

    let proxy_script = absolutize_path(&ensure_kernel_proxy_script(&state_dir)?)?;

    emit_progress(
        on_progress,
        "bridge_proxy",
        format!(
            "Updating local Jupyter kernel proxy on 127.0.0.1:{} (keeping Colab VM warm)…",
            state.port
        ),
        Some(0.85),
        None,
    );

    let port = state.port;
    let prior_snapshot = state.clone();
    let _ = run_blocking_cancellable(
        cancel,
        "stopping outdated local Colab kernel proxy",
        move || Ok(stop_local_bridge_processes(Some(port), Some(&prior_snapshot))),
    )
    .await?;
    wait_for_port_available(port, Some(cancel)).await?;

    let proxy_child = spawn_kernel_proxy(
        &colab_python,
        &colab_bin,
        &proxy_script,
        state.auth_mode,
        &config_path,
        &state.colab_session_name,
        state.colab_endpoint_id.as_deref(),
        &key_path,
        port,
        state.remote_port,
        state.parallel_slots.clamp(2, 16),
        &state.model_id,
        &log_path,
        false,
        true,
        Some(std::process::id()),
        req.auto_stop_on_exit,
    )?;
    let mut child_guard = BridgeChildGuard::new(proxy_child);
    state.bridge_pid = child_guard.pid();
    state.proxy_script_sha256 = Some(compiled_kernel_proxy_sha256());
    state.started_unix = now_unix();
    state.status = "starting".into();
    state.bootstrap_stage = Some("Starting bridge".into());
    if can_own_state(state.owner_pid, std::process::id()) {
        state.owner_pid = Some(std::process::id());
        state.auto_stop_on_exit = req.auto_stop_on_exit;
    }
    save_colab_state(state)?;

    let probe_client = colab_probe_http_client()
        .ok_or_else(|| "Failed initializing Colab bridge health client".to_owned())?;
    let health_url = format!("http://127.0.0.1:{port}/health");
    let models_url = format!("http://127.0.0.1:{port}/v1/models");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut verified = false;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        check_cancelled(cancel, "verifying updated Colab kernel proxy")?;
        if let Ok(Some(exit)) = child_guard.try_wait() {
            return Err(format!(
                "Updated Colab kernel proxy exited prematurely ({exit})"
            ));
        }
        let req_timeout = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(500), Duration::from_secs(12));
        match check_authenticated_models(probe_client, &models_url, &api_key, req_timeout).await {
            ModelsCheckOutcome::Ready(served_models) => {
                if served_models_match(&served_models, &state.model_id, state.engine) {
                    verified = true;
                    break;
                }
                last_err = format!(
                    "/v1/models did not list expected model '{}'",
                    state.model_id
                );
            }
            ModelsCheckOutcome::Unauthorized(code) => {
                return Err(format!("Updated kernel proxy returned HTTP {code}"));
            }
            ModelsCheckOutcome::NotReady(err) => {
                last_err = err;
                if last_err.contains("HTTP 503") {
                    if let Ok(resp) = probe_client
                        .get(&health_url)
                        .timeout(Duration::from_secs(4))
                        .send()
                        .await
                    {
                        let code = resp.status().as_u16();
                        if let Ok(body) = resp.text().await {
                            let trimmed = body.trim();
                            if !trimmed.is_empty() {
                                let scrubbed = if api_key.is_empty() {
                                    trimmed.to_owned()
                                } else {
                                    trimmed.replace(&api_key, "[REDACTED]")
                                };
                                let snippet: String = scrubbed.chars().take(280).collect();
                                last_err = format!("/health returned HTTP {code}: {snippet}");
                            }
                        }
                    }
                }
            }
        }
        sleep_cancellable(
            Duration::from_millis(200),
            cancel,
            "verifying updated Colab kernel proxy",
        )
        .await?;
    }
    if !verified {
        return Err(if last_err.is_empty() {
            "Timed out verifying updated Colab kernel proxy".into()
        } else {
            last_err
        });
    }

    state.status = "running".into();
    state.bootstrap_stage = None;
    save_colab_state(state)?;

    if let Some(mut child) = child_guard.disarm() {
        let _ = std::thread::Builder::new()
            .name("colab-bridge-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }

    emit_progress(
        on_progress,
        "ready",
        format!(
            "Google Colab ready (updated proxy) · {} on {} at {}.",
            state.model_id,
            state.accelerator.short_label(state.high_mem),
            state.endpoint_base
        ),
        Some(1.0),
        None,
    );
    Ok(state.clone())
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
    if (current.healthy || current.busy_but_alive) && current.managed {
        if let Some(mut state) = current.managed_state {
            if managed_state_matches_request(&state, req) {
                if state.bridge_kind == ColabBridgeKind::KernelProxy
                    && !kernel_proxy_script_matches_compiled(&state)
                {
                    if let Ok(restarted) = restart_local_kernel_proxy_fast(
                        &mut state,
                        req,
                        &mut on_progress,
                        &cancel,
                    )
                    .await
                    {
                        return Ok(restarted);
                    }
                } else {
                    let mut dirty = false;
                    let my_pid = std::process::id();
                    if can_own_state(state.owner_pid, my_pid) {
                        if state.owner_pid != Some(my_pid) {
                            state.owner_pid = Some(my_pid);
                            dirty = true;
                        }
                        if state.auto_stop_on_exit != req.auto_stop_on_exit {
                            state.auto_stop_on_exit = req.auto_stop_on_exit;
                            dirty = true;
                        }
                    }
                    if state.bootstrap_stage.is_some() {
                        state.bootstrap_stage = None;
                        dirty = true;
                    }
                    if dirty {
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

    // 4. Refresh Colab compute unit usage asynchronously off the critical startup path
    //    (mid-bootstrap and post-start background usage polls also refresh live CU/hr).
    emit_progress(
        &mut on_progress,
        "auth",
        "Google Colab authentication verified.",
        Some(0.10),
        account_email
            .as_ref()
            .map(|email| format!("Signed in as {email}")),
    );
    // Remember the prior managed bridge (if any) before teardown/re-provisioning so a
    // restart on the same Colab VM keeps the VM's true start time and can re-attach
    // cleanly if the remote inference server is still warm.
    let prior_state = load_colab_state();
    let prior_hw_matches_req = prior_state
        .as_ref()
        .is_none_or(|p| p.accelerator == req.accelerator && p.high_mem == high_mem);
    let cached_usage = current_live_usage_snapshot();
    {
        let bin_for_usage = colab_bin.to_string_lossy().into_owned();
        let usage_hw_matches = prior_hw_matches_req;
        let _bg_usage = tokio::task::spawn_blocking(move || {
            if let Ok(u) = cli_bridge::probe_usage(Some(bin_for_usage.as_str()), auth_mode) {
                record_live_usage_snapshot(
                    Some(u.balance_compute_units),
                    usage_hw_matches.then_some(u.consumption_rate_hourly),
                    Some(u.active_assignments),
                );
            }
        });
    }
    let mut cu_balance_snapshot = cached_usage
        .balance_cu
        .or_else(|| prior_state.as_ref().and_then(|p| p.cu_balance_snapshot));
    let pre_probe_live_cu_rate = cached_usage
        .rate_hourly
        .filter(|r| {
            cached_usage.active_assignments.is_none_or(|n| n <= 1) && r.is_finite() && *r > 0.0
        })
        .or_else(|| {
            prior_state
                .as_ref()
                .filter(|p| p.cu_rate_is_live)
                .and_then(|p| p.cu_rate_hourly)
                .filter(|r| r.is_finite() && *r > 0.0)
        });
    // Start with the assigned tier's reference rate (`cu_rate_is_live = false`) so
    // mid-bootstrap / post-start background `colab usage` confirms the fresh live burn rate.
    let mut cu_rate_is_live = false;
    let mut cu_rate_hourly = Some(req.accelerator.ref_cu_per_hour(high_mem));

    // 5. Resolve serving engine, model spec, context window, and parallel slots BEFORE
    //    stopping or provisioning any billable remote Colab VM.
    let mut launch = resolve_colab_launch(req, high_mem, &mut on_progress, &cancel).await?;
    let original_req_model_id = launch.model_id.clone();
    let mut adapted_from_model_id: Option<String> = None;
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
    let list_sessions_res =
        run_blocking_cancellable(&cancel, "listing Colab sessions", move || {
            Ok(cli_bridge::list_sessions(
                Some(bin_for_list.as_str()),
                auth_mode,
                Some(&cfg_clone),
            ))
        })
        .await?;
    let (mut existing_sessions, list_sessions_failed) = match list_sessions_res {
        Ok(sessions) => (sessions, false),
        Err(err) => {
            emit_progress(
                &mut on_progress,
                "session",
                format!(
                    "Colab session listing failed or timed out; falling back to local session state for '{session_name}'…"
                ),
                Some(0.19),
                Some(err),
            );
            (Vec::new(), true)
        }
    };
    let prior_bridge_alive = prior_state
        .as_ref()
        .is_some_and(|p| bridge_process_alive(p.bridge_pid, p.bridge_kind));
    merge_local_session_fallbacks(
        &mut existing_sessions,
        &config_path,
        prior_state.as_ref(),
        list_sessions_failed,
        prior_bridge_alive,
        current_live_usage_snapshot().active_assignments,
    );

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
            .find(|s| {
                session_name_matches(&s.name, &session_name)
                    && adoptable_orphan
                        .as_ref()
                        .is_none_or(|orphan| orphan.endpoint.trim() != s.endpoint.trim())
            })
            .cloned()
    } else {
        None
    };

    // Capture the prior endpoint ID(s) BEFORE any provisioning so VM switches can
    // guarantee endpoint-ID-backed teardown even if `colab-sessions.json` is
    // overwritten or `colab sessions` flakes.
    let same_name_mismatched_endpoint: Option<String> = same_name_mismatched_entry
        .as_ref()
        .map(|e| e.endpoint.trim().to_owned())
        .filter(|ep| looks_like_colab_endpoint_id(ep));
    let prior_state_live_endpoint: Option<String> = prior_state
        .as_ref()
        .filter(|p| is_prior_state_potentially_live(p))
        .and_then(|p| p.colab_endpoint_id.as_deref())
        .map(str::trim)
        .filter(|&ep| looks_like_colab_endpoint_id(ep))
        .map(str::to_owned);
    let prior_endpoint_id: Option<String> = same_name_mismatched_endpoint
        .clone()
        .or_else(|| prior_state_live_endpoint.clone());
    let mut stopped_prior_endpoints: Vec<String> = Vec::new();

    struct ProvisionedVmRollbackGuard {
        armed: bool,
        colab_bin: String,
        auth_mode: ColabAuthMode,
        config_path: PathBuf,
        session_name: String,
        endpoint_id: Option<String>,
        port: u16,
    }
    impl ProvisionedVmRollbackGuard {
        fn new_disarmed(
            colab_bin: String,
            auth_mode: ColabAuthMode,
            config_path: PathBuf,
            session_name: String,
            port: u16,
        ) -> Self {
            Self {
                armed: false,
                colab_bin,
                auth_mode,
                config_path,
                session_name,
                endpoint_id: None,
                port,
            }
        }
        fn arm(&mut self, session_name: String, endpoint_id: Option<String>) {
            self.session_name = session_name;
            if endpoint_id.is_some() {
                self.endpoint_id = endpoint_id;
            }
            self.armed = true;
        }
        fn set_endpoint_id(&mut self, endpoint_id: Option<String>) {
            if endpoint_id.is_some() {
                self.endpoint_id = endpoint_id;
            }
        }
        fn disarm(&mut self) {
            self.armed = false;
        }
    }
    impl Drop for ProvisionedVmRollbackGuard {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            let run_cleanup = || {
                let _critical = crate::process_control::enter_critical_cleanup();
                // Always clean up any local/orphaned Colab bridge on `self.port` before
                // removing `server.key` so rollback never leaves an old proxy returning HTTP 401.
                let _ = stop_local_bridge_processes(Some(self.port), None);
                let name_stop_res = cli_bridge::stop_session(
                    Some(self.colab_bin.as_str()),
                    self.auth_mode,
                    &self.config_path,
                    &self.session_name,
                );
                let stop_ok = match name_stop_res {
                    Ok(_) => true,
                    Err(err) => {
                        if let Some(ep) = self
                            .endpoint_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|ep| looks_like_colab_endpoint_id(ep))
                        {
                            match cli_bridge::stop_session(
                                Some(self.colab_bin.as_str()),
                                self.auth_mode,
                                &self.config_path,
                                ep,
                            ) {
                                Ok(_) => true,
                                Err(_) => {
                                    const ROLLBACK_SESSION: &str = "colab-rollback-cleanup";
                                    match cli_bridge::adopt_orphan_session(
                                        Some(self.colab_bin.as_str()),
                                        self.auth_mode,
                                        &self.config_path,
                                        ROLLBACK_SESSION,
                                        ep,
                                        None,
                                    ) {
                                        Ok(_) => match cli_bridge::stop_session(
                                            Some(self.colab_bin.as_str()),
                                            self.auth_mode,
                                            &self.config_path,
                                            ROLLBACK_SESSION,
                                        ) {
                                            Ok(_) => true,
                                            Err(e2) => is_session_already_gone_error(&e2),
                                        },
                                        Err(e_adopt) => is_session_already_gone_error(&e_adopt),
                                    }
                                }
                            }
                        } else {
                            is_session_already_gone_error(&err)
                        }
                    }
                };
                if stop_ok {
                    remove_colab_state();
                    remove_server_key();
                    remove_pending_provision();
                } else if let Some(mut st) = load_colab_state() {
                    if st.colab_session_name == self.session_name {
                        st.bridge_pid = 0;
                        st.status = "rollback_failed".into();
                        st.bootstrap_stage = None;
                        let _ = save_colab_state(&st);
                    }
                }
            };
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    tokio::task::block_in_place(run_cleanup);
                }
                _ => run_cleanup(),
            }
        }
    }

    let mut vm_rollback = ProvisionedVmRollbackGuard::new_disarmed(
        bin_str.clone(),
        auth_mode,
        config_path.clone(),
        session_name.clone(),
        port,
    );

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
        let reused_ep = (!ep.is_empty()).then(|| ep.to_owned());
        if let Some(ref old_ep) = prior_state_live_endpoint {
            if reused_ep.as_deref() != Some(old_ep.as_str()) {
                let old_still_listed = existing_sessions.iter().any(|s| {
                    s.endpoint.trim() == old_ep.as_str() && is_entry_status_active(s)
                });
                if old_still_listed || list_sessions_failed {
                    let old_name_opt = existing_sessions
                        .iter()
                        .find(|s| {
                            !s.is_orphan
                                && s.endpoint.trim() == old_ep.as_str()
                                && s.name != active_session_name
                        })
                        .map(|s| s.name.clone());
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!("Stopping previous Colab runtime '{old_ep}'…"),
                        Some(0.33),
                        None,
                    );
                    if let Ok(Err(stop_err)) = stop_colab_session_with_endpoint_fallback(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        old_name_opt.as_deref(),
                        Some(old_ep.as_str()),
                        Some(active_session_name.as_str()),
                        reused_ep.as_deref(),
                        None,
                        true,
                        &cancel,
                    )
                    .await
                    {
                        emit_progress(
                            &mut on_progress,
                            "session",
                            format!(
                                "Reused active runtime, but stopping previous Colab runtime '{old_ep}' reported an error; continuing…"
                            ),
                            Some(0.335),
                            Some(stop_err),
                        );
                    }
                }
            }
        }
        reused_ep
    } else {
        // Provision-Before-Stop: when an existing session under `session_name` is
        // healthy/running on a different accelerator, keep it alive while we
        // allocate the new target under a staging session name (`*-next` / `*-upgrade`).
        // Only stop the old VM AFTER the new target succeeds (or immediately if
        // Google returns HTTP 412 / active-session cap).
        type PreservedVmInfo = (String, Option<(ColabAccelerator, bool)>, String);
        let preserved_old_vm: Option<PreservedVmInfo> =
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
                    let mismatched_ep = (!mismatched.endpoint.trim().is_empty())
                        .then_some(mismatched.endpoint.trim());
                    let stop_res = stop_colab_session_with_endpoint_fallback(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        Some(mismatched.name.as_str()),
                        mismatched_ep,
                        None,
                        None,
                        None,
                        true,
                        &cancel,
                    )
                    .await?;
                    if let Err(err) = stop_res {
                        return Err(format!(
                            "Failed stopping inactive mismatched Colab session '{}' before provisioning a new runtime: {err}",
                            mismatched.name
                        ));
                    }
                    if let Some(ep) = mismatched_ep {
                        stopped_prior_endpoints.push(ep.to_owned());
                    }
                    None
                }
            } else {
                None
            };

        let preserved_old_vm_endpoint: Option<String> = preserved_old_vm
            .as_ref()
            .and_then(|(old_name, _, _)| {
                same_name_mismatched_endpoint
                    .clone()
                    .or_else(|| {
                        existing_sessions
                            .iter()
                            .find(|s| s.name == *old_name)
                            .map(|s| s.endpoint.trim().to_owned())
                            .filter(|ep| looks_like_colab_endpoint_id(ep))
                    })
                    .or_else(|| prior_state_live_endpoint.clone())
            });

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
            vm_rollback.arm(provision_session_name.clone(), Some(adopted_ep.clone()));
            if !old_vm_stopped {
                if let Some((ref old_name, _, ref old_label)) = preserved_old_vm {
                    emit_progress(
                        &mut on_progress,
                        "session",
                        format!("Stopping previous Colab {old_label} session '{old_name}'…"),
                        Some(0.35),
                        None,
                    );
                    let old_ep = preserved_old_vm_endpoint
                        .as_deref()
                        .or(prior_endpoint_id.as_deref());
                    match stop_colab_session_with_endpoint_fallback(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        Some(old_name.as_str()),
                        old_ep,
                        Some(provision_session_name.as_str()),
                        Some(adopted_ep.as_str()),
                        None,
                        true,
                        &cancel,
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            if let Some(ep) = old_ep {
                                if !stopped_prior_endpoints.iter().any(|s| s.as_str() == ep) {
                                    stopped_prior_endpoints.push(ep.to_owned());
                                }
                            }
                        }
                        Ok(Err(stop_err)) => {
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
                        Err(_) => {}
                    }
                }
            }
            for cand in [
                prior_endpoint_id.as_deref(),
                prior_state_live_endpoint.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if cand != adopted_ep.as_str()
                    && !stopped_prior_endpoints.iter().any(|s| s.as_str() == cand)
                {
                    match stop_colab_session_with_endpoint_fallback(
                        &bin_str,
                        auth_mode,
                        &config_path,
                        None,
                        Some(cand),
                        Some(provision_session_name.as_str()),
                        Some(adopted_ep.as_str()),
                        None,
                        true,
                        &cancel,
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            stopped_prior_endpoints.push(cand.to_owned());
                        }
                        Ok(Err(stop_err)) => {
                            emit_progress(
                                &mut on_progress,
                                "session",
                                format!(
                                    "Adopted new runtime, but stopping previous Colab runtime '{cand}' reported an error; continuing…"
                                ),
                                Some(0.35),
                                Some(stop_err),
                            );
                        }
                        Err(_) => break,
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
                let cooldown_secs = tpu_assign_req_timeout_secs(req.accelerator, true, true);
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
                .filter(|&(cand_accel, cand_hm)| {
                    candidate_fits_launch_for_request(req, cand_accel, cand_hm, &launch)
                })
                .take(9)
                .collect();

            let mut existing_endpoints: std::collections::HashSet<String> = existing_sessions
                .iter()
                .map(|s| s.endpoint.trim().to_owned())
                .filter(|ep| !ep.is_empty())
                .collect();
            for ep in [
                preserved_old_vm_endpoint.as_deref(),
                prior_endpoint_id.as_deref(),
                prior_state_live_endpoint.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                existing_endpoints.insert(ep.to_owned());
            }

            let initial_effective_fallbacks: Vec<(ColabAccelerator, bool)> = if !old_vm_stopped {
                if let Some((_, Some((old_accel, old_hm)), _)) = &preserved_old_vm {
                    let (old_accel, old_hm) = (*old_accel, *old_hm);
                    let old_rank = accelerator_tier_rank(old_accel, old_hm);
                    all_viable_fallbacks
                        .iter()
                        .copied()
                        .filter(|&(cand_accel, cand_hm)| {
                            (cand_accel, cand_hm) != (old_accel, old_hm)
                                && accelerator_tier_rank(cand_accel, cand_hm) >= old_rank
                        })
                        .collect()
                } else {
                    all_viable_fallbacks.clone()
                }
            } else {
                all_viable_fallbacks.clone()
            };
            let initial_non_cooled: Vec<(ColabAccelerator, bool)> = initial_effective_fallbacks
                .iter()
                .copied()
                .filter(|&(a, hm)| {
                    !is_gpu_in_fallback_cooldown(a, hm) && !is_tpu_in_capacity_cooldown(a)
                })
                .collect();
            let race_pool = if initial_non_cooled.is_empty() {
                &initial_effective_fallbacks
            } else {
                &initial_non_cooled
            };
            let primary_race_wave =
                build_primary_503_race_wave((req.accelerator, high_mem), race_pool);

            let mut already_tried_in_primary_race: Vec<(ColabAccelerator, bool)> = Vec::new();
            let mut initial_tried_labels: Vec<String> = Vec::new();
            let primary_res: Result<String, String> = if let Some(race_wave) = primary_race_wave {
                let indexed_primary_wave: Vec<(usize, ColabAccelerator, bool)> = race_wave
                    .iter()
                    .enumerate()
                    .map(|(i, &(a, hm))| (i, a, hm))
                    .collect();
                for &(cand_accel, cand_hm) in race_wave.iter().skip(1) {
                    already_tried_in_primary_race.push((cand_accel, cand_hm));
                    let label = cand_accel.short_label(cand_hm).to_owned();
                    if !initial_tried_labels.iter().any(|existing| existing == &label) {
                        initial_tried_labels.push(label);
                    }
                }
                let mut retried_after_412 = false;
                loop {
                    let old_vm_name_for_wave = (!old_vm_stopped)
                        .then(|| preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()))
                        .flatten();
                    let old_vm_ep_for_wave = (!old_vm_stopped)
                        .then_some(preserved_old_vm_endpoint.as_deref())
                        .flatten();
                    match provision_fallback_wave(
                        &bin_str,
                        auth_mode,
                        &state_dir,
                        &config_path,
                        &provision_session_name,
                        req.accelerator,
                        req.allow_low_tier_fallback,
                        &indexed_primary_wave,
                        &existing_endpoints,
                        old_vm_name_for_wave,
                        old_vm_ep_for_wave,
                        &cancel,
                        &mut on_progress,
                    )
                    .await
                    {
                        FallbackWaveOutcome::Allocated {
                            accelerator: win_accel,
                            high_mem: win_hm,
                            endpoint: win_ep,
                        } => {
                            actual_accel = win_accel;
                            actual_high_mem = win_hm;
                            if win_accel != req.accelerator || win_hm != high_mem {
                                accel_fallback_note = Some(format_accel_fallback_note(
                                    req.accelerator,
                                    high_mem,
                                    win_accel,
                                    win_hm,
                                    false,
                                    false,
                                ));
                            }
                            break Ok(win_ep);
                        }
                        FallbackWaveOutcome::Cancelled => {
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
                            return Err("Cancelled provisioning Google Colab session.".into());
                        }
                        FallbackWaveOutcome::Fatal(fb_err) => {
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
                            remove_pending_provision();
                            return Err(fb_err);
                        }
                        FallbackWaveOutcome::Unavailable {
                            saw_412,
                            first_412_err,
                            last_err,
                        } => {
                            if saw_412 && !retried_after_412 {
                                if !old_vm_stopped {
                                    if let Some((ref old_name, _, ref old_label)) = preserved_old_vm
                                    {
                                        if let Some(ref stg) = staging_name_if_any {
                                            cleanup_partial_staging_session(
                                                &bin_str,
                                                auth_mode,
                                                &config_path,
                                                stg,
                                                Some(old_name.as_str()),
                                            )
                                            .await;
                                        }
                                        let wave_desc: Vec<&str> = indexed_primary_wave
                                            .iter()
                                            .map(|&(_, a, hm)| a.short_label(hm))
                                            .collect();
                                        emit_progress(
                                            &mut on_progress,
                                            "session",
                                            format!(
                                                "Colab session cap (HTTP 412) reached; stopping previous {old_label} session '{old_name}' and retrying {}…",
                                                wave_desc.join(", ")
                                            ),
                                            Some(0.24),
                                            first_412_err,
                                        );
                                        let old_ep = preserved_old_vm_endpoint
                                            .as_deref()
                                            .or(prior_endpoint_id.as_deref());
                                        let stop_res = stop_colab_session_with_endpoint_fallback(
                                            &bin_str,
                                            auth_mode,
                                            &config_path,
                                            Some(old_name.as_str()),
                                            old_ep,
                                            None,
                                            None,
                                            None,
                                            true,
                                            &cancel,
                                        )
                                        .await?;
                                        if let Err(stop_err) = stop_res {
                                            return Err(format!(
                                                "Colab active session limit reached (HTTP 412) and failed stopping previous session '{old_name}': {stop_err}"
                                            ));
                                        }
                                        old_vm_stopped = true;
                                        if let Some(ep) = old_ep {
                                            if !stopped_prior_endpoints
                                                .iter()
                                                .any(|s| s.as_str() == ep)
                                            {
                                                stopped_prior_endpoints.push(ep.to_owned());
                                            }
                                        }
                                        provision_session_name = session_name.clone();
                                        retried_after_412 = true;
                                        continue;
                                    }
                                } else if let Some(old_ep) = prior_endpoint_id
                                    .as_deref()
                                    .filter(|&ep| {
                                        !stopped_prior_endpoints.iter().any(|s| s.as_str() == ep)
                                    })
                                    .map(str::to_owned)
                                {
                                    if let Some(ref stg) = staging_name_if_any {
                                        cleanup_partial_staging_session(
                                            &bin_str,
                                            auth_mode,
                                            &config_path,
                                            stg,
                                            None,
                                        )
                                        .await;
                                    }
                                    let wave_desc: Vec<&str> = indexed_primary_wave
                                        .iter()
                                        .map(|&(_, a, hm)| a.short_label(hm))
                                        .collect();
                                    emit_progress(
                                        &mut on_progress,
                                        "session",
                                        format!(
                                            "Colab session cap (HTTP 412) reached; stopping previous Colab runtime '{old_ep}' and retrying {}…",
                                            wave_desc.join(", ")
                                        ),
                                        Some(0.24),
                                        first_412_err,
                                    );
                                    match stop_colab_session_by_name_cancellable(
                                        &bin_str,
                                        auth_mode,
                                        &config_path,
                                        &old_ep,
                                        &cancel,
                                    )
                                    .await?
                                    {
                                        Ok(_) => {
                                            stopped_prior_endpoints.push(old_ep);
                                            provision_session_name = session_name.clone();
                                            retried_after_412 = true;
                                            continue;
                                        }
                                        Err(stop_err) if is_session_already_gone_error(&stop_err) => {
                                            stopped_prior_endpoints.push(old_ep);
                                        }
                                        Err(stop_err) => {
                                            return Err(format!(
                                                "Colab active session limit reached (HTTP 412) and failed stopping previous runtime '{old_ep}': {stop_err}"
                                            ));
                                        }
                                    }
                                }
                            }
                            break Err(last_err.unwrap_or_else(|| {
                                format!(
                                    "Google Colab {} allocation unavailable/timed out.",
                                    req.accelerator.short_label(high_mem)
                                )
                            }));
                        }
                    }
                }
            } else {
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
                let mut direct_res = match create_session_with_tpu_parallel_poll(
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

                // If we kept the previous VM alive (or know a prior endpoint ID) and
                // Google rejected the allocation with HTTP 412 (active session limit),
                // stop the old VM to free the slot and retry allocating immediately.
                let has_unstopped_prior_for_412 = !old_vm_stopped
                    || prior_endpoint_id.as_deref().is_some_and(|ep| {
                        !stopped_prior_endpoints.iter().any(|s| s.as_str() == ep)
                    });
                let primary_412_err = match &direct_res {
                    Err(err) if has_unstopped_prior_for_412 && is_session_limit_412_error(err) => {
                        Some(err.clone())
                    }
                    _ => None,
                };
                if let Some(first_err) = primary_412_err {
                    let keep_alive_412 = (!old_vm_stopped)
                        .then(|| preserved_old_vm.as_ref().map(|(n, _, _)| n.as_str()))
                        .flatten();
                    if let Some(ref stg) = staging_name_if_any {
                        cleanup_partial_staging_session(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            stg,
                            keep_alive_412,
                        )
                        .await;
                    }
                    let mut should_retry_412 = false;
                    if !old_vm_stopped {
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
                            let old_ep = preserved_old_vm_endpoint
                                .as_deref()
                                .or(prior_endpoint_id.as_deref());
                            let stop_res = stop_colab_session_with_endpoint_fallback(
                                &bin_str,
                                auth_mode,
                                &config_path,
                                Some(old_name.as_str()),
                                old_ep,
                                None,
                                None,
                                None,
                                true,
                                &cancel,
                            )
                            .await?;
                            if let Err(stop_err) = stop_res {
                                return Err(format!(
                                    "Colab active session limit reached (HTTP 412) and failed stopping previous session '{old_name}': {stop_err}"
                                ));
                            }
                            old_vm_stopped = true;
                            if let Some(ep) = old_ep {
                                if !stopped_prior_endpoints.iter().any(|s| s.as_str() == ep) {
                                    stopped_prior_endpoints.push(ep.to_owned());
                                }
                            }
                            should_retry_412 = true;
                        }
                    } else if let Some(old_ep) = prior_endpoint_id
                        .as_deref()
                        .filter(|&ep| !stopped_prior_endpoints.iter().any(|s| s.as_str() == ep))
                        .map(str::to_owned)
                    {
                        emit_progress(
                            &mut on_progress,
                            "session",
                            format!(
                                "Colab session cap (HTTP 412) reached; stopping previous Colab runtime '{old_ep}' and retrying {}…",
                                req.accelerator.short_label(high_mem)
                            ),
                            Some(0.24),
                            Some(first_err),
                        );
                        match stop_colab_session_by_name_cancellable(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            &old_ep,
                            &cancel,
                        )
                        .await?
                        {
                            Ok(_) => {
                                stopped_prior_endpoints.push(old_ep);
                                should_retry_412 = true;
                            }
                            Err(stop_err) if is_session_already_gone_error(&stop_err) => {
                                stopped_prior_endpoints.push(old_ep);
                            }
                            Err(stop_err) => {
                                return Err(format!(
                                    "Colab active session limit reached (HTTP 412) and failed stopping previous runtime '{old_ep}': {stop_err}"
                                ));
                            }
                        }
                    }
                    if should_retry_412 {
                        provision_session_name = session_name.clone();
                        save_pending_provision(&PendingProvisionRecord {
                            session_name: provision_session_name.clone(),
                            endpoint: None,
                            auth_mode,
                            colab_binary: bin_str.clone(),
                            started_unix: now_unix(),
                            owner_pid: Some(std::process::id()),
                        });
                        direct_res = match create_session_with_tpu_parallel_poll(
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
                direct_res
            };

            let mut provisioned_out: Option<String> = None;
            match primary_res {
                Ok(out) => {
                    clear_tpu_capacity_cooldown(actual_accel);
                    clear_gpu_fallback_cooldown(actual_accel, actual_high_mem);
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

                        let mut tried_labels: Vec<String> = initial_tried_labels;
                        let remaining_effective_fallbacks: Vec<(ColabAccelerator, bool)> =
                            effective_fallbacks
                                .iter()
                                .copied()
                                .filter(|pair| !already_tried_in_primary_race.contains(pair))
                                .collect();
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
                                        && !stopped_prior_endpoints
                                            .iter()
                                            .any(|stopped| stopped == s.endpoint.trim())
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

                            if provisioned_out.is_none() && !remaining_effective_fallbacks.is_empty() {
                                // Skip recently 503-rejected high-end GPU fallback tiers for 120s
                                // so automatic switches reach an available tier in seconds rather
                                // than re-waiting 30s on each known-congested tier.
                                let non_cooled: Vec<(ColabAccelerator, bool)> =
                                    remaining_effective_fallbacks
                                        .iter()
                                        .copied()
                                        .filter(|&(a, hm)| {
                                            !is_gpu_in_fallback_cooldown(a, hm)
                                                && !is_tpu_in_capacity_cooldown(a)
                                        })
                                        .collect();
                                let fallback_order = if non_cooled.is_empty() {
                                    remaining_effective_fallbacks.clone()
                                } else {
                                    non_cooled
                                };
                                let fallback_waves =
                                    arrange_fallback_waves_with_reliable_companions(&fallback_order);
                                let mut order_offset = 0usize;
                                'waves: for wave_candidates in fallback_waves {
                                    let indexed_wave: Vec<(usize, ColabAccelerator, bool)> =
                                        wave_candidates
                                            .iter()
                                            .enumerate()
                                            .map(|(i, &(a, hm))| (order_offset + i, a, hm))
                                            .collect();
                                    order_offset += wave_candidates.len();
                                    for &(_, cand_accel, cand_hm) in &indexed_wave {
                                        let label = cand_accel.short_label(cand_hm).to_owned();
                                        if !tried_labels.iter().any(|existing| existing == &label) {
                                            tried_labels.push(label);
                                        }
                                    }

                                    let mut retried_after_412 = false;
                                    loop {
                                        if check_cancelled(
                                            &cancel,
                                            "falling back to alternative Colab accelerator",
                                        )
                                        .is_err()
                                        {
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
                                            remove_pending_provision();
                                            return Err(
                                                "Cancelled falling back to alternative Colab accelerator."
                                                    .into(),
                                            );
                                        }

                                        let old_vm_name_for_wave = (!old_vm_stopped)
                                            .then(|| {
                                                preserved_old_vm
                                                    .as_ref()
                                                    .map(|(n, _, _)| n.as_str())
                                            })
                                            .flatten();
                                        let old_vm_ep_for_wave = (!old_vm_stopped)
                                            .then_some(preserved_old_vm_endpoint.as_deref())
                                            .flatten();

                                        let wave_outcome = provision_fallback_wave(
                                            &bin_str,
                                            auth_mode,
                                            &state_dir,
                                            &config_path,
                                            &provision_session_name,
                                            req.accelerator,
                                            req.allow_low_tier_fallback,
                                            &indexed_wave,
                                            &existing_endpoints,
                                            old_vm_name_for_wave,
                                            old_vm_ep_for_wave,
                                            &cancel,
                                            &mut on_progress,
                                        )
                                        .await;

                                        match wave_outcome {
                                            FallbackWaveOutcome::Allocated {
                                                accelerator: win_accel,
                                                high_mem: win_hm,
                                                endpoint: win_ep,
                                            } => {
                                                actual_accel = win_accel;
                                                actual_high_mem = win_hm;
                                                accel_fallback_note =
                                                    Some(format_accel_fallback_note(
                                                        req.accelerator,
                                                        high_mem,
                                                        win_accel,
                                                        win_hm,
                                                        primary_timed_out,
                                                        false,
                                                    ));
                                                provisioned_out = Some(win_ep);
                                                break 'waves;
                                            }
                                            FallbackWaveOutcome::Cancelled => {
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
                                                return Err(
                                                    "Cancelled provisioning fallback Colab session."
                                                        .into(),
                                                );
                                            }
                                            FallbackWaveOutcome::Fatal(fb_err) => {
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
                                                remove_pending_provision();
                                                return Err(fb_err);
                                            }
                                            FallbackWaveOutcome::Unavailable {
                                                saw_412,
                                                first_412_err,
                                                last_err,
                                            } => {
                                                if saw_412 && !retried_after_412 {
                                                    if !old_vm_stopped {
                                                        if let Some((
                                                            ref old_name,
                                                            _,
                                                            ref old_label,
                                                        )) = preserved_old_vm
                                                        {
                                                            if let Some(ref stg) =
                                                                staging_name_if_any
                                                            {
                                                                cleanup_partial_staging_session(
                                                                    &bin_str,
                                                                    auth_mode,
                                                                    &config_path,
                                                                    stg,
                                                                    Some(old_name.as_str()),
                                                                )
                                                                .await;
                                                            }
                                                            let wave_desc: Vec<&str> = indexed_wave
                                                                .iter()
                                                                .map(|&(_, a, hm)| {
                                                                    a.short_label(hm)
                                                                })
                                                                .collect();
                                                            emit_progress(
                                                                &mut on_progress,
                                                                "session_fallback",
                                                                format!(
                                                                    "Colab session cap (HTTP 412) reached; stopping previous {old_label} session '{old_name}' and retrying {}…",
                                                                    wave_desc.join(", ")
                                                                ),
                                                                Some(0.285),
                                                                first_412_err,
                                                            );
                                                            let old_ep = preserved_old_vm_endpoint
                                                                .as_deref()
                                                                .or(prior_endpoint_id.as_deref());
                                                            let stop_res =
                                                                stop_colab_session_with_endpoint_fallback(
                                                                    &bin_str,
                                                                    auth_mode,
                                                                    &config_path,
                                                                    Some(old_name.as_str()),
                                                                    old_ep,
                                                                    None,
                                                                    None,
                                                                    None,
                                                                    true,
                                                                    &cancel,
                                                                )
                                                                .await?;
                                                            if let Err(stop_err) = stop_res {
                                                                return Err(format!(
                                                                    "Colab active session limit reached (HTTP 412) and failed stopping previous session '{old_name}': {stop_err}"
                                                                ));
                                                            }
                                                            old_vm_stopped = true;
                                                            if let Some(ep) = old_ep {
                                                                if !stopped_prior_endpoints
                                                                    .iter()
                                                                    .any(|s| s.as_str() == ep)
                                                                {
                                                                    stopped_prior_endpoints
                                                                        .push(ep.to_owned());
                                                                }
                                                            }
                                                            provision_session_name =
                                                                session_name.clone();
                                                            retried_after_412 = true;
                                                            continue;
                                                        }
                                                    } else if let Some(old_ep) = prior_endpoint_id
                                                        .as_deref()
                                                        .filter(|&ep| {
                                                            !stopped_prior_endpoints
                                                                .iter()
                                                                .any(|s| s.as_str() == ep)
                                                        })
                                                        .map(str::to_owned)
                                                    {
                                                        if let Some(ref stg) = staging_name_if_any {
                                                            cleanup_partial_staging_session(
                                                                &bin_str,
                                                                auth_mode,
                                                                &config_path,
                                                                stg,
                                                                None,
                                                            )
                                                            .await;
                                                        }
                                                        let wave_desc: Vec<&str> = indexed_wave
                                                            .iter()
                                                            .map(|&(_, a, hm)| a.short_label(hm))
                                                            .collect();
                                                        emit_progress(
                                                            &mut on_progress,
                                                            "session_fallback",
                                                            format!(
                                                                "Colab session cap (HTTP 412) reached; stopping previous Colab runtime '{old_ep}' and retrying {}…",
                                                                wave_desc.join(", ")
                                                            ),
                                                            Some(0.285),
                                                            first_412_err,
                                                        );
                                                        match stop_colab_session_by_name_cancellable(
                                                            &bin_str,
                                                            auth_mode,
                                                            &config_path,
                                                            &old_ep,
                                                            &cancel,
                                                        )
                                                        .await?
                                                        {
                                                            Ok(_) => {
                                                                stopped_prior_endpoints
                                                                    .push(old_ep);
                                                                provision_session_name =
                                                                    session_name.clone();
                                                                retried_after_412 = true;
                                                                continue;
                                                            }
                                                            Err(stop_err)
                                                                if is_session_already_gone_error(
                                                                    &stop_err,
                                                                ) =>
                                                            {
                                                                stopped_prior_endpoints
                                                                    .push(old_ep);
                                                            }
                                                            Err(stop_err) => {
                                                                return Err(format!(
                                                                    "Colab active session limit reached (HTTP 412) and failed stopping previous runtime '{old_ep}': {stop_err}"
                                                                ));
                                                            }
                                                        }
                                                    }
                                                }
                                                let wave_desc: Vec<&str> = indexed_wave
                                                    .iter()
                                                    .map(|&(_, a, hm)| a.short_label(hm))
                                                    .collect();
                                                emit_progress(
                                                    &mut on_progress,
                                                    "session_fallback",
                                                    format!(
                                                        "Fallback {} unavailable; continuing…",
                                                        wave_desc.join(", ")
                                                    ),
                                                    Some(0.29),
                                                    last_err,
                                                );
                                                break;
                                            }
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

            active_session_name = provision_session_name;
            let created_out = provisioned_out.unwrap_or_default();
            // Arm the rollback guard IMMEDIATELY upon VM allocation (closing the
            // pre-guard cancellation window before post-provision refresh & cleanup).
            let initial_ep_hint = {
                let trimmed = created_out.trim();
                looks_like_colab_endpoint_id(trimmed).then(|| trimmed.to_owned())
            };
            vm_rollback.arm(active_session_name.clone(), initial_ep_hint);

            // Provisioning succeeded! If we kept the previous VM alive during upgrade,
            // stop it cleanly by session name first (never stopping `active_session_name`).
            let mut name_stop_attempted = false;
            let mut name_stop_err: Option<String> = None;
            if !old_vm_stopped {
                if let Some((ref old_name, _, ref old_label)) = preserved_old_vm {
                    if old_name != &active_session_name {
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
                        name_stop_attempted = true;
                        match stop_colab_session_by_name_cancellable(
                            &bin_str,
                            auth_mode,
                            &config_path,
                            old_name,
                            &cancel,
                        )
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(stop_err)) => {
                                name_stop_err = Some(stop_err);
                            }
                            Err(_) => {}
                        }
                    }
                }
            }

            // Refresh session metadata to capture the authoritative Colab endpoint ID AND
            // verify whether any previous endpoint ID is still reported active on Google Colab.
            let bin_for_refresh = bin_str.clone();
            let cfg_for_refresh = config_path.clone();
            let post_sessions_res =
                run_blocking_cancellable(&cancel, "refreshing Colab session", move || {
                    Ok(cli_bridge::list_sessions(
                        Some(bin_for_refresh.as_str()),
                        auth_mode,
                        Some(&cfg_for_refresh),
                    ))
                })
                .await?;
            let refreshed_ep = post_sessions_res.as_ref().ok().and_then(|list| {
                list.iter()
                    .find(|s| s.name == active_session_name)
                    .map(|s| s.endpoint.trim().to_owned())
                    .filter(|ep| !ep.is_empty())
            });
            let new_endpoint_id = refreshed_ep
                .or_else(|| {
                    read_local_colab_session_entries(&config_path)
                        .into_iter()
                        .find(|s| s.name == active_session_name)
                        .map(|s| s.endpoint)
                })
                .or_else(|| {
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
                });
            vm_rollback.set_endpoint_id(new_endpoint_id.clone());

            // Endpoint-ID-backed teardown guarantee:
            // If an old endpoint ID differs from the newly assigned endpoint ID, AND either
            // stopping by session name failed (including "not found" in local store), OR
            // `colab sessions` still reports the old endpoint (e.g. as `[?] <old_ep>`), OR
            // `preserved_old_vm` was `None` while `prior_state` had a live endpoint ID,
            // terminate the old endpoint directly via `colab stop -s <old_endpoint_id>`.
            let mut prior_eps_to_verify: Vec<String> = Vec::new();
            for cand in [
                preserved_old_vm_endpoint.as_deref(),
                prior_endpoint_id.as_deref(),
                prior_state_live_endpoint.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if looks_like_colab_endpoint_id(cand)
                    && new_endpoint_id.as_deref() != Some(cand)
                    && !stopped_prior_endpoints.iter().any(|s| s.as_str() == cand)
                    && !prior_eps_to_verify.iter().any(|s| s.as_str() == cand)
                {
                    prior_eps_to_verify.push(cand.to_owned());
                }
            }

            let mut handled_name_stop_via_ep = false;
            for old_ep in prior_eps_to_verify {
                let covered_by_name_stop = name_stop_attempted
                    && preserved_old_vm_endpoint
                        .as_deref()
                        .or(prior_endpoint_id.as_deref())
                        == Some(old_ep.as_str());
                let still_listed_active = post_sessions_res.as_ref().ok().is_some_and(|list| {
                    list.iter().any(|s| {
                        s.endpoint.trim() == old_ep.as_str() && is_entry_status_active(s)
                    })
                });
                let need_ep_stop = if covered_by_name_stop {
                    name_stop_err.is_some() || still_listed_active
                } else {
                    still_listed_active || post_sessions_res.is_err()
                };
                if !need_ep_stop {
                    continue;
                }
                if covered_by_name_stop {
                    handled_name_stop_via_ep = true;
                }
                emit_progress(
                    &mut on_progress,
                    "session",
                    format!("Stopping previous Colab runtime '{old_ep}' directly…"),
                    Some(0.335),
                    None,
                );
                match stop_colab_session_by_name_cancellable(
                    &bin_str,
                    auth_mode,
                    &config_path,
                    &old_ep,
                    &cancel,
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(ep_err)) => {
                        if !is_session_already_gone_error(&ep_err) {
                            emit_progress(
                                &mut on_progress,
                                "session",
                                format!(
                                    "New runtime provisioned, but stopping previous Colab runtime '{old_ep}' reported an error; continuing…"
                                ),
                                Some(0.335),
                                Some(ep_err),
                            );
                        }
                    }
                    Err(_) => break,
                }
            }

            if !handled_name_stop_via_ep {
                if let Some(stop_err) = name_stop_err {
                    if !is_session_already_gone_error(&stop_err) {
                        let old_name_disp = preserved_old_vm
                            .as_ref()
                            .map(|(n, _, _)| n.as_str())
                            .unwrap_or("previous");
                        emit_progress(
                            &mut on_progress,
                            "session",
                            format!(
                                "New runtime provisioned, but stopping previous session '{old_name_disp}' reported an error; continuing…"
                            ),
                            Some(0.335),
                            Some(stop_err),
                        );
                    }
                }
            }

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

            new_endpoint_id
        }
    };

    clear_tpu_capacity_cooldown(actual_accel);

    // Whenever starting or switching to a newly assigned VM or a different
    // `(accelerator, high_mem)` than the prior session, NEVER inherit the pre-assignment
    // VM's `cu_rate_hourly` or `cu_rate_is_live: true`. Reset immediately to the actual
    // assigned tier's reference rate with `cu_rate_is_live = false` before writing
    // `bootstrapping` `session.json`, then populate the live rate ONLY from a
    // post-assignment `colab usage` probe.
    let reused_same_hw_vm = reused_existing_session
        && actual_accel == req.accelerator
        && actual_high_mem == high_mem
        && prior_state.as_ref().is_none_or(|p| {
            p.accelerator == actual_accel
                && p.high_mem == actual_high_mem
                && (p.colab_endpoint_id.is_none() || p.colab_endpoint_id == colab_endpoint_id)
        });
    let switched_hw_from_prior = prior_state
        .as_ref()
        .is_some_and(|p| p.accelerator != actual_accel || p.high_mem != actual_high_mem);
    let prior_live_cu_rate = prior_state
        .as_ref()
        .filter(|p| p.cu_rate_is_live)
        .and_then(|p| p.cu_rate_hourly)
        .filter(|r| r.is_finite() && *r > 0.0)
        .or(pre_probe_live_cu_rate);
    let assign_completed_at = Instant::now();
    if !reused_same_hw_vm {
        cu_rate_hourly = Some(actual_accel.ref_cu_per_hour(actual_high_mem));
        cu_rate_is_live = false;
    }

    if !reused_existing_session {
        // Stop any previous local bridge process (using on-disk `session.json`,
        // the pre-provisioning `prior_state` snapshot, and port reclamation)
        // BEFORE overwriting `session.json` with `bridge_pid: 0`.
        let prior_for_stop = prior_state.clone();
        let _ = run_blocking_cancellable(
            &cancel,
            "stopping previous local Colab bridge",
            move || {
                Ok(stop_local_bridge_process_only_for_port(
                    Some(port),
                    prior_for_stop.as_ref(),
                ))
            },
        )
        .await?;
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
            bootstrap_stage: Some("Provisioning VM".into()),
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
            requested_model_id: None,
            fallback_note: accel_fallback_note.clone(),
            prefix_caching: None,
            kv_cache_dtype: None,
            proxy_script_sha256: None,
        };
        let _ = save_colab_state(&bootstrapping_state);
        remove_pending_provision();
    }

    let mut clear_bootstrap_stage = ClearBootstrapStageGuard::new(active_session_name.clone());
    let mut stage_tracker = BootstrapStageTracker::new(
        active_session_name.clone(),
        (!reused_existing_session).then_some((10, "Provisioning VM".to_owned())),
    );

    // If we fell back to a different accelerator (e.g., TPU v6e-1 -> L4 or T4),
    // re-resolve serving engine, model preset (when upgrading from a TPU/tier default),
    // context window, and parallel slots for the ACTUAL assigned hardware so we never
    // launch TPU settings or a 4B TPU-v5e default on a 24 GB+ fallback GPU.
    if actual_accel != req.accelerator || actual_high_mem != high_mem {
        let prev_model_id = launch.model_id.clone();
        let (adapted_req, reselect_reason) =
            request_for_fallback(req, actual_accel, actual_high_mem, Some(&launch));
        launch = resolve_colab_launch(&adapted_req, actual_high_mem, &mut on_progress, &cancel)
            .await?;
        if !cu_rate_is_live {
            cu_rate_hourly = Some(actual_accel.ref_cu_per_hour(actual_high_mem));
        }
        if !launch.model_id.eq_ignore_ascii_case(&prev_model_id) {
            adapted_from_model_id = Some(prev_model_id.clone());
            let model_note = reselect_reason.clone().unwrap_or_else(|| {
                format!(
                    "adapted model {} -> {} for {}",
                    prev_model_id,
                    launch.model_id,
                    actual_accel.short_label(actual_high_mem)
                )
            });
            accel_fallback_note = Some(match accel_fallback_note.take() {
                Some(existing) if !existing.is_empty() => format!("{existing} · {model_note}"),
                _ => model_note,
            });
            let progress_msg = reselect_reason.unwrap_or_else(|| {
                format!(
                    "Selected {} for fallback Google Colab {} runtime (replaced {} from {}).",
                    launch.model_id,
                    actual_accel.short_label(actual_high_mem),
                    prev_model_id,
                    req.accelerator.short_label(high_mem)
                )
            });
            emit_progress(
                &mut on_progress,
                "model_resolve",
                progress_msg,
                Some(0.36),
                None,
            );
        } else if let Some(reason) = reselect_reason {
            accel_fallback_note = Some(match accel_fallback_note.take() {
                Some(existing) if !existing.is_empty() => format!("{existing} · {reason}"),
                _ => reason.clone(),
            });
            emit_progress(
                &mut on_progress,
                "model_resolve",
                reason,
                Some(0.36),
                None,
            );
        }
        if !reused_existing_session {
            if let Some(mut st) = load_colab_state() {
                if st.colab_session_name == active_session_name && st.status == "bootstrapping" {
                    st.engine = launch.engine;
                    st.model_id = launch.model_id.clone();
                    st.hf_repo = launch.hf_repo.clone();
                    st.hf_file = launch.hf_file.clone();
                    st.ctx_size = launch.ctx_size;
                    st.parallel_slots = launch.parallel_slots;
                    st.cu_rate_hourly = cu_rate_hourly;
                    st.cu_rate_is_live = cu_rate_is_live;
                    st.requested_model_id = adapted_from_model_id.clone();
                    st.fallback_note = accel_fallback_note.clone();
                    let _ = save_colab_state(&st);
                }
            }
        }
    }

    let short_model = short_bootstrap_model_name(if !launch.model_id.trim().is_empty() {
        &launch.model_id
    } else {
        &launch.hf_repo
    });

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
                        stage_tracker.set_stage(
                            18,
                            format!("Checking {}", engine_bootstrap_label(prior.engine)),
                            true,
                        );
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
                                    let prior_for_stop = prior_state.clone();
                                    let _ = run_blocking_cancellable(
                                        &cancel,
                                        "stopping previous local Colab bridge",
                                        move || {
                                            Ok(stop_local_bridge_process_only_for_port(
                                                Some(port),
                                                prior_for_stop.as_ref(),
                                            ))
                                        },
                                    )
                                    .await?;
                                    stage_tracker.set_stage(70, "Starting bridge", true);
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

    let mut state_cleanup = StateCleanupGuard::new(
        port,
        reused_existing_session.then(|| prior_state.clone()).flatten(),
    );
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
                    let prior_for_stop = prior_state.clone();
                    let _ = run_blocking_cancellable(
                        &cancel,
                        "stopping previous local Colab bridge",
                        move || {
                            Ok(stop_local_bridge_process_only_for_port(
                                Some(port),
                                prior_for_stop.as_ref(),
                            ))
                        },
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
                let prior_for_stop = prior_state.clone();
                let _ = run_blocking_cancellable(
                    &cancel,
                    "stopping previous local Colab bridge",
                    move || {
                        Ok(stop_local_bridge_process_only_for_port(
                            Some(port),
                            prior_for_stop.as_ref(),
                        ))
                    },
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
            let prior_for_stop = prior_state.clone();
            let _ = run_blocking_cancellable(
                &cancel,
                "stopping previous local Colab bridge",
                move || {
                    if reused_existing_session {
                        Ok(stop_local_bridge_process_only_for_port(
                            Some(port),
                            prior_for_stop.as_ref(),
                        ))
                    } else {
                        // Preserve `bootstrapping_state` in `session.json` while ensuring
                        // no prior/orphaned local bridge remains bound to `port`.
                        Ok(stop_local_bridge_processes(
                            Some(port),
                            prior_for_stop.as_ref(),
                        ))
                    }
                },
            )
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
            stage_tracker.set_stage(15, "Resetting TPU", true);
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

        stage_tracker.set_stage(
            20,
            format!("Checking {}", engine_bootstrap_label(launch.engine)),
            false,
        );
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
        let mut usage_probe_handle: Option<
            tokio::task::JoinHandle<Option<cli_bridge::ColabUsageInfo>>,
        > = None;
        let mut usage_probe_launched = false;
        let exec_stdout = loop {
            if usage_probe_handle.as_ref().is_some_and(|h| h.is_finished()) {
                if let Some(finished) = usage_probe_handle.take() {
                    if let Ok(Some(fresh)) = finished.await {
                        cu_balance_snapshot = Some(fresh.balance_compute_units);
                        let fresh_rate = Some(fresh.consumption_rate_hourly)
                            .filter(|r| r.is_finite() && *r > 0.0);
                        let looks_stale_old_rate = switched_hw_from_prior
                            && prior_live_cu_rate.is_some_and(|prev| {
                                fresh_rate.is_some_and(|r| (r - prev).abs() < 0.005)
                            });
                        record_live_usage_snapshot(
                            Some(fresh.balance_compute_units),
                            (!looks_stale_old_rate)
                                .then_some(fresh.consumption_rate_hourly),
                            Some(fresh.active_assignments),
                        );
                        if fresh.active_assignments <= 1 && !looks_stale_old_rate {
                            if let Some(rate) = fresh_rate {
                                cu_rate_hourly = Some(rate);
                                cu_rate_is_live = true;
                                if let Some(mut st) = load_colab_state() {
                                    if st.colab_session_name == active_session_name
                                        && st.colab_endpoint_id == colab_endpoint_id
                                    {
                                        st.cu_rate_hourly = Some(rate);
                                        st.cu_rate_is_live = true;
                                        st.cu_balance_snapshot = cu_balance_snapshot;
                                        let _ = save_colab_state(&st);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            while let Ok(line) = line_rx.try_recv() {
                latest_remote_line = Some(line.clone());
                stage_tracker.apply_remote_line(
                    &line,
                    launch.engine,
                    &short_model,
                    actual_accel.is_tpu(),
                );
                let elapsed_s = boot_started.elapsed().as_secs();
                last_boot_tick_secs = elapsed_s;
                let est_pct = if line.contains("ready (pid=") {
                    0.74
                } else if line.contains("Warming up")
                    || line.contains("Capturing CUDA graph")
                    || line.contains("TPU KV cache size:")
                {
                    0.72
                } else if line.contains("Compiling ")
                    || line.contains("Precompile")
                    || line.contains("torch.compile")
                {
                    0.68
                } else if line.contains("Waiting for ") {
                    0.66
                } else if line.contains("Starting ") {
                    0.60
                } else if line.contains("Downloading ")
                    || line.contains("Pre-downloading ")
                    || line.contains("Pulling ")
                {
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
                    if let Some(handle) = usage_probe_handle.take() {
                        handle.abort();
                    }
                    check_cancelled(&cancel, "bootstrapping remote Colab server")?;
                    break res.map_err(|e| format!("Background task failed during bootstrapping remote Colab server: {e}"))??;
                }
                _ = boot_tick.tick() => {
                    if cancel.load(Ordering::Acquire) {
                        let seen = *boot_cancel_seen_at.get_or_insert_with(Instant::now);
                        if seen.elapsed() >= Duration::from_secs(5) {
                            if let Some(handle) = usage_probe_handle.take() {
                                handle.abort();
                            }
                            return Err("Cancelled bootstrapping remote Colab server.".into());
                        }
                    } else {
                        if !cu_rate_is_live
                            && !usage_probe_launched
                            && assign_completed_at.elapsed() >= Duration::from_secs(12)
                        {
                            usage_probe_launched = true;
                            let bin_u = bin_str.clone();
                            usage_probe_handle = Some(tokio::task::spawn_blocking(move || {
                                cli_bridge::probe_usage(Some(bin_u.as_str()), auth_mode).ok()
                            }));
                        }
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

        stage_tracker.set_stage(70, "Starting bridge", true);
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
    let probe_client = colab_probe_http_client()
        .ok_or_else(|| "Failed initializing Colab bridge health client".to_owned())?;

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
                && kernel_proxy_script_matches_compiled(prior)
                && bridge_process_alive(prior.bridge_pid, prior.bridge_kind)
            {
                let verify_deadline = Instant::now() + Duration::from_secs(12);
                while Instant::now() < verify_deadline {
                    check_cancelled(&cancel, "verifying preserved Colab bridge")?;
                    if let ModelsCheckOutcome::Ready(served_models) =
                        check_authenticated_models(
                            probe_client,
                            &models_url,
                            &api_key,
                            Duration::from_secs(12),
                        )
                        .await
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
        let prior_for_stop = prior_state.clone();
        let _ = run_blocking_cancellable(
            &cancel,
            "stopping stale local Colab bridge",
            move || {
                Ok(stop_local_bridge_process_only_for_port(
                    Some(port),
                    prior_for_stop.as_ref(),
                ))
            },
        )
        .await?;
        state_cleanup.arm_degraded();
    }
    if preserved_bridge_info.is_none() {
        wait_for_port_available(port, Some(&cancel)).await?;
    }

    // Remote `ollama serve` does not enforce Bearer tokens; route Ollama through the
    // authenticated local `kernel_proxy.py` bridge so Bearer auth is always enforced.
    let has_ssh = if preserved_bridge_info.is_some() || cli_bridge::is_ws_exec_fallback_active() {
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
        stage_tracker.set_stage(70, "Starting bridge", false);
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
                        let ssh_deadline = Instant::now() + Duration::from_secs(4);
                        let mut ssh_ready = false;
                        let mut ssh_fail_reason: Option<String> = None;

                        while Instant::now() < ssh_deadline {
                            check_cancelled(&cancel, "establishing Colab OpenSSH tunnel")?;
                            if let Ok(Some(exit)) = ssh_guard.try_wait() {
                                ssh_fail_reason =
                                    Some(format!("OpenSSH tunnel exited prematurely ({exit})"));
                                break;
                            }
                            let req_timeout = ssh_deadline
                                .saturating_duration_since(Instant::now())
                                .clamp(Duration::from_millis(250), Duration::from_secs(4));
                            match check_authenticated_models(
                                probe_client,
                                &models_url,
                                &api_key,
                                req_timeout,
                            )
                            .await
                            {
                                ModelsCheckOutcome::Ready(served_models) => {
                                    if let Ok(Some(exit)) = ssh_guard.try_wait() {
                                        ssh_fail_reason = Some(format!(
                                            "OpenSSH tunnel exited during verification ({exit})"
                                        ));
                                        break;
                                    }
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
                                None => "OpenSSH tunnel did not establish within 4s; falling back to Jupyter kernel proxy…"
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
        stage_tracker.set_stage(70, "Starting bridge", false);
        emit_progress(
            &mut on_progress,
            "bridge_proxy",
            format!("Starting Jupyter kernel HTTP proxy on 127.0.0.1:{port}…"),
            Some(0.86),
            None,
        );
        let proxy_script = absolutize_path(&ensure_kernel_proxy_script(&state_dir)?)?;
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
            colab_endpoint_id.as_deref(),
            &key_path,
            port,
            actual_remote_port,
            actual_parallel_slots.clamp(2, 16),
            &final_model_id,
            &log_path,
            tried_ssh,
            true,
            Some(std::process::id()),
            req.auto_stop_on_exit,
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

    let spawned_fresh_ssh =
        preserved_bridge_info.is_none() && bridge_kind == ColabBridgeKind::SshTunnel;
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
    let (requested_accelerator, requested_high_mem, requested_model_id, fallback_note) =
        if fell_back_hw {
            let req_model_for_fallback = adapted_from_model_id.or_else(|| {
                (!original_req_model_id.trim().is_empty()
                    && !final_model_id.eq_ignore_ascii_case(original_req_model_id.trim()))
                .then(|| original_req_model_id.clone())
            });
            (
                Some(req.accelerator),
                Some(high_mem),
                req_model_for_fallback,
                combined_fallback_note,
            )
        } else if let Some(prior) = preserved_prior_fallback {
            let preserved_req_model = prior
                .requested_model_id
                .as_ref()
                .filter(|_| prior.model_id.eq_ignore_ascii_case(&final_model_id))
                .cloned();
            let prior_note = prior.fallback_note.as_deref().and_then(|note| {
                let kept = if actual_engine != prior.engine {
                    note.split_once("; ").map_or(note, |(prefix, _)| prefix)
                } else {
                    note
                };
                let trimmed = kept.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            });
            (
                prior.requested_accelerator,
                prior.requested_high_mem,
                preserved_req_model,
                combined_fallback_note.or(prior_note),
            )
        } else {
            (None, None, None, combined_fallback_note)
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
        bootstrap_stage: if already_verified {
            None
        } else {
            Some("Starting bridge".into())
        },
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
        requested_model_id,
        fallback_note,
        prefix_caching,
        kv_cache_dtype,
        proxy_script_sha256: (bridge_kind == ColabBridgeKind::KernelProxy)
            .then(compiled_kernel_proxy_sha256),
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
                    state.colab_endpoint_id.as_deref(),
                    &key_path,
                    port,
                    actual_remote_port,
                    actual_parallel_slots.clamp(2, 16),
                    &state.model_id,
                    &log_path,
                    true,
                    true,
                    Some(std::process::id()),
                    req.auto_stop_on_exit,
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
            if state.bootstrap_stage.as_deref() != Some("Verifying bridge") {
                state.bootstrap_stage = Some("Verifying bridge".into());
                save_colab_state(&state)?;
            }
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

                let req_timeout = ready_deadline
                    .saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(500), Duration::from_secs(12));
                match check_authenticated_models(probe_client, &models_url, &api_key, req_timeout)
                    .await
                {
                    ModelsCheckOutcome::Ready(served_models) => {
                        if let Ok(Some(exit)) =
                            child_guard_opt.as_mut().map(|cg| cg.try_wait()).unwrap_or(Ok(None))
                        {
                            last_verify_err = format!(
                                "Colab loopback bridge exited during readiness check ({exit}); another process may have answered /v1/models"
                            );
                            break;
                        }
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
                        if last_verify_err.contains("HTTP 503") {
                            if let Ok(resp) = probe_client
                                .get(&health_url)
                                .timeout(Duration::from_secs(5))
                                .send()
                                .await
                            {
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
                                if let Some(body) = body_snippet {
                                    last_verify_err = format!("/health returned HTTP {code}: {body}");
                                }
                            }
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
    state.bootstrap_stage = None;
    save_colab_state(&state)?;

    // Spawn a detached parent-exit + idle CU-leak watchdog for fresh OpenSSH tunnels
    // matching kernel_proxy.py's auto-stop semantics so a SIGKILL/crash or idle tunnel
    // never burns Colab Compute Units indefinitely.
    let ssh_watchdog_child: Option<Child> = if spawned_fresh_ssh && state.bridge_pid > 1 {
        ensure_kernel_proxy_script(&state_dir)
            .and_then(|p| absolutize_path(&p))
            .ok()
            .and_then(|proxy_script| {
                cli_bridge::find_colab_python(&colab_bin)
                    .and_then(|py| absolutize_path(&py).ok())
                    .map(|py| (py, proxy_script))
            })
            .and_then(|(colab_python, proxy_script)| {
                spawn_ssh_tunnel_watchdog(
                    &colab_python,
                    &colab_bin,
                    &proxy_script,
                    auth_mode,
                    &config_path,
                    &state.colab_session_name,
                    state.colab_endpoint_id.as_deref(),
                    &key_path,
                    port,
                    state.bridge_pid,
                    &log_path,
                    Some(std::process::id()),
                    req.auto_stop_on_exit,
                )
                .ok()
            })
    } else {
        None
    };

    let maybe_child = child_guard_opt.and_then(|cg| cg.disarm());
    clear_bootstrap_stage.disarm();
    state_cleanup.disarm();
    vm_rollback.disarm();

    // Refresh live CU/hr burn and balance asynchronously off the critical path AFTER
    // `running` state is persisted, holding `CrossProcessLock` during read-modify-write.
    if !cu_rate_is_live {
        let bin_for_usage = colab_bin.to_string_lossy().into_owned();
        let expected_ep = state.colab_endpoint_id.clone();
        let expected_session = state.colab_session_name.clone();
        let expected_accel = state.accelerator;
        let expected_high_mem = state.high_mem;
        std::thread::spawn(move || {
            let mut chosen: Option<cli_bridge::ColabUsageInfo> = None;
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_secs(6));
                }
                let Ok(fresh) = cli_bridge::probe_usage(Some(bin_for_usage.as_str()), auth_mode)
                else {
                    continue;
                };
                let fresh_rate = Some(fresh.consumption_rate_hourly)
                    .filter(|r| r.is_finite() && *r > 0.0);
                let looks_stale_old_rate = switched_hw_from_prior
                    && prior_live_cu_rate.is_some_and(|prev| {
                        fresh_rate.is_some_and(|r| (r - prev).abs() < 0.005)
                    })
                    && assign_completed_at.elapsed() < Duration::from_secs(30);
                let unsettled = fresh_rate.is_none()
                    || fresh.active_assignments > 1
                    || looks_stale_old_rate;
                chosen = Some(fresh);
                if !unsettled {
                    break;
                }
            }
            if let Some(fresh) = chosen {
                let fresh_rate = Some(fresh.consumption_rate_hourly)
                    .filter(|r| r.is_finite() && *r > 0.0);
                record_live_usage_snapshot(
                    Some(fresh.balance_compute_units),
                    fresh_rate,
                    Some(fresh.active_assignments),
                );
                let Ok(_lock) = CrossProcessLock::acquire_blocking(Some(Duration::from_secs(5)))
                else {
                    return;
                };
                if let Some(mut live) = load_live_colab_state() {
                    if live.colab_endpoint_id == expected_ep
                        && live.colab_session_name == expected_session
                        && live.accelerator == expected_accel
                        && live.high_mem == expected_high_mem
                    {
                        if fresh.active_assignments <= 1 {
                            if let Some(rate) = fresh_rate {
                                live.cu_rate_hourly = Some(rate);
                                live.cu_rate_is_live = true;
                            }
                        }
                        live.cu_balance_snapshot = Some(fresh.balance_compute_units);
                        let _ = save_colab_state(&live);
                    }
                }
            }
        });
    }

    // Reap the detached bridge child (and any SSH tunnel watchdog) when they exit.
    if let Some(mut child) = maybe_child {
        let _ = std::thread::Builder::new()
            .name("colab-bridge-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
    if let Some(mut watchdog) = ssh_watchdog_child {
        let _ = std::thread::Builder::new()
            .name("colab-ssh-watchdog-reaper".into())
            .spawn(move || {
                let _ = watchdog.wait();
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_managed_state(owner_pid: Option<u32>, auto_stop_on_exit: bool) -> ManagedColabState {
        ManagedColabState {
            bridge_pid: 0,
            bridge_kind: ColabBridgeKind::KernelProxy,
            colab_session_name: "ai-personas".into(),
            colab_endpoint_id: Some("m-s-testendpoint123".into()),
            colab_config_path: "/tmp/colab-sessions.json".into(),
            colab_binary: "/usr/bin/colab".into(),
            auth_mode: ColabAuthMode::OAuth2,
            accelerator: ColabAccelerator::L4,
            high_mem: false,
            engine: ColabServingEngine::Vllm,
            host: "127.0.0.1".into(),
            port: DEFAULT_COLAB_CLI_PORT,
            remote_port: DEFAULT_COLAB_REMOTE_PORT,
            endpoint_base: default_endpoint_base(DEFAULT_COLAB_CLI_PORT),
            chat_completions_url: chat_completions_url_from_base(&default_endpoint_base(
                DEFAULT_COLAB_CLI_PORT,
            )),
            model_id: "Qwen/Qwen3-8B".into(),
            hf_repo: "Qwen/Qwen3-8B".into(),
            hf_file: None,
            ctx_size: 8192,
            parallel_slots: 2,
            started_unix: 1_700_000_000,
            vm_started_unix: Some(1_700_000_000),
            auth_enabled: true,
            status: "running".into(),
            bootstrap_stage: None,
            owner_pid,
            auto_stop_on_exit,
            account_email: None,
            cu_rate_hourly: None,
            cu_rate_is_live: false,
            cu_balance_snapshot: None,
            remote_gpu_name: None,
            remote_vram_gb: None,
            requested_accelerator: None,
            requested_high_mem: None,
            requested_model_id: None,
            fallback_note: None,
            prefix_caching: None,
            kv_cache_dtype: None,
            proxy_script_sha256: None,
        }
    }

    fn sample_pending_record(owner_pid: Option<u32>) -> PendingProvisionRecord {
        PendingProvisionRecord {
            session_name: "ai-personas-upgrade".into(),
            endpoint: Some("m-s-pending123456".into()),
            auth_mode: ColabAuthMode::OAuth2,
            colab_binary: "/usr/bin/colab".into(),
            started_unix: 1_700_000_000,
            owner_pid,
        }
    }

    #[test]
    fn pending_provision_ownership_and_cleanup_logic() {
        let my_pid = std::process::id();
        let other_dead_pid = u32::MAX - 1;

        // 1. Owned managed state takes precedence and honors auto_stop_on_exit.
        let owned_state = sample_managed_state(Some(my_pid), true);
        let owned_pending = sample_pending_record(Some(my_pid));
        assert_eq!(
            decide_stop_if_owned_target(Some(&owned_state), Some(&owned_pending), my_pid),
            StopIfOwnedTarget::ManagedState {
                stop_remote_vm: true
            }
        );

        let keepalive_state = sample_managed_state(Some(my_pid), false);
        assert_eq!(
            decide_stop_if_owned_target(Some(&keepalive_state), None, my_pid),
            StopIfOwnedTarget::ManagedState {
                stop_remote_vm: false
            }
        );

        // 2. When session.json is absent (mid-provision crash/cancel), owned or unowned
        //    or dead-PID pending_provision.json MUST trigger PendingProvision cleanup.
        assert_eq!(
            decide_stop_if_owned_target(None, Some(&owned_pending), my_pid),
            StopIfOwnedTarget::PendingProvision
        );
        let unowned_pending = sample_pending_record(None);
        assert_eq!(
            decide_stop_if_owned_target(None, Some(&unowned_pending), my_pid),
            StopIfOwnedTarget::PendingProvision
        );
        let dead_pending = sample_pending_record(Some(other_dead_pid));
        assert_eq!(
            decide_stop_if_owned_target(None, Some(&dead_pending), my_pid),
            StopIfOwnedTarget::PendingProvision
        );

        // 3. Pending provision owned by ANOTHER live process (self PID != caller PID) is preserved.
        let live_other_pending = sample_pending_record(Some(my_pid));
        assert_eq!(
            decide_stop_if_owned_target(None, Some(&live_other_pending), my_pid.wrapping_add(99_999)),
            StopIfOwnedTarget::None
        );

        // 4. Absent both session.json and pending_provision.json -> None.
        assert_eq!(decide_stop_if_owned_target(None, None, my_pid), StopIfOwnedTarget::None);

        // 5. Disk roundtrip & removal with private 0o600 permissions.
        let tmp_dir = tempfile::tempdir().expect("create tempdir");
        let pending_path = tmp_dir.path().join("pending_provision.json");
        save_pending_provision_to(&pending_path, &owned_pending);
        let loaded = load_pending_provision_from(&pending_path).expect("load saved pending");
        assert_eq!(loaded.session_name, "ai-personas-upgrade");
        assert_eq!(loaded.endpoint.as_deref(), Some("m-s-pending123456"));
        assert_eq!(loaded.owner_pid, Some(my_pid));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&pending_path)
                .expect("stat pending_provision.json")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        remove_pending_provision_at(&pending_path);
        assert!(load_pending_provision_from(&pending_path).is_none());
    }

    #[test]
    fn request_remote_prefetch_blocking_does_not_panic_inside_tokio() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let port = listener.local_addr().expect("listener addr").port();
        let server_thread = std::thread::spawn(move || {
            let mut received = Vec::new();
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 2048];
                    if let Ok(n) = stream.read(&mut buf) {
                        received.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 202 Accepted\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                }
            }
            received
        });

        let url = format!("http://127.0.0.1:{port}/_ap/prefetch");
        let ep_base = format!("http://127.0.0.1:{port}/v1");

        // 1. Inside a current_thread Tokio runtime (previously panicked with
        //    "Cannot start a runtime from within a runtime").
        let rt_curr = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current_thread runtime");
        let url_c = url.clone();
        let ep_c = ep_base.clone();
        rt_curr.block_on(async move {
            let res = request_remote_prefetch_blocking(&ep_c, "qwen3", Some("Qwen/Qwen3-8B"), None);
            assert!(res.is_ok(), "public helper failed inside current_thread runtime: {res:?}");
            let res2 = dispatch_remote_prefetch_blocking(
                url_c,
                "prefetch-test-token".into(),
                r#"{"model_id":"qwen3"}"#.into(),
            );
            assert!(res2.is_ok(), "dispatch failed inside current_thread runtime: {res2:?}");
        });

        // 2. Inside a multi_thread Tokio runtime.
        let rt_multi = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build multi_thread runtime");
        let url_m = url.clone();
        rt_multi.block_on(async move {
            let res = dispatch_remote_prefetch_blocking(
                url_m,
                "prefetch-test-token".into(),
                r#"{"model_id":"qwen3"}"#.into(),
            );
            assert!(res.is_ok(), "dispatch failed inside multi_thread runtime: {res:?}");
        });

        let reqs = server_thread.join().expect("join mock server");
        assert_eq!(reqs.len(), 2);
        for req_txt in &reqs {
            assert!(req_txt.starts_with("POST /_ap/prefetch HTTP/1.1"));
            assert!(req_txt
                .to_ascii_lowercase()
                .contains("authorization: bearer prefetch-test-token"));
        }
    }

    #[test]
    fn upfront_quant_validation_rejects_unsupported_fp8_nvfp4_mxfp4() {
        // FP8 rejected on T4, A100, TPU v5e-1, CPU; allowed on L4, G4, H100, TPU v6e-1.
        for bad in [
            ColabAccelerator::T4,
            ColabAccelerator::A100,
            ColabAccelerator::TpuV5e1,
            ColabAccelerator::Cpu,
        ] {
            let err = validate_quant_for_accelerator(
                bad,
                false,
                "Qwen/Qwen3-30B-A3B-FP8",
                "qwen3-30b-fp8",
                Some("FP8"),
                false,
            )
            .expect_err("FP8 must be rejected on non-FP8 accelerator");
            assert!(err.contains("FP8"));
        }
        assert!(validate_quant_for_accelerator(
            ColabAccelerator::TpuV6e1,
            false,
            "Qwen/Qwen3-30B-A3B-FP8",
            "qwen3-30b-fp8",
            Some("FP8"),
            false,
        )
        .is_ok());

        // NVFP4 rejected everywhere except Blackwell G4.
        for bad in [
            ColabAccelerator::T4,
            ColabAccelerator::L4,
            ColabAccelerator::A100,
            ColabAccelerator::H100,
            ColabAccelerator::TpuV5e1,
            ColabAccelerator::TpuV6e1,
            ColabAccelerator::Cpu,
        ] {
            let err = validate_quant_for_accelerator(
                bad,
                false,
                "nvidia/Qwen3-30B-NVFP4",
                "qwen3-nvfp4",
                Some("NVFP4"),
                false,
            )
            .expect_err("NVFP4 must be rejected on non-Blackwell accelerator");
            assert!(err.contains("NVFP4"));
        }
        assert!(validate_quant_for_accelerator(
            ColabAccelerator::G4,
            false,
            "nvidia/Qwen3-30B-NVFP4",
            "qwen3-nvfp4",
            Some("NVFP4"),
            false,
        )
        .is_ok());

        // MXFP4 rejected on T4, TPUs, and CPU; allowed on L4/A100/H100/G4.
        for bad in [
            ColabAccelerator::T4,
            ColabAccelerator::TpuV5e1,
            ColabAccelerator::TpuV6e1,
            ColabAccelerator::Cpu,
        ] {
            let err = validate_quant_for_accelerator(
                bad,
                false,
                "openai/gpt-oss-20b-MXFP4",
                "gpt-oss-20b-mxfp4",
                Some("MXFP4"),
                false,
            )
            .expect_err("MXFP4 must be rejected on unsupported accelerator");
            assert!(err.contains("MXFP4"));
        }
        assert!(validate_quant_for_accelerator(
            ColabAccelerator::H100,
            false,
            "openai/gpt-oss-20b-MXFP4",
            "gpt-oss-20b-mxfp4",
            Some("MXFP4"),
            false,
        )
        .is_ok());
    }

    #[test]
    fn normalize_colab_endpoint_base_rejects_port_zero_and_non_loopback() {
        assert_eq!(
            normalize_colab_endpoint_base("http://127.0.0.1:18081/v1").expect("valid loopback"),
            "http://127.0.0.1:18081/v1"
        );
        assert!(normalize_colab_endpoint_base("http://127.0.0.1:0/v1").is_err());
        assert!(normalize_colab_endpoint_base("http://example.com:18081/v1").is_err());
        assert!(normalize_colab_endpoint_base("https://127.0.0.1:18081/v1").is_err());
    }

    #[test]
    fn kernel_proxy_req_id_traversal_validation_and_header_auth_invariants() {
        let kp = remote_server::KERNEL_PROXY_PY;
        assert!(kp.contains(r#"_REQ_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,96}$")"#));
        assert!(kp.contains("def _is_valid_req_id(req_id: str) -> bool:"));
        assert!(kp.contains("def _runtime_request("));
        assert!(kp.contains("headers = {\"X-Colab-Runtime-Proxy-Token\": token}"));
        assert!(kp.contains("--ssh-watchdog"));
        assert!(kp.contains("selectors.DefaultSelector()"));

        let harness = r#"
import re, sys
src = sys.stdin.read()
compile(src, "kernel_proxy.py", "exec")
m = re.search(r'_REQ_ID_RE = re\.compile\(r"([^"]+)"\)', src)
assert m is not None, "_REQ_ID_RE missing"
rx = re.compile(m.group(1))
for good in ("ex_12345_abcdef", "ht_99-01_az", "A1"):
    assert rx.fullmatch(good), f"expected valid req_id: {good}"
for bad in ("", "../escape", "../../etc/passwd", "a/b", "a\\b", "foo.json", "foo bar", "a" * 97):
    assert not rx.fullmatch(bad), f"expected rejected traversal/invalid req_id: {bad!r}"
"#;
        if let Ok(mut child) = Command::new("python3")
            .arg("-c")
            .arg(harness)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(kp.as_bytes()).expect("write kernel_proxy.py");
            }
            let output = child.wait_with_output().expect("wait python3");
            assert!(
                output.status.success(),
                "python3 kernel_proxy validation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
