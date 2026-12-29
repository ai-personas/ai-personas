# 10 — Atomic Bootstrap FSM, Homeostasis & Self-Evolution Forge

**Status:** Constitutional Specification (`v0.4.0`, Dec 2026)
**Repository:** `https://github.com/ai-personas/ai-personas`
**Modules:** `src/neural/bootstrap.rs`, `src/neural/homeostasis.rs`, `src/neural/evolution.rs`

## 1. 5-Phase Deterministic Atomic Bootstrap FSM (`PersonaBootstrapFsm`)

1. `Cold` -> `StorageAndGatewayBound`: Opens `neural.sqlite`, reconciles expired workcell leases, loads declarative `*.toml` and `*.json` provider manifests (resolving `AI_PERSONAS_MANIFESTS_DIR`, `XDG_CONFIG_HOME/ai-personas/manifests`, `%APPDATA%\ai-personas\manifests` on Windows, and `~/.ai-personas/manifests`) into `fabric.sqlite`, and binds the loopback MCP 2026-07-28 gateway (`18090..=18099`, IPv4 `127.0.0.1` with IPv6 `[::1]` fallback).
2. `StorageAndGatewayBound` -> `SustainingBrainReady`: Resolves the Tier-1 sustaining brain in priority order: **Colab (`:18081`) -> Local LLM (`:18080`) -> Enrolled DirectWire -> Env API Key -> `AcpStdioHarness` -> `DegradedNoWire`** (never deadlocks offline; when `confidential_workspace == true`, excludes non-`SelfHostedPrivate` DirectWire pools, env keys, and consumer ACP harnesses).
3. `SustainingBrainReady` -> `HarnessesAndBrowserWarmed`: Writes `.agents/mcp_config.json` (`0600`), runs zero-token CLI ACP harness discovery (`scan_installed_acp_agents`, including `agy`, `gemini`, `claude`, `codex`, `opencode`), resolves the bundled Browser ACP extension (`extensions/gemini-acp-bridge/`) and CDP script (`scripts/browser_acp_bridge.py`), and optionally warms the user's system browser.
4. `HarnessesAndBrowserWarmed` -> `PersonaAwake`: Releases `BootstrapRuntime { report, gateway }`.

## 2. Living Embodiment Homeostasis & `18 -> 12` Invariance

- `HomeostasisMonitor` records 5 `FrictionKind` signals (`QuotaExhausted`, `TransportError`, `UnsupportedCapability`, `DecisionRejectionStreak`, `WorkcellFailure`) via `record_runtime_friction` in `src/neural/runner.rs`, persisting CAS `objects` + `events` and synthesizing `EvolutionProposal` (`homeostasis.proposal`) RFCs when rolling-window thresholds trip.
- Every organ failover or proposal enforces `FeatureContract::standard()` (`18` inputs -> `12` outputs) and verifies `ModelPackage::numerical_digest` invariance across model switches.

## 3. Out-of-Tree Worktree Forge & Canary Gate

- `EvolutionWorktree` isolates candidate self-patches in sanitized `0700` `git worktree` branches (`evolve/<id>-<slug>`) with scrubbed `command_environment()`, constitutional path guards, and `ForgeCircuitBreaker` (`MAX_FORGE_PRS_PER_DAY = 3`, `MAX_FAILED_RETRIES_PER_FINGERPRINT_24H = 1`).
- `ai-personas canary-verify --sqlite <path> [--require-awake]` (and `ai-personas fabric bootstrap --workspace <path> [--mcp-port <u16>] [--prewarm-browser]`) performs an online `rusqlite::backup::Backup` WAL snapshot (using percent-encoded SQLite URIs), verifies `PRAGMA quick_check == "ok"`, `neural-runtime-v3` tables, `DecisionV5` schema, `18 -> 12` numerical appraisal evaluation, and boots an ephemeral `PersonaBootstrapFsm` on port `0` with an isolated temporary `fabric.sqlite` (`isolated_fabric_db`) to `PersonaAwake` without mutating live `fabric.sqlite`.
