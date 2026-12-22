# 09 — Capability Fabric & Multi-Surface Broker

**Status:** Constitutional Specification (Dec 2026)
**Schemas:** `fabric-registry-v1` (`fabric.sqlite`) + `neural-runtime-v3` (`neural.sqlite`)
**Modules:** `src/fabric.rs`, `src/protocol/acp.rs`, `src/protocol/mcp.rs`, `src/neural/workcell.rs`, `src/neural/mcp_gateway.rs`, `src/neural/tunnel_manager.rs`, `src/neural/web_handoff.rs`

## 1. 4-Plane Capability Broker & Two-Tier Hierarchy

1. **Plane 1 — Neural Cognitive Loop (`ConstitutionalRole::DirectWire`):** Stateless inference wires (`GeminiApiCredits`, `ColabCu`, `ChatgptCodexResponses`, `AnthropicApiKey`, `OpenRouterApi`, `PlatformApi`, `LocalLlm`, `RemoteEndpoint`) executing a persona's own 18-to-12 `DecisionV5` appraisal turns.
2. **Plane 2 — Unmodified Official Agent Harnesses (`src/protocol/acp.rs`):** Isolated child processes (`agy acp`, `codex-acp` / `codex app-server`, `claude-agent-acp` / `claude -p`, `opencode acp`) running in `process_group(0)` with `.agents/mcp_config.json` (`0600`) callbacks.
3. **Plane 3 — Dedicated GPU/TPU Compute (`src/colab_cli/`, `src/local_llm/`):** Managed Colab GPU/TPU (`:18081`), local `llama-server` (`:18080`), and remote `https://` or `ssh -L` OpenAI-compatible inference servers.
4. **Plane 4 — Bidirectional MCP 2026-07-28 & Warm Web Task Co-Execution (`src/neural/mcp_gateway.rs`, `src/neural/web_handoff.rs`):** Official MCP Streamable-HTTP (`POST /mcp` & `POST /`) exposing `personas_claim_delegated_task`, `personas_consult_persona`, `personas_poll_consultation`, `personas_report_progress`, and `personas_complete_task`; OAuth 2.1 PKCE `S256` + DCR (`POST /oauth/register`, `GET /oauth/authorize`, `POST /oauth/token`); and signed `ap-envelope/v1` warm-browser atomic ticket handoff (`ai-personas fabric handoff --surface <slug> --brief <text> [--task-id <id>] [--actor <id>] [--open-browser]`, emitting `@AI-Personas Claim delegated task ...`).

## 2. December 2026 Terms of Service Invariants

- **Zero DOM Scraping & Zero Consumer OAuth Extraction:** Never scrape `gemini.google.com`, `chatgpt.com`, or `claude.ai` DOMs, and never extract vendor OAuth cookies/tokens.
- **Per-Task CSPRNG Lease Isolation:** Workcells authenticate with `ap_lease_<32B-base64url>` tokens; only SHA-256 digests are persisted in SQLite and verified via constant-time `ct_eq`.
- **Confidential Workspace Isolation (`PrivacyTier`):** When `confidential_workspace == true`, `select_best_organ` and `FabricFailoverBroker` strictly exclude `PrivacyTier::ConsumerPlan` surfaces (`gemini_web_tasks`, `antigravity`, `claude_subscription`, `chatgpt_codex_responses`), routing exclusively to `PaidApiZeroRetention` or `SelfHostedPrivate`.
- **Blind-Twin Quarantine:** `workcell.*` operations are forbidden during `persona.assess` trials.
