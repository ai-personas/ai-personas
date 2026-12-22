# Subscription & Workcell Fabric — Implementation Progress

Branch: `feat/subscription-workcell-fabric`  
Plan Source: `https://share.gemini.google/eYijjKYWQdGt` (Clean-Cut 6-Patch Delivery, Zero Backward Compatibility)

## Status

- [x] **Patch 01 — `neural-runtime-v3` Store + `DecisionV5` + `QuotaPoolId` Ledger & Elastic Utility Router**
- [x] **Patch 02 — `GeminiApiKey`, `RemoteEndpoint`, `ProviderCapabilityProbe` & `fabric` CLI**
- [x] **Patch 03 — Workcell Operations & Non-Blocking Runner Wakeups**
- [x] **Patch 04 — Embedded `tokio` MCP Gateway, Outbound ACP & `ap-envelope/v1` Bridge**
  - Added `src/protocol/mod.rs`, `src/protocol/mcp.rs` (MCP `2026-07-28` & `2025-11-25`, DNS-rebinding `Host`/`Origin` guards, OAuth 2.1 RFC 9728/8414 metadata, `ApEnvelopeV1`), and `src/protocol/acp.rs` (`agy acp`, `agy usage --json`, `claude -p --output-format stream-json --verbose`).
  - Added `src/neural/mcp_gateway.rs` (zero-`axum` / zero-`rmcp` embedded `tokio::net::TcpListener` on `POST /mcp` and `POST /` with 20s bounded `watch` wait + `personas_poll_consultation`).
- [ ] **Patch 05 — 4-Stage Deterministic Bootstrap DAG & Studio UI Overhaul**
- [ ] **Patch 06 — Two-Layer Self-Recursive Evolution Forge**
