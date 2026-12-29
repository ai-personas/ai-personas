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
    "notebooklm.google.com",
    "notebook.google.com",
    "aistudio.google.com",
    "accounts.google.com",
    "workspace.google.com",
    "assistant.google.com",
    "claude.ai",
    "chatgpt.com",
];

/// Strictly validate a Chromium Manifest V3 extension origin (`chrome-extension://<32-a-to-p>`).
pub fn is_valid_chrome_extension_origin(origin: &str) -> bool {
    let Some(rest) = origin.trim().strip_prefix("chrome-extension://") else {
        return false;
    };
    rest.len() == 32 && rest.bytes().all(|b| matches!(b, b'a'..=b'p'))
}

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
        let orig_ok = if is_loopback && is_valid_chrome_extension_origin(orig) {
            true
        } else if orig_is_loopback {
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
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "scopes_supported": ["workcell:consult", "workcell:status"]
    })
}

pub const MCP_DISCOVERY_TTL_MS: u64 = 300_000;
pub const MCP_DISCOVERY_CACHE_SCOPE: &str = "private";

/// Canonical MCP 2026-07-28 manifest advertised by the embedded Persona Studio gateway
/// (5 workcell coordination tools + 3 strictly read-only, workspace-confined, secret-filtered workspace exploration tools).
pub fn mcp_tool_catalog() -> Value {
    json!([
        {
            "name": "personas_claim_delegated_task",
            "description": "Claim a queued or running delegated task using the caller's ap_lease_* Bearer token and return its full brief, workspace file inventory, and expected deliverables.",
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
                "required": ["task_id", "summary"],
                "properties": {
                    "task_id": { "type": "string" },
                    "summary": { "type": "string" },
                    "artifacts": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            }
        },
        {
            "name": "personas_workspace_list",
            "description": "Safely list non-hidden, non-sensitive files and directories inside the task's working directory (use instead of shell ls/find).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "task_id": { "type": "string" },
                    "path": { "type": "string" },
                    "recursive": { "type": "boolean" },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 4 },
                    "max_entries": { "type": "integer", "minimum": 1, "maximum": 200 }
                }
            }
        },
        {
            "name": "personas_workspace_search",
            "description": "Safely search text across non-hidden, non-sensitive files inside the task's working directory with automatic secret redaction (use instead of shell grep/rg).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "task_id": { "type": "string" },
                    "query": { "type": "string" },
                    "path_prefix": { "type": "string" },
                    "max_matches": { "type": "integer", "minimum": 1, "maximum": 50 }
                }
            }
        },
        {
            "name": "personas_workspace_read",
            "description": "Safely read a UTF-8 text file inside the task's working directory (symlink-safe, secret-filtered and redacted).",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "task_id": { "type": "string" },
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }
                }
            }
        }
    ])
}

/// Return `true` for JSON-RPC 2.0 notifications (absent `"id"` member per §4.1)
/// or client JSON-RPC responses. Requests carrying `"id": null` are NOT notifications
/// and must still receive a response.
pub fn is_jsonrpc_notification(rpc: &Value) -> bool {
    let has_id = rpc.get("id").is_some();
    let has_method = rpc.get("method").and_then(Value::as_str).is_some();
    if !has_id && has_method {
        return true;
    }
    !has_method && (rpc.get("result").is_some() || rpc.get("error").is_some())
}

const SUPPORTED_MCP_VERSIONS: &[&str] = &[
    MCP_VERSION_2026,
    MCP_VERSION_2025,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// Handle dual-dialect MCP JSON-RPC discovery / initialization methods (`server/discover`, `initialize`, `tools/list`, `resources/list`, `prompts/list`).
pub fn handle_static_mcp_method(id: &Value, method: &str, params: &Value) -> Option<Value> {
    match method {
        "server/discover" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resultType": "complete",
                "protocolVersion": MCP_VERSION_2026,
                "supportedVersions": SUPPORTED_MCP_VERSIONS,
                "ttlMs": MCP_DISCOVERY_TTL_MS,
                "cacheScope": MCP_DISCOVERY_CACHE_SCOPE,
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "ai-personas-studio",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                },
                "serverInfo": { "name": "ai-personas-studio", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "tools": { "listChanged": false } },
                "tools": mcp_tool_catalog()
            }
        })),
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_VERSION_2025);
            let negotiated = if SUPPORTED_MCP_VERSIONS.contains(&requested) {
                requested
            } else {
                MCP_VERSION_2025
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": negotiated,
                    "serverInfo": { "name": "ai-personas-studio", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "tools": { "listChanged": false } }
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
                "resultType": "complete",
                "ttlMs": MCP_DISCOVERY_TTL_MS,
                "cacheScope": MCP_DISCOVERY_CACHE_SCOPE,
                "tools": mcp_tool_catalog()
            }
        })),
        "resources/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "resources": [] }
        })),
        "resources/templates/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "resourceTemplates": [] }
        })),
        "prompts/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "prompts": [] }
        })),
        _ => None,
    }
}

/// Transport C (`ap-envelope/v1`) compact integrity-checked (SHA-256) handoff envelope for warm OS
/// browser workflows (non-US/Workspace Gemini accounts, ChatGPT Plus web, or tunnel-free machines).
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
    fn has_disallowed_header_chars(field: &str) -> bool {
        field.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0'))
    }

    pub fn issue(task_id: &str, actor: &str, direction: &str, body: &str) -> Self {
        let sha256 = if Self::has_disallowed_header_chars(task_id)
            || Self::has_disallowed_header_chars(actor)
            || Self::has_disallowed_header_chars(direction)
        {
            String::new()
        } else {
            let mut hasher = Sha256::new();
            hasher.update(task_id.as_bytes());
            hasher.update(b"\n");
            hasher.update(actor.as_bytes());
            hasher.update(b"\n");
            hasher.update(direction.as_bytes());
            hasher.update(b"\n");
            hasher.update(body.as_bytes());
            hex::encode(hasher.finalize())
        };
        Self {
            schema: "ap-envelope/v1".to_owned(),
            task_id: task_id.to_owned(),
            actor: actor.to_owned(),
            direction: direction.to_owned(),
            body: body.to_owned(),
            sha256,
        }
    }

    pub fn verify(&self) -> bool {
        if self.schema != "ap-envelope/v1" {
            return false;
        }
        if Self::has_disallowed_header_chars(&self.task_id)
            || Self::has_disallowed_header_chars(&self.actor)
            || Self::has_disallowed_header_chars(&self.direction)
        {
            return false;
        }
        let expected = Self::issue(&self.task_id, &self.actor, &self.direction, &self.body);
        !expected.sha256.is_empty() && self.sha256 == expected.sha256
    }
}

#[cfg(test)]
mod static_mcp_method_tests {
    use super::*;

    #[test]
    fn server_discover_returns_versions_complete_result_type_and_meta_server_info() {
        let resp = handle_static_mcp_method(&json!(1), "server/discover", &json!({}))
            .expect("server/discover should return a response");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["resultType"], "complete");
        assert_eq!(resp["result"]["protocolVersion"], MCP_VERSION_2026);

        let supported: Vec<&str> = resp["result"]["supportedVersions"]
            .as_array()
            .expect("supportedVersions array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for expected in ["2026-07-28", "2025-11-25", "2025-06-18", "2024-11-05"] {
            assert!(
                supported.contains(&expected),
                "expected supportedVersions to contain {expected}, got {supported:?}"
            );
        }

        let meta_info = resp["result"]["_meta"]
            .get("io.modelcontextprotocol/serverInfo")
            .expect("_meta['io.modelcontextprotocol/serverInfo'] should exist");
        assert_eq!(meta_info["name"], "ai-personas-studio");
        assert_eq!(meta_info["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn initialize_echoes_supported_client_protocol_versions() {
        for version in ["2025-11-25", "2025-06-18", "2024-11-05", "2026-07-28"] {
            let resp = handle_static_mcp_method(
                &json!(2),
                "initialize",
                &json!({ "protocolVersion": version }),
            )
            .expect("initialize should return a response");
            assert_eq!(
                resp["result"]["protocolVersion"], version,
                "initialize should echo supported client protocolVersion {version}"
            );
        }

        let fallback = handle_static_mcp_method(
            &json!(3),
            "initialize",
            &json!({ "protocolVersion": "1999-01-01" }),
        )
        .expect("initialize with unsupported version should fall back");
        assert_eq!(fallback["result"]["protocolVersion"], MCP_VERSION_2025);
    }

    #[test]
    fn tools_list_advertises_workspace_tools_and_complete_task_schema() {
        let resp = handle_static_mcp_method(&json!(4), "tools/list", &json!({}))
            .expect("tools/list should return a response");
        assert_eq!(resp["result"]["resultType"], "complete");
        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools/list tools array");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();

        for required_tool in [
            "personas_workspace_list",
            "personas_workspace_search",
            "personas_workspace_read",
            "personas_claim_delegated_task",
            "personas_complete_task",
        ] {
            assert!(
                names.contains(&required_tool),
                "tools/list missing {required_tool}: {names:?}"
            );
        }

        let complete_tool = tools
            .iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some("personas_complete_task"))
            .expect("personas_complete_task schema");
        let required_fields: Vec<&str> = complete_tool
            .pointer("/inputSchema/required")
            .and_then(Value::as_array)
            .expect("personas_complete_task required array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(required_fields.contains(&"task_id"));
        assert!(required_fields.contains(&"summary"));
        assert!(
            !required_fields.contains(&"artifacts"),
            "personas_complete_task must NOT require artifacts: {required_fields:?}"
        );
        assert_eq!(
            complete_tool.pointer("/inputSchema/properties/artifacts/items"),
            Some(&json!({ "type": "string" })),
            "personas_complete_task artifacts.items should be simple string schema for Gemini compatibility"
        );
    }

    #[test]
    fn oauth_metadata_and_web_origins_cover_google_and_basic_auth() {
        for origin in [
            "https://notebook.google.com",
            "https://accounts.google.com",
            "https://workspace.google.com",
            "https://assistant.google.com",
        ] {
            assert!(
                validate_host_and_origin(Some("127.0.0.1:18090"), Some(origin), &[]).is_ok(),
                "expected origin {origin} to be allowed"
            );
        }
        let meta = oauth_authorization_server_metadata("https://example.trycloudflare.com/");
        let auth_methods: Vec<&str> = meta["token_endpoint_auth_methods_supported"]
            .as_array()
            .expect("auth methods array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(auth_methods.contains(&"client_secret_basic"));
        assert!(auth_methods.contains(&"client_secret_post"));
        assert!(auth_methods.contains(&"none"));
        assert_eq!(
            meta["scopes_supported"],
            json!(["workcell:consult", "workcell:status"])
        );
        assert_eq!(meta["response_modes_supported"], json!(["query"]));
    }

    #[test]
    fn resources_and_prompts_list_succeed_with_empty_arrays() {
        let resources = handle_static_mcp_method(&json!(5), "resources/list", &json!({}))
            .expect("resources/list should succeed");
        assert_eq!(resources["result"]["resources"], json!([]));

        let templates =
            handle_static_mcp_method(&json!(6), "resources/templates/list", &json!({}))
                .expect("resources/templates/list should succeed");
        assert_eq!(templates["result"]["resourceTemplates"], json!([]));

        let prompts = handle_static_mcp_method(&json!(7), "prompts/list", &json!({}))
            .expect("prompts/list should succeed");
        assert_eq!(prompts["result"]["prompts"], json!([]));
    }

    #[test]
    fn jsonrpc_notification_distinguishes_absent_id_from_null_id_and_client_responses() {
        // Notification (omits "id" per JSON-RPC 2.0 §4.1) -> true.
        assert!(is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })));
        // Request with explicit `"id": null` is NOT a notification -> false.
        assert!(!is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "id": null,
            "method": "ping"
        })));
        // Normal requests with integer or string ids -> false.
        assert!(!is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "ping"
        })));
        assert!(!is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "id": "req-1",
            "method": "tools/list"
        })));
        // Client JSON-RPC responses (no method, has result or error) -> true.
        assert!(is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {}
        })));
        assert!(is_jsonrpc_notification(&json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": -32600, "message": "Invalid Request" }
        })));
    }

    #[test]
    fn ap_envelope_v1_rejects_tampering_and_newline_smuggling() {
        let valid = ApEnvelopeV1::issue("task-42", "alice", "outbound", "line1\nline2");
        assert!(valid.verify());
        assert_eq!(valid.sha256.len(), 64);

        // Tampering any field breaks verification.
        let mut bad_body = valid.clone();
        bad_body.body.push('!');
        assert!(!bad_body.verify());

        let mut bad_schema = valid.clone();
        bad_schema.schema = "ap-envelope/v2".to_owned();
        assert!(!bad_schema.verify());

        // Cross-field newline smuggling reusing `valid.sha256` MUST fail `verify()`.
        let forged = ApEnvelopeV1 {
            schema: valid.schema.clone(),
            task_id: "task-42\nalice".to_owned(),
            actor: "outbound".to_owned(),
            direction: "line1".to_owned(),
            body: "line2".to_owned(),
            sha256: valid.sha256.clone(),
        };
        assert!(!forged.verify());

        // Issuing with `\n`, `\r`, or `\0` in header fields refuses to mint a verifiable digest.
        for (tid, act, dir) in [
            ("task-42\nalice", "outbound", "line1"),
            ("task-42", "alice\r", "outbound"),
            ("task-42", "alice", "outbound\0"),
            ("task-42", "alice\noutbound", "in"),
        ] {
            let smuggled = ApEnvelopeV1::issue(tid, act, dir, "body");
            assert!(smuggled.sha256.is_empty());
            assert!(!smuggled.verify());
        }
    }

    #[test]
    fn validate_host_and_origin_blocks_dns_rebinding_malformed_host_and_spoofed_origin() {
        assert!(validate_host_and_origin(Some("[::1]:18090"), None, &[]).is_ok());
        assert!(validate_host_and_origin(Some("localhost:18090"), None, &[]).is_ok());
        assert!(validate_host_and_origin(None, None, &[]).is_err());
        assert!(validate_host_and_origin(Some("127.0.0.1:notaport"), None, &[]).is_err());
        assert!(validate_host_and_origin(Some("evil.example.com"), None, &[]).is_err());
        assert!(validate_host_and_origin(
            Some("127.0.0.1:18090"),
            Some("https://evil.example.com"),
            &[],
        )
        .is_err());
        assert!(validate_host_and_origin(
            Some("127.0.0.1:18090"),
            Some("http://gemini.google.com"),
            &[],
        )
        .is_err());
        let valid_ext = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert!(validate_host_and_origin(Some("127.0.0.1:18090"), Some(valid_ext), &[]).is_ok());
        assert!(validate_host_and_origin(
            Some("public.example.com"),
            Some(valid_ext),
            &["public.example.com".to_owned()],
        )
        .is_err());
    }
}
