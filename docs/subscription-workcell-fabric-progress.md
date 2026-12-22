# Subscription & Workcell Fabric — Implementation Progress

Branch: `feat/subscription-workcell-fabric`  
Plan Source: `https://share.gemini.google/eYijjKYWQdGt` (Clean-Cut 6-Patch Delivery, Zero Backward Compatibility)

## Status

- [x] **Patch 01 — `neural-runtime-v3` Store + `DecisionV5` + `QuotaPoolId` Ledger & Elastic Utility Router**
- [x] **Patch 02 — `GeminiApiKey`, `RemoteEndpoint`, `ProviderCapabilityProbe` & `fabric` CLI**
- [x] **Patch 03 — Workcell Operations & Non-Blocking Runner Wakeups**
- [x] **Patch 04 — Embedded `tokio` MCP Gateway, Outbound ACP & `ap-envelope/v1` Bridge**
- [x] **Patch 05 — 4-Stage Deterministic Bootstrap DAG & Studio UI Overhaul**
  - Added `src/neural/bootstrap.rs` (4-stage zero-LLM `BootstrapGraph` with Stage 0 storage/lease reconciliation/MCP bind, Stage 1 non-blocking direct-wire readiness, Stage 2 zero-token workcell binary/quota probe, Stage 3 per-persona wire resolution).
  - Added `src/desktop/fabric.rs` (`StudioFabricState` off-thread `FabricProbeEvent` channel, 4 progressive enrollment cards with Google AI sub-lanes, aggregate `N pools active` counter, and Forge pending count).
- [ ] **Patch 06 — Two-Layer Self-Recursive Evolution Forge**
