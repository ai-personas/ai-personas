// AI-Personas Gemini Browser ACP Bridge — Manifest V3 Service Worker
// Bridges authenticated Google Gemini (Chat / Task / Agent / Notebook) tabs
// to the local loopback AI-Personas MCP Gateway as real-time ACP workcells.

const DEFAULT_PORT = 18090;
const BRIDGE_HEADER_NAME = "X-AI-Personas-Bridge";
const BRIDGE_HEADER_VALUE = "gemini-acp-v1";
const EXTENSION_VERSION = "0.1.0";

const state = {
  gatewayPort: DEFAULT_PORT,
  gatewayConnected: false,
  bridgeId: "ext-" + Math.random().toString(16).slice(2, 10),
  lastHeartbeatAt: 0,
  detectedModel: null,
  // tabId -> { taskId, mode, phase, modelName, url, streamBytes }
  sessionsByTab: new Map(),
  // taskId -> tabId (prevents opening duplicate tabs for the same task)
  claimedTaskTabs: new Map(),
};

async function loadSavedPort() {
  try {
    const res = await chrome.storage.local.get(["gatewayPort"]);
    const p = Number(res.gatewayPort);
    if (Number.isInteger(p) && p > 0 && p <= 65535) {
      state.gatewayPort = p;
    }
  } catch (_) {}
}

async function savePort(port) {
  const p = Number(port);
  if (!Number.isInteger(p) || p <= 0 || p > 65535) return;
  state.gatewayPort = p;
  try {
    await chrome.storage.local.set({ gatewayPort: p });
  } catch (_) {}
}

function baseUrl(port = state.gatewayPort) {
  return `http://127.0.0.1:${port}`;
}

async function gatewayFetch(path, options = {}, portOverride = null) {
  const port = portOverride || state.gatewayPort;
  const headers = Object.assign(
    {
      [BRIDGE_HEADER_NAME]: BRIDGE_HEADER_VALUE,
    },
    options.headers || {}
  );
  if (options.body && !headers["Content-Type"]) {
    headers["Content-Type"] = "application/json";
  }
  const resp = await fetch(`${baseUrl(port)}${path}`, {
    ...options,
    headers,
    cache: "no-store",
  });
  const text = await resp.text();
  let json = null;
  try {
    json = text ? JSON.parse(text) : {};
  } catch (_) {
    json = { ok: false, raw: text };
  }
  if (!resp.ok) {
    return {
      ok: false,
      status: resp.status,
      error: (json && json.error) || `HTTP ${resp.status}`,
      data: json,
    };
  }
  return { ok: true, status: resp.status, data: json };
}

async function listGeminiTabs() {
  try {
    return await chrome.tabs.query({
      url: ["https://gemini.google.com/*", "https://notebooklm.google.com/*"],
    });
  } catch (_) {
    return [];
  }
}

function modeForSurface(surface, explicitMode) {
  if (explicitMode && String(explicitMode).trim()) {
    return String(explicitMode).trim().toLowerCase();
  }
  const s = String(surface || "").toLowerCase();
  if (s.includes("chat")) return "chat";
  if (s.includes("notebook")) return "notebook";
  if (s.includes("agent")) return "agent";
  return "task";
}

function buildGeminiLaunchUrl(taskId, mode, surface, port) {
  const params = new URLSearchParams();
  if (taskId) params.set("ap_task", taskId);
  params.set("ap_mode", mode || "task");
  if (surface) params.set("ap_surface", surface);
  params.set("ap_port", String(port || state.gatewayPort));
  return `https://gemini.google.com/app#${params.toString()}`;
}

async function maybeOpenTabForQueuedTask(task) {
  const taskId = task && task.task_id;
  if (!taskId) return;
  // Only auto-open queued tasks that no tab is already handling.
  if (task.status !== "queued") return;
  if (state.claimedTaskTabs.has(taskId)) {
    const existingTabId = state.claimedTaskTabs.get(taskId);
    try {
      await chrome.tabs.get(existingTabId);
      return;
    } catch (_) {
      state.claimedTaskTabs.delete(taskId);
    }
  }
  // Check if a Gemini tab already has #ap_task=<taskId> (e.g. launched by Rust workcell.rs)
  const tabs = await listGeminiTabs();
  for (const t of tabs) {
    if (t.url && t.url.includes(`ap_task=${encodeURIComponent(taskId)}`)) {
      state.claimedTaskTabs.set(taskId, t.id);
      return;
    }
  }
  const mode = modeForSurface(task.surface, task.mode);
  const url = buildGeminiLaunchUrl(taskId, mode, task.surface, state.gatewayPort);
  try {
    const created = await chrome.tabs.create({ url, active: true });
    if (created && created.id != null) {
      state.claimedTaskTabs.set(taskId, created.id);
    }
  } catch (_) {}
}

async function sendHeartbeat() {
  await loadSavedPort();
  const tabs = await listGeminiTabs();
  const activeSessions = [];
  for (const [tabId, sess] of state.sessionsByTab.entries()) {
    if (!tabs.some((t) => t.id === tabId)) {
      state.sessionsByTab.delete(tabId);
      continue;
    }
    if (sess.taskId) {
      activeSessions.push({
        task_id: sess.taskId,
        mode: sess.mode || "task",
        phase: sess.phase || "running",
        model_name: sess.modelName || null,
        tab_url: sess.url || null,
        stream_bytes: sess.streamBytes || 0,
      });
    }
  }

  const ua = typeof navigator !== "undefined" ? navigator.userAgent : "Chrome";
  const m = ua.match(/Chrome\/([\d.]+)/);
  const browserLabel = m ? `Chrome ${m[1].split(".")[0]}` : "Chrome";

  const payload = {
    bridge_id: state.bridgeId,
    browser: browserLabel,
    extension_version: EXTENSION_VERSION,
    active_gemini_tabs: tabs.length,
    detected_model: state.detectedModel,
    active_sessions: activeSessions,
  };

  const res = await gatewayFetch("/workcell/api/bridge/heartbeat", {
    method: "POST",
    body: JSON.stringify(payload),
  });
  state.gatewayConnected = Boolean(res.ok);
  if (res.ok) {
    state.lastHeartbeatAt = Date.now();
    const pending = (res.data && res.data.pending_tasks) || [];
    for (const task of pending) {
      await maybeOpenTabForQueuedTask(task);
    }
  }
  return res;
}

chrome.runtime.onInstalled.addListener(() => {
  chrome.alarms.create("ap_bridge_heartbeat", { periodInMinutes: 0.25 });
  sendHeartbeat();
});

chrome.runtime.onStartup.addListener(() => {
  chrome.alarms.create("ap_bridge_heartbeat", { periodInMinutes: 0.25 });
  sendHeartbeat();
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === "ap_bridge_heartbeat") {
    sendHeartbeat();
  }
});

// Fast 4-second heartbeat while Service Worker is awake
setInterval(() => {
  sendHeartbeat().catch(() => {});
}, 4000);

chrome.tabs.onRemoved.addListener((tabId) => {
  const prev = state.sessionsByTab.get(tabId);
  if (prev && prev.taskId && state.claimedTaskTabs.get(prev.taskId) === tabId) {
    state.claimedTaskTabs.delete(prev.taskId);
  }
  state.sessionsByTab.delete(tabId);
});

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  (async () => {
    const tabId = sender && sender.tab ? sender.tab.id : null;
    if (!msg || !msg.type) {
      sendResponse({ ok: false, error: "missing message type" });
      return;
    }

    if (msg.port && Number(msg.port) > 0) {
      await savePort(msg.port);
    }

    switch (msg.type) {
      case "AP_REGISTER_TAB": {
        if (msg.modelName) {
          state.detectedModel = msg.modelName;
        }
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: msg.taskId || cur.taskId || null,
            mode: msg.mode || cur.mode || "chat",
            phase: msg.phase || cur.phase || "standby",
            modelName: msg.modelName || cur.modelName || null,
            url: (sender.tab && sender.tab.url) || msg.url || cur.url || null,
            streamBytes: cur.streamBytes || 0,
          });
          if (msg.taskId) {
            state.claimedTaskTabs.set(msg.taskId, tabId);
          }
        }
        const hb = await sendHeartbeat();
        sendResponse({
          ok: true,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: state.gatewayPort,
          pendingTasks: (hb.ok && hb.data && hb.data.pending_tasks) || [],
        });
        return;
      }

      case "AP_CLAIM_TASK": {
        if (tabId != null && msg.taskId) {
          state.claimedTaskTabs.set(msg.taskId, tabId);
          state.sessionsByTab.set(tabId, {
            taskId: msg.taskId,
            mode: msg.mode || "task",
            phase: "claiming",
            modelName: msg.modelName || state.detectedModel || null,
            url: (sender.tab && sender.tab.url) || null,
            streamBytes: 0,
          });
        }
        if (msg.modelName) state.detectedModel = msg.modelName;
        const res = await gatewayFetch("/workcell/api/claim", {
          method: "POST",
          body: JSON.stringify({
            task_id: msg.taskId,
            mode: msg.mode,
            model_id: msg.modelId || null,
            model_name: msg.modelName || null,
            tab_url: (sender.tab && sender.tab.url) || null,
          }),
        });
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_STREAM_CHUNK": {
        if (msg.modelName) state.detectedModel = msg.modelName;
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: msg.taskId || cur.taskId,
            phase: msg.phase || "streaming",
            modelName: msg.modelName || cur.modelName,
            streamBytes: msg.streamBytes || cur.streamBytes || 0,
          });
        }
        const res = await gatewayFetch("/workcell/api/stream", {
          method: "POST",
          body: JSON.stringify({
            task_id: msg.taskId,
            session_update: msg.sessionUpdate || (msg.isThought ? "agent_thought_chunk" : "agent_message_chunk"),
            delta: msg.delta || "",
            preview: msg.preview || null,
            reasoning: msg.reasoning || null,
            is_thought: Boolean(msg.isThought),
            stream_bytes: msg.streamBytes || undefined,
            model_id: msg.modelId || null,
            model_name: msg.modelName || null,
            phase: msg.phase || "streaming",
          }),
        });
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_ACP_TOOL": {
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            phase: `tool:${msg.tool}`,
          });
        }
        const res = await gatewayFetch("/workcell/api/acp-tool", {
          method: "POST",
          body: JSON.stringify({
            task_id: msg.taskId,
            tool: msg.tool,
            arguments: msg.arguments || {},
          }),
        });
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_POLL_CONSULTATION": {
        const qs = new URLSearchParams({
          task_id: String(msg.taskId || ""),
          consultation_id: String(msg.consultationId || ""),
        });
        const res = await gatewayFetch(`/workcell/api/poll?${qs.toString()}`, {
          method: "GET",
        });
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_COMPLETE_TASK": {
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            phase: "completed",
          });
        }
        const res = await gatewayFetch("/workcell/api/complete", {
          method: "POST",
          body: JSON.stringify({
            task_id: msg.taskId,
            summary: msg.summary || "",
            artifacts: msg.artifacts || [],
          }),
        });
        sendResponse(res.ok ? { ok: true, data: res.data } : { ok: false, error: res.error });
        return;
      }

      case "AP_GET_STATUS": {
        await sendHeartbeat();
        const tabs = await listGeminiTabs();
        sendResponse({
          ok: true,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: state.gatewayPort,
          detectedModel: state.detectedModel,
          activeGeminiTabs: tabs.length,
          sessions: Array.from(state.sessionsByTab.values()),
        });
        return;
      }

      case "AP_SET_PORT": {
        await savePort(msg.port);
        const hb = await sendHeartbeat();
        sendResponse({
          ok: hb.ok,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: state.gatewayPort,
        });
        return;
      }

      case "AP_LAUNCH_SURFACE": {
        const mode = msg.mode || "task";
        const surface =
          mode === "chat"
            ? "gemini_web_chat"
            : mode === "notebook"
            ? "gemini_web_notebook"
            : mode === "agent"
            ? "gemini_web_agent"
            : "gemini_web_tasks";
        const url = buildGeminiLaunchUrl(null, mode, surface, state.gatewayPort);
        const created = await chrome.tabs.create({ url, active: true });
        sendResponse({ ok: true, tabId: created && created.id });
        return;
      }

      default:
        sendResponse({ ok: false, error: `unknown message type: ${msg.type}` });
    }
  })().catch((err) => {
    sendResponse({ ok: false, error: String(err) });
  });
  return true;
});

// Initial wake-up heartbeat
sendHeartbeat().catch(() => {});
