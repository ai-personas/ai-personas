//! Remote Colab VM inference server bootstrapper, lifecycle scripts, and
//! embedded loopback kernel-proxy deployment.
//!
//! Generates self-contained Python 3 scripts executed on a Google Colab VM via
//! `colab exec` to probe remote accelerators (T4/L4/G4/A100/H100/TPU/CPU),
//! provision and launch one of six OpenAI-compatible serving engines
//! (`llama-server`, `vllm`, `sglang`, `vllm-tpu`, `sglang-jax`, or `ollama`)
//! bound strictly to `127.0.0.1:<remote_port>`, verify `/health` and
//! authenticated `/v1/models`, and emit a structured
//! `AI_PERSONAS_COLAB_READY_JSON:` readiness report.

use super::accelerators::{ColabAccelerator, ColabServingEngine};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

/// Embedded standalone Python 3.12 loopback HTTP-to-Colab-Kernel streaming proxy.
pub const KERNEL_PROXY_PY: &str = include_str!("kernel_proxy.py");

/// Single-line stdout prefix emitted by the remote bootstrap script upon readiness.
pub const READY_MARKER_PREFIX: &str = "AI_PERSONAS_COLAB_READY_JSON:";

/// Remote `0o600` Bearer API key file written atomically on the Colab VM.
pub const REMOTE_KEY_FILE: &str = "/tmp/ai-personas-colab/server.key";

#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteServerLaunchSpec {
    pub engine: ColabServingEngine,
    pub accelerator: ColabAccelerator,
    pub high_mem: bool,
    pub model_id: String,
    pub hf_repo: String,
    pub hf_file: Option<String>,
    pub hf_extra_files: Vec<String>,
    pub sha256: Option<String>,
    pub remote_port: u16,
    pub api_key: String,
    pub ctx_size: u32,
    pub parallel_slots: u32,
    pub hf_token: Option<String>,
}

impl std::fmt::Debug for RemoteServerLaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteServerLaunchSpec")
            .field("engine", &self.engine)
            .field("accelerator", &self.accelerator)
            .field("high_mem", &self.high_mem)
            .field("model_id", &self.model_id)
            .field("hf_repo", &self.hf_repo)
            .field("hf_file", &self.hf_file)
            .field("hf_extra_files", &self.hf_extra_files)
            .field("sha256", &self.sha256)
            .field("remote_port", &self.remote_port)
            .field("api_key", &"[REDACTED]")
            .field("ctx_size", &self.ctx_size)
            .field("parallel_slots", &self.parallel_slots)
            .field(
                "hf_token",
                &self.hf_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteServerLaunchReport {
    pub engine: String,
    pub remote_pid: u32,
    pub remote_port: u16,
    pub model_id: String,
    pub ctx_size: u32,
    pub parallel_slots: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ubatch_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_unified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cont_batching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_caching: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_cache_dtype: Option<String>,
    pub gpu_name: Option<String>,
    pub vram_gb: Option<f64>,
    pub driver_version: Option<String>,
    pub tpu_detected: bool,
    pub cpu_cores: Option<u32>,
    pub ram_gb: Option<f64>,
    pub fallback_note: Option<String>,
}

#[derive(Serialize)]
struct BootstrapPayload {
    engine: String,
    accelerator: String,
    accelerator_is_gpu: bool,
    accelerator_is_tpu: bool,
    high_mem: bool,
    model_id: String,
    hf_repo: String,
    hf_file: Option<String>,
    hf_extra_files: Vec<String>,
    sha256: Option<String>,
    remote_port: u16,
    api_key: String,
    ctx_size: u32,
    parallel_slots: u32,
    hf_token: Option<String>,
    pinned_llama_cpp_tag: String,
    trust_remote_code: bool,
}

fn is_valid_api_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.starts_with('#')
        && key.bytes().all(|b| b.is_ascii_graphic())
}

fn validate_no_control_chars(label: &str, value: &str, max_len: usize) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty."));
    }
    if value.len() > max_len {
        return Err(format!("{label} exceeds maximum length ({max_len})."));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("{label} contains invalid control characters."));
    }
    Ok(())
}

fn has_leading_dash_arg(value: &str) -> bool {
    if value.starts_with('-') {
        return true;
    }
    if value.len() >= 7 && value.as_bytes()[..7].eq_ignore_ascii_case(b"ollama:") {
        return value[7..].trim_start().starts_with('-');
    }
    false
}

fn validate_repo_id(repo: &str) -> Result<(), String> {
    validate_no_control_chars("hf_repo", repo, 256)?;
    if has_leading_dash_arg(repo)
        || repo.chars().any(char::is_whitespace)
        || repo.contains("..")
        || repo.starts_with('/')
        || repo.ends_with('/')
        || repo.contains('\\')
        || repo.contains('?')
        || repo.contains('#')
    {
        return Err(format!("Invalid model repository identifier: '{repo}'."));
    }
    Ok(())
}

fn validate_relative_file_path(label: &str, path: &str) -> Result<(), String> {
    validate_no_control_chars(label, path, 512)?;
    if path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.contains('?')
        || path.contains('#')
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!("Invalid relative model file path for {label}: '{path}'."));
    }
    Ok(())
}

fn validate_optional_sha256(sha256: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = sha256.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Invalid SHA-256 digest (expected 64 hex characters): '{raw}'."
        ));
    }
    Ok(Some(raw.to_ascii_lowercase()))
}

/// Build a self-contained, injection-safe Python 3 bootstrap script for the
/// Colab VM from `spec`.
///
/// The spec is validated and embedded strictly as base64-encoded JSON (never
/// interpolated into shell commands or raw string templates).
pub fn build_bootstrap_python_script(spec: &RemoteServerLaunchSpec) -> Result<String, String> {
    if spec.remote_port == 0 {
        return Err("remote_port must be non-zero.".into());
    }
    let model_id = spec.model_id.trim();
    validate_no_control_chars("model_id", model_id, 256)?;
    if has_leading_dash_arg(model_id) {
        return Err(format!(
            "Invalid model_id (must not start with '-'): '{model_id}'."
        ));
    }

    let hf_repo = spec.hf_repo.trim();
    validate_repo_id(hf_repo)?;

    if !is_valid_api_key(&spec.api_key) {
        return Err("Refusing to build bootstrap script with invalid API key.".into());
    }

    let hf_file = spec
        .hf_file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref file) = hf_file {
        validate_relative_file_path("hf_file", file)?;
    }

    let mut hf_extra_files = Vec::with_capacity(spec.hf_extra_files.len());
    for extra in &spec.hf_extra_files {
        let trimmed = extra.trim();
        if trimmed.is_empty() {
            continue;
        }
        validate_relative_file_path("hf_extra_files", trimmed)?;
        hf_extra_files.push(trimmed.to_owned());
    }

    let sha256 = validate_optional_sha256(spec.sha256.as_deref())?;

    let hf_token = spec
        .hf_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref tok) = hf_token {
        validate_no_control_chars("hf_token", tok, 1024)?;
    }

    let resolved_engine = spec
        .engine
        .resolve(spec.accelerator, hf_file.is_some(), model_id);

    let ctx_size = if spec.ctx_size == 0 {
        8192
    } else {
        spec.ctx_size.max(2048)
    };
    let parallel_slots = spec.parallel_slots.max(1);

    let trust_remote_code = std::env::var("AI_PERSONAS_COLAB_TRUST_REMOTE_CODE")
        .ok()
        .is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        });

    let payload = BootstrapPayload {
        engine: resolved_engine.as_str().to_owned(),
        accelerator: spec.accelerator.colab_name().to_owned(),
        accelerator_is_gpu: spec.accelerator.is_gpu(),
        accelerator_is_tpu: spec.accelerator.is_tpu(),
        high_mem: spec.high_mem,
        model_id: model_id.to_owned(),
        hf_repo: hf_repo.to_owned(),
        hf_file,
        hf_extra_files,
        sha256,
        remote_port: spec.remote_port,
        api_key: spec.api_key.clone(),
        ctx_size,
        parallel_slots,
        hf_token,
        pinned_llama_cpp_tag: crate::local_llm::runtime::PINNED_LLAMA_CPP_TAG.to_owned(),
        trust_remote_code,
    };

    let json_bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("Failed serializing remote launch spec: {e}"))?;
    let spec_b64 = BASE64_STANDARD.encode(json_bytes);

    Ok(BOOTSTRAP_PYTHON_TEMPLATE.replace("__SPEC_B64__", &spec_b64))
}

/// Extract and parse the `AI_PERSONAS_COLAB_READY_JSON:<json>` line emitted by
/// the remote bootstrap script.
pub fn parse_bootstrap_report(stdout: &str) -> Result<RemoteServerLaunchReport, String> {
    let mut matched_json: Option<&str> = None;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix(READY_MARKER_PREFIX) {
            matched_json = Some(rest.trim());
        } else if let Some(idx) = trimmed.find(READY_MARKER_PREFIX) {
            matched_json = Some(trimmed[idx + READY_MARKER_PREFIX.len()..].trim());
        }
    }

    let Some(json_str) = matched_json else {
        let tail_lines: Vec<&str> = stdout
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
            .collect();
        let start = tail_lines.len().saturating_sub(15);
        let raw_snippet = tail_lines[start..].join("\n");
        let live = crate::secret_hygiene::collect_live_secrets(&[]);
        let mut snippet = crate::secret_hygiene::redact_text(&raw_snippet, &live).text;
        if snippet.len() > 1200 {
            let cut = snippet.len().saturating_sub(1200);
            let safe_cut = snippet
                .char_indices()
                .find(|&(i, _)| i >= cut)
                .map_or(0, |(i, _)| i);
            snippet = format!("…{}", &snippet[safe_cut..]);
        }
        if snippet.is_empty() {
            return Err(
                "Remote Colab bootstrap did not emit readiness marker (empty output).".into(),
            );
        }
        return Err(format!(
            "Remote Colab bootstrap did not emit readiness marker. Output tail:\n{snippet}"
        ));
    };

    let report: RemoteServerLaunchReport = serde_json::from_str(json_str)
        .map_err(|e| format!("Failed parsing remote Colab readiness JSON: {e}"))?;
    if report.remote_pid == 0 {
        return Err("Remote Colab bootstrap reported invalid PID 0.".into());
    }
    if report.remote_port == 0 {
        return Err("Remote Colab bootstrap reported invalid port 0.".into());
    }
    if report.model_id.trim().is_empty() {
        return Err("Remote Colab bootstrap reported empty model_id.".into());
    }
    Ok(report)
}

/// Build a Python 3 script that cleanly stops the remote inference process
/// listening on `remote_port` and removes `/tmp/ai-personas-colab/server.key`.
pub fn build_remote_stop_script(remote_port: u16) -> String {
    REMOTE_STOP_PYTHON_TEMPLATE.replace("__REMOTE_PORT__", &remote_port.to_string())
}

/// Build a Python 3 script that queries remote VM vitals (`nvidia-smi`,
/// `/proc/meminfo`, `/proc/loadavg`, TPU presence, `/tmp` disk headroom, and
/// managed inference server liveness) and prints a single JSON object.
pub fn build_remote_vitals_script() -> String {
    REMOTE_VITALS_PYTHON_SCRIPT.to_owned()
}

/// Build a lightweight Python 3 script that checks whether an already-running
/// remote inference server on `127.0.0.1:<remote_port>` is still alive and serving
/// `expected_model_id` using the existing `/tmp/ai-personas-colab/server.key`.
/// Allows re-attaching a dropped local bridge without restarting the remote server
/// or wiping its warm KV cache.
pub(crate) fn build_remote_probe_script(
    remote_port: u16,
    expected_model_id: &str,
    expected_api_key: &str,
) -> Result<String, String> {
    let api_key_sha256 = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(expected_api_key.as_bytes()))
    };
    let payload = serde_json::json!({
        "remote_port": remote_port,
        "expected_model_id": expected_model_id,
        "api_key_sha256": api_key_sha256,
    });
    let json_bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("Failed serializing remote probe payload: {e}"))?;
    let payload_b64 = BASE64_STANDARD.encode(json_bytes);
    Ok(REMOTE_PROBE_PYTHON_TEMPLATE.replace("__PROBE_B64__", &payload_b64))
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    crate::platform::create_private_dir_all(dir)
        .map_err(|e| format!("Failed creating directory {}: {e}", dir.display()))?;
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| format!("Failed inspecting directory {}: {e}", dir.display()))?;
    if crate::platform::is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return Err(format!("Path {} is not a real directory.", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(dir)
            .map_err(|e| {
                format!(
                    "Failed opening directory {} without following symlinks: {e}",
                    dir.display()
                )
            })?;
        dir_file
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("Failed setting 0700 permissions on {}: {e}", dir.display()))?;
    }
    Ok(())
}

/// Atomically write the embedded `kernel_proxy.py` script into `dir/kernel_proxy.py`
/// with owner-only permissions (`0o700` on Unix) and `O_NOFOLLOW` protection.
pub fn write_kernel_proxy_script(dir: &Path) -> Result<PathBuf, String> {
    ensure_private_dir(dir)?;
    let target = dir.join("kernel_proxy.py");

    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix)
        .map_err(|e| format!("Failed generating temporary file suffix: {e}"))?;
    let tmp = dir.join(format!(".kernel_proxy.py.{}.tmp", hex::encode(suffix)));

    let open_result = {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o700).custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(&tmp)
    };
    let mut file = open_result
        .map_err(|e| format!("Failed creating temporary kernel_proxy.py file: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o700)) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed setting 0700 permissions on kernel_proxy.py: {e}"));
        }
    }

    if let Err(e) = file
        .write_all(KERNEL_PROXY_PY.as_bytes())
        .and_then(|()| file.flush())
    {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed writing {}: {e}", target.display()));
    }
    drop(file);

    if let Err(e) = fs::rename(&tmp, &target) {
        #[cfg(windows)]
        {
            let _ = e;
            if let Ok(target_meta) = fs::symlink_metadata(&target) {
                if crate::platform::is_reparse_or_symlink(&target_meta) {
                    let _ = fs::remove_file(&tmp);
                    return Err(format!(
                        "Refusing to overwrite symlinked file {}",
                        target.display()
                    ));
                }
            }
            let _ = fs::remove_file(&target);
            if let Err(e2) = fs::rename(&tmp, &target) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("Failed saving {}: {e2}", target.display()));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed saving {}: {e}", target.display()));
        }
    }

    Ok(target)
}

const BOOTSTRAP_PYTHON_TEMPLATE: &str = r##"import base64
import glob
import hashlib
import http.client
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import threading
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.parse
import urllib.request

_SPEC = json.loads(base64.b64decode("__SPEC_B64__").decode("utf-8"))

WORK_DIR = "/tmp/ai-personas-colab"
BIN_ROOT = os.path.join(WORK_DIR, "bin")
CURRENT_BIN_DIR = os.path.join(BIN_ROOT, "current")
KEY_FILE = os.path.join(WORK_DIR, "server.key")
LOG_FILE = os.path.join(WORK_DIR, "server.log")
PID_FILE = os.path.join(WORK_DIR, "server.pid")
OLLAMA_META_FILE = os.path.join(WORK_DIR, "ollama-meta.json")
READY_PREFIX = "AI_PERSONAS_COLAB_READY_JSON:"


def _is_tmpfs_path(path):
    try:
        real = os.path.realpath(path)
        best_mount = ""
        best_fstype = ""
        with open("/proc/mounts", "r", encoding="utf-8", errors="replace") as fh:
            for ln in fh:
                parts = ln.split()
                if len(parts) < 3:
                    continue
                mnt = parts[1].replace("\\040", " ")
                fstype = parts[2].lower()
                if real == mnt or real.startswith(mnt.rstrip("/") + "/"):
                    if len(mnt) >= len(best_mount):
                        best_mount = mnt
                        best_fstype = fstype
        return best_fstype in ("tmpfs", "ramfs")
    except OSError:
        return False


def _resolve_storage_root():
    content_dir = "/content"
    if os.path.isdir(content_dir) and os.access(content_dir, os.W_OK):
        try:
            tmp_is_tmpfs = _is_tmpfs_path("/tmp")
            tmp_free = shutil.disk_usage("/tmp").free
            content_free = shutil.disk_usage(content_dir).free
            if tmp_is_tmpfs or (content_free - tmp_free) > (4 * 1024 * 1024 * 1024):
                cand = os.path.join(content_dir, ".ai-personas-colab")
                os.makedirs(cand, mode=0o700, exist_ok=True)
                try:
                    os.chmod(cand, 0o700)
                except OSError:
                    pass
                return cand
        except OSError:
            pass
    return WORK_DIR


STORAGE_ROOT = _resolve_storage_root()
MODELS_DIR = os.path.join(STORAGE_ROOT, "models")
HF_HOME_DIR = os.path.join(STORAGE_ROOT, "hf")
HF_HUB_CACHE_DIR = os.path.join(HF_HOME_DIR, "hub")
OLLAMA_MODELS_DIR = os.path.join(STORAGE_ROOT, "ollama-models")
VENVS_ROOT = os.path.join(STORAGE_ROOT, "venvs")

_SECRETS_TO_REDACT = [
    s for s in (_SPEC.get("api_key"), _SPEC.get("hf_token")) if isinstance(s, str) and len(s) >= 4
]


def _redact(text):
    if not text:
        return ""
    out = str(text)
    for secret in _SECRETS_TO_REDACT:
        out = out.replace(secret, "[REDACTED]")
    return out


def _log(msg):
    print(f"[ai-personas-colab] {_redact(msg)}", flush=True)


def _ensure_work_dirs():
    os.makedirs(WORK_DIR, mode=0o700, exist_ok=True)
    try:
        os.chmod(WORK_DIR, 0o700)
    except OSError:
        pass
    os.makedirs(BIN_ROOT, mode=0o700, exist_ok=True)
    os.makedirs(STORAGE_ROOT, mode=0o700, exist_ok=True)
    try:
        os.chmod(STORAGE_ROOT, 0o700)
    except OSError:
        pass
    for d in (MODELS_DIR, HF_HOME_DIR, HF_HUB_CACHE_DIR, OLLAMA_MODELS_DIR, VENVS_ROOT):
        os.makedirs(d, mode=0o700, exist_ok=True)
    os.environ["HF_HOME"] = HF_HOME_DIR
    os.environ["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    os.environ["OLLAMA_MODELS"] = OLLAMA_MODELS_DIR
    if not _SPEC.get("hf_token"):
        # Headless `colab exec` has no Colab browser UI vault; disabling implicit
        # token lookup avoids a 60s userdata.get('HF_TOKEN') timeout in every
        # huggingface_hub / transformers / vLLM process.
        os.environ.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")


def _evict_inactive_cached_models(active_repo=None, min_free_gb=12.0):
    min_free_bytes = int(float(min_free_gb) * 1024 * 1024 * 1024)
    try:
        if shutil.disk_usage(STORAGE_ROOT).free >= min_free_bytes:
            return
    except OSError:
        return

    safe_active = re.sub(r"[^A-Za-z0-9._-]+", "_", active_repo) if isinstance(active_repo, str) and active_repo else ""
    hf_active = ("models--" + active_repo.replace("/", "--")) if isinstance(active_repo, str) and active_repo else ""

    candidates = []
    if os.path.isdir(MODELS_DIR):
        try:
            for entry in os.listdir(MODELS_DIR):
                if safe_active and entry == safe_active:
                    continue
                full = os.path.join(MODELS_DIR, entry)
                if os.path.isdir(full):
                    try:
                        mtime = os.path.getmtime(full)
                    except OSError:
                        mtime = 0.0
                    candidates.append((mtime, full))
        except OSError:
            pass

    if os.path.isdir(HF_HUB_CACHE_DIR):
        try:
            for entry in os.listdir(HF_HUB_CACHE_DIR):
                if not entry.startswith("models--"):
                    continue
                if hf_active and entry == hf_active:
                    continue
                full = os.path.join(HF_HUB_CACHE_DIR, entry)
                if os.path.isdir(full):
                    try:
                        mtime = os.path.getmtime(full)
                    except OSError:
                        mtime = 0.0
                    candidates.append((mtime, full))
        except OSError:
            pass

    candidates.sort(key=lambda item: item[0])
    for _mtime, target in candidates:
        try:
            if shutil.disk_usage(STORAGE_ROOT).free >= min_free_bytes:
                break
        except OSError:
            break
        _log(f"Low disk headroom on {STORAGE_ROOT}; evicting inactive cached model {os.path.basename(target)}...")
        shutil.rmtree(target, ignore_errors=True)


def _write_key_atomic(api_key):
    tmp = os.path.join(WORK_DIR, f".server.key.{secrets.token_hex(8)}.tmp")
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp, flags, 0o600)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(api_key + "\n")
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, KEY_FILE)
        try:
            os.chmod(KEY_FILE, 0o600)
        except OSError:
            pass
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _write_sglang_auth_launcher():
    """Write a secret-free 0o600 Python launcher that injects SGLang's API key
    from the 0o600 server.key file (or SGLANG_API_KEY env var) into sys.argv
    in-process so the secret never appears in /proc/<pid>/cmdline or ps."""
    launcher_path = os.path.join(WORK_DIR, "sglang_auth_launcher.py")
    tmp = os.path.join(WORK_DIR, f".sglang_auth_launcher.{secrets.token_hex(8)}.tmp")
    source = (
        "import os, runpy, sys\n"
        "_self_dir = os.path.dirname(os.path.abspath(__file__))\n"
        "sys.path = [p for p in sys.path if os.path.abspath(p or '.') != _self_dir]\n"
        "if len(sys.argv) < 2:\n"
        "    raise SystemExit(2)\n"
        "_mod = sys.argv[1]\n"
        "_args = list(sys.argv[2:])\n"
        "_key = ''\n"
        "_kf = os.environ.get('AI_PERSONAS_SGLANG_KEY_FILE', '')\n"
        "if _kf and os.path.isfile(_kf) and not os.path.islink(_kf):\n"
        "    with open(_kf, 'r', encoding='utf-8') as _fh:\n"
        "        _key = _fh.read().strip()\n"
        "if not _key:\n"
        "    _key = os.environ.get('SGLANG_API_KEY', '').strip()\n"
        "if _key:\n"
        "    os.environ.setdefault('SGLANG_API_KEY', _key)\n"
        "    if os.environ.get('AI_PERSONAS_SGLANG_PASS_API_KEY_ARG') == '1' and '--api-key' not in _args:\n"
        "        _args = ['--api-key', _key] + _args\n"
        "sys.argv = [_mod] + _args\n"
        "runpy.run_module(_mod, run_name='__main__', alter_sys=True)\n"
    )
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp, flags, 0o600)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(source)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, launcher_path)
        try:
            os.chmod(launcher_path, 0o600)
        except OSError:
            pass
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    return launcher_path


def _log_file_size():
    try:
        return os.path.getsize(LOG_FILE)
    except OSError:
        return 0


def _read_log_since(start_offset=0, max_bytes=262144):
    try:
        with open(LOG_FILE, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            size = fh.tell()
            pos = start_offset if (start_offset and 0 < start_offset <= size) else 0
            if size - pos > max_bytes:
                pos = size - max_bytes
            fh.seek(pos)
            raw = fh.read()
        return _redact(raw.decode("utf-8", errors="replace").strip())
    except OSError:
        return ""


def _read_log_tail(max_lines=150, start_offset=0, max_bytes=524288):
    try:
        with open(LOG_FILE, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            size = fh.tell()
            pos = start_offset if (start_offset and 0 < start_offset <= size) else 0
            if size - pos > max_bytes:
                pos = size - max_bytes
            fh.seek(pos)
            raw = fh.read()
        lines = raw.decode("utf-8", errors="replace").splitlines(True)
        return _redact("".join(lines[-max_lines:]).strip()) or "(no log output)"
    except OSError:
        return "(no log output)"


def _run_cmd(args, timeout=15, env=None):
    try:
        return subprocess.run(
            args,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=timeout,
            env=env,
        )
    except Exception:
        return None


def _run_long_cmd_with_heartbeat(args, label, timeout=900, env=None):
    _log(f"{label}...")
    start = time.monotonic()
    last_beat = start
    os.makedirs(WORK_DIR, mode=0o700, exist_ok=True)
    log_path = os.path.join(
        WORK_DIR,
        f"bootstrap-step-{os.getpid()}-{threading.get_ident()}-{secrets.token_hex(6)}.log",
    )
    open_flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(log_path, open_flags, 0o600)
        try:
            os.fchmod(fd, 0o600)
        except OSError:
            pass
        with os.fdopen(fd, "wb") as lf:
            proc = subprocess.Popen(
                args,
                stdin=subprocess.DEVNULL,
                stdout=lf,
                stderr=subprocess.STDOUT,
                env=env,
                start_new_session=True,
            )
            try:
                while True:
                    rc = proc.poll()
                    if rc is not None:
                        break
                    now = time.monotonic()
                    if now - start > timeout:
                        try:
                            os.killpg(proc.pid, signal.SIGKILL)
                        except Exception:
                            try:
                                proc.kill()
                            except Exception:
                                pass
                        try:
                            proc.wait(timeout=5)
                        except Exception:
                            pass
                        raise RuntimeError(f"{label} timed out after {int(timeout)}s")
                    if now - last_beat >= 10.0:
                        _log(f"{label} still running ({int(now - start)}s elapsed)...")
                        last_beat = now
                    time.sleep(0.5)
            except BaseException:
                if proc.poll() is None:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except Exception:
                        try:
                            proc.kill()
                        except Exception:
                            pass
                    try:
                        proc.wait(timeout=5)
                    except Exception:
                        pass
                raise
        try:
            with open(log_path, "r", encoding="utf-8", errors="replace") as fh:
                tail = _redact("".join(fh.readlines()[-25:]).strip())
        except OSError:
            tail = ""
    finally:
        try:
            os.unlink(log_path)
        except OSError:
            pass
    if rc != 0:
        raise RuntimeError(f"{label} failed (exit {rc}): {tail}")
    return tail


def _has_google_tpu_pci():
    for vpath in glob.glob("/sys/bus/pci/devices/*/vendor"):
        try:
            with open(vpath, "r", encoding="utf-8") as fh:
                if fh.read().strip().lower() == "0x1ae0":
                    return True
        except OSError:
            continue
    return False


def _detect_tpu_hardware(has_nvidia_gpu=False):
    if has_nvidia_gpu:
        return False
    if glob.glob("/dev/accel*"):
        return True
    if (
        os.environ.get("TPU_NAME")
        or os.environ.get("COLAB_TPU_ADDR")
        or os.environ.get("TPU_ACCELERATOR_TYPE")
        or os.environ.get("PJRT_DEVICE", "").upper() == "TPU"
    ):
        return True
    if _has_google_tpu_pci():
        return True
    vfio_devs = [p for p in glob.glob("/dev/vfio/*") if os.path.basename(p) != "vfio"]
    if vfio_devs:
        return True
    return False


def _detect_vcpu_count():
    detected = None
    if hasattr(os, "sched_getaffinity"):
        try:
            aff = len(os.sched_getaffinity(0))
            if aff > 0:
                detected = aff
        except OSError:
            pass
    if not detected:
        nproc_res = _run_cmd(["nproc"], timeout=5)
        if nproc_res and nproc_res.returncode == 0:
            raw_nproc = nproc_res.stdout.strip()
            if raw_nproc.isdigit() and int(raw_nproc) > 0:
                detected = int(raw_nproc)
    if not detected:
        cpu_cnt = os.cpu_count()
        if cpu_cnt and cpu_cnt > 0:
            detected = int(cpu_cnt)
    if not detected:
        detected = 2

    # Respect cgroup v2/v1 CPU quota if stricter than host vCPU count.
    quota_cpus = None
    try:
        if os.path.isfile("/sys/fs/cgroup/cpu.max"):
            parts = open("/sys/fs/cgroup/cpu.max", "r", encoding="utf-8").read().strip().split()
            if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
                q, p = int(parts[0]), int(parts[1])
                if q > 0 and p > 0:
                    quota_cpus = max(1, (q + p - 1) // p)
        elif (
            os.path.isfile("/sys/fs/cgroup/cpu/cpu.cfs_quota_us")
            and os.path.isfile("/sys/fs/cgroup/cpu/cpu.cfs_period_us")
        ):
            q = int(open("/sys/fs/cgroup/cpu/cpu.cfs_quota_us", "r", encoding="utf-8").read().strip())
            p = int(open("/sys/fs/cgroup/cpu/cpu.cfs_period_us", "r", encoding="utf-8").read().strip())
            if q > 0 and p > 0:
                quota_cpus = max(1, (q + p - 1) // p)
    except Exception:
        pass
    if quota_cpus and quota_cpus < detected:
        detected = quota_cpus
    return max(1, int(detected))


def _probe_hardware():
    hw = {
        "gpu_name": None,
        "vram_gb": None,
        "driver_version": None,
        "cuda_version": None,
        "compute_cap": None,
        "tpu_detected": False,
        "cpu_cores": _detect_vcpu_count(),
        "ram_gb": None,
    }

    # Probe NVIDIA GPU via a single nvidia-smi call (+ in-process CUDA driver version query)
    res = _run_cmd(
        [
            "nvidia-smi",
            "--query-gpu=name,memory.total,driver_version,compute_cap",
            "--format=csv,noheader,nounits",
        ],
        timeout=10,
    )
    if res and res.returncode == 0 and res.stdout.strip():
        lines = [ln.strip() for ln in res.stdout.splitlines() if ln.strip()]
        total_mib = 0.0
        for idx, ln in enumerate(lines):
            parts = [p.strip() for p in ln.split(",")]
            if len(parts) >= 3:
                if idx == 0:
                    hw["gpu_name"] = parts[0] or None
                    hw["driver_version"] = parts[2] or None
                    if len(parts) >= 4:
                        try:
                            hw["compute_cap"] = float(parts[3])
                        except ValueError:
                            pass
                try:
                    total_mib += float(parts[1])
                except ValueError:
                    pass
        if total_mib > 0.0:
            hw["vram_gb"] = round(total_mib / 1024.0, 2)

        try:
            import ctypes
            _cu_ver = ctypes.c_int(0)
            _libcuda = ctypes.CDLL("libcuda.so.1")
            if _libcuda.cuDriverGetVersion(ctypes.byref(_cu_ver)) == 0 and _cu_ver.value > 0:
                hw["cuda_version"] = f"{_cu_ver.value // 1000}.{(_cu_ver.value % 1000) // 10}"
        except Exception:
            pass
        if not hw["cuda_version"]:
            try:
                with open("/usr/local/cuda/version.json", "r", encoding="utf-8") as _vf:
                    _vdata = json.load(_vf)
                _cv = (_vdata.get("cuda") or {}).get("version")
                if isinstance(_cv, str):
                    _m = re.match(r"([0-9]+\.[0-9]+)", _cv.strip())
                    if _m:
                        hw["cuda_version"] = _m.group(1)
            except Exception:
                pass

    # Probe TPU presence (require actual TPU device, TPU env, Google TPU PCI 0x1ae0,
    # or VFIO device on a non-GPU VM; never treat installed libtpu alone as TPU hardware).
    hw["tpu_detected"] = _detect_tpu_hardware(has_nvidia_gpu=bool(hw["gpu_name"]))

    # Probe RAM from /proc/meminfo and cap by cgroup memory limit when tighter
    try:
        with open("/proc/meminfo", "r", encoding="utf-8") as fh:
            for ln in fh:
                if ln.startswith("MemTotal:"):
                    kb = int(ln.split()[1])
                    hw["ram_gb"] = round(kb / (1024.0 * 1024.0), 2)
                    break
    except Exception:
        pass
    for lim_path in ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"):
        if os.path.isfile(lim_path):
            try:
                raw_lim = open(lim_path, "r", encoding="utf-8").read().strip()
                if raw_lim.isdigit():
                    lim_val = int(raw_lim)
                    if 0 < lim_val < (1 << 58):
                        lim_gb = round(lim_val / (1024.0 * 1024.0 * 1024.0), 2)
                        if hw["ram_gb"] is None or lim_gb < hw["ram_gb"]:
                            hw["ram_gb"] = lim_gb
                        break
            except Exception:
                pass

    return hw


def _pid_alive(pid):
    if pid <= 1:
        return False
    try:
        reaped_pid, _ = os.waitpid(pid, os.WNOHANG)
        if reaped_pid == pid:
            return False
    except (ChildProcessError, OSError):
        pass
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    except OSError:
        return False
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as fh:
            stat_txt = fh.read()
        rparen = stat_txt.rfind(")")
        if rparen != -1:
            rest = stat_txt[rparen + 1 :].lstrip()
            if rest and rest[0] in ("Z", "X", "x"):
                return False
    except FileNotFoundError:
        return False
    except OSError:
        pass
    return True


def _find_pids_listening_on_port(port):
    target_hex = f"{int(port):04X}"
    inodes = set()
    for tcp_file in ("/proc/net/tcp", "/proc/net/tcp6"):
        if not os.path.isfile(tcp_file):
            continue
        try:
            with open(tcp_file, "r", encoding="utf-8") as fh:
                next(fh, None)
                for ln in fh:
                    cols = ln.split()
                    if len(cols) < 10:
                        continue
                    local_addr = cols[1]
                    state = cols[3]
                    inode = cols[9]
                    if state == "0A" and ":" in local_addr:
                        if local_addr.rsplit(":", 1)[1].upper() == target_hex:
                            inodes.add(inode)
        except OSError:
            pass
    if not inodes:
        return []

    protected_pids, _ = _protected_pids_and_pgids()
    pids = set()
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in protected_pids:
            continue
        fd_dir = f"/proc/{pid}/fd"
        try:
            for fd_name in os.listdir(fd_dir):
                try:
                    target = os.readlink(os.path.join(fd_dir, fd_name))
                except OSError:
                    continue
                if target.startswith("socket:[") and target.endswith("]"):
                    if target[8:-1] in inodes:
                        pids.add(pid)
                        break
        except OSError:
            continue
    return sorted(pids)


def _protected_pids_and_pgids():
    protected_pids = {0, 1}
    protected_pgids = {0, 1}
    try:
        protected_pgids.add(os.getpgrp())
    except OSError:
        pass
    cur = os.getpid()
    for _ in range(128):
        if cur <= 1 or cur in protected_pids:
            break
        protected_pids.add(cur)
        ppid = 0
        try:
            with open(f"/proc/{cur}/stat", "r", encoding="utf-8", errors="replace") as fh:
                stat_txt = fh.read()
            rparen = stat_txt.rfind(")")
            if rparen != -1:
                fields = stat_txt[rparen + 1 :].split()
                if len(fields) >= 3:
                    ppid = int(fields[1])
                    pgrp = int(fields[2])
                    if pgrp > 0:
                        protected_pgids.add(pgrp)
        except Exception:
            try:
                protected_pgids.add(os.getpgid(cur))
            except OSError:
                pass
            if cur == os.getpid():
                ppid = os.getppid()
        if ppid <= 1:
            break
        cur = ppid
    return protected_pids, protected_pgids


_KNOWN_ENGINE_CMDLINE_TOKENS = (
    "llama-server",
    "vllm",
    "sglang",
    "sgl_jax",
    "sglang_jax",
    "ollama",
    "ai-personas-colab",
    "ai-personas-vllm",
    "ai-personas-sglang",
)


def _pid_looks_like_managed_engine(pid):
    if pid <= 1 or not _pid_alive(pid):
        return False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            raw = fh.read(8192)
        cmdline = raw.replace(b"\x00", b" ").decode("utf-8", errors="replace").lower()
    except OSError:
        return False
    return any(tok in cmdline for tok in _KNOWN_ENGINE_CMDLINE_TOKENS)


def _terminate_pid(pid, wait_secs=4.0):
    protected_pids, protected_pgids = _protected_pids_and_pgids()
    if pid <= 1 or pid in protected_pids:
        return
    pgid = None
    try:
        cand_pgid = os.getpgid(pid)
        if cand_pgid > 1 and cand_pgid not in protected_pgids:
            pgid = cand_pgid
    except OSError:
        pgid = None

    sent_term = False
    if pgid is not None:
        try:
            os.killpg(pgid, signal.SIGTERM)
            sent_term = True
        except OSError:
            pass
    if not sent_term:
        try:
            os.kill(pid, signal.SIGTERM)
            sent_term = True
        except OSError:
            return

    def _group_alive():
        if _pid_alive(pid):
            return True
        if pgid is not None and pgid > 1 and pgid not in protected_pgids:
            try:
                os.killpg(pgid, 0)
                return True
            except PermissionError:
                return True
            except OSError:
                return False
        return False

    deadline = time.monotonic() + wait_secs
    while time.monotonic() < deadline:
        if not _group_alive():
            return
        time.sleep(0.15)
    if pgid is not None and pgid > 1 and pgid not in protected_pgids:
        try:
            os.killpg(pgid, signal.SIGKILL)
        except OSError:
            pass
    if _pid_alive(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    reap_deadline = time.monotonic() + 1.5
    while time.monotonic() < reap_deadline:
        if not _group_alive():
            return
        time.sleep(0.05)


def _tpu_lock_holders(include_vfio=True):
    holders = set()
    try:
        proc_entries = os.listdir("/proc")
    except OSError:
        return []
    for entry in proc_entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid <= 1 or not _pid_alive(pid):
            continue
        fd_dir = f"/proc/{pid}/fd"
        try:
            fd_names = os.listdir(fd_dir)
        except OSError:
            continue
        for fd_name in fd_names:
            try:
                target = os.readlink(os.path.join(fd_dir, fd_name))
            except OSError:
                continue
            clean = target[:-10] if target.endswith(" (deleted)") else target
            if (
                clean == "/tmp/libtpu_lockfile"
                or clean.startswith("/dev/accel")
                or (
                    include_vfio
                    and clean.startswith("/dev/vfio/")
                    and os.path.basename(clean) != "vfio"
                )
            ):
                holders.add(pid)
                break
    return sorted(holders)


def _release_tpu_lock(include_vfio=True):
    protected_pids, _ = _protected_pids_and_pgids()
    holders = _tpu_lock_holders(include_vfio=include_vfio)
    protected_holders = sorted(set(holders) & protected_pids)
    if protected_holders:
        raise RuntimeError(
            f"TPU device (/tmp/libtpu_lockfile, /dev/accel*, or /dev/vfio/*) is currently held by "
            f"protected/ancestor process(es) {protected_holders} (likely the active Colab Jupyter kernel). "
            "Restart the Colab runtime/kernel (e.g., via 'colab restart') before launching on TPU."
        )
    for pid in holders:
        if pid in protected_pids:
            continue
        _log(f"Releasing TPU device lock held by PID {pid}...")
        _terminate_pid(pid, wait_secs=4.0)

    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        remaining = _tpu_lock_holders(include_vfio=include_vfio)
        if not remaining:
            break
        rem_protected = sorted(set(remaining) & protected_pids)
        if rem_protected:
            raise RuntimeError(
                f"TPU device lock is held by protected/ancestor process(es) {rem_protected} "
                "(likely the active Colab Jupyter kernel). Restart the Colab runtime/kernel before launching on TPU."
            )
        time.sleep(0.2)

    remaining = _tpu_lock_holders(include_vfio=include_vfio)
    if remaining:
        raise RuntimeError(
            f"TPU device lock is still held by PID(s) {remaining}; restart the Colab runtime to release it."
        )
    if os.path.lexists("/tmp/libtpu_lockfile"):
        try:
            os.unlink("/tmp/libtpu_lockfile")
        except OSError:
            pass


def _stop_prior_listener(port):
    pids = []
    if os.path.isfile(PID_FILE):
        try:
            with open(PID_FILE, "r", encoding="utf-8") as fh:
                old_pid = int(fh.read().strip())
            if old_pid > 1 and _pid_looks_like_managed_engine(old_pid):
                pids.append(old_pid)
        except Exception:
            pass
        try:
            os.unlink(PID_FILE)
        except OSError:
            pass

    for p in _find_pids_listening_on_port(port):
        if p not in pids:
            pids.append(p)

    for pid in pids:
        _log(f"Stopping previous remote listener PID {pid} on port {port}...")
        _terminate_pid(pid)

    deadline = time.monotonic() + 5.0
    while time.monotonic() < deadline:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            try:
                s.bind(("127.0.0.1", int(port)))
                return
            except OSError:
                time.sleep(0.2)


def _is_hf_https_url(url):
    try:
        parsed = urllib.parse.urlparse(url)
    except Exception:
        return False
    if (parsed.scheme or "").lower() != "https":
        return False
    host = (parsed.hostname or "").lower().rstrip(".")
    return (
        host in ("huggingface.co", "hf.co")
        or host.endswith(".huggingface.co")
        or host.endswith(".hf.co")
    )


class _SafeHfRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Enforce HTTPS-only redirects and strip Authorization header when redirecting
    off Hugging Face HTTPS hosts so signed CDN/LFS URLs never reject conflicting
    credentials and tokens never leak over scheme downgrades or third-party hosts."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        resolved_url = urllib.parse.urljoin(req.full_url, newurl)
        parsed_redir = urllib.parse.urlparse(resolved_url)
        if (parsed_redir.scheme or "").lower() != "https":
            raise urllib.error.HTTPError(
                resolved_url,
                code,
                f"Refusing non-HTTPS redirect to scheme {parsed_redir.scheme!r}",
                headers,
                fp,
            )
        new_req = super().redirect_request(req, fp, code, msg, headers, resolved_url)
        if new_req is not None:
            if req.get_method() == "HEAD":
                new_req.method = "HEAD"
            if not _is_hf_https_url(resolved_url):
                new_req.remove_header("Authorization")
                new_req.remove_header("authorization")
                if hasattr(new_req, "unredirected_hdrs"):
                    new_req.unredirected_hdrs.pop("Authorization", None)
                    new_req.unredirected_hdrs.pop("authorization", None)
        return new_req


_URL_OPENER = urllib.request.build_opener(_SafeHfRedirectHandler())


def _file_has_gguf_magic(path):
    try:
        with open(path, "rb") as fh:
            return fh.read(4) == b"GGUF"
    except OSError:
        return False


def _file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            blk = fh.read(1024 * 1024)
            if not blk:
                break
            h.update(blk)
    return h.hexdigest().lower()


def _download_file(url, dest_path, hf_token=None, expected_sha256=None, check_gguf_magic=False, label=None):
    os.makedirs(os.path.dirname(dest_path), exist_ok=True)
    nice_label = label or os.path.basename(dest_path)

    if os.path.isfile(dest_path) and os.path.getsize(dest_path) > 0:
        magic_ok = (not check_gguf_magic) or _file_has_gguf_magic(dest_path)
        sha_ok = (not expected_sha256) or (_file_sha256(dest_path) == expected_sha256.lower())
        if magic_ok and sha_ok:
            _log(f"Reusing cached {nice_label}")
            return dest_path
        try:
            os.unlink(dest_path)
        except OSError:
            pass

    parallel_part_path = dest_path + ".parallel.part"
    seq_part_path = dest_path + ".seq.part"

    def _try_parallel_range_download():
        import concurrent.futures
        import threading
        probe_headers = {"User-Agent": "ai-personas-colab/0.3", "Range": "bytes=0-0"}
        if hf_token and _is_hf_https_url(url):
            probe_headers["Authorization"] = f"Bearer {hf_token}"
        try:
            probe_req = urllib.request.Request(url, headers=probe_headers)
            with _URL_OPENER.open(probe_req, timeout=20) as pr:
                if getattr(pr, "status", 200) != 206:
                    return False
                cr = (pr.headers.get("Content-Range") or "").strip()
                if not cr.startswith("bytes 0-0/") or "/" not in cr:
                    return False
                total_len = int(cr.rsplit("/", 1)[1])
                expected_etag = (pr.headers.get("ETag") or "").strip() or None
        except urllib.error.HTTPError as err:
            if err.code in (401, 403):
                raise RuntimeError(
                    f"Download failed for {nice_label} (HTTP {err.code}): repository may be gated "
                    "or private; configure a valid HF_TOKEN with access granted to this repo."
                ) from err
            if err.code == 404:
                raise RuntimeError(
                    f"Download failed for {nice_label} (HTTP 404): file not found in repository."
                ) from err
            return False
        except Exception:
            return False
        if total_len < 32 * 1024 * 1024:
            return False
        with open(parallel_part_path, "wb") as f:
            f.truncate(total_len)
        workers = 8
        chunk_size = (total_len + workers - 1) // workers
        ranges = []
        for idx in range(workers):
            start = idx * chunk_size
            if start >= total_len:
                break
            end = min(total_len - 1, start + chunk_size - 1)
            ranges.append((start, end))
        progress_bytes = [0]
        progress_lock = threading.Lock()
        last_log_t = [time.monotonic()]
        abort_event = threading.Event()
        _log(f"Downloading {nice_label} ({total_len / (1024*1024):.1f} MiB via {len(ranges)} parallel streams)...")

        def _fetch_range(bounds):
            start, end = bounds
            expected_cr = f"bytes {start}-{end}/{total_len}"
            for r_attempt in range(3):
                if abort_event.is_set():
                    return False
                r_headers = {
                    "User-Agent": "ai-personas-colab/0.3",
                    "Range": f"bytes={start}-{end}",
                }
                if hf_token and _is_hf_https_url(url):
                    r_headers["Authorization"] = f"Bearer {hf_token}"
                r_req = urllib.request.Request(url, headers=r_headers)
                attempt_written = 0
                try:
                    with _URL_OPENER.open(r_req, timeout=60) as resp:
                        if getattr(resp, "status", 0) != 206:
                            raise RuntimeError(f"Expected HTTP 206 for range request, got {getattr(resp, 'status', 0)}")
                        resp_cr = (resp.headers.get("Content-Range") or "").strip()
                        if resp_cr != expected_cr:
                            raise RuntimeError(
                                f"Content-Range mismatch: got {resp_cr!r}, expected {expected_cr!r}"
                            )
                        if expected_etag:
                            resp_etag = (resp.headers.get("ETag") or "").strip()
                            if resp_etag and resp_etag != expected_etag:
                                abort_event.set()
                                raise RuntimeError(
                                    f"ETag mismatch during parallel download: got {resp_etag!r}, expected {expected_etag!r}"
                                )
                        offset = start
                        with open(parallel_part_path, "r+b") as fh:
                            fh.seek(offset)
                            while offset <= end:
                                if abort_event.is_set():
                                    return False
                                want = min(1024 * 512, end - offset + 1)
                                data = resp.read(want)
                                if not data:
                                    break
                                fh.write(data)
                                n = len(data)
                                offset += n
                                attempt_written += n
                                with progress_lock:
                                    progress_bytes[0] += n
                                    now_t = time.monotonic()
                                    if now_t - last_log_t[0] >= 5.0:
                                        pct = (progress_bytes[0] * 100.0) / total_len
                                        _log(
                                            f"Downloading {nice_label}: "
                                            f"{progress_bytes[0] / (1024*1024):.1f}/{total_len / (1024*1024):.1f} MiB ({pct:.0f}%)"
                                        )
                                        last_log_t[0] = now_t
                        if offset <= end:
                            raise RuntimeError("truncated range stream")
                        return True
                except Exception as exc:
                    if attempt_written > 0:
                        with progress_lock:
                            progress_bytes[0] = max(0, progress_bytes[0] - attempt_written)
                    if abort_event.is_set() or (
                        isinstance(exc, urllib.error.HTTPError) and exc.code in (401, 403, 404)
                    ):
                        abort_event.set()
                        raise
                    if r_attempt == 2:
                        abort_event.set()
                        raise
                    time.sleep(1.5 * (r_attempt + 1))
            return False

        completed = False
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=len(ranges)) as pool:
                futs = [pool.submit(_fetch_range, b) for b in ranges]
                for fut in futs:
                    fut.result()
            completed = (
                (not abort_event.is_set())
                and os.path.isfile(parallel_part_path)
                and os.path.getsize(parallel_part_path) == total_len
            )
            return completed
        except Exception as exc:
            abort_event.set()
            _log(f"Parallel range download fallback for {nice_label}: {exc}")
            return False
        finally:
            if not completed and os.path.lexists(parallel_part_path):
                try:
                    os.unlink(parallel_part_path)
                except OSError:
                    pass

    if not (os.path.isfile(seq_part_path) and os.path.getsize(seq_part_path) > 0):
        try:
            if _try_parallel_range_download():
                if check_gguf_magic and not _file_has_gguf_magic(parallel_part_path):
                    raise RuntimeError(f"Downloaded file {nice_label} failed GGUF header magic verification")
                if expected_sha256:
                    actual = _file_sha256(parallel_part_path)
                    if actual != expected_sha256.lower():
                        raise RuntimeError(
                            f"SHA-256 mismatch for {nice_label}: expected {expected_sha256.lower()}, got {actual}"
                        )
                os.replace(parallel_part_path, dest_path)
                return dest_path
        finally:
            if os.path.lexists(parallel_part_path):
                try:
                    os.unlink(parallel_part_path)
                except OSError:
                    pass

    total = None
    downloaded = 0
    for attempt in range(3):
        existing = os.path.getsize(seq_part_path) if os.path.isfile(seq_part_path) else 0
        headers = {"User-Agent": "ai-personas-colab/0.3"}
        if hf_token and _is_hf_https_url(url):
            headers["Authorization"] = f"Bearer {hf_token}"
        if existing > 0:
            headers["Range"] = f"bytes={existing}-"

        req = urllib.request.Request(url, headers=headers)
        try:
            with _URL_OPENER.open(req, timeout=60) as resp:
                status = getattr(resp, "status", 200)
                if status == 206 and existing > 0:
                    mode = "ab"
                    downloaded = existing
                    cr = resp.headers.get("Content-Range", "")
                    total = None
                    if "/" in cr:
                        try:
                            total = int(cr.rsplit("/", 1)[1])
                        except ValueError:
                            total = None
                else:
                    mode = "wb"
                    downloaded = 0
                    cl = resp.headers.get("Content-Length")
                    total = int(cl) if (cl and cl.isdigit()) else None

                _log(f"Downloading {nice_label}...")
                last_log = time.monotonic()
                with open(seq_part_path, mode) as out_fh:
                    while True:
                        chunk = resp.read(1024 * 512)
                        if not chunk:
                            break
                        out_fh.write(chunk)
                        downloaded += len(chunk)
                        now = time.monotonic()
                        if now - last_log >= 5.0:
                            if total and total > 0:
                                pct = (downloaded * 100.0) / total
                                _log(
                                    f"Downloading {nice_label}: "
                                    f"{downloaded / (1024*1024):.1f}/{total / (1024*1024):.1f} MiB ({pct:.0f}%)"
                                )
                            else:
                                _log(f"Downloading {nice_label}: {downloaded / (1024*1024):.1f} MiB")
                            last_log = now
                if total is not None and downloaded != total:
                    raise RuntimeError(
                        f"Truncated download for {nice_label}: received {downloaded} of {total} bytes"
                    )
                break
        except urllib.error.HTTPError as err:
            if err.code == 416 and existing > 0:
                try:
                    os.unlink(seq_part_path)
                except OSError:
                    pass
                continue
            if err.code in (401, 403):
                raise RuntimeError(
                    f"Download failed for {nice_label} (HTTP {err.code}): repository may be gated "
                    "or private; configure a valid HF_TOKEN with access granted to this repo."
                ) from err
            if err.code == 404:
                raise RuntimeError(f"Download failed for {nice_label} (HTTP 404)") from err
            if attempt == 2:
                raise RuntimeError(f"Download failed for {nice_label} (HTTP {err.code})") from err
            time.sleep(2 ** attempt)
        except Exception as exc:
            if attempt == 2:
                raise RuntimeError(f"Download failed for {nice_label}: {exc}") from exc
            time.sleep(2 ** attempt)

    if not os.path.isfile(seq_part_path) or os.path.getsize(seq_part_path) == 0:
        raise RuntimeError(f"Downloaded file {nice_label} is empty")
    if total is not None and os.path.getsize(seq_part_path) != total:
        raise RuntimeError(
            f"Truncated download for {nice_label}: file size {os.path.getsize(seq_part_path)} != expected {total}"
        )
    if check_gguf_magic and not _file_has_gguf_magic(seq_part_path):
        try:
            os.unlink(seq_part_path)
        except OSError:
            pass
        raise RuntimeError(f"Downloaded file {nice_label} failed GGUF header magic verification")
    if expected_sha256:
        actual = _file_sha256(seq_part_path)
        if actual != expected_sha256.lower():
            try:
                os.unlink(seq_part_path)
            except OSError:
                pass
            raise RuntimeError(
                f"SHA-256 mismatch for {nice_label}: expected {expected_sha256.lower()}, got {actual}"
            )
    os.replace(seq_part_path, dest_path)
    return dest_path


def _safe_extract_tar_gz(archive_path, dest_dir):
    shutil.rmtree(dest_dir, ignore_errors=True)
    os.makedirs(dest_dir, exist_ok=True)
    real_dest = os.path.realpath(dest_dir)
    with tarfile.open(archive_path, "r:gz") as tf:
        for member in tf.getmembers():
            name = member.name.lstrip("/")
            if not name or name.startswith(".."):
                continue
            parts = [p for p in name.split("/") if p not in ("", ".")]
            if any(p == ".." for p in parts):
                continue
            target_path = os.path.realpath(os.path.join(real_dest, *parts))
            if not (target_path == real_dest or target_path.startswith(real_dest + os.sep)):
                continue
            if member.isdir():
                os.makedirs(target_path, exist_ok=True)
            elif member.issym():
                link = member.linkname
                if os.path.isabs(link) or ".." in link.split("/"):
                    continue
                os.makedirs(os.path.dirname(target_path), exist_ok=True)
                try:
                    if os.path.lexists(target_path):
                        os.unlink(target_path)
                    os.symlink(link, target_path)
                except OSError:
                    pass
            elif member.isfile():
                os.makedirs(os.path.dirname(target_path), exist_ok=True)
                src = tf.extractfile(member)
                if src is not None:
                    with src, open(target_path, "wb") as dst:
                        shutil.copyfileobj(src, dst)
                    try:
                        mode = member.mode & 0o755
                        os.chmod(target_path, mode if mode else 0o644)
                    except OSError:
                        pass


def _copy_shared_libs(src_dir, dst_dir):
    copied = 0
    for root, _, files in os.walk(src_dir):
        for fname in files:
            low = fname.lower()
            if not (low.endswith(".so") or ".so." in low):
                continue
            src = os.path.join(root, fname)
            dst = os.path.join(dst_dir, fname)
            if os.path.abspath(src) == os.path.abspath(dst):
                continue
            if os.path.lexists(dst):
                try:
                    os.unlink(dst)
                except OSError:
                    pass
            if os.path.islink(src):
                link_target = os.readlink(src)
                if "/" not in link_target and link_target not in ("", ".", ".."):
                    os.symlink(link_target, dst)
                    copied += 1
                    continue
            if os.path.isfile(src):
                shutil.copy2(src, dst)
                try:
                    os.chmod(dst, 0o755)
                except OSError:
                    pass
                copied += 1
    return copied


def _llama_env(lib_dir):
    env = os.environ.copy()
    env.pop("LLAMA_API_KEY", None)
    env.pop("LLAMA_ARG_API_KEY_FILE", None)
    ld_parts = []
    if lib_dir:
        ld_parts.append(lib_dir)
    for extra in (
        "/usr/local/cuda/compat",
        "/usr/local/cuda/lib64",
        "/usr/local/cuda/targets/x86_64-linux/lib",
    ):
        if os.path.isdir(extra):
            ld_parts.append(extra)
    if env.get("LD_LIBRARY_PATH"):
        ld_parts.append(env["LD_LIBRARY_PATH"])
    env["LD_LIBRARY_PATH"] = ":".join(ld_parts)
    return env


def _verify_llama_binary(bin_path, lib_dir):
    res = _run_cmd([bin_path, "--version"], timeout=10, env=_llama_env(lib_dir))
    return bool(res and res.returncode == 0)


def _probe_llama_gpu_devices(bin_path, lib_dir):
    res = _run_cmd([bin_path, "--list-devices"], timeout=10, env=_llama_env(lib_dir))
    if not res or res.returncode != 0:
        return []
    devices = []
    for stream in (res.stdout, res.stderr):
        in_section = False
        for line in stream.splitlines():
            trimmed = line.strip()
            if not in_section:
                if trimmed.lower().startswith("available devices:"):
                    in_section = True
                continue
            if not trimmed:
                break
            if not (line.startswith(" ") or line.startswith("\t")):
                break
            low = trimmed.lower()
            if (
                low in ("(none)", "none")
                or "llvmpipe" in low
                or "lavapipe" in low
                or "swiftshader" in low
                or "softpipe" in low
            ):
                continue
            if ":" not in low:
                continue
            prefix = low.split(":", 1)[0].strip()
            if any(prefix.startswith(b) for b in ("cuda", "rocm", "hip", "vulkan", "sycl", "opencl")):
                if trimmed not in devices:
                    devices.append(trimmed)
    return devices


_PROBE_CACHE_PATH = os.path.join(WORK_DIR, "probe_cache.json")


def _probe_cache_key(tag, bin_path):
    try:
        st = os.stat(bin_path)
        return f"{tag}:{os.path.realpath(bin_path)}:{int(st.st_mtime)}:{st.st_size}"
    except OSError:
        return f"{tag}:{bin_path}"


def _probe_cache_get(tag, bin_path):
    try:
        with open(_PROBE_CACHE_PATH, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        if isinstance(data, dict):
            return data.get(_probe_cache_key(tag, bin_path))
    except Exception:
        pass
    return None


def _probe_cache_put(tag, bin_path, value):
    try:
        data = {}
        if os.path.isfile(_PROBE_CACHE_PATH):
            with open(_PROBE_CACHE_PATH, "r", encoding="utf-8") as fh:
                loaded = json.load(fh)
            if isinstance(loaded, dict):
                data = loaded
        data[_probe_cache_key(tag, bin_path)] = value
        tmp = _PROBE_CACHE_PATH + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(data, fh)
        os.replace(tmp, _PROBE_CACHE_PATH)
    except Exception:
        pass


def _llama_help_text(bin_path, lib_dir):
    cached = _probe_cache_get("llama_help", bin_path)
    if isinstance(cached, str) and cached:
        return cached
    res = _run_cmd([bin_path, "--help"], timeout=10, env=_llama_env(lib_dir))
    if not res:
        return ""
    txt = (res.stdout or "") + "\n" + (res.stderr or "")
    if txt.strip():
        _probe_cache_put("llama_help", bin_path, txt)
    return txt


def _cuda_at_least(ver_str, req_major, req_minor):
    if not ver_str:
        return False
    parts = ver_str.strip().split(".")
    try:
        major = int(parts[0])
        minor = int(parts[1]) if len(parts) > 1 else 0
    except ValueError:
        return False
    return major > req_major or (major == req_major and minor >= req_minor)


def _parse_cuda_asset_version(asset_name):
    m = re.search(r"-cuda-(\d+)\.(\d+)-", asset_name)
    if not m:
        return None
    try:
        return int(m.group(1)), int(m.group(2))
    except ValueError:
        return None


def _parse_llama_build_num(tag):
    if not tag:
        return None
    s = str(tag).strip()
    if len(s) >= 2 and s[0] in ("b", "B") and s[1:].isdigit():
        return int(s[1:])
    return None


def _llama_tag_at_least(installed_tag, required_tag):
    if not installed_tag or not required_tag:
        return False
    if str(installed_tag).strip() == str(required_tag).strip():
        return True
    i_num = _parse_llama_build_num(installed_tag)
    r_num = _parse_llama_build_num(required_tag)
    if i_num is not None and r_num is not None:
        return i_num >= r_num
    return False


def _fetch_latest_llama_release_candidates(want_gpu, cuda_ver=None, min_tag=None):
    # Query recent releases (not /releases/latest) because ggml-org/llama.cpp ships
    # patched binary builds under continuous bNNNNN prerelease tags while semver tags
    # (e.g. v1.2.0) may contain only nightly-tag.txt without binary archives.
    url = "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10"
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "ai-personas-colab/0.4",
            "Accept": "application/vnd.github+json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            releases = json.loads(resp.read().decode("utf-8", errors="replace"))
    except Exception:
        return []
    if not isinstance(releases, list):
        return []

    min_num = _parse_llama_build_num(min_tag) or 0
    best_rel = None
    best_num = -1
    for rel in releases:
        if not isinstance(rel, dict) or rel.get("draft"):
            continue
        rtag = str(rel.get("tag_name") or "").strip()
        rnum = _parse_llama_build_num(rtag)
        if rnum is None or rnum < min_num:
            continue
        r_assets = rel.get("assets") or []
        if want_gpu:
            has_ubuntu_bin = any(
                isinstance(a, dict)
                and (
                    (
                        str(a.get("name") or "").startswith(f"llama-{rtag}-bin-ubuntu-cuda-")
                        or str(a.get("name") or "") == f"llama-{rtag}-bin-ubuntu-vulkan-x64.tar.gz"
                    )
                    and str(a.get("name") or "").endswith("-x64.tar.gz")
                )
                for a in r_assets
            )
        else:
            has_ubuntu_bin = any(
                isinstance(a, dict)
                and str(a.get("name") or "").startswith(f"llama-{rtag}-bin-ubuntu-")
                and str(a.get("name") or "").endswith("-x64.tar.gz")
                for a in r_assets
            )
        if has_ubuntu_bin and rnum > best_num:
            best_num = rnum
            best_rel = rel

    if best_rel is None:
        return []

    tag = str(best_rel.get("tag_name") or "").strip()
    assets = best_rel.get("assets") or []
    by_name = {}
    for a in assets:
        if isinstance(a, dict) and a.get("name") and a.get("browser_download_url"):
            by_name[str(a["name"])] = str(a["browser_download_url"])

    candidates = []
    if want_gpu:
        cuda_assets = sorted(
            [
                n
                for n in by_name
                if n.startswith("llama-")
                and "-bin-ubuntu-cuda-" in n
                and n.endswith("-x64.tar.gz")
            ],
            reverse=True,
        )
        cuda_13_compat = []
        cuda_12_compat = []
        cuda_12_other = []
        cuda_other = []
        for name in cuda_assets:
            ver = _parse_cuda_asset_version(name)
            if ver is not None:
                maj, minor = ver
                if maj >= 13:
                    # Filter CUDA 13.x+ assets by probed driver version.
                    if cuda_ver and not _cuda_at_least(cuda_ver, maj, minor):
                        continue
                    cuda_13_compat.append((ver, name))
                elif maj == 12:
                    if cuda_ver and _cuda_at_least(cuda_ver, maj, minor):
                        cuda_12_compat.append((ver, name))
                    else:
                        cuda_12_other.append((ver, name))
                else:
                    cuda_other.append((ver, name))
            else:
                cuda_other.append(((0, 0), name))

        cuda_13_names = [n for _, n in sorted(cuda_13_compat, reverse=True)]
        cuda_12_names = [n for _, n in sorted(cuda_12_compat, reverse=True)] + [
            n for _, n in sorted(cuda_12_other, reverse=True)
        ]
        cuda_other_names = [n for _, n in sorted(cuda_other, reverse=True)]

        if cuda_ver and _cuda_at_least(cuda_ver, 13, 0):
            ordered_cuda = cuda_13_names + cuda_12_names + cuda_other_names
        else:
            ordered_cuda = cuda_12_names + cuda_13_names + cuda_other_names

        for name in ordered_cuda:
            cudart_name = "cudart-" + name
            cudart_pair = (cudart_name, by_name[cudart_name]) if cudart_name in by_name else None
            candidates.append((tag, name, by_name[name], True, cudart_pair))

        for name in sorted(by_name):
            if name.startswith("llama-") and name.endswith("-bin-ubuntu-vulkan-x64.tar.gz"):
                candidates.append((tag, name, by_name[name], True, None))
                break

    for name in sorted(by_name):
        if name.startswith("llama-") and name.endswith("-bin-ubuntu-x64.tar.gz"):
            candidates.append((tag, name, by_name[name], False, None))
            break
    return candidates


def _ensure_llama_server(hw):
    pinned_tag = _SPEC.get("pinned_llama_cpp_tag") or "b13638"
    want_gpu = bool(hw.get("gpu_name"))
    cuda_ver = hw.get("cuda_version")
    meta_path = os.path.join(CURRENT_BIN_DIR, "install-meta.json")
    cached_bin = os.path.join(CURRENT_BIN_DIR, "llama-server")

    # Prefer the newest patched ggml-org/llama.cpp binary build (>= pinned_tag)
    # first so security fixes are always pulled automatically.
    latest_candidates = _fetch_latest_llama_release_candidates(
        want_gpu=want_gpu, cuda_ver=cuda_ver, min_tag=pinned_tag
    )
    target_tag = latest_candidates[0][0] if latest_candidates else pinned_tag

    cached_usable_fallback = None
    if os.path.isfile(cached_bin) and _verify_llama_binary(cached_bin, CURRENT_BIN_DIR):
        cached_tag = None
        try:
            if os.path.isfile(meta_path):
                with open(meta_path, "r", encoding="utf-8") as mf:
                    cached_tag = json.load(mf).get("tag")
        except Exception:
            cached_tag = None
        gpu_devs = _probe_llama_gpu_devices(cached_bin, CURRENT_BIN_DIR) if want_gpu else []
        if (not want_gpu) or gpu_devs:
            if _llama_tag_at_least(cached_tag, target_tag):
                _log(f"Reusing cached llama-server {cached_tag} (GPU devices: {len(gpu_devs)})")
                return cached_bin, CURRENT_BIN_DIR, bool(gpu_devs), None
            cached_usable_fallback = (cached_bin, CURRENT_BIN_DIR, bool(gpu_devs), None)
            _log(
                f"Upgrading cached llama-server ({cached_tag or 'unknown'} -> {target_tag}) for latest security patches..."
            )
        else:
            _log(
                f"Upgrading cached llama-server ({cached_tag or 'unknown'} -> {target_tag}) for GPU support..."
            )

    def rel_url(tag, fname):
        return f"https://github.com/ggml-org/llama.cpp/releases/download/{tag}/{fname}"

    # Always order ALL GPU builds (latest GPU, then pinned GPU) BEFORE any CPU fallback
    # so a mid-upload release can never silently downgrade a GPU VM to CPU-only.
    latest_gpu_candidates = [c for c in latest_candidates if c[3]]
    latest_cpu_candidates = [c for c in latest_candidates if not c[3]]
    candidates = list(latest_gpu_candidates)
    seen_names = {c[1] for c in candidates}
    if want_gpu:
        c135 = (
            pinned_tag,
            f"llama-{pinned_tag}-bin-ubuntu-cuda-13.5-x64.tar.gz",
            rel_url(pinned_tag, f"llama-{pinned_tag}-bin-ubuntu-cuda-13.5-x64.tar.gz"),
            True,
            (
                f"cudart-llama-{pinned_tag}-bin-ubuntu-cuda-13.5-x64.tar.gz",
                rel_url(pinned_tag, f"cudart-llama-{pinned_tag}-bin-ubuntu-cuda-13.5-x64.tar.gz"),
            ),
        )
        c128 = (
            pinned_tag,
            f"llama-{pinned_tag}-bin-ubuntu-cuda-12.8-x64.tar.gz",
            rel_url(pinned_tag, f"llama-{pinned_tag}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
            True,
            (
                f"cudart-llama-{pinned_tag}-bin-ubuntu-cuda-12.8-x64.tar.gz",
                rel_url(pinned_tag, f"cudart-llama-{pinned_tag}-bin-ubuntu-cuda-12.8-x64.tar.gz"),
            ),
        )
        vulkan_pinned = (
            pinned_tag,
            f"llama-{pinned_tag}-bin-ubuntu-vulkan-x64.tar.gz",
            rel_url(pinned_tag, f"llama-{pinned_tag}-bin-ubuntu-vulkan-x64.tar.gz"),
            True,
            None,
        )
        ordered_pinned_gpu = (
            [c135, c128, vulkan_pinned]
            if _cuda_at_least(cuda_ver, 13, 5)
            else ([c128, vulkan_pinned] if cuda_ver else [c128, c135, vulkan_pinned])
        )
        for cand in ordered_pinned_gpu:
            if cand[1] not in seen_names:
                candidates.append(cand)
                seen_names.add(cand[1])

    for cand in latest_cpu_candidates:
        if cand[1] not in seen_names:
            candidates.append(cand)
            seen_names.add(cand[1])

    cpu_pinned = (
        pinned_tag,
        f"llama-{pinned_tag}-bin-ubuntu-x64.tar.gz",
        rel_url(pinned_tag, f"llama-{pinned_tag}-bin-ubuntu-x64.tar.gz"),
        False,
        None,
    )
    if cpu_pinned[1] not in seen_names:
        candidates.append(cpu_pinned)
        seen_names.add(cpu_pinned[1])

    tried_latest = bool(latest_candidates)
    idx = 0
    last_err = "no llama.cpp release candidate succeeded"
    fallback_note = None

    while idx < len(candidates):
        tag, asset_name, url, is_gpu_build, cudart_pair = candidates[idx]
        idx += 1

        # Before dropping all the way to CPU on a GPU VM, try querying latest GitHub release.
        if want_gpu and not is_gpu_build and not tried_latest:
            tried_latest = True
            latest = _fetch_latest_llama_release_candidates(want_gpu=True, cuda_ver=cuda_ver)
            seen = {c[1] for c in candidates}
            extra_gpu = [c for c in latest if c[3] and c[1] not in seen]
            extra_cpu = [c for c in latest if (not c[3]) and c[1] not in seen]
            if extra_gpu:
                candidates[idx - 1 : idx - 1] = extra_gpu
                candidates.extend(extra_cpu)
                idx -= 1
                continue
            candidates.extend(extra_cpu)

        archive_path = os.path.join(BIN_ROOT, asset_name)
        extract_dir = os.path.join(BIN_ROOT, f"extract-{secrets.token_hex(4)}")
        try:
            _download_file(url, archive_path, label=asset_name)
            _safe_extract_tar_gz(archive_path, extract_dir)

            found_bin = None
            for root, _, files in os.walk(extract_dir):
                if "llama-server" in files:
                    found_bin = os.path.join(root, "llama-server")
                    break
            if not found_bin:
                raise RuntimeError(f"Archive {asset_name} did not contain llama-server")
            os.chmod(found_bin, 0o755)
            bin_dir = os.path.dirname(found_bin)
            _copy_shared_libs(extract_dir, bin_dir)

            if cudart_pair:
                cu_name, cu_url = cudart_pair
                cu_archive = os.path.join(BIN_ROOT, cu_name)
                cu_extract = os.path.join(BIN_ROOT, f"extract-cudart-{secrets.token_hex(4)}")
                try:
                    _download_file(cu_url, cu_archive, label=cu_name)
                    _safe_extract_tar_gz(cu_archive, cu_extract)
                    _copy_shared_libs(cu_extract, bin_dir)
                except Exception as cu_exc:
                    _log(f"Optional companion {cu_name} skipped: {cu_exc}")
                finally:
                    shutil.rmtree(cu_extract, ignore_errors=True)
                    try:
                        os.unlink(cu_archive)
                    except OSError:
                        pass

            if not _verify_llama_binary(found_bin, bin_dir):
                raise RuntimeError(f"{asset_name} failed --version check")

            gpu_devs = _probe_llama_gpu_devices(found_bin, bin_dir) if is_gpu_build else []
            if is_gpu_build and not gpu_devs:
                raise RuntimeError(
                    f"{asset_name} passed --version but --list-devices reported no GPU device"
                )

            # Promote to CURRENT_BIN_DIR atomically
            shutil.rmtree(CURRENT_BIN_DIR, ignore_errors=True)
            shutil.move(bin_dir, CURRENT_BIN_DIR)
            shutil.rmtree(extract_dir, ignore_errors=True)
            try:
                os.unlink(archive_path)
            except OSError:
                pass
            with open(meta_path, "w", encoding="utf-8") as mf:
                json.dump({"tag": tag, "asset": asset_name, "gpu_capable": bool(gpu_devs)}, mf)

            if want_gpu and not gpu_devs:
                fallback_note = (
                    f"GPU llama-server unavailable on remote driver ({hw.get('driver_version')}); "
                    f"fell back to CPU binary ({asset_name})"
                )
            elif want_gpu and gpu_devs and "vulkan" in asset_name.lower():
                fallback_note = (
                    f"CUDA llama-server unavailable on remote driver ({hw.get('driver_version')}); "
                    f"using Vulkan GPU binary ({asset_name})"
                )
            elif tag != pinned_tag:
                fallback_note = f"Used latest llama.cpp release {tag} ({asset_name})"

            _log(f"Installed llama-server ({asset_name}, gpu_devices={len(gpu_devs)})")
            return os.path.join(CURRENT_BIN_DIR, "llama-server"), CURRENT_BIN_DIR, bool(gpu_devs), fallback_note
        except Exception as exc:
            last_err = str(exc)
            _log(f"Candidate {asset_name} unusable: {last_err}")
            shutil.rmtree(extract_dir, ignore_errors=True)
            try:
                os.unlink(archive_path)
            except OSError:
                pass
            if idx >= len(candidates) and not tried_latest:
                tried_latest = True
                latest = _fetch_latest_llama_release_candidates(
                    want_gpu=want_gpu, cuda_ver=cuda_ver
                )
                seen = {c[1] for c in candidates}
                candidates.extend([c for c in latest if c[1] not in seen])

    if cached_usable_fallback is not None:
        _log(f"Upgrade attempts failed ({last_err}); reusing verified cached llama-server.")
        return cached_usable_fallback
    raise RuntimeError(f"Failed provisioning llama-server: {last_err}")


_SPLIT_GGUF_RE = re.compile(r"^(.*)-(\d{5})-of-(\d{5})(\.gguf)$", re.IGNORECASE)


def _is_safe_hf_rel_path(rel_path):
    if not isinstance(rel_path, str) or not rel_path:
        return False
    if rel_path.startswith("/") or "\\" in rel_path or "?" in rel_path or "#" in rel_path:
        return False
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in rel_path):
        return False
    segs = rel_path.split("/")
    return not any(seg in ("", ".", "..") for seg in segs)


def _safe_repo_dest_path(repo_dir, rel_path):
    if not _is_safe_hf_rel_path(rel_path):
        raise RuntimeError(f"Unsafe Hugging Face file path: {rel_path!r}")
    real_repo = os.path.realpath(repo_dir)
    dest = os.path.join(real_repo, *rel_path.split("/"))
    real_dest = os.path.realpath(dest)
    if not real_dest.startswith(real_repo + os.sep):
        raise RuntimeError(f"Path escapes model repository directory: {rel_path!r}")
    return real_dest


def _discover_gguf_file(hf_repo, hf_token):
    encoded_repo = "/".join(urllib.parse.quote(seg, safe="") for seg in hf_repo.split("/"))
    url = f"https://huggingface.co/api/models/{encoded_repo}/tree/main?recursive=true"
    headers = {"User-Agent": "ai-personas-colab/0.3"}
    if hf_token and _is_hf_https_url(url):
        headers["Authorization"] = f"Bearer {hf_token}"
    req = urllib.request.Request(url, headers=headers)
    with _URL_OPENER.open(req, timeout=30) as resp:
        items = json.loads(resp.read().decode("utf-8", errors="replace"))
    ggufs = [
        item.get("path")
        for item in items
        if isinstance(item, dict)
        and isinstance(item.get("path"), str)
        and _is_safe_hf_rel_path(item["path"])
        and item["path"].lower().endswith(".gguf")
        and "mmproj" not in item["path"].lower()
    ]
    if not ggufs:
        raise RuntimeError(f"No .gguf files found in Hugging Face repository '{hf_repo}'")

    # Group single-file GGUFs and multi-shard split GGUF sets (*-00001-of-NNNNN.gguf).
    single_units = []
    split_groups = {}
    for g in ggufs:
        m = _SPLIT_GGUF_RE.match(g)
        if m:
            prefix, shard_str, total_str, _ext = m.groups()
            shard_idx = int(shard_str)
            total_shards = int(total_str)
            if total_shards >= 1 and 1 <= shard_idx <= total_shards:
                key = (prefix.lower(), total_shards)
                split_groups.setdefault(key, {})[shard_idx] = g
                continue
        single_units.append((g, []))

    complete_units = list(single_units)
    incomplete_units = []
    for (_prefix_low, total_shards), shard_map in split_groups.items():
        ordered = [shard_map[i] for i in sorted(shard_map)]
        if 1 in shard_map and len(shard_map) == total_shards:
            complete_units.append((shard_map[1], [shard_map[i] for i in range(2, total_shards + 1)]))
        elif 1 in shard_map:
            incomplete_units.append((shard_map[1], [p for p in ordered if p != shard_map[1]]))
        else:
            incomplete_units.append((ordered[0], ordered[1:]))

    pool = complete_units if complete_units else incomplete_units
    for pref in ("q4_k_m", "q4_k_s", "q5_k_m", "q8_0", "q4_0"):
        for primary, siblings in pool:
            if pref in primary.lower():
                return primary, siblings
    return pool[0]


def _hf_resolve_url(hf_repo, hf_file):
    encoded_repo = "/".join(urllib.parse.quote(seg, safe="") for seg in hf_repo.split("/"))
    encoded_file = "/".join(urllib.parse.quote(seg, safe="") for seg in hf_file.split("/"))
    return f"https://huggingface.co/{encoded_repo}/resolve/main/{encoded_file}"


def _download_gguf_files(hf_repo, hf_file, extra_files, sha256, hf_token):
    discovered_siblings = []
    if hf_file:
        primary_file = hf_file
        m = _SPLIT_GGUF_RE.match(primary_file)
        if m:
            prefix, shard_str, total_str, ext = m.groups()
            shard_idx = int(shard_str)
            total_shards = int(total_str)
            if total_shards > 1 and 1 <= shard_idx <= total_shards:
                for i in range(1, total_shards + 1):
                    if i != shard_idx:
                        discovered_siblings.append(f"{prefix}-{i:05d}-of-{total_shards:05d}{ext}")
    else:
        primary_file, discovered_siblings = _discover_gguf_file(hf_repo, hf_token)

    _evict_inactive_cached_models(active_repo=hf_repo)
    safe_repo = re.sub(r"[^A-Za-z0-9._-]+", "_", hf_repo)
    repo_dir = os.path.join(MODELS_DIR, safe_repo)
    os.makedirs(repo_dir, exist_ok=True)

    primary_dest = _safe_repo_dest_path(repo_dir, primary_file)
    _download_file(
        _hf_resolve_url(hf_repo, primary_file),
        primary_dest,
        hf_token=hf_token,
        expected_sha256=sha256,
        check_gguf_magic=True,
        label=primary_file,
    )
    all_extras = []
    seen_extras = {primary_file}
    for extra in list(discovered_siblings) + list(extra_files or []):
        if extra and extra not in seen_extras:
            seen_extras.add(extra)
            all_extras.append(extra)
    extra_dests = []
    for extra in all_extras:
        extra_dest = _safe_repo_dest_path(repo_dir, extra)
        _download_file(
            _hf_resolve_url(hf_repo, extra),
            extra_dest,
            hf_token=hf_token,
            expected_sha256=None,
            check_gguf_magic=extra.lower().endswith(".gguf"),
            label=extra,
        )
        extra_dests.append(extra_dest)
    return primary_dest, extra_dests


def _http_get_json(port, path, api_key=None, timeout=6.0):
    eff_timeout = max(0.5, min(float(timeout), 8.0))
    req_deadline = time.monotonic() + eff_timeout
    conn = http.client.HTTPConnection("127.0.0.1", int(port), timeout=eff_timeout)
    try:
        headers = {}
        if api_key:
            headers["Authorization"] = f"Bearer {api_key}"
        conn.request("GET", path, headers=headers)
        resp = conn.getresponse()
        chunks = []
        total = 0
        while total < 2097152:
            rem = req_deadline - time.monotonic()
            if rem <= 0.0:
                return None, None
            sock = getattr(conn, "sock", None)
            if sock is None:
                fp = getattr(resp, "fp", None)
                raw = getattr(fp, "raw", None)
                sock = getattr(raw, "_sock", None)
            if sock is not None:
                try:
                    sock.settimeout(max(0.2, rem))
                except OSError:
                    pass
            chunk = resp.read(min(65536, 2097152 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        body = b"".join(chunks)
        data = None
        try:
            data = json.loads(body.decode("utf-8", errors="replace"))
        except Exception:
            pass
        return resp.status, data
    except Exception:
        return None, None
    finally:
        try:
            conn.close()
        except Exception:
            pass


def _http_post_json(port, path, payload, api_key=None, timeout=30.0):
    eff_timeout = max(1.0, float(timeout))
    conn = http.client.HTTPConnection("127.0.0.1", int(port), timeout=eff_timeout)
    try:
        body_bytes = json.dumps(payload, separators=(",", ":")).encode("utf-8")
        headers = {
            "Content-Type": "application/json",
            "Content-Length": str(len(body_bytes)),
        }
        if api_key:
            headers["Authorization"] = f"Bearer {api_key}"
        conn.request("POST", path, body=body_bytes, headers=headers)
        resp = conn.getresponse()
        raw = resp.read(2097152)
        data = None
        try:
            data = json.loads(raw.decode("utf-8", errors="replace"))
        except Exception:
            pass
        return resp.status, data
    except Exception:
        return None, None
    finally:
        try:
            conn.close()
        except Exception:
            pass


def _read_cgroup_memory_info():
    info = {"limit_gb": None, "oom_kill": None}
    for lim_path in ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"):
        if os.path.isfile(lim_path):
            try:
                raw = open(lim_path, "r", encoding="utf-8").read().strip()
                if raw.isdigit():
                    val = int(raw)
                    if 0 < val < (1 << 58):
                        info["limit_gb"] = round(val / (1024.0 * 1024.0 * 1024.0), 2)
                        break
            except OSError:
                pass
    if os.path.isfile("/sys/fs/cgroup/memory.events"):
        try:
            with open("/sys/fs/cgroup/memory.events", "r", encoding="utf-8") as fh:
                for ln in fh:
                    parts = ln.split()
                    if len(parts) >= 2 and parts[0] == "oom_kill" and parts[1].isdigit():
                        info["oom_kill"] = int(parts[1])
                        break
        except OSError:
            pass
    elif os.path.isfile("/sys/fs/cgroup/memory/memory.oom_control"):
        try:
            with open("/sys/fs/cgroup/memory/memory.oom_control", "r", encoding="utf-8") as fh:
                for ln in fh:
                    parts = ln.split()
                    if len(parts) >= 2 and parts[0] == "oom_kill" and parts[1].isdigit():
                        info["oom_kill"] = int(parts[1])
                        break
        except OSError:
            pass
    return info


def _is_host_ram_oom_error(err_text):
    low = (err_text or "").lower()
    return (
        "host-ram oom" in low
        or "cgroup oom_kill" in low
        or "exited prematurely (code -9)" in low
        or "exited prematurely (code 137)" in low
    )


def _is_hf_auth_or_not_found_error(err_text):
    low = (err_text or "").lower()
    return any(
        tok in low
        for tok in (
            "401 client error",
            "403 client error",
            "404 client error",
            "gatedrepoerror",
            "repositorynotfounderror",
            "cannot access gated repo",
            "access to model",
            "http 401",
            "http 403",
            "http 404",
            "invalid username or password",
            "configure a valid hf_token",
        )
    )


def _wait_for_ready(
    proc,
    port,
    api_key,
    model_id,
    timeout_secs,
    health_path="/health",
    require_model_match=True,
    label="server",
    log_offset=0,
    max_log_lines=150,
):
    start = time.monotonic()
    deadline = start + float(timeout_secs)
    last_beat = start
    last_health_status = None
    last_models_status = None
    cg_before = _read_cgroup_memory_info()
    last_phase_kind = None
    last_phase_scan = start

    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            cg_after = _read_cgroup_memory_info()
            oom_before = cg_before.get("oom_kill")
            oom_after = cg_after.get("oom_kill")
            cgroup_oom_bumped = (
                isinstance(oom_before, int)
                and isinstance(oom_after, int)
                and oom_after > oom_before
            )
            oom_diag = ""
            if rc in (-9, 137) or cgroup_oom_bumped:
                lim = cg_after.get("limit_gb")
                lim_str = f" (cgroup memory.max={lim} GB)" if lim else ""
                oom_str = f" [cgroup oom_kill={oom_after}]" if cgroup_oom_bumped else ""
                oom_diag = (
                    f" Host-RAM OOM suspected{lim_str}{oom_str}: process was SIGKILLed (exit {rc}). "
                    "Enable High-RAM in Colab or use a smaller/quantized model."
                )
            return (
                False,
                f"{label} exited prematurely (code {rc}).{oom_diag} Log tail:\n"
                f"{_read_log_tail(max_lines=max_log_lines, start_offset=log_offset)}",
            )

        remaining = deadline - time.monotonic()
        if remaining <= 0.0:
            break

        # 1. Verify health endpoint == 200 (/health for llama-server/vLLM, / for Ollama)
        health_timeout = min(5.0, max(0.5, remaining))
        health_status, _ = _http_get_json(
            port, health_path, api_key=None, timeout=health_timeout
        )
        last_health_status = health_status

        if health_status == 200:
            remaining = deadline - time.monotonic()
            if remaining <= 0.0:
                break
            # 2. Verify authenticated /v1/models == 200 with >= 1 valid served model
            models_timeout = min(6.0, max(0.5, remaining))
            status, data = _http_get_json(
                port, "/v1/models", api_key=api_key, timeout=models_timeout
            )
            last_models_status = status
            if status in (401, 403):
                return (
                    False,
                    f"{label} rejected Bearer API key on /v1/models (HTTP {status}).",
                )
            if status == 200 and isinstance(data, dict):
                arr = data.get("data")
                if isinstance(arr, list) and arr:
                    ids = [
                        str(item.get("id")).strip()
                        for item in arr
                        if isinstance(item, dict)
                        and isinstance(item.get("id"), str)
                        and item.get("id").strip()
                    ]
                    if ids and ((not require_model_match) or (model_id in ids)):
                        return True, ""

        now = time.monotonic()
        should_scan_phase = (now - last_phase_scan >= 2.0) or (now - last_beat >= 10.0)
        if should_scan_phase:
            last_phase_scan = now
            phase_hint = ""
            phase_kind = None
            try:
                tail_lines = _read_log_tail(max_lines=16, start_offset=log_offset).splitlines()
                for ln in reversed(tail_lines):
                    s = ln.strip()
                    s_low = s.lower()
                    if any(
                        tok in s
                        for tok in (
                            "Compiling FX graph for range",
                            "Compiling a graph for compile range",
                            "Compiling model backbone",
                            "Precompile worker0",
                            "Starting torch.compile",
                            "Compiling ",
                        )
                    ):
                        phase_hint = f" | {s[-96:]}"
                        phase_kind = "compile"
                        break
                    if any(
                        tok in s_low
                        for tok in (
                            "capturing cuda graph",
                            "graph capturing",
                            "warming up the model",
                            "warming up",
                            "initializing slots",
                            "tpu kv cache size:",
                            "available kv cache memory",
                        )
                    ):
                        phase_hint = f" | {s[-96:]}"
                        phase_kind = "warmup"
                        break
                    if any(
                        tok in s
                        for tok in (
                            "Loading safetensors checkpoint shards:",
                            "Loading weights",
                            "Starting to load model",
                            "llm_load_tensors",
                            "load_tensors:",
                        )
                    ):
                        phase_hint = f" | {s[-96:]}"
                        phase_kind = "load"
                        break
                    if "Fetching " in s:
                        phase_hint = f" | {s[-96:]}"
                        phase_kind = "download"
                        break
            except Exception:
                pass
            phase_changed = (
                phase_kind is not None
                and phase_kind != last_phase_kind
                and (now - last_beat >= 1.5)
            )
            if phase_changed or (now - last_beat >= 10.0):
                if phase_kind is not None:
                    last_phase_kind = phase_kind
                _log(
                    f"Waiting for {label} readiness ({int(now - start)}s/{int(timeout_secs)}s, "
                    f"{health_path}={last_health_status}, /v1/models={last_models_status}{phase_hint})..."
                )
                last_beat = now
        sleep_secs = min(0.5, max(0.0, deadline - time.monotonic()))
        if sleep_secs > 0.0:
            time.sleep(sleep_secs)

    return (
        False,
        f"Timed out waiting {int(timeout_secs)}s for {label} "
        f"(last {health_path}={last_health_status}, /v1/models={last_models_status}). Log tail:\n"
        f"{_read_log_tail(max_lines=max_log_lines, start_offset=log_offset)}",
    )


def _spawn_detached(cmd, env=None, append_log=False, banner=None):
    mode = "ab" if append_log else "wb"
    log_fh = open(LOG_FILE, mode)
    try:
        try:
            os.chmod(LOG_FILE, 0o600)
        except OSError:
            pass
        if banner:
            log_fh.write(f"\n=== {banner} ===\n".encode("utf-8"))
            log_fh.flush()
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=log_fh,
            stderr=subprocess.STDOUT,
            env=env,
            start_new_session=True,
        )
    finally:
        log_fh.close()
    with open(PID_FILE, "w", encoding="utf-8") as pf:
        pf.write(f"{proc.pid}\n")
    return proc


def _gguf_total_size_bytes(model_path):
    if not model_path:
        return 0
    total = 0
    seen = set()

    def _add(p):
        nonlocal total
        if not p or p in seen:
            return
        seen.add(p)
        try:
            if os.path.isfile(p):
                total += os.path.getsize(p)
        except OSError:
            pass

    _add(model_path)
    base = os.path.basename(model_path)
    parent = os.path.dirname(model_path)
    m = _SPLIT_GGUF_RE.match(base)
    if m and parent:
        prefix, _shard_str, total_str, ext = m.groups()
        try:
            total_shards = int(total_str)
        except ValueError:
            total_shards = 0
        if 1 < total_shards <= 256:
            for i in range(1, total_shards + 1):
                _add(os.path.join(parent, f"{prefix}-{i:05d}-of-{total_shards:05d}{ext}"))
    return total


_HYBRID_OR_RECURRENT_TOKENS = (
    "qwen3.5",
    "qwen3_5",
    "qwen35",
    "mamba",
    "jamba",
    "bamba",
    "lfm2",
    "granite-4",
    "granite_4",
    "nemotron-h",
    "nemotron_h",
    "rwkv",
    "minicpm",
    "hybrid",
)


def _is_hybrid_or_recurrent_model(model_id, hf_repo, model_path):
    haystack = " ".join(
        part
        for part in (
            str(model_id or ""),
            str(hf_repo or ""),
            os.path.basename(str(model_path or "")),
        )
        if part
    ).lower()
    return any(tok in haystack for tok in _HYBRID_OR_RECURRENT_TOKENS)


def _launch_llama_server(hw):
    bin_path, lib_dir, has_gpu, bin_fallback_note = _ensure_llama_server(hw)
    model_path, extra_dests = _download_gguf_files(
        _SPEC["hf_repo"],
        _SPEC.get("hf_file"),
        _SPEC.get("hf_extra_files") or [],
        _SPEC.get("sha256"),
        _SPEC.get("hf_token"),
    )
    mmproj_path = next(
        (
            p
            for p in (extra_dests or [])
            if isinstance(p, str)
            and "mmproj" in os.path.basename(p).lower()
            and p.lower().endswith(".gguf")
            and os.path.isfile(p)
        ),
        None,
    )
    # Weights are now on local disk; stop the prior listener right before starting llama-server.
    _stop_prior_listener(int(_SPEC["remote_port"]))
    if hw.get("tpu_detected"):
        _release_tpu_lock(include_vfio=True)
    _write_key_atomic(_SPEC["api_key"])

    help_text = _llama_help_text(bin_path, lib_dir)

    def supports(flag):
        return bool(help_text) and _help_has_flag(help_text, flag)

    cont_batching_enabled = bool(supports("--cont-batching"))
    kv_unified_enabled = bool(supports("--kv-unified"))
    prefix_caching_enabled = bool(supports("--cache-prompt"))

    cpu_cores = int(hw.get("cpu_cores") or _detect_vcpu_count())
    vram_gb = float(hw.get("vram_gb") or 0.0)
    ram_gb = float(hw.get("ram_gb") or 0.0)
    gpu_upper = (hw.get("gpu_name") or "").upper()
    cc = hw.get("compute_cap")
    is_turing_or_older = (cc is not None and cc < 8.0) or ("T4" in gpu_upper)
    model_size_gb = _gguf_total_size_bytes(model_path) / (1024.0 * 1024.0 * 1024.0)
    port = int(_SPEC["remote_port"])
    ctx_size = int(_SPEC["ctx_size"])
    parallel_slots = int(_SPEC["parallel_slots"])
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]
    env = _llama_env(lib_dir)
    is_hybrid_recurrent = _is_hybrid_or_recurrent_model(
        model_id, _SPEC.get("hf_repo"), model_path
    )

    # Probe prompt-lookup n-gram speculative decoding flags ONLY when verified
    # active in `--help` (skipping flags marked removed/deprecated in newer builds).
    # Disable ngram-simple on hybrid/recurrent models (e.g. Qwen3.5 Gated DeltaNet,
    # where speculative rollback forces ~50 MiB VRAM<->RAM checkpoint copies on every
    # rejection) and on Turing/T4 GPUs with >=2 concurrent slots (compute-bound).
    allow_ngram_spec = (not is_hybrid_recurrent) and not (
        has_gpu and is_turing_or_older and parallel_slots >= 2
    )
    speculative_args = []
    if allow_ngram_spec:
        if _help_flag_active(help_text, "--spec-type") and ("ngram-simple" in help_text):
            speculative_args.extend(["--spec-type", "ngram-simple"])
            if _help_flag_active(help_text, "--spec-ngram-simple-size-n"):
                speculative_args.extend(["--spec-ngram-simple-size-n", "8"])
            if _help_flag_active(help_text, "--spec-ngram-simple-size-m"):
                speculative_args.extend(["--spec-ngram-simple-size-m", "16"])
            if _help_flag_active(help_text, "--spec-ngram-simple-min-hits"):
                speculative_args.extend(["--spec-ngram-simple-min-hits", "2"])
        elif _help_flag_active(help_text, "--speculative-type") and ("ngram-simple" in help_text):
            speculative_args.extend(["--speculative-type", "ngram-simple"])
            if _help_flag_active(help_text, "--speculative-ngram-max"):
                speculative_args.extend(["--speculative-ngram-max", "16"])
            elif _help_flag_active(help_text, "--draft-max"):
                speculative_args.extend(["--draft-max", "16"])
        elif _help_flag_active(help_text, "--speculative-ngram-max"):
            speculative_args.extend(["--speculative-ngram-max", "16"])
            if _help_flag_active(help_text, "--draft-max"):
                speculative_args.extend(["--draft-max", "16"])

    def compute_cache_ram_mib(use_gpu, auto_fit, try_slots=4):
        eff_ram_gb = ram_gb
        if eff_ram_gb <= 0.0:
            eff_ram_gb = 51.0 if _SPEC.get("high_mem") else 12.7
        if use_gpu and not auto_fit:
            # 100% GPU offload: weights & active KV stay in VRAM, so allocate generous
            # host-RAM prompt cache headroom (up to 2.5 GiB on 2-slot 12.7 GiB T4,
            # scaling up to 32 GiB on High-RAM T4/L4/G4/A100/H100) so all personas'
            # Phase-1 appraisal + Phase-2 decision KV checkpoints stay warm across
            # turns without LRU eviction.
            if eff_ram_gb >= 16.0:
                scaled_mib = min(32768, int((eff_ram_gb - 10.0) * 1024.0 * 0.6))
                scaled_mib = (scaled_mib // 256) * 256
                return max(3072, scaled_mib)
            if eff_ram_gb >= 10.0:
                slots = 4 if try_slots is None else int(try_slots)
                if slots <= 2:
                    # Standard 12.67 GiB T4 cgroup with <=2 parallel slots: raise prompt
                    # cache headroom from 1024 MiB up to 2560 MiB bounded safely by live
                    # MemAvailable so DeltaNet checkpoints + mmap + OS stay well under OOM.
                    avail_mib = None
                    try:
                        with open("/proc/meminfo", "r", encoding="utf-8") as fh:
                            for ln in fh:
                                if ln.startswith("MemAvailable:"):
                                    avail_mib = int(ln.split()[1]) // 1024
                                    break
                    except Exception:
                        pass
                    if avail_mib is None:
                        avail_mib = int(eff_ram_gb * 1024.0)
                    return min(2560, max(1024, ((avail_mib - 4096) // 2) // 256 * 256))
                # Standard 12.67 GiB T4 cgroup with >=3 slots (e.g. 4-slot): keep
                # host-RAM cache modest so DeltaNet checkpoints + mmap + 4-slot prompts
                # never hit cgroup OOM.
                return 1024
            if eff_ram_gb >= 8.0:
                return 512
            return 0
        remaining_gb = max(0.0, eff_ram_gb - model_size_gb - 2.5)
        raw_mib = int(remaining_gb * 1024.0 * 0.25)
        if raw_mib < 512:
            return 0
        clamped = min(8192, raw_mib)
        return (clamped // 256) * 256

    # Tune prefill batch/ubatch sizes to the actual probed GPU VRAM so 30K-token
    # prompts ingest quickly without OOMing 16 GB T4 compute buffers.
    if has_gpu and vram_gb >= 64.0:
        default_batch, default_ubatch = 4096, 1024
    elif has_gpu and vram_gb >= 20.0:
        default_batch, default_ubatch = 2048, 1024
    elif has_gpu:
        default_batch, default_ubatch = 2048, 512
    else:
        default_batch, default_ubatch = 1024, 256

    # Cap --ubatch-size when serving >=2 concurrent slots so large prompt prefills
    # interleave cleanly with active streaming decoders without stalling them.
    if has_gpu and parallel_slots >= 2:
        if vram_gb >= 20.0:
            default_ubatch = min(default_ubatch, 512)
        else:
            default_ubatch = min(default_ubatch, 256)

    def build_cmd(
        use_gpu,
        kv_type,
        flash_attn,
        try_ctx,
        try_slots,
        batch_size,
        ubatch_size,
        auto_fit=False,
        use_speculative=False,
    ):
        if use_gpu and not auto_fit:
            threads = min(max(cpu_cores, 1), 8)
            threads_batch = min(max(cpu_cores, threads), 16)
        else:
            threads = min(
                max(cpu_cores - 1, 1) if cpu_cores >= 8 else max(cpu_cores, 1),
                32,
            )
            threads_batch = min(max(cpu_cores, threads), 32)
        cache_ram_mib = compute_cache_ram_mib(use_gpu, auto_fit, try_slots)
        cmd = [
            bin_path,
            "--model",
            model_path,
            "--alias",
            model_id,
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--ctx-size",
            str(try_ctx),
            "--parallel",
            str(try_slots),
            "--threads",
            str(threads),
            "--threads-batch",
            str(threads_batch),
            "--batch-size",
            str(batch_size),
            "--ubatch-size",
            str(ubatch_size),
            "--cache-type-k",
            kv_type,
            "--cache-type-v",
            kv_type,
            "--flash-attn",
            flash_attn,
            "--api-key-file",
            KEY_FILE,
        ]
        if mmproj_path and supports("--mmproj"):
            cmd.extend(["--mmproj", mmproj_path])
        if cont_batching_enabled:
            cmd.append("--cont-batching")
        if kv_unified_enabled:
            cmd.append("--kv-unified")
            if supports("--kv-unified-per-slot") and try_slots > 1:
                per_slot_ctx = min(try_ctx, max(32768, try_ctx // max(1, min(try_slots, 2))))
                cmd.extend(["--kv-unified-per-slot", str(per_slot_ctx)])
        if supports("--cache-ram"):
            cmd.extend(["--cache-ram", str(cache_ram_mib)])
        if cache_ram_mib > 0 and supports("--cache-idle-slots"):
            cmd.append("--cache-idle-slots")
        elif cache_ram_mib == 0 and supports("--no-cache-idle-slots"):
            cmd.append("--no-cache-idle-slots")
        if supports("--timeout"):
            cmd.extend(["--timeout", "900"])
        if supports("--metrics"):
            cmd.append("--metrics")
        if supports("--slots"):
            cmd.append("--slots")
        if prefix_caching_enabled:
            cmd.append("--cache-prompt")
        if (not is_hybrid_recurrent) and supports("--cache-reuse"):
            cmd.extend(["--cache-reuse", "256"])
        if supports("--slot-prompt-similarity"):
            cmd.extend(["--slot-prompt-similarity", "0.15"])
        if supports("--checkpoint-min-step"):
            cmd.extend(
                ["--checkpoint-min-step", "1024" if is_hybrid_recurrent else "128"]
            )
        if supports("--ctx-checkpoints"):
            eff_ram = ram_gb if ram_gb > 0.0 else (51.0 if _SPEC.get("high_mem") else 12.7)
            hybrid_ckpts = "4" if (eff_ram < 16.0 and try_slots >= 4) else "8"
            cmd.extend(["--ctx-checkpoints", hybrid_ckpts if is_hybrid_recurrent else "32"])
        if supports("--jinja"):
            cmd.append("--jinja")
        if supports("--no-webui") or ("--[no-]webui" in help_text):
            cmd.append("--no-webui")
        if supports("--reasoning-format"):
            cmd.extend(["--reasoning-format", "auto"])
        if use_speculative and speculative_args:
            cmd.extend(speculative_args)

        if use_gpu:
            if auto_fit and supports("--fit"):
                cmd.extend(["--n-gpu-layers", "auto", "--fit", "on"])
            else:
                cmd.extend(["--n-gpu-layers", "all"])
                if supports("--fit"):
                    cmd.extend(["--fit", "off"])
        else:
            cmd.extend(["--n-gpu-layers", "0"])
            if supports("--device"):
                cmd.extend(["--device", "none"])
            if supports("--poll"):
                cmd.extend(["--poll", "0"])
        return cmd, cache_ram_mib, threads, threads_batch

    attempts = []
    seen_attempt_keys = set()

    def add_attempt(entry):
        key = entry[1:10]
        if key not in seen_attempt_keys:
            seen_attempt_keys.add(key)
            attempts.append(entry)

    if has_gpu:
        if speculative_args:
            add_attempt(
                (
                    "GPU q8_0 + flash-attn on + ngram-spec",
                    True,
                    "q8_0",
                    "on",
                    ctx_size,
                    parallel_slots,
                    default_batch,
                    default_ubatch,
                    False,
                    True,
                    bin_fallback_note,
                )
            )
        add_attempt(
            (
                "GPU q8_0 + flash-attn on",
                True,
                "q8_0",
                "on",
                ctx_size,
                parallel_slots,
                default_batch,
                default_ubatch,
                False,
                False,
                bin_fallback_note,
            )
        )
        step2_batch = min(default_batch, 2048)
        step2_ubatch = min(default_ubatch, 512 if vram_gb >= 20.0 else 256)
        # Clean 4-slot -> 2-slot -> 1-slot step-down ladder on GPU OOM:
        # When parallel_slots >= 3 fails/OOMs, scale the unified KV pool down
        # proportionally for 2 parallel slots first (preserving per-slot context
        # headroom, q8_0 KV, --flash-attn on, --cont-batching, and --kv-unified)
        # BEFORE dropping KV precision or stepping down to 1 slot.
        if parallel_slots >= 3:
            scaled_2slot = ((ctx_size * 2 // parallel_slots) // 4096) * 4096
            step2_ctx = (
                min(ctx_size, max(32768, scaled_2slot))
                if ctx_size > 32768
                else ctx_size
            )
            add_attempt(
                (
                    f"GPU q8_0 + flash-attn on (2-slot ctx={step2_ctx} ub={step2_ubatch})",
                    True,
                    "q8_0",
                    "on",
                    step2_ctx,
                    2,
                    step2_batch,
                    step2_ubatch,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Reduced llama-server from {parallel_slots} to 2 parallel slots "
                        f"(ctx={step2_ctx}, batch={step2_batch}/{step2_ubatch}) with q8_0 KV "
                        "and flash-attn on to fit GPU VRAM",
                    ),
                )
            )
        else:
            step2_ctx = ctx_size
        # Smart q4_0 KV step-down on tight VRAM: keep 2 concurrent slots and 100%
        # GPU VRAM execution before dropping to 1 slot or spilling layers to CPU RAM.
        if parallel_slots >= 2:
            add_attempt(
                (
                    f"GPU q4_0 + flash-attn on (2-slot ctx={step2_ctx} ub={step2_ubatch})",
                    True,
                    "q4_0",
                    "on",
                    step2_ctx,
                    2,
                    step2_batch,
                    step2_ubatch,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Stepped down llama-server KV cache to q4_0 (2 slots, ctx={step2_ctx}, "
                        f"batch={step2_batch}/{step2_ubatch}) with flash-attn on to stay 100% in GPU VRAM",
                    ),
                )
            )
        # Step down from 2 slots to 1 slot cleanly in 100% GPU VRAM:
        # When stepping down from >=3 slots, scale the 1-slot context proportionally
        # and try q8_0 first before q4_0; for <=2 slots keep full ctx_size at q4_0
        # BEFORE hybrid CPU auto-fit spill or context truncation.
        if parallel_slots >= 3:
            scaled_1slot = ((ctx_size // parallel_slots) // 4096) * 4096
            step1_ctx = (
                min(ctx_size, max(32768, scaled_1slot))
                if ctx_size > 32768
                else ctx_size
            )
            add_attempt(
                (
                    f"GPU q8_0 + flash-attn on (1-slot ctx={step1_ctx} ub=256)",
                    True,
                    "q8_0",
                    "on",
                    step1_ctx,
                    1,
                    min(default_batch, 1024),
                    256,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Stepped down llama-server from {parallel_slots} slots to 1 slot with q8_0 KV cache "
                        f"(ctx={step1_ctx}, ubatch=256) to fit GPU VRAM",
                    ),
                )
            )
        else:
            step1_ctx = ctx_size
        add_attempt(
            (
                f"GPU q4_0 + flash-attn on (1-slot ctx={step1_ctx} ub=256)",
                True,
                "q4_0",
                "on",
                step1_ctx,
                1,
                min(default_batch, 1024),
                256,
                False,
                False,
                _append_note(
                    bin_fallback_note,
                    f"Stepped down llama-server to 1 slot with q4_0 KV cache (ctx={step1_ctx}, ubatch=256) "
                    "to stay 100% in GPU VRAM",
                ),
            )
        )
        # When running with <=2 slots and >32K requested context (matching runtime.rs
        # hybrid rescue) and pure-GPU q4_0 did not fit 100% in VRAM, try hybrid GPU
        # `--fit on` at full context (up to 64K) BEFORE shrinking ctx_size down to 32K,
        # to avoid HTTP 400 prompt-overflow errors.
        if supports("--fit") and parallel_slots <= 2 and ctx_size > 32768:
            fit_full_ctx = min(ctx_size, 65536)
            if parallel_slots == 2:
                add_attempt(
                    (
                        f"GPU auto-fit + q8_0 + flash-attn on (2-slot ctx={fit_full_ctx})",
                        True,
                        "q8_0",
                        "on",
                        fit_full_ctx,
                        2,
                        min(default_batch, 1024),
                        min(default_ubatch, 256),
                        True,
                        False,
                        _append_note(
                            bin_fallback_note,
                            f"Used hybrid GPU auto-fit with q8_0 KV cache (2 slots, ctx={fit_full_ctx}) to preserve full context window",
                        ),
                    )
                )
            add_attempt(
                (
                    f"GPU auto-fit + q8_0 + flash-attn on (1-slot ctx={fit_full_ctx})",
                    True,
                    "q8_0",
                    "on",
                    fit_full_ctx,
                    1,
                    min(default_batch, 1024),
                    256,
                    True,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Used hybrid GPU auto-fit with q8_0 KV cache (1 slot, ctx={fit_full_ctx}) to preserve full context window",
                    ),
                )
            )
        # Before dropping GPU layers, step down slots/ctx/ubatch while keeping 100%
        # GPU execution + quantized KV + flash-attn (avoids blowing VRAM with f16).
        stepped_ctx = min(ctx_size, 32768) if parallel_slots > 1 else max(16384, min(ctx_size, (ctx_size // 4096) * 2048))
        if stepped_ctx < 8192:
            stepped_ctx = min(ctx_size, 8192)
        if parallel_slots > 1 or stepped_ctx < ctx_size or default_ubatch > 256:
            add_attempt(
                (
                    f"GPU q8_0 + flash-attn on (1-slot ctx={stepped_ctx} ub=256)",
                    True,
                    "q8_0",
                    "on",
                    stepped_ctx,
                    1,
                    min(default_batch, 1024),
                    256,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Reduced llama-server to 1 slot (ctx={stepped_ctx}, ubatch=256) with q8_0 KV to fit GPU VRAM",
                    ),
                )
            )
        if stepped_ctx < ctx_size:
            add_attempt(
                (
                    f"GPU q4_0 + flash-attn on (1-slot ctx={stepped_ctx} ub=256)",
                    True,
                    "q4_0",
                    "on",
                    stepped_ctx,
                    1,
                    min(default_batch, 1024),
                    256,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Reduced llama-server to 1 slot (ctx={stepped_ctx}, ubatch=256) with q4_0 KV to stay 100% in GPU VRAM",
                    ),
                )
            )
        if supports("--fit"):
            fit_ctx = min(ctx_size, 32768)
            add_attempt(
                (
                    f"GPU auto-fit + q8_0 + flash-attn on (ctx={fit_ctx})",
                    True,
                    "q8_0",
                    "on",
                    fit_ctx,
                    1,
                    min(default_batch, 1024),
                    256,
                    True,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Fell back to hybrid GPU auto-fit with q8_0 KV cache (1 slot, ctx={fit_ctx})",
                    ),
                )
            )
        f16_ctx = min(ctx_size, 32768)
        add_attempt(
            (
                f"GPU f16 + flash-attn off (ctx={f16_ctx})",
                True,
                "f16",
                "off",
                f16_ctx,
                1,
                min(default_batch, 1024),
                256,
                False,
                False,
                _append_note(
                    bin_fallback_note,
                    f"Retried GPU with f16 KV cache and --flash-attn off (1 slot, ctx={f16_ctx}) after q8_0/q4_0/flash-attn startup failed",
                ),
            )
        )
        if supports("--fit"):
            fit_f16_ctx = min(ctx_size, 16384)
            add_attempt(
                (
                    f"GPU auto-fit + f16 + flash-attn off (ctx={fit_f16_ctx})",
                    True,
                    "f16",
                    "off",
                    fit_f16_ctx,
                    1,
                    1024,
                    256,
                    True,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Fell back to hybrid GPU auto-fit with f16 KV cache and --flash-attn off (ctx={fit_f16_ctx})",
                    ),
                )
            )
    else:
        # On CPU VMs, f16 KV cache avoids expensive CPU q8_0 dequantization during
        # attention (~3.1x faster CPU prompt prefill). Prefer f16 whenever host RAM
        # comfortably fits model weights + estimated f16 KV pool + OS headroom.
        est_f16_kv_bpt = 192 * 1024 if model_size_gb <= 6.5 else 256 * 1024
        est_f16_kv_gb = (ctx_size * est_f16_kv_bpt) / (1024.0 * 1024.0 * 1024.0)
        cpu_f16_fits = (
            ram_gb > 0.0
            and (model_size_gb * 1.15 + est_f16_kv_gb + 2.0) <= (ram_gb * 0.85)
        )
        cpu_kv_type = "f16" if cpu_f16_fits else "q8_0"
        if speculative_args:
            add_attempt(
                (
                    f"CPU {cpu_kv_type} + flash-attn on + ngram-spec",
                    False,
                    cpu_kv_type,
                    "on",
                    ctx_size,
                    parallel_slots,
                    default_batch,
                    default_ubatch,
                    False,
                    True,
                    bin_fallback_note,
                )
            )
        add_attempt(
            (
                f"CPU {cpu_kv_type} + flash-attn on",
                False,
                cpu_kv_type,
                "on",
                ctx_size,
                parallel_slots,
                default_batch,
                default_ubatch,
                False,
                False,
                bin_fallback_note,
            )
        )
        if cpu_kv_type == "f16":
            add_attempt(
                (
                    "CPU q8_0 + flash-attn on",
                    False,
                    "q8_0",
                    "on",
                    ctx_size,
                    parallel_slots,
                    default_batch,
                    default_ubatch,
                    False,
                    False,
                    _append_note(
                        bin_fallback_note,
                        f"Fell back to q8_0 KV cache on CPU (ctx={ctx_size}) after f16 KV startup failed",
                    ),
                )
            )
        cpu_step_ctx = min(ctx_size, 32768)
        add_attempt(
            (
                f"CPU f16 + flash-attn off (ctx={cpu_step_ctx})",
                False,
                "f16",
                "off",
                cpu_step_ctx,
                1,
                1024,
                256,
                False,
                False,
                _append_note(
                    bin_fallback_note,
                    f"Retried CPU with f16 KV cache and --flash-attn off (1 slot, ctx={cpu_step_ctx})",
                ),
            )
        )

    last_err = ""
    for idx, (
        label,
        use_gpu,
        kv_type,
        fa,
        try_ctx,
        try_slots,
        try_batch,
        try_ubatch,
        auto_fit,
        use_speculative,
        note,
    ) in enumerate(attempts):
        if idx > 0:
            _stop_prior_listener(port)
        cmd, cache_ram_mib, try_threads, try_threads_batch = build_cmd(
            use_gpu=use_gpu,
            kv_type=kv_type,
            flash_attn=fa,
            try_ctx=try_ctx,
            try_slots=try_slots,
            batch_size=try_batch,
            ubatch_size=try_ubatch,
            auto_fit=auto_fit,
            use_speculative=use_speculative,
        )
        _log(
            f"Starting llama-server ({label}, parallel_slots={try_slots}, ctx_size={try_ctx}, "
            f"threads={try_threads}/{try_threads_batch}, "
            f"batch_size={try_batch}, ubatch_size={try_ubatch}, kv_type={kv_type}, "
            f"cache_ram_mib={cache_ram_mib}, kv_unified={kv_unified_enabled}, "
            f"cont_batching={cont_batching_enabled}, prefix_caching={prefix_caching_enabled}, "
            f"hybrid_recurrent={is_hybrid_recurrent}, "
            f"speculative={bool(use_speculative and speculative_args)})..."
        )
        append_log = idx > 0
        log_offset = _log_file_size() if append_log else 0
        proc = _spawn_detached(
            cmd,
            env=env,
            append_log=append_log,
            banner=label if append_log else None,
        )
        ok, err = _wait_for_ready(
            proc,
            port=port,
            api_key=api_key,
            model_id=model_id,
            timeout_secs=180,
            health_path="/health",
            require_model_match=True,
            label="llama-server",
            log_offset=log_offset,
            max_log_lines=150,
        )
        if ok:
            _SPEC["ctx_size"] = try_ctx
            _SPEC["parallel_slots"] = try_slots
            _SPEC["batch_size"] = try_batch
            _SPEC["ubatch_size"] = try_ubatch
            _SPEC["kv_unified"] = kv_unified_enabled
            _SPEC["cont_batching"] = cont_batching_enabled
            _SPEC["prefix_caching"] = prefix_caching_enabled
            _SPEC["kv_cache_dtype"] = kv_type
            _log(
                f"llama-server ready (pid={proc.pid}, parallel_slots={try_slots}, "
                f"ctx_size={try_ctx}, threads={try_threads}/{try_threads_batch}, "
                f"batch_size={try_batch}, ubatch_size={try_ubatch}, "
                f"kv_cache_dtype={kv_type}, cache_ram_mib={cache_ram_mib}, "
                f"kv_unified={kv_unified_enabled}, cont_batching={cont_batching_enabled}, "
                f"prefix_caching={prefix_caching_enabled}, "
                f"speculative={bool(use_speculative and speculative_args)})"
            )
            return proc.pid, note
        last_err = err
        _log(f"llama-server attempt '{label}' failed: {err.splitlines()[0]}")
        _terminate_pid(proc.pid)

    if has_gpu:
        gpu_label = hw.get("gpu_name") or "GPU"
        raise RuntimeError(
            f"llama-server failed to start on {gpu_label} ({vram_gb:.1f} GB VRAM) for {model_id} "
            f"(refusing silent pure-CPU fallback on a paid GPU VM). "
            f"Pick a smaller model/quantization, reduce context length, or switch to a larger GPU. "
            f"Last error: {last_err}"
        )
    raise RuntimeError(f"llama-server failed to start: {last_err}")


def _ensure_uv():
    for cand in (
        shutil.which("uv"),
        "/root/.local/bin/uv",
        "/usr/local/bin/uv",
        os.path.expanduser("~/.local/bin/uv"),
        os.path.expanduser("~/.cargo/bin/uv"),
        os.path.join(os.path.dirname(sys.executable), "uv"),
    ):
        if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
            return cand

    for pip_cmd in (
        [sys.executable, "-m", "pip", "install", "--quiet", "uv"],
        [sys.executable, "-m", "pip", "install", "--quiet", "--break-system-packages", "uv"],
    ):
        res = _run_cmd(pip_cmd, timeout=120)
        if res and res.returncode == 0:
            for cand in (
                shutil.which("uv"),
                os.path.join(os.path.dirname(sys.executable), "uv"),
                "/usr/local/bin/uv",
                os.path.expanduser("~/.local/bin/uv"),
            ):
                if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
                    return cand
    return None


def _python_is_at_least_312(py_bin):
    res = _run_cmd(
        [py_bin, "-c", "import sys; sys.exit(0 if sys.version_info >= (3, 12) else 1)"],
        timeout=15,
    )
    return bool(res is not None and res.returncode == 0)


def _ensure_libibverbs():
    try:
        if glob.glob("/usr/lib/*/libibverbs.so*") or glob.glob("/lib/*/libibverbs.so*"):
            return
    except OSError:
        pass
    dpkg_chk = _run_cmd(["dpkg", "-s", "libibverbs1"], timeout=10)
    if dpkg_chk is not None and dpkg_chk.returncode == 0:
        return
    if not shutil.which("apt-get"):
        return
    apt_env = os.environ.copy()
    apt_env["DEBIAN_FRONTEND"] = "noninteractive"
    try:
        _log("Installing missing libibverbs1 system library for vllm-torchtpu...")
        _run_cmd(["apt-get", "update", "-qq"], timeout=60, env=apt_env)
        _run_long_cmd_with_heartbeat(
            ["apt-get", "install", "-y", "-qq", "libibverbs1"],
            label="Installing libibverbs1",
            timeout=120,
            env=apt_env,
        )
    except Exception as exc:
        _log(f"Optional libibverbs1 install skipped ({_redact(str(exc))})")


def _ensure_isolated_venv(venv_dir, require_py312=False, system_site_packages=True):
    uv_bin = _ensure_uv()
    py_bin = os.path.join(venv_dir, "bin", "python")
    if os.path.isfile(py_bin):
        if (not require_py312) or _python_is_at_least_312(py_bin):
            return uv_bin, py_bin
        _log(f"Existing venv at {venv_dir} is older than Python 3.12; recreating...")
        shutil.rmtree(venv_dir, ignore_errors=True)

    os.makedirs(os.path.dirname(venv_dir), mode=0o700, exist_ok=True)
    site_args = ["--system-site-packages"] if system_site_packages else []

    if uv_bin:
        try:
            _run_long_cmd_with_heartbeat(
                [uv_bin, "venv", *site_args, venv_dir, "--python", "3.12"],
                label=f"Creating uv Python 3.12 venv at {venv_dir}",
                timeout=180,
            )
            if (not require_py312) or _python_is_at_least_312(py_bin):
                return uv_bin, py_bin
        except Exception as exc:
            if require_py312:
                _log(f"uv venv --python 3.12 failed ({exc}); installing Python 3.12 via uv...")
                shutil.rmtree(venv_dir, ignore_errors=True)
                _run_long_cmd_with_heartbeat(
                    [uv_bin, "python", "install", "3.12"],
                    label="Installing Python 3.12 via uv",
                    timeout=300,
                )
                _run_long_cmd_with_heartbeat(
                    [uv_bin, "venv", *site_args, venv_dir, "--python", "3.12"],
                    label=f"Creating uv Python 3.12 venv at {venv_dir}",
                    timeout=180,
                )
                if not _python_is_at_least_312(py_bin):
                    raise RuntimeError(
                        f"Created venv at {venv_dir} does not satisfy Python >= 3.12 requirement."
                    )
                return uv_bin, py_bin
            _log(f"uv venv --python 3.12 unavailable ({exc}); retrying with default Python")
            shutil.rmtree(venv_dir, ignore_errors=True)
            _run_long_cmd_with_heartbeat(
                [uv_bin, "venv", *site_args, venv_dir],
                label=f"Creating uv venv at {venv_dir}",
                timeout=180,
            )
            return uv_bin, py_bin

    base_py = sys.executable
    if require_py312:
        if sys.version_info < (3, 12):
            py312 = shutil.which("python3.12")
            if py312:
                base_py = py312
            else:
                raise RuntimeError(
                    "Python 3.12+ is required for Cloud TPU engines, and neither uv nor python3.12 is available."
                )
    _run_long_cmd_with_heartbeat(
        [base_py, "-m", "venv", *site_args, venv_dir],
        label=f"Creating Python venv at {venv_dir}",
        timeout=180,
    )
    if require_py312 and not _python_is_at_least_312(py_bin):
        raise RuntimeError(f"Created venv at {venv_dir} does not satisfy Python >= 3.12 requirement.")
    return None, py_bin


def _install_venv_package(
    uv_bin, py_bin, package_name, timeout=600, extra_uv_args=None, extra_pip_args=None
):
    pkgs = (
        [str(p) for p in package_name if p]
        if isinstance(package_name, (list, tuple))
        else [str(package_name)]
    )
    label_pkgs = " + ".join(pkgs)
    if uv_bin:
        cmd = [uv_bin, "pip", "install", "--python", py_bin]
        if extra_uv_args:
            cmd.extend(extra_uv_args)
        cmd.extend(pkgs)
    else:
        cmd = [py_bin, "-m", "pip", "install", "--upgrade"]
        if extra_pip_args:
            cmd.extend(extra_pip_args)
        cmd.extend(pkgs)
    _run_long_cmd_with_heartbeat(cmd, label=f"Installing {label_pkgs}", timeout=timeout)


_FLOAT16_INCOMPATIBLE_MODEL_TYPES = ("gemma3", "gemma2", "gemma3_text")

_VLLM_OOM_OR_CTX_PATTERNS = (
    "no available memory for the cache blocks",
    "is larger than the available kv cache memory",
    "kv cache is needed",
    "estimated maximum model length",
    "decreasing max_model_len",
    "decreasing `max_model_len`",
    "resource_exhausted",
    "resource exhausted",
    "out of memory",
    "outofmemory",
    "not enough memory",
    "cannot allocate",
    "failed to allocate",
    "insufficient memory",
    "memory_limit",
    "mem_fraction_static",
    "longer than the model",
    "is larger than the maximum",
    "is greater than the derived",
    "exceeds the model's max",
    "exceeds max context",
    "exceeds maximum context",
    "context length is larger",
)

_VLLM_CTX_LIMIT_PATTERNS = (
    "longer than the model",
    "is larger than the maximum",
    "is greater than the derived",
    "exceeds the model's max",
    "exceeds max context",
    "exceeds maximum context",
    "context length is larger",
)

_VLLM_CLI_VALIDATION_PATTERNS = (
    "unrecognized arguments",
    "invalid choice:",
    "validation error for structuredoutputsconfig",
    "validation error for engineargs",
    "validation error for asyncengineargs",
    "is only supported for",
    "invalid loads value",
    "only fast tokenizers are supported",
)

_TPU_BATCH_ERROR_PATTERNS = (
    "xgrammar",
    "bitmask",
    "batch size",
    "max_num_seqs",
    "max_running_requests",
    "tpu hbm",
    "hbm oom",
)

_ANSI_ESCAPE_RE = re.compile(r"\x1b\[[0-9;]*[a-zA-Z]")
_FLOAT16_RE = re.compile(r"(?<![a-z])float16")
_TS_BENIGN_LOG_RE = re.compile(
    r"^(?:\d{2,4}[-/]\d{2}(?:[-/]\d{2})?\s+)?\d{2}:\d{2}:\d{2}(?:[.,]\d+)?\s+(?:info|warning)[\s:]"
)


def _append_note(existing, addition):
    if not addition:
        return existing
    return f"{existing}; {addition}" if existing else addition


def _valid_max_len(val):
    if isinstance(val, bool) or val is None:
        return None
    if isinstance(val, int):
        return val if 0 < val <= 2_000_000 else None
    if isinstance(val, float) and val.is_integer():
        ival = int(val)
        return ival if 0 < ival <= 2_000_000 else None
    return None


def _find_cached_hf_file(hf_repo, filename):
    if not hf_repo or not filename:
        return None
    if os.path.isdir(hf_repo):
        direct = os.path.join(hf_repo, filename)
        if os.path.isfile(direct):
            return direct

    hub_dirs = []
    for cand in (
        os.environ.get("HF_HUB_CACHE"),
        os.path.join(os.environ["HF_HOME"], "hub") if os.environ.get("HF_HOME") else None,
        os.path.join(os.environ["XDG_CACHE_HOME"], "huggingface", "hub")
        if os.environ.get("XDG_CACHE_HOME")
        else None,
        os.path.expanduser("~/.cache/huggingface/hub"),
    ):
        if cand and cand not in hub_dirs and os.path.isdir(cand):
            hub_dirs.append(cand)

    repo_folder = "models--" + hf_repo.replace("/", "--")
    for hub_dir in hub_dirs:
        repo_cache = os.path.join(hub_dir, repo_folder)
        if not os.path.isdir(repo_cache):
            continue
        ref_main = os.path.join(repo_cache, "refs", "main")
        if os.path.isfile(ref_main):
            try:
                with open(ref_main, "r", encoding="utf-8", errors="replace") as fh:
                    rev = fh.read().strip()
                if rev and "/" not in rev and "\\" not in rev and rev not in (".", ".."):
                    snap_file = os.path.join(repo_cache, "snapshots", rev, filename)
                    if os.path.isfile(snap_file):
                        return snap_file
            except OSError:
                pass
        snap_root = os.path.join(repo_cache, "snapshots")
        if os.path.isdir(snap_root):
            matches = []
            try:
                for rev in os.listdir(snap_root):
                    cand = os.path.join(snap_root, rev, filename)
                    if os.path.isfile(cand):
                        try:
                            mtime = os.path.getmtime(cand)
                        except OSError:
                            mtime = 0.0
                        matches.append((mtime, cand))
            except OSError:
                pass
            if matches:
                matches.sort(reverse=True)
                return matches[0][1]
    return None


def _read_hf_repo_text(hf_repo, filename, hf_token=None, timeout=15):
    cached = _find_cached_hf_file(hf_repo, filename)
    if cached:
        try:
            with open(cached, "rb") as fh:
                return fh.read(2 * 1024 * 1024).decode("utf-8", errors="replace")
        except OSError:
            pass

    try:
        url = _hf_resolve_url(hf_repo, filename)
        headers = {"User-Agent": "ai-personas-colab/0.3"}
        if hf_token and _is_hf_https_url(url):
            headers["Authorization"] = f"Bearer {hf_token}"
        req = urllib.request.Request(url, headers=headers)
        with _URL_OPENER.open(req, timeout=timeout) as resp:
            return resp.read(2 * 1024 * 1024).decode("utf-8", errors="replace")
    except Exception:
        return None


def _hf_repo_file_exists(hf_repo, filename, hf_token=None, timeout=15):
    if not hf_repo or not filename:
        return False
    if _find_cached_hf_file(hf_repo, filename):
        return True
    if os.path.isdir(hf_repo):
        return False
    url = _hf_resolve_url(hf_repo, filename)
    headers = {"User-Agent": "ai-personas-colab/0.3"}
    if hf_token and _is_hf_https_url(url):
        headers["Authorization"] = f"Bearer {hf_token}"
    try:
        req = urllib.request.Request(url, headers=headers, method="HEAD")
        with _URL_OPENER.open(req, timeout=timeout) as resp:
            status = getattr(resp, "status", 200)
            return 200 <= status < 300
    except urllib.error.HTTPError as err:
        if err.code == 404:
            return False
        if err.code in (403, 405):
            try:
                range_headers = dict(headers)
                range_headers["Range"] = "bytes=0-0"
                req = urllib.request.Request(url, headers=range_headers)
                with _URL_OPENER.open(req, timeout=timeout) as resp:
                    status = getattr(resp, "status", 200)
                    resp.read(1)
                    return status in (200, 206)
            except urllib.error.HTTPError as err2:
                if err2.code == 404:
                    return False
                return None
            except Exception:
                return None
        return None
    except Exception:
        return None


def _chat_template_has_enable_thinking(chat_template):
    if isinstance(chat_template, str):
        return "enable_thinking" in chat_template
    if isinstance(chat_template, list):
        for entry in chat_template:
            if isinstance(entry, str) and "enable_thinking" in entry:
                return True
            if isinstance(entry, dict):
                tmpl = entry.get("template")
                if isinstance(tmpl, str) and "enable_thinking" in tmpl:
                    return True
    return False


def _probe_hf_model_config(hf_repo, hf_token=None):
    info = {
        "native_max_len": None,
        "model_type": None,
        "torch_dtype": None,
        "quant_method": None,
        "num_nextn_predict_layers": 0,
        "is_multimodal": False,
        "supports_enable_thinking": False,
        "has_fast_tokenizer": False,
        "head_dim": None,
        "has_hybrid_linear_attn": False,
    }
    if not isinstance(hf_repo, str) or not hf_repo.strip():
        return info

    cfg = {}
    cfg_text = _read_hf_repo_text(hf_repo, "config.json", hf_token=hf_token, timeout=15)
    if cfg_text:
        try:
            parsed = json.loads(cfg_text)
            if isinstance(parsed, dict):
                cfg = parsed
        except Exception:
            cfg = {}

    tok_cfg = {}
    tok_text = _read_hf_repo_text(hf_repo, "tokenizer_config.json", hf_token=hf_token, timeout=15)
    if tok_text:
        try:
            parsed = json.loads(tok_text)
            if isinstance(parsed, dict):
                tok_cfg = parsed
        except Exception:
            tok_cfg = {}

    text_cfg = cfg.get("text_config") if isinstance(cfg.get("text_config"), dict) else {}
    llm_cfg = cfg.get("llm_config") if isinstance(cfg.get("llm_config"), dict) else {}

    max_len_candidates = (
        cfg.get("max_position_embeddings"),
        text_cfg.get("max_position_embeddings"),
        llm_cfg.get("max_position_embeddings"),
        cfg.get("n_positions"),
        text_cfg.get("n_positions"),
        llm_cfg.get("n_positions"),
        cfg.get("seq_length"),
        text_cfg.get("seq_length"),
        llm_cfg.get("seq_length"),
        cfg.get("max_seq_len"),
        text_cfg.get("max_seq_len"),
        llm_cfg.get("max_seq_len"),
        cfg.get("model_max_length"),
        text_cfg.get("model_max_length"),
        llm_cfg.get("model_max_length"),
    )
    for raw_len in max_len_candidates:
        valid_len = _valid_max_len(raw_len)
        if valid_len is not None:
            info["native_max_len"] = valid_len
            break

    for sub in (cfg, text_cfg, llm_cfg):
        rs = sub.get("rope_scaling")
        if not isinstance(rs, dict):
            continue
        factor = rs.get("factor")
        orig_max = _valid_max_len(rs.get("original_max_position_embeddings"))
        if (
            orig_max is not None
            and isinstance(factor, (int, float))
            and not isinstance(factor, bool)
            and 1.0 < factor <= 1024.0
        ):
            scaled_len = _valid_max_len(int(orig_max * factor))
            if scaled_len is not None:
                cur = info["native_max_len"]
                info["native_max_len"] = (
                    max(cur, scaled_len) if isinstance(cur, int) else scaled_len
                )
            break

    for raw_mt in (cfg.get("model_type"), text_cfg.get("model_type"), llm_cfg.get("model_type")):
        if isinstance(raw_mt, str) and raw_mt.strip():
            info["model_type"] = raw_mt.strip().lower()
            break

    for raw_dt in (
        cfg.get("torch_dtype"),
        cfg.get("dtype"),
        text_cfg.get("torch_dtype"),
        text_cfg.get("dtype"),
        llm_cfg.get("torch_dtype"),
        llm_cfg.get("dtype"),
    ):
        if isinstance(raw_dt, str) and raw_dt.strip():
            info["torch_dtype"] = raw_dt.strip().lower()
            break

    known_quant_methods = (
        "fp8",
        "awq_marlin",
        "awq",
        "gptq_marlin",
        "gptq",
        "compressed-tensors",
        "mxfp4",
        "nvfp4",
        "bitsandbytes",
    )
    for sub in (cfg, text_cfg, llm_cfg):
        qcfg = sub.get("quantization_config")
        if isinstance(qcfg, dict):
            qm = qcfg.get("quant_method")
            if isinstance(qm, str) and qm.strip():
                info["quant_method"] = qm.strip().lower()
                break
            qfmt = str(qcfg.get("format") or qcfg.get("quant_type") or "").strip().lower()
            if qfmt:
                for cand_q in known_quant_methods:
                    if cand_q in qfmt:
                        info["quant_method"] = cand_q
                        break
                if info["quant_method"]:
                    break
            if qcfg.get("load_in_4bit") or qcfg.get("load_in_8bit"):
                info["quant_method"] = "bitsandbytes"
                break
        elif isinstance(sub.get("quant_method"), str) and sub["quant_method"].strip():
            info["quant_method"] = sub["quant_method"].strip().lower()
            break

    for sub in (cfg, text_cfg, llm_cfg):
        raw_mtp = sub.get("num_nextn_predict_layers")
        if raw_mtp is None:
            raw_mtp = sub.get("mtp_num_hidden_layers")
        if isinstance(raw_mtp, int) and not isinstance(raw_mtp, bool) and raw_mtp > 0:
            info["num_nextn_predict_layers"] = raw_mtp
            break

    if isinstance(cfg.get("vision_config"), dict) or isinstance(cfg.get("visual"), dict):
        info["is_multimodal"] = True
    elif isinstance(cfg.get("architectures"), list):
        for arch in cfg["architectures"]:
            if isinstance(arch, str) and "conditionalgeneration" in arch.lower():
                info["is_multimodal"] = True
                break

    if _chat_template_has_enable_thinking(tok_cfg.get("chat_template")):
        info["supports_enable_thinking"] = True
    else:
        jinja_text = _read_hf_repo_text(
            hf_repo, "chat_template.jinja", hf_token=hf_token, timeout=15
        )
        if isinstance(jinja_text, str) and "enable_thinking" in jinja_text:
            info["supports_enable_thinking"] = True

    for sub in (cfg, text_cfg, llm_cfg):
        hd = sub.get("head_dim")
        if isinstance(hd, int) and not isinstance(hd, bool) and hd > 0:
            info["head_dim"] = hd
            break
        hs = sub.get("hidden_size")
        nh = sub.get("num_attention_heads")
        if (
            isinstance(hs, int)
            and not isinstance(hs, bool)
            and isinstance(nh, int)
            and not isinstance(nh, bool)
            and hs > 0
            and nh > 0
        ):
            info["head_dim"] = hs // nh
            break

    mt_low = (info.get("model_type") or "").lower()
    if "qwen3_5" in mt_low or "qwen3.5" in mt_low:
        info["has_hybrid_linear_attn"] = True
    else:
        for sub in (cfg, text_cfg, llm_cfg):
            if sub.get("linear_num_key_heads") or sub.get("linear_key_head_dim"):
                info["has_hybrid_linear_attn"] = True
                break
            lt = sub.get("layer_types")
            if isinstance(lt, list) and any(
                isinstance(x, str)
                and any(k in x.lower() for k in ("linear_attention", "deltanet", "mamba", "ssm"))
                for x in lt
            ):
                info["has_hybrid_linear_attn"] = True
                break

    if (
        _hf_repo_file_exists(hf_repo, "tokenizer.json", hf_token=hf_token, timeout=15) is True
        or _hf_repo_file_exists(hf_repo, "tekken.json", hf_token=hf_token, timeout=15) is True
    ):
        info["has_fast_tokenizer"] = True

    return info


def _help_has_flag(help_text, flag):
    if not help_text:
        return False
    return bool(re.search(r"(?<!-)" + re.escape(flag) + r"(?![A-Za-z0-9_-])", help_text))


def _help_flag_active(help_text, flag):
    if not help_text or not _help_has_flag(help_text, flag):
        return False
    defn_pat = re.compile(
        r"^\s*(?:-[A-Za-z0-9_.-]+(?:,\s*|\s+/\s+))*"
        + re.escape(flag)
        + r"(?![A-Za-z0-9_-])"
    )
    lines = help_text.splitlines()
    matched_defn = False
    for i, ln in enumerate(lines):
        if defn_pat.search(ln):
            matched_defn = True
            block = [ln]
            for j in range(i + 1, min(len(lines), i + 4)):
                nxt = lines[j].lstrip()
                if not nxt or nxt.startswith("-"):
                    break
                block.append(lines[j])
            window = "\n".join(block).lower()
            if "has been removed" in window or "argument was removed" in window:
                return False
            return True
    return not matched_defn and _help_has_flag(help_text, flag)


def _probe_vllm_flags(vllm_bin, py_bin=None, allow_guidance=True, help_timeout=45):
    target_flags = {
        "structured_outputs_config": "--structured-outputs-config",
        "override_generation_config": "--override-generation-config",
        "default_chat_template_kwargs": "--default-chat-template-kwargs",
        "enable_prefix_caching": "--enable-prefix-caching",
        "max_num_seqs": "--max-num-seqs",
        "kv_cache_dtype": "--kv-cache-dtype",
        "kv_offloading_size": "--kv-offloading-size",
        "kv_offloading_backend": "--kv-offloading-backend",
        "enable_chunked_prefill": "--enable-chunked-prefill",
        "max_num_batched_tokens": "--max-num-batched-tokens",
        "async_scheduling": "--async-scheduling",
        "no_async_scheduling": "--no-async-scheduling",
        "swap_space": "--swap-space",
        "speculative_config": "--speculative-config",
        "enable_auto_tool_choice": "--enable-auto-tool-choice",
        "language_model_only": "--language-model-only",
        "limit_mm_per_prompt": "--limit-mm-per-prompt",
        "compilation_config": "--compilation-config",
        "reasoning_parser": "--reasoning-parser",
    }
    cache_tag = f"vllm_flags_v3_{int(bool(allow_guidance))}"
    cached_vllm = _probe_cache_get(cache_tag, vllm_bin)
    if (
        isinstance(cached_vllm, dict)
        and not cached_vllm.get("help_timed_out")
        and all(k in cached_vllm for k in target_flags)
    ):
        return cached_vllm

    result = {key: False for key in target_flags}
    result["structured_outputs_backend"] = None
    result["help_timed_out"] = False

    probe_env = os.environ.copy()
    probe_env["JAX_PLATFORMS"] = "cpu"
    probe_env["PJRT_DEVICE"] = "CPU"

    help_text = ""
    # Modern vLLM (>=0.11) exposes all flags in one shot via `--help=all` (while plain
    # `--help` only prints a grouped summary, costing a second ~34s cold import).
    # Try `--help=all` first; fall back at most once to `--help` when `--help=all`
    # exited without timing out (older vLLM), and never spawn per-flag subprocesses.
    res = _run_cmd([vllm_bin, "serve", "--help=all"], timeout=help_timeout, env=probe_env)
    if res is not None and res.returncode == 0:
        help_text = (res.stdout or "") + "\n" + (res.stderr or "")
    if res is not None and not _help_has_flag(help_text, "--max-model-len"):
        res_basic = _run_cmd([vllm_bin, "serve", "--help"], timeout=help_timeout, env=probe_env)
        if res_basic is not None:
            help_text += "\n" + (res_basic.stdout or "") + "\n" + (res_basic.stderr or "")

    for key, flag in target_flags.items():
        result[key] = _help_has_flag(help_text, flag)
    if not help_text.strip() or not _help_has_flag(help_text, "--max-model-len"):
        # --max-num-seqs has existed in every vLLM release; keep it enabled if
        # `vllm serve --help` timed out or printed only grouped summaries so
        # vLLM never falls back to default 256.
        result["max_num_seqs"] = True
        result["help_timed_out"] = True

    if not py_bin:
        cand_py = os.path.join(os.path.dirname(vllm_bin), "python")
        py_bin = cand_py if os.path.isfile(cand_py) else sys.executable

    if py_bin:
        if allow_guidance:
            llg_probe = _run_cmd([py_bin, "-c", "import llguidance"], timeout=15, env=probe_env)
            if llg_probe is not None and llg_probe.returncode == 0:
                result["structured_outputs_backend"] = "guidance"
        if result["structured_outputs_backend"] is None:
            xg_probe = _run_cmd([py_bin, "-c", "import xgrammar"], timeout=15, env=probe_env)
            if xg_probe is not None and xg_probe.returncode == 0:
                result["structured_outputs_backend"] = "xgrammar"

    if not result.get("help_timed_out"):
        _probe_cache_put(cache_tag, vllm_bin, result)
    return result


def _is_vllm_oom_or_ctx_error(err_text):
    low = (err_text or "").lower()
    return any(p in low for p in _VLLM_OOM_OR_CTX_PATTERNS)


def _is_vllm_ctx_limit_error(err_text):
    low = (err_text or "").lower()
    return any(p in low for p in _VLLM_CTX_LIMIT_PATTERNS)


def _is_vllm_cli_validation_error(err_text):
    low = (err_text or "").lower()
    return any(p in low for p in _VLLM_CLI_VALIDATION_PATTERNS)


def _is_tpu_batch_or_oom_error(err_text):
    low = (err_text or "").lower()
    return _is_vllm_oom_or_ctx_error(low) or any(p in low for p in _TPU_BATCH_ERROR_PATTERNS)


def _is_benign_vllm_log_line(ln):
    return (
        ln.startswith(("info:", "warning:", "info ", "warning "))
        or "] info " in ln
        or "] warning " in ln
        or ") info " in ln
        or ") warning " in ln
        or "server_args=" in ln
        or bool(_TS_BENIGN_LOG_RE.match(ln))
    )


def _is_flashinfer_or_ninja_error(err_text):
    low = (err_text or "").lower()
    return (
        "no such file or directory: 'ninja'" in low
        or "run_ninja" in low
        or ("flashinfer" in low and ("jit" in low or "ninja" in low or "compile" in low or "nvcc" in low))
    )


def _is_vllm_kv_dtype_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "kv_cache_dtype",
                "kv-cache-dtype",
                "kv cache dtype",
                "fp8 kv cache",
                "fp8_e4m3",
                "fp8_e5m2",
                "fp8_inc",
            )
        ):
            return True
        if "fp8" in ln and any(
            k in ln
            for k in (
                "kv",
                "cache",
                "flash_attn",
                "flashinfer",
                "triton",
                "not supported",
                "unsupported",
                "does not support",
                "incompatible",
                "invalid",
                "assertion",
                "compute capability",
                "not implemented",
                "notimplementederror",
                "pallas",
            )
        ):
            return True
    return False


def _is_vllm_kv_offloading_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "offloadingconnector",
                "kv_offloading",
                "kv-offloading",
                "does not support hma",
                "disable-hybrid-kv-cache-manager",
                "hybrid kv cache manager",
            )
        ):
            return True
    return False


def _is_vllm_structured_outputs_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "structured_outputs",
                "structured-outputs",
                "structuredoutputsconfig",
                "disable_any_whitespace",
                "xgrammar",
                "llguidance",
            )
        ):
            return True
    return False


def _is_vllm_chat_template_kwargs_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "default_chat_template_kwargs",
                "default-chat-template-kwargs",
                "enable_thinking",
            )
        ):
            return True
    return False


def _is_vllm_speculative_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "speculative_config",
                "speculative-config",
                "speculative decoding",
                "speculative_decoding",
                "num_speculative_tokens",
                "num_nextn_predict_layers",
                "mtp",
                "draft_model",
                "speculator",
            )
        ):
            return True
    return False


def _is_sglang_hicache_error(err_text):
    if not err_text:
        return False
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        if any(
            k in ln
            for k in (
                "hierarchical-cache",
                "hierarchical_cache",
                "hicache",
                "hiradix",
            )
        ):
            return True
    return False


def _resolve_tpu_cache_dirs():
    drive_root = "/content/drive/MyDrive"
    if os.path.isdir(drive_root) and os.access(drive_root, os.W_OK):
        try:
            drive_base = os.path.join(drive_root, ".ai-personas-colab")
            xla_cache = os.path.join(drive_base, "xla_cache")
            jax_cache = os.path.join(drive_base, "jax_cache")
            os.makedirs(xla_cache, exist_ok=True)
            os.makedirs(jax_cache, exist_ok=True)
            probe_file = os.path.join(drive_base, f".write-probe-{os.getpid()}")
            with open(probe_file, "wb") as pf:
                pf.write(b"ok")
            os.unlink(probe_file)
            _log(f"Using persistent Google Drive TPU compilation cache at {drive_base}")
            return xla_cache, jax_cache
        except OSError as exc:
            _log(f"Google Drive TPU cache unavailable ({exc}); using local /tmp cache")
    xla_cache = os.path.join(STORAGE_ROOT, "xla_cache")
    jax_cache = os.path.join(STORAGE_ROOT, "jax_cache")
    os.makedirs(xla_cache, exist_ok=True)
    os.makedirs(jax_cache, exist_ok=True)
    return xla_cache, jax_cache


def _is_vllm_dtype_conflict(err_text, dtype_arg):
    if not dtype_arg or not err_text:
        return False
    lines = []
    for raw_ln in err_text.splitlines():
        ln = _ANSI_ESCAPE_RE.sub("", raw_ln).strip().lower()
        if not ln or _is_benign_vllm_log_line(ln):
            continue
        lines.append(ln)

    if dtype_arg == "half":
        for ln in lines:
            has_fp16 = bool(_FLOAT16_RE.search(ln))
            explicit_fp16_reject = bool(
                re.search(
                    r"(?:does not support|not support|cannot use)\s+(?:torch\.)?float16",
                    ln,
                )
                or re.search(r"(?<![a-z])float16\s+is\s+not\s+supported", ln)
            )
            if explicit_fp16_reject:
                return True
            if "bfloat16" in ln and (
                "use float16" in ln
                or "float16 instead" in ln
                or "using float16" in ln
            ):
                continue
            if (has_fp16 or "dtype=half" in ln or "--dtype half" in ln) and any(
                k in ln
                for k in (
                    "unsupported",
                    "invalid dtype",
                    "incompatible",
                    "not compatible",
                    "not supported",
                    "conflict",
                    "mismatch",
                    "overflow",
                )
            ):
                return True
        return False

    if dtype_arg == "bfloat16":
        for ln in lines:
            has_fp16 = bool(_FLOAT16_RE.search(ln))
            if (
                has_fp16
                and (
                    "using bfloat16" in ln
                    or "bfloat16 instead" in ln
                    or "using bf16" in ln
                    or "bf16 instead" in ln
                    or (
                        "does not support" in ln
                        and (
                            "to bfloat16" in ln
                            or "use bfloat16" in ln
                            or "to bf16" in ln
                        )
                    )
                )
                and not any(k in ln for k in ("cannot ", "failed to ", "unable to "))
            ):
                continue
            if (
                "does not support bfloat16" in ln
                or "does not support torch.bfloat16" in ln
                or "bfloat16 is not supported" in ln
                or "not support bfloat16" in ln
                or "cannot use bfloat16" in ln
            ):
                return True
            if ("bfloat16" in ln or "bf16" in ln) and any(
                k in ln
                for k in (
                    "unsupported",
                    "invalid dtype",
                    "incompatible",
                    "not compatible",
                    "not supported",
                    "does not support",
                    "conflict",
                    "mismatch",
                    "must be",
                    "only supports",
                )
            ):
                return True
            if "dtype" in ln and any(
                k in ln
                for k in (
                    "unsupported dtype",
                    "invalid dtype",
                    "dtype conflict",
                    "dtype mismatch",
                    "incompatible dtype",
                    "is not supported for quantization",
                    "not compatible with",
                )
            ):
                return True
        return False

    return False


def _build_ctx_candidates(ctx_size):
    candidates = [ctx_size]
    for fallback_ctx in (40960, 32768, 24576, 16384, 8192, 4096, 2048):
        if fallback_ctx < ctx_size and fallback_ctx not in candidates:
            candidates.append(fallback_ctx)
    return candidates


def _prefetch_hf_snapshot(hf_repo, hf_token=None, py_bin=None, is_tpu=False, env=None):
    if not hf_repo or not isinstance(hf_repo, str) or "/" not in hf_repo:
        return
    _evict_inactive_cached_models(active_repo=hf_repo)
    runner_py = py_bin if (py_bin and os.path.isfile(py_bin)) else sys.executable
    sub_env = (env.copy() if isinstance(env, dict) else os.environ.copy())
    sub_env["HF_HOME"] = HF_HOME_DIR
    sub_env["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    sub_env["JAX_PLATFORMS"] = "cpu"
    sub_env["PJRT_DEVICE"] = "CPU"
    if hf_token:
        sub_env["HF_TOKEN"] = hf_token
        sub_env["HUGGING_FACE_HUB_TOKEN"] = hf_token
    else:
        sub_env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    helper_code = r"""
import os, sys
repo_id = sys.argv[1]
cache_dir = sys.argv[2]
is_tpu = sys.argv[3] == "1"
token = os.environ.get("HF_TOKEN") or None

try:
    from huggingface_hub import HfApi, snapshot_download
    from huggingface_hub.errors import GatedRepoError, HfHubHTTPError, RepositoryNotFoundError
except Exception:
    sys.exit(0)

ignore_patterns = None
try:
    files = HfApi(token=token).list_repo_files(repo_id=repo_id)
    if any(f.lower().endswith(".safetensors") for f in files):
        ignore_patterns = ["*.pth", "*.pt", "*.bin", "*.gguf", "*.msgpack", "*.h5", "*.ot", "original/*"]
except GatedRepoError as exc:
    sys.stderr.write(f"HF_AUTH_ERROR:403:{exc}\n")
    sys.exit(41)
except RepositoryNotFoundError as exc:
    sys.stderr.write(f"HF_NOT_FOUND_ERROR:404:{exc}\n")
    sys.exit(44)
except HfHubHTTPError as exc:
    code = getattr(getattr(exc, "response", None), "status_code", None)
    if code in (401, 403):
        sys.stderr.write(f"HF_AUTH_ERROR:{code}:{exc}\n")
        sys.exit(41)
    if code == 404:
        sys.stderr.write(f"HF_NOT_FOUND_ERROR:404:{exc}\n")
        sys.exit(44)
except Exception:
    pass

try:
    snap_dir = snapshot_download(
        repo_id=repo_id,
        cache_dir=cache_dir,
        token=token,
        max_workers=4 if is_tpu else 8,
        ignore_patterns=ignore_patterns,
    )
    if is_tpu and snap_dir and os.path.isdir(snap_dir) and hasattr(os, "posix_fadvise"):
        fadv_dontneed = getattr(os, "POSIX_FADV_DONTNEED", None)
        if fadv_dontneed is not None:
            for root, _, names in os.walk(snap_dir):
                for name in names:
                    p = os.path.join(root, name)
                    try:
                        fd = os.open(p, os.O_RDONLY)
                        try:
                            os.posix_fadvise(fd, 0, 0, fadv_dontneed)
                        finally:
                            os.close(fd)
                    except OSError:
                        pass
except GatedRepoError as exc:
    sys.stderr.write(f"HF_AUTH_ERROR:403:{exc}\n")
    sys.exit(41)
except RepositoryNotFoundError as exc:
    sys.stderr.write(f"HF_NOT_FOUND_ERROR:404:{exc}\n")
    sys.exit(44)
except HfHubHTTPError as exc:
    code = getattr(getattr(exc, "response", None), "status_code", None)
    if code in (401, 403):
        sys.stderr.write(f"HF_AUTH_ERROR:{code}:{exc}\n")
        sys.exit(41)
    if code == 404:
        sys.stderr.write(f"HF_NOT_FOUND_ERROR:404:{exc}\n")
        sys.exit(44)
    sys.stderr.write(f"HF_PREFETCH_WARN:{exc}\n")
    sys.exit(2)
except Exception as exc:
    sys.stderr.write(f"HF_PREFETCH_WARN:{exc}\n")
    sys.exit(2)
"""
    _log(
        f"Pre-downloading Hugging Face weights for {hf_repo} in isolated subprocess "
        f"(cache_dir={HF_HUB_CACHE_DIR}, max_workers={4 if is_tpu else 8}) before switching listener..."
    )
    try:
        _run_long_cmd_with_heartbeat(
            [runner_py, "-c", helper_code, hf_repo, HF_HUB_CACHE_DIR, "1" if is_tpu else "0"],
            label=f"Pre-downloading {hf_repo}",
            timeout=900,
            env=sub_env,
        )
        _log(f"Pre-download complete for {hf_repo}.")
    except RuntimeError as exc:
        msg = str(exc)
        if "exit 41" in msg or "HF_AUTH_ERROR:" in msg:
            raise RuntimeError(
                f"Access denied to Hugging Face repository '{hf_repo}' (HTTP 401/403). "
                "This repository is gated or private; configure a valid HF_TOKEN with access granted "
                f"before switching models. Details: {_redact(msg)}"
            ) from None
        if "exit 44" in msg or "HF_NOT_FOUND_ERROR:" in msg:
            raise RuntimeError(
                f"Hugging Face repository '{hf_repo}' was not found (HTTP 404). "
                f"Verify the repository ID. Details: {_redact(msg)}"
            ) from None
        _log(f"Non-fatal HF snapshot pre-download note for {hf_repo}: {_redact(msg)}")


def _select_reasoning_parser(model_cfg, hf_repo, engine):
    if not model_cfg.get("supports_enable_thinking"):
        return None
    mt = (model_cfg.get("model_type") or "").lower()
    repo = (hf_repo or "").lower()
    if "qwen3" in mt or "qwen3" in repo:
        return "qwen3"
    if "deepseek" in mt or "deepseek-r1" in repo or "deepseek_r1" in repo or "qwq" in repo:
        return "deepseek-r1" if engine == "sglang" else "deepseek_r1"
    if "glm4" in mt or "glm-4.5" in repo or "glm-4.7" in repo:
        return "glm45"
    if mt == "gemma4" or "gemma-4" in repo:
        return "auto" if engine == "sglang" else "gemma4"
    return "auto" if engine == "sglang" else "deepseek_r1"


def _launch_vllm(hw):
    if not hw.get("gpu_name"):
        raise RuntimeError("vLLM GPU engine requires an NVIDIA GPU, but none was detected on this Colab VM.")

    port = int(_SPEC["remote_port"])
    requested_ctx_size = int(_SPEC["ctx_size"])
    ctx_size = requested_ctx_size
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]
    hf_repo = _SPEC["hf_repo"]
    fallback_note = None

    model_cfg = _probe_hf_model_config(hf_repo, _SPEC.get("hf_token"))
    _log(
        f"Probed HF model config for {hf_repo}: model_type={model_cfg.get('model_type')}, "
        f"native_max_len={model_cfg.get('native_max_len')}, dtype={model_cfg.get('torch_dtype')}, "
        f"quant={model_cfg.get('quant_method')}, "
        f"mtp_layers={model_cfg.get('num_nextn_predict_layers')}, "
        f"enable_thinking={model_cfg.get('supports_enable_thinking')}, "
        f"fast_tokenizer={model_cfg.get('has_fast_tokenizer')}"
    )
    native_max_len = model_cfg.get("native_max_len")
    if isinstance(native_max_len, int) and native_max_len < ctx_size:
        clamped_ctx = max(512, native_max_len)
        if clamped_ctx < ctx_size:
            _log(
                f"Clamping max_model_len from {ctx_size} to {clamped_ctx} "
                f"(model native_max_len={native_max_len})"
            )
            ctx_size = clamped_ctx
            _SPEC["ctx_size"] = ctx_size
            fallback_note = _append_note(
                fallback_note,
                f"Clamped max_model_len from {requested_ctx_size} to {ctx_size} (model native_max_len={native_max_len})",
            )

    venv_dir = os.path.join(VENVS_ROOT, "vllm")
    uv_bin, py_bin = _ensure_isolated_venv(venv_dir)
    vllm_bin = os.path.join(venv_dir, "bin", "vllm")
    if not os.path.isfile(vllm_bin):
        _install_venv_package(uv_bin, py_bin, "vllm", timeout=600)
    if not shutil.which("ninja") and not os.path.isfile(os.path.join(venv_dir, "bin", "ninja")):
        try:
            _install_venv_package(uv_bin, py_bin, "ninja", timeout=120)
        except Exception as exc:
            _log(f"Optional ninja install for vLLM FlashInfer skipped ({_redact(str(exc))})")

    vllm_flags = _probe_vllm_flags(
        vllm_bin, py_bin, allow_guidance=bool(model_cfg.get("has_fast_tokenizer"))
    )
    _log(
        f"Probed vLLM CLI flags: enable_prefix_caching={vllm_flags['enable_prefix_caching']}, "
        f"max_num_seqs={vllm_flags['max_num_seqs']}, "
        f"kv_cache_dtype={vllm_flags['kv_cache_dtype']}, "
        f"kv_offloading_size={vllm_flags['kv_offloading_size']}, "
        f"compilation_config={vllm_flags['compilation_config']}, "
        f"chunked_prefill={vllm_flags['enable_chunked_prefill']}, "
        f"max_num_batched_tokens={vllm_flags['max_num_batched_tokens']}, "
        f"async_scheduling={vllm_flags['async_scheduling']}, "
        f"no_async_scheduling={vllm_flags['no_async_scheduling']}, "
        f"swap_space={vllm_flags['swap_space']}, "
        f"speculative_config={vllm_flags['speculative_config']}, "
        f"auto_tool_choice={vllm_flags['enable_auto_tool_choice']}, "
        f"structured_outputs={vllm_flags['structured_outputs_config']} "
        f"(backend={vllm_flags['structured_outputs_backend']}), "
        f"override_gen_cfg={vllm_flags['override_generation_config']}, "
        f"chat_template_kwargs={vllm_flags['default_chat_template_kwargs']}, "
        f"reasoning_parser={vllm_flags['reasoning_parser']}"
    )

    env = os.environ.copy()
    venv_bin_dir = os.path.join(venv_dir, "bin")
    path_parts = [venv_bin_dir]
    if os.path.isdir("/usr/local/cuda/bin"):
        path_parts.append("/usr/local/cuda/bin")
        env.setdefault("CUDA_HOME", "/usr/local/cuda")
    if env.get("PATH"):
        path_parts.append(env["PATH"])
    env["PATH"] = ":".join(path_parts)
    env["VLLM_API_KEY"] = api_key
    env["HF_XET_HIGH_PERFORMANCE"] = "1"
    env["HF_HOME"] = HF_HOME_DIR
    env["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    drive_root = "/content/drive/MyDrive"
    if os.path.isdir(drive_root) and os.access(drive_root, os.W_OK):
        try:
            vllm_cache = os.path.join(drive_root, ".ai-personas-colab", "vllm_cache")
            os.makedirs(vllm_cache, exist_ok=True)
            env["VLLM_CACHE_ROOT"] = vllm_cache
        except OSError:
            pass
    if _SPEC.get("hf_token"):
        env["HF_TOKEN"] = _SPEC["hf_token"]
        env["HUGGING_FACE_HUB_TOKEN"] = _SPEC["hf_token"]
    else:
        env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    gpu_upper = (hw.get("gpu_name") or "").upper()
    cc = hw.get("compute_cap")
    vram_gb = float(hw.get("vram_gb") or 0.0)
    ram_gb = float(hw.get("ram_gb") or 0.0)
    is_turing_or_older = (cc is not None and cc < 8.0) or ("T4" in gpu_upper)
    is_fp8_kv_gpu = (cc is not None and cc >= 8.9) or (
        cc is None
        and any(k in gpu_upper for k in ("NVIDIA L4", "H100", "H200", "RTX PRO 6000", "BLACKWELL"))
    )
    model_type = model_cfg.get("model_type") or ""
    dtype_arg = None
    if is_turing_or_older:
        if model_type in _FLOAT16_INCOMPATIBLE_MODEL_TYPES:
            dtype_arg = "auto"
            fallback_note = _append_note(
                fallback_note,
                f"Used --dtype auto on Turing/T4 for float16-incompatible model_type={model_type}",
            )
        else:
            dtype_arg = "half"

    # Size gpu_memory_utilization by VRAM tier for maximum KV cache capacity while
    # preserving headroom for CUDA graph capture and FlashAttention/FlashInfer scratchpads:
    # T4 (16GB): 0.85, L4 (24GB): 0.88, A100-40GB: 0.90, 80-96GB (A100-80G/H100/G4): 0.93.
    if vram_gb >= 64.0:
        gpu_mem_util = 0.93
    elif vram_gb >= 38.0:
        gpu_mem_util = 0.90
    elif vram_gb >= 20.0:
        gpu_mem_util = 0.88
    else:
        gpu_mem_util = 0.85
    gpu_mem_util_str = f"{gpu_mem_util:.2f}"
    # Keep --max-num-batched-tokens at 2048 on T4/L4 (<=24GB) so concurrent prefills
    # interleave cleanly without stalling active streaming decoders.
    batched_tokens = 8192 if vram_gb >= 38.0 else 2048
    if ram_gb >= 120.0:
        swap_space_gb = 32
    elif ram_gb >= 48.0:
        swap_space_gb = 16
    elif ram_gb >= 24.0:
        swap_space_gb = 8
    else:
        swap_space_gb = 0

    if vram_gb >= 64.0:
        slot_cap = 16
    elif vram_gb >= 38.0:
        slot_cap = 12
    elif vram_gb >= 20.0:
        slot_cap = 8
    else:
        slot_cap = 4
    requested_slots = int(_SPEC.get("parallel_slots") or 2)
    target_seqs = max(1, min(max(requested_slots, 4 if vram_gb >= 20.0 else 2), slot_cap))
    initial_target_seqs = target_seqs

    mt_low = (model_cfg.get("model_type") or "").lower()
    head_dim = model_cfg.get("head_dim")
    fp8_kv_unsafe_gpu = (
        "qwen3_5" in mt_low
        or "qwen3.5" in mt_low
        or bool(model_cfg.get("has_hybrid_linear_attn"))
        or (isinstance(head_dim, int) and head_dim > 256)
    )
    kv_cache_dtype_arg = (
        "fp8"
        if (is_fp8_kv_gpu and vllm_flags.get("kv_cache_dtype") and not fp8_kv_unsafe_gpu)
        else None
    )
    # Native OffloadingConnector does not support Hybrid KV Cache Manager (HMA)
    # used by hybrid linear-attention / sliding-window models (Qwen3.5, Gemma 2/3/4),
    # and on tight <20 GiB GPUs (e.g. T4 16GB, FP16 KV) PCIe CPU KV offload stalls
    # the scheduler at Running: 0 for 2+ minutes between requests while fetching blocks.
    kv_offload_unsafe_gpu = (
        fp8_kv_unsafe_gpu
        or vram_gb < 20.0
        or mt_low in (
            "gemma2",
            "gemma3",
            "gemma3_text",
            "gemma4",
        )
    )
    use_kv_offloading = bool(
        swap_space_gb > 0
        and vllm_flags.get("kv_offloading_size")
        and not kv_offload_unsafe_gpu
    )
    so_backend = vllm_flags.get("structured_outputs_backend")
    use_structured_outputs_cfg = bool(
        vllm_flags.get("structured_outputs_config") and so_backend
    )
    so_disable_any_whitespace = True
    use_chat_template_kwargs = bool(
        model_cfg.get("supports_enable_thinking")
        and vllm_flags.get("default_chat_template_kwargs")
    )
    reasoning_parser_arg = (
        _select_reasoning_parser(model_cfg, hf_repo, "vllm")
        if vllm_flags.get("reasoning_parser")
        else None
    )
    # Disable vLLM V1 async scheduling when supported (--no-async-scheduling):
    # async scheduling overlaps host FSM bitmasking with GPU sampling and can
    # trigger grammar desyncs/repetition issues on structured JSON outputs.
    use_no_async_scheduling = bool(vllm_flags.get("no_async_scheduling"))
    use_max_num_batched_tokens = bool(vllm_flags.get("max_num_batched_tokens"))
    has_mtp = int(model_cfg.get("num_nextn_predict_layers") or 0) > 0
    use_speculative = bool(has_mtp and vllm_flags.get("speculative_config") and vram_gb >= 22.0)
    use_fast_compile_cfg = bool(vllm_flags.get("compilation_config"))

    ctx_candidates = _build_ctx_candidates(ctx_size)
    last_err = ""
    attempt_num = 0
    max_vllm_attempts = 5
    oom_retries = 0
    opaque_crash_retries = 0
    use_optional_flags = True
    retried_without_optional_flags = False
    retried_without_compile_cfg = False
    retried_dtype_fallback = False
    retried_float32_fallback = False
    retried_kv_dtype_fallback = False
    retried_without_kv_offloading = False
    retried_without_no_async_sched = False
    retried_without_max_batched_tokens = False
    retried_minimal_structured_outputs_cfg = False
    retried_without_structured_outputs_cfg = False
    retried_without_chat_template_kwargs = False
    retried_without_reasoning_parser = False
    retried_without_speculative = False
    bumped_gpu_mem_util = False
    stepped_down_gpu_mem_util = False

    _prefetch_hf_snapshot(hf_repo, _SPEC.get("hf_token"), py_bin=py_bin, is_tpu=False, env=env)
    _stop_prior_listener(port)
    _write_key_atomic(api_key)
    ctx_idx = 0
    while ctx_idx < len(ctx_candidates):
        try_ctx = ctx_candidates[ctx_idx]
        gpu_mem_util_str = f"{gpu_mem_util:.2f}"
        if attempt_num > 0:
            _stop_prior_listener(port)

        cmd = [
            vllm_bin,
            "serve",
            hf_repo,
            "--served-model-name",
            model_id,
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
            "--max-model-len",
            str(try_ctx),
            "--gpu-memory-utilization",
            gpu_mem_util_str,
        ]
        if dtype_arg:
            cmd.extend(["--dtype", dtype_arg])

        # Keep --max-num-seqs, --enable-prefix-caching, --kv-cache-dtype, and
        # --max-num-batched-tokens outside optional tuning flags so a CLI
        # validation retry never disables prefix caching, drops --max-num-seqs
        # back to vLLM's 256 default, or uncaps prefill chunks and stalls decoders.
        use_max_num_seqs = bool(vllm_flags.get("max_num_seqs"))
        if use_max_num_seqs:
            cmd.extend(["--max-num-seqs", str(target_seqs)])
        active_max_num_seqs = target_seqs if use_max_num_seqs else "default"

        prefix_caching_enabled = bool(vllm_flags.get("help_timed_out"))
        if vllm_flags.get("enable_prefix_caching"):
            cmd.append("--enable-prefix-caching")
            prefix_caching_enabled = True

        if kv_cache_dtype_arg:
            cmd.extend(["--kv-cache-dtype", kv_cache_dtype_arg])

        if use_max_num_batched_tokens:
            cmd.extend(["--max-num-batched-tokens", str(batched_tokens)])

        if use_speculative:
            cmd.extend(
                [
                    "--speculative-config",
                    json.dumps(
                        {"method": "mtp", "num_speculative_tokens": 2},
                        separators=(",", ":"),
                    ),
                ]
            )
        if model_cfg.get("is_multimodal"):
            if vllm_flags.get("language_model_only"):
                cmd.append("--language-model-only")
            elif vllm_flags.get("limit_mm_per_prompt"):
                cmd.extend(
                    [
                        "--limit-mm-per-prompt",
                        json.dumps({"image": 0, "video": 0}, separators=(",", ":")),
                    ]
                )

        # Skip 150-220s cold Inductor torch.compile while capturing dense CUDA graph
        # batch sizes up to max_num_seqs so 3-12+ concurrent personas all stay in
        # fast CUDA-graphed decode — slashes Colab L4/A100 switch time by ~4x.
        if use_fast_compile_cfg:
            cg_sizes = [s for s in (1, 2, 3, 4, 6, 8, 10, 12, 16) if s <= target_seqs]
            if not cg_sizes:
                cg_sizes = [1]
            elif target_seqs not in cg_sizes and target_seqs <= 16:
                cg_sizes.append(target_seqs)
            cmd.extend(
                [
                    "--compilation-config",
                    json.dumps(
                        {"mode": 0, "cudagraph_capture_sizes": cg_sizes},
                        separators=(",", ":"),
                    ),
                ]
            )

        # Keep structured-outputs (disable_any_whitespace=true) and Qwen3
        # enable_thinking=false OUTSIDE volatile perf-tuning flags so an
        # unrelated flag retry never exposes Qwen3 to whitespace/thinking loops.
        if use_structured_outputs_cfg and so_backend:
            so_payload = {"backend": so_backend}
            if so_disable_any_whitespace:
                so_payload["disable_any_whitespace"] = True
            cmd.extend(
                [
                    "--structured-outputs-config",
                    json.dumps(so_payload, separators=(",", ":")),
                ]
            )
        if use_chat_template_kwargs:
            cmd.extend(
                [
                    "--default-chat-template-kwargs",
                    json.dumps({"enable_thinking": False}, separators=(",", ":")),
                ]
            )
        if reasoning_parser_arg:
            cmd.extend(["--reasoning-parser", reasoning_parser_arg])
        if use_no_async_scheduling:
            cmd.append("--no-async-scheduling")

        passed_optional_flags = False
        chunked_prefill_active = False
        active_swap_space = 0
        if use_kv_offloading:
            cmd.extend(["--kv-offloading-size", str(swap_space_gb)])
            if vllm_flags.get("kv_offloading_backend"):
                cmd.extend(["--kv-offloading-backend", "native"])
            active_swap_space = swap_space_gb
        if use_optional_flags:
            if vllm_flags.get("enable_chunked_prefill"):
                cmd.append("--enable-chunked-prefill")
                chunked_prefill_active = True
                passed_optional_flags = True
            if (not use_kv_offloading) and swap_space_gb > 0 and vllm_flags.get("swap_space"):
                cmd.extend(["--swap-space", str(swap_space_gb)])
                active_swap_space = swap_space_gb
                passed_optional_flags = True
            if try_ctx > 2048 and vllm_flags.get("override_generation_config"):
                cmd.extend(
                    [
                        "--override-generation-config",
                        json.dumps(
                            {"max_new_tokens": min(8192, max(2048, try_ctx // 2))},
                            separators=(",", ":"),
                        ),
                    ]
                )
                passed_optional_flags = True

        _log(
            f"Starting vLLM server for {hf_repo} on 127.0.0.1:{port} "
            f"(max_model_len={try_ctx}, max_num_seqs={active_max_num_seqs}, "
            f"prefix_caching={prefix_caching_enabled}, "
            f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
            f"chunked_prefill={chunked_prefill_active}, "
            f"max_num_batched_tokens={batched_tokens if use_max_num_batched_tokens else 'default'}, "
            f"swap_space={active_swap_space}, "
            f"speculative_mtp={use_speculative}, "
            f"reasoning_parser={reasoning_parser_arg or 'none'}, "
            f"gpu_memory_utilization={gpu_mem_util_str}, "
            f"dtype={dtype_arg or 'default'}, "
            f"optional_flags={passed_optional_flags})..."
        )
        append_log = attempt_num > 0
        log_offset = _log_file_size() if append_log else 0
        proc = _spawn_detached(
            cmd,
            env=env,
            append_log=append_log,
            banner=(
                f"vLLM attempt {attempt_num + 1} (ctx={try_ctx}, max_num_seqs={active_max_num_seqs}, "
                f"prefix_caching={prefix_caching_enabled}, kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
                f"speculative_mtp={use_speculative}, gpu_mem_util={gpu_mem_util_str}, "
                f"dtype={dtype_arg or 'default'}, optional_flags={passed_optional_flags})"
                if append_log
                else None
            ),
        )
        attempt_num += 1
        ok, err = _wait_for_ready(
            proc,
            port=port,
            api_key=api_key,
            model_id=model_id,
            timeout_secs=360,
            health_path="/health",
            require_model_match=True,
            label="vllm",
            log_offset=log_offset,
            max_log_lines=150,
        )
        if ok:
            _SPEC["ctx_size"] = try_ctx
            if use_max_num_seqs:
                _SPEC["parallel_slots"] = target_seqs
            _SPEC["kv_unified"] = True
            _SPEC["cont_batching"] = True
            _SPEC["prefix_caching"] = prefix_caching_enabled
            _SPEC["kv_cache_dtype"] = kv_cache_dtype_arg or "auto"
            if is_turing_or_older and dtype_arg == "half":
                fallback_note = _append_note(
                    fallback_note, "Added --dtype half for Turing/T4 (sm_75) compatibility"
                )
            if retried_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried with --dtype auto after --dtype half was rejected by model",
                )
            if retried_float32_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried with --dtype float32 after bfloat16 was rejected on Turing/T4",
                )
            if retried_kv_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Fell back to default KV cache dtype after --kv-cache-dtype fp8 was rejected",
                )
            if retried_without_speculative:
                fallback_note = _append_note(
                    fallback_note,
                    "Disabled native MTP speculative decoding after startup error",
                )
            if retried_without_optional_flags:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried without optional vLLM tuning flags after CLI validation error",
                )
            if use_max_num_seqs and target_seqs < initial_target_seqs:
                fallback_note = _append_note(
                    fallback_note,
                    f"Reduced vLLM --max-num-seqs from {initial_target_seqs} to {target_seqs} to fit GPU VRAM",
                )
            if try_ctx < ctx_size:
                fallback_note = _append_note(
                    fallback_note,
                    f"Started vLLM with reduced max_model_len={try_ctx} to fit GPU VRAM",
                )
            _log(
                f"vLLM ready (pid={proc.pid}, max_model_len={try_ctx}, "
                f"max_num_seqs={active_max_num_seqs}, "
                f"kv_unified=True, cont_batching=True, "
                f"prefix_caching={prefix_caching_enabled}, "
                f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
                f"chunked_prefill={chunked_prefill_active}, "
                f"speculative_mtp={use_speculative}, "
                f"reasoning_parser={reasoning_parser_arg or 'none'}, "
                f"gpu_memory_utilization={gpu_mem_util_str}, "
                f"dtype={dtype_arg or 'default'})"
            )
            return proc.pid, fallback_note

        last_err = err
        was_alive = proc.poll() is None
        _terminate_pid(proc.pid)
        err_low = err.lower()
        if "rejected bearer api key" in err_low:
            break
        if "timed out waiting" in err_low and was_alive:
            _log("vLLM startup timed out while server process was still running; skipping retry.")
            break

        attempt_log = _read_log_since(log_offset)
        check_text = f"{err}\n{attempt_log}" if attempt_log else err
        if _is_hf_auth_or_not_found_error(check_text) or _is_host_ram_oom_error(check_text):
            break

        if attempt_num >= max_vllm_attempts:
            _log(
                f"vLLM reached hard cap of {max_vllm_attempts} cold-boot attempts; "
                "aborting further retries."
            )
            break

        if dtype_arg == "half" and (not retried_dtype_fallback) and _is_vllm_dtype_conflict(
            check_text, "half"
        ):
            retried_dtype_fallback = True
            dtype_arg = "auto"
            _log("vLLM reported float16 incompatibility; retrying with --dtype auto...")
            continue

        if (
            is_turing_or_older
            and dtype_arg == "auto"
            and (not retried_float32_fallback)
            and "bfloat16 is only supported on gpus" in check_text.lower()
        ):
            retried_float32_fallback = True
            dtype_arg = "float32"
            _log("vLLM reported bfloat16 incompatibility on Turing/T4; retrying with --dtype float32...")
            continue

        if (
            use_speculative
            and (not retried_without_speculative)
            and (_is_vllm_speculative_error(check_text) or _is_vllm_cli_validation_error(check_text))
        ):
            retried_without_speculative = True
            use_speculative = False
            _log("vLLM rejected native MTP --speculative-config; retrying without speculative decoding...")
            continue

        if (
            kv_cache_dtype_arg
            and (not retried_kv_dtype_fallback)
            and _is_vllm_kv_dtype_error(check_text)
        ):
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("vLLM rejected --kv-cache-dtype fp8; retrying with default KV cache dtype...")
            continue

        if (
            use_kv_offloading
            and (not retried_without_kv_offloading)
            and _is_vllm_kv_offloading_error(check_text)
        ):
            retried_without_kv_offloading = True
            use_kv_offloading = False
            _log("vLLM rejected --kv-offloading-size; retrying without CPU KV offloading...")
            continue

        if (
            use_no_async_scheduling
            and (not retried_without_no_async_sched)
            and (
                "no-async-scheduling" in check_text.lower()
                or "async-scheduling" in check_text.lower()
                or "async_scheduling" in check_text.lower()
            )
        ):
            retried_without_no_async_sched = True
            use_no_async_scheduling = False
            _log("vLLM rejected --no-async-scheduling; retrying with default scheduling...")
            continue

        if (
            use_max_num_batched_tokens
            and (not retried_without_max_batched_tokens)
            and (
                "max-num-batched-tokens" in check_text.lower()
                or "max_num_batched_tokens" in check_text.lower()
            )
        ):
            retried_without_max_batched_tokens = True
            use_max_num_batched_tokens = False
            _log("vLLM rejected --max-num-batched-tokens; retrying with default batch token budget...")
            continue

        if (
            use_structured_outputs_cfg
            and _is_vllm_structured_outputs_error(check_text)
        ):
            if so_disable_any_whitespace and not retried_minimal_structured_outputs_cfg:
                retried_minimal_structured_outputs_cfg = True
                so_disable_any_whitespace = False
                _log(
                    f"vLLM rejected --structured-outputs-config sub-option; "
                    f"retrying with minimal {{\"backend\":\"{so_backend}\"}}..."
                )
                continue
            if not retried_without_structured_outputs_cfg:
                retried_without_structured_outputs_cfg = True
                use_structured_outputs_cfg = False
                _log("vLLM rejected --structured-outputs-config; retrying with default structured outputs...")
                continue

        if (
            use_chat_template_kwargs
            and (not retried_without_chat_template_kwargs)
            and _is_vllm_chat_template_kwargs_error(check_text)
        ):
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("vLLM rejected --default-chat-template-kwargs; retrying without chat template kwargs...")
            continue

        if (
            reasoning_parser_arg
            and (not retried_without_reasoning_parser)
            and (
                "reasoning-parser" in check_text.lower()
                or "reasoning_parser" in check_text.lower()
            )
        ):
            retried_without_reasoning_parser = True
            reasoning_parser_arg = None
            _log("vLLM rejected --reasoning-parser; retrying without reasoning parser...")
            continue

        if (
            use_fast_compile_cfg
            and (not retried_without_compile_cfg)
            and (
                "compilation-config" in check_text.lower()
                or "compilation_config" in check_text.lower()
                or "compilationconfig" in check_text.lower()
                or "cudagraph_capture_sizes" in check_text.lower()
            )
        ):
            retried_without_compile_cfg = True
            use_fast_compile_cfg = False
            _log("vLLM rejected --compilation-config; retrying with default compilation settings...")
            continue

        if (
            passed_optional_flags
            and (not retried_without_optional_flags)
            and _is_vllm_cli_validation_error(check_text)
        ):
            retried_without_optional_flags = True
            use_optional_flags = False
            _log(
                "vLLM reported CLI/flag validation error; retrying without optional tuning flags..."
            )
            continue

        if _is_vllm_oom_or_ctx_error(check_text):
            if _is_vllm_ctx_limit_error(check_text) and ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying vLLM with reduced --max-model-len {next_ctx} "
                    f"(after {try_ctx} exceeded model context limit)..."
                )
                ctx_idx += 1
                continue
            # Cap OOM retries to 3 smart steps so a model whose weights exceed VRAM
            # fails fast with an actionable suggestion instead of looping for 15+ minutes.
            oom_retries += 1
            if oom_retries > 3:
                _log(
                    f"Model {hf_repo} still exceeds available GPU VRAM ({vram_gb:.1f} GB) after "
                    "3 OOM adjustments; pick an FP8/AWQ/NVFP4 quantized checkpoint or a GGUF model."
                )
                break
            if (not stepped_down_gpu_mem_util) and gpu_mem_util >= 0.92:
                stepped_down_gpu_mem_util = True
                gpu_mem_util = 0.88
                if use_speculative and not retried_without_speculative:
                    retried_without_speculative = True
                    use_speculative = False
                _log(
                    f"Retrying vLLM with lower --gpu-memory-utilization 0.88 "
                    f"(after {try_ctx} hit VRAM limit during activation/CUDA graph allocation)..."
                )
                continue
            if (not bumped_gpu_mem_util) and gpu_mem_util < 0.92:
                bumped_gpu_mem_util = True
                gpu_mem_util = 0.92
                if use_speculative and not retried_without_speculative:
                    retried_without_speculative = True
                    use_speculative = False
                _log(
                    f"Retrying vLLM with higher --gpu-memory-utilization 0.92 "
                    f"(after {try_ctx} hit VRAM limit)..."
                )
                continue
            if use_max_num_seqs and target_seqs > 2:
                target_seqs = 2
                if ctx_idx + 1 < len(ctx_candidates) and try_ctx > 16384:
                    while ctx_idx + 1 < len(ctx_candidates) and ctx_candidates[ctx_idx] > 16384:
                        ctx_idx += 1
                _log(
                    f"Retrying vLLM with reduced --max-num-seqs {target_seqs}, "
                    f"--max-model-len {ctx_candidates[ctx_idx]} (after VRAM OOM)..."
                )
                continue
            if ctx_idx + 1 < len(ctx_candidates):
                while ctx_idx + 1 < len(ctx_candidates) and ctx_candidates[ctx_idx] > 8192:
                    ctx_idx += 1
                if ctx_candidates[ctx_idx] == try_ctx and ctx_idx + 1 < len(ctx_candidates):
                    ctx_idx += 1
                if use_max_num_seqs and target_seqs > 1:
                    target_seqs = 1
                _log(
                    f"Retrying vLLM with --max-num-seqs {target_seqs}, "
                    f"--max-model-len {ctx_candidates[ctx_idx]} (final VRAM OOM step)..."
                )
                continue
            break

        # Safety net for opaque crashes (e.g., bare AssertionError on Gemma 4 FP8 KV
        # or unsupported KV offload / MTP / compilation-config / optional flags) before failing launch.
        # Cap opaque crash retries to at most 3 cold-boot attempts so a broken checkpoint
        # fails fast instead of cold-booting vLLM 10+ times.
        if opaque_crash_retries >= 3:
            _log(
                f"vLLM failed {opaque_crash_retries} opaque crash recovery attempts; "
                "aborting further cold-boot retries."
            )
            break
        opaque_crash_retries += 1
        if use_kv_offloading and not retried_without_kv_offloading:
            retried_without_kv_offloading = True
            use_kv_offloading = False
            _log("vLLM failed with --kv-offloading-size enabled; retrying without CPU KV offloading...")
            continue
        if use_no_async_scheduling and not retried_without_no_async_sched:
            retried_without_no_async_sched = True
            use_no_async_scheduling = False
            _log("vLLM failed with --no-async-scheduling enabled; retrying with default scheduling...")
            continue
        if use_fast_compile_cfg and not retried_without_compile_cfg:
            retried_without_compile_cfg = True
            use_fast_compile_cfg = False
            _log("vLLM failed with --compilation-config enabled; retrying with default compilation settings...")
            continue
        if use_speculative and not retried_without_speculative:
            retried_without_speculative = True
            use_speculative = False
            _log("vLLM failed with MTP speculative decoding enabled; retrying without speculative decoding...")
            continue
        if kv_cache_dtype_arg and not retried_kv_dtype_fallback:
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("vLLM failed with --kv-cache-dtype fp8 enabled; retrying with default KV cache dtype...")
            continue
        if passed_optional_flags and not retried_without_optional_flags:
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("vLLM failed with optional tuning flags enabled; retrying without optional flags...")
            continue
        if use_chat_template_kwargs and not retried_without_chat_template_kwargs:
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("vLLM failed with --default-chat-template-kwargs enabled; retrying without it...")
            continue
        if reasoning_parser_arg and not retried_without_reasoning_parser:
            retried_without_reasoning_parser = True
            reasoning_parser_arg = None
            _log("vLLM failed with --reasoning-parser enabled; retrying without it...")
            continue
        if (
            use_structured_outputs_cfg
            and so_disable_any_whitespace
            and not retried_minimal_structured_outputs_cfg
        ):
            retried_minimal_structured_outputs_cfg = True
            so_disable_any_whitespace = False
            _log(
                f"vLLM failed with full --structured-outputs-config; "
                f"retrying with minimal {{\"backend\":\"{so_backend}\"}}..."
            )
            continue
        if use_structured_outputs_cfg and not retried_without_structured_outputs_cfg:
            retried_without_structured_outputs_cfg = True
            use_structured_outputs_cfg = False
            _log("vLLM failed with --structured-outputs-config enabled; retrying without it...")
            continue
        if use_max_num_batched_tokens and not retried_without_max_batched_tokens:
            retried_without_max_batched_tokens = True
            use_max_num_batched_tokens = False
            _log("vLLM failed with --max-num-batched-tokens enabled; retrying with default batch token budget...")
            continue

        break

    raise RuntimeError(f"vLLM failed to become ready: {last_err}")


def _probe_sglang_flags(py_bin, allow_guidance=True):
    target_flags = {
        "enable_hierarchical_cache": "--enable-hierarchical-cache",
        "kv_cache_dtype": "--kv-cache-dtype",
        "chunked_prefill_size": "--chunked-prefill-size",
        "grammar_backend": "--grammar-backend",
        "attention_backend": "--attention-backend",
        "cuda_graph_max_bs": "--cuda-graph-max-bs",
        "disable_cuda_graph": "--disable-cuda-graph",
        "max_running_requests": "--max-running-requests",
        "mem_fraction_static": "--mem-fraction-static",
        "context_length": "--context-length",
        "speculative_algorithm": "--speculative-algorithm",
        "disable_radix_cache": "--disable-radix-cache",
        "chat_template_kwargs": "--chat-template-kwargs",
        "reasoning_parser": "--reasoning-parser",
        "served_model_name": "--served-model-name",
        "dtype": "--dtype",
        "api_key": "--api-key",
    }
    venv_dir = os.path.dirname(os.path.dirname(os.path.abspath(py_bin)))
    dist_infos = sorted(
        glob.glob(os.path.join(venv_dir, "lib", "python*", "site-packages", "sglang-*.dist-info"))
    )
    if dist_infos:
        cache_marker = dist_infos[0]
    else:
        sgl_entry = os.path.join(os.path.dirname(os.path.abspath(py_bin)), "sglang")
        pyvenv_cfg = os.path.join(venv_dir, "pyvenv.cfg")
        cache_marker = (
            sgl_entry
            if os.path.isfile(sgl_entry)
            else (pyvenv_cfg if os.path.isfile(pyvenv_cfg) else py_bin)
        )
    cache_tag = f"sglang_flags_v1_{int(bool(allow_guidance))}"
    cached_sgl = _probe_cache_get(cache_tag, cache_marker)
    if (
        isinstance(cached_sgl, dict)
        and not cached_sgl.get("help_timed_out")
        and all(k in cached_sgl for k in target_flags)
        and "grammar_backend_value" in cached_sgl
    ):
        return cached_sgl

    result = {key: False for key in target_flags}
    result["grammar_backend_value"] = None
    result["help_timed_out"] = False

    help_text = ""
    res = _run_cmd([py_bin, "-m", "sglang.launch_server", "--help"], timeout=45)
    if res is not None:
        help_text = (res.stdout or "") + "\n" + (res.stderr or "")

    for key, flag in target_flags.items():
        result[key] = _help_has_flag(help_text, flag)

    if not help_text.strip():
        result["help_timed_out"] = True
        for core_key in (
            "context_length",
            "mem_fraction_static",
            "max_running_requests",
            "served_model_name",
            "dtype",
            "api_key",
        ):
            result[core_key] = True

    if result["grammar_backend"]:
        if allow_guidance:
            llg_probe = _run_cmd([py_bin, "-c", "import llguidance"], timeout=15)
            if llg_probe is not None and llg_probe.returncode == 0 and (
                not help_text or "llguidance" in help_text
            ):
                result["grammar_backend_value"] = "llguidance"
        if result["grammar_backend_value"] is None:
            xg_probe = _run_cmd([py_bin, "-c", "import xgrammar"], timeout=15)
            if xg_probe is not None and xg_probe.returncode == 0 and (
                not help_text or "xgrammar" in help_text
            ):
                result["grammar_backend_value"] = "xgrammar"

    if not result.get("help_timed_out"):
        _probe_cache_put(cache_tag, cache_marker, result)
    return result


def _launch_sglang(hw):
    if not hw.get("gpu_name"):
        raise RuntimeError(
            "SGLang GPU engine requires an NVIDIA GPU, but none was detected on this Colab VM."
        )

    port = int(_SPEC["remote_port"])
    requested_ctx_size = int(_SPEC["ctx_size"])
    ctx_size = requested_ctx_size
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]
    hf_repo = _SPEC["hf_repo"]
    fallback_note = None

    venv_dir = os.path.join(VENVS_ROOT, "sglang")
    uv_bin, py_bin = _ensure_isolated_venv(venv_dir)
    sglang_installed = False
    chk_sgl = _run_cmd(
        [
            py_bin,
            "-c",
            "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec('sglang.launch_server') else 1)",
        ],
        timeout=20,
    )
    if chk_sgl is not None and chk_sgl.returncode == 0:
        sglang_installed = True
    else:
        last_install_err = ""
        for idx, pkg in enumerate(("sglang[all]", "sglang")):
            try:
                _install_venv_package(uv_bin, py_bin, pkg, timeout=600)
                chk = _run_cmd(
                    [
                        py_bin,
                        "-c",
                        "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec('sglang.launch_server') else 1)",
                    ],
                    timeout=20,
                )
                if chk is not None and chk.returncode == 0:
                    sglang_installed = True
                    if idx > 0:
                        fallback_note = _append_note(
                            fallback_note,
                            "Installed base sglang package after sglang[all] failed",
                        )
                    break
                last_install_err = f"{pkg} installed without sglang.launch_server module"
            except Exception as exc:
                last_install_err = _redact(str(exc))
                _log(f"SGLang package {pkg} install failed ({last_install_err}); trying fallback...")

        if not sglang_installed:
            short_err = _redact(last_install_err)[:240]
            _log(f"SGLang installation failed ({short_err}); falling back cleanly to vLLM GPU...")
            _SPEC["engine"] = "vllm"
            pid, vllm_note = _launch_vllm(hw)
            return pid, _append_note(
                f"SGLang installation failed ({short_err}); fell back to vLLM GPU",
                vllm_note,
            )

    if not shutil.which("ninja") and not os.path.isfile(os.path.join(venv_dir, "bin", "ninja")):
        try:
            _install_venv_package(uv_bin, py_bin, "ninja", timeout=120)
        except Exception as exc:
            _log(f"Optional ninja install for SGLang FlashInfer skipped ({_redact(str(exc))})")

    model_cfg = _probe_hf_model_config(hf_repo, _SPEC.get("hf_token"))
    _log(
        f"Probed HF model config for {hf_repo}: model_type={model_cfg.get('model_type')}, "
        f"native_max_len={model_cfg.get('native_max_len')}, dtype={model_cfg.get('torch_dtype')}, "
        f"quant={model_cfg.get('quant_method')}, "
        f"mtp_layers={model_cfg.get('num_nextn_predict_layers')}, "
        f"enable_thinking={model_cfg.get('supports_enable_thinking')}, "
        f"fast_tokenizer={model_cfg.get('has_fast_tokenizer')}"
    )
    native_max_len = model_cfg.get("native_max_len")
    if isinstance(native_max_len, int) and native_max_len < ctx_size:
        clamped_ctx = max(512, native_max_len)
        if clamped_ctx < ctx_size:
            _log(
                f"Clamping context_length from {ctx_size} to {clamped_ctx} "
                f"(model native_max_len={native_max_len})"
            )
            ctx_size = clamped_ctx
            _SPEC["ctx_size"] = ctx_size
            fallback_note = _append_note(
                fallback_note,
                f"Clamped context_length from {requested_ctx_size} to {ctx_size} (model native_max_len={native_max_len})",
            )

    sglang_flags = _probe_sglang_flags(
        py_bin, allow_guidance=bool(model_cfg.get("has_fast_tokenizer"))
    )
    _log(
        f"Probed SGLang CLI flags: hicache={sglang_flags['enable_hierarchical_cache']}, "
        f"kv_cache_dtype={sglang_flags['kv_cache_dtype']}, "
        f"chunked_prefill_size={sglang_flags['chunked_prefill_size']}, "
        f"grammar_backend={sglang_flags['grammar_backend']} "
        f"(value={sglang_flags['grammar_backend_value']}), "
        f"max_running_requests={sglang_flags['max_running_requests']}, "
        f"mem_fraction_static={sglang_flags['mem_fraction_static']}, "
        f"context_length={sglang_flags['context_length']}, "
        f"speculative_algorithm={sglang_flags['speculative_algorithm']}, "
        f"chat_template_kwargs={sglang_flags['chat_template_kwargs']}, "
        f"reasoning_parser={sglang_flags['reasoning_parser']}"
    )

    env = os.environ.copy()
    venv_bin_dir = os.path.join(venv_dir, "bin")
    path_parts = [venv_bin_dir]
    if os.path.isdir("/usr/local/cuda/bin"):
        path_parts.append("/usr/local/cuda/bin")
        env.setdefault("CUDA_HOME", "/usr/local/cuda")
    if env.get("PATH"):
        path_parts.append(env["PATH"])
    env["PATH"] = ":".join(path_parts)
    env["HF_XET_HIGH_PERFORMANCE"] = "1"
    env["HF_HOME"] = HF_HOME_DIR
    env["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    if _SPEC.get("hf_token"):
        env["HF_TOKEN"] = _SPEC["hf_token"]
        env["HUGGING_FACE_HUB_TOKEN"] = _SPEC["hf_token"]
    else:
        env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    gpu_upper = (hw.get("gpu_name") or "").upper()
    cc = hw.get("compute_cap")
    vram_gb = float(hw.get("vram_gb") or 0.0)
    ram_gb = float(hw.get("ram_gb") or 0.0)
    is_turing_or_older = (cc is not None and cc < 8.0) or ("T4" in gpu_upper)
    is_fp8_kv_gpu = (cc is not None and cc >= 8.9) or (
        cc is None
        and any(k in gpu_upper for k in ("NVIDIA L4", "H100", "H200", "RTX PRO 6000", "BLACKWELL"))
    )
    model_type = model_cfg.get("model_type") or ""
    dtype_arg = None
    if is_turing_or_older:
        if model_type in _FLOAT16_INCOMPATIBLE_MODEL_TYPES:
            dtype_arg = "auto"
            fallback_note = _append_note(
                fallback_note,
                f"Used --dtype auto on Turing/T4 for float16-incompatible model_type={model_type}",
            )
        else:
            dtype_arg = "half"

    # Tiered --mem-fraction-static by GPU VRAM:
    # T4 (16GB): 0.82, L4 (24GB): 0.86, A100-40G: 0.88, 80-96GB (A100-80G/H100/G4): 0.91.
    if vram_gb >= 64.0:
        mem_fraction_static = 0.91
    elif vram_gb >= 38.0:
        mem_fraction_static = 0.88
    elif vram_gb >= 20.0:
        mem_fraction_static = 0.86
    else:
        mem_fraction_static = 0.82
    mem_fraction_str = f"{mem_fraction_static:.2f}"
    # Lower chunked prefill size to 2048 on T4/L4 (<=24GB) so concurrent prefills
    # don't starve active streaming decoders.
    chunked_prefill_size = 8192 if vram_gb >= 38.0 else 2048

    if vram_gb >= 64.0:
        slot_cap = 16
    elif vram_gb >= 38.0:
        slot_cap = 12
    elif vram_gb >= 20.0:
        slot_cap = 8
    else:
        slot_cap = 4
    requested_slots = int(_SPEC.get("parallel_slots") or 2)
    target_reqs = max(1, min(max(requested_slots, 4 if vram_gb >= 20.0 else 2), slot_cap))
    initial_target_reqs = target_reqs

    mt_low = (model_cfg.get("model_type") or "").lower()
    head_dim = model_cfg.get("head_dim")
    fp8_kv_unsafe_gpu = (
        is_turing_or_older
        or "qwen3_5" in mt_low
        or "qwen3.5" in mt_low
        or bool(model_cfg.get("has_hybrid_linear_attn"))
        or (isinstance(head_dim, int) and head_dim > 256)
    )
    kv_cache_dtype_arg = (
        "fp8_e4m3"
        if (is_fp8_kv_gpu and sglang_flags.get("kv_cache_dtype") and not fp8_kv_unsafe_gpu)
        else None
    )
    # Block SGLang HiCache on <20 GB VRAM GPUs (e.g. T4 16GB) where host-DRAM
    # hierarchical KV eviction causes VRAM/PCIe thrash and OOMs.
    use_hicache = bool(
        ram_gb >= 32.0
        and vram_gb >= 20.0
        and sglang_flags.get("enable_hierarchical_cache")
    )
    gb_val = sglang_flags.get("grammar_backend_value")
    use_grammar_backend = bool(sglang_flags.get("grammar_backend") and gb_val)
    use_chat_template_kwargs = bool(
        model_cfg.get("supports_enable_thinking")
        and sglang_flags.get("chat_template_kwargs")
    )
    reasoning_parser_arg = (
        _select_reasoning_parser(model_cfg, hf_repo, "sglang")
        if sglang_flags.get("reasoning_parser")
        else None
    )
    attention_backend_arg = None
    disable_cuda_graph = False

    ctx_candidates = _build_ctx_candidates(ctx_size)
    last_err = ""
    attempt_num = 0
    max_sglang_attempts = 5
    oom_retries = 0
    opaque_crash_retries = 0
    use_optional_flags = True
    retried_without_optional_flags = False
    retried_without_grammar_backend = False
    retried_without_chat_template_kwargs = False
    retried_without_reasoning_parser = False
    retried_dtype_fallback = False
    retried_float32_fallback = False
    retried_kv_dtype_fallback = False
    retried_without_hicache = False
    retried_triton_backend = False
    retried_without_cuda_graph = False

    _prefetch_hf_snapshot(hf_repo, _SPEC.get("hf_token"), py_bin=py_bin, is_tpu=False, env=env)
    _stop_prior_listener(port)
    _write_key_atomic(api_key)
    sglang_launcher = _write_sglang_auth_launcher()
    env["SGLANG_API_KEY"] = api_key
    env["AI_PERSONAS_SGLANG_KEY_FILE"] = KEY_FILE
    env["AI_PERSONAS_SGLANG_PASS_API_KEY_ARG"] = "1" if sglang_flags.get("api_key") else "0"
    ctx_idx = 0
    while ctx_idx < len(ctx_candidates):
        try_ctx = ctx_candidates[ctx_idx]
        if attempt_num > 0:
            _stop_prior_listener(port)

        cmd = [
            py_bin,
            "-u",
            sglang_launcher,
            "sglang.launch_server",
            "--model-path",
            hf_repo,
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
        ]
        if sglang_flags.get("served_model_name"):
            cmd.extend(["--served-model-name", model_id])
        if sglang_flags.get("context_length"):
            cmd.extend(["--context-length", str(try_ctx)])
        if sglang_flags.get("mem_fraction_static"):
            cmd.extend(["--mem-fraction-static", mem_fraction_str])
        if dtype_arg and sglang_flags.get("dtype"):
            cmd.extend(["--dtype", dtype_arg])

        use_max_reqs = bool(sglang_flags.get("max_running_requests"))
        if use_max_reqs:
            cmd.extend(["--max-running-requests", str(target_reqs)])
        active_max_reqs = target_reqs if use_max_reqs else "default"

        # RadixAttention prefix caching is ON by default in SGLang (never pass --disable-radix-cache).
        if use_hicache:
            cmd.append("--enable-hierarchical-cache")
        if kv_cache_dtype_arg:
            cmd.extend(["--kv-cache-dtype", kv_cache_dtype_arg])
        if attention_backend_arg and sglang_flags.get("attention_backend"):
            cmd.extend(["--attention-backend", attention_backend_arg])
        if disable_cuda_graph and sglang_flags.get("disable_cuda_graph"):
            cmd.append("--disable-cuda-graph")
        elif sglang_flags.get("cuda_graph_max_bs"):
            # Bound CUDA graph capture batch size on all tiers (including A100/H100/G4)
            # to min(max_running_requests, 16) so startup graph capture is fast and
            # preserves KV cache VRAM.
            cmd.extend(["--cuda-graph-max-bs", str(max(1, min(target_reqs, 16)))])

        # Hoist --grammar-backend and Qwen3 --chat-template-kwargs OUTSIDE optional
        # tuning flags so an unrelated CLI retry never strips grammar or thinking-off.
        if use_grammar_backend and gb_val:
            cmd.extend(["--grammar-backend", gb_val])
        if use_chat_template_kwargs:
            cmd.extend(
                [
                    "--chat-template-kwargs",
                    json.dumps({"enable_thinking": False}, separators=(",", ":")),
                ]
            )
        if reasoning_parser_arg:
            cmd.extend(["--reasoning-parser", reasoning_parser_arg])

        passed_optional_flags = False
        if use_optional_flags:
            if sglang_flags.get("chunked_prefill_size"):
                cmd.extend(["--chunked-prefill-size", str(chunked_prefill_size)])
                passed_optional_flags = True

        _log(
            f"Starting SGLang server for {hf_repo} on 127.0.0.1:{port} "
            f"(context_length={try_ctx}, max_running_requests={active_max_reqs}, "
            f"radix_cache=True, hicache={use_hicache}, "
            f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
            f"chunked_prefill_size={chunked_prefill_size if (use_optional_flags and sglang_flags.get('chunked_prefill_size')) else 'default'}, "
            f"mem_fraction_static={mem_fraction_str}, "
            f"reasoning_parser={reasoning_parser_arg or 'none'}, "
            f"dtype={dtype_arg or 'default'}, "
            f"optional_flags={passed_optional_flags})..."
        )
        append_log = attempt_num > 0
        log_offset = _log_file_size() if append_log else 0
        proc = _spawn_detached(
            cmd,
            env=env,
            append_log=append_log,
            banner=(
                f"SGLang attempt {attempt_num + 1} (ctx={try_ctx}, max_running_requests={active_max_reqs}, "
                f"hicache={use_hicache}, kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
                f"mem_fraction_static={mem_fraction_str}, dtype={dtype_arg or 'default'}, "
                f"optional_flags={passed_optional_flags})"
                if append_log
                else None
            ),
        )
        attempt_num += 1
        ok, err = _wait_for_ready(
            proc,
            port=port,
            api_key=api_key,
            model_id=model_id,
            timeout_secs=360,
            health_path="/health",
            require_model_match=bool(sglang_flags.get("served_model_name")),
            label="sglang",
            log_offset=log_offset,
            max_log_lines=150,
        )
        if ok:
            if not sglang_flags.get("served_model_name"):
                m_status, m_data = _http_get_json(port, "/v1/models", api_key=api_key, timeout=6.0)
                if m_status == 200 and isinstance(m_data, dict):
                    m_arr = m_data.get("data")
                    if isinstance(m_arr, list) and m_arr:
                        served_ids = [
                            str(item.get("id")).strip()
                            for item in m_arr
                            if isinstance(item, dict)
                            and isinstance(item.get("id"), str)
                            and item.get("id").strip()
                        ]
                        if served_ids and model_id not in served_ids:
                            _SPEC["model_id"] = served_ids[0]
            _SPEC["ctx_size"] = try_ctx
            if use_max_reqs:
                _SPEC["parallel_slots"] = target_reqs
            _SPEC["kv_unified"] = True
            _SPEC["cont_batching"] = True
            _SPEC["prefix_caching"] = True
            _SPEC["kv_cache_dtype"] = kv_cache_dtype_arg or "auto"
            if is_turing_or_older and dtype_arg == "half":
                fallback_note = _append_note(
                    fallback_note, "Added --dtype half for Turing/T4 (sm_75) compatibility"
                )
            if retried_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried SGLang with --dtype auto after --dtype half was rejected by model",
                )
            if retried_float32_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried SGLang with --dtype float32 after bfloat16 was rejected on Turing/T4",
                )
            if retried_kv_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Fell back to default KV cache dtype after --kv-cache-dtype fp8_e4m3 was rejected",
                )
            if retried_without_hicache:
                fallback_note = _append_note(
                    fallback_note,
                    "Disabled SGLang HiCache (--enable-hierarchical-cache) after startup error",
                )
            if retried_without_optional_flags:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried SGLang without optional tuning flags after CLI validation error",
                )
            if use_max_reqs and target_reqs < initial_target_reqs:
                fallback_note = _append_note(
                    fallback_note,
                    f"Reduced SGLang --max-running-requests from {initial_target_reqs} to {target_reqs} to fit GPU VRAM",
                )
            if try_ctx < ctx_size:
                fallback_note = _append_note(
                    fallback_note,
                    f"Started SGLang with reduced context_length={try_ctx} to fit GPU VRAM",
                )
            _log(
                f"SGLang ready (pid={proc.pid}, context_length={try_ctx}, "
                f"max_running_requests={active_max_reqs}, "
                f"kv_unified=True, cont_batching=True, prefix_caching=True, "
                f"hicache={use_hicache}, kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
                f"reasoning_parser={reasoning_parser_arg or 'none'}, "
                f"mem_fraction_static={mem_fraction_str}, dtype={dtype_arg or 'default'})"
            )
            return proc.pid, fallback_note

        last_err = err
        _terminate_pid(proc.pid)
        err_low = err.lower()
        if "rejected bearer api key" in err_low:
            raise RuntimeError(f"SGLang failed due to bearer API key rejection: {last_err}")
        if "timed out waiting" in err_low:
            _log("SGLang startup timed out; skipping retry and vLLM fallback.")
            raise RuntimeError(f"SGLang startup timed out: {last_err}")

        attempt_log = _read_log_since(log_offset)
        check_text = f"{err}\n{attempt_log}" if attempt_log else err
        if _is_hf_auth_or_not_found_error(check_text):
            raise RuntimeError(f"SGLang failed due to Hugging Face repository access error: {last_err}")
        if _is_host_ram_oom_error(check_text):
            raise RuntimeError(f"SGLang failed due to host RAM OOM: {last_err}")

        if attempt_num >= max_sglang_attempts:
            _log(
                f"SGLang reached hard cap of {max_sglang_attempts} cold-boot attempts; "
                "aborting further retries."
            )
            break

        if (
            (not retried_triton_backend)
            and sglang_flags.get("attention_backend")
            and _is_flashinfer_or_ninja_error(check_text)
        ):
            retried_triton_backend = True
            attention_backend_arg = "triton"
            _log("SGLang FlashInfer/ninja JIT failed; retrying with --attention-backend triton...")
            continue

        if dtype_arg == "half" and (not retried_dtype_fallback) and _is_vllm_dtype_conflict(
            check_text, "half"
        ):
            retried_dtype_fallback = True
            dtype_arg = "auto"
            _log("SGLang reported float16 incompatibility; retrying with --dtype auto...")
            continue

        if (
            is_turing_or_older
            and dtype_arg == "auto"
            and (not retried_float32_fallback)
            and "bfloat16 is only supported on gpus" in check_text.lower()
        ):
            retried_float32_fallback = True
            dtype_arg = "float32"
            _log("SGLang reported bfloat16 incompatibility on Turing/T4; retrying with --dtype float32...")
            continue

        if (
            kv_cache_dtype_arg
            and (not retried_kv_dtype_fallback)
            and _is_vllm_kv_dtype_error(check_text)
        ):
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("SGLang rejected --kv-cache-dtype fp8_e4m3; retrying with default KV cache dtype...")
            continue

        if (
            use_hicache
            and (not retried_without_hicache)
            and _is_sglang_hicache_error(check_text)
        ):
            retried_without_hicache = True
            use_hicache = False
            _log("SGLang rejected --enable-hierarchical-cache; retrying without HiCache...")
            continue

        if (
            use_grammar_backend
            and (not retried_without_grammar_backend)
            and (
                "grammar-backend" in check_text.lower()
                or "grammar_backend" in check_text.lower()
                or _is_vllm_structured_outputs_error(check_text)
            )
        ):
            retried_without_grammar_backend = True
            use_grammar_backend = False
            _log("SGLang rejected --grammar-backend; retrying with default grammar backend...")
            continue

        if (
            use_chat_template_kwargs
            and (not retried_without_chat_template_kwargs)
            and (
                "chat-template-kwargs" in check_text.lower()
                or "chat_template_kwargs" in check_text.lower()
                or _is_vllm_chat_template_kwargs_error(check_text)
            )
        ):
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("SGLang rejected --chat-template-kwargs; retrying without chat template kwargs...")
            continue

        if (
            reasoning_parser_arg
            and (not retried_without_reasoning_parser)
            and (
                "reasoning-parser" in check_text.lower()
                or "reasoning_parser" in check_text.lower()
            )
        ):
            retried_without_reasoning_parser = True
            reasoning_parser_arg = None
            _log("SGLang rejected --reasoning-parser; retrying without reasoning parser...")
            continue

        if (
            passed_optional_flags
            and (not retried_without_optional_flags)
            and _is_vllm_cli_validation_error(check_text)
        ):
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("SGLang reported CLI/flag validation error; retrying without optional tuning flags...")
            continue

        if (not _is_flashinfer_or_ninja_error(check_text)) and _is_vllm_oom_or_ctx_error(check_text):
            oom_retries += 1
            if oom_retries > 3:
                _log("SGLang still hit memory limits after 3 OOM adjustments; aborting retries.")
                break
            if _is_vllm_ctx_limit_error(check_text) and ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying SGLang with reduced --context-length {next_ctx} "
                    f"(after {try_ctx} exceeded model context limit)..."
                )
                ctx_idx += 1
                continue
            if use_max_reqs and target_reqs > 4:
                next_reqs = max(4, target_reqs // 2)
                _log(
                    f"Retrying SGLang with reduced --max-running-requests {next_reqs} "
                    f"(after max_running_requests={target_reqs}, context_length={try_ctx} hit memory error)..."
                )
                target_reqs = next_reqs
                continue
            if use_max_reqs and target_reqs > 2:
                next_reqs = 2
                _log(
                    f"Retrying SGLang with reduced --max-running-requests {next_reqs} "
                    f"(after max_running_requests={target_reqs}, context_length={try_ctx} hit memory error)..."
                )
                target_reqs = next_reqs
                continue
            if use_hicache and not retried_without_hicache:
                retried_without_hicache = True
                use_hicache = False
                _log("Retrying SGLang without HiCache after memory error...")
                continue
            if ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying SGLang with reduced --context-length {next_ctx} "
                    f"(after {try_ctx} failed with memory/context error)..."
                )
                ctx_idx += 1
                continue
            if use_max_reqs and target_reqs > 1:
                _log(
                    f"Retrying SGLang with --max-running-requests 1 at context_length={try_ctx} "
                    f"(after max_running_requests={target_reqs} hit memory error)..."
                )
                target_reqs = 1
                continue
            break

        if opaque_crash_retries >= 3:
            _log(
                f"SGLang failed {opaque_crash_retries} opaque crash recovery attempts; "
                "aborting further cold-boot retries."
            )
            break
        opaque_crash_retries += 1
        if kv_cache_dtype_arg and not retried_kv_dtype_fallback:
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("SGLang failed with --kv-cache-dtype fp8_e4m3; retrying with default KV cache dtype...")
            continue
        if use_hicache and not retried_without_hicache:
            retried_without_hicache = True
            use_hicache = False
            _log("SGLang failed with HiCache enabled; retrying without HiCache...")
            continue
        if (
            (not retried_without_cuda_graph)
            and sglang_flags.get("disable_cuda_graph")
            and "cuda graph" in check_text.lower()
        ):
            retried_without_cuda_graph = True
            disable_cuda_graph = True
            _log("SGLang failed during CUDA graph capture; retrying with --disable-cuda-graph...")
            continue

        if passed_optional_flags and not retried_without_optional_flags:
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("SGLang failed with optional tuning flags enabled; retrying without optional flags...")
            continue
        if use_chat_template_kwargs and not retried_without_chat_template_kwargs:
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("SGLang failed with --chat-template-kwargs enabled; retrying without it...")
            continue
        if reasoning_parser_arg and not retried_without_reasoning_parser:
            retried_without_reasoning_parser = True
            reasoning_parser_arg = None
            _log("SGLang failed with --reasoning-parser enabled; retrying without it...")
            continue
        if use_grammar_backend and not retried_without_grammar_backend:
            retried_without_grammar_backend = True
            use_grammar_backend = False
            _log("SGLang failed with --grammar-backend enabled; retrying without it...")
            continue

        break

    short_err = " ".join(_redact(last_err).split())[:220]
    _log(f"SGLang failed to start ({short_err}); falling back cleanly to vLLM GPU...")
    _SPEC["engine"] = "vllm"
    pid, vllm_note = _launch_vllm(hw)
    return pid, _append_note(
        f"SGLang failed to start ({short_err}); fell back to vLLM GPU",
        vllm_note,
    )


def _launch_vllm_tpu(hw):
    if not hw.get("tpu_detected"):
        raise RuntimeError(
            "vLLM TPU engine requires a Google Cloud TPU, but no TPU hardware was detected on this Colab VM."
        )

    xla_cache, jax_cache = _resolve_tpu_cache_dirs()

    port = int(_SPEC["remote_port"])
    requested_ctx_size = int(_SPEC["ctx_size"])
    ctx_size = requested_ctx_size
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]
    hf_repo = _SPEC["hf_repo"]
    accel = str(_SPEC.get("accelerator") or "").upper()
    fallback_note = None

    model_cfg = _probe_hf_model_config(hf_repo, _SPEC.get("hf_token"))
    _log(
        f"Probed HF model config for {hf_repo}: model_type={model_cfg.get('model_type')}, "
        f"native_max_len={model_cfg.get('native_max_len')}, dtype={model_cfg.get('torch_dtype')}, "
        f"quant={model_cfg.get('quant_method')}, "
        f"mtp_layers={model_cfg.get('num_nextn_predict_layers')}, "
        f"enable_thinking={model_cfg.get('supports_enable_thinking')}, "
        f"fast_tokenizer={model_cfg.get('has_fast_tokenizer')}"
    )
    native_max_len = model_cfg.get("native_max_len")
    if isinstance(native_max_len, int) and native_max_len < ctx_size:
        clamped_ctx = max(512, native_max_len)
        if clamped_ctx < ctx_size:
            _log(
                f"Clamping max_model_len from {ctx_size} to {clamped_ctx} "
                f"(model native_max_len={native_max_len})"
            )
            ctx_size = clamped_ctx
            _SPEC["ctx_size"] = ctx_size
            fallback_note = _append_note(
                fallback_note,
                f"Clamped max_model_len from {requested_ctx_size} to {ctx_size} (model native_max_len={native_max_len})",
            )

    cache_base = os.path.dirname(xla_cache)
    vllm_cache = os.path.join(cache_base, "vllm_cache")
    inductor_cache = os.path.join(cache_base, "torchinductor_cache")
    os.makedirs(vllm_cache, exist_ok=True)
    os.makedirs(inductor_cache, exist_ok=True)

    env = os.environ.copy()
    env["PJRT_DEVICE"] = "TPU"
    env["VLLM_TPU_BUCKET_PADDING_GAP"] = "256"
    env["MALLOC_ARENA_MAX"] = "2"
    env["VLLM_XLA_CACHE_PATH"] = xla_cache
    env["JAX_COMPILATION_CACHE_DIR"] = jax_cache
    env["VLLM_CACHE_ROOT"] = vllm_cache
    env["TORCHINDUCTOR_CACHE_DIR"] = inductor_cache
    env["JAX_PERSISTENT_CACHE_MIN_COMPILE_TIME_SECS"] = "0"
    env["JAX_PERSISTENT_CACHE_MIN_ENTRY_SIZE_BYTES"] = "-1"
    env["VLLM_API_KEY"] = api_key
    env["HF_XET_HIGH_PERFORMANCE"] = "1"
    env["HF_HOME"] = HF_HOME_DIR
    env["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    if _SPEC.get("hf_token"):
        env["HF_TOKEN"] = _SPEC["hf_token"]
        env["HUGGING_FACE_HUB_TOKEN"] = _SPEC["hf_token"]
    else:
        env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    # Overlap Hugging Face weight prefetch (using preinstalled system huggingface_hub + hf_xet)
    # with venv creation & package installation so 8-15 GB model weights finish downloading
    # during the ~25s uv install instead of adding serial latency afterward.
    prefetch_env = env.copy()
    prefetch_error = []

    def _run_bg_prefetch():
        try:
            _prefetch_hf_snapshot(
                hf_repo, _SPEC.get("hf_token"), py_bin=sys.executable, is_tpu=True, env=prefetch_env
            )
        except Exception as exc:
            prefetch_error.append(exc)

    prefetch_thread = threading.Thread(target=_run_bg_prefetch, daemon=True)
    prefetch_thread.start()

    try:
        venv_dir = os.path.join(VENVS_ROOT, "vllm-tpu")
        uv_bin, py_bin = _ensure_isolated_venv(
            venv_dir, require_py312=True, system_site_packages=False
        )
        vllm_bin = os.path.join(venv_dir, "bin", "vllm")
        installed_pkg = None

        if not os.path.isfile(vllm_bin):
            # Prefer vllm-torchtpu on both TPU v6e-1 and TPU v5e-1: installs in ~24s with CPU
            # PyTorch wheels (zero NVIDIA CUDA bloat), loads safetensors shards ~6x faster than
            # JAX vllm-tpu, and unlocks batched max_num_seqs > 1 with llguidance structured outputs.
            # Always pass the PyTorch CPU wheel index for BOTH vllm-torchtpu and vllm-tpu so uv
            # never downloads ~4 GB of unused NVIDIA CUDA 13 wheels onto a Cloud TPU VM.
            pkg_order = ["vllm-torchtpu", "vllm-tpu"]
            cpu_uv_args = [
                "--extra-index-url",
                "https://download.pytorch.org/whl/cpu",
                "--index-strategy",
                "unsafe-best-match",
            ]
            cpu_pip_args = [
                "--extra-index-url",
                "https://download.pytorch.org/whl/cpu",
            ]
            last_install_err = ""
            for idx, pkg in enumerate(pkg_order):
                if idx > 0:
                    _log(f"Recreating clean venv at {venv_dir} before trying {pkg}...")
                    shutil.rmtree(venv_dir, ignore_errors=True)
                    uv_bin, py_bin = _ensure_isolated_venv(
                        venv_dir, require_py312=True, system_site_packages=False
                    )
                try:
                    if pkg == "vllm-torchtpu":
                        _ensure_libibverbs()
                    try:
                        _install_venv_package(
                            uv_bin,
                            py_bin,
                            [pkg, "llguidance"],
                            timeout=600,
                            extra_uv_args=cpu_uv_args,
                            extra_pip_args=cpu_pip_args,
                        )
                    except Exception as _bundle_exc:
                        _log(
                            f"Combined {pkg} + llguidance install failed ({_bundle_exc}); "
                            f"installing {pkg} standalone..."
                        )
                        _install_venv_package(
                            uv_bin,
                            py_bin,
                            pkg,
                            timeout=600,
                            extra_uv_args=cpu_uv_args,
                            extra_pip_args=cpu_pip_args,
                        )
                        try:
                            _install_venv_package(uv_bin, py_bin, "llguidance", timeout=180)
                        except Exception as _lg_exc:
                            _log(f"Optional llguidance install on TPU venv skipped: {_lg_exc}")
                    if not os.path.isfile(vllm_bin):
                        raise RuntimeError(
                            f"Package {pkg} installed without providing {vllm_bin}"
                        )
                    installed_pkg = pkg
                    if idx > 0:
                        fallback_note = _append_note(
                            fallback_note,
                            f"Fell back to {pkg} after {pkg_order[0]} installation failed",
                        )
                    break
                except Exception as exc:
                    last_install_err = str(exc)
                    _log(f"TPU package {pkg} install failed ({exc}); trying fallback...")
            if not installed_pkg or not os.path.isfile(vllm_bin):
                raise RuntimeError(
                    f"Failed installing vLLM TPU backend: {last_install_err or 'vllm binary not found'}"
                )

        is_torchtpu = installed_pkg == "vllm-torchtpu"
        if not is_torchtpu:
            tp_chk = _run_cmd(
                [
                    py_bin,
                    "-c",
                    "import importlib.metadata as m; m.version('vllm-torchtpu')",
                ],
                timeout=15,
            )
            is_torchtpu = bool(tp_chk is not None and tp_chk.returncode == 0)
        if is_torchtpu:
            _ensure_libibverbs()
            env["TPU_PARALLEL_PRECOMPILE"] = "1"

        vllm_flags = _probe_vllm_flags(
            vllm_bin,
            py_bin,
            allow_guidance=bool(model_cfg.get("has_fast_tokenizer")),
            help_timeout=90,
        )
        _log(
            f"Probed vLLM TPU CLI flags: enable_prefix_caching={vllm_flags['enable_prefix_caching']}, "
            f"max_num_seqs={vllm_flags['max_num_seqs']}, "
            f"kv_cache_dtype={vllm_flags['kv_cache_dtype']}, "
            f"enable_chunked_prefill={vllm_flags['enable_chunked_prefill']}, "
            f"max_num_batched_tokens={vllm_flags['max_num_batched_tokens']}, "
            f"compilation_config={vllm_flags['compilation_config']}, "
            f"async_scheduling={vllm_flags['async_scheduling']}, "
            f"no_async_scheduling={vllm_flags['no_async_scheduling']}, "
            f"structured_outputs={vllm_flags['structured_outputs_config']} "
            f"(backend={vllm_flags['structured_outputs_backend']}), "
            f"override_gen_cfg={vllm_flags['override_generation_config']}, "
            f"chat_template_kwargs={vllm_flags['default_chat_template_kwargs']}, "
            f"vllm_torchtpu={is_torchtpu}"
        )

        # On vllm-tpu (JAX tpu-inference), batched structured outputs (max_num_seqs > 1)
        # trigger a known tpu_runner.py grammar bitmask indexing bug ("grammar rejected tokens"
        # -> Internal server error) whenever 2+ schema-constrained requests run concurrently.
        # Keep max_num_seqs = 1 on vllm-tpu for 100% reliable JSON-schema persona runs (55-90 tok/s
        # with ~80% prefix caching); allow batched max_num_seqs up to 4 (v5e-1, 16GB HBM) or
        # 8 (v6e-1, 32GB HBM) on vllm-torchtpu when --structured-outputs-config with llguidance
        # can actually be configured.
        so_backend = vllm_flags.get("structured_outputs_backend")
        can_configure_guidance = bool(
            vllm_flags.get("structured_outputs_config") and so_backend == "guidance"
        )
        tpu_slot_cap = 8 if accel == "V6E1" else 4
        req_slots = max(1, int(_SPEC.get("parallel_slots") or tpu_slot_cap))
        if is_torchtpu and can_configure_guidance:
            max_num_seqs = min(req_slots, tpu_slot_cap)
        else:
            max_num_seqs = 1
        initial_max_num_seqs = max_num_seqs
        _SPEC["parallel_slots"] = max_num_seqs

        tpu_mem_util = 0.90 if accel == "V6E1" else 0.88
        tpu_mem_util_str = f"{tpu_mem_util:.2f}"
        use_gpu_mem_util = True
        retried_without_gpu_mem_util = False

        # Quantized checkpoints (fp8, nvfp4, mxfp4, int8, compressed-tensors) need
        # --dtype auto so vLLM preserves native quantized weight loaders.
        dtype_arg = "auto" if model_cfg.get("quant_method") else "bfloat16"
        mt_low = (model_cfg.get("model_type") or "").lower()
        head_dim = model_cfg.get("head_dim")
        fp8_kv_unsafe_tpu = (
            "qwen3_5" in mt_low
            or "qwen3.5" in mt_low
            or bool(model_cfg.get("has_hybrid_linear_attn"))
            or (isinstance(head_dim, int) and head_dim > 256)
        )
        kv_cache_dtype_arg = (
            "fp8"
            if (accel == "V6E1" and vllm_flags.get("kv_cache_dtype") and not fp8_kv_unsafe_tpu)
            else None
        )

        ctx_candidates = _build_ctx_candidates(ctx_size)
        last_err = ""
        attempt_num = 0
        max_vllm_tpu_attempts = 4
        oom_retries = 0
        opaque_crash_retries = 0
        retried_dtype_fallback = False
        retried_kv_dtype_fallback = False
        use_structured_outputs_cfg = bool(
            vllm_flags.get("structured_outputs_config") and so_backend
        )
        so_disable_any_whitespace = True
        use_chat_template_kwargs = bool(
            model_cfg.get("supports_enable_thinking")
            and vllm_flags.get("default_chat_template_kwargs")
        )
        use_no_async_scheduling = bool(vllm_flags.get("no_async_scheduling"))
        retried_without_no_async_sched = False
        retried_minimal_structured_outputs_cfg = False
        retried_without_structured_outputs_cfg = False
        retried_without_chat_template_kwargs = False
        use_optional_flags = True
        retried_without_optional_flags = False
    finally:
        # Always join the background HF weight prefetch thread even if venv setup fails.
        prefetch_thread.join()

    if prefetch_error:
        raise prefetch_error[0]
    _stop_prior_listener(port)
    _release_tpu_lock(include_vfio=True)
    _write_key_atomic(api_key)
    ctx_idx = 0
    while ctx_idx < len(ctx_candidates):
        try_ctx = ctx_candidates[ctx_idx]
        if attempt_num > 0:
            _stop_prior_listener(port)
            _release_tpu_lock(include_vfio=True)

        cmd = [
            vllm_bin,
            "serve",
            hf_repo,
            "--served-model-name",
            model_id,
            "--tensor-parallel-size",
            "1",
            "--dtype",
            dtype_arg,
            "--max-model-len",
            str(try_ctx),
            "--max-num-seqs",
            str(max_num_seqs),
        ]
        if use_gpu_mem_util:
            cmd.extend(["--gpu-memory-utilization", tpu_mem_util_str])
        # Keep --enable-prefix-caching and --kv-cache-dtype OUTSIDE optional tuning
        # flags so a CLI validation retry never disables TPU prefix caching.
        # Note: vLLM V1 on TPU enables Automatic Prefix Caching by default even if
        # `vllm serve --help` timed out during cold JAX/libtpu import.
        prefix_caching_enabled = bool(vllm_flags.get("help_timed_out"))
        if vllm_flags.get("enable_prefix_caching"):
            cmd.append("--enable-prefix-caching")
            prefix_caching_enabled = True
        if kv_cache_dtype_arg:
            cmd.extend(["--kv-cache-dtype", kv_cache_dtype_arg])
        if model_cfg.get("is_multimodal"):
            if vllm_flags.get("language_model_only"):
                cmd.append("--language-model-only")
            elif vllm_flags.get("limit_mm_per_prompt"):
                cmd.extend(
                    [
                        "--limit-mm-per-prompt",
                        json.dumps({"image": 0, "video": 0}, separators=(",", ":")),
                    ]
                )

        # Keep structured-outputs and Qwen3 enable_thinking=false OUTSIDE optional
        # tuning flags so an unrelated flag retry never drops structured-output
        # grammar protection.
        if use_structured_outputs_cfg and so_backend:
            so_payload = {"backend": so_backend}
            if so_disable_any_whitespace:
                so_payload["disable_any_whitespace"] = True
            cmd.extend(
                [
                    "--structured-outputs-config",
                    json.dumps(so_payload, separators=(",", ":")),
                ]
            )
        if use_chat_template_kwargs:
            cmd.extend(
                [
                    "--default-chat-template-kwargs",
                    json.dumps({"enable_thinking": False}, separators=(",", ":")),
                ]
            )
        if use_no_async_scheduling:
            cmd.append("--no-async-scheduling")

        passed_optional_flags = False
        chunked_prefill_active = False
        if use_optional_flags:
            if vllm_flags.get("enable_chunked_prefill"):
                cmd.append("--enable-chunked-prefill")
                chunked_prefill_active = True
                passed_optional_flags = True
            if is_torchtpu and vllm_flags.get("max_num_batched_tokens"):
                cmd.extend(["--max-num-batched-tokens", "2048"])
                passed_optional_flags = True
            if is_torchtpu and vllm_flags.get("compilation_config"):
                # Compile 4 well-spaced token buckets (low-batch decode=4, decode=16,
                # medium=256, prefill=2048) instead of all power-of-2 shapes — covers
                # low-concurrency decode cleanly while keeping cold XLA compilation fast
                # with TPU_PARALLEL_PRECOMPILE=1.
                cmd.extend(
                    [
                        "--compilation-config",
                        json.dumps({"compile_sizes": [4, 16, 256, 2048]}, separators=(",", ":")),
                    ]
                )
                passed_optional_flags = True
            if try_ctx > 2048 and vllm_flags.get("override_generation_config"):
                cmd.extend(
                    [
                        "--override-generation-config",
                        json.dumps(
                            {"max_new_tokens": min(8192, max(2048, try_ctx // 2))},
                            separators=(",", ":"),
                        ),
                    ]
                )
                passed_optional_flags = True
        cmd.extend(["--host", "127.0.0.1", "--port", str(port)])

        _log(
            f"Starting vLLM TPU server for {hf_repo} on 127.0.0.1:{port} "
            f"(max_model_len={try_ctx}, max_num_seqs={max_num_seqs}, dtype={dtype_arg}, "
            f"gpu_memory_utilization={tpu_mem_util_str if use_gpu_mem_util else 'default'}, "
            f"prefix_caching={prefix_caching_enabled}, "
            f"chunked_prefill={chunked_prefill_active}, "
            f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
            f"optional_flags={passed_optional_flags}, waiting up to 900s for XLA compilation)..."
        )
        append_log = attempt_num > 0
        log_offset = _log_file_size() if append_log else 0
        proc = _spawn_detached(
            cmd,
            env=env,
            append_log=append_log,
            banner=(
                f"vLLM TPU attempt {attempt_num + 1} (ctx={try_ctx}, max_num_seqs={max_num_seqs}, "
                f"dtype={dtype_arg}, prefix_caching={prefix_caching_enabled}, "
                f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, optional_flags={passed_optional_flags})"
                if append_log
                else None
            ),
        )
        attempt_num += 1
        ok, err = _wait_for_ready(
            proc,
            port=port,
            api_key=api_key,
            model_id=model_id,
            timeout_secs=900,
            health_path="/health",
            require_model_match=True,
            label="vllm-tpu",
            log_offset=log_offset,
            max_log_lines=150,
        )
        if ok:
            _SPEC["ctx_size"] = try_ctx
            _SPEC["parallel_slots"] = max_num_seqs
            _SPEC["kv_unified"] = True
            _SPEC["cont_batching"] = max_num_seqs > 1
            _SPEC["prefix_caching"] = prefix_caching_enabled
            _SPEC["kv_cache_dtype"] = kv_cache_dtype_arg or "auto"
            if retried_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried with --dtype auto after --dtype bfloat16 dtype conflict",
                )
            if retried_kv_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Fell back to default KV cache dtype after --kv-cache-dtype fp8 was rejected on TPU",
                )
            if retried_without_optional_flags:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried without optional vLLM tuning flags after CLI validation error",
                )
            if max_num_seqs < initial_max_num_seqs:
                fallback_note = _append_note(
                    fallback_note,
                    f"Reduced vLLM TPU --max-num-seqs from {initial_max_num_seqs} to {max_num_seqs} for TPU HBM/batch stability",
                )
            if try_ctx < ctx_size:
                fallback_note = _append_note(
                    fallback_note,
                    f"Started vLLM TPU with reduced max_model_len={try_ctx} to fit TPU HBM",
                )
            _log(
                f"vLLM TPU ready (pid={proc.pid}, max_model_len={try_ctx}, "
                f"max_num_seqs={max_num_seqs}, dtype={dtype_arg}, "
                f"gpu_memory_utilization={tpu_mem_util_str if use_gpu_mem_util else 'default'}, "
                f"kv_unified=True, cont_batching={max_num_seqs > 1}, "
                f"prefix_caching={prefix_caching_enabled}, "
                f"chunked_prefill={chunked_prefill_active}, "
                f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'})"
            )
            return proc.pid, fallback_note

        last_err = err
        was_alive = proc.poll() is None
        _terminate_pid(proc.pid)
        err_low = err.lower()
        if "rejected bearer api key" in err_low:
            break
        if "timed out waiting" in err_low and was_alive:
            _log("vLLM TPU startup timed out while server process was still running; skipping retry.")
            break

        attempt_log = _read_log_since(log_offset)
        check_text = f"{err}\n{attempt_log}" if attempt_log else err
        if _is_hf_auth_or_not_found_error(check_text) or _is_host_ram_oom_error(check_text):
            break

        if attempt_num >= max_vllm_tpu_attempts:
            _log(
                f"vLLM TPU reached hard cap of {max_vllm_tpu_attempts} cold-boot attempts; "
                "aborting further retries."
            )
            break

        if dtype_arg == "bfloat16" and (not retried_dtype_fallback) and _is_vllm_dtype_conflict(
            check_text, "bfloat16"
        ):
            retried_dtype_fallback = True
            dtype_arg = "auto"
            _log("vLLM TPU reported bfloat16 dtype conflict; retrying with --dtype auto...")
            continue

        if (
            kv_cache_dtype_arg
            and (not retried_kv_dtype_fallback)
            and _is_vllm_kv_dtype_error(check_text)
        ):
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("vLLM TPU rejected --kv-cache-dtype fp8; retrying with default KV cache dtype...")
            continue

        if (
            use_no_async_scheduling
            and (not retried_without_no_async_sched)
            and (
                "no-async-scheduling" in check_text.lower()
                or "async-scheduling" in check_text.lower()
                or "async_scheduling" in check_text.lower()
            )
        ):
            retried_without_no_async_sched = True
            use_no_async_scheduling = False
            _log("vLLM TPU rejected --no-async-scheduling; retrying with default scheduling...")
            continue

        if (
            use_gpu_mem_util
            and (not retried_without_gpu_mem_util)
            and (
                "gpu-memory-utilization" in check_text.lower()
                or "gpu_memory_utilization" in check_text.lower()
            )
            and _is_vllm_cli_validation_error(check_text)
        ):
            retried_without_gpu_mem_util = True
            use_gpu_mem_util = False
            _log("vLLM TPU rejected --gpu-memory-utilization; retrying with default TPU HBM utilization...")
            continue

        if (
            use_structured_outputs_cfg
            and _is_vllm_structured_outputs_error(check_text)
        ):
            if so_disable_any_whitespace and not retried_minimal_structured_outputs_cfg:
                retried_minimal_structured_outputs_cfg = True
                so_disable_any_whitespace = False
                _log(
                    f"vLLM TPU rejected --structured-outputs-config sub-option; "
                    f"retrying with minimal {{\"backend\":\"{so_backend}\"}} (keeping max_num_seqs={max_num_seqs})..."
                )
                continue
            if not retried_without_structured_outputs_cfg:
                retried_without_structured_outputs_cfg = True
                use_structured_outputs_cfg = False
                if max_num_seqs > 1:
                    max_num_seqs = 1
                _log("vLLM TPU rejected --structured-outputs-config; retrying with default structured outputs...")
                continue

        if (
            use_chat_template_kwargs
            and (not retried_without_chat_template_kwargs)
            and _is_vllm_chat_template_kwargs_error(check_text)
        ):
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("vLLM TPU rejected --default-chat-template-kwargs; retrying without chat template kwargs...")
            continue

        if (
            passed_optional_flags
            and (not retried_without_optional_flags)
            and _is_vllm_cli_validation_error(check_text)
        ):
            retried_without_optional_flags = True
            use_optional_flags = False
            _log(
                "vLLM TPU reported CLI/flag validation error; retrying without optional tuning flags..."
            )
            continue

        if _is_tpu_batch_or_oom_error(check_text):
            oom_retries += 1
            if oom_retries > 2:
                _log("vLLM TPU still hit HBM/batch limits after 2 OOM adjustments; aborting retries.")
                break
            if _is_vllm_ctx_limit_error(check_text) and ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying vLLM TPU with reduced --max-model-len {next_ctx} "
                    f"(after {try_ctx} exceeded model context limit)..."
                )
                ctx_idx += 1
                continue
            if max_num_seqs > 4:
                max_num_seqs = 4
                _log(
                    f"Retrying vLLM TPU with reduced --max-num-seqs {max_num_seqs} "
                    f"(after TPU OOM/batch error at max_model_len={try_ctx})..."
                )
                continue
            if max_num_seqs > 2:
                max_num_seqs = 2
                _log(
                    f"Retrying vLLM TPU with reduced --max-num-seqs {max_num_seqs} "
                    f"(after TPU OOM/batch error at max_model_len={try_ctx})..."
                )
                continue
            if max_num_seqs > 1:
                max_num_seqs = 1
                _log(
                    f"Retrying vLLM TPU with --max-num-seqs 1 "
                    f"(after TPU OOM/batch error at max_model_len={try_ctx})..."
                )
                continue
            if ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying vLLM TPU with reduced --max-model-len {next_ctx} "
                    f"(after {try_ctx} failed with memory/context error)..."
                )
                ctx_idx += 1
                continue
            break

        # Safety net for opaque TPU errors (e.g., FP8 KV assertion, optional flag, or multi-seq batching).
        if opaque_crash_retries >= 2:
            _log(
                f"vLLM TPU failed {opaque_crash_retries} opaque crash recovery attempts; "
                "aborting further cold-boot retries."
            )
            break
        opaque_crash_retries += 1
        if use_no_async_scheduling and not retried_without_no_async_sched:
            retried_without_no_async_sched = True
            use_no_async_scheduling = False
            _log("vLLM TPU failed with --no-async-scheduling; retrying with default scheduling...")
            continue
        if kv_cache_dtype_arg and not retried_kv_dtype_fallback:
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("vLLM TPU failed with --kv-cache-dtype fp8; retrying with default KV cache dtype...")
            continue
        if passed_optional_flags and not retried_without_optional_flags:
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("vLLM TPU failed with optional flags; retrying without optional tuning flags...")
            continue
        if use_chat_template_kwargs and not retried_without_chat_template_kwargs:
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("vLLM TPU failed with --default-chat-template-kwargs; retrying without it...")
            continue
        if (
            use_structured_outputs_cfg
            and so_disable_any_whitespace
            and not retried_minimal_structured_outputs_cfg
        ):
            retried_minimal_structured_outputs_cfg = True
            so_disable_any_whitespace = False
            _log(
                f"vLLM TPU failed with full --structured-outputs-config; "
                f"retrying with minimal {{\"backend\":\"{so_backend}\"}} (keeping max_num_seqs={max_num_seqs})..."
            )
            continue
        if use_structured_outputs_cfg and not retried_without_structured_outputs_cfg:
            retried_without_structured_outputs_cfg = True
            use_structured_outputs_cfg = False
            if max_num_seqs > 1:
                max_num_seqs = 1
            _log("vLLM TPU failed with --structured-outputs-config; retrying without it...")
            continue
        if max_num_seqs > 4:
            prev_seqs = max_num_seqs
            max_num_seqs = 4
            _log(f"vLLM TPU failed at max_num_seqs={prev_seqs}; retrying with --max-num-seqs 4...")
            continue
        if max_num_seqs > 2:
            prev_seqs = max_num_seqs
            max_num_seqs = 2
            _log(f"vLLM TPU failed at max_num_seqs={prev_seqs}; retrying with --max-num-seqs 2...")
            continue
        if max_num_seqs > 1:
            prev_seqs = max_num_seqs
            max_num_seqs = 1
            _log(f"vLLM TPU failed at max_num_seqs={prev_seqs}; retrying with --max-num-seqs 1...")
            continue

        break

    raise RuntimeError(f"vLLM TPU failed to become ready: {last_err}")


def _find_sglang_jax_module(py_bin):
    for mod in ("sgl_jax.launch_server", "sglang_jax.launch_server"):
        chk = _run_cmd(
            [
                py_bin,
                "-c",
                f"import importlib.util, sys; sys.exit(0 if importlib.util.find_spec({mod!r}) else 1)",
            ],
            timeout=20,
        )
        if chk is not None and chk.returncode == 0:
            return mod
    return None


def _probe_sglang_jax_flags(py_bin, mod_name, allow_guidance=True):
    target_flags = {
        "served_model_name": "--served-model-name",
        "api_key": "--api-key",
        "device": "--device",
        "tp_size": "--tp-size",
        "tensor_parallel_size": "--tensor-parallel-size",
        "dtype": "--dtype",
        "context_length": "--context-length",
        "max_running_requests": "--max-running-requests",
        "mem_fraction_static": "--mem-fraction-static",
        "chunked_prefill_size": "--chunked-prefill-size",
        "kv_cache_dtype": "--kv-cache-dtype",
        "page_size": "--page-size",
        "attention_backend": "--attention-backend",
        "grammar_backend": "--grammar-backend",
        "disable_radix_cache": "--disable-radix-cache",
        "chat_template_kwargs": "--chat-template-kwargs",
        "trust_remote_code": "--trust-remote-code",
        "download_dir": "--download-dir",
    }
    venv_dir = os.path.dirname(os.path.dirname(os.path.abspath(py_bin)))
    dist_infos = sorted(
        glob.glob(os.path.join(venv_dir, "lib", "python*", "site-packages", "sgl*jax*.dist-info"))
    )
    if dist_infos:
        cache_marker = dist_infos[0]
    else:
        pyvenv_cfg = os.path.join(venv_dir, "pyvenv.cfg")
        cache_marker = pyvenv_cfg if os.path.isfile(pyvenv_cfg) else py_bin
    cache_tag = f"sglang_jax_flags_v1_{mod_name}_{int(bool(allow_guidance))}"
    cached_sj = _probe_cache_get(cache_tag, cache_marker)
    if (
        isinstance(cached_sj, dict)
        and not cached_sj.get("help_timed_out")
        and all(k in cached_sj for k in target_flags)
        and "grammar_backend_value" in cached_sj
        and "attention_backend_value" in cached_sj
        and "kv_cache_dtype_value" in cached_sj
    ):
        return cached_sj

    result = {key: False for key in target_flags}
    result["grammar_backend_value"] = None
    result["attention_backend_value"] = None
    result["kv_cache_dtype_value"] = None
    result["help_timed_out"] = False

    probe_env = os.environ.copy()
    probe_env["JAX_PLATFORMS"] = "cpu"
    probe_env["PJRT_DEVICE"] = "CPU"
    help_text = ""
    res = _run_cmd([py_bin, "-m", mod_name, "--help"], timeout=45, env=probe_env)
    if res is not None:
        help_text = (res.stdout or "") + "\n" + (res.stderr or "")

    for key, flag in target_flags.items():
        result[key] = _help_has_flag(help_text, flag)

    help_tokens = set(re.findall(r"[A-Za-z0-9_]+", help_text.lower())) if help_text else set()
    if result["attention_backend"] and help_text:
        if "fa" in help_tokens:
            result["attention_backend_value"] = "fa"

    if result["kv_cache_dtype"]:
        if "fp8_e4m3" in help_tokens:
            result["kv_cache_dtype_value"] = "fp8_e4m3"
        elif "fp8" in help_tokens:
            result["kv_cache_dtype_value"] = "fp8"
        elif "fp8_e5m2" in help_tokens:
            result["kv_cache_dtype_value"] = "fp8_e5m2"
        elif help_text:
            result["kv_cache_dtype_value"] = "fp8_e4m3"

    if not help_text.strip():
        result["help_timed_out"] = True
        for core_key in (
            "api_key",
            "device",
            "tp_size",
            "dtype",
            "context_length",
            "max_running_requests",
            "mem_fraction_static",
        ):
            result[core_key] = True

    if result["grammar_backend"]:
        if allow_guidance:
            llg_probe = _run_cmd([py_bin, "-c", "import llguidance"], timeout=15, env=probe_env)
            if llg_probe is not None and llg_probe.returncode == 0 and (
                not help_text or "llguidance" in help_text
            ):
                result["grammar_backend_value"] = "llguidance"
        if result["grammar_backend_value"] is None:
            xg_probe = _run_cmd([py_bin, "-c", "import xgrammar"], timeout=15, env=probe_env)
            if xg_probe is not None and xg_probe.returncode == 0 and (
                not help_text or "xgrammar" in help_text
            ):
                result["grammar_backend_value"] = "xgrammar"

    if not result.get("help_timed_out"):
        _probe_cache_put(cache_tag, cache_marker, result)
    return result


def _launch_sglang_jax(hw):
    if not hw.get("tpu_detected"):
        raise RuntimeError(
            "SGLang-JAX engine requires a Google Cloud TPU, but no TPU hardware was detected on this Colab VM."
        )

    xla_cache, jax_cache = _resolve_tpu_cache_dirs()

    port = int(_SPEC["remote_port"])
    requested_ctx_size = int(_SPEC["ctx_size"])
    ctx_size = requested_ctx_size
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]
    hf_repo = _SPEC["hf_repo"]
    accel = str(_SPEC.get("accelerator") or "").upper()
    fallback_note = None

    cache_base = os.path.dirname(xla_cache)
    vllm_cache = os.path.join(cache_base, "vllm_cache")
    inductor_cache = os.path.join(cache_base, "torchinductor_cache")
    os.makedirs(vllm_cache, exist_ok=True)
    os.makedirs(inductor_cache, exist_ok=True)

    env = os.environ.copy()
    env["PJRT_DEVICE"] = "TPU"
    env["MALLOC_ARENA_MAX"] = "2"
    env["JAX_COMPILATION_CACHE_DIR"] = jax_cache
    env["VLLM_XLA_CACHE_PATH"] = xla_cache
    env["VLLM_CACHE_ROOT"] = vllm_cache
    env["TORCHINDUCTOR_CACHE_DIR"] = inductor_cache
    env["JAX_PERSISTENT_CACHE_MIN_COMPILE_TIME_SECS"] = "0"
    env["JAX_PERSISTENT_CACHE_MIN_ENTRY_SIZE_BYTES"] = "-1"
    env["HF_XET_HIGH_PERFORMANCE"] = "1"
    env["HF_HOME"] = HF_HOME_DIR
    env["HF_HUB_CACHE"] = HF_HUB_CACHE_DIR
    if _SPEC.get("hf_token"):
        env["HF_TOKEN"] = _SPEC["hf_token"]
        env["HUGGING_FACE_HUB_TOKEN"] = _SPEC["hf_token"]
    else:
        env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    # Overlap Hugging Face weight prefetch (using preinstalled system huggingface_hub + hf_xet)
    # with venv creation & package installation so 8-15 GB model weights finish downloading
    # in parallel with uv install instead of adding serial latency afterward.
    prefetch_env = env.copy()
    prefetch_error = []

    def _run_bg_prefetch():
        try:
            _prefetch_hf_snapshot(
                hf_repo, _SPEC.get("hf_token"), py_bin=sys.executable, is_tpu=True, env=prefetch_env
            )
        except Exception as exc:
            prefetch_error.append(exc)

    prefetch_thread = threading.Thread(target=_run_bg_prefetch, daemon=True)
    prefetch_thread.start()

    try:
        venv_dir = os.path.join(VENVS_ROOT, "sglang-jax")
        uv_bin, py_bin = _ensure_isolated_venv(
            venv_dir, require_py312=True, system_site_packages=False
        )
        mod_name = _find_sglang_jax_module(py_bin)
        if not mod_name:
            last_install_err = ""
            for idx, pkg in enumerate(("sglang-jax[tpu]", "sglang-jax")):
                if idx > 0:
                    _log(f"Recreating clean venv at {venv_dir} before trying {pkg}...")
                    shutil.rmtree(venv_dir, ignore_errors=True)
                    uv_bin, py_bin = _ensure_isolated_venv(
                        venv_dir, require_py312=True, system_site_packages=False
                    )
                try:
                    _install_venv_package(uv_bin, py_bin, pkg, timeout=600)
                    mod_name = _find_sglang_jax_module(py_bin)
                    if mod_name:
                        if idx > 0:
                            fallback_note = _append_note(
                                fallback_note,
                                "Installed base sglang-jax package after sglang-jax[tpu] failed",
                            )
                        break
                    last_install_err = f"{pkg} installed without sgl_jax.launch_server entrypoint"
                except Exception as exc:
                    last_install_err = _redact(str(exc))
                    _log(f"SGLang-JAX package {pkg} install failed ({last_install_err}); trying fallback...")

            if not mod_name:
                prefetch_thread.join()
                if prefetch_error:
                    raise prefetch_error[0]
                short_err = _redact(last_install_err)[:240]
                _log(f"SGLang-JAX installation failed ({short_err}); falling back cleanly to vLLM TPU...")
                _SPEC["engine"] = "vllm_tpu"
                pid, vllm_tpu_note = _launch_vllm_tpu(hw)
                return pid, _append_note(
                    f"SGLang-JAX installation failed ({short_err}); fell back to vLLM TPU",
                    vllm_tpu_note,
                )

        model_cfg = _probe_hf_model_config(hf_repo, _SPEC.get("hf_token"))
        _log(
            f"Probed HF model config for {hf_repo}: model_type={model_cfg.get('model_type')}, "
            f"native_max_len={model_cfg.get('native_max_len')}, dtype={model_cfg.get('torch_dtype')}, "
            f"quant={model_cfg.get('quant_method')}, "
            f"enable_thinking={model_cfg.get('supports_enable_thinking')}, "
            f"fast_tokenizer={model_cfg.get('has_fast_tokenizer')}"
        )
        native_max_len = model_cfg.get("native_max_len")
        if isinstance(native_max_len, int) and native_max_len < ctx_size:
            clamped_ctx = max(512, native_max_len)
            if clamped_ctx < ctx_size:
                _log(
                    f"Clamping context_length from {ctx_size} to {clamped_ctx} "
                    f"(model native_max_len={native_max_len})"
                )
                ctx_size = clamped_ctx
                _SPEC["ctx_size"] = ctx_size
                fallback_note = _append_note(
                    fallback_note,
                    f"Clamped context_length from {requested_ctx_size} to {ctx_size} (model native_max_len={native_max_len})",
                )

        sj_flags = _probe_sglang_jax_flags(
            py_bin, mod_name, allow_guidance=bool(model_cfg.get("has_fast_tokenizer"))
        )
        _log(
            f"Probed SGLang-JAX ({mod_name}) CLI flags: served_model_name={sj_flags['served_model_name']}, "
            f"api_key={sj_flags['api_key']}, max_running_requests={sj_flags['max_running_requests']}, "
            f"context_length={sj_flags['context_length']}, mem_fraction_static={sj_flags['mem_fraction_static']}, "
            f"chunked_prefill_size={sj_flags['chunked_prefill_size']}, "
            f"kv_cache_dtype={sj_flags['kv_cache_dtype']} (value={sj_flags.get('kv_cache_dtype_value')}), "
            f"grammar_backend={sj_flags['grammar_backend']} (value={sj_flags['grammar_backend_value']})"
        )

        tpu_slot_cap = 8 if accel == "V6E1" else 4
        req_slots = max(1, int(_SPEC.get("parallel_slots") or tpu_slot_cap))
        max_running_reqs = min(req_slots, tpu_slot_cap)
        initial_max_running_reqs = max_running_reqs
        _SPEC["parallel_slots"] = max_running_reqs
        mem_fraction_static = 0.85 if accel == "V6E1" else 0.80
        mem_fraction_str = f"{mem_fraction_static:.2f}"
        chunked_prefill_size = 4096 if accel == "V6E1" else 2048
        dtype_arg = "auto" if model_cfg.get("quant_method") else "bfloat16"

        mt_low = (model_cfg.get("model_type") or "").lower()
        head_dim = model_cfg.get("head_dim")
        fp8_kv_unsafe_tpu = (
            "qwen3_5" in mt_low
            or "qwen3.5" in mt_low
            or bool(model_cfg.get("has_hybrid_linear_attn"))
            or (isinstance(head_dim, int) and head_dim > 256)
        )
        sj_kv_val = sj_flags.get("kv_cache_dtype_value") or (
            "fp8_e4m3" if sj_flags.get("kv_cache_dtype") else None
        )
        # Restrict FP8 KV cache strictly to TPU v6e-1 Trillium (native FP8 MXU);
        # TPU v5e-1 lacks native FP8 and OOMs/crashes when FP8 KV is enabled.
        kv_cache_dtype_arg = (
            sj_kv_val
            if (
                accel == "V6E1"
                and sj_flags.get("kv_cache_dtype")
                and sj_kv_val
                and not fp8_kv_unsafe_tpu
            )
            else None
        )
        gb_val = sj_flags.get("grammar_backend_value")
        use_grammar_backend = bool(sj_flags.get("grammar_backend") and gb_val)
        use_chat_template_kwargs = bool(
            model_cfg.get("supports_enable_thinking")
            and sj_flags.get("chat_template_kwargs")
        )

        ctx_candidates = _build_ctx_candidates(ctx_size)
        last_err = ""
        attempt_num = 0
        max_sglang_jax_attempts = 4
        oom_retries = 0
        opaque_crash_retries = 0
        retried_dtype_fallback = False
        retried_kv_dtype_fallback = False
        retried_without_grammar_backend = False
        retried_without_chat_template_kwargs = False
        use_optional_flags = True
        retried_without_optional_flags = False
    finally:
        # Always join the background HF weight prefetch thread even if venv setup fails.
        prefetch_thread.join()

    if prefetch_error:
        raise prefetch_error[0]
    _stop_prior_listener(port)
    _release_tpu_lock(include_vfio=True)
    _write_key_atomic(api_key)
    sj_launcher = _write_sglang_auth_launcher()
    env["SGLANG_API_KEY"] = api_key
    env["AI_PERSONAS_SGLANG_KEY_FILE"] = KEY_FILE
    env["AI_PERSONAS_SGLANG_PASS_API_KEY_ARG"] = "1" if sj_flags.get("api_key") else "0"
    allow_trust_remote_code = bool(_SPEC.get("trust_remote_code")) or (
        os.environ.get("AI_PERSONAS_COLAB_TRUST_REMOTE_CODE", "").strip().lower()
        in ("1", "true", "yes")
    )
    ctx_idx = 0
    while ctx_idx < len(ctx_candidates):
        try_ctx = ctx_candidates[ctx_idx]
        if attempt_num > 0:
            _stop_prior_listener(port)
            _release_tpu_lock(include_vfio=True)

        cmd = [
            py_bin,
            "-u",
            sj_launcher,
            mod_name,
            "--model-path",
            hf_repo,
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
        ]
        if sj_flags.get("served_model_name"):
            cmd.extend(["--served-model-name", model_id])
        if sj_flags.get("device"):
            cmd.extend(["--device", "tpu"])
        if sj_flags.get("tp_size"):
            cmd.extend(["--tp-size", "1"])
        elif sj_flags.get("tensor_parallel_size"):
            cmd.extend(["--tensor-parallel-size", "1"])
        if sj_flags.get("dtype"):
            cmd.extend(["--dtype", dtype_arg])
        if sj_flags.get("context_length"):
            cmd.extend(["--context-length", str(try_ctx)])
        if sj_flags.get("mem_fraction_static"):
            cmd.extend(["--mem-fraction-static", mem_fraction_str])
        if sj_flags.get("download_dir"):
            cmd.extend(["--download-dir", HF_HUB_CACHE_DIR])
        if allow_trust_remote_code and sj_flags.get("trust_remote_code"):
            cmd.append("--trust-remote-code")

        use_max_reqs = bool(sj_flags.get("max_running_requests"))
        if use_max_reqs:
            cmd.extend(["--max-running-requests", str(max_running_reqs)])
        active_max_reqs = max_running_reqs if use_max_reqs else "default"

        if kv_cache_dtype_arg:
            cmd.extend(["--kv-cache-dtype", kv_cache_dtype_arg])

        # Hoist --grammar-backend and Qwen3 --chat-template-kwargs OUTSIDE optional
        # tuning flags so an unrelated CLI retry never drops grammar or thinking-off.
        if use_grammar_backend and gb_val:
            cmd.extend(["--grammar-backend", gb_val])
        if use_chat_template_kwargs:
            cmd.extend(
                [
                    "--chat-template-kwargs",
                    json.dumps({"enable_thinking": False}, separators=(",", ":")),
                ]
            )

        # RadixAttention prefix caching is ON by default in SGLang-JAX (never pass --disable-radix-cache).
        passed_optional_flags = False
        if use_optional_flags:
            if sj_flags.get("attention_backend") and sj_flags.get("attention_backend_value"):
                cmd.extend(["--attention-backend", sj_flags["attention_backend_value"]])
                passed_optional_flags = True
            if sj_flags.get("page_size"):
                cmd.extend(["--page-size", "128"])
                passed_optional_flags = True
            if sj_flags.get("chunked_prefill_size"):
                cmd.extend(["--chunked-prefill-size", str(chunked_prefill_size)])
                passed_optional_flags = True

        _log(
            f"Starting SGLang-JAX server for {hf_repo} on 127.0.0.1:{port} "
            f"(context_length={try_ctx}, max_running_requests={active_max_reqs}, "
            f"radix_cache=True, kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, "
            f"mem_fraction_static={mem_fraction_str}, dtype={dtype_arg}, "
            f"optional_flags={passed_optional_flags}, waiting up to 600s for JAX/XLA compilation)..."
        )
        append_log = attempt_num > 0
        log_offset = _log_file_size() if append_log else 0
        proc = _spawn_detached(
            cmd,
            env=env,
            append_log=append_log,
            banner=(
                f"SGLang-JAX attempt {attempt_num + 1} (ctx={try_ctx}, max_running_requests={active_max_reqs}, "
                f"kv_cache_dtype={kv_cache_dtype_arg or 'auto'}, dtype={dtype_arg}, "
                f"optional_flags={passed_optional_flags})"
                if append_log
                else None
            ),
        )
        attempt_num += 1
        ok, err = _wait_for_ready(
            proc,
            port=port,
            api_key=api_key,
            model_id=model_id,
            timeout_secs=600,
            health_path="/health",
            require_model_match=bool(sj_flags.get("served_model_name")),
            label="sglang-jax",
            log_offset=log_offset,
            max_log_lines=150,
        )
        if ok:
            if not sj_flags.get("served_model_name"):
                m_status, m_data = _http_get_json(port, "/v1/models", api_key=api_key, timeout=6.0)
                if m_status == 200 and isinstance(m_data, dict):
                    m_arr = m_data.get("data")
                    if isinstance(m_arr, list) and m_arr:
                        served_ids = [
                            str(item.get("id")).strip()
                            for item in m_arr
                            if isinstance(item, dict)
                            and isinstance(item.get("id"), str)
                            and item.get("id").strip()
                        ]
                        if served_ids and model_id not in served_ids:
                            _SPEC["model_id"] = served_ids[0]
            _SPEC["ctx_size"] = try_ctx
            _SPEC["parallel_slots"] = max_running_reqs
            _SPEC["kv_unified"] = True
            _SPEC["cont_batching"] = max_running_reqs > 1
            _SPEC["prefix_caching"] = True
            _SPEC["kv_cache_dtype"] = kv_cache_dtype_arg or "auto"
            if retried_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried SGLang-JAX with --dtype auto after --dtype bfloat16 dtype conflict",
                )
            if retried_kv_dtype_fallback:
                fallback_note = _append_note(
                    fallback_note,
                    "Fell back to default KV cache dtype after FP8 --kv-cache-dtype was rejected on TPU",
                )
            if retried_without_optional_flags:
                fallback_note = _append_note(
                    fallback_note,
                    "Retried SGLang-JAX without optional tuning flags after CLI validation error",
                )
            if use_max_reqs and max_running_reqs < initial_max_running_reqs:
                fallback_note = _append_note(
                    fallback_note,
                    f"Reduced SGLang-JAX --max-running-requests from {initial_max_running_reqs} to {max_running_reqs} for TPU HBM stability",
                )
            if try_ctx < ctx_size:
                fallback_note = _append_note(
                    fallback_note,
                    f"Started SGLang-JAX with reduced context_length={try_ctx} to fit TPU HBM",
                )
            _log(
                f"SGLang-JAX ready (pid={proc.pid}, context_length={try_ctx}, "
                f"max_running_requests={active_max_reqs}, dtype={dtype_arg}, "
                f"kv_unified=True, cont_batching={max_running_reqs > 1}, "
                f"prefix_caching=True, kv_cache_dtype={kv_cache_dtype_arg or 'auto'})"
            )
            return proc.pid, fallback_note

        last_err = err
        _terminate_pid(proc.pid)
        err_low = err.lower()
        if "rejected bearer api key" in err_low:
            raise RuntimeError(f"SGLang-JAX failed due to bearer API key rejection: {last_err}")
        if "timed out waiting" in err_low:
            _log("SGLang-JAX startup timed out; skipping retry and vLLM-TPU fallback.")
            raise RuntimeError(f"SGLang-JAX startup timed out: {last_err}")

        attempt_log = _read_log_since(log_offset)
        check_text = f"{err}\n{attempt_log}" if attempt_log else err
        if _is_hf_auth_or_not_found_error(check_text):
            raise RuntimeError(f"SGLang-JAX failed due to Hugging Face repository access error: {last_err}")
        if _is_host_ram_oom_error(check_text):
            raise RuntimeError(f"SGLang-JAX failed due to host RAM OOM: {last_err}")

        if attempt_num >= max_sglang_jax_attempts:
            _log(
                f"SGLang-JAX reached hard cap of {max_sglang_jax_attempts} cold-boot attempts; "
                "aborting further retries."
            )
            break

        if dtype_arg == "bfloat16" and (not retried_dtype_fallback) and _is_vllm_dtype_conflict(
            check_text, "bfloat16"
        ):
            retried_dtype_fallback = True
            dtype_arg = "auto"
            _log("SGLang-JAX reported bfloat16 dtype conflict; retrying with --dtype auto...")
            continue

        if (
            kv_cache_dtype_arg
            and (not retried_kv_dtype_fallback)
            and _is_vllm_kv_dtype_error(check_text)
        ):
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("SGLang-JAX rejected FP8 --kv-cache-dtype; retrying with default KV cache dtype...")
            continue

        if (
            use_grammar_backend
            and (not retried_without_grammar_backend)
            and (
                "grammar-backend" in check_text.lower()
                or "grammar_backend" in check_text.lower()
                or _is_vllm_structured_outputs_error(check_text)
            )
        ):
            retried_without_grammar_backend = True
            use_grammar_backend = False
            _log("SGLang-JAX rejected --grammar-backend; retrying with default grammar backend...")
            continue

        if (
            use_chat_template_kwargs
            and (not retried_without_chat_template_kwargs)
            and (
                "chat-template-kwargs" in check_text.lower()
                or "chat_template_kwargs" in check_text.lower()
                or _is_vllm_chat_template_kwargs_error(check_text)
            )
        ):
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("SGLang-JAX rejected --chat-template-kwargs; retrying without chat template kwargs...")
            continue

        if (
            passed_optional_flags
            and (not retried_without_optional_flags)
            and _is_vllm_cli_validation_error(check_text)
        ):
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("SGLang-JAX reported CLI/flag validation error; retrying without optional tuning flags...")
            continue

        if _is_tpu_batch_or_oom_error(check_text):
            oom_retries += 1
            if oom_retries > 2:
                _log("SGLang-JAX still hit HBM/batch limits after 2 OOM adjustments; aborting retries.")
                break
            if _is_vllm_ctx_limit_error(check_text) and ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying SGLang-JAX with reduced --context-length {next_ctx} "
                    f"(after {try_ctx} exceeded model context limit)..."
                )
                ctx_idx += 1
                continue
            if use_max_reqs and max_running_reqs > 4:
                max_running_reqs = 4
                _log(
                    f"Retrying SGLang-JAX with reduced --max-running-requests {max_running_reqs} "
                    f"(after TPU OOM/batch error at context_length={try_ctx})..."
                )
                continue
            if use_max_reqs and max_running_reqs > 2:
                max_running_reqs = 2
                _log(
                    f"Retrying SGLang-JAX with reduced --max-running-requests {max_running_reqs} "
                    f"(after TPU OOM/batch error at context_length={try_ctx})..."
                )
                continue
            if use_max_reqs and max_running_reqs > 1:
                max_running_reqs = 1
                _log(
                    f"Retrying SGLang-JAX with --max-running-requests 1 "
                    f"(after TPU OOM/batch error at context_length={try_ctx})..."
                )
                continue
            if ctx_idx + 1 < len(ctx_candidates):
                next_ctx = ctx_candidates[ctx_idx + 1]
                _log(
                    f"Retrying SGLang-JAX with reduced --context-length {next_ctx} "
                    f"(after {try_ctx} failed with memory/context error)..."
                )
                ctx_idx += 1
                continue
            break

        if opaque_crash_retries >= 2:
            _log(
                f"SGLang-JAX failed {opaque_crash_retries} opaque crash recovery attempts; "
                "aborting further cold-boot retries."
            )
            break
        opaque_crash_retries += 1
        if kv_cache_dtype_arg and not retried_kv_dtype_fallback:
            retried_kv_dtype_fallback = True
            kv_cache_dtype_arg = None
            _log("SGLang-JAX failed with FP8 --kv-cache-dtype; retrying with default KV cache dtype...")
            continue
        if passed_optional_flags and not retried_without_optional_flags:
            retried_without_optional_flags = True
            use_optional_flags = False
            _log("SGLang-JAX failed with optional flags; retrying without optional tuning flags...")
            continue
        if use_chat_template_kwargs and not retried_without_chat_template_kwargs:
            retried_without_chat_template_kwargs = True
            use_chat_template_kwargs = False
            _log("SGLang-JAX failed with --chat-template-kwargs; retrying without it...")
            continue
        if use_grammar_backend and not retried_without_grammar_backend:
            retried_without_grammar_backend = True
            use_grammar_backend = False
            _log("SGLang-JAX failed with --grammar-backend; retrying without it...")
            continue
        if use_max_reqs and max_running_reqs > 4:
            prev_reqs = max_running_reqs
            max_running_reqs = 4
            _log(f"SGLang-JAX failed at max_running_requests={prev_reqs}; retrying with 4...")
            continue
        if use_max_reqs and max_running_reqs > 2:
            prev_reqs = max_running_reqs
            max_running_reqs = 2
            _log(f"SGLang-JAX failed at max_running_requests={prev_reqs}; retrying with 2...")
            continue
        if use_max_reqs and max_running_reqs > 1:
            prev_reqs = max_running_reqs
            max_running_reqs = 1
            _log(f"SGLang-JAX failed at max_running_requests={prev_reqs}; retrying with 1...")
            continue

        break

    short_err = " ".join(_redact(last_err).split())[:220]
    _log(f"SGLang-JAX failed to start ({short_err}); falling back cleanly to vLLM TPU...")
    _SPEC["engine"] = "vllm_tpu"
    pid, vllm_tpu_note = _launch_vllm_tpu(hw)
    return pid, _append_note(
        f"SGLang-JAX failed to start ({short_err}); fell back to vLLM TPU",
        vllm_tpu_note,
    )


def _ensure_ollama():
    existing = shutil.which("ollama")
    if existing:
        return existing
    local_bin = os.path.join(WORK_DIR, "ollama", "bin", "ollama")
    if os.path.isfile(local_bin) and os.access(local_bin, os.X_OK):
        return local_bin

    # Prefer direct release archive over piping a remote script to sh.
    machine = (platform.machine() or "").lower()
    arch = "arm64" if machine in ("aarch64", "arm64") else "amd64"
    tgz_name = f"ollama-linux-{arch}.tgz"
    tgz_path = os.path.join(WORK_DIR, tgz_name)
    extract_dir = os.path.join(WORK_DIR, "ollama")
    try:
        _download_file(
            f"https://ollama.com/download/{tgz_name}",
            tgz_path,
            label=tgz_name,
        )
        _safe_extract_tar_gz(tgz_path, extract_dir)
        try:
            os.unlink(tgz_path)
        except OSError:
            pass
        for root, _, files in os.walk(extract_dir):
            if "ollama" in files:
                cand = os.path.join(root, "ollama")
                os.chmod(cand, 0o755)
                return cand
    except Exception as exc:
        _log(f"Direct Ollama archive {tgz_name} unavailable ({exc}); falling back to official installer...")
        try:
            os.unlink(tgz_path)
        except OSError:
            pass

    _run_long_cmd_with_heartbeat(
        ["sh", "-c", "curl -fsSL https://ollama.com/install.sh | sh"],
        label="Installing Ollama via official script",
        timeout=300,
    )
    found = shutil.which("ollama")
    if found:
        return found
    raise RuntimeError("Failed locating ollama binary after installation")


def _strip_ollama_prefix(name):
    if isinstance(name, str) and name.lower().startswith("ollama:"):
        return name[7:].strip()
    return name.strip() if isinstance(name, str) else ""


def _read_ollama_meta():
    try:
        if os.path.isfile(OLLAMA_META_FILE):
            with open(OLLAMA_META_FILE, "r", encoding="utf-8") as fh:
                data = json.load(fh)
            if isinstance(data, dict):
                return data
    except Exception:
        pass
    return {}


def _write_ollama_meta(
    ctx_size, parallel_slots, ollama_ctx_len, kv_cache_type="q8_0", flash_attention=True
):
    try:
        tmp = OLLAMA_META_FILE + ".tmp"
        with open(tmp, "w", encoding="utf-8") as fh:
            json.dump(
                {
                    "ctx_size": int(ctx_size),
                    "parallel_slots": int(parallel_slots),
                    "ollama_context_length": int(ollama_ctx_len),
                    "kv_cache_type": str(kv_cache_type),
                    "flash_attention": bool(flash_attention),
                },
                fh,
            )
        os.replace(tmp, OLLAMA_META_FILE)
    except OSError:
        pass


def _pick_ephemeral_loopback_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _ollama_pull_and_alias(ollama_bin, pull_target, clean_model_id, pull_env):
    fallback_note = None
    try:
        _run_long_cmd_with_heartbeat(
            [ollama_bin, "pull", pull_target],
            label=f"Pulling Ollama model {pull_target}",
            timeout=600,
            env=pull_env,
        )
    except Exception as first_exc:
        if "/" in pull_target and not pull_target.startswith("hf.co/"):
            alt_target = f"hf.co/{pull_target}"
            _log(f"Direct ollama pull failed; retrying Hugging Face registry {alt_target}...")
            _run_long_cmd_with_heartbeat(
                [ollama_bin, "pull", alt_target],
                label=f"Pulling Ollama model {alt_target}",
                timeout=600,
                env=pull_env,
            )
            pull_target = alt_target
            fallback_note = f"Pulled via Hugging Face Ollama mirror ({alt_target})"
        else:
            raise first_exc

    effective_model_id = clean_model_id or pull_target
    if effective_model_id and effective_model_id != pull_target:
        cp_res = _run_cmd([ollama_bin, "cp", pull_target, effective_model_id], timeout=30, env=pull_env)
        if not (cp_res and cp_res.returncode == 0):
            effective_model_id = pull_target
    return pull_target, effective_model_id, fallback_note


def _ollama_unload_other_models(port, keep_names):
    keep_norm = set()
    for name in keep_names:
        if isinstance(name, str) and name.strip():
            low = name.strip().lower()
            keep_norm.add(low)
            if low.endswith(":latest"):
                keep_norm.add(low[:-7])
    status, data = _http_get_json(port, "/api/ps", timeout=5.0)
    if status != 200 or not isinstance(data, dict):
        return
    models = data.get("models")
    if not isinstance(models, list):
        return
    for entry in models:
        if not isinstance(entry, dict):
            continue
        m_name = str(entry.get("name") or entry.get("model") or "").strip()
        if not m_name:
            continue
        m_low = m_name.lower()
        m_base = m_low[:-7] if m_low.endswith(":latest") else m_low
        if m_low in keep_norm or m_base in keep_norm:
            continue
        _log(f"Unloading prior pinned Ollama model {m_name} (keep_alive=0)...")
        _http_post_json(
            port,
            "/api/generate",
            {"model": m_name, "keep_alive": 0},
            timeout=15.0,
        )


def _ollama_warmup_model(port, model_name):
    _log(f"Warming up Ollama model {model_name} (1-token generate, keep_alive=-1)...")
    status, _ = _http_post_json(
        port,
        "/api/generate",
        {
            "model": model_name,
            "prompt": "hi",
            "stream": False,
            "keep_alive": -1,
            "options": {"num_predict": 1},
        },
        timeout=120.0,
    )
    if status is None or not (200 <= status < 300):
        _log(f"Non-fatal Ollama warmup note for {model_name}: status={status}")


def _launch_ollama(hw):
    ollama_bin = _ensure_ollama()
    port = int(_SPEC["remote_port"])
    parallel_slots = max(1, int(_SPEC.get("parallel_slots") or 1))
    ctx_size = int(_SPEC["ctx_size"])
    # runtime.rs / context.rs already computes per-slot ctx_size for Ollama;
    # pass it directly to OLLAMA_CONTEXT_LENGTH without double-dividing by parallel_slots.
    ollama_ctx_len = max(4096, ctx_size)
    hf_repo = _SPEC["hf_repo"]
    model_id = _SPEC["model_id"]
    api_key = _SPEC["api_key"]

    pull_target = _strip_ollama_prefix(hf_repo)
    clean_model_id = _strip_ollama_prefix(model_id)
    if not pull_target:
        raise RuntimeError(f"Invalid empty Ollama model target from {hf_repo!r}")

    _evict_inactive_cached_models(active_repo=pull_target)

    env = os.environ.copy()
    env["OLLAMA_HOST"] = f"127.0.0.1:{port}"
    env["OLLAMA_MODELS"] = OLLAMA_MODELS_DIR
    env["OLLAMA_NUM_PARALLEL"] = str(parallel_slots)
    env["OLLAMA_CONTEXT_LENGTH"] = str(ollama_ctx_len)
    env["OLLAMA_FLASH_ATTENTION"] = "1"
    env["OLLAMA_KV_CACHE_TYPE"] = "q8_0"
    env["OLLAMA_KEEP_ALIVE"] = "-1"
    if _SPEC.get("hf_token"):
        env["HF_TOKEN"] = _SPEC["hf_token"]
        env["HUGGING_FACE_HUB_TOKEN"] = _SPEC["hf_token"]
    else:
        env.setdefault("HF_HUB_DISABLE_IMPLICIT_TOKEN", "1")

    reused_ollama_pid = None
    existing_status, _ = _http_get_json(port, "/api/tags", timeout=2.0)
    warm_ollama_running = existing_status is not None and 200 <= existing_status < 300

    if warm_ollama_running:
        prev_meta = _read_ollama_meta()
        meta_matches = (
            prev_meta.get("ctx_size") == ctx_size
            and prev_meta.get("parallel_slots") == parallel_slots
            and prev_meta.get("ollama_context_length") == ollama_ctx_len
            and prev_meta.get("kv_cache_type") == "q8_0"
            and prev_meta.get("flash_attention") is True
        )
        if meta_matches:
            if os.path.isfile(PID_FILE):
                try:
                    cand_pid = int(open(PID_FILE, encoding="utf-8").read().strip())
                    if cand_pid > 1 and _pid_looks_like_managed_engine(cand_pid):
                        reused_ollama_pid = cand_pid
                except Exception:
                    pass
            if not reused_ollama_pid:
                listeners = _find_pids_listening_on_port(port)
                if listeners and listeners[0] > 1:
                    reused_ollama_pid = listeners[0]
            if reused_ollama_pid and reused_ollama_pid > 1:
                _log(
                    f"Reusing warm Ollama daemon on 127.0.0.1:{port} "
                    f"(pid={reused_ollama_pid}, ctx={ctx_size}, slots={parallel_slots})..."
                )
            else:
                _log(f"Warm Ollama PID could not be verified on port {port}; restarting cleanly...")
                reused_ollama_pid = None
        else:
            _log(
                f"Warm Ollama config changed ({prev_meta.get('ctx_size')}/{prev_meta.get('parallel_slots')} "
                f"-> {ctx_size}/{parallel_slots}); pulling before restarting daemon..."
            )

    pulled_before_stop = False
    fallback_note = None
    effective_model_id = clean_model_id or pull_target

    if reused_ollama_pid:
        pull_target, effective_model_id, fallback_note = _ollama_pull_and_alias(
            ollama_bin, pull_target, clean_model_id, env
        )
        _write_key_atomic(api_key)
        _ollama_unload_other_models(port, (effective_model_id, pull_target))
        _ollama_warmup_model(port, effective_model_id)
        with open(PID_FILE, "w", encoding="utf-8") as pf:
            pf.write(f"{int(reused_ollama_pid)}\n")
        _SPEC["ctx_size"] = ollama_ctx_len
        _SPEC["parallel_slots"] = parallel_slots
        _SPEC["cont_batching"] = parallel_slots > 1
        _SPEC["prefix_caching"] = True
        _SPEC["kv_cache_dtype"] = "q8_0"
        _write_ollama_meta(ctx_size, parallel_slots, ollama_ctx_len)
        return int(reused_ollama_pid), effective_model_id, fallback_note

    # Pull BEFORE stopping prior listener (either via existing warm Ollama daemon whose config
    # changed, or via a temporary ephemeral loopback Ollama daemon on cross-engine switch).
    if warm_ollama_running:
        pull_target, effective_model_id, fallback_note = _ollama_pull_and_alias(
            ollama_bin, pull_target, clean_model_id, env
        )
        pulled_before_stop = True
    elif _find_pids_listening_on_port(port):
        temp_port = _pick_ephemeral_loopback_port()
        temp_env = env.copy()
        temp_env["OLLAMA_HOST"] = f"127.0.0.1:{temp_port}"
        _log(
            f"Pre-pulling Ollama model {pull_target} via ephemeral loopback daemon "
            f"on 127.0.0.1:{temp_port} before stopping prior listener on port {port}..."
        )
        temp_log = open(os.path.join(WORK_DIR, "ollama-prepull.log"), "wb")
        temp_proc = None
        try:
            temp_proc = subprocess.Popen(
                [ollama_bin, "serve"],
                stdin=subprocess.DEVNULL,
                stdout=temp_log,
                stderr=subprocess.STDOUT,
                env=temp_env,
                start_new_session=True,
            )
            temp_deadline = time.monotonic() + 30.0
            temp_up = False
            while time.monotonic() < temp_deadline:
                if temp_proc.poll() is not None:
                    raise RuntimeError("Ephemeral ollama serve for pre-pull exited prematurely")
                t_status, _ = _http_get_json(temp_port, "/api/tags", timeout=2.0)
                if t_status is not None and 200 <= t_status < 300:
                    temp_up = True
                    break
                time.sleep(0.3)
            if not temp_up:
                raise RuntimeError("Timed out waiting for ephemeral ollama serve during pre-pull")
            pull_target, effective_model_id, fallback_note = _ollama_pull_and_alias(
                ollama_bin, pull_target, clean_model_id, temp_env
            )
            pulled_before_stop = True
        finally:
            temp_log.close()
            if temp_proc is not None:
                _terminate_pid(temp_proc.pid)

    _stop_prior_listener(port)
    if hw.get("tpu_detected"):
        _release_tpu_lock(include_vfio=True)
    _write_key_atomic(api_key)
    _log(
        f"Starting Ollama daemon on 127.0.0.1:{port} "
        f"(ctx={ctx_size}, ollama_context_length={ollama_ctx_len}, parallel={parallel_slots}, "
        f"flash_attention=1, kv_cache_type=q8_0)..."
    )
    proc = _spawn_detached([ollama_bin, "serve"], env=env)

    # Wait for Ollama daemon API readiness
    deadline = time.monotonic() + 30.0
    daemon_up = False
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            _terminate_pid(proc.pid)
            raise RuntimeError(f"ollama serve exited prematurely. Log tail:\n{_read_log_tail()}")
        status, _ = _http_get_json(
            port, "/api/tags", timeout=min(5.0, max(0.5, deadline - time.monotonic()))
        )
        if status is not None and 200 <= status < 300:
            daemon_up = True
            break
        time.sleep(0.4)
    if not daemon_up:
        _terminate_pid(proc.pid)
        raise RuntimeError(f"Timed out waiting for ollama serve. Log tail:\n{_read_log_tail()}")

    if not pulled_before_stop:
        try:
            pull_target, effective_model_id, fallback_note = _ollama_pull_and_alias(
                ollama_bin, pull_target, clean_model_id, env
            )
        except Exception:
            _terminate_pid(proc.pid)
            raise

    _ollama_warmup_model(port, effective_model_id)

    ok, err = _wait_for_ready(
        proc,
        port=port,
        api_key=api_key,
        model_id=effective_model_id,
        timeout_secs=60,
        health_path="/",
        require_model_match=False,
        label="ollama",
    )
    if not ok:
        _terminate_pid(proc.pid)
        raise RuntimeError(f"Ollama readiness check failed: {err}")
    _SPEC["ctx_size"] = ollama_ctx_len
    _SPEC["parallel_slots"] = parallel_slots
    _SPEC["cont_batching"] = parallel_slots > 1
    _SPEC["prefix_caching"] = True
    _SPEC["kv_cache_dtype"] = "q8_0"
    _write_ollama_meta(ctx_size, parallel_slots, ollama_ctx_len)
    return proc.pid, effective_model_id, fallback_note


def _main():
    _ensure_work_dirs()
    hw = _probe_hardware()
    _log(
        f"Hardware probed: gpu={hw.get('gpu_name') or 'none'}, "
        f"vram_gb={hw.get('vram_gb')}, tpu={hw.get('tpu_detected')}, "
        f"cpu_cores={hw.get('cpu_cores')}, ram_gb={hw.get('ram_gb')}"
    )

    engine = _SPEC["engine"]
    remote_port = int(_SPEC["remote_port"])
    # Download-before-kill: all engines keep the prior listener alive while installing/downloading
    # weights and stop the prior listener right before binding remote_port.
    if engine not in ("llama_server", "vllm", "sglang", "vllm_tpu", "sglang_jax", "ollama"):
        _stop_prior_listener(remote_port)
    model_id = _SPEC["model_id"]
    fallback_note = None

    if engine == "llama_server":
        remote_pid, fallback_note = _launch_llama_server(hw)
    elif engine == "vllm":
        remote_pid, fallback_note = _launch_vllm(hw)
    elif engine == "sglang":
        remote_pid, fallback_note = _launch_sglang(hw)
    elif engine == "vllm_tpu":
        remote_pid, fallback_note = _launch_vllm_tpu(hw)
    elif engine == "sglang_jax":
        remote_pid, fallback_note = _launch_sglang_jax(hw)
    elif engine == "ollama":
        remote_pid, model_id, fallback_note = _launch_ollama(hw)
        _SPEC["model_id"] = model_id
    else:
        raise RuntimeError(f"Unsupported remote serving engine: {engine!r}")

    effective_engine = str(_SPEC.get("engine") or engine)
    effective_model_id = str(_SPEC.get("model_id") or model_id)
    report = {
        "engine": effective_engine,
        "remote_pid": int(remote_pid),
        "remote_port": int(_SPEC["remote_port"]),
        "model_id": effective_model_id,
        "ctx_size": int(_SPEC["ctx_size"]),
        "parallel_slots": int(_SPEC["parallel_slots"]),
        "batch_size": _SPEC.get("batch_size"),
        "ubatch_size": _SPEC.get("ubatch_size"),
        "kv_unified": _SPEC.get("kv_unified"),
        "cont_batching": _SPEC.get("cont_batching"),
        "prefix_caching": _SPEC.get("prefix_caching"),
        "kv_cache_dtype": _SPEC.get("kv_cache_dtype"),
        "gpu_name": hw.get("gpu_name"),
        "vram_gb": hw.get("vram_gb"),
        "driver_version": hw.get("driver_version"),
        "tpu_detected": bool(hw.get("tpu_detected")),
        "cpu_cores": hw.get("cpu_cores"),
        "ram_gb": hw.get("ram_gb"),
        "fallback_note": fallback_note,
    }
    print(READY_PREFIX + json.dumps(report, separators=(",", ":")), flush=True)


try:
    _main()
except BaseException as _exc:
    if isinstance(_exc, SystemExit):
        raise
    _msg = _redact(f"{type(_exc).__name__}: {_exc}")
    sys.stderr.write(f"[ai-personas-colab] FATAL: {_msg}\n")
    sys.stderr.flush()
    raise RuntimeError(_msg) from None
finally:
    for _secret_global in ("_SPEC", "_SECRETS_TO_REDACT"):
        globals().pop(_secret_global, None)
"##;

const REMOTE_STOP_PYTHON_TEMPLATE: &str = r##"import glob
import json
import os
import signal
import time

REMOTE_PORT = __REMOTE_PORT__
WORK_DIR = "/tmp/ai-personas-colab"
PID_FILE = os.path.join(WORK_DIR, "server.pid")
KEY_FILE = os.path.join(WORK_DIR, "server.key")


def _pid_alive(pid):
    if pid <= 1:
        return False
    try:
        reaped_pid, _ = os.waitpid(pid, os.WNOHANG)
        if reaped_pid == pid:
            return False
    except (ChildProcessError, OSError):
        pass
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    except OSError:
        return False
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as fh:
            stat_txt = fh.read()
        rparen = stat_txt.rfind(")")
        if rparen != -1:
            rest = stat_txt[rparen + 1 :].lstrip()
            if rest and rest[0] in ("Z", "X", "x"):
                return False
    except FileNotFoundError:
        return False
    except OSError:
        pass
    return True


def _has_tpu_hardware():
    if glob.glob("/dev/nvidia[0-9]*"):
        return False
    if glob.glob("/dev/accel*"):
        return True
    if any(os.path.basename(p) != "vfio" for p in glob.glob("/dev/vfio/*")):
        return True
    if (
        os.environ.get("TPU_NAME")
        or os.environ.get("COLAB_TPU_ADDR")
        or os.environ.get("TPU_ACCELERATOR_TYPE")
        or os.environ.get("PJRT_DEVICE", "").upper() == "TPU"
    ):
        return True
    for vpath in glob.glob("/sys/bus/pci/devices/*/vendor"):
        try:
            with open(vpath, "r", encoding="utf-8") as fh:
                if fh.read().strip().lower() == "0x1ae0":
                    return True
        except OSError:
            continue
    return False


def _find_pids_on_port(port):
    target_hex = f"{int(port):04X}"
    inodes = set()
    for tcp_file in ("/proc/net/tcp", "/proc/net/tcp6"):
        if not os.path.isfile(tcp_file):
            continue
        try:
            with open(tcp_file, "r", encoding="utf-8") as fh:
                next(fh, None)
                for ln in fh:
                    cols = ln.split()
                    if len(cols) < 10:
                        continue
                    if cols[3] == "0A" and ":" in cols[1]:
                        if cols[1].rsplit(":", 1)[1].upper() == target_hex:
                            inodes.add(cols[9])
        except OSError:
            pass
    if not inodes:
        return []
    protected_pids, _ = _protected_pids_and_pgids()
    pids = set()
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid in protected_pids:
            continue
        try:
            for fd_name in os.listdir(f"/proc/{pid}/fd"):
                try:
                    target = os.readlink(f"/proc/{pid}/fd/{fd_name}")
                except OSError:
                    continue
                if target.startswith("socket:[") and target.endswith("]") and target[8:-1] in inodes:
                    pids.add(pid)
                    break
        except OSError:
            continue
    return sorted(pids)


def _protected_pids_and_pgids():
    protected_pids = {0, 1}
    protected_pgids = {0, 1}
    try:
        protected_pgids.add(os.getpgrp())
    except OSError:
        pass
    cur = os.getpid()
    for _ in range(128):
        if cur <= 1 or cur in protected_pids:
            break
        protected_pids.add(cur)
        ppid = 0
        try:
            with open(f"/proc/{cur}/stat", "r", encoding="utf-8", errors="replace") as fh:
                stat_txt = fh.read()
            rparen = stat_txt.rfind(")")
            if rparen != -1:
                fields = stat_txt[rparen + 1 :].split()
                if len(fields) >= 3:
                    ppid = int(fields[1])
                    pgrp = int(fields[2])
                    if pgrp > 0:
                        protected_pgids.add(pgrp)
        except Exception:
            try:
                protected_pgids.add(os.getpgid(cur))
            except OSError:
                pass
            if cur == os.getpid():
                ppid = os.getppid()
        if ppid <= 1:
            break
        cur = ppid
    return protected_pids, protected_pgids


_KNOWN_ENGINE_CMDLINE_TOKENS = (
    "llama-server",
    "vllm",
    "sglang",
    "sgl_jax",
    "sglang_jax",
    "ollama",
    "ai-personas-colab",
    "ai-personas-vllm",
    "ai-personas-sglang",
)


def _pid_looks_like_managed_engine(pid):
    if pid <= 1 or not _pid_alive(pid):
        return False
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as fh:
            raw = fh.read(8192)
        cmdline = raw.replace(b"\x00", b" ").decode("utf-8", errors="replace").lower()
    except OSError:
        return False
    return any(tok in cmdline for tok in _KNOWN_ENGINE_CMDLINE_TOKENS)


def _kill_pid(pid):
    protected_pids, protected_pgids = _protected_pids_and_pgids()
    if pid <= 1 or pid in protected_pids:
        return False
    if not _pid_alive(pid):
        return False
    pgid = None
    try:
        cand_pgid = os.getpgid(pid)
        if cand_pgid > 1 and cand_pgid not in protected_pgids:
            pgid = cand_pgid
    except OSError:
        pgid = None

    sent_term = False
    if pgid is not None:
        try:
            os.killpg(pgid, signal.SIGTERM)
            sent_term = True
        except OSError:
            pass
    if not sent_term:
        try:
            os.kill(pid, signal.SIGTERM)
            sent_term = True
        except OSError:
            return False

    def _group_alive():
        if _pid_alive(pid):
            return True
        if pgid is not None and pgid > 1 and pgid not in protected_pgids:
            try:
                os.killpg(pgid, 0)
                return True
            except PermissionError:
                return True
            except OSError:
                return False
        return False

    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        if not _group_alive():
            return True
        time.sleep(0.15)
    if pgid is not None and pgid > 1 and pgid not in protected_pgids:
        try:
            os.killpg(pgid, signal.SIGKILL)
        except OSError:
            pass
    if _pid_alive(pid):
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass
    reap_deadline = time.monotonic() + 1.5
    while time.monotonic() < reap_deadline:
        if not _group_alive():
            break
        time.sleep(0.05)
    return True


def _tpu_lock_holders(include_vfio=False):
    holders = set()
    try:
        proc_entries = os.listdir("/proc")
    except OSError:
        return []
    for entry in proc_entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid <= 1 or not _pid_alive(pid):
            continue
        fd_dir = f"/proc/{pid}/fd"
        try:
            fd_names = os.listdir(fd_dir)
        except OSError:
            continue
        for fd_name in fd_names:
            try:
                target = os.readlink(os.path.join(fd_dir, fd_name))
            except OSError:
                continue
            clean = target[:-10] if target.endswith(" (deleted)") else target
            if (
                clean == "/tmp/libtpu_lockfile"
                or clean.startswith("/dev/accel")
                or (
                    include_vfio
                    and clean.startswith("/dev/vfio/")
                    and os.path.basename(clean) != "vfio"
                )
            ):
                holders.add(pid)
                break
    return sorted(holders)


def _release_tpu_lock():
    include_vfio = _has_tpu_hardware()
    protected_pids, _ = _protected_pids_and_pgids()
    stopped_tpu = []
    for pid in _tpu_lock_holders(include_vfio=include_vfio):
        if pid in protected_pids:
            continue
        if _kill_pid(pid):
            stopped_tpu.append(pid)
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        remaining = _tpu_lock_holders(include_vfio=include_vfio)
        if not remaining or all(p in protected_pids for p in remaining):
            break
        time.sleep(0.15)
    if not _tpu_lock_holders(include_vfio=include_vfio) and os.path.lexists("/tmp/libtpu_lockfile"):
        try:
            os.unlink("/tmp/libtpu_lockfile")
        except OSError:
            pass
    return stopped_tpu


def _main():
    candidates = []
    if os.path.isfile(PID_FILE):
        try:
            with open(PID_FILE, "r", encoding="utf-8") as fh:
                pid = int(fh.read().strip())
            if pid > 1 and _pid_looks_like_managed_engine(pid):
                candidates.append(pid)
        except Exception:
            pass
        try:
            os.unlink(PID_FILE)
        except OSError:
            pass

    for pid in _find_pids_on_port(REMOTE_PORT):
        if pid not in candidates:
            candidates.append(pid)

    stopped = []
    for pid in candidates:
        if _kill_pid(pid):
            stopped.append(pid)

    for pid in _release_tpu_lock():
        if pid not in stopped:
            stopped.append(pid)

    if os.path.isfile(KEY_FILE):
        try:
            os.unlink(KEY_FILE)
        except OSError:
            pass

    print(
        json.dumps({"stopped_pids": stopped, "remote_port": REMOTE_PORT}, separators=(",", ":")),
        flush=True,
    )


_main()
"##;

const REMOTE_VITALS_PYTHON_SCRIPT: &str = r##"import glob
import json
import os
import shutil
import subprocess

WORK_DIR = "/tmp/ai-personas-colab"
PID_FILE = os.path.join(WORK_DIR, "server.pid")


def _pid_alive(pid):
    if pid <= 1:
        return False
    try:
        reaped_pid, _ = os.waitpid(pid, os.WNOHANG)
        if reaped_pid == pid:
            return False
    except (ChildProcessError, OSError):
        pass
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        pass
    except OSError:
        return False
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as fh:
            stat_txt = fh.read()
        rparen = stat_txt.rfind(")")
        if rparen != -1:
            rest = stat_txt[rparen + 1 :].lstrip()
            if rest and rest[0] in ("Z", "X", "x"):
                return False
    except FileNotFoundError:
        return False
    except OSError:
        pass
    return True


def _has_google_tpu_pci():
    for vpath in glob.glob("/sys/bus/pci/devices/*/vendor"):
        try:
            with open(vpath, "r", encoding="utf-8") as fh:
                if fh.read().strip().lower() == "0x1ae0":
                    return True
        except OSError:
            continue
    return False


def _detect_tpu_hardware(has_nvidia_gpu=False):
    if has_nvidia_gpu:
        return False
    if glob.glob("/dev/accel*"):
        return True
    if (
        os.environ.get("TPU_NAME")
        or os.environ.get("COLAB_TPU_ADDR")
        or os.environ.get("TPU_ACCELERATOR_TYPE")
        or os.environ.get("PJRT_DEVICE", "").upper() == "TPU"
    ):
        return True
    if _has_google_tpu_pci():
        return True
    vfio_devs = [p for p in glob.glob("/dev/vfio/*") if os.path.basename(p) != "vfio"]
    if vfio_devs:
        return True
    return False


def _main():
    out = {
        "gpu_name": None,
        "vram_used_gb": None,
        "vram_total_gb": None,
        "gpu_util_pct": None,
        "gpu_temp_c": None,
        "driver_version": None,
        "gpus": [],
        "tpu_detected": False,
        "cpu_cores": os.cpu_count(),
        "ram_total_gb": None,
        "ram_available_gb": None,
        "ram_used_gb": None,
        "load_1m": None,
        "load_5m": None,
        "load_15m": None,
        "tmp_free_gb": None,
        "tmp_total_gb": None,
        "server_pid": None,
        "server_alive": False,
    }

    try:
        res = subprocess.run(
            [
                "nvidia-smi",
                "--query-gpu=name,memory.used,memory.total,utilization.gpu,temperature.gpu,driver_version",
                "--format=csv,noheader,nounits",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=10,
        )
        if res.returncode == 0 and res.stdout.strip():
            used_mib = 0.0
            total_mib = 0.0
            for idx, ln in enumerate(res.stdout.splitlines()):
                parts = [p.strip() for p in ln.split(",")]
                if len(parts) < 6:
                    continue
                def _f(v):
                    try:
                        return float(v)
                    except ValueError:
                        return None
                u = _f(parts[1])
                t = _f(parts[2])
                util = _f(parts[3])
                temp = _f(parts[4])
                if u is not None:
                    used_mib += u
                if t is not None:
                    total_mib += t
                out["gpus"].append(
                    {
                        "name": parts[0],
                        "vram_used_gb": round(u / 1024.0, 2) if u is not None else None,
                        "vram_total_gb": round(t / 1024.0, 2) if t is not None else None,
                        "gpu_util_pct": util,
                        "gpu_temp_c": temp,
                        "driver_version": parts[5] or None,
                    }
                )
                if idx == 0:
                    out["gpu_name"] = parts[0] or None
                    out["gpu_util_pct"] = util
                    out["gpu_temp_c"] = temp
                    out["driver_version"] = parts[5] or None
            if total_mib > 0.0:
                out["vram_total_gb"] = round(total_mib / 1024.0, 2)
                out["vram_used_gb"] = round(used_mib / 1024.0, 2)
    except Exception:
        pass

    out["tpu_detected"] = _detect_tpu_hardware(
        has_nvidia_gpu=bool(out["gpu_name"] or out["gpus"])
    )

    try:
        mem_total_kb = None
        mem_avail_kb = None
        with open("/proc/meminfo", "r", encoding="utf-8") as fh:
            for ln in fh:
                if ln.startswith("MemTotal:"):
                    mem_total_kb = int(ln.split()[1])
                elif ln.startswith("MemAvailable:"):
                    mem_avail_kb = int(ln.split()[1])
        if mem_total_kb is not None:
            out["ram_total_gb"] = round(mem_total_kb / (1024.0 * 1024.0), 2)
        if mem_avail_kb is not None:
            out["ram_available_gb"] = round(mem_avail_kb / (1024.0 * 1024.0), 2)
        if mem_total_kb is not None and mem_avail_kb is not None:
            out["ram_used_gb"] = round(
                max(mem_total_kb - mem_avail_kb, 0) / (1024.0 * 1024.0), 2
            )
    except Exception:
        pass

    try:
        l1, l5, l15 = os.getloadavg()
        out["load_1m"] = round(l1, 2)
        out["load_5m"] = round(l5, 2)
        out["load_15m"] = round(l15, 2)
    except Exception:
        pass

    try:
        du = shutil.disk_usage("/tmp")
        out["tmp_free_gb"] = round(du.free / (1024.0 * 1024.0 * 1024.0), 2)
        out["tmp_total_gb"] = round(du.total / (1024.0 * 1024.0 * 1024.0), 2)
    except Exception:
        pass

    try:
        if os.path.isfile(PID_FILE):
            with open(PID_FILE, "r", encoding="utf-8") as fh:
                pid = int(fh.read().strip())
            out["server_pid"] = pid
            out["server_alive"] = _pid_alive(pid)
    except Exception:
        pass

    print(json.dumps(out, separators=(",", ":")), flush=True)


_main()
"##;

const REMOTE_PROBE_PYTHON_TEMPLATE: &str = r##"import base64
import hashlib
import http.client
import json
import os
import time

_CFG = json.loads(base64.b64decode("__PROBE_B64__").decode("utf-8"))
WORK_DIR = "/tmp/ai-personas-colab"
KEY_FILE = os.path.join(WORK_DIR, "server.key")
PID_FILE = os.path.join(WORK_DIR, "server.pid")
_TOTAL_BUDGET_SECS = 8.0
_MAX_REQ_TIMEOUT_SECS = 3.5


def _probe_get(port, path, headers, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0.1:
        return None, b""
    timeout = min(_MAX_REQ_TIMEOUT_SECS, max(0.5, remaining))
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    try:
        conn.request("GET", path, headers=headers or {})
        resp = conn.getresponse()
        chunks = []
        total = 0
        while total < 2097152:
            rem = deadline - time.monotonic()
            if rem <= 0.0:
                return None, b""
            sock = getattr(conn, "sock", None)
            if sock is None:
                fp = getattr(resp, "fp", None)
                raw = getattr(fp, "raw", None)
                sock = getattr(raw, "_sock", None)
            if sock is not None:
                try:
                    sock.settimeout(min(_MAX_REQ_TIMEOUT_SECS, max(0.2, rem)))
                except OSError:
                    pass
            chunk = resp.read(min(65536, 2097152 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
        return resp.status, b"".join(chunks)
    except Exception:
        return None, b""
    finally:
        try:
            conn.close()
        except Exception:
            pass


def _main():
    deadline = time.monotonic() + _TOTAL_BUDGET_SECS
    out = {
        "alive": False,
        "health_ok": False,
        "model_match": False,
        "key_match": False,
        "remote_pid": None,
    }
    try:
        if os.path.isfile(PID_FILE):
            with open(PID_FILE, "r", encoding="utf-8") as pf:
                out["remote_pid"] = int(pf.read().strip())
    except Exception:
        pass

    rkey = None
    try:
        if os.path.isfile(KEY_FILE):
            with open(KEY_FILE, "r", encoding="utf-8") as kf:
                for ln in kf.read(4096).splitlines():
                    s = ln.strip()
                    if s and not s.startswith("#"):
                        rkey = s
                        break
    except Exception:
        pass

    if not rkey:
        print(json.dumps(out, separators=(",", ":")), flush=True)
        return

    actual_sha = hashlib.sha256(rkey.encode("utf-8")).hexdigest().lower()
    expected_sha = str(_CFG.get("api_key_sha256") or "").lower()
    out["key_match"] = bool(expected_sha and actual_sha == expected_sha)
    if not out["key_match"]:
        print(json.dumps(out, separators=(",", ":")), flush=True)
        return

    port = int(_CFG["remote_port"])
    expected_model = str(_CFG.get("expected_model_id") or "").strip()

    # 1. Verify /health == 200 (or Ollama root / == 200 when /health returns 404).
    health_status, _ = _probe_get(port, "/health", None, deadline)
    health_ok = health_status == 200
    if not health_ok and health_status == 404:
        root_status, root_body = _probe_get(port, "/", None, deadline)
        if root_status == 200 and b"ollama" in root_body.lower():
            health_ok = True

    out["health_ok"] = health_ok
    if not health_ok:
        print(json.dumps(out, separators=(",", ":")), flush=True)
        return

    # 2. Verify authenticated /v1/models == 200 with a valid non-empty JSON data array.
    models_status, body = _probe_get(
        port, "/v1/models", {"Authorization": "Bearer " + rkey}, deadline
    )
    if models_status == 200 and body:
        try:
            data = json.loads(body.decode("utf-8", errors="replace"))
        except Exception:
            data = None
        arr = data.get("data") if isinstance(data, dict) else None
        if isinstance(arr, list) and arr:
            ids = [
                str(item.get("id")).strip()
                for item in arr
                if isinstance(item, dict)
                and isinstance(item.get("id"), str)
                and item.get("id").strip()
            ]
            if ids:
                out["alive"] = True
                def _norm_model(name):
                    s = name.strip().lower()
                    return s[:-7] if s.endswith(":latest") else s
                exp_norm = _norm_model(expected_model) if expected_model else ""
                out["model_match"] = bool(
                    expected_model
                    and any(
                        m == expected_model
                        or m.lower() == expected_model.lower()
                        or _norm_model(m) == exp_norm
                        for m in ids
                    )
                )

    print(json.dumps(out, separators=(",", ":")), flush=True)


_main()
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_t4_spec(high_mem: bool, parallel_slots: u32) -> RemoteServerLaunchSpec {
        RemoteServerLaunchSpec {
            engine: ColabServingEngine::LlamaServer,
            accelerator: ColabAccelerator::T4,
            high_mem,
            model_id: "qwen3.5-9b-q4km".to_owned(),
            hf_repo: "bartowski/Qwen_Qwen3.5-9B-GGUF".to_owned(),
            hf_file: Some("Qwen_Qwen3.5-9B-Q4_K_M.gguf".to_owned()),
            hf_extra_files: Vec::new(),
            sha256: None,
            remote_port: 8080,
            api_key: "test-key-1234567890".to_owned(),
            ctx_size: 65536,
            parallel_slots,
            hf_token: None,
        }
    }

    #[test]
    fn bootstrap_script_scales_cache_ram_mib_for_two_slot_t4() {
        let script = build_bootstrap_python_script(&sample_t4_spec(false, 2))
            .expect("bootstrap script builds cleanly");
        assert!(script.contains("def compute_cache_ram_mib(use_gpu, auto_fit, try_slots=4):"));
        assert!(script.contains("cache_ram_mib = compute_cache_ram_mib(use_gpu, auto_fit, try_slots)"));
        assert!(
            script.contains("min(2560, max(1024, ((avail_mib - 4096) // 2) // 256 * 256))")
        );

        // When python3 is available, validate full script syntax and execute the
        // extracted compute_cache_ram_mib helper across T4 / High-RAM / MemAvailable cases.
        let harness = r#"
import builtins, io, sys, textwrap
script = sys.stdin.read()
compile(script, "bootstrap.py", "exec")
marker = "    def compute_cache_ram_mib(use_gpu, auto_fit, try_slots=4):"
start = script.index(marker)
lines = script[start:].splitlines()
body = [lines[0]]
for ln in lines[1:]:
    if ln.strip() == "" or ln.startswith("        "):
        body.append(ln)
    else:
        break
src = textwrap.dedent("\n".join(body))

def run_case(ram_gb, high_mem, avail_kb, use_gpu, auto_fit, try_slots):
    real_open = builtins.open
    def fake_open(path, *args, **kwargs):
        if path == "/proc/meminfo":
            if avail_kb is None:
                raise OSError("unavailable")
            return io.StringIO(f"MemTotal: 13280000 kB\nMemAvailable: {avail_kb} kB\n")
        return real_open(path, *args, **kwargs)
    ns = {"ram_gb": ram_gb, "_SPEC": {"high_mem": high_mem}, "model_size_gb": 5.5, "open": fake_open}
    exec(src, ns)
    fn = ns["compute_cache_ram_mib"]
    return fn(use_gpu, auto_fit) if try_slots == "OMIT" else fn(use_gpu, auto_fit, try_slots)

# Standard 12.7 GiB T4, <=2 slots, ample MemAvailable (~10.5 GiB) -> 2560 MiB
assert run_case(12.7, False, 10500 * 1024, True, False, 2) == 2560
assert run_case(12.7, False, 10500 * 1024, True, False, 1) == 2560
# Standard 12.7 GiB T4, 2 slots, moderate MemAvailable (8 GiB) -> 2048 MiB
assert run_case(12.7, False, 8192 * 1024, True, False, 2) == 2048
# Standard 12.7 GiB T4, 2 slots, tight MemAvailable (5 GiB) -> clamped to 1024 MiB
assert run_case(12.7, False, 5120 * 1024, True, False, 2) == 1024
# Standard 12.7 GiB T4, 4 slots or omitted try_slots -> stays at 1024 MiB
assert run_case(12.7, False, 10500 * 1024, True, False, 4) == 1024
assert run_case(12.7, False, 10500 * 1024, True, False, "OMIT") == 1024
# Standard 12.7 GiB T4, 2 slots, unreadable /proc/meminfo falls back safely -> 2560 MiB
assert run_case(12.7, False, None, True, False, 2) == 2560
# High-RAM (>=24 GB and 51 GB) sizing preserved
assert run_case(24.0, True, 20000 * 1024, True, False, 2) == 8448
assert run_case(51.0, True, 45000 * 1024, True, False, 4) == 25088
"#;

        if let Ok(mut child) = std::process::Command::new("python3")
            .arg("-c")
            .arg(harness)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(script.as_bytes()).expect("write script");
            }
            let output = child.wait_with_output().expect("wait python3");
            assert!(
                output.status.success(),
                "python3 verification failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn sample_tpu_sglang_jax_spec(accel: ColabAccelerator) -> RemoteServerLaunchSpec {
        RemoteServerLaunchSpec {
            engine: ColabServingEngine::SglangJax,
            accelerator: accel,
            high_mem: false,
            model_id: "Qwen/Qwen3-8B".to_owned(),
            hf_repo: "Qwen/Qwen3-8B".to_owned(),
            hf_file: None,
            hf_extra_files: Vec::new(),
            sha256: None,
            remote_port: 18081,
            api_key: "secret-sglang-key-abcdef0123456789".to_owned(),
            ctx_size: 16384,
            parallel_slots: 4,
            hf_token: None,
        }
    }

    #[test]
    fn sglang_and_sglang_jax_launch_args_are_safe_and_bounded() {
        let script_v5 = build_bootstrap_python_script(&sample_tpu_sglang_jax_spec(
            ColabAccelerator::TpuV5e1,
        ))
        .expect("bootstrap script for TPU v5e-1 builds cleanly");

        // 1. No unconditional --trust-remote-code (must be gated by allow_trust_remote_code).
        assert!(script_v5.contains("if allow_trust_remote_code and sj_flags.get(\"trust_remote_code\"):"));
        assert!(!script_v5.contains("if sj_flags.get(\"trust_remote_code\"):\n            cmd.append(\"--trust-remote-code\")"));

        // 2. API key is NEVER passed in CLI argv for SGLang or SGLang-JAX.
        assert!(!script_v5.contains("cmd.extend([\"--api-key\", api_key])"));
        assert!(script_v5.contains("def _write_sglang_auth_launcher():"));
        assert!(script_v5.contains("env[\"SGLANG_API_KEY\"] = api_key"));
        assert!(script_v5.contains("env[\"AI_PERSONAS_SGLANG_KEY_FILE\"] = KEY_FILE"));

        // 3. TPU v5e-1 FP8 KV cache guard: strictly V6E1 only.
        assert!(!script_v5.contains("accel in (\"V6E1\", \"V5E1\")"));
        assert!(script_v5.contains("accel == \"V6E1\""));

        // 4. Cold-boot retry hard caps present across SGLang, vLLM-TPU, and SGLang-JAX.
        assert!(script_v5.contains("max_sglang_attempts = 5"));
        assert!(script_v5.contains("max_vllm_tpu_attempts = 4"));
        assert!(script_v5.contains("max_sglang_jax_attempts = 4"));

        // 5. Concurrent bootstrap-step log uses unique per-call temp file, not shared bootstrap-step.log.
        assert!(!script_v5.contains("os.path.join(WORK_DIR, \"bootstrap-step.log\")"));
        assert!(script_v5.contains("bootstrap-step-{os.getpid()}-{threading.get_ident()}-"));

        // 6. When python3 is available, compile full script and test _SafeHfRedirectHandler
        //    and SGLang-JAX TPU v5e-1 vs v6e-1 FP8 KV selection.
        let harness = r#"
import base64, io, json, sys, urllib.error, urllib.parse, urllib.request
script = sys.stdin.read()
compile(script, "bootstrap.py", "exec")

# Verify embedded _SPEC defaults trust_remote_code to False unless opted in.
marker = '_SPEC = json.loads(base64.b64decode("'
s = script.index(marker) + len(marker)
e = script.index('"', s)
spec = json.loads(base64.b64decode(script[s:e]).decode("utf-8"))
assert spec["accelerator"] == "V5E1"
assert spec["trust_remote_code"] is False

# Extract _is_hf_https_url and _SafeHfRedirectHandler and test HTTPS enforcement.
fn_start = script.index("def _is_hf_https_url(url):")
fn_end = script.index("_URL_OPENER = urllib.request.build_opener")
ns = {"urllib": urllib}
exec(script[fn_start:fn_end], ns)
handler = ns["_SafeHfRedirectHandler"]()

req = urllib.request.Request(
    "https://huggingface.co/org/repo/resolve/main/model.gguf",
    headers={"Authorization": "Bearer hf_secret_token"},
)
# Non-HTTPS redirects (http://, file://) MUST raise HTTPError.
for bad_url in ("http://huggingface.co/model.gguf", "http://169.254.169.254/latest", "file:///etc/passwd"):
    try:
        handler.redirect_request(req, io.BytesIO(), 302, "Found", {}, bad_url)
        raise AssertionError(f"Expected non-HTTPS redirect rejection for {bad_url}")
    except urllib.error.HTTPError as err:
        assert "non-HTTPS" in str(err.reason)

# Cross-host HTTPS redirect MUST strip Authorization header.
cdn_req = handler.redirect_request(
    req, io.BytesIO(), 302, "Found", {}, "https://cdn-lfs.example.com/blob"
)
assert cdn_req is not None
assert cdn_req.get_header("Authorization") is None
assert "Authorization" not in getattr(cdn_req, "unredirected_hdrs", {})

# Same-host Hugging Face HTTPS redirect preserves Authorization.
hf_req = handler.redirect_request(
    req, io.BytesIO(), 302, "Found", {}, "/org/repo/resolve/main/file2.gguf"
)
assert hf_req is not None
assert hf_req.get_header("Authorization") == "Bearer hf_secret_token"
"#;
        if let Ok(mut child) = std::process::Command::new("python3")
            .arg("-c")
            .arg(harness)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(script_v5.as_bytes()).expect("write script");
            }
            let output = child.wait_with_output().expect("wait python3");
            assert!(
                output.status.success(),
                "python3 verification failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn build_bootstrap_rejects_traversal_and_invalid_inputs() {
        let mut bad_repo = sample_t4_spec(false, 2);
        bad_repo.hf_repo = "../evil/repo".to_owned();
        assert!(build_bootstrap_python_script(&bad_repo).is_err());

        let mut bad_dash = sample_t4_spec(false, 2);
        bad_dash.model_id = "--evil-flag".to_owned();
        assert!(build_bootstrap_python_script(&bad_dash).is_err());

        let mut bad_file = sample_t4_spec(false, 2);
        bad_file.hf_file = Some("../secret.gguf".to_owned());
        assert!(build_bootstrap_python_script(&bad_file).is_err());

        let mut bad_key = sample_t4_spec(false, 2);
        bad_key.api_key = "key with spaces".to_owned();
        assert!(build_bootstrap_python_script(&bad_key).is_err());
    }

    #[test]
    fn parse_bootstrap_report_parses_marker_and_redacts_errors() {
        let valid = format!(
            "boot log line\n{READY_MARKER_PREFIX}{{\"engine\":\"vllm\",\"remote_pid\":42,\"remote_port\":18081,\"model_id\":\"qwen3\",\"ctx_size\":8192,\"parallel_slots\":2,\"tpu_detected\":false,\"gpu_name\":\"NVIDIA L4\",\"vram_gb\":24.0,\"driver_version\":\"550.0\",\"cpu_cores\":8,\"ram_gb\":53.0,\"fallback_note\":null}}\n"
        );
        let parsed = parse_bootstrap_report(&valid).expect("valid bootstrap marker parses");
        assert_eq!(parsed.remote_pid, 42);
        assert_eq!(parsed.remote_port, 18081);
        assert_eq!(parsed.model_id, "qwen3");

        let err = parse_bootstrap_report("fatal error without marker").expect_err("missing marker");
        assert!(err.contains("did not emit readiness marker"));
    }
}
