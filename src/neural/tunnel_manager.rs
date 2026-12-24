//! HTTPS MCP Tunnel & OAuth 2.1 PKCE Pairing Helper.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use url::Url;

pub const ENV_PUBLIC_URL: &str = "AI_PERSONAS_MCP_PUBLIC_URL";
pub const CLOUDFLARED_BIN: &str = "cloudflared";
pub const TAILSCALE_BIN: &str = "tailscale";
pub const DEFAULT_TUNNEL_START_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_TAILSCALE_INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const PKCE_VERIFIER_MIN_LEN: usize = 43;
pub const PKCE_VERIFIER_MAX_LEN: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelKind {
    Configured,
    Cloudflared,
    Tailscale,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelAvailability {
    pub configured_public_url: Option<String>,
    pub cloudflared_path: Option<PathBuf>,
    pub tailscale_path: Option<PathBuf>,
}

impl TunnelAvailability {
    pub fn preferred_kind(&self) -> TunnelKind {
        if self.configured_public_url.is_some() {
            TunnelKind::Configured
        } else if self.tailscale_path.is_some() {
            TunnelKind::Tailscale
        } else if self.cloudflared_path.is_some() {
            TunnelKind::Cloudflared
        } else {
            TunnelKind::None
        }
    }
}

pub fn detect_tunnel_backends() -> TunnelAvailability {
    let configured_public_url = std::env::var(ENV_PUBLIC_URL)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    TunnelAvailability {
        configured_public_url,
        cloudflared_path: find_executable_on_path(CLOUDFLARED_BIN),
        tailscale_path: find_executable_on_path(TAILSCALE_BIN),
    }
}

pub fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for cand in crate::platform::executable_candidates(&dir, name) {
            if crate::platform::is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

pub fn normalize_public_https_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid public URL '{trimmed}': {e}"))?;
    if parsed.scheme() != "https" {
        return Err(format!("public MCP URL must use https:// (got '{}')", parsed.scheme()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("public MCP URL must not contain embedded credentials".to_owned());
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err("public MCP URL is missing a host".to_owned());
    };
    let port_suffix = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = parsed.path().trim_end_matches('/');
    let host_fmt = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Ok(format!("https://{host_fmt}{port_suffix}{path}"))
}

pub fn extract_host(public_url: &str) -> Option<String> {
    let parsed = Url::parse(public_url.trim()).ok()?;
    let host = parsed.host_str()?;
    Some(
        host.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host)
            .to_ascii_lowercase(),
    )
}

pub fn extract_cloudflared_url(output: &str) -> Option<String> {
    let mut cursor = output;
    while let Some(pos) = cursor.find("https://") {
        let rest = &cursor[pos..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '|' | ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
            })
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim_end_matches(['.', ';', ':']);
        if let Ok(normalized) = normalize_public_https_url(candidate) {
            if let Ok(parsed) = Url::parse(&normalized) {
                let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
                if host.ends_with(".trycloudflare.com") {
                    return Some(normalized);
                }
            }
        }
        cursor = &rest["https://".len()..];
    }
    None
}

fn line_mentions_loopback_port(line: &str, port: u16) -> bool {
    let needles = [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    for needle in &needles {
        let mut rest = line;
        while let Some(idx) = rest.find(needle.as_str()) {
            let after = &rest[idx + needle.len()..];
            if !after.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                return true;
            }
            rest = after;
        }
    }
    false
}

pub fn extract_tailscale_funnel_url(output: &str, target_port: Option<u16>) -> Option<String> {
    let mut first_match: Option<String> = None;
    let mut current_url: Option<String> = None;
    for line in output.lines() {
        let mut cursor = line;
        while let Some(pos) = cursor.find("https://") {
            let rest = &cursor[pos..];
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '|' | ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
                })
                .unwrap_or(rest.len());
            let candidate = rest[..end].trim_end_matches(['.', ';', ':']);
            if let Ok(normalized) = normalize_public_https_url(candidate) {
                if let Ok(parsed) = Url::parse(&normalized) {
                    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
                    if host.ends_with(".ts.net") {
                        if first_match.is_none() {
                            first_match = Some(normalized.clone());
                        }
                        current_url = Some(normalized);
                        break;
                    }
                }
            }
            cursor = &rest["https://".len()..];
        }
        if let (Some(port), Some(url)) = (target_port, current_url.as_ref()) {
            if line_mentions_loopback_port(line, port) {
                return Some(url.clone());
            }
        }
    }
    if target_port.is_some() {
        None
    } else {
        first_match
    }
}

pub struct TunnelHandle {
    pub kind: TunnelKind,
    pub public_url: String,
    pub allowed_host: String,
    child: Option<Child>,
    drain_tasks: Vec<JoinHandle<()>>,
}

impl TunnelHandle {
    pub fn from_configured_url(raw: &str) -> Result<Self, String> {
        let public_url = normalize_public_https_url(raw)?;
        let allowed_host = extract_host(&public_url)
            .ok_or_else(|| "configured public URL is missing a valid host".to_owned())?;
        Ok(Self {
            kind: TunnelKind::Configured,
            public_url,
            allowed_host,
            child: None,
            drain_tasks: Vec::new(),
        })
    }

    pub async fn shutdown(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        for task in self.drain_tasks.drain(..) {
            task.abort();
        }
    }
}

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
        }
        for task in self.drain_tasks.drain(..) {
            task.abort();
        }
    }
}

pub async fn resolve_public_tunnel(
    local_port: u16,
    startup_timeout: Duration,
) -> Result<Option<TunnelHandle>, String> {
    let availability = detect_tunnel_backends();
    if let Some(raw_url) = availability.configured_public_url.as_deref() {
        return TunnelHandle::from_configured_url(raw_url).map(Some);
    }
    if let Some(tailscale_bin) = availability.tailscale_path.as_deref() {
        if let Ok(handle) = inspect_tailscale_funnel_with_bin(
            tailscale_bin,
            local_port,
            DEFAULT_TAILSCALE_INSPECT_TIMEOUT,
        )
        .await
        {
            return Ok(Some(handle));
        }
    }
    if let Some(cloudflared_bin) = availability.cloudflared_path.as_deref() {
        return start_cloudflared_tunnel_with_bin(cloudflared_bin, local_port, startup_timeout)
            .await
            .map(Some);
    }
    Ok(None)
}

async fn inspect_tailscale_funnel_with_bin(
    bin: &std::path::Path,
    local_port: u16,
    timeout: Duration,
) -> Result<TunnelHandle, String> {
    let output = tokio::time::timeout(
        timeout,
        Command::new(bin)
            .args(["funnel", "status"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "tailscale funnel status timed out".to_owned())?
    .map_err(|e| format!("failed to run tailscale funnel status: {e}"))?;
    if !output.status.success() {
        return Err(format!("tailscale funnel status exited with status {}", output.status));
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let public_url = extract_tailscale_funnel_url(&combined, Some(local_port))
        .ok_or_else(|| "no active https://*.ts.net URL found".to_owned())?;
    let allowed_host = extract_host(&public_url).ok_or_else(|| "missing host".to_owned())?;
    Ok(TunnelHandle {
        kind: TunnelKind::Tailscale,
        public_url,
        allowed_host,
        child: None,
        drain_tasks: Vec::new(),
    })
}

async fn start_cloudflared_tunnel_with_bin(
    bin: &std::path::Path,
    local_port: u16,
    startup_timeout: Duration,
) -> Result<TunnelHandle, String> {
    let origin = format!("http://127.0.0.1:{local_port}");
    let mut child = Command::new(bin)
        .args(["tunnel", "--url", &origin, "--no-autoupdate"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to spawn cloudflared tunnel: {e}"))?;
    let stderr = child.stderr.take().ok_or_else(|| "cloudflared stderr unavailable".to_owned())?;
    let stdout = child.stdout.take().ok_or_else(|| "cloudflared stdout unavailable".to_owned())?;

    let (url_tx, mut url_rx) = tokio::sync::mpsc::channel::<String>(4);
    let tx_err = url_tx.clone();
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(found) = extract_cloudflared_url(&line) {
                let _ = tx_err.send(found).await;
            }
        }
    });
    let stdout_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(found) = extract_cloudflared_url(&line) {
                let _ = url_tx.send(found).await;
            }
        }
    });

    let public_url = match tokio::time::timeout(startup_timeout, url_rx.recv()).await {
        Ok(Some(url)) => url,
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stderr_task.abort();
            stdout_task.abort();
            return Err("cloudflared failed to produce a trycloudflare.com URL before timeout".to_owned());
        }
    };
    let allowed_host = extract_host(&public_url).ok_or_else(|| "missing host".to_owned())?;
    Ok(TunnelHandle {
        kind: TunnelKind::Cloudflared,
        public_url,
        allowed_host,
        child: Some(child),
        drain_tasks: vec![stderr_task, stdout_task],
    })
}

/// Verify an OAuth 2.1 PKCE `S256` challenge (RFC 7636) in constant time.
pub fn verify_pkce_s256(code_verifier: &str, code_challenge: &str) -> bool {
    let len = code_verifier.len();
    if !(PKCE_VERIFIER_MIN_LEN..=PKCE_VERIFIER_MAX_LEN).contains(&len) {
        return false;
    }
    if !code_verifier
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
    {
        return false;
    }
    if code_challenge.is_empty() {
        return false;
    }
    let digest = Sha256::digest(code_verifier.as_bytes());
    let computed = URL_SAFE_NO_PAD.encode(digest);
    if computed.len() != code_challenge.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in computed.as_bytes().iter().zip(code_challenge.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn random_oauth_token(prefix: &str, byte_len: usize) -> Result<String, String> {
    let mut buf = vec![0u8; byte_len];
    getrandom::fill(&mut buf).map_err(|e| format!("CSPRNG error: {e}"))?;
    let encoded = URL_SAFE_NO_PAD.encode(&buf);
    Ok(if prefix.is_empty() { encoded } else { format!("{prefix}_{encoded}") })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OAuthClientRegistrationRequest {
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub grant_types: Vec<String>,
    #[serde(default)]
    pub response_types: Vec<String>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

pub fn validate_redirect_uri(raw: &str) -> Result<(), String> {
    let parsed = Url::parse(raw.trim()).map_err(|e| format!("invalid redirect_uri '{raw}': {e}"))?;
    if parsed.fragment().is_some() {
        return Err(format!(
            "redirect_uri '{raw}' must not contain a URI fragment"
        ));
    }
    match parsed.scheme() {
        "https" if parsed.host_str().is_some_and(|h| !h.is_empty()) => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or_default();
            let bare = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            if bare == "127.0.0.1" || bare == "::1" || bare.eq_ignore_ascii_case("localhost") {
                Ok(())
            } else {
                Err(format!(
                    "redirect_uri '{raw}' must use https:// (http:// is allowed only on loopback)"
                ))
            }
        }
        other => Err(format!("unsupported redirect_uri scheme '{other}'")),
    }
}

pub fn build_dcr_response(req: &OAuthClientRegistrationRequest) -> Result<Value, String> {
    if req.redirect_uris.is_empty() {
        return Err("redirect_uris must not be empty".to_owned());
    }
    for uri in &req.redirect_uris {
        validate_redirect_uri(uri)?;
    }
    let auth_method = req.token_endpoint_auth_method.as_deref().unwrap_or("none");
    if !matches!(
        auth_method,
        "none" | "client_secret_post" | "client_secret_basic"
    ) {
        return Err(format!("unsupported token_endpoint_auth_method '{auth_method}'"));
    }
    let client_id = random_oauth_token("ap-client", 16)?;
    let issued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut payload = json!({
        "client_id": client_id,
        "client_id_issued_at": issued_at,
        "redirect_uris": req.redirect_uris,
        "grant_types": if req.grant_types.is_empty() {
            vec!["authorization_code".to_owned(), "refresh_token".to_owned()]
        } else {
            req.grant_types.clone()
        },
        "response_types": if req.response_types.is_empty() {
            vec!["code".to_owned()]
        } else {
            req.response_types.clone()
        },
        "token_endpoint_auth_method": auth_method,
    });
    if let Some(obj) = payload.as_object_mut() {
        if matches!(auth_method, "client_secret_post" | "client_secret_basic") {
            obj.insert("client_secret".to_owned(), Value::String(random_oauth_token("ap-sec", 24)?));
            obj.insert("client_secret_expires_at".to_owned(), json!(0));
        }
        if let Some(name) = req.client_name.as_deref().filter(|s| !s.is_empty()) {
            obj.insert("client_name".to_owned(), Value::String(name.to_owned()));
        }
        if let Some(scope) = req.scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("scope".to_owned(), Value::String(scope.to_owned()));
        }
    }
    Ok(payload)
}

pub fn build_token_response(
    access_token: &str,
    refresh_token: Option<&str>,
    expires_in_secs: u64,
    scope: &str,
) -> Value {
    let mut payload = json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": expires_in_secs,
        "scope": scope,
    });
    if let (Some(rt), Some(obj)) = (refresh_token, payload.as_object_mut()) {
        obj.insert("refresh_token".to_owned(), Value::String(rt.to_owned()));
    }
    payload
}

#[cfg(test)]
mod tunnel_manager_tests {
    use super::*;

    #[test]
    fn tailscale_funnel_url_requires_port_match_when_target_port_specified() {
        let output = "\
https://box.tailnet.ts.net (Funnel on)
|-- / proxy http://127.0.0.1:8080
";
        assert_eq!(
            extract_tailscale_funnel_url(output, Some(8080)).as_deref(),
            Some("https://box.tailnet.ts.net")
        );
        assert_eq!(
            extract_tailscale_funnel_url(output, Some(18090)),
            None,
            "must return None when target_port is specified and no line matches"
        );
        assert_eq!(
            extract_tailscale_funnel_url(output, Some(808)),
            None,
            "prefix port 808 must not match 8080"
        );
        assert_eq!(
            extract_tailscale_funnel_url(output, None).as_deref(),
            Some("https://box.tailnet.ts.net")
        );
    }

    #[test]
    fn redirect_uri_rejects_fragments_and_dcr_supports_basic_and_scope() {
        assert!(validate_redirect_uri("https://example.com/cb#frag").is_err());
        assert!(validate_redirect_uri("http://127.0.0.1:8080/cb#").is_err());
        assert!(validate_redirect_uri("https://example.com/cb").is_ok());

        let resp = build_dcr_response(&OAuthClientRegistrationRequest {
            redirect_uris: vec!["https://example.com/callback".to_owned()],
            client_name: Some("Gemini Connector".to_owned()),
            grant_types: vec![],
            response_types: vec![],
            token_endpoint_auth_method: Some("client_secret_basic".to_owned()),
            scope: Some("workcell:consult workcell:status".to_owned()),
        })
        .expect("DCR with client_secret_basic should succeed");
        assert_eq!(resp["token_endpoint_auth_method"], "client_secret_basic");
        assert!(resp["client_secret"]
            .as_str()
            .is_some_and(|s| s.starts_with("ap-sec_")));
        assert_eq!(resp["scope"], "workcell:consult workcell:status");
    }
}
