# Subscription & Workcell Fabric — Implementation Progress

Branch: `feat/subscription-workcell-fabric`  
Plan Source: `https://share.gemini.google/eYijjKYWQdGt` (Clean-Cut 6-Patch Delivery, Zero Backward Compatibility)

## Status

- [x] **Patch 01 — `neural-runtime-v3` Store + `DecisionV5` + `QuotaPoolId` Ledger & Elastic Utility Router**
  - Added `src/fabric.rs` (`QuotaPoolId`, `PoolSurfaceKind`, `ConstitutionalRole`, `PoolHealthState`, `FabricRegistry` over `~/.local/share/ai-personas/fabric.sqlite`, passive HTTP header/429 RFC 7231 clock-skew parser, Elastic Utility Router).
  - Cut `neural-runtime-v2` → `neural-runtime-v3` with first-class `enrolled_pools`, `quota_windows`, `probed_capabilities`, `delegated_tasks`, and `delegated_consultations` tables; removed legacy `ensure_store_indexes` repair paths.
  - Cut `DecisionV4` → `DecisionV5` (`version: 5`) and updated Dec 2026 Google AI Pro/Ultra CCU & GDP API credit tiers.
- [x] **Patch 02 — `GeminiApiKey`, `RemoteEndpoint`, `ProviderCapabilityProbe` & `fabric` CLI**
  - Added `src/provider/gemini.rs` (`x-goog-api-key`, `streamGenerateContent?alt=sse`, `thought: true` reasoning split, `$defs`/`$ref` schema sanitizer + forced `submit_decision` fallback).
  - Added `src/provider/capability_probe.rs` (`normalize_remote_endpoint_base` enforcing `https://` or loopback `ssh -L`, `ManagedSshTunnel` with `process_group(0)`, live `/v1/models` + `/props` capability probing).
  - Added `AccessMode::GeminiApiKey` (`gemini_generate_content_v1`), `AccessMode::RemoteEndpoint` (`remote_openai_chat_v1`), `ApiProvider::Gemini`, and `ai-personas fabric enroll` / `fabric status`.
- [ ] **Patch 03 — Workcell Operations & Non-Blocking Runner Wakeups**
- [ ] **Patch 04 — Embedded `tokio` MCP Gateway, Outbound ACP & `ap-envelope/v1` Bridge**
- [ ] **Patch 05 — 4-Stage Deterministic Bootstrap DAG & Studio UI Overhaul**
- [ ] **Patch 06 — Two-Layer Self-Recursive Evolution Forge**
