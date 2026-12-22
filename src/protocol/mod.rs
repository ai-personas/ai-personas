//! Zero-bloat protocol stack for Delegated Workcells:
//! - `mcp`: Dual-dialect MCP (`2026-07-28` `server/discover` & `2025-11-25` `initialize`),
//!   DNS-rebinding `Host`/`Origin` guards, OAuth 2.1 DCR + PKCE metadata, and Transport C `ap-envelope/v1`.
//! - `acp`: Outbound stdio ACP / headless workcell drivers (`agy acp`, `agy usage --json`, `codex-acp`, `claude -p`).

pub mod acp;
pub mod mcp;
