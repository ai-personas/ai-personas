# Subscription & Workcell Fabric — Implementation Progress

Branch: `feat/subscription-workcell-fabric`  
Plan Source: `https://share.gemini.google/eYijjKYWQdGt` (Clean-Cut 6-Patch Delivery, Zero Backward Compatibility)

## Status

- [x] **Patch 01 — `neural-runtime-v3` Store + `DecisionV5` + `QuotaPoolId` Ledger & Elastic Utility Router**
- [x] **Patch 02 — `GeminiApiKey`, `RemoteEndpoint`, `ProviderCapabilityProbe` & `fabric` CLI**
- [x] **Patch 03 — Workcell Operations & Non-Blocking Runner Wakeups**
- [x] **Patch 04 — Embedded `tokio` MCP Gateway, Outbound ACP & `ap-envelope/v1` Bridge**
- [x] **Patch 05 — 4-Stage Deterministic Bootstrap DAG & Studio UI Overhaul**
- [x] **Patch 06 — Two-Layer Self-Recursive Evolution Forge**
  - Added `src/neural/evolution.rs` (`EvolutionWorktree` with `Drop` cleanup, `snapshot_wal_database` via `rusqlite::backup::Backup` + `PRAGMA quick_check`, `forge_verify_shadow_db`, `run_ci_compile_gate`, `ForgeCircuitBreaker`, and `atomic_swap_binary` / `rollback_binary` for 15s `.prev` watchdog rollback).
  - Wired `ai-personas forge-verify --shadow-db <path>` CLI subcommand.
  - Verified clean compilation across both `cargo check --locked --features desktop --bins` and `cargo check --locked --bins` (0 warnings).
