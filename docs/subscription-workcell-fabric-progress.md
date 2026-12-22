# Subscription & Workcell Fabric (`v0.4.0`) — Implementation Progress

Clean-cut implementation of all 6 patches from the **AI Agent Subscription Architecture** plan (`neural-runtime-v3`, `DecisionV5`, zero backward compatibility).

## Verification
- `cargo check --locked --features desktop --bins`: **0 errors, 0 warnings**
- `cargo check --locked --bins`: **0 errors, 0 warnings**

## Pushed Modular Source Files (All 11 New Modules)
1. **Patch 01 — Fabric Registry & Clean Cut:** `src/fabric.rs`
2. **Patch 02 — Direct Wires & Capability Probe:** `src/provider/gemini.rs`, `src/provider/capability_probe.rs`
3. **Patch 03 — Workcell Coordination & Leases:** `src/neural/workcell.rs`
4. **Patch 04 — MCP Gateway, ACP & Envelope:** `src/protocol/mod.rs`, `src/protocol/mcp.rs`, `src/protocol/acp.rs`, `src/neural/mcp_gateway.rs`
5. **Patch 05 — Zero-LLM Bootstrap DAG & Studio Fabric:** `src/neural/bootstrap.rs`, `src/desktop/fabric.rs`
6. **Patch 06 — Self-Evolution & Forge Verify:** `src/neural/evolution.rs`

## Directly Committed Wiring Edits (All 35 Modified Existing Files)
All 35 existing files (`Cargo.toml`, `Cargo.lock`, `src/lib.rs`, `src/main.rs`, `src/provider.rs`, `src/provider/public_reply.rs`, `src/neural/{mod,store,protocol,operations,context,archive,character,development,manifest,tray}.rs`, and all 19 updated `src/desktop/...` files) are now edited and committed directly on `feat/subscription-workcell-fabric` — ready to check out and compile with zero local patch steps.
