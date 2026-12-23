//! Dual-dialect Streamable-HTTP MCP wire framing (`2026-07-28` & `2025-11-25`),
//! browser DNS-rebinding `Host`/`Origin` guards, OAuth 2.1 DCR + PKCE metadata,
//! and Transport C `ap-envelope/v1` warm-browser handoff envelopes.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const MCP_VERSION_2026: &str = "2026-07-28";
pub const MCP_VERSION_2025: &str = "2025-11-25";
pub const ALLOWED_WEB_ORIGINS: &[&str] = &[
    "gemini.google.com",
    "aistudio.google.com",
    "claude.ai",
    "chatgpt.com",
];

fn parse_host_without_port(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_open) = trimmed.strip_prefix('[') {
        let (ipv6, rest) = after_open.split_once(']')?;
        if ipv6.is_empty() {
            return None;
        }
        if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return None;
            }
        }
        return Some(ipv6);
    }
    if let Some((host, port_str)) = trimmed.split_once(':') {
        if host.is_empty() || port_str.is_empty() || port_str.contains(':') || port_str.parse::<u16>().is_err() {
            return None;
        }
        return Some(host);
    }
    Some(trimmed)
}

/// Validate `Host` and optional `Origin` headers to block browser DNS-rebinding against `127.0.0.1`.
pub fn validate_host_and_origin(
    host: Option<&str>,
    origin: Option<&str>,
    allowed_public_hosts: &[String],
) -> Result<(), &'static str> {
    let Some(host_val) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("missing Host header");
    };
    let Some(host_no_port) = parse_host_without_port(host_val) else {
        return Err("malformed Host header");
    };

    let is_loopback = host_no_port == "127.0.0.1"
        || host_no_port == "::1"
        || host_no_port.eq_ignore_ascii_case("localhost");
    let host_allowed = |candidate: &str, allowed: &[String]| {
        allowed.iter().any(|entry| {
            let e = entry.trim();
            let normalized = if e.contains("://") {
                url::Url::parse(e)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_else(|| e.to_owned())
            } else {
                e.to_owned()
            };
            let bare = normalized
                .strip_prefix('[')
                .and_then(|s| s.split(']').next())
                .unwrap_or_else(|| normalized.split(':').next().unwrap_or(&normalized));
            bare.eq_ignore_ascii_case(candidate)
        })
    };
    let is_allowed_public = host_allowed(host_no_port, allowed_public_hosts);
    if !is_loopback && !is_allowed_public {
        return Err("disallowed Host header (DNS-rebinding guard)");
    }

    if let Some(orig) = origin.map(str::trim).filter(|s| !s.is_empty()) {
        let Ok(parsed) = url::Url::parse(orig) else {
            return Err("invalid Origin header");
        };
        let Some(orig_host) = parsed.host_str() else {
            return Err("Origin missing host");
        };
        let orig_host_bare = orig_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(orig_host);
        let orig_is_loopback = orig_host_bare == "127.0.0.1"
            || orig_host_bare == "::1"
            || orig_host_bare.eq_ignore_ascii_case("localhost");
        let scheme = parsed.scheme();
        let orig_ok = if orig_is_loopback {
            matches!(scheme, "http" | "https")
        } else {
            scheme == "https"
                && (ALLOWED_WEB_ORIGINS
                    .iter()
                    .any(|h| orig_host_bare.eq_ignore_ascii_case(h))
                    || host_allowed(orig_host_bare, allowed_public_hosts))
        };
        if !orig_ok {
            return Err("disallowed Origin header");
        }
    }
    Ok(())
}

/// Build RFC 9728 OAuth 2.1 Protected Resource Metadata (`/.well-known/oauth-protected-resource`).
pub fn oauth_protected_resource_metadata(public_base_url: &str) -> Value {
    let base = public_base_url.trim_end_matches('/');
    json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["workcell:consult", "workcell:status"]
    })
}

/// Build RFC 8414 OAuth 2.1 Authorization Server Metadata (`/.well-known/oauth-authorization-server`).
pub fn oauth_authorization_server_metadata(public_base_url: &str) -> Value {
    let base = public_base_url.trim_end_matches('/');
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post"]
    })
}

pub const MCP_DISCOVERY_TTL_MS: u64 = 300_000;
pub const MCP_DISCOVERY_CACHE_SCOPE: &str = "private";

/// Canonical 5-tool MCP 2026-07-28 manifest advertised by the embedded Persona Studio gateway.
pub fn mcp_tool_catalog() -> Value {
    json!([
        {
            "name": "personas_claim_delegated_task",
            "description": "Claim a queued or running delegated task using the caller's ap_lease_* Bearer token and return its full brief, workspace context summary, and expected deliverables.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "task_id": { "type": "string" }
                }
            }
        },
        {
            "name": "personas_consult_persona",
            "description": "Consult the owning persona mid-task. Waits up to 20 seconds for an immediate grounded reply, or returns a poll ticket for personas_poll_consultation.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["task_id", "target_persona", "question"],
                "properties": {
                    "task_id": { "type": "string" },
                    "target_persona": { "type": "string" },
                    "question": { "type": "string" },
                    "options": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "personas_poll_consultation",
            "description": "Poll a pending persona consultation by consultation_id until the persona commits its DecisionV5 reply.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["consultation_id"],
                "properties": {
                    "consultation_id": { "type": "string" }
                }
            }
        },
        {
            "name": "personas_report_progress",
            "description": "Append a milestone progress event for an active delegated task in neural.sqlite.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["task_id", "milestone"],
                "properties": {
                    "task_id": { "type": "string" },
                    "milestone": { "type": "string" }
                }
            }
        },
        {
            "name": "personas_complete_task",
            "description": "Complete a delegated task by storing its result and artifacts in CAS objects, marking delegated_tasks.status = 'completed', and emitting a completion event.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["task_id", "summary", "artifacts"],
                "properties": {
                    "task_id": { "type": "string" },
                    "summary": { "type": "string" },
                    "artifacts": {
                        "type": "array",
                        "items": {
                            "anyOf": [{ "type": "string" }, { "type": "object" }]
                        }
                    }
                }
            }
        }
    ])
}

/// Return `true` for JSON-RPC 2.0 notifications (absent `"id"` field).
pub fn is_jsonrpc_notification(rpc: &Value) -> bool {
    let has_id = rpc.get("id").is_some_and(|v| !v.is_null());
    let is_notif_method = rpc
        .get("method")
        .and_then(Value::as_str)
        .is_some_and(|m| m.starts_with("notifications/"));
    !has_id && is_notif_method
}

/// Handle dual-dialect MCP JSON-RPC discovery / initialization methods (`server/discover`, `initialize`, `tools/list`).
pub fn handle_static_mcp_method(id: &Value, method: &str, params: &Value) -> Option<Value> {
    match method {
        "server/discover" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": MCP_VERSION_2026,
                "ttlMs": MCP_DISCOVERY_TTL_MS,
                "cacheScope": MCP_DISCOVERY_CACHE_SCOPE,
                "serverInfo": { "name": "ai-personas-studio", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "tools": { "listChanged": true } },
                "tools": mcp_tool_catalog()
            }
        })),
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_VERSION_2025);
            let negotiated = if requested == MCP_VERSION_2026 {
                MCP_VERSION_2026
            } else {
                MCP_VERSION_2025
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": negotiated,
                    "serverInfo": { "name": "ai-personas-studio", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "tools": { "listChanged": true } }
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "ttlMs": MCP_DISCOVERY_TTL_MS,
                "cacheScope": MCP_DISCOVERY_CACHE_SCOPE,
                "tools": mcp_tool_catalog()
            }
        })),
        _ => None,
    }
}

/// Transport C (`ap-envelope/v1`) compact signed handoff envelope for warm OS browser workflows
/// (non-US/Workspace Gemini accounts, ChatGPT Plus web, or tunnel-free machines).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApEnvelopeV1 {
    pub schema: String,
    pub task_id: String,
    pub actor: String,
    pub direction: String,
    pub body: String,
    pub sha256: String,
}

impl ApEnvelopeV1 {
    pub fn issue(task_id: &str, actor: &str, direction: &str, body: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(task_id.as_bytes());
        hasher.update(b"\n");
        hasher.update(actor.as_bytes());
        hasher.update(b"\n");
        hasher.update(direction.as_bytes());
        hasher.update(b"\n");
        hasher.update(body.as_bytes());
        Self {
            schema: "ap-envelope/v1".to_owned(),
            task_id: task_id.to_owned(),
            actor: actor.to_owned(),
            direction: direction.to_owned(),
            body: body.to_owned(),
            sha256: hex::encode(hasher.finalize()),
        }
    }

    pub fn verify(&self) -> bool {
        if self.schema != "ap-envelope/v1" {
            return false;
        }
        let expected = Self::issue(&self.task_id, &self.actor, &self.direction, &self.body);
        self.sha256 == expected.sha256
    }
}
