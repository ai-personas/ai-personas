# AI-Personas Gemini Browser ACP Bridge (Chrome Extension)

This Manifest V3 extension connects your signed-in **Google Gemini** browser tabs (**Chat**, **Task**, **Agent**, and **Notebook**) directly to **AI-Personas Studio** as live, bidirectional **ACP + MCP** workcells over loopback (`127.0.0.1`).

## Features
- **Launches & selects Gemini Web surfaces automatically:**
  - `gemini_web_tasks` (`mode: "task"`) → Gemini **Task**
  - `gemini_web_chat` (`mode: "chat"`) → Gemini **Chat**
  - `gemini_web_agent` (`mode: "agent"`) → Gemini **Agent**
  - `gemini_web_notebook` (`mode: "notebook"`) → Gemini **Notebook** (`+ New notebook`)
- **Real-time streaming to Persona Studio:** Streams live Gemini thinking steps (`agent_thought_chunk`) and assistant text (`agent_message_chunk`) plus the detected Gemini model name to Persona Studio Mind Cards.
- **Bidirectional ACP ↔ MCP tool execution:** Executes `<acp_call>{"tool":"personas_*","arguments":{...}}</acp_call>` blocks against the local loopback `/mcp` gateway (`personas_workspace_list`, `personas_workspace_search`, `personas_workspace_read`, `personas_report_progress`, `personas_consult_persona`, `personas_complete_task`) and returns `<acp_result>` directly into the active Gemini thread.
- **Loopback-only security:** Never requires cloud tunnels or public exposure; strictly restricted to `127.0.0.1` with `X-AI-Personas-Bridge: gemini-acp-v1` and per-task CSPRNG leases.

## Install in Google Chrome / Chromium / Edge / Brave
1. Open `chrome://extensions` in your signed-in browser.
2. Enable **Developer mode** (top-right toggle).
3. Click **Load unpacked** and select this folder:
   `extensions/gemini-acp-bridge`
4. Open `https://gemini.google.com/app` — you will see the **AI-Personas ACP** status pill in the bottom-right corner and **CHROME ACP LIVE** in Persona Studio's Connection panel.
