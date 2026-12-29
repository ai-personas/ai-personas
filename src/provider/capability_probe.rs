//! Remote GPU endpoint validation (`https://` or managed loopback `ssh -L` tunnel)
//! and live model capability probing (`ProviderCapabilityProbe`).

use crate::fabric::{now_unix_secs, FabricRegistry, ProbedCapability, StructuredOutputMode};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use url::{Host, Url};

const MAX_PROPS_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn is_explicit_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(v4) => *v4 == Ipv4Addr::LOCALHOST,
        Host::Ipv6(v6) => *v6 == Ipv6Addr::LOCALHOST,
    }
}

fn is_blocked_remote_endpoint_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            v4.is_unspecified()
                || oct[0] == 0
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || oct[0] >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            let is_ipv4_mapped = v6.to_ipv4_mapped().is_some();
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || is_link_local
                || is_ipv4_mapped
        }
    }
}

/// Validate and normalize a remote OpenAI-compatible inference endpoint base URL.
///
/// Rules:
/// - Remote hosts MUST use `https://` (no cleartext remote HTTP).
/// - `http://` is permitted ONLY for explicit loopback (`127.0.0.1`, `localhost`, `[::1]`),
///   such as a managed `ssh -L <local_port>:127.0.0.1:<remote_port>` tunnel.
/// - Credentials embedded in URL userinfo (`user:pass@host`), `?query` strings, and
///   `#fragment` components are rejected.
/// - Cloud metadata/link-local (`169.254.0.0/16`, `fe80::/10`), unspecified (`0.0.0.0`/`::`),
///   non-standard loopback (`127.0.0.2`), IPv4-mapped IPv6 (`[::ffff:127.0.0.1]`), multicast,
///   broadcast, and cloud metadata hostnames are rejected (while operator-configured self-hosted
///   HTTPS LAN/VPC endpoints remain allowed).
/// - Returns a canonicalized URL (lowercase scheme/host, no trailing `/`).
pub fn normalize_remote_endpoint_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("remote endpoint URL cannot be empty".to_owned());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid remote endpoint URL: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("remote endpoint URL must not embed credentials".to_owned());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("remote endpoint URL must not contain a query string or fragment".to_owned());
    }
    let host = parsed
        .host()
        .ok_or_else(|| "remote endpoint URL must specify a host".to_owned())?;
    let host_str = parsed.host_str().unwrap_or_default();
    let is_loopback = is_explicit_loopback_host(&host);
    if !is_loopback {
        match &host {
            Host::Ipv4(v4) if is_blocked_remote_endpoint_ip(IpAddr::V4(*v4)) => {
                return Err(format!(
                    "remote endpoint IP '{v4}' is in a blocked link-local, loopback, or unspecified range"
                ));
            }
            Host::Ipv6(v6) if is_blocked_remote_endpoint_ip(IpAddr::V6(*v6)) => {
                return Err(format!(
                    "remote endpoint IPv6 '[{v6}]' is in a blocked link-local, IPv4-mapped, or unspecified range"
                ));
            }
            Host::Domain(domain) => {
                let clean = domain.trim_end_matches('.');
                if clean.is_empty()
                    || clean.eq_ignore_ascii_case("metadata.google.internal")
                    || clean.eq_ignore_ascii_case("metadata.goog")
                    || clean.eq_ignore_ascii_case("metadata")
                    || clean
                        .get(clean.len().saturating_sub(".localhost".len())..)
                        .is_some_and(|s| s.eq_ignore_ascii_case(".localhost"))
                {
                    return Err(format!(
                        "remote endpoint host '{domain}' is blocked for SSRF protection"
                    ));
                }
                if clean
                    .parse::<IpAddr>()
                    .is_ok_and(is_blocked_remote_endpoint_ip)
                {
                    return Err(format!(
                        "remote endpoint IP '{clean}' is in a blocked link-local, loopback, or unspecified range"
                    ));
                }
            }
            Host::Ipv4(_) | Host::Ipv6(_) => {}
        }
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        "http" => {
            return Err(format!(
                "remote host '{host_str}' requires https:// (use an ssh -L loopback tunnel for local HTTP)"
            ));
        }
        other => {
            return Err(format!(
                "unsupported remote endpoint scheme '{other}': expected https:// or loopback http://"
            ));
        }
    }
    Ok(parsed.as_str().trim_end_matches('/').to_owned())
}

/// Deterministic SHA-256 hex digest of a normalized endpoint URL for capability cache keys.
pub fn endpoint_sha256(endpoint_base: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(endpoint_base.trim().as_bytes());
    hex::encode(hasher.finalize())
}

fn validate_ssh_target(ssh_target: &str) -> Result<(), String> {
    if ssh_target.is_empty() || ssh_target.len() > 255 {
        return Err("SSH target must be 1..=255 bytes".to_owned());
    }
    if ssh_target.starts_with('-') {
        return Err("SSH target must not start with '-'".to_owned());
    }
    if !ssh_target
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'@' | b':' | b'[' | b']'))
    {
        return Err("SSH target contains disallowed characters".to_owned());
    }
    if let Some((user, host)) = ssh_target.split_once('@') {
        if user.is_empty()
            || host.is_empty()
            || host.contains('@')
            || host.starts_with('-')
            || user.starts_with('-')
        {
            return Err("SSH target user@host syntax is invalid".to_owned());
        }
    }
    Ok(())
}

/// Managed SSH port-forward tunnel (`ssh -o BatchMode=yes -o ExitOnForwardFailure=yes -N -L ...`)
/// placed in its own process group so dropping the handle reaps the tunnel cleanly.
pub struct ManagedSshTunnel {
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    child: Child,
    exited: bool,
}

impl ManagedSshTunnel {
    pub fn spawn(
        ssh_target: &str,
        local_port: u16,
        remote_port: u16,
    ) -> Result<Self, String> {
        validate_ssh_target(ssh_target)?;
        if local_port == 0 || remote_port == 0 {
            return Err("SSH tunnel local_port and remote_port must be non-zero".to_owned());
        }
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
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "ProxyCommand=none",
            "-N",
            "-L",
            &forward,
            "--",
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
            exited: false,
        })
    }

    pub fn local_endpoint_base(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_port)
    }

    pub fn is_alive(&mut self) -> bool {
        if self.exited {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => {
                self.exited = true;
                false
            }
            Err(_) => false,
        }
    }
}

impl Drop for ManagedSshTunnel {
    fn drop(&mut self) {
        if self.exited {
            return;
        }
        // Reap first if already exited so we never send SIGTERM to a recycled PID.
        if let Ok(Some(_)) = self.child.try_wait() {
            self.exited = true;
            return;
        }
        #[cfg(unix)]
        {
            if let Some(pid) = libc::pid_t::try_from(self.child.id())
                .ok()
                .filter(|&p| p > 0)
            {
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.exited = true;
    }
}

async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length().filter(|&len| len > max_bytes as u64) {
        return Err(format!(
            "{context} response exceeded size limit ({len} > {max_bytes} bytes)"
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("{context} body read failed: {e}"))?
    {
        let next_len = buf
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| format!("{context} response size overflow"))?;
        if next_len > max_bytes {
            return Err(format!(
                "{context} response exceeded size limit (> {max_bytes} bytes)"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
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
    let is_loopback = Url::parse(&base)
        .ok()
        .is_some_and(|u| u.host().is_some_and(|h| is_explicit_loopback_host(&h)));
    let ep_hash = endpoint_sha256(&base);
    let now = now_unix_secs();

    // Optional llama.cpp `/props` check — probe root origin (strip `/v1` suffix) so
    // `https://host/v1` checks `https://host/props` rather than `/v1/props`.
    // Only forward bearer credentials to speculative `/props` on explicit loopback endpoints.
    let props_origin = base.trim_end_matches('/').strip_suffix("/v1").unwrap_or(&base);
    let mut props_req = client.get(format!("{props_origin}/props"));
    if let Some(tok) = bearer_token.filter(|t| is_loopback && !t.trim().is_empty()) {
        props_req = props_req.bearer_auth(tok);
    }
    let is_llama_cpp = match props_req.send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(bytes) =
                read_bounded_body(resp, MAX_PROPS_RESPONSE_BYTES, "capability probe /props").await
            {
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
    let raw_bytes = read_bounded_body(resp, MAX_PROBE_RESPONSE_BYTES, "capability probe").await?;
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
            let lower = id.to_ascii_lowercase();
            let supports_thinking = lower.contains("reason")
                || lower.contains("think")
                || lower.contains("r1")
                || lower.contains("qwq");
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
    let raw_bytes = read_bounded_body(resp, MAX_PROBE_RESPONSE_BYTES, "model discovery").await?;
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
    fn normalize_remote_endpoint_rejects_ssrf_query_fragment_and_canonicalizes() {
        // Canonicalization: uppercase scheme/host and trailing slashes normalize idempotently.
        for (raw, expected) in [
            ("HTTPS://INFERENCE.EXAMPLE.COM/v1/", "https://inference.example.com/v1"),
            ("HTTP://LOCALHOST:8080/", "http://localhost:8080"),
            ("http://127.0.0.1:18080/v1/", "http://127.0.0.1:18080/v1"),
            ("http://[::1]:18080/", "http://[::1]:18080"),
            ("https://example.com", "https://example.com"),
        ] {
            let norm = normalize_remote_endpoint_base(raw).expect(raw);
            assert_eq!(norm, expected);
            assert_eq!(normalize_remote_endpoint_base(&norm).as_deref(), Ok(expected));
        }

        // SSRF & URL tampering rejections: query, fragment, link-local, metadata, private,
        // unspecified, IPv4-mapped IPv6, credentials, and cleartext remote HTTP.
        for bad in [
            "https://inference.example.com/v1?api_key=leak",
            "https://inference.example.com/v1#frag",
            "http://127.0.0.1:8080?x=1",
            "http://127.0.0.1:8080#x",
            "https://169.254.169.254/latest/meta-data",
            "http://169.254.169.254/latest/meta-data",
            "https://[fe80::1]/v1",
            "https://[::ffff:127.0.0.1]/v1",
            "http://[::ffff:127.0.0.1]:8080",
            "https://[::ffff:169.254.169.254]/v1",
            "https://[::ffff:10.0.0.1]/v1",
            "https://127.0.0.2/v1",
            "http://10.0.0.1/v1",
            "https://0.0.0.0/v1",
            "https://[::]/v1",
            "https://metadata.google.internal/computeMetadata/v1",
            "https://user:pass@inference.example.com/v1",
            "http://inference.example.com/v1",
            "ftp://inference.example.com/v1",
        ] {
            assert!(
                normalize_remote_endpoint_base(bad).is_err(),
                "expected SSRF/tampered URL to be rejected: {bad}"
            );
        }
        // Self-hosted LAN/VPC HTTPS GPU endpoints remain allowed.
        assert_eq!(
            normalize_remote_endpoint_base("https://10.0.0.5:8443/v1/").unwrap(),
            "https://10.0.0.5:8443/v1"
        );
        assert_eq!(
            normalize_remote_endpoint_base("https://192.0.2.10:8443/v1").unwrap(),
            "https://192.0.2.10:8443/v1"
        );
    }

    #[test]
    fn managed_ssh_tunnel_rejects_option_injection_and_zero_ports() {
        for bad_target in [
            "",
            "-oProxyCommand=id",
            "-F/tmp/evil",
            "user@-oProxyCommand=id",
            "-user@host",
            "host -oProxyCommand=id",
            "host\n-oProxyCommand=id",
            "host;id",
            "ssh://-oProxyCommand=id",
        ] {
            assert!(
                ManagedSshTunnel::spawn(bad_target, 18080, 8080).is_err(),
                "expected malicious SSH target to be rejected: {bad_target:?}"
            );
        }
        assert!(ManagedSshTunnel::spawn("gpu.example.com", 0, 8080).is_err());
        assert!(ManagedSshTunnel::spawn("gpu.example.com", 18080, 0).is_err());
        assert!(validate_ssh_target("alice@gpu-01.example.com").is_ok());
        assert!(validate_ssh_target("10.0.0.5").is_ok());
    }

    #[test]
    fn idle_probe_gate_blocks_active_stream_and_enforces_ttl() {
        let gate = IdleProbeGate::new(30); // clamps to MIN_IDLE_PROBE_TTL_SECS (90)
        assert_eq!(gate.ttl_secs(), MIN_IDLE_PROBE_TTL_SECS);
        assert!(gate.try_acquire_probe(1000).is_ok());
        assert_eq!(
            gate.try_acquire_probe(1050),
            Err(ProbeGateBlock::TtlNotElapsed {
                remaining_secs: 40,
                next_allowed_unix: 1090,
            })
        );
        {
            let _guard = gate.begin_stream();
            assert_eq!(gate.active_streams(), 1);
            assert_eq!(
                gate.try_acquire_probe(2000),
                Err(ProbeGateBlock::ActiveStream { active_streams: 1 })
            );
        }
        assert_eq!(gate.active_streams(), 0);
        assert!(gate.try_acquire_probe(2000).is_ok());
    }
}
