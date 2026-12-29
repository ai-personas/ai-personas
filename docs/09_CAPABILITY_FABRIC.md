# 09 — Capability Fabric & Multi-Surface Broker

**Status:** Constitutional Specification (`v0.4.0`, Dec 2026)
**Repository:** `https://github.com/ai-personas/ai-personas`
**Schemas:** `fabric-registry-v1` (`fabric.sqlite`) + `neural-runtime-v3` (`neural.sqlite`)
**Modules:** `src/fabric.rs`, `src/protocol/acp.rs`, `src/protocol/mcp.rs`, `src/neural/workcell.rs`, `src/neural/mcp_gateway.rs`, `src/neural/tunnel_manager.rs`, `src/neural/web_handoff.rs`, `scripts/browser_acp_bridge.py`, `extensions/gemini-acp-bridge/`

## 1. 4-Plane Capability Broker & Two-Tier Hierarchy

1. **Plane 1 — Neural Cognitive Loop (`ConstitutionalRole::DirectWire`):** Stateless inference wires (`GeminiApiCredits` / native Gemini BYOK wire, `ColabCu`, `ChatgptCodexResponses`, `AnthropicApiKey`, `OpenRouterApi`, `PlatformApi`, `LocalLlm`, `RemoteEndpoint`) executing a persona's own 18-to-12 `DecisionV5` appraisal turns.
2. **Plane 2 — Multi-Surface ACP Specialists (CLI ACP + Browser ACP):**
   - **Official CLI ACP Harnesses (`src/protocol/acp.rs`):** Isolated child processes (`agy acp`, `gemini --experimental-acp` / `PoolSurfaceKind::GeminiCli`, `codex-acp` / `codex app-server`, `claude-agent-acp` / `claude -p`, `opencode acp`) running in `process_group(0)` with `.agents/mcp_config.json` (`0600`) callbacks, scrubbed subprocess environments (`host_command::command_environment()`), scoped `AcpPermissionPolicy`, and worktree-confined `fs/read_text_file` enforcement.
   - **Interactive Browser ACP Workcells (`extensions/gemini-acp-bridge/`, `scripts/browser_acp_bridge.py`):** Four Gemini browser surfaces (`gemini_web_tasks`, `gemini_web_chat`, `gemini_web_agent`, `gemini_web_notebook`) bridged from the user's signed-in browser tab over loopback (`127.0.0.1` / `[::1]`) with automatic failover to installed CLI ACP harnesses when no browser bridge responds or when the browser circuit breaker is open.
3. **Plane 3 — Dedicated GPU/TPU Compute (`src/colab_cli/`, `src/local_llm/`):** Managed Colab GPU/TPU (`:18081`, `ap-https-rpc-v3` incremental streaming), local `llama-server` (`:18080`), and remote `https://` or `ssh -L` OpenAI-compatible inference servers.
4. **Plane 4 — Bidirectional MCP 2026-07-28, Loopback Bridge API & Warm Web Handoff (`src/neural/mcp_gateway.rs`, `src/neural/web_handoff.rs`):**
   - Official MCP Streamable-HTTP (`POST /mcp` & `POST /`) across the deterministic loopback pool (`18090..=18099`, IPv4 `127.0.0.1` / IPv6 `[::1]`) exposing `personas_claim_delegated_task`, `personas_consult_persona`, `personas_poll_consultation`, `personas_report_progress`, `personas_complete_task`, and scoped workspace tools (`personas_workspace_list`, `personas_workspace_search`, `personas_workspace_read`).
   - Loopback Browser ACP bridge endpoints (`/workcell/api/bridge/*` and `/workcell/api/*`) protected by `X-AI-Personas-Bridge: gemini-acp-v1`, loopback host/origin validation, and per-task CSPRNG leases.
   - OAuth 2.1 PKCE `S256` + DCR (`POST /oauth/register`, `GET /oauth/authorize`, `POST /oauth/token`) and signed `ap-envelope/v1` warm-browser atomic ticket handoff (`ai-personas fabric handoff --surface <slug> --brief <text> [--task-id <id>] [--actor <id>] [--open-browser]`, emitting `@AI-Personas Claim delegated task ...`).

## 2. Terms of Service, Pacing & Security Invariants (`v0.4.0`)

- **Zero Consumer OAuth Extraction & Zero Headless Bulk Scraping:** Never extract vendor OAuth cookies or session tokens, and never run headless bulk scraping against consumer portals. Interactive Browser ACP co-execution runs exclusively inside the user's signed-in browser session over loopback via the bundled MV3 extension (`extensions/gemini-acp-bridge`) or explicit CDP bridge (`scripts/browser_acp_bridge.py`).
- **Hard-Locked Browser ACP ToS Ceilings:** Adaptive pacing presets (`conservative`, `balanced_pro`, `power_ultra`, `auto`) operate strictly beneath immutable, non-bypassable JS/runtime ceilings: `max_concurrent = 1` (hard-locked), `>= 45s` inter-task spacing, `<= 15 tasks/hour`, and `<= 75 tasks/day`.
- **Read-Only Passive DOM Plan & Model Detection:** The Chrome MV3 extension passively reads visible plan badges (`Standard` / `Pro` / `Advanced` / `Ultra`) and active model labels from open Gemini tabs without extra navigation or DOM mutations, syncing telemetry to Persona Studio to inform `auto` preset selection.
- **Escalating Unusual-Traffic Circuit Breaker (`6h -> 12h -> 24h`):** Any Google unusual-traffic, CAPTCHA, or account-challenge signal trips an escalating cooldown (`6h -> 12h -> 24h`) persisted in `chrome.storage.local` across restarts and requiring explicit manual reset; while open, dispatch fails over automatically to installed CLI ACP harnesses.
- **Per-Task CSPRNG Lease Isolation:** Workcells authenticate with `ap_lease_<32B-base64url>` tokens; only SHA-256 digests are persisted in SQLite and verified via constant-time `ct_eq`.
- **Confidential Workspace Isolation (`PrivacyTier`):** When `confidential_workspace == true`, `select_best_organ` and `FabricFailoverBroker` enforce server-side isolation and strictly exclude `PrivacyTier::ConsumerPlan` surfaces (`gemini_web_tasks`, `antigravity`, `gemini_cli`, `claude_subscription`, `opencode`, `codex_acp`, `chatgpt_codex_responses`), routing exclusively to `PaidApiZeroRetention` or `SelfHostedPrivate`.
- **Blind-Twin Quarantine:** `workcell.*` operations fail closed during `persona.assess` trials.
