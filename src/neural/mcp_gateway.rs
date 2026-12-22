//! Embedded `tokio::net::TcpListener` Streamable-HTTP MCP Gateway (`POST /mcp` & `POST /`).
//!
//! Zero `axum` / `rmcp` dependencies. Enforces DNS-rebinding `Host`/`Origin` allowlists,
//! serves OAuth 2.1 RFC 9728 / RFC 8414 discovery metadata, and defeats 30-60s cloud MCP
//! timeouts via a 20-second bounded `tokio::sync::watch` wait + `personas_poll_consultation`.

use crate::neural::{store::Store, workcell};
use crate::protocol::mcp::{
    handle_static_mcp_method, oauth_authorization_server_metadata,
    oauth_protected_resource_metadata, validate_host_and_origin,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

pub const CONSULTATION_WAIT_BOUND: Duration = Duration::from_secs(20);
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct McpGatewayConfig {
    pub workspace_root: PathBuf,
    pub public_base_url: Option<String>,
    pub allowed_public_hosts: Vec<String>,
}

pub struct McpGatewayHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    pub consultation_notify: watch::Sender<u64>,
}

impl McpGatewayHandle {
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn notify_consultation_answered(&self) {
        let next = self.consultation_notify.borrow().wrapping_add(1);
        let _ = self.consultation_notify.send(next);
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Bind and spawn the embedded loopback Streamable-HTTP MCP gateway on `127.0.0.1:<port>` (0 = ephemeral).
pub async fn spawn_mcp_gateway(
    port: u16,
    config: McpGatewayConfig,
) -> Result<McpGatewayHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("failed to bind MCP gateway on 127.0.0.1:{port}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read MCP gateway local_addr: {e}"))?;
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (consultation_notify, consultation_rx) = watch::channel(0u64);
    let cfg = Arc::new(config);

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
                    let rx_c = consultation_rx.clone();
                    tokio::spawn(async move {
                        let _ = handle_connection(stream, cfg_c, rx_c).await;
                    });
                }
            }
        }
    });

    Ok(McpGatewayHandle {
        local_addr,
        shutdown_tx,
        consultation_notify,
    })
}

async fn handle_connection(
    mut stream: TcpStream,
    cfg: Arc<McpGatewayConfig>,
    mut consult_rx: watch::Receiver<u64>,
) -> Result<(), String> {
    let mut buf = vec![0u8; 8192];
    let mut raw = Vec::new();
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
        if raw.len() > 64 * 1024 {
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
    let path = parts.next().unwrap_or("/");

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    if let Err(msg) = validate_host_and_origin(
        headers.get("host").map(String::as_str),
        headers.get("origin").map(String::as_str),
        &cfg.allowed_public_hosts,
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

    if method == "GET" && path == "/.well-known/oauth-protected-resource" {
        let base = cfg
            .public_base_url
            .as_deref()
            .unwrap_or("http://127.0.0.1");
        let resp = oauth_protected_resource_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp).await;
        return Ok(());
    }
    if method == "GET" && path == "/.well-known/oauth-authorization-server" {
        let base = cfg
            .public_base_url
            .as_deref()
            .unwrap_or("http://127.0.0.1");
        let resp = oauth_authorization_server_metadata(base).to_string();
        write_http(&mut stream, 200, "application/json", &resp).await;
        return Ok(());
    }
    if method == "GET" && path == "/healthz" {
        write_http(&mut stream, 200, "application/json", r#"{"ok":true}"#).await;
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
        let bearer = headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        let resp_val = match tool_name {
            "personas_consult_persona" => {
                handle_consult_tool(&cfg.workspace_root, bearer, &args, &mut consult_rx).await
            }
            "personas_poll_consultation" => handle_poll_tool(&cfg.workspace_root, &args),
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

async fn handle_consult_tool(
    workspace_root: &PathBuf,
    lease_token: &str,
    args: &Value,
    consult_rx: &mut watch::Receiver<u64>,
) -> Result<Value, String> {
    let task_id = args
        .get("task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing task_id".to_owned())?;
    let target = args
        .get("target_persona")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing target_persona".to_owned())?;
    let question = args
        .get("question")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing question".to_owned())?;
    let options: Vec<String> = args
        .get("options")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let (consultation_id, _seq) = store
        .transaction(|tx| {
            workcell::open_consultation(tx, task_id, lease_token, target, question, &options)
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
            let view = workcell::poll_consultation(&store.db, &consultation_id)
                .map_err(|e| e.to_string())?;
            return serde_json::to_value(view).map_err(|e| e.to_string());
        }
        let remaining = deadline.saturating_duration_since(now);
        let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), consult_rx.changed()).await;
    }
}

fn handle_poll_tool(workspace_root: &PathBuf, args: &Value) -> Result<Value, String> {
    let cid = args
        .get("consultation_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing consultation_id".to_owned())?;
    let store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let view = workcell::poll_consultation(&store.db, cid).map_err(|e| e.to_string())?;
    serde_json::to_value(view).map_err(|e| e.to_string())
}

async fn write_http(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}
