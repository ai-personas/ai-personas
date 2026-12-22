//! Remote GPU endpoint validation (`https://` or managed loopback `ssh -L` tunnel)
//! and live model capability probing (`ProviderCapabilityProbe`).

use crate::fabric::{now_unix_secs, FabricRegistry, ProbedCapability, StructuredOutputMode};
use sha2::{Digest, Sha256};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use url::Url;

/// Validate and normalize a remote OpenAI-compatible inference endpoint base URL.
///
/// Rules:
/// - Remote hosts MUST use `https://` (no cleartext remote HTTP).
/// - `http://` is permitted ONLY for loopback (`127.0.0.1`, `localhost`, `::1`),
///   such as a managed `ssh -L <local_port>:127.0.0.1:<remote_port>` tunnel.
/// - Credentials embedded in URL userinfo (`user:pass@host`) are rejected.
pub fn normalize_remote_endpoint_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("remote endpoint URL cannot be empty".to_owned());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid remote endpoint URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("remote endpoint URL must not embed credentials".to_owned());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "remote endpoint URL must specify a host".to_owned())?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        "http" => {
            return Err(format!(
                "remote host '{host}' requires https:// (use an ssh -L loopback tunnel for local HTTP)"
            ));
        }
        other => {
            return Err(format!(
                "unsupported remote endpoint scheme '{other}': expected https:// or loopback http://"
            ));
        }
    }
    Ok(trimmed.to_owned())
}

/// Deterministic SHA-256 hex digest of a normalized endpoint URL for capability cache keys.
pub fn endpoint_sha256(endpoint_base: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(endpoint_base.trim().as_bytes());
    hex::encode(hasher.finalize())
}

/// Managed SSH port-forward tunnel (`ssh -o BatchMode=yes -o ExitOnForwardFailure=yes -N -L ...`)
/// placed in its own process group so dropping the handle reaps the tunnel cleanly.
pub struct ManagedSshTunnel {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    child: Child,
}

impl ManagedSshTunnel {
    pub fn spawn(
        ssh_target: &str,
        local_port: u16,
        remote_port: u16,
    ) -> Result<Self, String> {
        let forward = format!("127.0.0.1:{local_port}:127.0.0.1:{remote_port}");
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
            "-N",
            "-L",
            &forward,
            ssh_target,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn ssh -L tunnel to {ssh_target}: {e}"))?;

        Ok(Self {
            local_port,
            remote_host: ssh_target.to_owned(),
            remote_port,
            child,
        })
    }

    pub fn local_endpoint_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_port)
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for ManagedSshTunnel {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let pid = self.child.id() as libc::pid_t;
            if pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Probe a remote or local OpenAI-compatible server (`/v1/models` + optional `/props` for `llama-server`)
/// and return zero-hardcoding `ProbedCapability` entries.
pub async fn probe_openai_compat_capabilities(
    client: &reqwest::Client,
    wire_profile_id: &str,
    endpoint_base: &str,
    bearer_token: Option<&str>,
) -> Result<Vec<ProbedCapability>, String> {
    let base = normalize_remote_endpoint_base(endpoint_base)?;
    let ep_hash = endpoint_sha256(&base);
    let now = now_unix_secs();

    // Optional llama.cpp `/props` check — never fails the probe if absent (vLLM / SGLang / Ollama).
    let mut props_req = client.get(format!("{base}/props"));
    if let Some(tok) = bearer_token.filter(|t| !t.trim().is_empty()) {
        props_req = props_req.bearer_auth(tok);
    }
    let is_llama_cpp = match props_req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(bytes) = resp.bytes().await {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    val.get("default_generation_settings").is_some()
                        || val.get("total_slots").is_some()
                } else {
                    false
                }
            } else {
                false
            }
        }
        _ => false,
    };

    let models_url = if base.ends_with("/v1") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };
    let mut req = client.get(&models_url);
    if let Some(tok) = bearer_token.filter(|t| !t.trim().is_empty()) {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("capability probe GET {models_url} failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "capability probe GET {models_url} returned HTTP {}",
            resp.status().as_u16()
        ));
    }
    let raw_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("capability probe body read failed: {e}"))?;
    let body: serde_json::Value = serde_json::from_slice(&raw_bytes)
        .map_err(|e| format!("capability probe invalid JSON: {e}"))?;
    let mut caps = Vec::new();
    if let Some(arr) = body.get("data").and_then(serde_json::Value::as_array) {
        for item in arr {
            let Some(id) = item.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let ctx = item
                .get("max_model_len")
                .or_else(|| item.get("context_length"))
                .or_else(|| item.pointer("/meta/n_ctx_train"))
                .and_then(serde_json::Value::as_u64);
            let max_out = item
                .get("max_output_tokens")
                .and_then(serde_json::Value::as_u64);
            let supports_thinking = id.to_ascii_lowercase().contains("reason")
                || id.to_ascii_lowercase().contains("think")
                || id.to_ascii_lowercase().contains("r1")
                || id.to_ascii_lowercase().contains("qwq");
            caps.push(ProbedCapability {
                wire_profile_id: wire_profile_id.to_owned(),
                endpoint_sha256: ep_hash.clone(),
                model_id: id.to_owned(),
                structured_output_mode: StructuredOutputMode::NativeJsonSchema,
                context_window: ctx,
                max_output_tokens: max_out,
                supports_thinking,
                supports_vision: false,
                is_llama_cpp,
                probed_unix: now,
            });
        }
    }
    Ok(caps)
}

pub const MIN_IDLE_PROBE_TTL_SECS: u64 = 90;
pub const DEFAULT_IDLE_PROBE_TTL_SECS: u64 = 180;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeGateBlock {
    ActiveStream { active_streams: usize },
    TtlNotElapsed { remaining_secs: u64, next_allowed_unix: u64 },
}

pub struct StreamGuard<'a> {
    gate: &'a IdleProbeGate,
}

impl Drop for StreamGuard<'_> {
    fn drop(&mut self) {
        self.gate.active_streams.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Streaming-safe probe gate ensuring background CLI/HTTP quota checks never contend with active turns.
pub struct IdleProbeGate {
    ttl_secs: u64,
    active_streams: AtomicUsize,
    last_probe_unix: AtomicU64,
}

impl IdleProbeGate {
    pub fn new(ttl_secs: u64) -> Self {
        Self {
            ttl_secs: ttl_secs.max(MIN_IDLE_PROBE_TTL_SECS),
            active_streams: AtomicUsize::new(0),
            last_probe_unix: AtomicU64::new(0),
        }
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }

    pub fn active_streams(&self) -> usize {
        self.active_streams.load(Ordering::Acquire)
    }

    pub fn begin_stream(&self) -> StreamGuard<'_> {
        self.active_streams.fetch_add(1, Ordering::AcqRel);
        StreamGuard { gate: self }
    }

    pub fn try_acquire_probe(&self, now_unix: u64) -> Result<(), ProbeGateBlock> {
        let active = self.active_streams.load(Ordering::Acquire);
        if active > 0 {
            return Err(ProbeGateBlock::ActiveStream { active_streams: active });
        }
        loop {
            let last = self.last_probe_unix.load(Ordering::Acquire);
            if last > 0 {
                let next_allowed = last.saturating_add(self.ttl_secs);
                if now_unix < next_allowed {
                    return Err(ProbeGateBlock::TtlNotElapsed {
                        remaining_secs: next_allowed - now_unix,
                        next_allowed_unix: next_allowed,
                    });
                }
            }
            let active_now = self.active_streams.load(Ordering::Acquire);
            if active_now > 0 {
                return Err(ProbeGateBlock::ActiveStream { active_streams: active_now });
            }
            if self
                .last_probe_unix
                .compare_exchange_weak(last, now_unix, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let active_after = self.active_streams.load(Ordering::Acquire);
                if active_after > 0 {
                    let _ = self.last_probe_unix.compare_exchange(
                        now_unix,
                        last,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                    return Err(ProbeGateBlock::ActiveStream {
                        active_streams: active_after,
                    });
                }
                return Ok(());
            }
        }
    }
}

impl Default for IdleProbeGate {
    fn default() -> Self {
        Self::new(DEFAULT_IDLE_PROBE_TTL_SECS)
    }
}

pub fn endpoint_models_url(normalized_base: &str) -> String {
    if normalized_base.ends_with("/v1") || normalized_base.ends_with("/v1beta") {
        format!("{normalized_base}/models")
    } else {
        format!("{normalized_base}/v1/models")
    }
}

pub fn parse_endpoint_models_json(body: &serde_json::Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(arr) = body.get("data").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(id) = item
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !out.iter().any(|e: &String| e == id) {
                    out.push(id.to_owned());
                }
            }
        }
        return Ok(out);
    }
    if let Some(arr) = body.get("models").and_then(serde_json::Value::as_array) {
        for item in arr {
            if let Some(name) = item
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !out.iter().any(|e: &String| e == name) {
                    out.push(name.to_owned());
                }
            }
        }
        return Ok(out);
    }
    Err("endpoint models response missing OpenAI 'data' array or Gemini 'models' array".to_owned())
}

pub async fn discover_endpoint_models(
    client: &reqwest::Client,
    base_url: &str,
    bearer: Option<&str>,
) -> Result<Vec<String>, String> {
    let base = normalize_remote_endpoint_base(base_url)?;
    let models_url = endpoint_models_url(&base);
    let mut req = client.get(&models_url);
    if let Some(tok) = bearer.map(str::trim).filter(|t| !t.is_empty()) {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("model discovery GET {models_url} failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "model discovery GET {models_url} returned HTTP {}",
            resp.status().as_u16()
        ));
    }
    let raw_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("model discovery body read failed: {e}"))?;
    let body: serde_json::Value = serde_json::from_slice(&raw_bytes)
        .map_err(|e| format!("model discovery invalid JSON: {e}"))?;
    parse_endpoint_models_json(&body)
}

pub fn store_discovered_models(
    registry: &FabricRegistry,
    wire_profile_id: &str,
    endpoint_base: &str,
    model_ids: &[String],
    now_unix: u64,
) -> Result<usize, String> {
    let base = normalize_remote_endpoint_base(endpoint_base)?;
    let ep_hash = endpoint_sha256(&base);
    let mut stored = 0usize;
    for raw_id in model_ids {
        let model_id = raw_id.trim();
        if model_id.is_empty() {
            continue;
        }
        let mut cap = registry
            .get_probed_capability(wire_profile_id, &ep_hash, model_id)?
            .unwrap_or_else(|| {
                let lower = model_id.to_ascii_lowercase();
                ProbedCapability {
                    wire_profile_id: wire_profile_id.to_owned(),
                    endpoint_sha256: ep_hash.clone(),
                    model_id: model_id.to_owned(),
                    structured_output_mode: StructuredOutputMode::NativeJsonSchema,
                    context_window: None,
                    max_output_tokens: None,
                    supports_thinking: lower.contains("reason")
                        || lower.contains("think")
                        || lower.contains("r1")
                        || lower.contains("qwq")
                        || lower.contains("neon"),
                    supports_vision: false,
                    is_llama_cpp: false,
                    probed_unix: now_unix,
                }
            });
        cap.probed_unix = now_unix;
        registry.upsert_probed_capability(&cap)?;
        stored += 1;
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_and_gemini_models_and_enforces_idle_gate() {
        let oa = serde_json::json!({"data": [{"id": "qwen3-32b"}, {"id": "qwen3-32b"}]});
        assert_eq!(parse_endpoint_models_json(&oa).unwrap(), vec!["qwen3-32b"]);
        let gm = serde_json::json!({"models": [{"name": "models/gemini-4-neon"}]});
        assert_eq!(parse_endpoint_models_json(&gm).unwrap(), vec!["models/gemini-4-neon"]);

        let gate = IdleProbeGate::new(30);
        assert_eq!(gate.ttl_secs(), MIN_IDLE_PROBE_TTL_SECS);
        let guard = gate.begin_stream();
        assert!(matches!(
            gate.try_acquire_probe(1000),
            Err(ProbeGateBlock::ActiveStream { active_streams: 1 })
        ));
        drop(guard);
        assert_eq!(gate.try_acquire_probe(1000), Ok(()));
        assert!(matches!(
            gate.try_acquire_probe(1050),
            Err(ProbeGateBlock::TtlNotElapsed { .. })
        ));
        assert_eq!(gate.try_acquire_probe(1090), Ok(()));
    }

    #[test]
    fn idle_probe_gate_handles_overlapping_streams_and_concurrent_threads() {
        use std::sync::Arc;
        let gate = Arc::new(IdleProbeGate::default());
        assert_eq!(gate.ttl_secs(), DEFAULT_IDLE_PROBE_TTL_SECS);
        let g1 = gate.begin_stream();
        let g2 = gate.begin_stream();
        assert_eq!(gate.active_streams(), 2);
        drop(g1);
        assert_eq!(
            gate.try_acquire_probe(2_000),
            Err(ProbeGateBlock::ActiveStream { active_streams: 1 })
        );
        drop(g2);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let g = Arc::clone(&gate);
            handles.push(std::thread::spawn(move || g.try_acquire_probe(2_000)));
        }
        let winners = handles.into_iter().filter_map(|h| h.join().unwrap().ok()).count();
        assert_eq!(winners, 1);
    }
}
