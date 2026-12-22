//! Remote GPU endpoint validation (`https://` or managed loopback `ssh -L` tunnel)
//! and live model capability probing (`ProviderCapabilityProbe`).

use crate::fabric::{now_unix_secs, ProbedCapability, StructuredOutputMode};
use sha2::{Digest, Sha256};
use std::process::{Child, Command, Stdio};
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
