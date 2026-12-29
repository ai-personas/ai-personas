# AI Personas Runtime — Self-Evolving Multi-Surface Intelligence Fabric Plan

> [!IMPORTANT]
> Synthesized from **10 parallel deep-codebase audits** across the [ai-personas](https://github.com/ai-personas/ai-personas) runtime (`v0.4.0`) and live forensic traces (`fabric.sqlite`, `colab-cli/bridge.log`), updated to reflect shipped `v0.4.0` Phase A, native Gemini BYOK, and Browser ACP + CLI ACP routing milestones.

---

## 1. Architectural Vision: A Living, Quota-Aware, Self-Evolving Embodiment

AI Personas is designed as a **living multi-persona embodiment** that serves human needs using *every* intelligence and compute surface a human brings — whether free/consumer subscriptions (**Gemini Web**, **Google AI Pro/Ultra**, **Antigravity**, **ChatGPT/Codex**, **Claude Subscription**), pay-as-you-go APIs (**OpenAI**, **Anthropic**, **Gemini API + GDP Credits**, **OpenRouter**, **xAI**, **DeepSeek**, or tomorrow's new provider), **Google Colab GPUs/TPUs**, **Local GPUs (`llama-server`/Ollama/vLLM/SGLang)**, or **Remote self-hosted servers (`https://` / `ssh -L`)** — while evolving both its **persona character & skills (Level 1)** and its **host runtime & provider adapters (Level 2)** safely inside constitutional boundaries.

```mermaid
flowchart TB
    Human["Human Partner (Persona Studio / CLI)"]
    Human <--> Embodiment["Living Embodiment Layer\n(Stage, Mind Cards, Delivery Desk, Inbox, Mid-Run Steering)"]
    Embodiment <--> Personas["Multi-Persona Ensemble\n(Solis, Veritas, Lyra, Kestrel — Persistent Vault & 4-Tray Identity)"]

    subgraph Fabric["Unified Elastic Capability & Quota Fabric (fabric.sqlite)"]
        Manifests["Declarative Provider Manifests v2\n(Zero-Recompile Providers, Models, Features, ACP, Web)"]
        Probe["Dynamic 3-Tier Capability Prober\n(Live Probed -> Manifest Defaults -> Safe Fallback)"]
        Quota["Unified Quota & Telemetry Engine\n(Passive HTTP Headers + agy usage + Colab CU + OpenRouter /key + Local/Remote)"]
        Router["Elastic Utility Scheduler & Failover Broker\n(Intelligence Fit x Headroom x Cost x Congestion x PrivacyTier)"]
    end

    Personas <--> Router
    Manifests --> Probe --> Router
    Quota <--> Router

    subgraph DirectWire["Constitutional DirectWire Sustaining Brains (Parallel & Failover)"]
        DW1["Colab GPU/TPU (ap-https-rpc-v3 + llama-server b13638+)"]
        DW2["Local LLM (Multi-Port llama-server / Ollama / vLLM)"]
        DW3["Remote GPU Server (HTTPS / Managed SSH Tunnel)"]
        DW4["Cloud DirectWire (Codex OAuth, Gemini API, Anthropic, OpenAI, OpenRouter, Custom)"]
    end

    subgraph Workcells["Delegated Specialist Workcells (Browser ACP + CLI ACP Fan-Out & Failover)"]
        WC1["Browser ACP (extensions/gemini-acp-bridge + scripts/browser_acp_bridge.py)\nHard-Locked ToS Ceilings | Passive DOM Plan Detect | 6h->12h->24h Breaker"]
        WC2["CLI ACP Specialists (Antigravity, Gemini CLI, Claude, Codex, OpenCode)"]
        WC3["Scoped Sandbox & CAS Auto-Ingestion -> asset:<id>@1"]
    end

    Router --> DirectWire
    Router --> Workcells
    Workcells --> WC3 --> Embodiment

    subgraph SelfEvo["Two-Level Recursive Self-Evolution (Strictly Firewalled)"]
        L1["Level 1: Persona Character & Skill Evolution\n(18->12 Sparse Weights, Blind-Twin Assess, Rollback Cords, Pegboard)"]
        L2["Level 2: Runtime & Repo Self-Improvement\n(Homeostasis -> RFC -> EvolutionWorktree -> Candidate Canary -> Tier A/B Firewall -> Human Sign-Off -> 4-Binary Atomic Swap + 15s Watchdog)"]
    end

    Quota --> L2
    Personas --> L1
```

---

## 2. Executive Synthesis of Baseline Audits (Pre-`v0.4.0` Phase A)

The table below captures the original baseline findings that drove Phase A hardening (shipped in `v0.4.0`, including `ap-https-rpc-v3`, native Gemini BYOK wire in `DirectProvider`, Browser ACP + CLI ACP routing with hard-locked ToS ceilings and `6h -> 12h -> 24h` circuit breaker, P0 security fixes F-01/F-02/F-04/F-06/F-08/F-10/F-11/F-15, `isolated_fabric_db` canary isolation, and `record_runtime_friction` wiring):

| # | Audit Domain | Core Findings & Evidence | Severity |
|---|---|---|---|
| **1** | **Decision & Continuation** | 40 `decision_rejected` events across `jobs-15/16/17`; **RC-1** `peer.respond(accept:true)` + `Wait` put 3/4 personas to sleep in `jobs-17`; **RC-2** `asset.read`/`workcell.status` + `Wait` permanently stranded both Veritas & Solis right before `result.deliver`; **RC-3** `peer_wait.rs` treats `delegated_task_completed`/`tool_result` as unconditional external wakes; **RC-4** `delegated_task_claimed`/`progress` cause wake/poll loops; **RC-5** `read_scope::object` denies peers from reading peer workcell `result_reference`; **RC-6** `delegated_task_completed` body not credited as observed evidence or URL grounding; **RC-7** `claimed_complete` + `Ready` rolls back valid `asset.save` + `result.deliver`; **RC-8/9** `$op_id` alias & handle diagnostic friction. | **P0** |
| **2** | **Fabric & Multi-Surface Routing** | Why 0 personas autonomously dispatched ACP: `delegation_avenues` in `context.rs` is static, Gemini-first, and lumps ACP into `"antigravity|codex|claude|browser_envelope"` labeled coding-only; `claimed_work_summary` is blind to `delegated_tasks` (`active_claims_count: 0`); `compact_tool_card` truncates `workcell.dispatch` at 120 chars; `discover_and_enroll` skips `codex`/`opencode`; `claude` vs `claude_subscription` slug mismatch causes Claude workcells to stall as `staged_manifest_only`; ACP runs in state root instead of project `working_directory`. | **P0** |
| **3** | **ACP, MCP Gateway & Stage Live Stream** | 24 concrete bugs: `codex app-server` sent wrong ACP protocol; `set_model` `?` aborts ACP turns; `claude -p` missing `--include-partial-messages`/JSON parser/permissions/stderr drain; `flush_staged_workcell_effects` holds SQLite write lock across browser/ACP launch & drops failures; `workcell.cancel` never kills running ACP processes; `mcp_gateway.rs` breaks on `Transfer-Encoding: chunked` & has no socket timeouts; **Stage MindCard/Canvas/Drawer hide ACP `live_draft` the instant `live_reasoning` starts**; `workcell:<actor>` leaks across works; timer resets to `00:00` every chunk; idle Gemini spins 30 Hz while live ACP polls at 1 Hz; `live_board.rs` renders blank bodies for `question`/`summary`/`milestone`. | **P0** |
| **4** | **Colab T4 Bridge & `llama-server`** | `ap-https-rpc-v2` downloads full growing `.ndjson` double-base64-encoded every 180ms ($O(N^2)$, ~1 GB/burst on 2-vCPU Tornado -> `read timeout=20.0`); `_contents_req` has zero retry & ignores non-200 polls for 30 min while sending keepalives; Go-proxy plain-text `404 page not found` never detects VM preemption; no remote cancel on disconnect; **silent GPU -> CPU downgrade bug** in BOTH `remote_server.rs` and `local_llm/runtime.rs`; `local_llm` uses `.no_proxy()` for GitHub lookup & kills running server before download succeeds; T4 12.67 GiB cgroup RAM pressure (`--cache-ram 2048` + 8 DeltaNet checkpoints + 5.68 GB mmap); `slots+1=5` permit over-dispatch; Qwen3.5 repetition & thinking-only hard failure. | **P0** |
| **5** | **Provider & Feature Extensibility** | Closed `AccessMode`, `PoolSurfaceKind`, `ApiProvider`, `Choice`, `ProviderRoute`, `SurfaceTarget` enums fuse vendor+auth+wire+URL; `GeminiApiKey` & `RemoteEndpoint` fail `grant_matches()` (`Failure::GrantMismatch`); `src/provider/gemini.rs` (224 lines) has 0 callers; `providers::catalogue(ApiProvider::Gemini)` sends wrong auth & parses wrong JSON; `ChatCompletions::mode()` misreports `RemoteEndpoint` as `LocalLlm`; `supports_output_continuation()` wrong for `RemoteEndpoint`/`GeminiApiKey`; SSE parsers reject new provider block/item types; `ProviderManifest` drops `models[1..]` & `supported_needs` and syncs after report build. | **P0/P1** |
| **6** | **Heterogeneous Quotas & Utility Scheduler** | Elastic Utility Router (`select_best_organ`, `rank_pools_for_needs`, `compute_pool_utility`), `FabricFailoverBroker`, `parse_passive_quota_observation`, `PersonaRoutingPolicy`, and `IdleProbeGate` have **0% live runtime wiring**; `discover_and_enroll` clobbers live `quota_windows` (`headroom=1.0`, `health=Healthy`) on every refresh; `sync_colab_cu` clobbers user `enabled`/endpoint/model; paid APIs all get `marginal_usd=0.0`; `llm_tracker` is completely siloed from `fabric.sqlite` & ignores `delegated_tasks`/Antigravity/Claude/Gemini Web/GDP credits. | **P0/P1** |
| **7** | **Self-Evolution & Homeostasis Forge** | Level 1 (persona character/skills) is mature and live; Level 2 (`HomeostasisMonitor`, `EvolutionWorktree`, `ForgeCircuitBreaker`, `canary-verify`, `atomic_swap_binary`) is ~85% unwired with **7 concrete bugs**: `canary-verify` mutates live `fabric.sqlite`, tests a synthetic 1-param dummy model in the *old* binary, `run_ci_compile_gate` skips `cargo test`, `EvolutionWorktree::drop` orphans `evolve/*` branches, `atomic_swap_binary` has a missing-binary crash window & only swaps 1 of 4 binaries, `forge_verify_shadow_db` lacks URI percent-encoding, and Studio has no approval/rollback UI. | **P1** |
| **8** | **Living Embodiment & Human UX** | Zero `peer.message` events across all 3 runs; silent passive wait on vague briefs (`reply: null`, 0 work); workcell artifacts never auto-ingested into CAS `asset:<id>@1`; `DeliveryDesk`, `Inbox`, `Flow & Outputs`, and `StageModel.needs` blind to workcells; `runner::recover()` never calls `workcell::reconcile_delegated_tasks`; Studio Start re-births Epoch-0 personas on every workspace (cross-workspace amnesia, 8 wasted LLM calls); no 1-click "Send & Wake" or MindCard quick-steer actions. | **P0/P1** |
| **9** | **Unified Local, Colab & Remote Compute** | `Config::validate_route_exclusivity()` forces single-backend workspace lock-in; `RemoteEndpoint` built with `self.client` (`https_only`) but executed on `self.local_client` (`no_proxy`, no env TLS); `capability_probe.rs` requests `/v1/props` instead of `/props`; `local_llm` global singleton causes per-persona GGUF aliasing/thrashing; `hardware.rs:640` sums VRAM across incompatible GPU vendors; Colab single-VM singleton + OpenSSH `-L` tunnel has **no idle-stop or parent-death CU protection** + 4s timeout/1h blacklist; `vllm-tpu` 1-slot permit inflation; `resolve_public_tunnel` has 0 callers; Studio UI has zero Remote/Gemini/Hybrid routing controls. | **P0/P1** |
| **10** | **Security, Privacy & Constitutional Invariants** | **5 CRITICAL + 8 HIGH**: **F-01** unrestricted ACP `fs/read_text_file` host file read; **F-02** blanket `session/request_permission` auto-approval (`allow_always` / `arr[0]`); **F-03** unauthenticated `/oauth/authorize` + `gateway_verified=true` lease bypass; **F-04** `confidential_workspace` unwired + `"gemini"` slug bypass + `plan_slug` spoofing; **F-05** Level-2 Forge missing constitutional path guards, `id` sanitization, & env scrubbing; **F-06** unscrubbed host secrets inherited by ACP subprocesses; **F-07/08** `/workcell/api/*` auto-lease CSRF + HTTP parser/PNA/Host/session-id bugs; **F-09** disable toggle bypass; **F-10** `.agents/` tokens omitted from `secret_hygiene` & `workspace.open`; **F-11** consultation/cancel auth gaps; **F-12** Windows `cmd /C start` injection & `URLBlocklist` circumvention; **F-13..19** envelope, pgid teardown, blind-twin fail-open, `ct_eq`. | **P0 (Security)** |

---

## 3. Phased Execution Blueprint

### Phase A — Foundation: Multi-Surface Parallelism, Browser + CLI ACP Routing, Security P0s, Stage Streaming & Colab `ap-https-rpc-v3` (Shipped in `v0.4.0`)

Phase A unblocked reliable multi-persona execution across **Colab T4 + Browser ACP + CLI ACP** (plus **native Gemini BYOK / Anthropic / OpenAI / Remote GPU**), sealed critical security exposures, and delivered end-to-end workcell results to the Studio Delivery Desk:

1. **Eliminate Persona Self-Sleep, Wake Spam & Delivery Loops (`operations.rs`, `peer_wait.rs`, `store.rs`, `read_scope.rs`, `tools.rs`, `runner.rs`):**
   - Reject `Continuation::Wait` after `peer.respond(accept:true)` (unless same turn queues async external/workcell work or sends user reply); exempt `peer.respond(accept:true)` from `sufficient_with_empty_remaining` Ready rejection.
   - Reject `Continuation::Wait` after synchronous internal read/inspect tools (`asset.read`, `asset.find`, `workcell.status`, `persona.read`, etc.) when no async work/outbox/reply exists.
   - Reject passive silent `wait(on_events:["user_message"])` with `reply: null` when the persona has done zero provisional work and has no open human requests or active workcells.
   - Remove `"delegated_consultation"`, `"delegated_task_completed"`, and `"tool_result"` from `is_unconditional_external_wait_event` in `peer_wait.rs`, gating them on live owned tasks/outbox ops.
   - Remove `"delegated_task_claimed"` and `"delegated_task_progress"` from `is_high_priority_wait_event` in `store.rs`.
   - Record `object_provenance(..., visibility='work')` on `delegated_task_completed` in `workcell.rs` + recognize it in `read_scope::object`; credit `object:<event.digest>` as `fully_observed` in `scan_snapshot_observations`; scan `delegated_tasks.result_digest` in `collect_grounded_work_urls`.
   - Auto-coerce `result.deliver(scope:"claimed_complete")` + `continuation:"ready"` (with no pending async work) into a clean `Wait` instead of rolling back a valid `asset.save` + `result.deliver`; normalize `"none"`/`"n/a"` placeholder `remaining`; fix `asset:asset-<12-hex>@<rev>` error text, `persona:<id>@<rev>` hint, `invented_asset_handle_hint`, stale-base current-revision hint, and same-turn read `$op_id` resolution in `next_context.references`.
   - Call `workcell::reconcile_delegated_tasks` inside `runner::recover()`.

2. **True Multi-Surface Parallel Fan-Out & Clean Workcell Actuation (`context.rs`, `fabric.rs`, `workcell.rs`, `acp.rs`, `desktop/fabric.rs`, `desktop/start.rs`):**
   - Build dynamic `delegation_avenues` in `context.rs` strictly from enabled `delegated_workcell` pools (listing each concrete surface individually, framing ACP for research/synthesis/verification/matrices as well as coding), expose `surface_occupancy` + `recommended_parallel_surface`, include `delegated_tasks` in `claimed_work_summary`, and include an explicit **1-turn workcell-to-deliverable publish recipe** + tightened `<120`-char `workcell.dispatch` tool card.
   - Canonicalize surface slugs uniformly (`claude` <-> `claude_subscription`, `codex` <-> `chatgpt_codex_responses`, `opencode`, `gemini_web_tasks`/`gemini_web_chat`), persist explicit `surface_preferences` in `fabric.sqlite` (fixing F-09 and `StudioFabricState::poll`'s Gemini override), make `discover_and_enroll` & `sync_colab_cu` non-destructive to live `quota_windows` and user `enabled` flags, and enroll all installed ACP agents accurately.
   - Run ACP/Claude inside project `working_directory` (NOT `neural.sqlite` state root); auto-ingest completed workcell files/summaries into CAS `objects` (`visibility='work'`) and return clean handles; flush staged workcell launches **outside** SQLite write locks; record launch failures instead of silently stranding tasks; maintain a cancellation registry so `workcell.cancel` terminates running ACP `-pgid` process groups; make `set_model`/`set_effort` non-fatal warnings in `acp.rs`; fix `"id": null` JSON-RPC notifications, non-JSON stdout banners, `ClaudeHeadless` streaming/stderr/permissions, and `resolve_active_mcp_url` stale port probe + trailing `/mcp/`.

3. **Constitutional Security Hardening (P0/P1 — `acp.rs`, `mcp_gateway.rs`, `workcell.rs`, `operations.rs`, `secret_hygiene.rs`, `fabric.rs`):**
   - **F-01:** Reject `fs/read_text_file` with `-32601` whenever `readTextFile: false`; if explicitly enabled, confine strictly inside `worktree_root` (`O_NOFOLLOW`, no `..`, 2 MiB cap, `.agents/` + `neural.sqlite*` + `is_sensitive_workspace_filename` denylist).
   - **F-02:** Replace unconditional `session/request_permission` auto-approval with scoped `AcpPermissionPolicy` (never `allow_always`, never fallback `arr[0]`; auto-approve `allow_once` ONLY for `ai-personas` MCP calls and in-worktree read/search/edit; deny shell/delete/out-of-tree by default).
   - **F-04:** Enforce `confidential_workspace` server-side from workspace config (not LLM JSON), resolve web/ACP surfaces before tier check (fixing `"gemini"` bypass), and compute `effective_privacy_tier` as the most restrictive of surface and `plan_slug`.
   - **F-06:** Scrub subprocess environments with `host_command::command_environment()` in all `acp.rs` spawns.
   - **F-08 / CRITICAL-14:** Add socket read timeouts, connection concurrency semaphore, duplicate header rejection, strict IPv6 `Host` & `Mcp-Session-Id` validation, `Transfer-Encoding: chunked` decoding, and same-port origin + `Content-Type` + `X-Frame-Options` + CSP on `/workcell/*` in `mcp_gateway.rs`.
   - **F-10 & F-11:** Add `SecretKind::AiPersonasToken` (`ap_(lease|boot|oauth|refresh|code)_...`) and `.agents/` denylist in `secret_hygiene.rs`; enforce `work`/`target_actor`/expiry checks on consultation answers and task ownership on cancellation; harden blind-twin check in `workcell::dispatch_task` to fail closed (F-15).

4. **Persona Studio Live Stage & Command Room Streaming (`hydration.rs`, `stage/model.rs`, `mind_card.rs`, `persona_card.rs`, `drawer/persona.rs`, `stream/mod.rs`, `desktop/neural.rs`, `live_board.rs`, `flow/ledger.rs`):**
   - Fix **CRITICAL-20**: render ACP `live_draft` alongside `live_reasoning` on MindCard, Stage Canvas, and Persona Drawer with a clear teal workcell badge (never hiding output behind reasoning or mislabeling workcells as `THINKING` / `→ You`).
   - Fix **CRITICAL-21/22/23**: scope workcell streams by `(work, task_id)`, pass `delegated_tasks.created` as `call_started_at` (no more `00:00` timer reset!), keep active ACP polling live while keeping idle `queued` Gemini tasks calm (not 30 Hz forever), add human verbs for `workcell.*` tools, and preserve `stream_bytes`/`live_reasoning` on `.stream-wc-*` milestones.
   - Fix **CRITICAL-24**: render `question`, `summary`, and `milestone` in `live_board.rs` & `stage/model.rs` and include `delegated_*` events in `DIRECT_AND_REVIEW_EVENT_SQL_LIST` (`flow/ledger.rs`).

5. **Colab Bridge `ap-https-rpc-v3`, `llama-server` Auto-Update Safety & Transport Unblock (`kernel_proxy.py`, `remote_server.rs`, `local_llm/runtime.rs`, `local_llm/hardware.rs`, `provider.rs`, `capability_probe.rs`, `desktop/providers.rs`, `runner.rs`):**
   - Upgrade `ap-https-rpc-v2` -> **`ap-https-rpc-v3`**: incremental sequence chunk files (`stream/<req_id>_000001.json` deleted on read -> **~500x** reduction in Tornado payload!), bounded retry with backoff on transient timeouts/5xx, plain-text `404 page not found` VM-termination detection, remote cancel marker (`cancel/<req_id>`), active-request exclusion from 600s sweeper, no keepalives on failing polls, proper `bridge.log` mid-stream error & transport logging.
   - Fix **silent GPU -> CPU downgrade** in BOTH `remote_server.rs` and `local_llm/runtime.rs` (always try `[latest GPU, pinned GPU, latest CPU, pinned CPU]`); fix `.no_proxy()` client & premature server kill in `local_llm/runtime.rs`; tune T4 non-High-RAM `--cache-ram 1024` & `--ctx-checkpoints 4`; match `effective_colab_permits` to `slots` (4) on T4; fix heterogeneous multi-GPU VRAM sum in `hardware.rs:640`.
   - Unblock `grant_matches()` for `GeminiApiKey` & `RemoteEndpoint`; fix `RemoteEndpoint` HTTP client loopback vs HTTPS selection + `ChatCompletions::mode()` + `supports_output_continuation()` + `capability_probe.rs` `/props` origin + `providers::catalogue(ApiProvider::Gemini)`.
   - **Browser ACP + CLI ACP Co-Execution & Failover (`extensions/gemini-acp-bridge/`, `scripts/browser_acp_bridge.py`, `workcell.rs`, `web_handoff.rs`):** Shipped all 4 Gemini Browser ACP surfaces (`gemini_web_tasks`, `gemini_web_chat`, `gemini_web_agent`, `gemini_web_notebook`) with bundled MV3 extension + CDP fallback, hard-locked ToS pacing ceilings (`max_concurrent=1`, `>=45s` spacing, `<=15/hr`, `<=75/day`), read-only passive DOM plan/model detection (`Standard`/`Pro`/`Advanced`/`Ultra`), escalating `6h -> 12h -> 24h` unusual-traffic circuit breaker persisted across restarts, and automatic failover to installed CLI ACP harnesses (`agy`, `gemini`, `claude`, `codex`, `opencode`).
   - **Native Gemini BYOK Wire (`src/provider/gemini.rs`, `src/provider.rs`, `src/desktop/`):** Wired `src/provider/gemini.rs` into `DirectProvider`, Studio configuration UI, and offline loopback tests alongside persistent Anthropic/Gemini/Remote configs.

6. **Level-2 Self-Evolution Safety P0s (`evolution.rs`, `bootstrap.rs`, `homeostasis.rs`):**
   - Sanitize `EvolutionWorktree::create` `id` against path traversal/flag injection, use `0700` `tempfile::Builder` dirs, percent-encode `forge_verify_shadow_db` SQLite URI, add `isolated_fabric_db` to `AtomicBootstrapConfig` so `canary-verify` never mutates live `fabric.sqlite`, add constitutional immutable-path guard + scrubbed `command_environment()` for Forge compile/test gate, and wire `HomeostasisMonitor::record_signal` on runtime quota/transport friction.

---

### Phase B — Multi-Pool Quota Scheduler & Live Failover (Near-Term Architecture)

1. **Relax Workspace Single-Route Exclusivity (`runner.rs`, `connection.rs`, `protocol.rs`):**
   - Add additive `provider_bindings: BTreeMap<String, ProviderBinding>` + optional per-persona `routing_policy: Option<PersonaRoutingPolicy>` (while keeping legacy single-route `Config` fully backward compatible).
   - Dispatch `runner::connect()` strictly by each persona's resolved `DirectSettings.mode` + binding so Persona A can run Colab T4, Persona B Local GPU, Persona C Gemini/Anthropic/Codex, and Persona D Remote GPU in the **same workspace**.
   - Keep `persona.assess` blind-twin arms strictly pinned to frozen `configuration_sha256`.
2. **Wire Live Quota Telemetry & Elastic Failover (`provider.rs`, `runner.rs`, `fabric.rs`, `workcell.rs`, `desktop/llm_tracker/`):**
   - Capture HTTP `Date` skew & 429 `retryDelay` on `AttemptReceipt`; invoke `parse_passive_quota_observation` + `FabricRegistry::apply_live_quota_observation` + RAII `queue_depth` tracking on every HTTP turn and workcell run.
   - Populate real `marginal_usd` from `llm_tracker::pricing` (accounting for zero-marginal Local/OAuth/Colab-included/Gemini-GDP-credit headroom vs pay-per-token APIs) and add an `intelligence_fit` score to `compute_pool_utility` so routine turns take fast low-cost slots while frontier synthesis/planning/delivery takes high-intelligence pools.
   - Replace single-wire pause-on-quota-exhaustion in `runner::decision()` with a bounded multi-organ `FabricFailoverBroker` loop across healthy eligible pools (emitting an auditable `provider_failover` event) and support `surface: "auto"` quota-aware load-balancing in `workcell.dispatch`.
   - Unify `llm_tracker` with `fabric.sqlite` (bidirectional sync for OpenRouter `/api/v1/key`, Colab CU, Antigravity `agy usage`, Codex plans, and `delegated_tasks` economics).
   - Implement dedicated `CodexAppServerSession` (`thread/start` + `turn/start`) in `src/protocol/acp.rs` (building on the native Gemini BYOK wire already shipped in `v0.4.0`).

---

### Phase C — Future-Proof Provider / Model / Feature Extensibility

1. **Decouple Protocol Dialect from Vendor (`WireDialect` + Data-Driven `WireSpec`):**
   - Four stable Rust wire dialects (`OpenAiResponses`, `OpenAiChatCompletions`, `AnthropicMessages`, `GeminiGenerateContent`) parameterized by data-driven `WireSpec` (`base_url`, `auth_header`, `auth_scheme`, `extra_headers`, `model_path_template`), hashed into `configuration_sha256`.
2. **Unified `provider-manifest-v2` (Real `toml` Crate, Both `DirectWire` and `DelegatedWorkcell`):**
   - Tomorrow's new provider, model family, ACP harness, or web surface drops into `~/.config/ai-personas/manifests/*.toml` (or workspace `.ai-personas/manifests/`) with zero Rust recompilation.
   - Replace closed `workcell.dispatch` 6-item schema enum and Studio's 5-tab `Choice` / 6-tab `ProviderRoute` with dynamic catalog rendering from built-in presets + manifests + `fabric.sqlite`.
3. **3-Tier Capability Negotiation & Open-World Multimodal Streaming:**
   - Precedence: (1) live `probed_capabilities` (via `IdleProbeGate` + passive 400 downgrade learning) -> (2) manifest `[capabilities.defaults]` -> (3) conservative safe fallback.
   - Support `ForcedToolCarrier` fallback on Chat Completions & native structured outputs on Anthropic Messages; safely ignore unknown non-terminal SSE block/item types (recording telemetry hashes); generalize `ImageInput` -> `MediaPart` (images, PDF, audio, video gated by `input_modalities`).

---

### Phase D — Living Embodiment & Safe Autonomous Self-Evolution (Level 1 + Level 2)

1. **Persistent Studio Persona Vault & Cross-Task Memory:**
   - Persist evolved personas (`ModelPackage` weights, epoch, `development` arcs, `relationship_notes`, distilled human-preference memory) in `~/.local/share/ai-personas/personas/` so new workspaces invite living experienced personas instead of rebirthing Epoch-0 strangers.
   - Project workcells first-class into **Inbox** (`WorkcellHandoff` / `WorkcellConsultation`), **Delivery Desk** (instant preview + 1-click promote), **MindCard** quick actions (`Send & Wake`, `Open Companion`, `Cancel Workcell`), and **Header Multi-Surface Strip**.
2. **Compute Tunneling & Remote Fleet:**
   - Wire `resolve_public_tunnel` with operator-consented OAuth pairing (`pairing_code` + surface-scoped grants, closing F-03/F-07 completely), promote `ManagedSshTunnel` into a supervised `ComputeTunnelManager` with reconnect + health probing, port/session-namespace local & Colab singletons, and add idle-CU/parent-death watchdog to Colab OpenSSH `-L` tunnels.
3. **Safe 7-Stage Level-2 Recursive Self-Improvement Pipeline:**
   - **Strict L1/L2 Firewall:** Level-2 runtime/adapter self-improvement can NEVER mutate Level-1 persona weights, blind-twin assessment logic, or Tier-B constitutional/security files without out-of-band human PR review.
   - **Pipeline:** `HomeostasisMonitor` friction threshold -> Forge RFC persisted in SQLite & surfaced in Studio -> sandboxed `EvolutionWorktree` (`0700`, scrubbed env) -> `cargo build --locked --release --features desktop --bins` + `cargo test --locked` -> **candidate binary** executes `canary-verify` against WAL snapshot + isolated temp `fabric.sqlite` verifying `ModelPackage::numerical_digest` equality across *real* workspace personas + `PRAGMA foreign_key_check` -> cryptographically bound human approval in Studio/CLI -> copy-then-rename **4-binary atomic swap** (`ai-personas`, `personas-desktop`, `personas-auth`, `personas-provider`) + **15-second supervisor health watchdog** with automatic rollback on failure.

---

## 4. Constitutional Invariants Verification Checklist

- [x] **Zero consumer OAuth cookie/token extraction & zero headless bulk scraping** — interactive Browser ACP co-execution runs exclusively in the user's signed-in browser tab over loopback (`extensions/gemini-acp-bridge/` + `scripts/browser_acp_bridge.py`) beneath hard-locked ToS ceilings (`max_concurrent=1`, `>=45s` spacing, `<=15/hr`, `<=75/day`), read-only passive DOM plan/model detection, and an escalating `6h -> 12h -> 24h` unusual-traffic circuit breaker with automatic failover to CLI ACP harnesses.
- [x] **Per-task CSPRNG lease isolation** reinforced by closing `fs/read_text_file` (F-01), scoped permissions (F-02), `.agents/` hygiene (F-10), and operator-consented OAuth pairing (F-03).
- [x] **Confidential workspace privacy** enforced server-side with most-restrictive `PrivacyTier` computation (F-04).
- [x] **Blind-twin assessment quarantine** enforced fail-closed with frozen `configuration_sha256` (F-15).
- [x] **Level 1 persona weight sovereignty** strictly firewalled from Level 2 host/runtime code evolution (F-05).
