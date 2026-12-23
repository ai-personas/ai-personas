//! Embedded Streamable-HTTP MCP 2026-07-28 & 2025-11-25 Gateway with OAuth 2.1 PKCE + DCR.

use crate::neural::{store::Store, tunnel_manager, web_handoff, workcell};
use crate::protocol::mcp::{
    handle_static_mcp_method, is_jsonrpc_notification, oauth_authorization_server_metadata,
    oauth_protected_resource_metadata, validate_host_and_origin, MCP_VERSION_2025,
    MCP_VERSION_2026,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use url::{form_urlencoded, Url};

pub const CONSULTATION_WAIT_BOUND: Duration = Duration::from_secs(20);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const OAUTH_AUTH_CODE_TTL: Duration = Duration::from_secs(300);
const OAUTH_ACCESS_TOKEN_TTL: Duration = Duration::from_secs(3600);
const DEFAULT_OAUTH_SCOPE: &str = "workcell:consult workcell:status";
pub const DEFAULT_EMBEDDED_MCP_PORT: u16 = 18090;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceMcpEndpoint {
    pub port: u16,
    pub mcp_url: String,
    pub workcell_companion_url: String,
    pub oauth_authorize_url: String,
    pub lease_token: String,
    pub config_path: PathBuf,
    pub gateway_meta_path: PathBuf,
}

struct RegisteredWorkspaceGateway {
    handle: McpGatewayHandle,
    bootstrap_token: String,
}

static WORKSPACE_MCP_GATEWAYS: OnceLock<Mutex<BTreeMap<PathBuf, RegisteredWorkspaceGateway>>> =
    OnceLock::new();
static WORKSPACE_MCP_RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

fn canonical_workspace_key(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf())
}

fn gateway_runtime_handle() -> Result<tokio::runtime::Handle, String> {
    if let Some(handle) = WORKSPACE_MCP_RUNTIME.get() {
        return Ok(handle.clone());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
    std::thread::Builder::new()
        .name("ai-personas-mcp-gateway".to_owned())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(format!("failed to build MCP gateway runtime: {e}")));
                    return;
                }
            };
            let _ = tx.send(Ok(rt.handle().clone()));
            rt.block_on(std::future::pending::<()>());
        })
        .map_err(|e| format!("failed to spawn MCP gateway runtime thread: {e}"))?;
    let handle = rx
        .recv()
        .map_err(|_| "MCP gateway runtime thread exited during startup".to_owned())??;
    let _ = WORKSPACE_MCP_RUNTIME.set(handle);
    WORKSPACE_MCP_RUNTIME
        .get()
        .cloned()
        .ok_or_else(|| "MCP gateway runtime handle unavailable".to_owned())
}

fn endpoint_for_port(canonical_root: &Path, port: u16, token: &str) -> WorkspaceMcpEndpoint {
    let agents_dir = canonical_root.join(".agents");
    WorkspaceMcpEndpoint {
        port,
        mcp_url: format!("http://127.0.0.1:{port}/mcp"),
        workcell_companion_url: format!("http://127.0.0.1:{port}/workcell"),
        oauth_authorize_url: format!("http://127.0.0.1:{port}/oauth/authorize"),
        lease_token: token.to_owned(),
        config_path: agents_dir.join("mcp_config.json"),
        gateway_meta_path: agents_dir.join("mcp_gateway.json"),
    }
}

fn write_workspace_gateway_meta(
    canonical_root: &Path,
    endpoint: &WorkspaceMcpEndpoint,
) -> Result<(), String> {
    let agents_dir = canonical_root.join(".agents");
    std::fs::create_dir_all(&agents_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", agents_dir.display()))?;
    let payload = json!({
        "port": endpoint.port,
        "mcp_url": endpoint.mcp_url,
        "workcell_companion_url": endpoint.workcell_companion_url,
        "oauth_authorize_url": endpoint.oauth_authorize_url,
    });
    let serialized = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("failed to serialize mcp_gateway.json: {e}"))?;
    let contents = format!("{serialized}\n");
    let mut persisted = false;
    if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&agents_dir) {
        use std::io::Write;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(contents.as_bytes()).is_ok()
            && tmp.flush().is_ok()
            && tmp.persist(&endpoint.gateway_meta_path).is_ok()
        {
            persisted = true;
        }
    }
    if !persisted {
        std::fs::write(&endpoint.gateway_meta_path, contents.as_bytes()).map_err(|e| {
            format!("failed to write `{}`: {e}", endpoint.gateway_meta_path.display())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &endpoint.gateway_meta_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
    }
    Ok(())
}

/// Idempotently ensures an embedded loopback MCP gateway is running for `workspace_root`.
pub fn ensure_workspace_mcp_gateway(workspace_root: &Path) -> Result<WorkspaceMcpEndpoint, String> {
    let key = canonical_workspace_key(workspace_root);
    let registry = WORKSPACE_MCP_GATEWAYS.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(guard) = registry.lock() {
        if let Some(existing) = guard.get(&key) {
            return Ok(endpoint_for_port(
                &key,
                existing.handle.port(),
                &existing.bootstrap_token,
            ));
        }
    }

    let bootstrap_token = tunnel_manager::random_oauth_token("ap_boot", 24)?;
    let cfg = McpGatewayConfig {
        workspace_root: key.clone(),
        public_base_url: None,
        allowed_public_hosts: Vec::new(),
        bootstrap_bearer_token: Some(bootstrap_token.clone()),
    };

    let rt_handle = gateway_runtime_handle()?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<McpGatewayHandle, String>>(1);
    rt_handle.spawn(async move {
        let res = match spawn_mcp_gateway(DEFAULT_EMBEDDED_MCP_PORT, cfg.clone()).await {
            Ok(h) => Ok(h),
            Err(_) => spawn_mcp_gateway(0, cfg).await,
        };
        let _ = tx.send(res);
    });
    let new_handle = rx
        .recv()
        .map_err(|_| "MCP gateway spawn task terminated unexpectedly".to_owned())??;

    let mut handle_opt = Some(new_handle);
    let (active_port, active_token) = {
        let mut guard = registry
            .lock()
            .map_err(|_| "MCP gateway registry lock poisoned".to_owned())?;
        if let Some(existing) = guard.get(&key) {
            (existing.handle.port(), existing.bootstrap_token.clone())
        } else {
            let h = handle_opt.take().expect("gateway handle present");
            let p = h.port();
            guard.insert(
                key.clone(),
                RegisteredWorkspaceGateway {
                    handle: h,
                    bootstrap_token: bootstrap_token.clone(),
                },
            );
            (p, bootstrap_token)
        }
    };
    if let Some(redundant) = handle_opt {
        redundant.shutdown();
        return Ok(endpoint_for_port(&key, active_port, &active_token));
    }

    let endpoint = endpoint_for_port(&key, active_port, &active_token);
    crate::protocol::acp::write_workspace_agents_mcp_config(
        &key,
        &endpoint.mcp_url,
        &active_token,
    )?;
    write_workspace_gateway_meta(&key, &endpoint)?;
    Ok(endpoint)
}

pub fn active_workspace_mcp_url(workspace_root: &Path) -> Option<String> {
    let key = canonical_workspace_key(workspace_root);
    let registry = WORKSPACE_MCP_GATEWAYS.get()?;
    let guard = registry.lock().ok()?;
    guard
        .get(&key)
        .map(|entry| format!("http://127.0.0.1:{}/mcp", entry.handle.port()))
}

pub fn notify_workspace_consultation(workspace_root: &Path) {
    let Some(registry) = WORKSPACE_MCP_GATEWAYS.get() else {
        return;
    };
    let key = canonical_workspace_key(workspace_root);
    if let Ok(guard) = registry.lock() {
        if let Some(entry) = guard.get(&key) {
            entry.handle.notify_consultation_updated();
        }
    }
    if let Some(rt) = WORKSPACE_MCP_RUNTIME.get() {
        let key_clone = key;
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Some(reg) = WORKSPACE_MCP_GATEWAYS.get() {
                if let Ok(guard) = reg.lock() {
                    if let Some(entry) = guard.get(&key_clone) {
                        entry.handle.notify_consultation_updated();
                    }
                }
            }
        });
    }
}

#[derive(Clone, Debug)]
pub struct McpGatewayConfig {
    pub workspace_root: PathBuf,
    pub public_base_url: Option<String>,
    pub allowed_public_hosts: Vec<String>,
    pub bootstrap_bearer_token: Option<String>,
}

pub struct McpGatewayHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    pub consultation_notify: watch::Sender<u64>,
    #[allow(dead_code)]
    oauth_state: Arc<Mutex<OAuthState>>,
}

impl McpGatewayHandle {
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn notify_consultation_updated(&self) {
        let next = self.consultation_notify.borrow().wrapping_add(1);
        let _ = self.consultation_notify.send(next);
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
struct RegisteredOAuthClient {
    redirect_uris: Vec<String>,
    client_secret: Option<String>,
}

#[derive(Clone, Debug)]
struct PendingAuthCode {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scope: String,
    expires_at_ms: i64,
}

#[derive(Clone, Debug)]
struct IssuedOAuthToken {
    client_id: String,
    scope: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct OAuthState {
    clients: BTreeMap<String, RegisteredOAuthClient>,
    auth_codes: BTreeMap<String, PendingAuthCode>,
    access_tokens: BTreeMap<String, IssuedOAuthToken>,
    refresh_tokens: BTreeMap<String, IssuedOAuthToken>,
}

impl OAuthState {
    fn prune_expired(&mut self, now_ms: i64) {
        self.auth_codes.retain(|_, v| v.expires_at_ms > now_ms);
        self.access_tokens.retain(|_, v| v.expires_at_ms > now_ms);
        self.refresh_tokens.retain(|_, v| v.expires_at_ms > now_ms);
    }

    fn validate_access_token(&mut self, presented: &str, now_ms: i64) -> Option<IssuedOAuthToken> {
        self.prune_expired(now_ms);
        let mut matched = None;
        for (tok, meta) in &self.access_tokens {
            if ct_eq_str(tok, presented) && meta.expires_at_ms > now_ms {
                matched = Some(meta.clone());
            }
        }
        matched
    }
}

pub async fn spawn_mcp_gateway(
    port: u16,
    config: McpGatewayConfig,
) -> Result<McpGatewayHandle, String> {
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(ipv4_err) if ipv4_err.kind() != std::io::ErrorKind::AddrInUse => {
            TcpListener::bind(("::1", port)).await.map_err(|ipv6_err| {
                format!(
                    "failed to bind MCP gateway on 127.0.0.1:{port} ({ipv4_err}) or [::1]:{port} ({ipv6_err})"
                )
            })?
        }
        Err(e) => return Err(format!("failed to bind MCP gateway on 127.0.0.1:{port}: {e}")),
    };
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read MCP gateway local_addr: {e}"))?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (consultation_notify, consultation_rx) = watch::channel(0u64);
    let cfg = Arc::new(config);
    let oauth_state = Arc::new(Mutex::new(OAuthState::default()));
    let oauth_handle = Arc::clone(&oauth_state);

    if local_addr.is_ipv4() {
        if let Ok(v6_listener) = TcpListener::bind(("::1", local_addr.port())).await {
            if let Ok(v6_addr) = v6_listener.local_addr() {
                let mut v6_shutdown = shutdown_rx.clone();
                let v6_cfg = Arc::clone(&cfg);
                let v6_oauth = Arc::clone(&oauth_state);
                let v6_rx = consultation_rx.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = v6_shutdown.changed() => {
                                if *v6_shutdown.borrow() {
                                    break;
                                }
                            }
                            accept_res = v6_listener.accept() => {
                                let Ok((stream, _peer)) = accept_res else {
                                    continue;
                                };
                                let cfg_c = Arc::clone(&v6_cfg);
                                let oauth_c = Arc::clone(&v6_oauth);
                                let rx_c = v6_rx.clone();
                                tokio::spawn(async move {
                                    let _ = handle_connection(stream, v6_addr, cfg_c, oauth_c, rx_c).await;
                                });
                            }
                        }
                    }
                });
            }
        }
    }

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((stream, _peer)) = accept_res else {
                        continue;
                    };
                    let cfg_c = Arc::clone(&cfg);
                    let oauth_c = Arc::clone(&oauth_state);
                    let rx_c = consultation_rx.clone();
                    let bound_addr = local_addr;
                    tokio::spawn(async move {
                        let _ = handle_connection(stream, bound_addr, cfg_c, oauth_c, rx_c).await;
                    });
                }
            }
        }
    });

    Ok(McpGatewayHandle {
        local_addr,
        shutdown_tx,
        consultation_notify,
        oauth_state: oauth_handle,
    })
}

async fn handle_connection(
    mut stream: TcpStream,
    local_addr: SocketAddr,
    cfg: Arc<McpGatewayConfig>,
    oauth_state: Arc<Mutex<OAuthState>>,
    mut consult_rx: watch::Receiver<u64>,
) -> Result<(), String> {
    let mut raw = Vec::with_capacity(4096);
    let mut buf = [0u8; 4096];
    let header_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let header_end = loop {
        let remaining = header_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            write_http(
                &mut stream,
                408,
                "application/json",
                r#"{"error":"header read timeout"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("read error: {e}")),
            Err(_) => {
                write_http(
                    &mut stream,
                    408,
                    "application/json",
                    r#"{"error":"header read timeout"}"#,
                    "",
                )
                .await;
                return Ok(());
            }
        };
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 65536 {
            write_http(
                &mut stream,
                431,
                "application/json",
                r#"{"error":"headers too large"}"#,
                "",
            )
            .await;
            return Ok(());
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p, q),
        None => (raw_path, ""),
    };

    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if matches!(
                key.as_str(),
                "host" | "origin" | "content-length" | "authorization"
            ) && headers.contains_key(&key)
            {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    r#"{"error":"duplicate security-sensitive header"}"#,
                    "",
                )
                .await;
                return Ok(());
            }
            headers.insert(key, val);
        }
    }

    let mut allowed_hosts = cfg.allowed_public_hosts.clone();
    if let Some(pub_url) = cfg.public_base_url.as_deref() {
        if let Some(h) = tunnel_manager::extract_host(pub_url) {
            if !allowed_hosts.iter().any(|x| x.eq_ignore_ascii_case(&h)) {
                allowed_hosts.push(h);
            }
        }
    }
    if let Err(msg) = validate_host_and_origin(
        headers.get("host").map(String::as_str),
        headers.get("origin").map(String::as_str),
        &allowed_hosts,
    ) {
        write_http(
            &mut stream,
            403,
            "application/json",
            &json!({"error": msg}).to_string(),
            "",
        )
        .await;
        return Ok(());
    }

    let validated_origin = headers
        .get("origin")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let wants_pna = headers
        .get("access-control-request-private-network")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let is_loopback_host = is_loopback_host_header(headers.get("host").map(String::as_str));
    let cors_headers = format_cors_headers(validated_origin, wants_pna, false);
    let preflight_headers = format_cors_headers(validated_origin, wants_pna, true);

    if method == "OPTIONS" {
        let is_known_cors_path = matches!(
            path,
            "/mcp"
                | "/"
                | "/healthz"
                | "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-authorization-server"
                | "/oauth/register"
                | "/oauth/authorize"
                | "/oauth/token"
        ) || (is_loopback_host && (path == "/workcell" || path.starts_with("/workcell/")));
        if is_known_cors_path {
            write_http_empty(&mut stream, 204, &preflight_headers).await;
            return Ok(());
        }
        write_http(
            &mut stream,
            404,
            "application/json",
            r#"{"error":"not found"}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let body = if is_chunked {
        let mut wire = raw[(header_end + 4)..].to_vec();
        let mut decoded = Vec::new();
        let mut pos = 0usize;
        loop {
            while !wire[pos..].windows(2).any(|w| w == b"\r\n") {
                let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
                let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(format!("chunked body read error: {e}")),
                    Err(_) => {
                        write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                        return Ok(());
                    }
                };
                if n == 0 {
                    break;
                }
                wire.extend_from_slice(&buf[..n]);
                if wire.len() > MAX_HTTP_BODY_BYTES + 65536 {
                    write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#, &cors_headers).await;
                    return Ok(());
                }
            }
            let Some(line_rel) = wire[pos..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let size_line = String::from_utf8_lossy(&wire[pos..pos + line_rel]);
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
                write_http(&mut stream, 400, "application/json", r#"{"error":"invalid chunk size"}"#, &cors_headers).await;
                return Ok(());
            };
            pos += line_rel + 2;
            if chunk_len == 0 {
                break;
            }
            if decoded.len().saturating_add(chunk_len) > MAX_HTTP_BODY_BYTES {
                write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#, &cors_headers).await;
                return Ok(());
            }
            while wire.len() < pos + chunk_len + 2 {
                let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
                let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(format!("chunked body read error: {e}")),
                    Err(_) => {
                        write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                        return Ok(());
                    }
                };
                if n == 0 {
                    break;
                }
                wire.extend_from_slice(&buf[..n]);
            }
            let avail = wire.len().saturating_sub(pos).min(chunk_len);
            decoded.extend_from_slice(&wire[pos..pos + avail]);
            pos = (pos + chunk_len + 2).min(wire.len());
        }
        decoded
    } else {
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if content_len > MAX_HTTP_BODY_BYTES {
            write_http(
                &mut stream,
                413,
                "application/json",
                r#"{"error":"payload too large"}"#,
                &cors_headers,
            )
            .await;
            return Ok(());
        }
        let mut body = raw[(header_end + 4)..].to_vec();
        while body.len() < content_len {
            let remaining = body_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                return Ok(());
            }
            let n = match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(format!("body read error: {e}")),
                Err(_) => {
                    write_http(&mut stream, 408, "application/json", r#"{"error":"body read timeout"}"#, &cors_headers).await;
                    return Ok(());
                }
            };
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        body.truncate(content_len);
        body
    };

    let default_base = match local_addr {
        SocketAddr::V4(a) => format!("http://{a}"),
        SocketAddr::V6(a) => format!("http://[{}]:{}", a.ip(), a.port()),
    };

    if method == "GET" && path == "/.well-known/oauth-protected-resource" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_protected_resource_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp, &cors_headers).await;
        return Ok(());
    }
    if method == "GET" && path == "/.well-known/oauth-authorization-server" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_authorization_server_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp, &cors_headers).await;
        return Ok(());
    }
    if method == "GET" && path == "/healthz" {
        write_http(&mut stream, 200, "application/json", r#"{"ok":true}"#, &cors_headers).await;
        return Ok(());
    }

    if path == "/workcell" || path.starts_with("/workcell/") {
        let port = local_addr.port();
        let allowed_origins = [
            format!("http://127.0.0.1:{port}"),
            format!("http://[::1]:{port}"),
            format!("http://localhost:{port}"),
        ];
        let non_same_port_origin = headers
            .get("origin")
            .map(String::as_str)
            .is_some_and(|o| !allowed_origins.iter().any(|a| o.eq_ignore_ascii_case(a)));
        let bad_post_ct = method == "POST"
            && headers.get("content-type").is_some_and(|ct| {
                !ct.to_ascii_lowercase().starts_with("application/json")
            });
        if !is_loopback_host || non_same_port_origin || bad_post_ct {
            write_http(
                &mut stream,
                403,
                "application/json",
                r#"{"error":"workcell companion is restricted to same-origin loopback requests"}"#,
                "",
            )
            .await;
            return Ok(());
        }
        if method == "GET" && path == "/workcell/api/state" {
            match handle_workcell_state(&cfg.workspace_root) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        &cors_headers,
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        500,
                        "application/json",
                        &json!({"error": err}).to_string(),
                        &cors_headers,
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/consult" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let task_id = parsed.get("task_id").and_then(Value::as_str).unwrap_or("");
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &parsed);
            match lease {
                Ok(tok) => match handle_consult_tool(&cfg.workspace_root, &tok, false, &parsed, &mut consult_rx).await {
                    Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string(), "").await,
                    Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), "").await,
                },
                Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), "").await,
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/progress" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let task_id = parsed.get("task_id").and_then(Value::as_str).unwrap_or("");
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &parsed);
            match lease.and_then(|tok| handle_report_progress_tool(&cfg.workspace_root, &tok, false, &parsed)) {
                Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string(), "").await,
                Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), "").await,
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/complete" {
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let task_id = parsed.get("task_id").and_then(Value::as_str).unwrap_or("");
            let lease = resolve_companion_lease_token(&cfg.workspace_root, task_id, &parsed);
            match lease.and_then(|tok| handle_complete_task_tool(&cfg.workspace_root, &tok, false, &parsed)) {
                Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string(), "").await,
                Err(err) => write_http_no_store(&mut stream, 400, "application/json", &json!({"error": err}).to_string(), "").await,
            }
            return Ok(());
        }
        if method == "POST" && path == "/workcell/api/envelope" {
            match handle_workcell_envelope_submit(&cfg.workspace_root, &body) {
                Ok(val) => {
                    write_http_no_store(
                        &mut stream,
                        200,
                        "application/json",
                        &val.to_string(),
                        "",
                    )
                    .await;
                }
                Err(err) => {
                    write_http_no_store(
                        &mut stream,
                        400,
                        "application/json",
                        &json!({"error": err}).to_string(),
                        "",
                    )
                    .await;
                }
            }
            return Ok(());
        }
        if method == "GET" && (path == "/workcell" || path.starts_with("/workcell/")) {
            let focus_task_id = path
                .strip_prefix("/workcell/")
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                });
            let html = render_workcell_companion_html(focus_task_id, local_addr.port());
            write_http_no_store(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                &html,
                "X-Frame-Options: DENY\r\nContent-Security-Policy: frame-ancestors 'none'\r\n",
            )
            .await;
            return Ok(());
        }
        write_http(
            &mut stream,
            405,
            "application/json",
            r#"{"error":"method not allowed"}"#,
            &format!("Allow: GET, POST, OPTIONS\r\n{cors_headers}"),
        )
        .await;
        return Ok(());
    }

    if method == "POST" && path == "/oauth/register" {
        let req_obj: tunnel_manager::OAuthClientRegistrationRequest =
            serde_json::from_slice(&body).unwrap_or_default();
        match tunnel_manager::build_dcr_response(&req_obj) {
            Ok(val) => {
                if let Some(cid) = val.get("client_id").and_then(Value::as_str) {
                    let secret = val
                        .get("client_secret")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    if let Ok(mut g) = oauth_state.lock() {
                        g.clients.insert(
                            cid.to_owned(),
                            RegisteredOAuthClient {
                                redirect_uris: req_obj.redirect_uris.clone(),
                                client_secret: secret,
                            },
                        );
                    }
                }
                write_http(&mut stream, 200, "application/json", &val.to_string(), &cors_headers)
                    .await;
            }
            Err(err) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": "invalid_client_metadata", "error_description": err})
                        .to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }
    if method == "GET" && path == "/oauth/authorize" {
        match handle_oauth_authorize(&oauth_state, query) {
            Ok(loc) => write_http_redirect(&mut stream, &loc, &cors_headers).await,
            Err((code, desc)) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }
    if method == "POST" && path == "/oauth/token" {
        let ct = headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("application/x-www-form-urlencoded");
        match handle_oauth_token(&oauth_state, ct, &body) {
            Ok(val) => {
                write_http_no_store(
                    &mut stream,
                    200,
                    "application/json",
                    &val.to_string(),
                    &cors_headers,
                )
                .await
            }
            Err((code, desc)) => {
                write_http_no_store(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
                    &cors_headers,
                )
                .await;
            }
        }
        return Ok(());
    }

    if method == "DELETE" && matches!(path, "/mcp" | "/") {
        write_http_empty(&mut stream, 204, &cors_headers).await;
        return Ok(());
    }

    if method == "GET" && matches!(path, "/mcp" | "/") {
        let extra = format!("Allow: POST, DELETE, OPTIONS\r\n{cors_headers}");
        write_http(
            &mut stream,
            405,
            "application/json",
            r#"{"error":"use POST for stateless Streamable-HTTP MCP requests"}"#,
            &extra,
        )
        .await;
        return Ok(());
    }

    if method != "POST" || !matches!(path, "/mcp" | "/") {
        write_http(
            &mut stream,
            404,
            "application/json",
            r#"{"error":"not found"}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    }

    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        write_http(
            &mut stream,
            400,
            "application/json",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#,
            &cors_headers,
        )
        .await;
        return Ok(());
    };

    let incoming_session = headers
        .get("mcp-session-id")
        .or_else(|| headers.get("x-session"))
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')
                })
        });

    if is_jsonrpc_notification(&rpc) {
        let mut extra = cors_headers.clone();
        if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http_empty(&mut stream, 202, &extra).await;
        return Ok(());
    }

    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let rpc_method = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or_else(|| json!({}));

    if let Some(static_resp) = handle_static_mcp_method(&id, rpc_method, &params) {
        let mut extra = cors_headers.clone();
        if matches!(rpc_method, "initialize" | "server/discover") {
            let negotiated = static_resp
                .pointer("/result/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(if rpc_method == "server/discover" {
                    MCP_VERSION_2026
                } else {
                    MCP_VERSION_2025
                });
            extra.push_str(&format!("MCP-Protocol-Version: {negotiated}\r\n"));
            if let Some(sid) = incoming_session {
                extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
            } else if let Ok(new_sid) = tunnel_manager::random_oauth_token("ap_sess", 16) {
                extra.push_str(&format!("Mcp-Session-Id: {new_sid}\r\n"));
            }
        } else if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http(
            &mut stream,
            200,
            "application/json",
            &static_resp.to_string(),
            &extra,
        )
        .await;
        return Ok(());
    }

    if rpc_method == "tools/call" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resource_metadata_url = format!(
            "{}/.well-known/oauth-protected-resource",
            base.trim_end_matches('/')
        );
        let bearer = headers
            .get("authorization")
            .and_then(|v| {
                let (scheme, tok) = v.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim())
            })
            .unwrap_or("");
        if bearer.is_empty() {
            write_http_unauthorized(
                &mut stream,
                &resource_metadata_url,
                "missing bearer token",
                &cors_headers,
            )
            .await;
            return Ok(());
        }

        let is_bootstrap = cfg
            .bootstrap_bearer_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .is_some_and(|expected| ct_eq_str(expected, bearer));
        let now_ms = now_epoch_ms();
        let is_oauth = oauth_state
            .lock()
            .ok()
            .and_then(|mut g| g.validate_access_token(bearer, now_ms))
            .is_some();
        let gateway_verified = is_oauth || is_bootstrap;
        if !gateway_verified && !bearer.starts_with("ap_lease_") {
            write_http_unauthorized(
                &mut stream,
                &resource_metadata_url,
                "invalid or expired bearer token",
                &cors_headers,
            )
            .await;
            return Ok(());
        }

        let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        let mut is_unknown_tool = false;
        let resp_val = match tool_name {
            "personas_claim_delegated_task" | "personas_claim_task" => {
                handle_claim_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_consult_persona" => {
                handle_consult_tool(
                    &cfg.workspace_root,
                    bearer,
                    gateway_verified,
                    &args,
                    &mut consult_rx,
                )
                .await
            }
            "personas_poll_consultation" => {
                handle_poll_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_report_progress" => {
                handle_report_progress_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_complete_task" => {
                handle_complete_task_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_list" => {
                handle_workspace_list_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_search" => {
                handle_workspace_search_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            "personas_workspace_read" => {
                handle_workspace_read_tool(&cfg.workspace_root, bearer, gateway_verified, &args)
            }
            _ => {
                is_unknown_tool = true;
                Err(format!("unknown MCP tool '{tool_name}'"))
            }
        };

        let envelope = match resp_val {
            Ok(payload) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "content": [{ "type": "text", "text": payload.to_string() }]
                }
            }),
            Err(err) if is_unknown_tool => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": err }
            }),
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "isError": true,
                    "content": [{ "type": "text", "text": err }]
                }
            }),
        };
        let mut extra = cors_headers.clone();
        if let Some(proto) = headers
            .get("mcp-protocol-version")
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 32)
        {
            extra.push_str(&format!("MCP-Protocol-Version: {proto}\r\n"));
        }
        if let Some(sid) = incoming_session {
            extra.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
        }
        write_http(
            &mut stream,
            200,
            "application/json",
            &envelope.to_string(),
            &extra,
        )
        .await;
        return Ok(());
    }

    write_http(
        &mut stream,
        200,
        "application/json",
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method not found: {rpc_method}") }
        })
        .to_string(),
        &cors_headers,
    )
    .await;
    Ok(())
}

fn parse_oauth_params(s: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(s.as_bytes()).into_owned().collect()
}

fn parse_token_request_body(content_type: &str, body: &[u8]) -> Result<BTreeMap<String, String>, String> {
    if content_type.to_ascii_lowercase().contains("application/json") {
        let val: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
        let obj = val.as_object().ok_or_else(|| "expected JSON object".to_owned())?;
        let mut map = BTreeMap::new();
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                map.insert(k.clone(), s.to_owned());
            }
        }
        Ok(map)
    } else {
        let text = std::str::from_utf8(body).map_err(|_| "UTF-8 body required".to_owned())?;
        Ok(parse_oauth_params(text))
    }
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn handle_oauth_authorize(
    oauth_state: &Arc<Mutex<OAuthState>>,
    query: &str,
) -> Result<String, (&'static str, String)> {
    let params = parse_oauth_params(query);
    if params.get("response_type").map(String::as_str) != Some("code") {
        return Err(("unsupported_response_type", "response_type=code required".to_owned()));
    }
    let client_id = params
        .get("client_id")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing client_id".to_owned()))?;
    let redirect_uri = params
        .get("redirect_uri")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing redirect_uri".to_owned()))?;
    tunnel_manager::validate_redirect_uri(redirect_uri)
        .map_err(|e| ("invalid_request", e))?;
    let mut redirect_url = Url::parse(redirect_uri)
        .map_err(|_| ("invalid_request", "invalid redirect_uri".to_owned()))?;
    if params.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return Err(("invalid_request", "code_challenge_method=S256 required".to_owned()));
    }
    let code_challenge = params
        .get("code_challenge")
        .filter(|s| !s.is_empty())
        .ok_or(("invalid_request", "missing code_challenge".to_owned()))?;
    let scope = params
        .get("scope")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OAUTH_SCOPE);

    let code = tunnel_manager::random_oauth_token("ap_code", 24)
        .map_err(|e| ("server_error", e))?;
    {
        let mut guard = oauth_state
            .lock()
            .map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
        let now_ms = now_epoch_ms();
        guard.prune_expired(now_ms);
        if let Some(client) = guard.clients.get(client_id) {
            if !client.redirect_uris.iter().any(|u| u == redirect_uri) {
                return Err(("invalid_request", "unregistered redirect_uri".to_owned()));
            }
        }
        guard.auth_codes.insert(
            code.clone(),
            PendingAuthCode {
                client_id: client_id.clone(),
                redirect_uri: redirect_uri.clone(),
                code_challenge: code_challenge.clone(),
                scope: scope.to_owned(),
                expires_at_ms: now_ms + OAUTH_AUTH_CODE_TTL.as_millis() as i64,
            },
        );
    }
    {
        let mut qp = redirect_url.query_pairs_mut();
        qp.append_pair("code", &code);
        if let Some(st) = params.get("state").filter(|s| !s.is_empty()) {
            qp.append_pair("state", st);
        }
    }
    Ok(redirect_url.to_string())
}

fn handle_oauth_token(
    oauth_state: &Arc<Mutex<OAuthState>>,
    content_type: &str,
    body: &[u8],
) -> Result<Value, (&'static str, String)> {
    let params = parse_token_request_body(content_type, body)
        .map_err(|e| ("invalid_request", e))?;
    match params.get("grant_type").map(String::as_str).unwrap_or("") {
        "authorization_code" => {
            let code = params.get("code").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing code".to_owned()))?;
            let verifier = params.get("code_verifier").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing code_verifier".to_owned()))?;
            let redirect_uri = params.get("redirect_uri").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing redirect_uri".to_owned()))?;
            let client_id = params.get("client_id").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing client_id".to_owned()))?;

            let mut guard = oauth_state.lock().map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
            let now_ms = now_epoch_ms();
            guard.prune_expired(now_ms);
            let pending = guard.auth_codes.remove(code).ok_or(("invalid_grant", "unknown or expired code".to_owned()))?;
            if pending.expires_at_ms <= now_ms
                || !ct_eq_str(&pending.client_id, client_id)
                || &pending.redirect_uri != redirect_uri
            {
                return Err(("invalid_grant", "authorization code validation failed".to_owned()));
            }
            if let Some(client) = guard.clients.get(client_id) {
                if let Some(sec) = client.client_secret.as_deref() {
                    let pres = params.get("client_secret").map(String::as_str).unwrap_or("");
                    if !ct_eq_str(sec, pres) {
                        return Err(("invalid_client", "invalid client_secret".to_owned()));
                    }
                }
            }
            if !tunnel_manager::verify_pkce_s256(verifier, &pending.code_challenge) {
                return Err(("invalid_grant", "PKCE S256 verification failed".to_owned()));
            }
            let access = tunnel_manager::random_oauth_token("ap_oauth", 32).map_err(|e| ("server_error", e))?;
            let refresh = tunnel_manager::random_oauth_token("ap_refresh", 32).map_err(|e| ("server_error", e))?;
            guard.access_tokens.insert(
                access.clone(),
                IssuedOAuthToken {
                    client_id: pending.client_id.clone(),
                    scope: pending.scope.clone(),
                    expires_at_ms: now_ms + OAUTH_ACCESS_TOKEN_TTL.as_millis() as i64,
                },
            );
            guard.refresh_tokens.insert(
                refresh.clone(),
                IssuedOAuthToken {
                    client_id: pending.client_id,
                    scope: pending.scope.clone(),
                    expires_at_ms: now_ms + (30 * 86_400_i64 * 1000),
                },
            );
            Ok(tunnel_manager::build_token_response(
                &access,
                Some(&refresh),
                OAUTH_ACCESS_TOKEN_TTL.as_secs(),
                &pending.scope,
            ))
        }
        "refresh_token" => {
            let rt = params.get("refresh_token").filter(|s| !s.is_empty()).ok_or(("invalid_request", "missing refresh_token".to_owned()))?;
            let mut guard = oauth_state.lock().map_err(|_| ("server_error", "lock poisoned".to_owned()))?;
            let now_ms = now_epoch_ms();
            guard.prune_expired(now_ms);
            let prev = guard.refresh_tokens.remove(rt).ok_or(("invalid_grant", "unknown refresh_token".to_owned()))?;
            if prev.expires_at_ms <= now_ms {
                return Err(("invalid_grant", "refresh_token expired".to_owned()));
            }
            let access = tunnel_manager::random_oauth_token("ap_oauth", 32).map_err(|e| ("server_error", e))?;
            let new_rt = tunnel_manager::random_oauth_token("ap_refresh", 32).map_err(|e| ("server_error", e))?;
            guard.access_tokens.insert(
                access.clone(),
                IssuedOAuthToken {
                    client_id: prev.client_id.clone(),
                    scope: prev.scope.clone(),
                    expires_at_ms: now_ms + OAUTH_ACCESS_TOKEN_TTL.as_millis() as i64,
                },
            );
            guard.refresh_tokens.insert(
                new_rt.clone(),
                IssuedOAuthToken {
                    client_id: prev.client_id,
                    scope: prev.scope.clone(),
                    expires_at_ms: now_ms + (30 * 86_400_i64 * 1000),
                },
            );
            Ok(tunnel_manager::build_token_response(
                &access,
                Some(&new_rt),
                OAUTH_ACCESS_TOKEN_TTL.as_secs(),
                &prev.scope,
            ))
        }
        other => Err(("unsupported_grant_type", format!("unsupported grant_type '{other}'"))),
    }
}

async fn handle_consult_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
    consult_rx: &mut watch::Receiver<u64>,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let explicit_target = args
        .get("target_persona")
        .or_else(|| args.get("target_actor"))
        .or_else(|| args.get("actor"))
        .or_else(|| args.get("persona"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let question = args.get("question").and_then(Value::as_str).ok_or_else(|| "missing question".to_owned())?;
    let options: Vec<String> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
        .unwrap_or_default();

    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let resolved_target: String = match explicit_target {
        Some(t) => t.to_owned(),
        None => store
            .db
            .query_row(
                "SELECT actor FROM delegated_tasks WHERE task_id = ?1",
                rusqlite::params![task_id],
                |r| r.get::<_, String>(0),
            )
            .map_err(|_| "missing target_persona (and task_id owner could not be resolved)".to_owned())?,
    };
    let (consultation_id, _seq) = store
        .transaction(|tx| {
            workcell::open_consultation_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                &resolved_target,
                question,
                &options,
            )
        })
        .map_err(|e| e.to_string())?;
    let surface: String = store
        .db
        .query_row(
            "SELECT surface FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "workcell".to_owned());
    let prev = crate::neural::live::read_workcell(workspace_root, task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    let preview = format!("Consulting {resolved_target}: {question}");
    crate::neural::live::write_workcell_progress(
        workspace_root,
        task_id,
        &surface,
        prev_bytes.saturating_add(preview.len() as u64).max(1),
        Some(preview),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    crate::neural::runner::notify_workspace_wakeup(workspace_root);

    let _ = consult_rx.borrow_and_update();
    let deadline = tokio::time::Instant::now() + CONSULTATION_WAIT_BOUND;
    loop {
        if let Ok(view) = workcell::poll_consultation(&store.db, &consultation_id) {
            if matches!(view.status.as_str(), "completed" | "expired") {
                return serde_json::to_value(view).map_err(|e| e.to_string());
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let view = workcell::poll_consultation(&store.db, &consultation_id).map_err(|e| e.to_string())?;
            return serde_json::to_value(view).map_err(|e| e.to_string());
        }
        let remaining = deadline.saturating_duration_since(now);
        let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), consult_rx.changed()).await;
    }
}

fn handle_poll_tool(
    workspace_root: &PathBuf,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let cid = args.get("consultation_id").and_then(Value::as_str).ok_or_else(|| "missing consultation_id".to_owned())?;
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    workcell::verify_consultation_auth(&store.db, cid, bearer, gateway_verified).map_err(|e| e.to_string())?;
    let view = workcell::poll_consultation(&store.db, cid).map_err(|e| e.to_string())?;
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn handle_claim_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str);
    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let view = store
        .transaction(|tx| workcell::claim_task_with_auth(tx, task_id, lease_token, gateway_verified))
        .map_err(|e| e.to_string())?;
    let prev = crate::neural::live::read_workcell(workspace_root, &view.task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    let preview = format!("Claimed delegated task ({}) · executing…", view.surface);
    crate::neural::live::write_workcell_progress(
        workspace_root,
        &view.task_id,
        &view.surface,
        prev_bytes.max(preview.len() as u64),
        Some(preview),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn handle_report_progress_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let milestone = args
        .get("milestone")
        .or_else(|| args.get("summary"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .ok_or_else(|| "missing milestone".to_owned())?;
    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let receipt = store
        .transaction(|tx| {
            workcell::report_task_progress_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                milestone,
            )
        })
        .map_err(|e| e.to_string())?;
    let surface: String = store
        .db
        .query_row(
            "SELECT surface FROM delegated_tasks WHERE task_id = ?1",
            rusqlite::params![&receipt.task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "workcell".to_owned());
    let prev = crate::neural::live::read_workcell(workspace_root, &receipt.task_id);
    let prev_bytes = prev.as_ref().map_or(0, |p| p.stream_bytes);
    let prev_reasoning = prev.and_then(|p| p.live_reasoning);
    crate::neural::live::write_workcell_progress(
        workspace_root,
        &receipt.task_id,
        &surface,
        prev_bytes.saturating_add(receipt.milestone.len() as u64).max(1),
        Some(receipt.milestone.clone()),
        prev_reasoning,
        Some(crate::neural::live::LivePreviewKind::Decision),
    );
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn handle_complete_task_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let summary = args.get("summary").and_then(Value::as_str).ok_or_else(|| "missing summary".to_owned())?;
    let artifacts: Vec<Value> = args
        .get("artifacts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let receipt = store
        .transaction(|tx| {
            workcell::complete_task_via_mcp_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                summary,
                &artifacts,
            )
        })
        .map_err(|e| e.to_string())?;
    crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn is_loopback_host_header(host: Option<&str>) -> bool {
    let Some(host_val) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let host_no_port = if let Some(after_open) = host_val.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return false;
        };
        if !rest.is_empty() {
            let Some(p) = rest.strip_prefix(':') else {
                return false;
            };
            if p.parse::<u16>().is_err() {
                return false;
            }
        }
        ipv6
    } else if let Some((h, p)) = host_val.split_once(':') {
        if p.contains(':') || p.parse::<u16>().is_err() {
            return false;
        }
        h
    } else {
        host_val
    };
    host_no_port == "127.0.0.1"
        || host_no_port == "::1"
        || host_no_port.eq_ignore_ascii_case("localhost")
}

fn format_cors_headers(origin: Option<&str>, allow_pna: bool, is_preflight: bool) -> String {
    let Some(orig) = origin else {
        return String::new();
    };
    let mut out = format!(
        "Access-Control-Allow-Origin: {orig}\r\n\
         Vary: Origin\r\n\
         Access-Control-Expose-Headers: WWW-Authenticate, Mcp-Session-Id, MCP-Protocol-Version\r\n"
    );
    if is_preflight {
        out.push_str(
            "Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
             Access-Control-Allow-Headers: Authorization, Content-Type, Accept, MCP-Protocol-Version, Mcp-Session-Id, Mcp-Method, Mcp-Name\r\n\
             Access-Control-Max-Age: 600\r\n",
        );
    }
    if allow_pna {
        out.push_str("Access-Control-Allow-Private-Network: true\r\n");
    }
    out
}

fn handle_workcell_state(workspace_root: &Path) -> Result<Value, String> {
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let mut snapshot =
        workcell::list_tasks_and_consultations(&store.db, None).map_err(|e| e.to_string())?;
    if let Some(tasks) = snapshot.get_mut("tasks").and_then(Value::as_array_mut) {
        for task in tasks {
            if let Some(tid) = task
                .get("task_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            {
                let surface = task
                    .get("surface")
                    .and_then(Value::as_str)
                    .unwrap_or("gemini_web_tasks");
                let mode = if surface.contains("chat") {
                    "chat"
                } else {
                    "task"
                };
                if let Some(obj) = task.as_object_mut() {
                    obj.insert(
                        "atomic_prompt".to_owned(),
                        Value::String(web_handoff::format_atomic_prompt_with_mode(
                            &tid, mode, None,
                        )),
                    );
                }
            }
        }
    }
    Ok(snapshot)
}

fn handle_workcell_envelope_submit(workspace_root: &Path, body: &[u8]) -> Result<Value, String> {
    let payload: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let lease_token = payload
        .get("lease_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing lease_token".to_owned())?;
    let raw_envelope = match payload.get("envelope_json") {
        Some(Value::String(s)) => s.trim().to_owned(),
        _ => match payload.get("envelope") {
            Some(v) => v.to_string(),
            None => return Err("missing envelope_json or envelope".to_owned()),
        },
    };
    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let receipt = web_handoff::ingest_inbound_envelope(&mut store, &raw_envelope, lease_token)
        .map_err(|e| e.to_string())?;
    crate::neural::live::remove_workcell(workspace_root, &receipt.task_id);
    crate::neural::runner::notify_workspace_wakeup(workspace_root);
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn resolve_companion_lease_token(
    workspace_root: &std::path::Path,
    task_id: &str,
    payload: &Value,
) -> Result<String, String> {
    if let Some(explicit) = payload
        .get("lease_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(explicit.to_owned());
    }
    let tid = task_id.trim();
    if tid.is_empty()
        || !tid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("missing or invalid task_id".to_owned());
    }
    let manifest_path = workspace_root
        .join(".agents")
        .join("workcells")
        .join(format!("{tid}.json"));
    let raw = std::fs::read(&manifest_path)
        .map_err(|_| format!("no local workcell manifest for '{tid}'; supply lease_token"))?;
    let val: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    val.get("lease_token")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| "workcell manifest missing lease_token".to_owned())
}

fn escape_html_attr(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_workcell_companion_html(focus_task_id: Option<&str>, port: u16) -> String {
    let focus_escaped = escape_html_attr(focus_task_id.unwrap_or("all"));
    let focus_json = serde_json::to_string(focus_task_id.unwrap_or(""))
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>AI-Personas Gemini Task/Chat &amp; Workcell Bridge (127.0.0.1:{port})</title>
<style>
  body {{ font: 14px/1.45 system-ui, -apple-system, sans-serif; margin: 24px; background: #111318; color: #e8eaed; }}
  h1, h2 {{ margin: 0 0 10px; font-weight: 600; }}
  .grid {{ display: grid; grid-template-columns: 1fr 1fr; gap: 16px; margin-top: 16px; }}
  .card {{ background: #1b1f27; border: 1px solid #2c3340; border-radius: 10px; padding: 14px; }}
  .row {{ border-top: 1px solid #2c3340; padding: 10px 0; }}
  .row:first-of-type {{ border-top: 0; }}
  .badge {{ display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; background: #2c3340; margin-left: 6px; }}
  code, textarea, input {{ font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }}
  textarea, input {{ width: 100%; box-sizing: border-box; background: #0f1217; color: #e8eaed; border: 1px solid #394252; border-radius: 6px; padding: 8px; margin-top: 6px; }}
  button, a.btn {{ display: inline-block; background: #3b82f6; color: #fff; text-decoration: none; border: 0; border-radius: 6px; padding: 6px 12px; cursor: pointer; margin-top: 6px; margin-right: 6px; font-size: 12px; }}
  button.secondary {{ background: #334155; }}
  .muted {{ color: #9aa0a6; font-size: 12px; }}
</style>
</head>
<body>
<h1>AI-Personas &harr; Google Gemini Task/Chat Orchestration Bridge</h1>
<div class="muted">Loopback Streamable-HTTP MCP: <code id="mcpUrl">http://127.0.0.1:{port}/mcp</code> &middot; Focus Task: <code>{focus_escaped}</code> &middot; <a class="btn" href="https://gemini.google.com/app" target="_blank" rel="noopener">Open Google Gemini</a></div>
<div class="grid">
  <div class="card">
    <h2>Persona Needs &amp; Dispatched Gemini Tasks</h2>
    <div id="tasks" class="muted">Loading...</div>
  </div>
  <div class="card">
    <h2>Live Gemini &harr; Persona Consultation Thread</h2>
    <div id="consultations" class="muted">Loading...</div>
  </div>
</div>
<div class="grid">
  <div class="card">
    <h2>1. Consult Persona Live from Gemini Task/Chat</h2>
    <label class="muted">Task ID (<code>wc_*</code>)</label>
    <input id="cTaskId" placeholder="wc_..." />
    <label class="muted" style="display:block;margin-top:6px">Target Persona (optional — defaults to task owner)</label>
    <input id="cPersona" placeholder="maya" />
    <label class="muted" style="display:block;margin-top:6px">Gemini Question / Decision Needed</label>
    <textarea id="cQuestion" rows="3" placeholder="Ask the owning persona to clarify requirements, trade-offs, or architecture..."></textarea>
    <button id="consultBtn">Consult Persona Live</button>
    <pre id="consultStatus" class="muted" style="white-space:pre-wrap;margin-top:8px"></pre>
  </div>
  <div class="card">
    <h2>2. Deliver Gemini Plan / Research Readout to Personas</h2>
    <label class="muted">Task ID (<code>wc_*</code>)</label>
    <input id="dTaskId" placeholder="wc_..." />
    <label class="muted" style="display:block;margin-top:6px">Progress Milestone or Final Gemini Plan / Research Summary</label>
    <textarea id="dSummary" rows="3" placeholder="Paste Gemini Task plan, research findings, or readout for persona consumption..."></textarea>
    <button id="progressBtn" class="secondary">Report Progress</button>
    <button id="completeBtn">Complete Task &amp; Deliver to Persona</button>
    <pre id="deliverStatus" class="muted" style="white-space:pre-wrap;margin-top:8px"></pre>
  </div>
</div>
<script>
const FOCUS = {focus_json};
document.getElementById('mcpUrl').textContent = window.location.origin + '/mcp';
if (FOCUS) {{
  document.getElementById('cTaskId').value = FOCUS;
  document.getElementById('dTaskId').value = FOCUS;
}}
function esc(s) {{
  return String(s ?? '').replace(/[&<>"']/g, c => ({{'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}}[c]));
}}
async function refresh() {{
  try {{
    const res = await fetch('/workcell/api/state', {{ cache: 'no-store' }});
    const data = await res.json();
    const tasks = (data.tasks || []).filter(t => !FOCUS || t.task_id === FOCUS);
    const cons = (data.consultations || []).filter(c => !FOCUS || c.task_id === FOCUS);
    if (!document.getElementById('cTaskId').value && tasks.length) {{
      document.getElementById('cTaskId').value = tasks[0].task_id;
      document.getElementById('dTaskId').value = tasks[0].task_id;
    }}
    document.getElementById('tasks').innerHTML = tasks.length ? tasks.map(t => {{
      const prompt = t.atomic_prompt || `@AI-Personas Claim delegated task ${{t.task_id}} (${{t.mode || 'task'}}) and consult ${{t.actor}} via personas_consult_persona.`;
      const milestones = (t.progress_milestones || []).map(m => `<li>${{esc(m.milestone)}}</li>`).join('');
      return `<div class="row">
        <div><strong><code>${{esc(t.task_id)}}</code></strong><span class="badge">${{esc(t.status)}}</span><span class="badge">${{esc(t.surface)}}</span>${{t.mode ? `<span class="badge">${{esc(t.mode)}}</span>` : ''}}${{t.model ? `<span class="badge">${{esc(t.model)}}</span>` : ''}}</div>
        <div class="muted">persona: ${{esc(t.actor)}} &middot; work: ${{esc(t.work)}} &middot; brief_ref: <code>${{esc(t.brief_reference || '')}}</code></div>
        <div style="margin-top:4px">${{esc(t.brief || '')}}</div>
        ${{milestones ? `<ul class="muted" style="margin:6px 0 0 18px">${{milestones}}</ul>` : ''}}
        ${{t.result_summary ? `<div style="margin-top:6px;color:#93c5fd"><strong>Delivered Readout (<code>${{esc(t.result_reference || '')}}</code>):</strong> ${{esc(t.result_summary)}}</div>` : ''}}
        <button data-prompt="${{esc(prompt + '\n\nBrief:\n' + (t.brief || ''))}}" onclick="navigator.clipboard.writeText(this.dataset.prompt)">Copy Prompt + Brief for Gemini</button>
      </div>`;
    }}).join('') : 'No delegated tasks yet.';
    document.getElementById('consultations').innerHTML = cons.length ? cons.map(c => `<div class="row">
      <div><strong><code>${{esc(c.consultation_id)}}</code></strong><span class="badge">${{esc(c.effective_status || c.status)}}</span></div>
      <div class="muted">task: ${{esc(c.task_id)}} &rarr; persona: ${{esc(c.target_actor)}}</div>
      <div style="margin-top:4px">Q: ${{esc(c.question || '')}}</div>
      ${{c.reply ? `<div style="margin-top:4px;color:#86efac">A: ${{esc(c.reply)}} <button class="secondary" data-ans="${{esc(c.reply)}}" onclick="navigator.clipboard.writeText(this.dataset.ans)">Copy Reply</button></div>` : '<div class="muted" style="margin-top:4px">Awaiting live persona deliberation...</div>'}}
    </div>`).join('') : 'No consultations opened yet.';
  }} catch (err) {{
    document.getElementById('tasks').textContent = 'Error loading state: ' + err;
  }}
}}
document.getElementById('consultBtn').addEventListener('click', async () => {{
  const el = document.getElementById('consultStatus');
  el.textContent = 'Consulting live persona...';
  const r = await fetch('/workcell/api/consult', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('cTaskId').value.trim(),
      target_persona: document.getElementById('cPersona').value.trim(),
      question: document.getElementById('cQuestion').value.trim()
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
document.getElementById('progressBtn').addEventListener('click', async () => {{
  const el = document.getElementById('deliverStatus');
  const r = await fetch('/workcell/api/progress', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('dTaskId').value.trim(),
      milestone: document.getElementById('dSummary').value.trim()
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
document.getElementById('completeBtn').addEventListener('click', async () => {{
  const el = document.getElementById('deliverStatus');
  const r = await fetch('/workcell/api/complete', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{
      task_id: document.getElementById('dTaskId').value.trim(),
      summary: document.getElementById('dSummary').value.trim(),
      artifacts: []
    }})
  }});
  el.textContent = JSON.stringify(await r.json(), null, 2);
  refresh();
}});
refresh();
setInterval(refresh, 1500);
</script>
</body>
</html>"#
    )
}

async fn write_http(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_empty(stream: &mut TcpStream, status: u16, extra_headers: &str) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_no_store(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nPragma: no-cache\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_redirect(stream: &mut TcpStream, location: &str, extra_headers: &str) {
    let resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-store\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_unauthorized(
    stream: &mut TcpStream,
    resource_metadata_url: &str,
    message: &str,
    extra_headers: &str,
) {
    let body = json!({
        "error": "invalid_token",
        "error_description": message
    })
    .to_string();
    let resp = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer resource_metadata=\"{resource_metadata_url}\"\r\nCache-Control: no-store\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

fn handle_workspace_list_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let sub_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
    let recursive = args.get("recursive").and_then(Value::as_bool).unwrap_or(true);
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(if recursive { 3 } else { 1 })
        .clamp(1, 4) as usize;
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(150)
        .clamp(1, 200) as usize;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let scan_root = if sub_path.is_empty() || sub_path == "." {
        canon_root.clone()
    } else {
        let p = Path::new(sub_path);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || crate::secret_hygiene::is_sensitive_workspace_filename(sub_path)
        {
            return Err("path denied (outside working directory or sensitive)".to_owned());
        }
        let target = std::fs::canonicalize(canon_root.join(p))
            .map_err(|e| format!("cannot resolve path '{sub_path}': {e}"))?;
        if !target.starts_with(&canon_root) {
            return Err("path escapes working directory".to_owned());
        }
        target
    };
    let entries = workcell::list_workspace_files_bounded(&canon_root, &scan_root, max_depth, max_entries);
    Ok(json!({
        "working_directory": canon_root.display().to_string(),
        "count": entries.len(),
        "entries": entries,
    }))
}

fn handle_workspace_search_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "query is required".to_owned())?;
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let path_prefix = args
        .get("path_prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .trim_start_matches("./");
    let max_matches = args
        .get("max_matches")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 50) as usize;
    let query_low = query.to_ascii_lowercase();
    let files = workcell::list_workspace_files_bounded(&canon_root, &canon_root, 4, 250);
    let live = crate::secret_hygiene::LiveSecretSet::default();
    let mut matches = Vec::new();
    for rel in files {
        if rel.ends_with('/') {
            continue;
        }
        if !path_prefix.is_empty() && !rel.starts_with(path_prefix) {
            continue;
        }
        let full = canon_root.join(&rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.iter().take(1024).any(|&b| b == 0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&query_low) {
                let snippet: String = line.chars().take(240).collect();
                let redacted = crate::secret_hygiene::redact_text(&snippet, &live).text;
                matches.push(json!({
                    "path": rel,
                    "line": idx + 1,
                    "excerpt": redacted,
                }));
                if matches.len() >= max_matches {
                    break;
                }
            }
        }
        if matches.len() >= max_matches {
            break;
        }
    }
    Ok(json!({
        "query": query,
        "count": matches.len(),
        "matches": matches,
    }))
}

fn handle_workspace_read_tool(
    workspace_root: &Path,
    bearer: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or_else(|| "path is required".to_owned())?;
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let task_id = args.get("task_id").and_then(Value::as_str);
    let workdir = workcell::resolve_authorized_task_workdir(
        &store.db,
        task_id,
        bearer,
        gateway_verified,
    )
    .map_err(|e| e.to_string())?;
    let canon_root = std::fs::canonicalize(&workdir).map_err(|e| e.to_string())?;
    let p = Path::new(raw_path);
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("path denied (parent traversal not allowed)".to_owned());
    }
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        canon_root.join(p)
    };
    let canon_target =
        std::fs::canonicalize(&joined).map_err(|e| format!("cannot open '{raw_path}': {e}"))?;
    let rel = canon_target
        .strip_prefix(&canon_root)
        .map_err(|_| "path escapes working directory".to_owned())?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() || crate::secret_hygiene::is_sensitive_workspace_filename(&rel_str) {
        return Err("path denied (sensitive file)".to_owned());
    }
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts
        .open(&canon_target)
        .map_err(|e| format!("open failed: {e}"))?;
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("target is not a regular file".to_owned());
    }
    let mut buf = Vec::new();
    f.take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > 2 * 1024 * 1024 {
        return Err("file exceeds 2 MiB limit".to_owned());
    }
    let text = String::from_utf8(buf).map_err(|_| "file is not valid UTF-8 text".to_owned())?;
    let start_line = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(400)
        .clamp(1, 1000) as usize;
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let slice: String = all_lines
        .into_iter()
        .skip(start_line - 1)
        .take(limit)
        .collect::<Vec<_>>()
        .join("\n");
    let redacted =
        crate::secret_hygiene::redact_text(&slice, &crate::secret_hygiene::LiveSecretSet::default())
            .text;
    Ok(json!({
        "path": rel_str,
        "start_line": start_line,
        "total_lines": total_lines,
        "content": redacted,
    }))
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

#[cfg(test)]
mod workspace_tools_tests {
    use super::*;

    const SAMPLE_OPENAI_KEY: &str = "sk-proj-Ab9Cd8Ef7Gh6Ij5Kl4Mn3Op2Qr1St0UvWx";
    const SAMPLE_GOOGLE_KEY: &str = "AIzaSyB7kL9mN2pQ4rS6tU8vW0xY1zA3bC5dE7f";

    fn setup_workspace_with_active_task() -> (tempfile::TempDir, PathBuf, String, String) {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let state_dir = tmp.path().join("state");
        let workdir = tmp.path().join("project");
        std::fs::create_dir_all(workdir.join("notes")).expect("create notes dir");
        std::fs::create_dir_all(workdir.join(".git/hooks")).expect("create .git/hooks dir");
        std::fs::create_dir_all(workdir.join(".agents/workcells"))
            .expect("create .agents/workcells dir");

        std::fs::write(
            tmp.path().join("outside_secret.txt"),
            "OUTSIDE_SECRET_DATA\n",
        )
        .expect("write outside file");

        std::fs::write(
            workdir.join("README.md"),
            "# Demo Workspace\nSafe project overview.\n",
        )
        .expect("write README.md");
        std::fs::write(
            workdir.join("notes/target.txt"),
            format!(
                "NONCE_VERIFY_42\nopenai={SAMPLE_OPENAI_KEY}\ngoogle={SAMPLE_GOOGLE_KEY}\n"
            ),
        )
        .expect("write notes/target.txt");
        std::fs::write(workdir.join(".env.example"), "API_KEY=replace-me\n")
            .expect("write .env.example");

        std::fs::write(
            workdir.join(".env"),
            "OPENAI_API_KEY=super-secret-env-value-999\n",
        )
        .expect("write .env");
        std::fs::write(
            workdir.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .expect("write .git/config");
        std::fs::write(
            workdir.join(".git/hooks/pre-commit"),
            "#!/bin/sh\necho hook\n",
        )
        .expect("write .git/hooks/pre-commit");
        std::fs::write(
            workdir.join(".agents/workcells/wc_1.json"),
            r#"{"lease_token":"ap_lease_secret1234567890"}"#,
        )
        .expect("write .agents/workcells/wc_1.json");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                tmp.path().join("outside_secret.txt"),
                workdir.join("escape_link.txt"),
            )
            .expect("create escape symlink");
        }

        let mut task_id = String::new();
        let mut lease_token = String::new();
        let workdir_str = workdir.to_string_lossy().into_owned();
        let _store = Store::create(&state_dir, |tx| {
            crate::neural::store::write(
                tx,
                "config",
                "runtime",
                0,
                &json!({ "working_directory": workdir_str }),
                None,
            )?;
            let snap_digest = crate::neural::store::put(
                tx,
                &json!({ "purpose": "work", "work": "w_test" }),
            )?;
            let ts = crate::neural::now();
            tx.execute(
                "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                 VALUES('inv_test', 'w_test', 'maya', 'accepted', ?1, NULL, NULL, ?2, ?2)",
                rusqlite::params![snap_digest, ts],
            )?;
            let receipt = workcell::dispatch_task(
                tx,
                "w_test",
                "maya",
                "inv_test",
                None,
                &workcell::WorkcellDispatchInput {
                    surface: "antigravity".to_owned(),
                    title: Some("Workspace tool verification".to_owned()),
                    brief: "Read workspace files safely".to_owned(),
                    expected_output: None,
                    lease_ttl_secs: Some(600),
                    confidential_workspace: false,
                    mode: None,
                    model: None,
                    parent_task_id: None,
                },
            )?;
            task_id = receipt.task_id;
            lease_token = receipt.lease_token;
            Ok(())
        })
        .expect("create workspace store");

        (tmp, state_dir, task_id, lease_token)
    }

    #[test]
    fn workspace_list_returns_safe_files_and_blocks_traversal_and_sensitive_paths() {
        let (_tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let listed = handle_workspace_list_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id }),
        )
        .expect("workspace list should succeed");
        let entries: Vec<&str> = listed["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(entries.contains(&"README.md"), "got {entries:?}");
        assert!(entries.contains(&"notes/"), "got {entries:?}");
        assert!(entries.contains(&"notes/target.txt"), "got {entries:?}");
        for forbidden in [".env", ".git", ".git/", ".agents", ".agents/", "escape_link.txt"] {
            assert!(
                !entries.iter().any(|e| *e == forbidden || e.starts_with(".git/") || e.starts_with(".agents/")),
                "sensitive or symlink entry leaked in list: {entries:?}"
            );
        }

        for denied in ["..", "../state", ".git", ".git/hooks", ".agents", ".env"] {
            let err = handle_workspace_list_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": denied }),
            );
            assert!(err.is_err(), "expected workspace_list path '{denied}' to be denied");
        }

        let bad_auth = handle_workspace_list_tool(
            &state_dir,
            "ap_lease_wrong_token",
            false,
            &json!({ "task_id": task_id }),
        );
        assert!(bad_auth.is_err(), "invalid lease token must be rejected");
    }

    #[test]
    fn workspace_search_finds_safe_matches_redacts_secrets_and_skips_sensitive_files() {
        let (_tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let nonce_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "NONCE_VERIFY_42" }),
        )
        .expect("workspace search for nonce should succeed");
        assert_eq!(nonce_res["count"], 1);
        assert_eq!(nonce_res["matches"][0]["path"], "notes/target.txt");
        assert_eq!(nonce_res["matches"][0]["line"], 1);

        let openai_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "openai=" }),
        )
        .expect("workspace search for openai= should succeed");
        assert_eq!(openai_res["count"], 1);
        let openai_excerpt = openai_res["matches"][0]["excerpt"]
            .as_str()
            .expect("excerpt string");
        assert!(!openai_excerpt.contains(SAMPLE_OPENAI_KEY));
        assert!(openai_excerpt.contains("[REDACTED:open_ai_api_key]"));

        let google_res = handle_workspace_search_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "query": "google=" }),
        )
        .expect("workspace search for google= should succeed");
        assert_eq!(google_res["count"], 1);
        let google_excerpt = google_res["matches"][0]["excerpt"]
            .as_str()
            .expect("excerpt string");
        assert!(!google_excerpt.contains(SAMPLE_GOOGLE_KEY));
        assert!(google_excerpt.contains("[REDACTED:google_api_key]"));

        for hidden_needle in [
            "super-secret-env-value-999",
            "repositoryformatversion",
            "ap_lease_secret1234567890",
            "OUTSIDE_SECRET_DATA",
        ] {
            let hidden = handle_workspace_search_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "query": hidden_needle }),
            )
            .expect("workspace search should succeed with 0 matches for hidden files");
            assert_eq!(
                hidden["count"], 0,
                "sensitive/outside needle '{hidden_needle}' must not appear in search results"
            );
        }
    }

    #[test]
    fn workspace_read_redacts_secrets_and_blocks_traversal_symlinks_and_sensitive_paths() {
        let (tmp, state_dir, task_id, lease_token) = setup_workspace_with_active_task();

        let target = handle_workspace_read_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "path": "notes/target.txt" }),
        )
        .expect("reading notes/target.txt should succeed");
        assert_eq!(target["path"], "notes/target.txt");
        assert_eq!(target["total_lines"], 3);
        let content = target["content"].as_str().expect("content string");
        assert!(content.contains("NONCE_VERIFY_42"));
        assert!(!content.contains(SAMPLE_OPENAI_KEY));
        assert!(!content.contains(SAMPLE_GOOGLE_KEY));
        assert!(content.contains("[REDACTED:open_ai_api_key]"));
        assert!(content.contains("[REDACTED:google_api_key]"));

        let env_template = handle_workspace_read_tool(
            &state_dir,
            &lease_token,
            false,
            &json!({ "task_id": task_id, "path": ".env.example" }),
        )
        .expect(".env.example template should remain readable");
        assert!(env_template["content"]
            .as_str()
            .unwrap_or("")
            .contains("API_KEY=replace-me"));

        let outside_abs = tmp.path().join("outside_secret.txt").display().to_string();
        for denied in [
            "../outside_secret.txt",
            "notes/../../outside_secret.txt",
            outside_abs.as_str(),
            ".env",
            ".git/config",
            ".git/hooks/pre-commit",
            ".agents/workcells/wc_1.json",
        ] {
            let err = handle_workspace_read_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": denied }),
            );
            assert!(err.is_err(), "expected workspace_read path '{denied}' to be denied");
        }

        #[cfg(unix)]
        {
            let err = handle_workspace_read_tool(
                &state_dir,
                &lease_token,
                false,
                &json!({ "task_id": task_id, "path": "escape_link.txt" }),
            );
            assert!(err.is_err(), "symlink escaping working directory must be denied");
        }
    }
}
