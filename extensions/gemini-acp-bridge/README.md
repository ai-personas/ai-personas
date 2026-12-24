# AI-Personas Gemini Browser ACP Bridge (Chrome Extension)

This Manifest V3 extension connects your signed-in **Google Gemini** (`gemini.google.com`) and **NotebookLM** (`notebooklm.google.com`, `notebook.google.com`) browser tabs directly to **AI-Personas Studio** as live, bidirectional **ACP + MCP** workcells over loopback (`127.0.0.1` / `[::1]`).

## Features
- **Early SPA hash capture (`bootstrap_capture.js` at `document_start`) + `chrome.storage.session` tab intent persistence:** Preserves `#ap_*` launch intents across Google account redirects (`/app` → `/u/0/app`), SPA hash stripping, and cross-tab `+ New notebook` (`openerTabId`) handoffs.
- **Multi-workspace loopback gateway discovery:** Automatically discovers active Persona Studio gateways across the deterministic loopback pool `18090..=18099` (deduplicated by `workspace_root`), routes per-tab and per-task requests cleanly, and supports `[::1]` fallback with strict `AbortController` timeouts.
- **Launches & selects Gemini Browser surfaces automatically:**
  - `gemini_web_tasks` (`mode: "task"`) → Gemini **Task**
  - `gemini_web_chat` (`mode: "chat"`) → Gemini **Chat**
  - `gemini_web_agent` (`mode: "agent"`) → Gemini **Agent**
  - `gemini_web_notebook` (`mode: "notebook"`) → Gemini **Notebook** (`+ New notebook`, modal title creation, NotebookLM dashboard `Create new`, and automatic `"Add sources"` → `"Copied text"` / `"Paste text"` brief insertion)
- **Real-time streaming & cancellation:** Streams live Gemini thinking steps (`agent_thought_chunk`) and assistant text (`agent_message_chunk`) using longest-common-prefix deltas, handles `AP_CANCEL_TASK` / Stop button interruption, and reports tab-close or execution failures via `/workcell/api/fail`.
- **Bidirectional ACP ↔ MCP tool execution:** Executes `<acp_call>`, fenced `acp_call`/`json`, and allowlisted standalone `{"tool":"personas_*"}` calls against the local loopback `/mcp` gateway (`personas_workspace_list`, `personas_workspace_search`, `personas_workspace_read`, `personas_report_progress`, `personas_consult_persona`, `personas_complete_task`) and feeds `<acp_result>` directly back into the active thread.
- **Loopback-only security:** Strictly restricted to loopback (`127.0.0.1` / `[::1]`) with `X-AI-Personas-Bridge: gemini-acp-v1` and per-task CSPRNG leases.

## Install in Google Chrome / Chromium / Edge / Brave
1. Open `chrome://extensions` in your signed-in browser.
2. Enable **Developer mode** (top-right toggle).
3. Click **Load unpacked** and select this folder:
   `extensions/gemini-acp-bridge`
4. Open `https://gemini.google.com/app` — you will see the **AI-Personas ACP** status pill in the bottom-right corner and **CHROME ACP LIVE** in Persona Studio's Connection panel.
