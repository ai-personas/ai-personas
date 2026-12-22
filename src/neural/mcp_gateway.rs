//! Embedded Streamable-HTTP MCP 2026-07-28 & 2025-11-25 Gateway with OAuth 2.1 PKCE + DCR.

use crate::neural::{store::Store, tunnel_manager, workcell};
use crate::protocol::mcp::{
    handle_static_mcp_method, oauth_authorization_server_metadata,
    oauth_protected_resource_metadata, validate_host_and_origin,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
    let header_end = loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("read error: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > 65536 {
            write_http(&mut stream, 431, "application/json", r#"{"error":"headers too large"}"#)
                .await;
            return Ok(());
        }
    };

    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = header_text.lines();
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
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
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
        )
        .await;
        return Ok(());
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len > MAX_HTTP_BODY_BYTES {
        write_http(&mut stream, 413, "application/json", r#"{"error":"payload too large"}"#).await;
        return Ok(());
    }

    let mut body = raw[(header_end + 4)..].to_vec();
    while body.len() < content_len {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|e| format!("body read error: {e}"))?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_len);

    let default_base = match local_addr {
        SocketAddr::V4(a) => format!("http://{a}"),
        SocketAddr::V6(a) => format!("http://[{}]:{}", a.ip(), a.port()),
    };

    if method == "GET" && path == "/.well-known/oauth-protected-resource" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_protected_resource_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp).await;
        return Ok(());
    }
    if method == "GET" && path == "/.well-known/oauth-authorization-server" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resp = oauth_authorization_server_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp).await;
        return Ok(());
    }
    if method == "GET" && path == "/healthz" {
        write_http(&mut stream, 200, "application/json", r#"{"ok":true}"#).await;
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
                write_http(&mut stream, 200, "application/json", &val.to_string()).await;
            }
            Err(err) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": "invalid_client_metadata", "error_description": err})
                        .to_string(),
                )
                .await;
            }
        }
        return Ok(());
    }
    if method == "GET" && path == "/oauth/authorize" {
        match handle_oauth_authorize(&oauth_state, query) {
            Ok(loc) => write_http_redirect(&mut stream, &loc).await,
            Err((code, desc)) => {
                write_http(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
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
            Ok(val) => write_http_no_store(&mut stream, 200, "application/json", &val.to_string()).await,
            Err((code, desc)) => {
                write_http_no_store(
                    &mut stream,
                    400,
                    "application/json",
                    &json!({"error": code, "error_description": desc}).to_string(),
                )
                .await;
            }
        }
        return Ok(());
    }

    if method != "POST" || !matches!(path, "/mcp" | "/") {
        write_http(&mut stream, 404, "application/json", r#"{"error":"not found"}"#).await;
        return Ok(());
    }

    let Ok(rpc) = serde_json::from_slice::<Value>(&body) else {
        write_http(
            &mut stream,
            400,
            "application/json",
            r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}"#,
        )
        .await;
        return Ok(());
    };

    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let rpc_method = rpc.get("method").and_then(Value::as_str).unwrap_or("");
    let params = rpc.get("params").cloned().unwrap_or_else(|| json!({}));

    if let Some(static_resp) = handle_static_mcp_method(&id, rpc_method, &params) {
        write_http(&mut stream, 200, "application/json", &static_resp.to_string()).await;
        return Ok(());
    }

    if rpc_method == "tools/call" {
        let base = cfg.public_base_url.as_deref().unwrap_or(&default_base);
        let resource_metadata_url =
            format!("{}/.well-known/oauth-protected-resource", base.trim_end_matches('/'));
        let bearer = headers
            .get("authorization")
            .and_then(|v| {
                let (scheme, tok) = v.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then(|| tok.trim())
            })
            .unwrap_or("");
        if bearer.is_empty() {
            write_http_unauthorized(&mut stream, &resource_metadata_url, "missing bearer token")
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
            )
            .await;
            return Ok(());
        }

        let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        let resp_val = match tool_name {
            "personas_claim_delegated_task" => {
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
            _ => Err(format!("unknown MCP tool '{tool_name}'")),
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
            Err(err) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": err }
            }),
        };
        write_http(&mut stream, 200, "application/json", &envelope.to_string()).await;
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
    let target = args.get("target_persona").and_then(Value::as_str).ok_or_else(|| "missing target_persona".to_owned())?;
    let question = args.get("question").and_then(Value::as_str).ok_or_else(|| "missing question".to_owned())?;
    let options: Vec<String> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(ToOwned::to_owned)).collect())
        .unwrap_or_default();

    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let (consultation_id, _seq) = store
        .transaction(|tx| {
            workcell::open_consultation_with_auth(
                tx,
                task_id,
                lease_token,
                gateway_verified,
                target,
                question,
                &options,
            )
        })
        .map_err(|e| e.to_string())?;

    let deadline = tokio::time::Instant::now() + CONSULTATION_WAIT_BOUND;
    loop {
        if let Ok(view) = workcell::poll_consultation(&store.db, &consultation_id) {
            if view.status == "completed" {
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
    serde_json::to_value(view).map_err(|e| e.to_string())
}

fn handle_report_progress_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    gateway_verified: bool,
    args: &Value,
) -> Result<Value, String> {
    let task_id = args.get("task_id").and_then(Value::as_str).ok_or_else(|| "missing task_id".to_owned())?;
    let milestone = args.get("milestone").and_then(Value::as_str).ok_or_else(|| "missing milestone".to_owned())?;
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
        .ok_or_else(|| "missing artifacts array".to_owned())?;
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
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

async fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_no_store(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nPragma: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_redirect(stream: &mut TcpStream, location: &str) {
    let resp = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn write_http_unauthorized(stream: &mut TcpStream, resource_metadata_url: &str, message: &str) {
    let body = json!({
        "error": "invalid_token",
        "error_description": message
    })
    .to_string();
    let resp = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer resource_metadata=\"{resource_metadata_url}\"\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::neural::{now, store};
    use rusqlite::params;
    use tempfile::TempDir;

    #[tokio::test]
    async fn oauth21_pkce_and_5_tool_mcp_lifecycle_end_to_end() {
        let dir = TempDir::new().unwrap();
        let mut s = Store::create(dir.path(), |_| Ok(())).unwrap();
        let task = s
            .transaction(|tx| {
                let ts = now();
                let snap = store::put_bytes(tx, "application/json", b"{}")?;
                tx.execute(
                    "INSERT INTO invocations(id, work, actor, state, snapshot, response, receipt, created, updated)
                     VALUES('inv1', 'w1', 'architect', 'completed', ?1, NULL, NULL, ?2, ?2)",
                    params![snap, ts],
                )?;
                workcell::dispatch_task(
                    tx,
                    "w1",
                    "architect",
                    "inv1",
                    None,
                    &workcell::WorkcellDispatchInput {
                        surface: "gemini_web_tasks".into(),
                        brief: "Run Gemini Task research".into(),
                        expected_output: Some("Verified table".into()),
                        lease_ttl_secs: Some(600),
                        confidential_workspace: false,
                    },
                )
            })
            .unwrap();

        let gw = spawn_mcp_gateway(
            0,
            McpGatewayConfig {
                workspace_root: dir.path().to_path_buf(),
                public_base_url: Some("https://studio-wave4.example.ts.net".to_owned()),
                allowed_public_hosts: vec![],
                bootstrap_bearer_token: Some("ap_boot_secret".to_owned()),
            },
        )
        .await
        .unwrap();
        let port = gw.port();

        async fn http_req(port: u16, method: &str, path: &str, hdrs: &[(&str, &str)], body: &str) -> (u16, BTreeMap<String, String>, String) {
            let mut h = String::new();
            for (k, v) in hdrs {
                h.push_str(&format!("{k}: {v}\r\n"));
            }
            let raw = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{h}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let mut st = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            st.write_all(raw.as_bytes()).await.unwrap();
            let mut out = Vec::new();
            st.read_to_end(&mut out).await.unwrap();
            let txt = String::from_utf8(out).unwrap();
            let (head, b) = txt.split_once("\r\n\r\n").unwrap();
            let mut lines = head.lines();
            let code: u16 = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            let mut map = BTreeMap::new();
            for l in lines {
                if let Some((k, v)) = l.split_once(':') {
                    map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            (code, map, b.to_owned())
        }

        // OAuth 2.1 DCR -> Authorize (PKCE S256) -> Token
        let (sc, _, dcr_b) = http_req(
            port,
            "POST",
            "/oauth/register",
            &[("Content-Type", "application/json")],
            r#"{"client_name":"Gemini Connected App","redirect_uris":["http://127.0.0.1:9999/cb"],"token_endpoint_auth_method":"none"}"#,
        )
        .await;
        assert_eq!(sc, 200);
        let dcr: Value = serde_json::from_str(&dcr_b).unwrap();
        let cid = dcr["client_id"].as_str().unwrap();

        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        let (sc2, hdr2, _) = http_req(
            port,
            "GET",
            &format!("/oauth/authorize?response_type=code&client_id={cid}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&code_challenge={challenge}&code_challenge_method=S256&state=xyz"),
            &[],
            "",
        )
        .await;
        assert_eq!(sc2, 302);
        let loc_url = Url::parse(hdr2.get("location").unwrap()).unwrap();
        let auth_code = loc_url.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();

        let form = format!("grant_type=authorization_code&code={auth_code}&code_verifier={verifier}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&client_id={cid}");
        let (sc3, _, tok_b) = http_req(
            port,
            "POST",
            "/oauth/token",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &form,
        )
        .await;
        assert_eq!(sc3, 200);
        let tok_json: Value = serde_json::from_str(&tok_b).unwrap();
        let oauth_access = tok_json["access_token"].as_str().unwrap();
        assert!(oauth_access.starts_with("ap_oauth_"));

        // Missing bearer -> 401 Unauthorized with RFC 9728 WWW-Authenticate
        let (sc401, h401, _) = http_req(
            port,
            "POST",
            "/mcp",
            &[("Content-Type", "application/json")],
            &json!({"jsonrpc":"2.0","id":0,"method":"tools/call","params":{"name":"personas_claim_delegated_task","arguments":{}}}).to_string(),
        )
        .await;
        assert_eq!(sc401, 401);
        assert!(h401.get("www-authenticate").unwrap().contains("/.well-known/oauth-protected-resource"));

        // MCP claim -> report_progress -> complete_task using the OAuth 2.1 PKCE-minted token!
        let auth_hdr = format!("Bearer {oauth_access}");
        let (_, _, claim_b) = http_req(
            port,
            "POST",
            "/mcp",
            &[("Content-Type", "application/json"), ("Authorization", &auth_hdr)],
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"personas_claim_delegated_task","arguments":{}}}).to_string(),
        )
        .await;
        let claim_rpc: Value = serde_json::from_str(&claim_b).unwrap();
        let claimed: Value = serde_json::from_str(claim_rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(claimed["task_id"], task.task_id);

        let (_, _, prog_b) = http_req(
            port,
            "POST",
            "/mcp",
            &[("Content-Type", "application/json"), ("Authorization", &auth_hdr)],
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"personas_report_progress","arguments":{"task_id":task.task_id,"milestone":"Notebook verified"}}}).to_string(),
        )
        .await;
        assert!(prog_b.contains("Notebook verified"));

        let (_, _, comp_b) = http_req(
            port,
            "POST",
            "/mcp",
            &[("Content-Type", "application/json"), ("Authorization", &auth_hdr)],
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"personas_complete_task","arguments":{"task_id":task.task_id,"summary":"All subtasks done","artifacts":["report.md"]}}}).to_string(),
        )
        .await;
        assert!(comp_b.contains("completed"));
        gw.shutdown();
    }
}
