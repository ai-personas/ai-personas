# AI-Personas Gemini Browser ACP Bridge (`v0.2.5`, Chrome Extension)

This Manifest V3 extension connects your signed-in **Google Gemini** (`gemini.google.com`) and **NotebookLM** (`notebooklm.google.com`, `notebook.google.com`) browser tabs directly to **AI-Personas Studio** as live, bidirectional **ACP + MCP** workcells over loopback (`127.0.0.1` / `[::1]`).

## Features
- **Early SPA hash capture (`bootstrap_capture.js` at `document_start`) + `chrome.storage.session` tab intent persistence:** Preserves `#ap_*` launch intents across Google account redirects (`/app` → `/u/0/app`), SPA hash stripping, and cross-tab `+ New notebook` (`openerTabId`) handoffs.
- **Multi-workspace loopback gateway discovery:** Automatically discovers active Persona Studio gateways across the deterministic loopback pool `18090..=18099` (deduplicated by `workspace_root`), routes per-tab and per-task requests cleanly, and supports `[::1]` fallback with strict `AbortController` timeouts.
- **Launches & selects Gemini Browser surfaces automatically:**
  - `gemini_web_tasks` (`mode: "task"`) → Gemini **Task**
  - `gemini_web_chat` (`mode: "chat"`) → Gemini **Chat**
  - `gemini_web_agent` (`mode: "agent"`) → Gemini **Agent**
  - `gemini_web_notebook` (`mode: "notebook"`) → Gemini **Notebook** (`+ New notebook`, modal title creation, NotebookLM dashboard `Create new`, and automatic `"Add sources"` → `"Copied text"` / `"Paste text"` brief insertion)
- **Adaptive ToS-compliant pacing presets & immutable ceilings:** Supports Studio-synced presets (`conservative`, `balanced_pro`, `power_ultra`, and `auto`) with persistent sliding-window budgets and non-bypassable JS safety ceilings (`max_concurrent=1` hard-locked, `>=45s` inter-task spacing, `<=15/hr`, `<=75/day`).
- **Read-only passive DOM plan & model detection:** Passively reads visible plan badges (`Standard` / `Pro` / `Advanced` / `Ultra`) and active model labels from open Gemini tabs without extra navigation or mutations, syncing tier telemetry to Persona Studio for `auto` preset selection.
- **Escalating unusual-traffic circuit breaker:** Automatically halts browser dispatch on Google unusual-traffic, CAPTCHA, or account-challenge signals with escalating cooldowns (`6h → 12h → 24h`) persisted in `chrome.storage.local` across restarts and requiring manual reset.
- **Deep-thinking streaming, activity-extended deadlines & `partial_output` preservation:** Streams live Gemini thinking steps (`agent_thought_chunk`) and assistant text (`agent_message_chunk`) using longest-common-prefix deltas, extends deep-thinking deadlines with periodic lease keepalives while active progress continues, handles `AP_CANCEL_TASK` / Stop interruption, and preserves `partial_output` on `/workcell/api/fail` when a run stalls, times out, or closes mid-stream.
- **Bidirectional ACP ↔ MCP tool execution:** Executes `<acp_call>`, fenced `acp_call`/`json`, and allowlisted standalone `{"tool":"personas_*"}` calls against the local loopback `/mcp` gateway (`personas_workspace_list`, `personas_workspace_search`, `personas_workspace_read`, `personas_report_progress`, `personas_consult_persona`, `personas_complete_task`) and feeds `<acp_result>` directly back into the active thread.
- **Version sync & outdated-extension reload indicator:** Reports the installed extension version (`0.2.5`) on heartbeats and surfaces a reload notice in both the extension popup and Persona Studio whenever an older unpacked build needs reloading in `chrome://extensions`.
- **Loopback-only security:** Strictly restricted to loopback (`127.0.0.1` / `[::1]`) with `X-AI-Personas-Bridge: gemini-acp-v1` and per-task CSPRNG leases.

## Install / Update in Google Chrome / Chromium / Edge / Brave
1. Open `chrome://extensions` in your signed-in browser.
2. Enable **Developer mode** (top-right toggle).
3. Click **Load unpacked** and select this folder:
   `extensions/gemini-acp-bridge` (or click **Reload** on the existing card when an outdated-version notice appears in the popup or Persona Studio).
4. Open `https://gemini.google.com/app` — you will see the **AI-Personas ACP** status pill in the bottom-right corner and **CHROME ACP LIVE** in Persona Studio's Connection panel.
