# 10 — Atomic Bootstrap FSM, Homeostasis & Self-Evolution Forge

**Status:** Constitutional Specification (Dec 2026)
**Modules:** `src/neural/bootstrap.rs`, `src/neural/homeostasis.rs`, `src/neural/evolution.rs`

## 1. 5-Phase Deterministic Atomic Bootstrap FSM (`PersonaBootstrapFsm`)

1. `Cold` -> `StorageAndGatewayBound`: Opens `neural.sqlite`, reconciles expired workcell leases, syncs declarative `~/.ai-personas/manifests/*.toml` into `fabric.sqlite`, and binds the loopback MCP 2026-07-28 gateway (IPv4 `127.0.0.1` with IPv6 `[::1]` fallback).
2. `StorageAndGatewayBound` -> `SustainingBrainReady`: Resolves the Tier-1 sustaining brain in priority order: **Colab (`:18081`) -> Local LLM (`:18080`) -> Enrolled DirectWire -> Env API Key -> `DegradedNoWire`** (never deadlocks offline).
3. `SustainingBrainReady` -> `HarnessesAndBrowserWarmed`: Writes `.agents/mcp_config.json` (`0600`), runs zero-token ACP harness discovery (`scan_installed_acp_agents`), and optionally warms the user's system browser.
4. `HarnessesAndBrowserWarmed` -> `PersonaAwake`: Releases `BootstrapRuntime { report, gateway }`.

## 2. Living Embodiment Homeostasis & `18 -> 12` Invariance

- `HomeostasisMonitor` records `FrictionSignal` events (`QuotaExhausted`, `TransportError`, `UnsupportedCapability`) in CAS `objects` + `events` and synthesizes `EvolutionProposal` (`homeostasis.proposal`) RFCs when rolling-window thresholds trip.
- Every organ failover or proposal enforces `FeatureContract::standard()` (`18` inputs -> `12` outputs) and verifies `ModelPackage::numerical_digest` invariance across model switches.

## 3. Out-of-Tree Worktree Forge & Canary Gate

- `EvolutionWorktree` isolates candidate self-patches in `git worktree` branches (`evolve/<id>-<slug>`) guarded by `ForgeCircuitBreaker` (`MAX_FORGE_PRS_PER_DAY = 3`, `MAX_FAILED_RETRIES_PER_FINGERPRINT_24H = 1`).
- `ai-personas canary-verify --sqlite <path> [--require-awake]` (and `ai-personas fabric bootstrap --workspace <path> [--mcp-port <u16>] [--prewarm-browser]`) performs an online `rusqlite::backup::Backup` WAL snapshot, verifies `PRAGMA quick_check == "ok"`, `neural-runtime-v3` tables, `DecisionV5` schema, `18 -> 12` numerical appraisal evaluation, and boots an ephemeral `PersonaBootstrapFsm` on port `0` to `PersonaAwake`.
