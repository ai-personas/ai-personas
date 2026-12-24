// AI-Personas Gemini Browser ACP Bridge — Manifest V3 Service Worker
// Bridges authenticated Google Gemini (Chat / Task / Agent / Notebook) and NotebookLM tabs
// to local loopback AI-Personas MCP Gateways as real-time ACP workcells.

const DEFAULT_PORT = 18090;
const GATEWAY_PORT_POOL = [
  18090, 18091, 18092, 18093, 18094, 18095, 18096, 18097, 18098, 18099,
];
const BRIDGE_HEADER_NAME = "X-AI-Personas-Bridge";
const BRIDGE_HEADER_VALUE = "gemini-acp-v1";
const EXTENSION_VERSION =
  (typeof chrome !== "undefined" &&
    chrome.runtime &&
    typeof chrome.runtime.getManifest === "function" &&
    chrome.runtime.getManifest().version) ||
  "0.2.2";
const HEARTBEAT_TIMEOUT_MS = 3000;
const MCP_TIMEOUT_MS = 30000;
const QUEUED_TASK_OPEN_DELAY_MS = 3000;
const TAB_INTENT_STORAGE_KEY = "ap_tab_intents_v1";
const DEDICATED_ACP_TABS_STORAGE_KEY = "ap_dedicated_acp_tab_ids_v1";
const CIRCUIT_BREAKER_STORAGE_KEY = "ap_circuit_breaker_v1";
const TAB_INTENT_MAX_AGE_MS = 6 * 60 * 60 * 1000; // 6 hours
const DEFAULT_MAX_BROWSER_CONCURRENCY = 1;
const MIN_BROWSER_CONCURRENCY = 1;
const MAX_BROWSER_CONCURRENCY = 3;
const DEFAULT_COOLDOWN_SECS = 900;
const UNUSUAL_TRAFFIC_URL_RE = /\/sorry\b|recaptcha|challenge\/recaptcha/i;

const GEMINI_TAB_PATTERNS = [
  "https://gemini.google.com/*",
  "https://notebooklm.google.com/*",
  "https://notebook.google.com/*",
];

const TERMINAL_PHASES = new Set([
  "completed",
  "cancelled",
  "failed",
  "error",
  "handed_off",
  "standby",
  "ready",
  "connected",
  "idle",
  "paused_cooldown",
]);

const state = {
  gatewayPort: DEFAULT_PORT,
  gatewayConnected: false,
  bridgeId: "ext-" + Math.random().toString(16).slice(2, 10),
  lastHeartbeatAt: 0,
  heartbeatCount: 0,
  detectedModel: null,
  // Bounded pool of reusable dedicated Gemini ACP tab IDs (persisted in chrome.storage.session)
  dedicatedAcpTabIds: [],
  // Max concurrent browser tasks synced from gateway heartbeat (default 1, clamped 1..=3)
  maxConcurrentBrowserTasks: DEFAULT_MAX_BROWSER_CONCURRENCY,
  // Circuit breaker cooldown state (unusual traffic / rate limit)
  circuitBreakerUntilMs: 0,
  circuitBreakerReason: null,
  // Number of dispatches currently in flight (awaiting sendMessage / tabs.update / tabs.create)
  dispatchingCount: 0,
  // Tab IDs currently reserved by an in-flight dispatch
  reservedTabIds: new Set(),
  // tabId -> { taskId, mode, phase, modelName, url, streamBytes, port }
  sessionsByTab: new Map(),
  // taskId -> tabId (prevents opening duplicate tabs for the same task)
  claimedTaskTabs: new Map(),
  // Per-tab and per-task port routing
  tabPorts: new Map(), // Map<tabId, port>
  taskPorts: new Map(), // Map<taskId, port>
  // Known live gateways deduplicated by workspace_root
  // Map<port, { port, host, workspaceRoot, mcpUrl, bridge, activeBrowserTasks, lastSeenAt, connected }>
  knownGateways: new Map(),
  // Persisted in chrome.storage.session: tabId -> { taskId, mode, surface, port, model, ts, openerTabId, completed }
  tabIntents: new Map(),
  // taskId -> { fromTabId, toTabId, ts }
  handedOffTasks: new Map(),
  // Guards against concurrent tab creation for the same queued task
  openingTasks: new Set(),
  // Tasks already notified as cancelled (taskId -> ts)
  cancelledTasks: new Map(),
};

let savedPortLoaded = false;
let sessionHydrationPromise = null;
let heartbeatInFlight = null;

function isValidPort(port) {
  const p = Number(port);
  return Number.isInteger(p) && p > 0 && p <= 65535;
}

function normalizePort(port) {
  const p = Number(port);
  return isValidPort(p) ? p : null;
}

async function loadSavedPort() {
  if (savedPortLoaded) return state.gatewayPort;
  try {
    const res = await chrome.storage.local.get(["gatewayPort"]);
    const p = normalizePort(res && res.gatewayPort);
    if (p) {
      state.gatewayPort = p;
    }
    savedPortLoaded = true;
  } catch (_) {}
  return state.gatewayPort;
}

// ONLY AP_SET_PORT calls savePort() to persist gatewayPort in chrome.storage.local.
async function savePort(port) {
  const p = normalizePort(port);
  if (!p) return null;
  state.gatewayPort = p;
  savedPortLoaded = true;
  try {
    await chrome.storage.local.set({ gatewayPort: p });
  } catch (_) {}
  return p;
}

// ── Session Storage Persistence for Per-Tab Launch Intents, Pool & Circuit Breaker ──

function clampBrowserConcurrency(raw) {
  const n = Number(raw);
  if (!Number.isFinite(n) || n <= 0) return DEFAULT_MAX_BROWSER_CONCURRENCY;
  return Math.max(
    MIN_BROWSER_CONCURRENCY,
    Math.min(MAX_BROWSER_CONCURRENCY, Math.floor(n))
  );
}

function isCircuitBreakerActive() {
  if (!state.circuitBreakerUntilMs) return false;
  if (Date.now() < state.circuitBreakerUntilMs) return true;
  state.circuitBreakerUntilMs = 0;
  state.circuitBreakerReason = null;
  persistCircuitBreaker().catch(() => {});
  return false;
}

async function persistDedicatedAcpTabIds() {
  try {
    if (!chrome.storage || !chrome.storage.session) return;
    await chrome.storage.session.set({
      [DEDICATED_ACP_TABS_STORAGE_KEY]: state.dedicatedAcpTabIds.slice(),
    });
  } catch (_) {}
}

async function registerDedicatedAcpTabId(tabId) {
  const id = Number(tabId);
  if (!Number.isInteger(id) || id <= 0) return;
  await ensureSessionLoaded();
  const next = state.dedicatedAcpTabIds.filter((existing) => existing !== id);
  next.push(id);
  state.dedicatedAcpTabIds = next;
  await persistDedicatedAcpTabIds();
}

async function removeDedicatedAcpTabId(tabId) {
  const id = Number(tabId);
  if (!Number.isInteger(id)) return;
  await ensureSessionLoaded();
  const prevLen = state.dedicatedAcpTabIds.length;
  state.dedicatedAcpTabIds = state.dedicatedAcpTabIds.filter((existing) => existing !== id);
  if (state.dedicatedAcpTabIds.length !== prevLen) {
    await persistDedicatedAcpTabIds();
  }
}

async function persistCircuitBreaker() {
  try {
    if (!chrome.storage || !chrome.storage.session) return;
    await chrome.storage.session.set({
      [CIRCUIT_BREAKER_STORAGE_KEY]: {
        untilMs: state.circuitBreakerUntilMs || 0,
        reason: state.circuitBreakerReason || null,
      },
    });
  } catch (_) {}
}

async function setCircuitBreaker(untilMs, reason) {
  await ensureSessionLoaded();
  const numericUntil = Number(untilMs) || 0;
  if (numericUntil > Date.now()) {
    state.circuitBreakerUntilMs = numericUntil;
    state.circuitBreakerReason =
      reason || state.circuitBreakerReason || "Google unusual traffic cooldown active";
  } else {
    state.circuitBreakerUntilMs = 0;
    state.circuitBreakerReason = null;
  }
  await persistCircuitBreaker();
}

async function ensureSessionLoaded() {
  if (!sessionHydrationPromise) {
    sessionHydrationPromise = (async () => {
      try {
        if (!chrome.storage || !chrome.storage.session) return;
        const stored = await chrome.storage.session.get([
          TAB_INTENT_STORAGE_KEY,
          DEDICATED_ACP_TABS_STORAGE_KEY,
          CIRCUIT_BREAKER_STORAGE_KEY,
        ]);
        const rawMap = stored && stored[TAB_INTENT_STORAGE_KEY];
        if (rawMap && typeof rawMap === "object") {
          const now = Date.now();
          for (const [k, intent] of Object.entries(rawMap)) {
            const tabId = Number(k);
            if (!Number.isInteger(tabId) || !intent || typeof intent !== "object") continue;
            if (intent.ts && now - intent.ts > TAB_INTENT_MAX_AGE_MS) continue;
            state.tabIntents.set(tabId, intent);
            const p = normalizePort(intent.port);
            if (p) state.tabPorts.set(tabId, p);
            if (intent.taskId && p) state.taskPorts.set(intent.taskId, p);
            if (intent.taskId && !intent.completed && !state.claimedTaskTabs.has(intent.taskId)) {
              state.claimedTaskTabs.set(intent.taskId, tabId);
            }
          }
        }
        const rawPool = stored && stored[DEDICATED_ACP_TABS_STORAGE_KEY];
        if (Array.isArray(rawPool)) {
          const seen = new Set();
          const hydrated = [];
          for (const item of rawPool) {
            const id = Number(item);
            if (Number.isInteger(id) && id > 0 && !seen.has(id)) {
              seen.add(id);
              hydrated.push(id);
            }
          }
          state.dedicatedAcpTabIds = hydrated;
        }
        const rawCb = stored && stored[CIRCUIT_BREAKER_STORAGE_KEY];
        if (rawCb && typeof rawCb === "object") {
          const untilMs = Number(rawCb.untilMs) || 0;
          if (untilMs > Date.now()) {
            state.circuitBreakerUntilMs = untilMs;
            state.circuitBreakerReason = rawCb.reason || null;
          }
        }
      } catch (_) {}
    })();
  }
  await sessionHydrationPromise;
}

async function persistTabIntents() {
  try {
    if (!chrome.storage || !chrome.storage.session) return;
    const obj = {};
    for (const [tabId, intent] of state.tabIntents.entries()) {
      obj[String(tabId)] = intent;
    }
    await chrome.storage.session.set({ [TAB_INTENT_STORAGE_KEY]: obj });
  } catch (_) {}
}

async function setTabIntent(tabId, intent) {
  if (tabId == null || !Number.isInteger(Number(tabId))) return;
  await ensureSessionLoaded();
  const id = Number(tabId);
  const prev = state.tabIntents.get(id) || {};
  const merged = {
    taskId: intent.taskId !== undefined ? intent.taskId : prev.taskId || null,
    mode: intent.mode !== undefined ? intent.mode : prev.mode || null,
    surface: intent.surface !== undefined ? intent.surface : prev.surface || null,
    port: normalizePort(intent.port) || normalizePort(prev.port) || null,
    model: intent.model !== undefined ? intent.model : prev.model || null,
    openerTabId: intent.openerTabId !== undefined ? intent.openerTabId : prev.openerTabId || null,
    completed: intent.completed !== undefined ? Boolean(intent.completed) : Boolean(prev.completed),
    ts: intent.ts || Date.now(),
  };
  state.tabIntents.set(id, merged);
  if (merged.port) {
    state.tabPorts.set(id, merged.port);
    if (merged.taskId) state.taskPorts.set(merged.taskId, merged.port);
  }
  if (merged.taskId && !merged.completed) {
    state.claimedTaskTabs.set(merged.taskId, id);
  }
  await persistTabIntents();
  return merged;
}

async function getTabIntent(tabId) {
  if (tabId == null) return null;
  await ensureSessionLoaded();
  return state.tabIntents.get(Number(tabId)) || null;
}

async function deleteTabIntent(tabId) {
  if (tabId == null) return;
  await ensureSessionLoaded();
  if (state.tabIntents.delete(Number(tabId))) {
    await persistTabIntents();
  }
}

async function markTabIntentFinished(tabId, taskId) {
  await ensureSessionLoaded();
  if (tabId != null && state.tabIntents.has(Number(tabId))) {
    const cur = state.tabIntents.get(Number(tabId));
    if (!taskId || cur.taskId === taskId) {
      cur.completed = true;
      cur.ts = Date.now();
      state.tabIntents.set(Number(tabId), cur);
      await persistTabIntents();
    }
  }
}

// ── URL Classification & Launch Intent Parsing ──

function isGeminiDomainHost(hostname) {
  const h = String(hostname || "").toLowerCase();
  return (
    h === "gemini.google.com" ||
    h === "notebooklm.google.com" ||
    h === "notebook.google.com"
  );
}

function isGeminiOrGoogleAuthUrl(rawUrl) {
  if (!rawUrl) return true;
  if (rawUrl === "about:blank" || rawUrl.startsWith("chrome://newtab")) return true;
  try {
    const u = new URL(rawUrl);
    const h = u.hostname.toLowerCase();
    return (
      isGeminiDomainHost(h) ||
      h === "accounts.google.com" ||
      h.endsWith(".google.com")
    );
  } catch (_) {
    return false;
  }
}

function parseLaunchUrl(rawUrl) {
  if (!rawUrl || typeof rawUrl !== "string") return null;
  let u;
  try {
    u = new URL(rawUrl);
  } catch (_) {
    return null;
  }

  // If accounts.google.com wraps the target in ?continue=..., inspect that too
  if (u.hostname.toLowerCase() === "accounts.google.com") {
    const cont = u.searchParams.get("continue");
    if (cont) {
      const nested = parseLaunchUrl(cont);
      if (nested) return nested;
    }
  }

  if (!isGeminiDomainHost(u.hostname)) return null;

  const hashParams = new URLSearchParams((u.hash || "").replace(/^#/, ""));
  const searchParams = u.searchParams;

  const pick = (key) => {
    const hv = hashParams.get(key);
    if (hv !== null && hv.trim() !== "") return hv.trim();
    const sv = searchParams.get(key);
    if (sv !== null && sv.trim() !== "") return sv.trim();
    return null;
  };

  const taskId = pick("ap_task");
  const mode = pick("ap_mode") ? pick("ap_mode").toLowerCase() : null;
  const surface = pick("ap_surface");
  const port = normalizePort(pick("ap_port"));
  const model = pick("ap_model");

  if (!taskId && !mode && !surface && !port && !model) {
    return null;
  }

  return {
    taskId,
    mode,
    surface,
    port,
    model,
    ts: Date.now(),
  };
}

// ── Resilient Loopback Fetch with AbortController & [::1] Fallback ──

async function fetchOnceWithTimeout(url, options, timeoutMs) {
  const controller = new AbortController();
  const timer = setTimeout(() => {
    try {
      controller.abort();
    } catch (_) {}
  }, timeoutMs);
  try {
    const resp = await fetch(url, {
      ...options,
      signal: controller.signal,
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
        networkError: false,
      };
    }
    return { ok: true, status: resp.status, data: json, networkError: false };
  } catch (err) {
    const msg =
      err && err.name === "AbortError"
        ? `timeout after ${timeoutMs}ms`
        : String((err && err.message) || err || "network error");
    return {
      ok: false,
      status: 0,
      error: msg,
      data: null,
      networkError: true,
    };
  } finally {
    clearTimeout(timer);
  }
}

async function gatewayFetch(path, options = {}, portOverride = null) {
  const port = normalizePort(portOverride) || state.gatewayPort || DEFAULT_PORT;
  const timeoutMs =
    typeof options.timeoutMs === "number" && options.timeoutMs > 0
      ? options.timeoutMs
      : MCP_TIMEOUT_MS;

  const fetchOpts = { ...options };
  delete fetchOpts.timeoutMs;

  const headers = Object.assign(
    {
      [BRIDGE_HEADER_NAME]: BRIDGE_HEADER_VALUE,
    },
    fetchOpts.headers || {}
  );
  if (fetchOpts.body && !headers["Content-Type"]) {
    headers["Content-Type"] = "application/json";
  }
  fetchOpts.headers = headers;

  const known = state.knownGateways.get(port);
  const hosts =
    known && known.host === "[::1]"
      ? ["[::1]", "127.0.0.1"]
      : ["127.0.0.1", "[::1]"];

  let lastResult = {
    ok: false,
    status: 0,
    error: "gateway unreachable",
    data: null,
    networkError: true,
    port,
  };

  for (let i = 0; i < hosts.length; i++) {
    const host = hosts[i];
    const res = await fetchOnceWithTimeout(
      `http://${host}:${port}${path}`,
      fetchOpts,
      timeoutMs
    );
    lastResult = { ...res, host, port };
    if (res.ok || !res.networkError) {
      if (known && res.ok) {
        known.host = host;
      }
      return lastResult;
    }
  }
  return lastResult;
}

// ── Multi-Gateway Discovery & Port Routing ──

function normalizeWorkspaceKey(ws) {
  if (!ws || typeof ws !== "string") return null;
  return ws.trim().replace(/[\\/]+$/, "").toLowerCase() || null;
}

function getConnectedGatewayPorts() {
  const ports = [];
  for (const [port, meta] of state.knownGateways.entries()) {
    if (meta && meta.connected) ports.push(port);
  }
  return ports;
}

async function probeGatewayPort(port) {
  const res = await gatewayFetch(
    "/workcell/api/bridge/status",
    { method: "GET", timeoutMs: HEARTBEAT_TIMEOUT_MS },
    port
  );
  if (res.ok && res.data && res.data.ok) {
    const rawMaxConc =
      res.data.max_browser_concurrency !== undefined
        ? res.data.max_browser_concurrency
        : res.data.max_concurrent_browser_tasks !== undefined
        ? res.data.max_concurrent_browser_tasks
        : res.data.bridge && res.data.bridge.max_browser_concurrency !== undefined
        ? res.data.bridge.max_browser_concurrency
        : undefined;
    if (rawMaxConc !== undefined && rawMaxConc !== null) {
      state.maxConcurrentBrowserTasks = clampBrowserConcurrency(rawMaxConc);
    }
    return {
      port,
      host: res.host || "127.0.0.1",
      workspaceRoot: res.data.workspace_root || null,
      mcpUrl: res.data.mcp_url || null,
      bridge: res.data.bridge || null,
      activeBrowserTasks: Number(res.data.active_browser_tasks || 0),
      lastSeenAt: Date.now(),
      connected: true,
    };
  }
  // Fallback probe /healthz only if bridge/status returned 404 (older gateway)
  if (res.status === 404) {
    const hz = await gatewayFetch(
      "/healthz",
      { method: "GET", timeoutMs: HEARTBEAT_TIMEOUT_MS },
      port
    );
    if (hz.ok && hz.data && hz.data.ok) {
      return {
        port,
        host: hz.host || "127.0.0.1",
        workspaceRoot: null,
        mcpUrl: `http://${hz.host || "127.0.0.1"}:${port}/mcp`,
        bridge: null,
        activeBrowserTasks: 0,
        lastSeenAt: Date.now(),
        connected: true,
      };
    }
  }
  return null;
}

async function discoverGateways() {
  await loadSavedPort();
  const candidates = new Set(GATEWAY_PORT_POOL);
  if (isValidPort(state.gatewayPort)) candidates.add(state.gatewayPort);
  for (const p of state.tabPorts.values()) {
    if (isValidPort(p)) candidates.add(p);
  }
  for (const p of state.taskPorts.values()) {
    if (isValidPort(p)) candidates.add(p);
  }

  const results = await Promise.all(
    Array.from(candidates).map((p) => probeGatewayPort(p).catch(() => null))
  );

  // Deduplicate live gateways by workspace_root
  const byWorkspace = new Map();
  const anonymous = [];
  for (const meta of results) {
    if (!meta) continue;
    const wsKey = normalizeWorkspaceKey(meta.workspaceRoot);
    if (!wsKey) {
      anonymous.push(meta);
      continue;
    }
    const existing = byWorkspace.get(wsKey);
    if (!existing) {
      byWorkspace.set(wsKey, meta);
    } else {
      // Prefer configured gatewayPort, then higher activeBrowserTasks, then lower port
      const preferNew =
        (meta.port === state.gatewayPort && existing.port !== state.gatewayPort) ||
        (existing.port !== state.gatewayPort &&
          (meta.activeBrowserTasks > existing.activeBrowserTasks ||
            (meta.activeBrowserTasks === existing.activeBrowserTasks &&
              meta.port < existing.port)));
      if (preferNew) {
        byWorkspace.set(wsKey, meta);
      }
    }
  }

  const nextMap = new Map();
  for (const meta of byWorkspace.values()) {
    nextMap.set(meta.port, meta);
  }
  for (const meta of anonymous) {
    if (!nextMap.has(meta.port)) {
      nextMap.set(meta.port, meta);
    }
  }

  state.knownGateways = nextMap;
  state.gatewayConnected = nextMap.size > 0;
  return Array.from(nextMap.values());
}

function getPrimaryGatewayPort() {
  if (state.knownGateways.has(state.gatewayPort)) {
    return state.gatewayPort;
  }
  const live = getConnectedGatewayPorts();
  if (live.length > 0) return live[0];
  return state.gatewayPort || DEFAULT_PORT;
}

function resolvePortForRequest({ port, taskId, tabId } = {}) {
  const explicit = normalizePort(port);
  if (explicit) return explicit;
  if (taskId && state.taskPorts.has(taskId)) {
    return state.taskPorts.get(taskId);
  }
  if (tabId != null && state.tabPorts.has(tabId)) {
    return state.tabPorts.get(tabId);
  }
  if (tabId != null) {
    const intent = state.tabIntents.get(Number(tabId));
    if (intent && normalizePort(intent.port)) {
      return normalizePort(intent.port);
    }
  }
  return getPrimaryGatewayPort();
}

// ── Tabs & Launch URL Helpers ──

async function listGeminiTabs() {
  try {
    return await chrome.tabs.query({ url: GEMINI_TAB_PATTERNS });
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

function buildGeminiLaunchUrl(taskId, mode, surface, port, model) {
  const params = new URLSearchParams();
  if (taskId) params.set("ap_task", taskId);
  params.set("ap_mode", mode || "task");
  if (surface) params.set("ap_surface", surface);
  params.set("ap_port", String(normalizePort(port) || getPrimaryGatewayPort()));
  if (model && String(model).trim()) {
    params.set("ap_model", String(model).trim());
  }
  return `https://gemini.google.com/app#${params.toString()}`;
}

function taskAgeMs(task, serverTimeUnix) {
  const raw = task && (task.created !== undefined ? task.created : task.created_at);
  if (raw == null) return Infinity;
  let createdMs;
  if (typeof raw === "number") {
    createdMs = raw > 1e12 ? raw : raw * 1000;
  } else if (typeof raw === "string" && /^\d+$/.test(raw.trim())) {
    const n = Number(raw.trim());
    createdMs = n > 1e12 ? n : n * 1000;
  } else {
    createdMs = Date.parse(String(raw));
  }
  if (!Number.isFinite(createdMs)) return Infinity;
  const nowMs =
    typeof serverTimeUnix === "number" && Number.isFinite(serverTimeUnix) && serverTimeUnix > 0
      ? serverTimeUnix > 1e12
        ? serverTimeUnix
        : serverTimeUnix * 1000
      : Date.now();
  return nowMs - createdMs;
}

function tabUrlMatchesTask(tab, taskId) {
  if (!tab || !taskId) return false;
  const encoded = encodeURIComponent(taskId);
  const candidates = [tab.pendingUrl, tab.url].filter(Boolean);
  for (const raw of candidates) {
    if (raw.includes(`ap_task=${encoded}`) || raw.includes(`ap_task=${taskId}`)) {
      return true;
    }
    const parsed = parseLaunchUrl(raw);
    if (parsed && parsed.taskId === taskId) return true;
  }
  return false;
}

function findTabsOwningTask(taskId, liveTabIds = null) {
  const result = new Set();
  if (!taskId) return [];
  const claimed = state.claimedTaskTabs.get(taskId);
  if (claimed != null && (!liveTabIds || liveTabIds.has(claimed))) {
    result.add(claimed);
  }
  for (const [tid, sess] of state.sessionsByTab.entries()) {
    if (sess && sess.taskId === taskId && (!liveTabIds || liveTabIds.has(tid))) {
      result.add(tid);
    }
  }
  for (const [tid, intent] of state.tabIntents.entries()) {
    if (
      intent &&
      intent.taskId === taskId &&
      !intent.completed &&
      (!liveTabIds || liveTabIds.has(tid))
    ) {
      result.add(tid);
    }
  }
  return Array.from(result);
}

async function notifyTaskCancelled(taskId, status = "cancelled") {
  if (!taskId) return;
  state.cancelledTasks.set(taskId, Date.now());
  const tabIds = findTabsOwningTask(taskId);
  for (const tid of tabIds) {
    const sess = state.sessionsByTab.get(tid);
    if (sess && sess.taskId === taskId) {
      sess.phase = "cancelled";
      state.sessionsByTab.set(tid, sess);
    }
    await markTabIntentFinished(tid, taskId);
    try {
      await chrome.tabs.sendMessage(tid, {
        type: "AP_CANCEL_TASK",
        taskId,
        status: status || "cancelled",
      });
    } catch (_) {}
  }
  if (state.claimedTaskTabs.has(taskId)) {
    state.claimedTaskTabs.delete(taskId);
  }
}

function isAbortResponse(data) {
  if (!data || typeof data !== "object") return false;
  if (data.abort === true || data.cancelled === true) return true;
  const st = String(data.status || "").toLowerCase();
  if (st === "cancelled" || st === "aborted") return true;
  if (data.ignored === true && (st === "cancelled" || st === "failed" || st === "uncertain" || st === "completed")) {
    return true;
  }
  return false;
}

function isSessionActive(sess) {
  if (!sess || typeof sess !== "object") return false;
  const phase = String(sess.phase || "idle").trim().toLowerCase();
  if (!phase || TERMINAL_PHASES.has(phase)) return false;
  return true;
}

function activeRunningSessionCount() {
  let count = 0;
  for (const sess of state.sessionsByTab.values()) {
    if (isSessionActive(sess)) count += 1;
  }
  return count;
}

function hasActiveRunningSession() {
  return activeRunningSessionCount() > 0;
}

function isTabActivelyRunning(tabId) {
  if (tabId == null) return false;
  return isSessionActive(state.sessionsByTab.get(Number(tabId)));
}

function isUrlBlockedForReuse(rawUrl) {
  const u = String(rawUrl || "").trim();
  if (!u) return true;
  if (UNUSUAL_TRAFFIC_URL_RE.test(u)) return true;
  try {
    const parsed = new URL(u);
    if (parsed.hostname.toLowerCase() === "accounts.google.com") return true;
  } catch (_) {
    return true;
  }
  return false;
}

function isReusableGeminiUrl(rawUrl) {
  if (!rawUrl || isUrlBlockedForReuse(rawUrl)) return false;
  try {
    const parsed = new URL(rawUrl);
    return isGeminiDomainHost(parsed.hostname);
  } catch (_) {
    return false;
  }
}

function isGeminiAppHostUrl(rawUrl) {
  if (!rawUrl || isUrlBlockedForReuse(rawUrl)) return false;
  try {
    return new URL(rawUrl).hostname.toLowerCase() === "gemini.google.com";
  } catch (_) {
    return false;
  }
}

async function getLiveDedicatedPoolTabs() {
  await ensureSessionLoaded();
  const liveTabs = [];
  const nextIds = [];
  let changed = false;

  for (const id of state.dedicatedAcpTabIds) {
    try {
      const tab = await chrome.tabs.get(id);
      const rawUrl = (tab && (tab.pendingUrl || tab.url)) || "";
      if (tab && tab.id != null && (isReusableGeminiUrl(rawUrl) || isTabActivelyRunning(tab.id))) {
        nextIds.push(tab.id);
        liveTabs.push(tab);
      } else {
        changed = true;
      }
    } catch (_) {
      changed = true;
    }
  }

  if (changed) {
    state.dedicatedAcpTabIds = nextIds;
    await persistDedicatedAcpTabIds();
  }
  return liveTabs;
}

async function findReusableGeminiTab() {
  await ensureSessionLoaded();

  // 1. Check bounded dedicated reusable tab pool first
  const poolTabs = await getLiveDedicatedPoolTabs();
  const idlePoolTabs = poolTabs.filter((tab) => {
    const rawUrl = (tab && (tab.pendingUrl || tab.url)) || "";
    return (
      tab &&
      tab.id != null &&
      isReusableGeminiUrl(rawUrl) &&
      !isTabActivelyRunning(tab.id) &&
      !state.reservedTabIds.has(tab.id)
    );
  });

  if (idlePoolTabs.length > 0) {
    // Prefer an idle pool tab already on gemini.google.com (enables zero-reload AP_RUN_TASK), then most recently active
    idlePoolTabs.sort((a, b) => {
      const aGemini = isGeminiAppHostUrl(a.pendingUrl || a.url || "") ? 1 : 0;
      const bGemini = isGeminiAppHostUrl(b.pendingUrl || b.url || "") ? 1 : 0;
      if (bGemini !== aGemini) return bGemini - aGemini;
      const la = Number(b.lastAccessed || 0) - Number(a.lastAccessed || 0);
      if (la !== 0) return la;
      const act = (b.active ? 1 : 0) - (a.active ? 1 : 0);
      if (act !== 0) return act;
      return (b.id || 0) - (a.id || 0);
    });
    return idlePoolTabs[0];
  }

  // 2. Otherwise inspect open https://gemini.google.com/* tabs and adopt the most recently active idle tab into the pool
  let geminiTabs = [];
  try {
    geminiTabs = await chrome.tabs.query({ url: ["https://gemini.google.com/*"] });
  } catch (_) {
    geminiTabs = [];
  }

  const idleGeminiTabs = geminiTabs.filter((tab) => {
    const rawUrl = (tab && (tab.pendingUrl || tab.url)) || "";
    return (
      tab &&
      tab.id != null &&
      !isUrlBlockedForReuse(rawUrl) &&
      !isTabActivelyRunning(tab.id) &&
      !state.reservedTabIds.has(tab.id)
    );
  });

  if (idleGeminiTabs.length > 0) {
    idleGeminiTabs.sort((a, b) => {
      const la = Number(b.lastAccessed || 0) - Number(a.lastAccessed || 0);
      if (la !== 0) return la;
      const act = (b.active ? 1 : 0) - (a.active ? 1 : 0);
      if (act !== 0) return act;
      return (b.id || 0) - (a.id || 0);
    });
    const chosen = idleGeminiTabs[0];
    await registerDedicatedAcpTabId(chosen.id);
    return chosen;
  }

  // 3. Zero reusable Gemini tabs exist
  return null;
}

async function triggerUnusualTrafficCircuitBreaker({
  tabId = null,
  taskId = null,
  port = null,
  cooldownSecs = DEFAULT_COOLDOWN_SECS,
  reason = "Google unusual traffic or verification detected",
} = {}) {
  await ensureSessionLoaded();
  const effectiveCooldownSecs =
    Number(cooldownSecs) > 0 ? Math.floor(Number(cooldownSecs)) : DEFAULT_COOLDOWN_SECS;
  const cleanReason = String(
    reason || "Google unusual traffic or verification detected"
  );
  const untilMs = Date.now() + effectiveCooldownSecs * 1000;
  await setCircuitBreaker(untilMs, cleanReason);

  const effectivePort = resolvePortForRequest({ port, taskId, tabId });

  if (tabId != null) {
    const cur = state.sessionsByTab.get(Number(tabId)) || {};
    state.sessionsByTab.set(Number(tabId), {
      ...cur,
      taskId: taskId || cur.taskId || null,
      phase: "paused_cooldown",
      port: effectivePort,
    });
    await markTabIntentFinished(tabId, taskId || cur.taskId || null);
  }

  const cooldownBody = JSON.stringify({
    cooldown_secs: effectiveCooldownSecs,
    reason: cleanReason,
    task_id: taskId || null,
  });

  const notifyPorts = new Set([effectivePort, ...getConnectedGatewayPorts()]);
  let primaryCooldownRes = null;
  for (const gp of notifyPorts) {
    const res = await gatewayFetch(
      "/workcell/api/bridge/cooldown",
      {
        method: "POST",
        body: cooldownBody,
        timeoutMs: HEARTBEAT_TIMEOUT_MS,
      },
      gp
    );
    if (gp === effectivePort) {
      primaryCooldownRes = res;
    }
  }

  let failRes = null;
  if (taskId) {
    state.claimedTaskTabs.delete(taskId);
    failRes = await gatewayFetch(
      "/workcell/api/fail",
      {
        method: "POST",
        body: JSON.stringify({
          task_id: taskId,
          error: cleanReason,
          reason: cleanReason,
          unusual_traffic: true,
        }),
        timeoutMs: MCP_TIMEOUT_MS,
      },
      effectivePort
    );
  }

  return {
    ok: true,
    circuitBreakerUntilMs: untilMs,
    cooldownSecs: effectiveCooldownSecs,
    reason: cleanReason,
    cooldownOk: Boolean(primaryCooldownRes && primaryCooldownRes.ok),
    failOk: Boolean(failRes && failRes.ok),
  };
}

async function maybeOpenTabForQueuedTask(task, port, serverTimeUnix) {
  const taskId = task && task.task_id;
  if (!taskId) return;
  if (task.status !== "queued") return;
  if (state.cancelledTasks.has(taskId)) return;
  if (state.openingTasks.has(taskId)) return;

  await ensureSessionLoaded();

  // Circuit breaker guard: never dispatch or open tabs during cooldown
  if (isCircuitBreakerActive()) {
    return;
  }

  // Wait until task.created is >= 3s old so we don't race workcell.rs's browser launch
  if (taskAgeMs(task, serverTimeUnix) < QUEUED_TASK_OPEN_DELAY_MS) {
    return;
  }

  // Bounded concurrency guard (default 1, clamped 1..=3 per gateway max_browser_concurrency)
  if (activeRunningSessionCount() + state.dispatchingCount >= state.maxConcurrentBrowserTasks) {
    return;
  }

  const targetPort = normalizePort(port) || getPrimaryGatewayPort();
  state.taskPorts.set(taskId, targetPort);

  // Check claimedTaskTabs first
  if (state.claimedTaskTabs.has(taskId)) {
    const existingTabId = state.claimedTaskTabs.get(taskId);
    try {
      await chrome.tabs.get(existingTabId);
      return;
    } catch (_) {
      state.claimedTaskTabs.delete(taskId);
    }
  }

  // Check existing Gemini/Notebook tabs (url & pendingUrl)
  const tabs = await listGeminiTabs();
  const liveTabIds = new Set(tabs.map((t) => t.id));
  for (const t of tabs) {
    if (tabUrlMatchesTask(t, taskId)) {
      state.claimedTaskTabs.set(taskId, t.id);
      state.tabPorts.set(t.id, targetPort);
      await registerDedicatedAcpTabId(t.id);
      await setTabIntent(t.id, {
        taskId,
        mode: modeForSurface(task.surface, task.mode),
        surface: task.surface || "gemini_web_tasks",
        port: targetPort,
        model: task.requested_model || task.effective_model || task.model || null,
        ts: Date.now(),
      });
      return;
    }
  }

  // Check persisted tabIntent entries for any live tab already assigned this task
  for (const [tid, intent] of state.tabIntents.entries()) {
    if (intent && intent.taskId === taskId && !intent.completed && liveTabIds.has(tid)) {
      state.claimedTaskTabs.set(taskId, tid);
      return;
    }
  }

  const mode = modeForSurface(task.surface, task.mode);
  const surface = task.surface || "gemini_web_tasks";
  const model = task.requested_model || task.effective_model || task.model || null;
  const url = buildGeminiLaunchUrl(taskId, mode, surface, targetPort, model);

  state.openingTasks.add(taskId);
  state.dispatchingCount += 1;
  let reservedTabId = null;
  try {
    // Re-check circuit breaker and concurrency bound after async lookups
    if (isCircuitBreakerActive()) {
      return;
    }
    if (
      activeRunningSessionCount() + Math.max(0, state.dispatchingCount - 1) >=
      state.maxConcurrentBrowserTasks
    ) {
      return;
    }

    const reusableTab = await findReusableGeminiTab();
    if (reusableTab && reusableTab.id != null) {
      const tabId = reusableTab.id;
      reservedTabId = tabId;
      state.reservedTabIds.add(tabId);

      const currentUrl = reusableTab.pendingUrl || reusableTab.url || "";
      const onGeminiHost = isGeminiAppHostUrl(currentUrl);

      if (onGeminiHost) {
        let startedInPlace = false;
        let tabReportedBusy = false;
        try {
          const resp = await chrome.tabs.sendMessage(tabId, {
            type: "AP_RUN_TASK",
            taskId,
            mode,
            surface,
            port: targetPort,
            model,
          });
          if (resp && resp.busy) {
            tabReportedBusy = true;
            const prevSess = state.sessionsByTab.get(tabId) || {};
            state.sessionsByTab.set(tabId, {
              ...prevSess,
              taskId: resp.currentTaskId || prevSess.taskId || null,
              phase: resp.phase || "running",
              url: currentUrl || prevSess.url || null,
              port: prevSess.port || targetPort,
            });
          } else if (resp && resp.started) {
            startedInPlace = true;
          }
        } catch (_) {
          startedInPlace = false;
        }

        if (tabReportedBusy) {
          return;
        }

        if (startedInPlace) {
          await registerDedicatedAcpTabId(tabId);
          state.claimedTaskTabs.set(taskId, tabId);
          state.tabPorts.set(tabId, targetPort);
          state.taskPorts.set(taskId, targetPort);
          await setTabIntent(tabId, {
            taskId,
            mode,
            surface,
            port: targetPort,
            model,
            completed: false,
            ts: Date.now(),
          });
          const prevSess = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...prevSess,
            taskId,
            mode,
            phase: "starting",
            modelName: prevSess.modelName || state.detectedModel || null,
            url: currentUrl || prevSess.url || null,
            port: targetPort,
            streamBytes: 0,
          });
          // Gently activate without reloading or creating a tab
          try {
            await chrome.tabs.update(tabId, { active: true });
          } catch (_) {}
          return;
        }
      }

      // Fallback: content script not ready or tab on notebook.google.com / notebooklm.google.com — reuse SAME tab via tabs.update
      await registerDedicatedAcpTabId(tabId);
      state.claimedTaskTabs.set(taskId, tabId);
      state.tabPorts.set(tabId, targetPort);
      state.taskPorts.set(taskId, targetPort);
      await setTabIntent(tabId, {
        taskId,
        mode,
        surface,
        port: targetPort,
        model,
        completed: false,
        ts: Date.now(),
      });
      await chrome.tabs.update(tabId, { url, active: true });
      const prevSess = state.sessionsByTab.get(tabId) || {};
      state.sessionsByTab.set(tabId, {
        ...prevSess,
        taskId,
        mode,
        phase: "starting",
        modelName: prevSess.modelName || state.detectedModel || null,
        url,
        port: targetPort,
        streamBytes: 0,
      });
      return;
    }

    // ONLY create a new tab when zero idle Gemini tabs exist AND pool size < maxConcurrentBrowserTasks
    const livePool = await getLiveDedicatedPoolTabs();
    if (livePool.length >= state.maxConcurrentBrowserTasks) {
      return;
    }

    const created = await chrome.tabs.create({ url, active: true });
    if (created && created.id != null) {
      await registerDedicatedAcpTabId(created.id);
      state.claimedTaskTabs.set(taskId, created.id);
      state.tabPorts.set(created.id, targetPort);
      state.taskPorts.set(taskId, targetPort);
      await setTabIntent(created.id, {
        taskId,
        mode,
        surface,
        port: targetPort,
        model,
        completed: false,
        ts: Date.now(),
      });
      state.sessionsByTab.set(created.id, {
        taskId,
        mode,
        phase: "starting",
        modelName: state.detectedModel || null,
        url,
        port: targetPort,
        streamBytes: 0,
      });
    }
  } catch (_) {
  } finally {
    if (reservedTabId != null) {
      state.reservedTabIds.delete(reservedTabId);
    }
    state.dispatchingCount = Math.max(0, state.dispatchingCount - 1);
    state.openingTasks.delete(taskId);
  }
}

// ── Heartbeat Across All Known Gateways ──

async function sendHeartbeatInternal(options = {}) {
  await loadSavedPort();
  await ensureSessionLoaded();
  state.heartbeatCount += 1;

  const shouldSweep =
    Boolean(options.forceDiscover) ||
    state.heartbeatCount === 1 ||
    getConnectedGatewayPorts().length === 0 ||
    state.heartbeatCount % 4 === 0;

  if (shouldSweep) {
    await discoverGateways();
  }

  const tabs = await listGeminiTabs();
  const liveTabIds = new Set(tabs.map((t) => t.id));

  // Prune dead sessions & stale tab intents
  let intentsPruned = false;
  for (const tabId of Array.from(state.sessionsByTab.keys())) {
    if (!liveTabIds.has(tabId)) {
      state.sessionsByTab.delete(tabId);
      state.tabPorts.delete(tabId);
    }
  }
  const now = Date.now();
  for (const [tabId, intent] of Array.from(state.tabIntents.entries())) {
    if (intent && intent.ts && now - intent.ts > TAB_INTENT_MAX_AGE_MS) {
      state.tabIntents.delete(tabId);
      intentsPruned = true;
    }
  }
  if (intentsPruned) {
    await persistTabIntents();
  }

  const targetPorts = new Set(getConnectedGatewayPorts());
  if (targetPorts.size === 0) {
    targetPorts.add(state.gatewayPort || DEFAULT_PORT);
  }
  if (options.port && isValidPort(options.port)) {
    targetPorts.add(Number(options.port));
  }

  const ua = typeof navigator !== "undefined" ? navigator.userAgent : "Chrome";
  const m = ua.match(/Chrome\/([\d.]+)/);
  const browserLabel = m ? `Chrome ${m[1].split(".")[0]}` : "Chrome";

  const aggregatedPending = [];
  let anyConnected = false;
  let primaryResponse = null;
  let sawGatewayCircuitBreaker = false;
  let maxGatewayCbUntilMs = 0;

  for (const port of targetPorts) {
    const activeSessions = [];
    for (const [tabId, sess] of state.sessionsByTab.entries()) {
      if (!sess || !sess.taskId) continue;
      const sessPort =
        normalizePort(sess.port) ||
        state.taskPorts.get(sess.taskId) ||
        state.tabPorts.get(tabId) ||
        getPrimaryGatewayPort();
      if (targetPorts.size > 1 && sessPort !== port) continue;
      activeSessions.push({
        task_id: sess.taskId,
        mode: sess.mode || "task",
        phase: sess.phase || "running",
        model_name: sess.modelName || null,
        tab_url: sess.url || null,
        stream_bytes: sess.streamBytes || 0,
      });
    }

    const payload = {
      bridge_id: state.bridgeId,
      browser: browserLabel,
      extension_version: EXTENSION_VERSION,
      active_gemini_tabs: tabs.length,
      detected_model: state.detectedModel,
      active_sessions: activeSessions,
    };

    const res = await gatewayFetch(
      "/workcell/api/bridge/heartbeat",
      {
        method: "POST",
        body: JSON.stringify(payload),
        timeoutMs: HEARTBEAT_TIMEOUT_MS,
      },
      port
    );

    if (res.ok) {
      anyConnected = true;
      state.lastHeartbeatAt = Date.now();
      const existingMeta = state.knownGateways.get(port);
      if (existingMeta) {
        existingMeta.connected = true;
        existingMeta.lastSeenAt = Date.now();
        existingMeta.host = res.host || existingMeta.host;
      } else {
        state.knownGateways.set(port, {
          port,
          host: res.host || "127.0.0.1",
          workspaceRoot: (res.data && res.data.workspace_root) || null,
          mcpUrl: `http://${res.host || "127.0.0.1"}:${port}/mcp`,
          bridge: (res.data && res.data.bridge) || null,
          activeBrowserTasks: ((res.data && res.data.pending_tasks) || []).length,
          lastSeenAt: Date.now(),
          connected: true,
        });
      }

      if (!primaryResponse || port === state.gatewayPort || port === options.port) {
        primaryResponse = res;
      }

      // Sync max_browser_concurrency / max_concurrent_browser_tasks (clamped 1..=3)
      const rawMaxConc =
        res.data && res.data.max_browser_concurrency !== undefined
          ? res.data.max_browser_concurrency
          : res.data && res.data.max_concurrent_browser_tasks !== undefined
          ? res.data.max_concurrent_browser_tasks
          : res.data && res.data.maxConcurrentBrowserTasks !== undefined
          ? res.data.maxConcurrentBrowserTasks
          : res.data && res.data.bridge && res.data.bridge.max_browser_concurrency !== undefined
          ? res.data.bridge.max_browser_concurrency
          : res.data && res.data.bridge && res.data.bridge.max_concurrent_browser_tasks !== undefined
          ? res.data.bridge.max_concurrent_browser_tasks
          : undefined;
      if (rawMaxConc !== undefined && rawMaxConc !== null) {
        state.maxConcurrentBrowserTasks = clampBrowserConcurrency(rawMaxConc);
      }

      // Sync gateway circuit_breaker_until_unix cooldown state
      const rawCbUnix =
        res.data && res.data.circuit_breaker_until_unix !== undefined
          ? res.data.circuit_breaker_until_unix
          : res.data &&
            res.data.bridge &&
            res.data.bridge.circuit_breaker_until_unix !== undefined
          ? res.data.bridge.circuit_breaker_until_unix
          : undefined;
      if (typeof rawCbUnix === "number" && Number.isFinite(rawCbUnix)) {
        sawGatewayCircuitBreaker = true;
        if (rawCbUnix > 0) {
          const cbUntilMs = rawCbUnix > 1e12 ? rawCbUnix : rawCbUnix * 1000;
          if (cbUntilMs > maxGatewayCbUntilMs) {
            maxGatewayCbUntilMs = cbUntilMs;
          }
          if (cbUntilMs > Date.now()) {
            const cbReason =
              (res.data && res.data.circuit_breaker_reason) ||
              (res.data && res.data.bridge && res.data.bridge.circuit_breaker_reason) ||
              state.circuitBreakerReason ||
              "Gateway unusual-traffic cooldown active";
            await setCircuitBreaker(Math.max(state.circuitBreakerUntilMs || 0, cbUntilMs), cbReason);
          }
        } else if (rawCbUnix === 0 && targetPorts.size === 1 && maxGatewayCbUntilMs <= Date.now()) {
          if (state.circuitBreakerUntilMs) {
            await setCircuitBreaker(0, null);
          }
        }
      }

      // Process cancelled_tasks from heartbeat (never overwrite already-completed sessions as cancelled)
      const cancelled = (res.data && res.data.cancelled_tasks) || [];
      for (const item of cancelled) {
        const cid = typeof item === "string" ? item : item && (item.task_id || item.taskId);
        const cStatus = typeof item === "object" && item ? item.status || "cancelled" : "cancelled";
        if (cid && String(cStatus).toLowerCase() !== "completed") {
          await notifyTaskCancelled(cid, cStatus);
        }
      }

      // Process pending_tasks from heartbeat
      const pending = (res.data && res.data.pending_tasks) || [];
      const serverTimeUnix = res.data && res.data.server_time_unix;
      for (const task of pending) {
        if (task && task.task_id) {
          state.taskPorts.set(task.task_id, port);
          aggregatedPending.push({ ...task, _gateway_port: port });
          await maybeOpenTabForQueuedTask(task, port, serverTimeUnix);
        }
      }
    } else if (state.knownGateways.has(port)) {
      state.knownGateways.delete(port);
    }
  }

  if (sawGatewayCircuitBreaker && maxGatewayCbUntilMs === 0 && state.circuitBreakerUntilMs) {
    await setCircuitBreaker(0, null);
  } else if (state.circuitBreakerUntilMs && Date.now() >= state.circuitBreakerUntilMs) {
    await setCircuitBreaker(0, null);
  }

  state.gatewayConnected = anyConnected;
  return {
    ok: anyConnected,
    port: primaryResponse ? primaryResponse.port : getPrimaryGatewayPort(),
    data: primaryResponse ? primaryResponse.data : null,
    pendingTasks: aggregatedPending,
  };
}

function sendHeartbeat(options = {}) {
  if (heartbeatInFlight && !options.forceDiscover) {
    return heartbeatInFlight;
  }
  const p = sendHeartbeatInternal(options).finally(() => {
    if (heartbeatInFlight === p) {
      heartbeatInFlight = null;
    }
  });
  heartbeatInFlight = p;
  return p;
}

// ── Tab Lifecycle Listeners (Capture Intent BEFORE SPA Hash Stripping) ──

chrome.tabs.onCreated.addListener((tab) => {
  (async () => {
    if (!tab || tab.id == null) return;
    await ensureSessionLoaded();
    const rawUrl = tab.pendingUrl || tab.url || "";
    const parsed = parseLaunchUrl(rawUrl);
    if (parsed) {
      await setTabIntent(tab.id, { ...parsed, completed: false });
      return;
    }

    // Propagate tabIntent to child tabs via openerTabId (critical when + New notebook opens a new tab)
    if (tab.openerTabId != null && isGeminiOrGoogleAuthUrl(rawUrl)) {
      const parentIntent = state.tabIntents.get(tab.openerTabId);
      const parentSession = state.sessionsByTab.get(tab.openerTabId);
      const parentPhase = (parentSession && parentSession.phase) || "";
      const parentIsTerminal =
        TERMINAL_PHASES.has(parentPhase) || Boolean(parentIntent && parentIntent.completed);

      if (parentIntent && !parentIsTerminal) {
        const ageMs = Date.now() - (parentIntent.ts || 0);
        const isNotebookParent =
          parentIntent.mode === "notebook" ||
          parentIntent.mode === "notebooklm" ||
          String(parentIntent.surface || "").toLowerCase().includes("notebook");
        const hasActiveTask = Boolean(parentIntent.taskId || (parentSession && parentSession.taskId));
        if (hasActiveTask || (isNotebookParent && ageMs < 180000)) {
          const inheritedTaskId =
            parentIntent.taskId || (parentSession && parentSession.taskId) || null;
          const inheritedPort =
            normalizePort(parentIntent.port) ||
            state.tabPorts.get(tab.openerTabId) ||
            (inheritedTaskId && state.taskPorts.get(inheritedTaskId)) ||
            getPrimaryGatewayPort();

          await setTabIntent(tab.id, {
            taskId: inheritedTaskId,
            mode: parentIntent.mode || (isNotebookParent ? "notebook" : "task"),
            surface:
              parentIntent.surface ||
              (isNotebookParent ? "gemini_web_notebook" : "gemini_web_tasks"),
            port: inheritedPort,
            model: parentIntent.model || null,
            openerTabId: tab.openerTabId,
            completed: false,
            ts: Date.now(),
          });

          if (inheritedTaskId) {
            state.claimedTaskTabs.set(inheritedTaskId, tab.id);
            state.handedOffTasks.set(inheritedTaskId, {
              fromTabId: tab.openerTabId,
              toTabId: tab.id,
              ts: Date.now(),
            });
          }
        }
      }
    }
  })().catch(() => {});
});

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  (async () => {
    await ensureSessionLoaded();
    const rawUrl =
      (tab && tab.pendingUrl) ||
      (changeInfo && changeInfo.url) ||
      (tab && tab.url) ||
      "";
    if (!rawUrl) return;

    // Detect Google unusual-traffic / sorry / recaptcha redirect on any tracked ACP tab
    if (
      UNUSUAL_TRAFFIC_URL_RE.test(rawUrl) &&
      (state.dedicatedAcpTabIds.includes(tabId) ||
        state.sessionsByTab.has(tabId) ||
        state.tabIntents.has(tabId))
    ) {
      const prevSess = state.sessionsByTab.get(tabId);
      const prevIntent = state.tabIntents.get(tabId);
      const activeTaskId =
        (prevSess && !TERMINAL_PHASES.has(String(prevSess.phase || "").toLowerCase()) && prevSess.taskId) ||
        (prevIntent && !prevIntent.completed && prevIntent.taskId) ||
        null;
      const activePort =
        (prevSess && normalizePort(prevSess.port)) ||
        (prevIntent && normalizePort(prevIntent.port)) ||
        state.tabPorts.get(tabId) ||
        getPrimaryGatewayPort();
      if (!isCircuitBreakerActive() || activeTaskId) {
        await triggerUnusualTrafficCircuitBreaker({
          tabId,
          taskId: activeTaskId,
          port: activePort,
          cooldownSecs: DEFAULT_COOLDOWN_SECS,
          reason: `Google unusual traffic / verification redirect detected (${rawUrl})`,
        });
      }
      return;
    }

    const parsed = parseLaunchUrl(rawUrl);
    if (parsed) {
      await setTabIntent(tabId, { ...parsed, completed: false });
      return;
    }

    // If the tab navigated away from Google / Gemini / Notebook entirely, clear inherited intent
    if (/^https?:\/\//i.test(rawUrl) && !isGeminiOrGoogleAuthUrl(rawUrl)) {
      await deleteTabIntent(tabId);
    }
  })().catch(() => {});
});

chrome.tabs.onRemoved.addListener((tabId) => {
  (async () => {
    await ensureSessionLoaded();
    const prevSess = state.sessionsByTab.get(tabId);
    const prevIntent = state.tabIntents.get(tabId);
    const taskId =
      (prevSess && prevSess.taskId) ||
      (prevIntent && !prevIntent.completed && prevIntent.taskId) ||
      null;
    const phase = (prevSess && prevSess.phase) || "";
    const wasHandedOff =
      taskId &&
      state.handedOffTasks.has(taskId) &&
      state.handedOffTasks.get(taskId).fromTabId === tabId;

    const port =
      (prevSess && normalizePort(prevSess.port)) ||
      (prevIntent && normalizePort(prevIntent.port)) ||
      state.tabPorts.get(tabId) ||
      (taskId && state.taskPorts.get(taskId)) ||
      getPrimaryGatewayPort();

    state.sessionsByTab.delete(tabId);
    state.tabPorts.delete(tabId);
    state.reservedTabIds.delete(tabId);
    await removeDedicatedAcpTabId(tabId);
    await deleteTabIntent(tabId);

    const stillOwnedElsewhere =
      taskId &&
      ((state.claimedTaskTabs.has(taskId) && state.claimedTaskTabs.get(taskId) !== tabId) ||
        findTabsOwningTask(taskId).some((tid) => tid !== tabId));

    if (taskId && state.claimedTaskTabs.get(taskId) === tabId) {
      state.claimedTaskTabs.delete(taskId);
    }

    // Report failure if a tab with an active non-completed taskId is closed
    if (
      taskId &&
      !wasHandedOff &&
      !stillOwnedElsewhere &&
      !TERMINAL_PHASES.has(phase) &&
      !state.cancelledTasks.has(taskId)
    ) {
      const reason = "Gemini browser tab was closed before task completion";
      await gatewayFetch(
        "/workcell/api/fail",
        {
          method: "POST",
          body: JSON.stringify({
            task_id: taskId,
            error: reason,
            reason,
          }),
          timeoutMs: HEARTBEAT_TIMEOUT_MS,
        },
        port
      );
    }
  })().catch(() => {});
});

// ── Alarms & Timers (Valid MV3 0.5-minute minimum + 4s awake heartbeat) ──

function ensureHeartbeatAlarm() {
  try {
    chrome.alarms.create("ap_bridge_heartbeat", { periodInMinutes: 0.5 });
  } catch (_) {}
}

chrome.runtime.onInstalled.addListener(() => {
  ensureHeartbeatAlarm();
  sendHeartbeat({ forceDiscover: true }).catch(() => {});
});

chrome.runtime.onStartup.addListener(() => {
  ensureHeartbeatAlarm();
  sendHeartbeat({ forceDiscover: true }).catch(() => {});
});

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm && alarm.name === "ap_bridge_heartbeat") {
    sendHeartbeat().catch(() => {});
  }
});

// Fast 4-second heartbeat while Service Worker is awake
setInterval(() => {
  sendHeartbeat().catch(() => {});
}, 4000);

// ── Message Router ──

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  (async () => {
    await loadSavedPort();
    await ensureSessionLoaded();

    const tabId = sender && sender.tab ? sender.tab.id : null;
    if (!msg || !msg.type) {
      sendResponse({ ok: false, error: "missing message type" });
      return;
    }

    // NEVER call savePort(msg.port) unconditionally here; only update per-tab/per-task routing.
    const msgPort = normalizePort(msg.port);
    if (msgPort) {
      if (tabId != null) state.tabPorts.set(tabId, msgPort);
      if (msg.taskId) state.taskPorts.set(msg.taskId, msgPort);
    }

    switch (msg.type) {
      case "AP_REGISTER_TAB": {
        if (msg.modelName) {
          state.detectedModel = msg.modelName;
        }
        const tabUrl = (sender && sender.tab && sender.tab.url) || msg.url || null;
        let storedIntent = tabId != null ? await getTabIntent(tabId) : null;

        // If message carries explicit launch params, persist/merge into tabIntent
        if (tabId != null && (msg.taskId || msg.mode || msg.surface || msgPort)) {
          storedIntent = await setTabIntent(tabId, {
            taskId: msg.taskId || (storedIntent && storedIntent.taskId) || null,
            mode: msg.mode || (storedIntent && storedIntent.mode) || null,
            surface: msg.surface || (storedIntent && storedIntent.surface) || null,
            port: msgPort || (storedIntent && storedIntent.port) || null,
            model: msg.model || (storedIntent && storedIntent.model) || null,
            completed: false,
            ts: Date.now(),
          });
        }

        const effectivePort = resolvePortForRequest({
          port: msgPort || (storedIntent && storedIntent.port),
          taskId: msg.taskId || (storedIntent && storedIntent.taskId),
          tabId,
        });

        const hb = await sendHeartbeat({ port: effectivePort });
        const pendingTasks = (hb && hb.pendingTasks) || [];

        // Build assignedIntent from chrome.storage.session OR matched unclaimed queued pendingTasks
        let assignedIntent = null;
        if (!isCircuitBreakerActive() && storedIntent && !storedIntent.completed) {
          const isStale = storedIntent.ts && Date.now() - storedIntent.ts > 300000 && !storedIntent.taskId;
          const isCancelled = storedIntent.taskId && state.cancelledTasks.has(storedIntent.taskId);
          if (!isStale && !isCancelled && (storedIntent.taskId || storedIntent.mode)) {
            assignedIntent = { ...storedIntent };
          }
        }

        if (
          !isCircuitBreakerActive() &&
          !assignedIntent &&
          tabId != null &&
          pendingTasks.length > 0 &&
          activeRunningSessionCount() + state.dispatchingCount < state.maxConcurrentBrowserTasks
        ) {
          const tabs = await listGeminiTabs();
          const liveTabIds = new Set(tabs.map((t) => t.id));
          const isNotebookHost =
            tabUrl && /^https:\/\/notebook(?:lm)?\.google\.com\//i.test(tabUrl);
          const isFreshGeminiLanding =
            tabUrl &&
            /^https:\/\/gemini\.google\.com\/(?:u\/\d+\/)?app\/?(?:[#?].*)?$/i.test(tabUrl);

          for (const task of pendingTasks) {
            if (!task || !task.task_id || task.status !== "queued") continue;
            if (state.cancelledTasks.has(task.task_id)) continue;
            const owners = findTabsOwningTask(task.task_id, liveTabIds);
            if (owners.length > 0 && !owners.includes(tabId)) continue;

            const tMode = modeForSurface(task.surface, task.mode);
            const matchesTab =
              (isNotebookHost && tMode === "notebook") ||
              (isFreshGeminiLanding && owners.includes(tabId)) ||
              (isFreshGeminiLanding && owners.length === 0 && taskAgeMs(task) >= 1500);

            if (matchesTab) {
              const tPort = normalizePort(task._gateway_port) || effectivePort;
              await registerDedicatedAcpTabId(tabId);
              assignedIntent = await setTabIntent(tabId, {
                taskId: task.task_id,
                mode: tMode,
                surface: task.surface || "gemini_web_tasks",
                port: tPort,
                model: task.requested_model || task.effective_model || task.model || null,
                completed: false,
                ts: Date.now(),
              });
              state.claimedTaskTabs.set(task.task_id, tabId);
              state.tabPorts.set(tabId, tPort);
              state.taskPorts.set(task.task_id, tPort);
              break;
            }
          }
        }

        const resolvedTaskId =
          msg.taskId || (assignedIntent && assignedIntent.taskId) || null;
        const resolvedMode =
          msg.mode || (assignedIntent && assignedIntent.mode) || "chat";
        const resolvedPort = resolvePortForRequest({
          port: msgPort || (assignedIntent && assignedIntent.port),
          taskId: resolvedTaskId,
          tabId,
        });

        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: resolvedTaskId || cur.taskId || null,
            mode: resolvedMode || cur.mode || "chat",
            phase: msg.phase || cur.phase || "standby",
            modelName: msg.modelName || cur.modelName || null,
            url: tabUrl || cur.url || null,
            port: resolvedPort,
            streamBytes: cur.streamBytes || 0,
          });
          if (resolvedTaskId) {
            state.claimedTaskTabs.set(resolvedTaskId, tabId);
            state.taskPorts.set(resolvedTaskId, resolvedPort);
          }
          state.tabPorts.set(tabId, resolvedPort);
        }

        sendResponse({
          ok: true,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: resolvedPort,
          pendingTasks,
          assignedIntent,
        });
        return;
      }

      case "AP_CHECK_HANDOFF": {
        const handoff = msg.taskId ? state.handedOffTasks.get(msg.taskId) : null;
        const handedOff = Boolean(
          handoff &&
            tabId != null &&
            handoff.fromTabId === tabId &&
            handoff.toTabId !== tabId &&
            Date.now() - handoff.ts < 60000
        );
        if (handedOff && tabId != null) {
          const cur = state.sessionsByTab.get(tabId);
          if (cur) {
            cur.phase = "handed_off";
            state.sessionsByTab.set(tabId, cur);
          }
          await markTabIntentFinished(tabId, msg.taskId);
        }
        sendResponse({
          ok: true,
          handedOff,
          toTabId: handedOff ? handoff.toTabId : null,
        });
        return;
      }

      case "AP_CLAIM_TASK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (tabId != null && msg.taskId) {
          await registerDedicatedAcpTabId(tabId);
          state.claimedTaskTabs.set(msg.taskId, tabId);
          state.tabPorts.set(tabId, port);
          state.taskPorts.set(msg.taskId, port);
          state.sessionsByTab.set(tabId, {
            taskId: msg.taskId,
            mode: msg.mode || "task",
            phase: "claiming",
            modelName: msg.modelName || state.detectedModel || null,
            url: (sender && sender.tab && sender.tab.url) || null,
            port,
            streamBytes: 0,
          });
        }
        if (msg.modelName) state.detectedModel = msg.modelName;
        const res = await gatewayFetch(
          "/workcell/api/claim",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              mode: msg.mode,
              model_id: msg.modelId || null,
              model_name: msg.modelName || null,
              tab_url: (sender && sender.tab && sender.tab.url) || null,
            }),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        sendResponse(res.ok ? { ...res.data, port } : { ok: false, error: res.error, port });
        return;
      }

      case "AP_STREAM_CHUNK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (msg.modelName) state.detectedModel = msg.modelName;
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: msg.taskId || cur.taskId,
            phase: msg.phase || "streaming",
            modelName: msg.modelName || cur.modelName,
            port,
            streamBytes: msg.streamBytes || cur.streamBytes || 0,
          });
        }
        const res = await gatewayFetch(
          "/workcell/api/stream",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              session_update:
                msg.sessionUpdate ||
                (msg.isThought ? "agent_thought_chunk" : "agent_message_chunk"),
              delta: msg.delta || "",
              preview: msg.preview || null,
              reasoning: msg.reasoning || null,
              is_thought: Boolean(msg.isThought),
              stream_bytes: msg.streamBytes || undefined,
              model_id: msg.modelId || null,
              model_name: msg.modelName || null,
              phase: msg.phase || "streaming",
            }),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        if (res.ok && isAbortResponse(res.data)) {
          const cancelStatus = (res.data && res.data.status) || "cancelled";
          await notifyTaskCancelled(msg.taskId, cancelStatus);
          sendResponse({ ...res.data, abort: true, cancelled: true, status: cancelStatus });
          return;
        }
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_ACP_TOOL": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            port,
            phase: `tool:${msg.tool}`,
          });
        }
        const res = await gatewayFetch(
          "/workcell/api/acp-tool",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              tool: msg.tool,
              arguments: msg.arguments || {},
            }),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        if (res.data && isAbortResponse(res.data)) {
          const cancelStatus = res.data.status || "cancelled";
          await notifyTaskCancelled(msg.taskId, cancelStatus);
          sendResponse({ ...res.data, abort: true, cancelled: true, status: cancelStatus });
          return;
        }
        sendResponse(res.ok ? res.data : { ok: false, error: res.error, data: res.data });
        return;
      }

      case "AP_POLL_CONSULTATION": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        const qs = new URLSearchParams({
          task_id: String(msg.taskId || ""),
          consultation_id: String(msg.consultationId || ""),
        });
        const res = await gatewayFetch(
          `/workcell/api/poll?${qs.toString()}`,
          { method: "GET", timeoutMs: MCP_TIMEOUT_MS },
          port
        );
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_COMPLETE_TASK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            port,
            phase: "completed",
          });
        }
        await markTabIntentFinished(tabId, msg.taskId);
        if (msg.taskId) {
          state.claimedTaskTabs.delete(msg.taskId);
        }
        const res = await gatewayFetch(
          "/workcell/api/complete",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              summary: msg.summary || "",
              artifacts: msg.artifacts || [],
            }),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        sendResponse(res.ok ? { ok: true, data: res.data } : { ok: false, error: res.error });
        return;
      }

      case "AP_FAIL_TASK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          state.sessionsByTab.set(tabId, {
            ...cur,
            port,
            phase: "failed",
          });
        }
        await markTabIntentFinished(tabId, msg.taskId);
        if (msg.taskId) {
          state.claimedTaskTabs.delete(msg.taskId);
        }
        const reason = String(msg.error || msg.reason || "Gemini browser ACP task failed");
        const failBody = {
          task_id: msg.taskId,
          error: reason,
          reason,
        };
        if (msg.unusualTraffic) {
          failBody.unusual_traffic = true;
        }
        const res = await gatewayFetch(
          "/workcell/api/fail",
          {
            method: "POST",
            body: JSON.stringify(failBody),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        sendResponse(res.ok ? { ok: true, data: res.data } : { ok: false, error: res.error });
        return;
      }

      case "AP_UNUSUAL_TRAFFIC": {
        const result = await triggerUnusualTrafficCircuitBreaker({
          tabId,
          taskId: msg.taskId || null,
          port: msgPort,
          cooldownSecs: msg.cooldownSecs || DEFAULT_COOLDOWN_SECS,
          reason: msg.reason || "Google unusual traffic or rate limit detected",
        });
        sendResponse(result);
        return;
      }

      case "AP_GET_STATUS": {
        await sendHeartbeat({ forceDiscover: true });
        const tabs = await listGeminiTabs();
        const gateways = Array.from(state.knownGateways.values()).map((g) => ({
          port: g.port,
          host: g.host,
          workspaceRoot: g.workspaceRoot,
          activeBrowserTasks: g.activeBrowserTasks,
        }));
        sendResponse({
          ok: true,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: getPrimaryGatewayPort(),
          configuredPort: state.gatewayPort,
          connectedGateways: gateways,
          detectedModel: state.detectedModel,
          activeGeminiTabs: tabs.length,
          dedicatedAcpTabIds: state.dedicatedAcpTabIds.slice(),
          maxConcurrentBrowserTasks: state.maxConcurrentBrowserTasks,
          activeRunningSessions: activeRunningSessionCount(),
          circuitBreakerUntilMs: isCircuitBreakerActive() ? state.circuitBreakerUntilMs : 0,
          circuitBreakerReason: isCircuitBreakerActive() ? state.circuitBreakerReason : null,
          sessions: Array.from(state.sessionsByTab.values()),
        });
        return;
      }

      case "AP_SET_PORT": {
        const saved = await savePort(msg.port);
        if (!saved) {
          sendResponse({ ok: false, error: "invalid port" });
          return;
        }
        const hb = await sendHeartbeat({ forceDiscover: true, port: saved });
        sendResponse({
          ok: Boolean(hb && hb.ok),
          gatewayConnected: state.gatewayConnected,
          gatewayPort: getPrimaryGatewayPort(),
          configuredPort: state.gatewayPort,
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
        const port = normalizePort(msg.port) || getPrimaryGatewayPort();
        const url = buildGeminiLaunchUrl(null, mode, surface, port, msg.model || null);
        const created = await chrome.tabs.create({ url, active: true });
        if (created && created.id != null) {
          await setTabIntent(created.id, {
            taskId: null,
            mode,
            surface,
            port,
            model: msg.model || null,
            completed: false,
            ts: Date.now(),
          });
        }
        sendResponse({ ok: true, tabId: created && created.id, port });
        return;
      }

      default:
        sendResponse({ ok: false, error: `unknown message type: ${msg.type}` });
    }
  })().catch((err) => {
    try {
      sendResponse({ ok: false, error: String(err) });
    } catch (_) {}
  });
  return true;
});

// Initial wake-up discovery + heartbeat
ensureHeartbeatAlarm();
sendHeartbeat({ forceDiscover: true }).catch(() => {});
