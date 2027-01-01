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
  "0.2.5";
const HEARTBEAT_TIMEOUT_MS = 3000;
const MCP_TIMEOUT_MS = 30000;
const QUEUED_TASK_OPEN_DELAY_MS = 3000;
const DISPATCH_RESERVATION_TTL_MS = 15000;
const TAB_INTENT_STORAGE_KEY = "ap_tab_intents_v1";
const TAB_META_STORAGE_KEY = "ap_tab_meta_v1";
const SESSIONS_BY_TAB_STORAGE_KEY = "ap_sessions_by_tab_v1";
const CANCELLED_TASKS_STORAGE_KEY = "ap_cancelled_tasks_v1";
const HANDED_OFF_TASKS_STORAGE_KEY = "ap_handed_off_tasks_v1";
const DEDICATED_ACP_TABS_STORAGE_KEY = "ap_dedicated_acp_tab_ids_v1";
const CIRCUIT_BREAKER_STORAGE_KEY = "ap_circuit_breaker_v1";
const CIRCUIT_BREAKER_LOCAL_STORAGE_KEY = "ap_circuit_breaker_local_v1";
const BROWSER_BUDGET_LOCAL_STORAGE_KEY = "ap_browser_budget_local_v1";
const BRIDGE_ID_STORAGE_KEY = "ap_bridge_id_v1";
const TAB_INTENT_MAX_AGE_MS = 6 * 60 * 60 * 1000; // 6 hours
const HANDED_OFF_TASK_TTL_MS = 10 * 60 * 1000; // 10 minutes
const CANCELLED_TASK_TTL_MS = 60 * 60 * 1000; // 1 hour
const MAX_TRACKED_MAP_ENTRIES = 500;
const DEFAULT_MAX_BROWSER_CONCURRENCY = 1;
const MIN_BROWSER_CONCURRENCY = 1;
const MAX_BROWSER_CONCURRENCY = 1; // Hard-locked to 1 for ToS/account safety
const STANDARD_COOLDOWN_SECS = 21600; // 6 hours
const ESCALATED_SECOND_COOLDOWN_SECS = 43200; // 12 hours
const SEVERE_COOLDOWN_SECS = 86400; // 24 hours
const ESCALATING_COOLDOWN_SECS = [
  STANDARD_COOLDOWN_SECS,
  ESCALATED_SECOND_COOLDOWN_SECS,
  SEVERE_COOLDOWN_SECS,
];
const VALID_AP_TASK_RE = /^wc_[0-9a-fA-F]{8,32}$/;
const SAFE_MSG_TASK_RE = /^wc_[A-Za-z0-9_-]{1,64}$/;
// Immutable anti-abuse JS ceilings (never bypassable by gateway payload or local storage)
const HARD_MIN_COOLDOWN_MS = 45_000;
const HARD_MAX_HOURLY_CAP = 15;
const HARD_MAX_DAILY_CAP = 75;
const HARD_MIN_HOURLY_CAP = 1;
const HARD_MIN_DAILY_CAP = 1;
const DEFAULT_HOURLY_BUDGET_CAP = 6;
const DEFAULT_DAILY_BUDGET_CAP = 20;
const DEFAULT_MIN_COOLDOWN_MS = 60_000;
const MAX_TASKS_PER_HOUR = DEFAULT_HOURLY_BUDGET_CAP;
const MAX_TASKS_PER_DAY = DEFAULT_DAILY_BUDGET_CAP;
const HOUR_WINDOW_MS = 60 * 60 * 1000;
const DAY_WINDOW_MS = 24 * 60 * 60 * 1000;
const MIN_INTER_TASK_COOLDOWN_MS = DEFAULT_MIN_COOLDOWN_MS;
const INTER_TASK_JITTER_MAX_MS = 30_000;
const UNUSUAL_TRAFFIC_URL_RE =
  /\/sorry\b|recaptcha|challenge\/recaptcha|g\.co\/verifyaccount|accounts\.google\.com\/(?:.*?(?:challenge|disabled|locked|suspended|signin|servicelogin|interactivelogin|accountchooser|logout|signout|verify|recovery|rejected|denied|v3\/signin))/i;
const SEVERE_ACCOUNT_URL_RE =
  /g\.co\/verifyaccount|accounts\.google\.com\/(?:.*?(?:disabled|locked|suspended|challenge|verify|rejected|denied))/i;
const HARD_ABUSE_OR_LOCK_REASON_RE =
  /\/sorry\b|recaptcha|hcaptcha|captcha|turnstile|unusual[\s_-]+(?:traffic|activity)|too\s+many\s+requests|http\s*429|status\s*429|rate[\s_-]*limit|quota|usage\s+limit|g\.co\/verifyaccount|\b(?:disabled|locked|suspended|restricted|terminated|banned|rejected|denied)\b|verify\s+your\s+(?:identity|account)|verify\s+identity|verify\s+it(?:'s| is)\s+you|verify\s+you(?:'re| are)\s+human|human\s+verification|are\s+you\s+a\s+robot|security\s+check|automated\s+(?:queries|requests|traffic|access|activity)|suspicious\s+activity|policy\s+violation|terms\s+of\s+service|tos\s+violation|abuse\s+detected|bot\s+detected|anti-bot|challenge\/(?:recaptcha|az|iap|ipp|kpe|bc)\b/i;
const ROUTINE_SIGNIN_URL_RE =
  /^https?:\/\/accounts\.google\.com\/(?:v3\/signin(?:\/(?:identifier|challenge\/(?:pwd|pk|dp|totp|selection|sk|ootp)))?|ServiceLogin|InteractiveLogin|AccountChooser|signin)(?:[/?#]|$)/i;
const ROUTINE_SIGNIN_REASON_RE =
  /(?:accounts\.google\.com\/(?:v3\/signin|servicelogin|interactivelogin|accountchooser|signin)|sign[\s-]?in\s+required|signed\s+out|sign[\s-]?out|session\s+(?:has\s+)?expired|login\s+required|please\s+sign\s+in|awaiting\s+google\s+sign[\s-]?in)/i;

function isRoutineSignInUrl(rawUrl) {
  const url = String(rawUrl || "").trim();
  if (!url) return false;
  return ROUTINE_SIGNIN_URL_RE.test(url) && !HARD_ABUSE_OR_LOCK_REASON_RE.test(url);
}

function isRoutineSignInBreakerReason(rawReason) {
  const reason = String(rawReason || "").trim();
  if (!reason) return false;
  return ROUTINE_SIGNIN_REASON_RE.test(reason) && !HARD_ABUSE_OR_LOCK_REASON_RE.test(reason);
}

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
  // Persisted in chrome.storage.session so MV3 service worker restarts preserve claimant_id
  bridgeId: "ext-" + Math.random().toString(16).slice(2, 10),
  lastHeartbeatAt: 0,
  heartbeatCount: 0,
  detectedModel: null,
  detectedPlan: null,
  expectedExtensionVersion: null,
  extensionOutdated: false,
  // Bounded pool of reusable dedicated Gemini ACP tab IDs (persisted in chrome.storage.session)
  dedicatedAcpTabIds: [],
  // Max concurrent browser tasks hard-locked to 1
  maxConcurrentBrowserTasks: DEFAULT_MAX_BROWSER_CONCURRENCY,
  // Circuit breaker cooldown state (persisted in chrome.storage.local across restarts)
  circuitBreakerUntilMs: 0,
  circuitBreakerReason: null,
  circuitBreakerSeverity: null,
  circuitBreakerTriggeredAtMs: 0,
  circuitBreakerStrikes: 0,
  // Sliding-window browser dispatch budget & pacing (persisted in chrome.storage.local across restarts)
  browserBudget: {
    dispatchedTasks: [], // Array<{ taskId: string, ts: number }>
    lastFinishedAtMs: 0,
    lastFinishedTaskId: null,
    nextAllowedAtMs: 0,
    lastCooldownMs: 0,
    hourlyCap: DEFAULT_HOURLY_BUDGET_CAP,
    dailyCap: DEFAULT_DAILY_BUDGET_CAP,
    minCooldownMs: DEFAULT_MIN_COOLDOWN_MS,
    planTier: null,
    preset: null,
    syncedAtMs: 0,
  },
  // Number of dispatches currently in flight (awaiting sendMessage / tabs.update / tabs.create)
  dispatchingCount: 0,
  // Tab IDs currently reserved by an in-flight dispatch
  reservedTabIds: new Set(),
  // Tab IDs whose content script positively confirmed a hydrated, signed-in Gemini/Notebook composer
  signedInTabIds: new Set(),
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
  // Short-lived dispatch-pending reservations: taskId -> { tabId, ts, expiresAt }
  pendingDispatches: new Map(),
  // Synchronous in-flight AP_CLAIM_TASK guard: taskId -> tabId
  claimingTasks: new Map(),
  // Tasks already notified as cancelled (taskId -> ts)
  cancelledTasks: new Map(),
  // Monotonic terminal/abort sequence per taskId (and per tabId:taskId) to guard post-await dispatch writes
  taskTerminalSeq: new Map(),
  tabTaskTerminalSeq: new Map(),
};

let nextTaskLifecycleSeq = 0;
let savedPortLoaded = false;
let persistentLocalHydrationPromise = null;
let sessionHydrationPromise = null;
let heartbeatInFlight = null;
let heartbeatQueuedOptions = null;
let heartbeatQueuedPromise = null;
let metaSyncHeartbeatTimer = null;
let lastMetaSyncHeartbeatAtMs = 0;
let lastSessionsPersistAtMs = 0;
const META_SYNC_HEARTBEAT_COOLDOWN_MS = 300;
const SESSIONS_PERSIST_THROTTLE_MS = 2000;

function isValidPort(port) {
  const p = Number(port);
  return Number.isInteger(p) && p > 0 && p <= 65535;
}

function normalizePort(port) {
  const p = Number(port);
  return isValidPort(p) ? p : null;
}

function isAllowedLaunchPort(port) {
  const p = normalizePort(port);
  if (!p) return false;
  return GATEWAY_PORT_POOL.includes(p) || p === state.gatewayPort;
}

function normalizeAllowedLaunchPort(port) {
  const p = normalizePort(port);
  return p && isAllowedLaunchPort(p) ? p : null;
}

function normalizeApTaskId(raw) {
  if (raw == null) return null;
  const s = String(raw).trim();
  return VALID_AP_TASK_RE.test(s) ? s : null;
}

function normalizeMessageTaskId(raw) {
  if (raw == null) return null;
  const s = String(raw).trim();
  return SAFE_MSG_TASK_RE.test(s) ? s : null;
}

function isExtensionOriginSender(sender) {
  if (!sender || typeof sender !== "object") return false;
  if (sender.tab) return false;
  const runtimeId =
    typeof chrome !== "undefined" && chrome.runtime && chrome.runtime.id
      ? chrome.runtime.id
      : null;
  if (runtimeId && sender.id && sender.id !== runtimeId) {
    return false;
  }
  const extBaseUrl =
    typeof chrome !== "undefined" &&
    chrome.runtime &&
    typeof chrome.runtime.getURL === "function"
      ? chrome.runtime.getURL("")
      : null;
  if (extBaseUrl) {
    return typeof sender.url === "string" && sender.url.startsWith(extBaseUrl);
  }
  return false;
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

const GEMINI_FRONTIER_ULTRA_RE =
  /\bgemini(?:\s+\d+(?:\.\d+)?)?\s+(?:carbon|neon|hydrogen)\b/i;

function normalizePlanTier(raw) {
  if (raw == null) return null;
  const s = String(raw)
    .trim()
    .toLowerCase()
    .replace(/[_-]+/g, " ")
    .replace(/\s+/g, " ");
  if (!s) return null;
  if (/\bultra\b/.test(s) || GEMINI_FRONTIER_ULTRA_RE.test(s)) return "ultra";
  if (/\bpro\b/.test(s)) return "pro";
  if (/\badvanced\b/.test(s) || /\bai\s+premium\b/.test(s)) return "advanced";
  if (/\b(?:standard|free|basic)\b/.test(s)) return "standard";
  return null;
}

function isGenericDetectedModel(rawModel) {
  const s = String(rawModel || "").replace(/\s+/g, " ").trim();
  if (!s) return true;
  return /^(?:gemini(?:\s*(?:[·•:\-|]\s*)?(?:chat|task|agent|notebook|app|web|auto))?|auto)$/i.test(
    s
  );
}

function choosePreferredModelName(existingModel, incomingModel) {
  const incoming = String(incomingModel || "").replace(/\s+/g, " ").trim();
  const existing = String(existingModel || "").replace(/\s+/g, " ").trim();
  if (!incoming) return existing || null;
  if (!existing) return incoming;
  if (isGenericDetectedModel(incoming) && !isGenericDetectedModel(existing)) {
    return existing;
  }
  return incoming;
}

function ingestDetectedModel(rawModel, tabId = null) {
  const incoming = String(rawModel || "").replace(/\s+/g, " ").trim();
  if (!incoming) return state.detectedModel;
  state.detectedModel = choosePreferredModelName(state.detectedModel, incoming);
  if (tabId != null) {
    const cur = state.sessionsByTab.get(tabId);
    if (cur) {
      cur.modelName = choosePreferredModelName(cur.modelName, incoming);
    }
  }
  return state.detectedModel;
}

function ingestDetectedPlan(rawPlan) {
  const norm = normalizePlanTier(rawPlan);
  if (norm) {
    state.detectedPlan = norm;
  }
  return state.detectedPlan;
}

async function persistTabMeta() {
  try {
    if (
      typeof chrome === "undefined" ||
      !chrome.storage ||
      !chrome.storage.session ||
      typeof chrome.storage.session.set !== "function"
    ) {
      return;
    }
    await chrome.storage.session.set({
      [TAB_META_STORAGE_KEY]: {
        detectedModel: state.detectedModel || null,
        detectedPlan: state.detectedPlan || null,
        updatedAtMs: Date.now(),
      },
    });
  } catch (_) {}
}

function clampHourlyBudgetCap(raw) {
  if (raw === null || raw === undefined || raw === "") {
    return DEFAULT_HOURLY_BUDGET_CAP;
  }
  const n = Number(raw);
  if (!Number.isFinite(n)) {
    return DEFAULT_HOURLY_BUDGET_CAP;
  }
  return Math.max(
    HARD_MIN_HOURLY_CAP,
    Math.min(HARD_MAX_HOURLY_CAP, Math.floor(n))
  );
}

function clampDailyBudgetCap(raw) {
  if (raw === null || raw === undefined || raw === "") {
    return DEFAULT_DAILY_BUDGET_CAP;
  }
  const n = Number(raw);
  if (!Number.isFinite(n)) {
    return DEFAULT_DAILY_BUDGET_CAP;
  }
  return Math.max(
    HARD_MIN_DAILY_CAP,
    Math.min(HARD_MAX_DAILY_CAP, Math.floor(n))
  );
}

function clampMinCooldownMs(raw) {
  if (raw === null || raw === undefined || raw === "") {
    return DEFAULT_MIN_COOLDOWN_MS;
  }
  const n = Number(raw);
  if (!Number.isFinite(n)) {
    return DEFAULT_MIN_COOLDOWN_MS;
  }
  if (n <= 0) {
    return HARD_MIN_COOLDOWN_MS;
  }
  return Math.max(HARD_MIN_COOLDOWN_MS, Math.floor(n));
}

function isCircuitBreakerActive() {
  if (!state.circuitBreakerUntilMs) return false;
  if (Date.now() < state.circuitBreakerUntilMs) return true;
  state.circuitBreakerUntilMs = 0;
  state.circuitBreakerReason = null;
  state.circuitBreakerSeverity = null;
  state.circuitBreakerTriggeredAtMs = 0;
  persistCircuitBreaker().catch(() => {});
  return false;
}

function pruneBrowserBudget(now = Date.now()) {
  const cutoffDay = now - DAY_WINDOW_MS;
  const list = Array.isArray(state.browserBudget.dispatchedTasks)
    ? state.browserBudget.dispatchedTasks
    : [];
  const next = [];
  const seen = new Set();
  for (const entry of list) {
    if (!entry || typeof entry !== "object") continue;
    const ts = Number(entry.ts) || 0;
    const tid = entry.taskId ? String(entry.taskId) : "";
    if (ts <= 0 || ts < cutoffDay) continue;
    if (tid && seen.has(tid)) continue;
    if (tid) seen.add(tid);
    next.push({ taskId: tid, ts });
  }
  state.browserBudget.dispatchedTasks = next;
  return next;
}

async function persistBrowserBudget() {
  try {
    if (!chrome.storage || !chrome.storage.local || typeof chrome.storage.local.set !== "function") {
      return;
    }
    pruneBrowserBudget();
    const hourlyCap = clampHourlyBudgetCap(state.browserBudget.hourlyCap);
    const dailyCap = clampDailyBudgetCap(state.browserBudget.dailyCap);
    const minCooldownMs = clampMinCooldownMs(state.browserBudget.minCooldownMs);
    await chrome.storage.local.set({
      [BROWSER_BUDGET_LOCAL_STORAGE_KEY]: {
        dispatchedTasks: state.browserBudget.dispatchedTasks.slice(),
        lastFinishedAtMs: state.browserBudget.lastFinishedAtMs || 0,
        lastFinishedTaskId: state.browserBudget.lastFinishedTaskId || null,
        nextAllowedAtMs: state.browserBudget.nextAllowedAtMs || 0,
        lastCooldownMs: state.browserBudget.lastCooldownMs || 0,
        hourlyCap,
        dailyCap,
        minCooldownMs,
        planTier: normalizePlanTier(state.browserBudget.planTier),
        preset:
          typeof state.browserBudget.preset === "string" && state.browserBudget.preset.trim()
            ? state.browserBudget.preset.trim()
            : null,
        syncedAtMs: Number(state.browserBudget.syncedAtMs) || 0,
      },
    });
  } catch (_) {}
}

async function syncBrowserBudgetFromGateway(rawBudget) {
  if (!rawBudget || typeof rawBudget !== "object") {
    return false;
  }
  await ensurePersistentLocalStateLoaded();

  const prevHourly = clampHourlyBudgetCap(state.browserBudget.hourlyCap);
  const prevDaily = clampDailyBudgetCap(state.browserBudget.dailyCap);
  const prevMinCooldown = clampMinCooldownMs(state.browserBudget.minCooldownMs);
  const prevPlanTier = normalizePlanTier(state.browserBudget.planTier);
  const prevPreset =
    typeof state.browserBudget.preset === "string" && state.browserBudget.preset.trim()
      ? state.browserBudget.preset.trim()
      : null;

  const rawHourly =
    rawBudget.hourly_cap !== undefined
      ? rawBudget.hourly_cap
      : rawBudget.hourlyCap !== undefined
      ? rawBudget.hourlyCap
      : undefined;
  const rawDaily =
    rawBudget.daily_cap !== undefined
      ? rawBudget.daily_cap
      : rawBudget.dailyCap !== undefined
      ? rawBudget.dailyCap
      : undefined;

  let rawCooldownMs;
  if (
    rawBudget.min_spacing_secs !== undefined &&
    rawBudget.min_spacing_secs !== null &&
    rawBudget.min_spacing_secs !== ""
  ) {
    const secs = Number(rawBudget.min_spacing_secs);
    if (Number.isFinite(secs)) {
      rawCooldownMs = secs * 1000;
    }
  } else if (
    rawBudget.min_launch_spacing_ms !== undefined &&
    rawBudget.min_launch_spacing_ms !== null &&
    rawBudget.min_launch_spacing_ms !== ""
  ) {
    rawCooldownMs = rawBudget.min_launch_spacing_ms;
  } else if (
    rawBudget.min_cooldown_ms !== undefined &&
    rawBudget.min_cooldown_ms !== null &&
    rawBudget.min_cooldown_ms !== ""
  ) {
    rawCooldownMs = rawBudget.min_cooldown_ms;
  } else if (
    rawBudget.minCooldownMs !== undefined &&
    rawBudget.minCooldownMs !== null &&
    rawBudget.minCooldownMs !== ""
  ) {
    rawCooldownMs = rawBudget.minCooldownMs;
  }

  const hasPlanTier =
    "plan_tier" in rawBudget ||
    "planTier" in rawBudget ||
    "effective_plan_tier" in rawBudget;
  const rawPlanTier =
    rawBudget.plan_tier !== undefined
      ? rawBudget.plan_tier
      : rawBudget.planTier !== undefined
      ? rawBudget.planTier
      : rawBudget.effective_plan_tier;

  const hasPreset = "preset" in rawBudget || "budget_preset" in rawBudget;
  const rawPreset =
    rawBudget.preset !== undefined ? rawBudget.preset : rawBudget.budget_preset;

  const nextHourly =
    rawHourly !== undefined && rawHourly !== null
      ? clampHourlyBudgetCap(rawHourly)
      : prevHourly;
  const nextDaily =
    rawDaily !== undefined && rawDaily !== null
      ? clampDailyBudgetCap(rawDaily)
      : prevDaily;
  const nextMinCooldown =
    rawCooldownMs !== undefined ? clampMinCooldownMs(rawCooldownMs) : prevMinCooldown;
  const nextPlanTier = hasPlanTier ? normalizePlanTier(rawPlanTier) : prevPlanTier;
  const nextPreset = hasPreset
    ? typeof rawPreset === "string" && rawPreset.trim()
      ? rawPreset.trim()
      : null
    : prevPreset;

  const changed =
    nextHourly !== prevHourly ||
    nextDaily !== prevDaily ||
    nextMinCooldown !== prevMinCooldown ||
    nextPlanTier !== prevPlanTier ||
    nextPreset !== prevPreset ||
    state.browserBudget.hourlyCap !== nextHourly ||
    state.browserBudget.dailyCap !== nextDaily ||
    state.browserBudget.minCooldownMs !== nextMinCooldown;

  if (!changed) {
    return false;
  }

  state.browserBudget.hourlyCap = nextHourly;
  state.browserBudget.dailyCap = nextDaily;
  state.browserBudget.minCooldownMs = nextMinCooldown;
  state.browserBudget.planTier = nextPlanTier;
  state.browserBudget.preset = nextPreset;
  state.browserBudget.syncedAtMs = Date.now();
  await persistBrowserBudget();
  return true;
}

function getBrowserBudgetStatus(now = Date.now()) {
  const list = pruneBrowserBudget(now);
  const cutoffHour = now - HOUR_WINDOW_MS;
  let hourCount = 0;
  for (const entry of list) {
    if (entry.ts >= cutoffHour) hourCount += 1;
  }
  const dayCount = list.length;
  const maxTasksPerHour = clampHourlyBudgetCap(state.browserBudget.hourlyCap);
  const maxTasksPerDay = clampDailyBudgetCap(state.browserBudget.dailyCap);
  const minCooldownMs = clampMinCooldownMs(state.browserBudget.minCooldownMs);
  const nextAllowedAtMs = Number(state.browserBudget.nextAllowedAtMs) || 0;
  return {
    hourCount,
    maxTasksPerHour,
    dayCount,
    maxTasksPerDay,
    minCooldownMs,
    minSpacingSecs: Math.round(minCooldownMs / 1000),
    planTier: normalizePlanTier(state.browserBudget.planTier || state.detectedPlan),
    preset:
      typeof state.browserBudget.preset === "string" && state.browserBudget.preset.trim()
        ? state.browserBudget.preset.trim()
        : null,
    syncedAtMs: Number(state.browserBudget.syncedAtMs) || 0,
    lastFinishedAtMs: Number(state.browserBudget.lastFinishedAtMs) || 0,
    nextAllowedAtMs,
    cooldownRemainingMs: Math.max(0, nextAllowedAtMs - now),
    lastCooldownMs: Number(state.browserBudget.lastCooldownMs) || 0,
  };
}

function isTaskCurrentlyInFlightOrHandedOff(taskId, tabId = null) {
  if (!taskId) return false;
  if (tabId != null && getHandoffFromTabId(taskId, tabId) != null) return true;
  const handoff = state.handedOffTasks.get(taskId);
  if (handoff && Date.now() - (Number(handoff.ts) || 0) <= HANDED_OFF_TASK_TTL_MS) return true;
  if (state.pendingDispatches.has(taskId)) return true;
  if (state.claimedTaskTabs.has(taskId)) return true;
  for (const sess of state.sessionsByTab.values()) {
    if (sess && sess.taskId === taskId && isSessionActive(sess)) return true;
  }
  for (const intent of state.tabIntents.values()) {
    if (intent && intent.taskId === taskId && !intent.completed) return true;
  }
  return false;
}

function canDispatchBrowserTaskNow(taskId = null, opts = {}) {
  const now = typeof opts.now === "number" && Number.isFinite(opts.now) ? opts.now : Date.now();
  const tabId = opts.tabId != null ? Number(opts.tabId) : null;
  const budget = getBrowserBudgetStatus(now);

  if (isCircuitBreakerActive()) {
    const retryAfterMs = Math.max(0, state.circuitBreakerUntilMs - now);
    return {
      allowed: false,
      reason: "circuit_breaker",
      retryAfterMs,
      budget,
      message: `Circuit breaker active (${state.circuitBreakerReason || "cooldown"})`,
    };
  }

  // Allow an already-admitted active/handed-off task to finish its own dispatch -> register -> claim handoff
  const isActiveSelfTask = Boolean(taskId && isTaskCurrentlyInFlightOrHandedOff(taskId, tabId));
  const isNotebookHandoff = Boolean(taskId && tabId != null && getHandoffFromTabId(taskId, tabId) != null);

  if (!isNotebookHandoff && budget.cooldownRemainingMs > 0) {
    // Allow same task only if it was NOT the task that just finished and is already in-flight
    const justFinishedSame =
      taskId && state.browserBudget.lastFinishedTaskId === String(taskId);
    if (!isActiveSelfTask || justFinishedSame) {
      return {
        allowed: false,
        reason: "inter_task_cooldown",
        retryAfterMs: budget.cooldownRemainingMs,
        budget,
        message: `Inter-task pacing cooldown active (${Math.ceil(budget.cooldownRemainingMs / 1000)}s remaining)`,
      };
    }
  }

  // Count distinct tasks excluding an already-counted active in-flight copy of the same taskId
  const list = state.browserBudget.dispatchedTasks;
  const excludeSelf = Boolean(
    taskId && isActiveSelfTask && state.browserBudget.lastFinishedTaskId !== String(taskId)
  );
  const cutoffHour = now - HOUR_WINDOW_MS;
  let hourCount = 0;
  let dayCount = 0;
  for (const entry of list) {
    if (excludeSelf && entry.taskId === String(taskId)) continue;
    dayCount += 1;
    if (entry.ts >= cutoffHour) hourCount += 1;
  }

  if (hourCount >= budget.maxTasksPerHour) {
    const oldestInHour = list
      .filter((e) => e.ts >= cutoffHour && (!excludeSelf || e.taskId !== String(taskId)))
      .reduce((min, e) => (e.ts < min ? e.ts : min), now);
    const retryAfterMs = Math.max(1000, oldestInHour + HOUR_WINDOW_MS - now);
    return {
      allowed: false,
      reason: "hourly_budget_exceeded",
      retryAfterMs,
      budget,
      message: `Browser hourly budget reached (${budget.hourCount}/${budget.maxTasksPerHour} hr)`,
    };
  }

  if (dayCount >= budget.maxTasksPerDay) {
    const oldestInDay = list
      .filter((e) => !excludeSelf || e.taskId !== String(taskId))
      .reduce((min, e) => (e.ts < min ? e.ts : min), now);
    const retryAfterMs = Math.max(1000, oldestInDay + DAY_WINDOW_MS - now);
    return {
      allowed: false,
      reason: "daily_budget_exceeded",
      retryAfterMs,
      budget,
      message: `Browser daily budget reached (${budget.dayCount}/${budget.maxTasksPerDay} day)`,
    };
  }

  return {
    allowed: true,
    reason: null,
    retryAfterMs: 0,
    budget,
    message: null,
  };
}

async function recordBrowserTaskDispatched(taskId, now = Date.now()) {
  await ensurePersistentLocalStateLoaded();
  pruneBrowserBudget(now);
  const tid = taskId ? String(taskId) : "";
  if (tid) {
    const exists = state.browserBudget.dispatchedTasks.some((e) => e.taskId === tid);
    if (!exists) {
      state.browserBudget.dispatchedTasks.push({ taskId: tid, ts: now });
      await persistBrowserBudget();
    }
  } else {
    state.browserBudget.dispatchedTasks.push({ taskId: `anon_${now}`, ts: now });
    await persistBrowserBudget();
  }
}

async function recordBrowserTaskFinished(taskId = null, opts = {}) {
  await ensurePersistentLocalStateLoaded();
  const now = typeof opts.now === "number" && Number.isFinite(opts.now) ? opts.now : Date.now();
  pruneBrowserBudget(now);
  const tid = taskId ? String(taskId) : null;

  // Ensure finished task is represented in the sliding window
  if (tid && !state.browserBudget.dispatchedTasks.some((e) => e.taskId === tid)) {
    state.browserBudget.dispatchedTasks.push({ taskId: tid, ts: now });
  }

  // Avoid re-rolling jitter if AP_TASK_FINISHED immediately follows AP_COMPLETE_TASK / AP_FAIL_TASK for the same task
  if (
    tid &&
    state.browserBudget.lastFinishedTaskId === tid &&
    state.browserBudget.nextAllowedAtMs > now &&
    now - (state.browserBudget.lastFinishedAtMs || 0) < 10_000
  ) {
    return;
  }

  const minCooldownMs = clampMinCooldownMs(state.browserBudget.minCooldownMs);
  const jitterMs = Math.floor(Math.random() * (INTER_TASK_JITTER_MAX_MS + 1));
  const cooldownMs = minCooldownMs + jitterMs;
  state.browserBudget.lastFinishedAtMs = now;
  state.browserBudget.lastFinishedTaskId = tid;
  state.browserBudget.lastCooldownMs = cooldownMs;
  state.browserBudget.nextAllowedAtMs = Math.max(
    state.browserBudget.nextAllowedAtMs || 0,
    now + cooldownMs
  );
  await persistBrowserBudget();
}

async function persistDedicatedAcpTabIds() {
  try {
    if (!chrome.storage || !chrome.storage.session) return;
    await chrome.storage.session.set({
      [DEDICATED_ACP_TABS_STORAGE_KEY]: state.dedicatedAcpTabIds.slice(),
    });
  } catch (_) {}
}

function trimDedicatedAcpTabPool() {
  const cap = clampBrowserConcurrency(state.maxConcurrentBrowserTasks);
  if (state.dedicatedAcpTabIds.length <= cap) return false;
  const activeIds = [];
  const idleIds = [];
  for (const tid of state.dedicatedAcpTabIds) {
    if (isTabActivelyRunning(tid) || state.reservedTabIds.has(tid) || isTabReservedByPendingDispatch(tid)) {
      activeIds.push(tid);
    } else {
      idleIds.push(tid);
    }
  }
  const keepIdleCount = Math.max(0, cap - activeIds.length);
  const next = [...activeIds.slice(-cap), ...idleIds.slice(-keepIdleCount)].slice(-cap);
  const changed =
    next.length !== state.dedicatedAcpTabIds.length ||
    next.some((v, idx) => state.dedicatedAcpTabIds[idx] !== v);
  state.dedicatedAcpTabIds = next;
  return changed;
}

async function registerDedicatedAcpTabId(tabId) {
  const id = Number(tabId);
  if (!Number.isInteger(id) || id <= 0) return;
  await ensureSessionLoaded();
  const next = state.dedicatedAcpTabIds.filter((existing) => existing !== id);
  next.push(id);
  state.dedicatedAcpTabIds = next;
  trimDedicatedAcpTabPool();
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
  const payload = {
    untilMs: state.circuitBreakerUntilMs || 0,
    reason: state.circuitBreakerReason || null,
    severity: state.circuitBreakerSeverity || null,
    triggeredAtMs: state.circuitBreakerTriggeredAtMs || 0,
    strikes: Math.max(0, Math.floor(Number(state.circuitBreakerStrikes) || 0)),
  };
  try {
    if (chrome.storage && chrome.storage.local && typeof chrome.storage.local.set === "function") {
      await chrome.storage.local.set({
        [CIRCUIT_BREAKER_LOCAL_STORAGE_KEY]: payload,
      });
    }
  } catch (_) {}
  try {
    if (chrome.storage && chrome.storage.session && typeof chrome.storage.session.set === "function") {
      await chrome.storage.session.set({
        [CIRCUIT_BREAKER_STORAGE_KEY]: payload,
      });
    }
  } catch (_) {}
}

async function setCircuitBreaker(untilMs, reason, opts = {}) {
  await ensureSessionLoaded();
  const numericUntil = Number(untilMs) || 0;
  const now = Date.now();
  if (numericUntil > now) {
    state.circuitBreakerUntilMs = numericUntil;
    state.circuitBreakerReason =
      reason || state.circuitBreakerReason || "Google unusual traffic cooldown active";
    if (opts.severity) {
      state.circuitBreakerSeverity = String(opts.severity);
    } else if (!state.circuitBreakerSeverity) {
      state.circuitBreakerSeverity =
        numericUntil - now >= SEVERE_COOLDOWN_SECS * 1000 - 60_000 ? "severe" : "standard";
    }
    if (Number(opts.triggeredAtMs) > 0) {
      state.circuitBreakerTriggeredAtMs = Number(opts.triggeredAtMs);
    } else if (!state.circuitBreakerTriggeredAtMs) {
      state.circuitBreakerTriggeredAtMs = now;
    }
    if (opts.strikes !== undefined && Number.isFinite(Number(opts.strikes))) {
      state.circuitBreakerStrikes = Math.max(
        state.circuitBreakerStrikes || 0,
        Math.min(3, Math.floor(Number(opts.strikes)))
      );
    }
  } else {
    state.circuitBreakerUntilMs = 0;
    state.circuitBreakerReason = null;
    state.circuitBreakerSeverity = null;
    state.circuitBreakerTriggeredAtMs = 0;
    if (opts.resetStrikes === true) {
      state.circuitBreakerStrikes = 0;
    }
  }
  await persistCircuitBreaker();
}

async function persistSessionsByTab(force = true) {
  try {
    if (
      typeof chrome === "undefined" ||
      !chrome.storage ||
      !chrome.storage.session ||
      typeof chrome.storage.session.set !== "function"
    ) {
      return;
    }
    const now = Date.now();
    if (!force && now - lastSessionsPersistAtMs < SESSIONS_PERSIST_THROTTLE_MS) {
      return;
    }
    lastSessionsPersistAtMs = now;
    const obj = {};
    for (const [tabId, sess] of state.sessionsByTab.entries()) {
      if (!sess || typeof sess !== "object") continue;
      obj[String(tabId)] = { ...sess, updatedAtMs: sess.updatedAtMs || now };
    }
    await chrome.storage.session.set({ [SESSIONS_BY_TAB_STORAGE_KEY]: obj });
  } catch (_) {}
}

async function persistCancelledTasks() {
  try {
    if (
      typeof chrome === "undefined" ||
      !chrome.storage ||
      !chrome.storage.session ||
      typeof chrome.storage.session.set !== "function"
    ) {
      return;
    }
    const obj = {};
    for (const [taskId, ts] of state.cancelledTasks.entries()) {
      obj[String(taskId)] = Number(ts) || Date.now();
    }
    await chrome.storage.session.set({ [CANCELLED_TASKS_STORAGE_KEY]: obj });
  } catch (_) {}
}

async function persistHandedOffTasks() {
  try {
    if (
      typeof chrome === "undefined" ||
      !chrome.storage ||
      !chrome.storage.session ||
      typeof chrome.storage.session.set !== "function"
    ) {
      return;
    }
    const obj = {};
    for (const [taskId, info] of state.handedOffTasks.entries()) {
      if (info && typeof info === "object") {
        obj[String(taskId)] = {
          fromTabId: info.fromTabId,
          toTabId: info.toTabId,
          ts: Number(info.ts) || Date.now(),
        };
      }
    }
    await chrome.storage.session.set({ [HANDED_OFF_TASKS_STORAGE_KEY]: obj });
  } catch (_) {}
}

function pruneStaleTrackingMaps(now = Date.now()) {
  let handedOffChanged = false;
  let cancelledChanged = false;

  for (const [taskId, info] of Array.from(state.handedOffTasks.entries())) {
    const ts = info && Number(info.ts);
    if (!info || !Number.isFinite(ts) || now - ts > HANDED_OFF_TASK_TTL_MS) {
      state.handedOffTasks.delete(taskId);
      handedOffChanged = true;
    }
  }
  while (state.handedOffTasks.size > MAX_TRACKED_MAP_ENTRIES) {
    const oldest = state.handedOffTasks.keys().next().value;
    if (oldest === undefined) break;
    state.handedOffTasks.delete(oldest);
    handedOffChanged = true;
  }

  for (const [taskId, ts] of Array.from(state.cancelledTasks.entries())) {
    const numTs = Number(ts);
    if (!Number.isFinite(numTs) || now - numTs > CANCELLED_TASK_TTL_MS) {
      state.cancelledTasks.delete(taskId);
      cancelledChanged = true;
    }
  }
  while (state.cancelledTasks.size > MAX_TRACKED_MAP_ENTRIES) {
    const oldest = state.cancelledTasks.keys().next().value;
    if (oldest === undefined) break;
    state.cancelledTasks.delete(oldest);
    cancelledChanged = true;
  }

  // Evict stale taskPorts not referenced by any active session, claim, pending dispatch, or uncompleted intent
  const activeTaskIds = new Set();
  for (const tid of state.claimedTaskTabs.keys()) activeTaskIds.add(tid);
  for (const tid of state.pendingDispatches.keys()) activeTaskIds.add(tid);
  for (const tid of state.claimingTasks.keys()) activeTaskIds.add(tid);
  for (const sess of state.sessionsByTab.values()) {
    if (sess && sess.taskId && isSessionActive(sess)) activeTaskIds.add(sess.taskId);
  }
  for (const intent of state.tabIntents.values()) {
    if (intent && intent.taskId && !intent.completed) activeTaskIds.add(intent.taskId);
  }
  for (const tid of Array.from(state.taskPorts.keys())) {
    if (!activeTaskIds.has(tid) && (state.cancelledTasks.has(tid) || state.taskPorts.size > 64)) {
      state.taskPorts.delete(tid);
    }
  }
  while (state.taskPorts.size > MAX_TRACKED_MAP_ENTRIES) {
    const oldest = state.taskPorts.keys().next().value;
    if (oldest === undefined) break;
    state.taskPorts.delete(oldest);
  }

  if (handedOffChanged) persistHandedOffTasks().catch(() => {});
  if (cancelledChanged) persistCancelledTasks().catch(() => {});
}

async function ensurePersistentLocalStateLoaded() {
  if (!persistentLocalHydrationPromise) {
    persistentLocalHydrationPromise = (async () => {
      try {
        if (
          typeof chrome === "undefined" ||
          !chrome.storage ||
          !chrome.storage.local ||
          typeof chrome.storage.local.get !== "function"
        ) {
          return;
        }
        const stored = await chrome.storage.local.get([
          CIRCUIT_BREAKER_LOCAL_STORAGE_KEY,
          BROWSER_BUDGET_LOCAL_STORAGE_KEY,
        ]);
        const now = Date.now();
        const rawLocalCb = stored && stored[CIRCUIT_BREAKER_LOCAL_STORAGE_KEY];
        if (rawLocalCb && typeof rawLocalCb === "object") {
          const strikes = Number(rawLocalCb.strikes) || 0;
          if (strikes > (state.circuitBreakerStrikes || 0)) {
            state.circuitBreakerStrikes = Math.min(3, Math.floor(strikes));
          }
          const untilMs = Number(rawLocalCb.untilMs) || 0;
          if (untilMs > now && untilMs > (state.circuitBreakerUntilMs || 0)) {
            state.circuitBreakerUntilMs = untilMs;
            state.circuitBreakerReason = rawLocalCb.reason || null;
            state.circuitBreakerSeverity = rawLocalCb.severity || null;
            state.circuitBreakerTriggeredAtMs = Number(rawLocalCb.triggeredAtMs) || 0;
          }
        }
        const rawBudget = stored && stored[BROWSER_BUDGET_LOCAL_STORAGE_KEY];
        if (rawBudget && typeof rawBudget === "object") {
          const dispatched = Array.isArray(rawBudget.dispatchedTasks)
            ? rawBudget.dispatchedTasks
            : [];
          state.browserBudget = {
            dispatchedTasks: dispatched,
            lastFinishedAtMs: Number(rawBudget.lastFinishedAtMs) || 0,
            lastFinishedTaskId: rawBudget.lastFinishedTaskId || null,
            nextAllowedAtMs: Number(rawBudget.nextAllowedAtMs) || 0,
            lastCooldownMs: Number(rawBudget.lastCooldownMs) || 0,
            hourlyCap: clampHourlyBudgetCap(rawBudget.hourlyCap),
            dailyCap: clampDailyBudgetCap(rawBudget.dailyCap),
            minCooldownMs: clampMinCooldownMs(rawBudget.minCooldownMs),
            planTier: normalizePlanTier(rawBudget.planTier),
            preset:
              typeof rawBudget.preset === "string" && rawBudget.preset.trim()
                ? rawBudget.preset.trim()
                : null,
            syncedAtMs: Number(rawBudget.syncedAtMs) || 0,
          };
          pruneBrowserBudget(now);
        }
      } catch (_) {
        persistentLocalHydrationPromise = null;
      }
    })();
  }
  await persistentLocalHydrationPromise;
}

async function ensureSessionLoaded() {
  await ensurePersistentLocalStateLoaded();
  if (!sessionHydrationPromise) {
    sessionHydrationPromise = (async () => {
      try {
        if (
          typeof chrome === "undefined" ||
          !chrome.storage ||
          !chrome.storage.session ||
          typeof chrome.storage.session.get !== "function"
        ) {
          return;
        }
        const stored = await chrome.storage.session.get([
          BRIDGE_ID_STORAGE_KEY,
          TAB_INTENT_STORAGE_KEY,
          TAB_META_STORAGE_KEY,
          SESSIONS_BY_TAB_STORAGE_KEY,
          CANCELLED_TASKS_STORAGE_KEY,
          HANDED_OFF_TASKS_STORAGE_KEY,
          DEDICATED_ACP_TABS_STORAGE_KEY,
          CIRCUIT_BREAKER_STORAGE_KEY,
        ]);
        const now = Date.now();
        const rawBridgeId = stored && stored[BRIDGE_ID_STORAGE_KEY];
        if (typeof rawBridgeId === "string" && rawBridgeId.trim()) {
          state.bridgeId = rawBridgeId.trim();
        } else {
          if (!state.bridgeId || typeof state.bridgeId !== "string") {
            state.bridgeId = "ext-" + Math.random().toString(16).slice(2, 10);
          }
          if (typeof chrome.storage.session.set === "function") {
            try {
              await chrome.storage.session.set({
                [BRIDGE_ID_STORAGE_KEY]: state.bridgeId,
              });
            } catch (_) {}
          }
        }
        const rawCancelled = stored && stored[CANCELLED_TASKS_STORAGE_KEY];
        if (rawCancelled && typeof rawCancelled === "object") {
          for (const [tid, ts] of Object.entries(rawCancelled)) {
            const numTs = Number(ts) || 0;
            if (tid && numTs > 0 && now - numTs <= CANCELLED_TASK_TTL_MS && !state.cancelledTasks.has(tid)) {
              state.cancelledTasks.set(tid, numTs);
            }
          }
        }
        const rawHandedOff = stored && stored[HANDED_OFF_TASKS_STORAGE_KEY];
        if (rawHandedOff && typeof rawHandedOff === "object") {
          for (const [tid, info] of Object.entries(rawHandedOff)) {
            if (!tid || !info || typeof info !== "object") continue;
            const numTs = Number(info.ts) || 0;
            if (numTs > 0 && now - numTs <= HANDED_OFF_TASK_TTL_MS && !state.handedOffTasks.has(tid)) {
              state.handedOffTasks.set(tid, {
                fromTabId: info.fromTabId,
                toTabId: info.toTabId,
                ts: numTs,
              });
            }
          }
        }
        const rawMap = stored && stored[TAB_INTENT_STORAGE_KEY];
        if (rawMap && typeof rawMap === "object") {
          for (const [k, intent] of Object.entries(rawMap)) {
            const tabId = Number(k);
            if (!Number.isInteger(tabId) || !intent || typeof intent !== "object") continue;
            if (intent.ts && now - intent.ts > TAB_INTENT_MAX_AGE_MS) continue;
            state.tabIntents.set(tabId, intent);
            const p = normalizeAllowedLaunchPort(intent.port);
            if (p) state.tabPorts.set(tabId, p);
            if (intent.taskId && p) state.taskPorts.set(intent.taskId, p);
            if (intent.taskId && !intent.completed && !state.claimedTaskTabs.has(intent.taskId)) {
              state.claimedTaskTabs.set(intent.taskId, tabId);
            }
          }
        }
        const rawSessions = stored && stored[SESSIONS_BY_TAB_STORAGE_KEY];
        if (rawSessions && typeof rawSessions === "object") {
          for (const [k, sess] of Object.entries(rawSessions)) {
            const tabId = Number(k);
            if (!Number.isInteger(tabId) || !sess || typeof sess !== "object") continue;
            if (sess.updatedAtMs && now - Number(sess.updatedAtMs) > TAB_INTENT_MAX_AGE_MS) continue;
            if (!state.sessionsByTab.has(tabId)) {
              state.sessionsByTab.set(tabId, sess);
              const p = normalizeAllowedLaunchPort(sess.port);
              if (p) state.tabPorts.set(tabId, p);
              if (sess.taskId && p) state.taskPorts.set(sess.taskId, p);
              if (sess.taskId && isSessionActive(sess) && !state.claimedTaskTabs.has(sess.taskId)) {
                state.claimedTaskTabs.set(sess.taskId, tabId);
              }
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
        const rawMeta = stored && stored[TAB_META_STORAGE_KEY];
        if (rawMeta && typeof rawMeta === "object") {
          if (typeof rawMeta.detectedModel === "string" && rawMeta.detectedModel.trim()) {
            state.detectedModel = choosePreferredModelName(
              state.detectedModel,
              rawMeta.detectedModel
            );
          }
          if (!state.detectedPlan && rawMeta.detectedPlan) {
            ingestDetectedPlan(rawMeta.detectedPlan);
          }
        }
        const rawCb = stored && stored[CIRCUIT_BREAKER_STORAGE_KEY];
        if (rawCb && typeof rawCb === "object") {
          const strikes = Number(rawCb.strikes) || 0;
          if (strikes > (state.circuitBreakerStrikes || 0)) {
            state.circuitBreakerStrikes = Math.min(3, Math.floor(strikes));
          }
          const untilMs = Number(rawCb.untilMs) || 0;
          if (untilMs > now && untilMs > (state.circuitBreakerUntilMs || 0)) {
            state.circuitBreakerUntilMs = untilMs;
            state.circuitBreakerReason = rawCb.reason || null;
            state.circuitBreakerSeverity = rawCb.severity || null;
            state.circuitBreakerTriggeredAtMs = Number(rawCb.triggeredAtMs) || 0;
          }
        }
      } catch (_) {
        sessionHydrationPromise = null;
      }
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

  const rawTaskId = pick("ap_task");
  const taskId = normalizeApTaskId(rawTaskId);
  // If ap_task was supplied in URL but fails strict safe task-ID validation, reject the launch URL
  if (rawTaskId !== null && !taskId) {
    return null;
  }
  const mode = pick("ap_mode") ? pick("ap_mode").toLowerCase() : null;
  const surface = pick("ap_surface");
  const port = normalizeAllowedLaunchPort(pick("ap_port"));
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

function syncExtensionVersionFromGateway(data) {
  if (!data || typeof data !== "object") return;
  const rawExpected =
    data.expected_extension_version !== undefined
      ? data.expected_extension_version
      : data.bridge && data.bridge.expected_extension_version !== undefined
      ? data.bridge.expected_extension_version
      : undefined;
  if (typeof rawExpected === "string" && rawExpected.trim()) {
    state.expectedExtensionVersion = rawExpected.trim();
  }
  const rawOutdated =
    data.extension_outdated !== undefined
      ? data.extension_outdated
      : data.bridge && data.bridge.extension_outdated !== undefined
      ? data.bridge.extension_outdated
      : undefined;
  if (typeof rawOutdated === "boolean") {
    state.extensionOutdated = rawOutdated;
  }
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
      if (trimDedicatedAcpTabPool()) {
        persistDedicatedAcpTabIds().catch(() => {});
      }
    }
    const rawBudget =
      res.data.browser_budget ||
      (res.data.bridge && res.data.bridge.browser_budget) ||
      null;
    if (rawBudget && typeof rawBudget === "object") {
      await syncBrowserBudgetFromGateway(rawBudget);
    }
    syncExtensionVersionFromGateway(res.data);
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
    if (isAllowedLaunchPort(p)) candidates.add(p);
  }
  for (const p of state.taskPorts.values()) {
    if (isAllowedLaunchPort(p)) candidates.add(p);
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

function bumpTaskTerminalSeq(taskId, tabId = null) {
  if (!taskId) return;
  const map = tabId != null ? state.tabTaskTerminalSeq : state.taskTerminalSeq;
  const key = tabId != null ? `${Number(tabId)}:${String(taskId)}` : String(taskId);
  nextTaskLifecycleSeq += 1;
  map.delete(key);
  map.set(key, nextTaskLifecycleSeq);
  if (map.size > 500) {
    const oldestKey = map.keys().next().value;
    if (oldestKey !== undefined) {
      map.delete(oldestKey);
    }
  }
}

function getTabTaskTerminalSeq(taskId, tabId) {
  if (!taskId || tabId == null) return 0;
  return state.tabTaskTerminalSeq.get(`${Number(tabId)}:${String(taskId)}`) || 0;
}

function isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq = null) {
  if (!taskId) return false;
  if (state.cancelledTasks.has(taskId)) return false;
  if (isCircuitBreakerActive()) return false;
  if ((state.taskTerminalSeq.get(String(taskId)) || 0) !== dispatchStartSeq) {
    return false;
  }
  if (
    tabId != null &&
    dispatchStartTabSeq != null &&
    getTabTaskTerminalSeq(taskId, tabId) !== dispatchStartTabSeq
  ) {
    return false;
  }
  const handoff = state.handedOffTasks.get(taskId);
  if (handoff && tabId != null && Number(handoff.fromTabId) === Number(tabId)) {
    return false;
  }
  const claimedOwner = state.claimedTaskTabs.get(taskId);
  if (claimedOwner != null && tabId != null && Number(claimedOwner) !== Number(tabId)) {
    return false;
  }
  return true;
}

async function notifyTaskCancelled(taskId, status = "cancelled") {
  if (!taskId) return;
  bumpTaskTerminalSeq(taskId);
  const isCompleted = String(status || "").toLowerCase() === "completed";
  if (!isCompleted) {
    state.cancelledTasks.set(taskId, Date.now());
    await persistCancelledTasks();
  }
  const tabIds = findTabsOwningTask(taskId);
  let sessionsChanged = false;
  for (const tid of tabIds) {
    const sess = state.sessionsByTab.get(tid);
    if (sess && sess.taskId === taskId) {
      state.sessionsByTab.delete(tid);
      sessionsChanged = true;
    }
    await markTabIntentFinished(tid, taskId);
    if (!isCompleted) {
      try {
        await chrome.tabs.sendMessage(tid, {
          type: "AP_CANCEL_TASK",
          taskId,
          status: status || "cancelled",
        });
      } catch (_) {}
    }
  }
  state.claimedTaskTabs.delete(taskId);
  state.pendingDispatches.delete(taskId);
  state.claimingTasks.delete(taskId);
  state.taskPorts.delete(taskId);
  if (state.handedOffTasks.delete(taskId)) {
    await persistHandedOffTasks();
  }
  if (sessionsChanged) {
    await persistSessionsByTab(true);
  }
}

function prunePendingDispatches() {
  const now = Date.now();
  for (const [taskId, entry] of Array.from(state.pendingDispatches.entries())) {
    if (!entry || !entry.expiresAt || now >= entry.expiresAt) {
      state.pendingDispatches.delete(taskId);
    }
  }
}

function isTabReservedByPendingDispatch(tabId) {
  if (tabId == null) return false;
  prunePendingDispatches();
  const numId = Number(tabId);
  for (const entry of state.pendingDispatches.values()) {
    if (entry && Number(entry.tabId) === numId) return true;
  }
  return false;
}

function countUnattachedPendingDispatches() {
  prunePendingDispatches();
  let count = 0;
  for (const entry of state.pendingDispatches.values()) {
    if (!entry) continue;
    if (entry.tabId == null || !isTabActivelyRunning(entry.tabId)) {
      count += 1;
    }
  }
  return count;
}

function setPendingDispatch(taskId, tabId) {
  if (!taskId) return;
  const now = Date.now();
  state.pendingDispatches.set(taskId, {
    tabId: tabId != null ? Number(tabId) : null,
    ts: now,
    expiresAt: now + DISPATCH_RESERVATION_TTL_MS,
  });
}

function clearPendingDispatchesForTab(tabId) {
  const numId = Number(tabId);
  for (const [tid, entry] of Array.from(state.pendingDispatches.entries())) {
    if (entry && Number(entry.tabId) === numId) {
      state.pendingDispatches.delete(tid);
    }
  }
}

function makeClaimantId(tabId) {
  if (tabId == null) return `${state.bridgeId}:tab:unknown`;
  return `${state.bridgeId}:tab:${Number(tabId)}`;
}

function getHandoffFromTabId(taskId, tabId) {
  if (!taskId || tabId == null) return null;
  const numTabId = Number(tabId);
  const handoff = state.handedOffTasks.get(taskId);
  if (
    handoff &&
    Number(handoff.toTabId) === numTabId &&
    handoff.fromTabId != null &&
    Number(handoff.fromTabId) !== numTabId
  ) {
    return Number(handoff.fromTabId);
  }
  const intent = state.tabIntents.get(numTabId);
  if (
    intent &&
    intent.taskId === taskId &&
    intent.openerTabId != null &&
    Number(intent.openerTabId) !== numTabId
  ) {
    return Number(intent.openerTabId);
  }
  return null;
}

function buildClaimantFields(taskId, tabId) {
  const fields = {
    claimant_id: makeClaimantId(tabId),
  };
  if (tabId != null && Number.isInteger(Number(tabId))) {
    fields.tab_id = Number(tabId);
  }
  const fromTabId = getHandoffFromTabId(taskId, tabId);
  if (fromTabId != null) {
    fields.handoff_from_claimant_id = makeClaimantId(fromTabId);
  }
  return fields;
}

async function isTabLive(tabId) {
  if (tabId == null) return false;
  try {
    const tab = await chrome.tabs.get(Number(tabId));
    return Boolean(tab && tab.id != null);
  } catch (_) {
    return false;
  }
}

async function findConflictingTaskOwnerTab(taskId, requesterTabId) {
  if (!taskId) return null;
  const reqId = requesterTabId != null ? Number(requesterTabId) : null;
  const handoffFromTabId = getHandoffFromTabId(taskId, reqId);
  const candidateTabIds = new Set();

  const inFlightClaimer = state.claimingTasks.get(taskId);
  if (inFlightClaimer != null && Number(inFlightClaimer) !== reqId) {
    candidateTabIds.add(Number(inFlightClaimer));
  }
  const claimedOwner = state.claimedTaskTabs.get(taskId);
  if (claimedOwner != null && Number(claimedOwner) !== reqId) {
    candidateTabIds.add(Number(claimedOwner));
  }
  for (const [tid, sess] of state.sessionsByTab.entries()) {
    if (sess && sess.taskId === taskId && isSessionActive(sess) && Number(tid) !== reqId) {
      candidateTabIds.add(Number(tid));
    }
  }

  for (const otherTabId of candidateTabIds) {
    // Legitimate notebook handoff from parent tab to child tab is allowed
    if (handoffFromTabId != null && otherTabId === handoffFromTabId) {
      continue;
    }
    if (await isTabLive(otherTabId)) {
      return otherTabId;
    }
    // Prune dead tab ownership
    if (state.claimedTaskTabs.get(taskId) === otherTabId) {
      state.claimedTaskTabs.delete(taskId);
    }
    if (state.claimingTasks.get(taskId) === otherTabId) {
      state.claimingTasks.delete(taskId);
    }
    const deadSess = state.sessionsByTab.get(otherTabId);
    if (deadSess && deadSess.taskId === taskId) {
      state.sessionsByTab.delete(otherTabId);
    }
  }
  return null;
}

async function findAnyOtherActiveTaskOwner(excludeTaskId, requesterTabId) {
  const reqId = requesterTabId != null ? Number(requesterTabId) : null;
  const handoffFromTabId =
    excludeTaskId && reqId != null ? getHandoffFromTabId(excludeTaskId, reqId) : null;
  const candidates = [];
  const seenKey = new Set();

  const pushCandidate = (tid, taskId) => {
    if (!taskId || tid == null) return;
    const numTid = Number(tid);
    if (!Number.isInteger(numTid)) return;
    if (excludeTaskId && taskId === excludeTaskId) {
      if (numTid === reqId) return;
      if (handoffFromTabId != null && numTid === handoffFromTabId) return;
    }
    if (state.cancelledTasks.has(taskId)) return;
    const key = `${numTid}:${taskId}`;
    if (seenKey.has(key)) return;
    seenKey.add(key);
    candidates.push({ tabId: numTid, taskId });
  };

  for (const [taskId, tid] of state.claimingTasks.entries()) {
    pushCandidate(tid, taskId);
  }
  for (const [taskId, tid] of state.claimedTaskTabs.entries()) {
    pushCandidate(tid, taskId);
  }
  for (const [tid, sess] of state.sessionsByTab.entries()) {
    if (sess && sess.taskId && isSessionActive(sess)) {
      pushCandidate(tid, sess.taskId);
    }
  }
  prunePendingDispatches();
  for (const [taskId, entry] of state.pendingDispatches.entries()) {
    if (entry && entry.tabId != null) {
      pushCandidate(entry.tabId, taskId);
    }
  }
  for (const [tid, intent] of state.tabIntents.entries()) {
    if (hasLiveActiveTabIntent(tid) && intent && intent.taskId) {
      pushCandidate(tid, intent.taskId);
    }
  }

  let sessionsMutated = false;
  for (const cand of candidates) {
    if (await isTabLive(cand.tabId)) {
      return cand;
    }
    // Prune stale ownership from dead tabs
    if (state.claimedTaskTabs.get(cand.taskId) === cand.tabId) {
      state.claimedTaskTabs.delete(cand.taskId);
    }
    if (state.claimingTasks.get(cand.taskId) === cand.tabId) {
      state.claimingTasks.delete(cand.taskId);
    }
    const deadSess = state.sessionsByTab.get(cand.tabId);
    if (deadSess && deadSess.taskId === cand.taskId) {
      state.sessionsByTab.delete(cand.tabId);
      sessionsMutated = true;
    }
    const deadPending = state.pendingDispatches.get(cand.taskId);
    if (deadPending && Number(deadPending.tabId) === cand.tabId) {
      state.pendingDispatches.delete(cand.taskId);
    }
    await deleteTabIntent(cand.tabId);
  }
  if (sessionsMutated) {
    await persistSessionsByTab(true);
  }
  return null;
}

function isAbortResponse(data) {
  if (!data || typeof data !== "object") return false;
  if (data.abort === true || data.cancelled === true) return true;
  const st = String(data.task_status || data.status || "").toLowerCase();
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

function hasLiveActiveTabIntent(tabId) {
  if (tabId == null) return false;
  const id = Number(tabId);
  const intent = state.tabIntents.get(id);
  if (!intent || intent.completed || !intent.taskId) return false;
  if (state.cancelledTasks.has(intent.taskId)) return false;
  if (intent.ts && Date.now() - intent.ts > TAB_INTENT_MAX_AGE_MS) return false;
  const handoff = state.handedOffTasks.get(intent.taskId);
  if (handoff && Number(handoff.fromTabId) === id && Number(handoff.toTabId) !== id) {
    return false;
  }
  return true;
}

function activeRunningSessionCount() {
  const activeTabs = new Set();
  for (const [tabId, sess] of state.sessionsByTab.entries()) {
    if (isSessionActive(sess)) {
      activeTabs.add(Number(tabId));
    }
  }
  for (const tabId of state.tabIntents.keys()) {
    const id = Number(tabId);
    if (!state.sessionsByTab.has(id) && hasLiveActiveTabIntent(id)) {
      activeTabs.add(id);
    }
  }
  return activeTabs.size;
}

function hasActiveRunningSession() {
  return activeRunningSessionCount() > 0;
}

function isTabActivelyRunning(tabId) {
  if (tabId == null) return false;
  const id = Number(tabId);
  if (state.sessionsByTab.has(id)) {
    return isSessionActive(state.sessionsByTab.get(id));
  }
  return hasLiveActiveTabIntent(id);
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
  }
  const trimmed = trimDedicatedAcpTabPool();
  if (changed || trimmed) {
    await persistDedicatedAcpTabIds();
  }
  const keptSet = new Set(state.dedicatedAcpTabIds);
  return liveTabs.filter((t) => t && keptSet.has(t.id));
}

async function findReusableGeminiTab() {
  await ensureSessionLoaded();
  prunePendingDispatches();

  // 1. Check bounded dedicated reusable tab pool first
  const poolTabs = await getLiveDedicatedPoolTabs();
  const idlePoolTabs = poolTabs.filter((tab) => {
    const rawUrl = (tab && (tab.pendingUrl || tab.url)) || "";
    return (
      tab &&
      tab.id != null &&
      isReusableGeminiUrl(rawUrl) &&
      !isTabActivelyRunning(tab.id) &&
      !state.reservedTabIds.has(tab.id) &&
      !isTabReservedByPendingDispatch(tab.id)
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
      !state.reservedTabIds.has(tab.id) &&
      !isTabReservedByPendingDispatch(tab.id)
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
  cooldownSecs = null,
  severity = null,
  reason = "Google unusual traffic or verification detected",
} = {}) {
  await ensureSessionLoaded();
  const resolvedSeverity =
    severity === "signin"
      ? "signin"
      : severity === "severe"
      ? "severe"
      : severity === "standard"
      ? "standard"
      : Number(cooldownSecs) >= SEVERE_COOLDOWN_SECS
      ? "severe"
      : "standard";
  const nextStrikes =
    resolvedSeverity === "signin"
      ? Math.max(0, Number(state.circuitBreakerStrikes) || 0)
      : resolvedSeverity === "severe"
      ? 3
      : Math.min(3, (Number(state.circuitBreakerStrikes) || 0) + 1);
  state.circuitBreakerStrikes = nextStrikes;
  const escalatedLocalSecs =
    resolvedSeverity === "signin"
      ? STANDARD_COOLDOWN_SECS
      : ESCALATING_COOLDOWN_SECS[
          Math.min(Math.max(0, nextStrikes - 1), ESCALATING_COOLDOWN_SECS.length - 1)
        ];
  const defaultForSeverity =
    resolvedSeverity === "severe" ? SEVERE_COOLDOWN_SECS : escalatedLocalSecs;
  const hasExplicitCooldown = Number(cooldownSecs) > 0;
  let effectiveCooldownSecs = hasExplicitCooldown
    ? Math.floor(Number(cooldownSecs))
    : defaultForSeverity;
  if (resolvedSeverity === "severe") {
    effectiveCooldownSecs = Math.max(effectiveCooldownSecs, SEVERE_COOLDOWN_SECS);
  } else if (resolvedSeverity !== "signin" && nextStrikes >= 2) {
    // Repeat local triggers escalate 6h -> 12h -> 24h even if gateway is offline
    effectiveCooldownSecs = Math.max(effectiveCooldownSecs, escalatedLocalSecs);
  }

  const cleanReason = String(
    reason || "Google unusual traffic or verification detected"
  );
  const now = Date.now();
  let untilMs = Math.max(
    state.circuitBreakerUntilMs || 0,
    now + effectiveCooldownSecs * 1000
  );
  await setCircuitBreaker(untilMs, cleanReason, {
    severity:
      state.circuitBreakerSeverity === "severe" ? "severe" : resolvedSeverity,
    triggeredAtMs: now,
    strikes: nextStrikes,
  });

  const effectivePort = resolvePortForRequest({ port, taskId, tabId });

  if (tabId != null) {
    const cur = state.sessionsByTab.get(Number(tabId)) || {};
    const finishedTaskId = taskId || cur.taskId || null;
    if (finishedTaskId) {
      bumpTaskTerminalSeq(finishedTaskId);
    }
    state.sessionsByTab.delete(Number(tabId));
    await persistSessionsByTab(true);
    clearPendingDispatchesForTab(tabId);
    await markTabIntentFinished(tabId, finishedTaskId);
  } else if (taskId) {
    bumpTaskTerminalSeq(taskId);
  }

  const cooldownBody = JSON.stringify({
    cooldown_secs: effectiveCooldownSecs,
    severity: resolvedSeverity,
    reason: cleanReason,
    task_id: taskId || null,
  });

  const notifyPorts = new Set([effectivePort, ...getConnectedGatewayPorts()]);
  let primaryCooldownRes = null;
  let maxServerCbUntilMs = 0;
  let serverReason = null;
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
    if (res && res.ok && res.data && typeof res.data === "object") {
      const rawServerUntil =
        res.data.circuit_breaker_until_unix !== undefined
          ? res.data.circuit_breaker_until_unix
          : res.data.bridge && res.data.bridge.circuit_breaker_until_unix !== undefined
          ? res.data.bridge.circuit_breaker_until_unix
          : res.data.browser_budget &&
            res.data.browser_budget.breaker_until_unix !== undefined
          ? res.data.browser_budget.breaker_until_unix
          : 0;
      if (typeof rawServerUntil === "number" && Number.isFinite(rawServerUntil) && rawServerUntil > 0) {
        const srvUntilMs = rawServerUntil > 1e12 ? rawServerUntil : rawServerUntil * 1000;
        if (srvUntilMs > maxServerCbUntilMs) {
          maxServerCbUntilMs = srvUntilMs;
          serverReason =
            res.data.circuit_breaker_reason ||
            res.data.reason ||
            (res.data.bridge && res.data.bridge.circuit_breaker_reason) ||
            serverReason;
        }
      }
      const rawBudget =
        res.data.browser_budget ||
        (res.data.bridge && res.data.bridge.browser_budget) ||
        null;
      if (rawBudget && typeof rawBudget === "object") {
        await syncBrowserBudgetFromGateway(rawBudget);
      }
    }
  }

  // Immediately adopt server-returned escalated 6h -> 12h -> 24h cooldowns locally
  if (maxServerCbUntilMs > untilMs) {
    untilMs = maxServerCbUntilMs;
    const adoptedSecs = Math.max(effectiveCooldownSecs, Math.ceil((untilMs - now) / 1000));
    effectiveCooldownSecs = adoptedSecs;
    const adoptedSeverity =
      resolvedSeverity === "signin" && isRoutineSignInBreakerReason(serverReason || cleanReason)
        ? "signin"
        : adoptedSecs >= SEVERE_COOLDOWN_SECS - 60 || state.circuitBreakerSeverity === "severe"
        ? "severe"
        : resolvedSeverity;
    const adoptedStrikes =
      adoptedSeverity === "signin"
        ? nextStrikes
        : adoptedSecs >= SEVERE_COOLDOWN_SECS - 60
        ? 3
        : adoptedSecs >= ESCALATED_SECOND_COOLDOWN_SECS - 60
        ? Math.max(nextStrikes, 2)
        : nextStrikes;
    await setCircuitBreaker(untilMs, serverReason || cleanReason, {
      severity: adoptedSeverity,
      triggeredAtMs: now,
      strikes: adoptedStrikes,
    });
  }

  let failRes = null;
  if (taskId) {
    state.claimedTaskTabs.delete(taskId);
    state.pendingDispatches.delete(taskId);
    state.taskPorts.delete(taskId);
    if (state.handedOffTasks.delete(taskId)) {
      await persistHandedOffTasks();
    }
    failRes = await gatewayFetch(
      "/workcell/api/fail",
      {
        method: "POST",
        body: JSON.stringify({
          task_id: taskId,
          error: cleanReason,
          reason: cleanReason,
          unusual_traffic: true,
          severity: state.circuitBreakerSeverity || resolvedSeverity,
          cooldown_secs: effectiveCooldownSecs,
          ...buildClaimantFields(taskId, tabId),
        }),
        timeoutMs: MCP_TIMEOUT_MS,
      },
      effectivePort
    );
  }

  return {
    ok: true,
    circuitBreakerUntilMs: untilMs,
    circuitBreakerTriggeredAtMs: state.circuitBreakerTriggeredAtMs,
    circuitBreakerStrikes: state.circuitBreakerStrikes,
    severity: state.circuitBreakerSeverity,
    cooldownSecs: effectiveCooldownSecs,
    reason: state.circuitBreakerReason || cleanReason,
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

  prunePendingDispatches();

  // Synchronous concurrency check & reservation BEFORE the first await
  if (
    activeRunningSessionCount() + countUnattachedPendingDispatches() + state.dispatchingCount >=
    state.maxConcurrentBrowserTasks
  ) {
    return;
  }

  state.openingTasks.add(taskId);
  state.dispatchingCount += 1;
  const dispatchStartSeq = state.taskTerminalSeq.get(String(taskId)) || 0;
  let reservedTabId = null;
  try {
    await ensureSessionLoaded();

    // Circuit breaker & sliding-window budget/pacing guard: never dispatch or open tabs when blocked
    if (!canDispatchBrowserTaskNow(taskId).allowed) {
      return;
    }

    // Wait until task.created is >= 3s old so we don't race workcell.rs's browser launch
    if (taskAgeMs(task, serverTimeUnix) < QUEUED_TASK_OPEN_DELAY_MS) {
      return;
    }

    // Check short-lived dispatch-pending reservation so a second heartbeat cannot re-dispatch while AP_RUN_TASK boots AP_CLAIM_TASK
    prunePendingDispatches();
    const pendingRes = state.pendingDispatches.get(taskId);
    if (pendingRes) {
      if (pendingRes.tabId != null) {
        if (await isTabLive(pendingRes.tabId)) {
          return;
        }
        state.pendingDispatches.delete(taskId);
      } else {
        return;
      }
    }

    // Re-check bounded concurrency after async session load (excluding this call's own +1 dispatchingCount)
    if (
      activeRunningSessionCount() +
        countUnattachedPendingDispatches() +
        Math.max(0, state.dispatchingCount - 1) >=
      state.maxConcurrentBrowserTasks
    ) {
      return;
    }

    const targetPort = normalizePort(port) || getPrimaryGatewayPort();
    state.taskPorts.set(taskId, targetPort);

    // Check claimedTaskTabs first
    if (state.claimedTaskTabs.has(taskId)) {
      const existingTabId = state.claimedTaskTabs.get(taskId);
      if (await isTabLive(existingTabId)) {
        return;
      }
      state.claimedTaskTabs.delete(taskId);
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

    // Re-check circuit breaker, budget/pacing, and concurrency bound after async lookups
    if (!canDispatchBrowserTaskNow(taskId).allowed) {
      return;
    }
    if (
      activeRunningSessionCount() +
        countUnattachedPendingDispatches() +
        Math.max(0, state.dispatchingCount - 1) >=
      state.maxConcurrentBrowserTasks
    ) {
      return;
    }

    const reusableTab = await findReusableGeminiTab();
    if (reusableTab && reusableTab.id != null) {
      const tabId = reusableTab.id;
      const dispatchStartTabSeq = getTabTaskTerminalSeq(taskId, tabId);
      reservedTabId = tabId;
      state.reservedTabIds.add(tabId);
      setPendingDispatch(taskId, tabId);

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
            state.pendingDispatches.delete(taskId);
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
          if (!isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq)) {
            const p = state.pendingDispatches.get(taskId);
            if (p && Number(p.tabId) === Number(tabId)) {
              state.pendingDispatches.delete(taskId);
            }
            return;
          }
          await setTabIntent(tabId, {
            taskId,
            mode,
            surface,
            port: targetPort,
            model,
            completed: false,
            ts: Date.now(),
          });
          if (!isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq)) {
            await markTabIntentFinished(tabId, taskId);
            if (state.claimedTaskTabs.get(taskId) === tabId) {
              state.claimedTaskTabs.delete(taskId);
            }
            const p = state.pendingDispatches.get(taskId);
            if (p && Number(p.tabId) === Number(tabId)) {
              state.pendingDispatches.delete(taskId);
            }
            return;
          }
          state.claimedTaskTabs.set(taskId, tabId);
          state.tabPorts.set(tabId, targetPort);
          state.taskPorts.set(taskId, targetPort);
          const prevSess = state.sessionsByTab.get(tabId) || {};
          const alreadyActiveForTask = prevSess.taskId === taskId && isSessionActive(prevSess);
          if (!alreadyActiveForTask) {
            setPendingDispatch(taskId, tabId);
          }
          state.sessionsByTab.set(tabId, {
            ...prevSess,
            taskId,
            mode,
            phase: alreadyActiveForTask ? prevSess.phase : "starting",
            modelName: prevSess.modelName || state.detectedModel || null,
            url: currentUrl || prevSess.url || null,
            port: targetPort,
            streamBytes: alreadyActiveForTask ? prevSess.streamBytes || 0 : 0,
            updatedAtMs: Date.now(),
          });
          await persistSessionsByTab(true);
          await recordBrowserTaskDispatched(taskId);
          return;
        }
      }

      // Fallback: content script not ready or tab on notebook.google.com / notebooklm.google.com — reuse SAME tab via tabs.update without stealing focus
      await registerDedicatedAcpTabId(tabId);
      if (!isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq)) {
        const p = state.pendingDispatches.get(taskId);
        if (p && Number(p.tabId) === Number(tabId)) {
          state.pendingDispatches.delete(taskId);
        }
        return;
      }
      await setTabIntent(tabId, {
        taskId,
        mode,
        surface,
        port: targetPort,
        model,
        completed: false,
        ts: Date.now(),
      });
      if (!isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq)) {
        await markTabIntentFinished(tabId, taskId);
        if (state.claimedTaskTabs.get(taskId) === tabId) {
          state.claimedTaskTabs.delete(taskId);
        }
        const p = state.pendingDispatches.get(taskId);
        if (p && Number(p.tabId) === Number(tabId)) {
          state.pendingDispatches.delete(taskId);
        }
        return;
      }
      state.claimedTaskTabs.set(taskId, tabId);
      state.tabPorts.set(tabId, targetPort);
      state.taskPorts.set(taskId, targetPort);
      setPendingDispatch(taskId, tabId);
      await chrome.tabs.update(tabId, { url });
      if (!isDispatchStillValid(taskId, tabId, dispatchStartSeq, dispatchStartTabSeq)) {
        await markTabIntentFinished(tabId, taskId);
        if (state.claimedTaskTabs.get(taskId) === tabId) {
          state.claimedTaskTabs.delete(taskId);
        }
        const p = state.pendingDispatches.get(taskId);
        if (p && Number(p.tabId) === Number(tabId)) {
          state.pendingDispatches.delete(taskId);
        }
        return;
      }
      const prevSess = state.sessionsByTab.get(tabId) || {};
      const alreadyActiveForTask = prevSess.taskId === taskId && isSessionActive(prevSess);
      state.sessionsByTab.set(tabId, {
        ...prevSess,
        taskId,
        mode,
        phase: alreadyActiveForTask ? prevSess.phase : "starting",
        modelName: prevSess.modelName || state.detectedModel || null,
        url,
        port: targetPort,
        streamBytes: alreadyActiveForTask ? prevSess.streamBytes || 0 : 0,
        updatedAtMs: Date.now(),
      });
      await persistSessionsByTab(true);
      await recordBrowserTaskDispatched(taskId);
      return;
    }

    // ONLY create a new tab when zero idle Gemini tabs exist AND pool size < maxConcurrentBrowserTasks
    const livePool = await getLiveDedicatedPoolTabs();
    if (livePool.length >= state.maxConcurrentBrowserTasks) {
      return;
    }
    if (!isDispatchStillValid(taskId, null, dispatchStartSeq)) {
      return;
    }

    const created = await chrome.tabs.create({ url, active: false });
    if (created && created.id != null) {
      const createdTabSeq = getTabTaskTerminalSeq(taskId, created.id);
      await registerDedicatedAcpTabId(created.id);
      if (!isDispatchStillValid(taskId, created.id, dispatchStartSeq, createdTabSeq)) {
        return;
      }
      await setTabIntent(created.id, {
        taskId,
        mode,
        surface,
        port: targetPort,
        model,
        completed: false,
        ts: Date.now(),
      });
      if (!isDispatchStillValid(taskId, created.id, dispatchStartSeq, createdTabSeq)) {
        await markTabIntentFinished(created.id, taskId);
        if (state.claimedTaskTabs.get(taskId) === created.id) {
          state.claimedTaskTabs.delete(taskId);
        }
        return;
      }
      state.claimedTaskTabs.set(taskId, created.id);
      state.tabPorts.set(created.id, targetPort);
      state.taskPorts.set(taskId, targetPort);
      setPendingDispatch(taskId, created.id);
      state.sessionsByTab.set(created.id, {
        taskId,
        mode,
        phase: "starting",
        modelName: state.detectedModel || null,
        url,
        port: targetPort,
        streamBytes: 0,
        updatedAtMs: Date.now(),
      });
      await persistSessionsByTab(true);
      await recordBrowserTaskDispatched(taskId);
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
  for (const tid of Array.from(state.signedInTabIds)) {
    if (!liveTabIds.has(tid)) {
      state.signedInTabIds.delete(tid);
    }
  }
  const hasVerifiedSignedInTab = tabs.some((t) => state.signedInTabIds.has(t.id));

  // Prune dead sessions & stale tab intents / tracking maps
  let intentsPruned = false;
  let sessionsPruned = false;
  for (const tabId of Array.from(state.sessionsByTab.keys())) {
    if (!liveTabIds.has(tabId)) {
      state.sessionsByTab.delete(tabId);
      state.tabPorts.delete(tabId);
      sessionsPruned = true;
    }
  }
  const now = Date.now();
  for (const [tabId, intent] of Array.from(state.tabIntents.entries())) {
    if (intent && intent.ts && now - intent.ts > TAB_INTENT_MAX_AGE_MS) {
      state.tabIntents.delete(tabId);
      intentsPruned = true;
    }
  }
  if (sessionsPruned) {
    await persistSessionsByTab(true);
  }
  if (intentsPruned) {
    await persistTabIntents();
  }
  pruneStaleTrackingMaps(now);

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
  let primaryServerTimeUnix = null;
  let sawGatewayCircuitBreaker = false;
  let maxGatewayCbUntilMs = 0;
  let maxGatewayCbClearedAtMs = 0;

  for (const port of targetPorts) {
    const activeSessions = [];
    for (const [tabId, sess] of state.sessionsByTab.entries()) {
      if (!sess || !sess.taskId) continue;
      if (!isSessionActive(sess)) continue;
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
      detected_plan: state.detectedPlan,
      signed_in_ready: hasVerifiedSignedInTab,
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

      // Sync max_browser_concurrency / max_concurrent_browser_tasks (hard-locked to 1)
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
        if (trimDedicatedAcpTabPool()) {
          await persistDedicatedAcpTabIds();
        }
      }

      const rawBudget =
        (res.data && res.data.browser_budget) ||
        (res.data && res.data.bridge && res.data.bridge.browser_budget) ||
        null;
      if (rawBudget && typeof rawBudget === "object") {
        await syncBrowserBudgetFromGateway(rawBudget);
      }
      syncExtensionVersionFromGateway(res.data);

      // Sync gateway circuit_breaker_until_unix cooldown state safely:
      // NEVER let a gateway reporting circuit_breaker_until_unix === 0 clear a local
      // chrome.storage.local breaker unless gateway.circuit_breaker_cleared_at_unix * 1000 >= Math.floor(local.triggeredAtMs / 1000) * 1000.
      const rawCbUnix =
        res.data && res.data.circuit_breaker_until_unix !== undefined
          ? res.data.circuit_breaker_until_unix
          : res.data &&
            res.data.bridge &&
            res.data.bridge.circuit_breaker_until_unix !== undefined
          ? res.data.bridge.circuit_breaker_until_unix
          : undefined;
      const rawCbClearedUnix =
        res.data && res.data.circuit_breaker_cleared_at_unix !== undefined
          ? res.data.circuit_breaker_cleared_at_unix
          : res.data &&
            res.data.bridge &&
            res.data.bridge.circuit_breaker_cleared_at_unix !== undefined
          ? res.data.bridge.circuit_breaker_cleared_at_unix
          : 0;
      if (typeof rawCbClearedUnix === "number" && Number.isFinite(rawCbClearedUnix) && rawCbClearedUnix > 0) {
        const clearedMs = rawCbClearedUnix > 1e12 ? rawCbClearedUnix : rawCbClearedUnix * 1000;
        if (clearedMs > maxGatewayCbClearedAtMs) {
          maxGatewayCbClearedAtMs = clearedMs;
        }
      }
      if (typeof rawCbUnix === "number" && Number.isFinite(rawCbUnix)) {
        sawGatewayCircuitBreaker = true;
        if (rawCbUnix > 0) {
          const cbUntilMs = rawCbUnix > 1e12 ? rawCbUnix : rawCbUnix * 1000;
          if (cbUntilMs > maxGatewayCbUntilMs) {
            maxGatewayCbUntilMs = cbUntilMs;
          }
          if (cbUntilMs > Date.now() && cbUntilMs > (state.circuitBreakerUntilMs || 0)) {
            const cbReason =
              (res.data && res.data.circuit_breaker_reason) ||
              (res.data && res.data.bridge && res.data.bridge.circuit_breaker_reason) ||
              state.circuitBreakerReason ||
              "Gateway unusual-traffic cooldown active";
            await setCircuitBreaker(cbUntilMs, cbReason, {
              triggeredAtMs: state.circuitBreakerTriggeredAtMs || Date.now(),
            });
          }
        }
      }

      // Process cancelled_tasks from heartbeat (never overwrite already-completed sessions as cancelled,
      // but still evict stale local sessions/claims/intents for completed tasks)
      const cancelled = (res.data && res.data.cancelled_tasks) || [];
      for (const item of cancelled) {
        const cid = typeof item === "string" ? item : item && (item.task_id || item.taskId);
        const cStatus =
          typeof item === "object" && item
            ? item.task_status || item.status || "cancelled"
            : "cancelled";
        if (!cid) continue;
        if (String(cStatus).toLowerCase() === "completed") {
          bumpTaskTerminalSeq(cid);
          const tabIds = findTabsOwningTask(cid);
          for (const tid of tabIds) {
            const sess = state.sessionsByTab.get(tid);
            if (sess && sess.taskId === cid) {
              state.sessionsByTab.delete(tid);
            }
            await markTabIntentFinished(tid, cid);
          }
          state.claimedTaskTabs.delete(cid);
          state.pendingDispatches.delete(cid);
          state.claimingTasks.delete(cid);
          state.taskPorts.delete(cid);
          if (state.handedOffTasks.delete(cid)) {
            await persistHandedOffTasks();
          }
          await persistSessionsByTab(true);
        } else {
          await notifyTaskCancelled(cid, cStatus);
        }
      }

      // Process pending_tasks from heartbeat
      const pending = (res.data && res.data.pending_tasks) || [];
      const serverTimeUnix = res.data && res.data.server_time_unix;
      if (
        typeof serverTimeUnix === "number" &&
        Number.isFinite(serverTimeUnix) &&
        serverTimeUnix > 0 &&
        (primaryServerTimeUnix == null || port === state.gatewayPort || port === options.port)
      ) {
        primaryServerTimeUnix = serverTimeUnix;
      }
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

  if (
    sawGatewayCircuitBreaker &&
    maxGatewayCbUntilMs === 0 &&
    state.circuitBreakerUntilMs > 0 &&
    maxGatewayCbClearedAtMs > 0 &&
    maxGatewayCbClearedAtMs >=
      Math.floor((state.circuitBreakerTriggeredAtMs || 0) / 1000) * 1000
  ) {
    await setCircuitBreaker(0, null, { resetStrikes: true });
  } else if (state.circuitBreakerUntilMs && Date.now() >= state.circuitBreakerUntilMs) {
    await setCircuitBreaker(0, null);
  }

  state.gatewayConnected = anyConnected;
  return {
    ok: anyConnected,
    port: primaryResponse ? primaryResponse.port : getPrimaryGatewayPort(),
    data: primaryResponse ? primaryResponse.data : null,
    serverTimeUnix: primaryServerTimeUnix,
    pendingTasks: aggregatedPending,
  };
}

function sendHeartbeat(options = {}) {
  const needsFollowUp = Boolean(
    options && (options.forceDiscover || options.port || options.forceMetaSync)
  );
  if (heartbeatInFlight) {
    if (!needsFollowUp) {
      return heartbeatInFlight;
    }
    heartbeatQueuedOptions = {
      ...(heartbeatQueuedOptions || {}),
      ...options,
      forceDiscover: Boolean(
        (heartbeatQueuedOptions && heartbeatQueuedOptions.forceDiscover) ||
          options.forceDiscover
      ),
      forceMetaSync: Boolean(
        (heartbeatQueuedOptions && heartbeatQueuedOptions.forceMetaSync) ||
          options.forceMetaSync
      ),
      port: options.port || (heartbeatQueuedOptions && heartbeatQueuedOptions.port) || undefined,
    };
    if (!heartbeatQueuedPromise) {
      heartbeatQueuedPromise = heartbeatInFlight
        .catch(() => null)
        .then(() => {
          const nextOpts = heartbeatQueuedOptions || {};
          heartbeatQueuedOptions = null;
          heartbeatQueuedPromise = null;
          return sendHeartbeat(nextOpts);
        });
    }
    return heartbeatQueuedPromise;
  }
  const p = sendHeartbeatInternal(options).finally(() => {
    if (heartbeatInFlight === p) {
      heartbeatInFlight = null;
    }
  });
  heartbeatInFlight = p;
  return p;
}

function triggerDebouncedMetaHeartbeat(port = null) {
  const targetPort = normalizePort(port) || getPrimaryGatewayPort();
  const now = Date.now();
  const elapsed = now - lastMetaSyncHeartbeatAtMs;
  if (!heartbeatInFlight && elapsed >= META_SYNC_HEARTBEAT_COOLDOWN_MS) {
    if (metaSyncHeartbeatTimer) {
      clearTimeout(metaSyncHeartbeatTimer);
      metaSyncHeartbeatTimer = null;
    }
    lastMetaSyncHeartbeatAtMs = now;
    return sendHeartbeat({ port: targetPort, forceMetaSync: true }).catch(() => null);
  }
  if (metaSyncHeartbeatTimer) {
    clearTimeout(metaSyncHeartbeatTimer);
  }
  const waitMs = Math.max(50, META_SYNC_HEARTBEAT_COOLDOWN_MS - elapsed);
  metaSyncHeartbeatTimer = setTimeout(() => {
    metaSyncHeartbeatTimer = null;
    lastMetaSyncHeartbeatAtMs = Date.now();
    sendHeartbeat({ port: targetPort, forceMetaSync: true }).catch(() => null);
  }, waitMs);
  return null;
}

// ── Tab Lifecycle Listeners (Capture Intent BEFORE SPA Hash Stripping) ──

chrome.tabs.onCreated.addListener((tab) => {
  (async () => {
    if (!tab || tab.id == null) return;
    await ensureSessionLoaded();
    const rawUrl = tab.pendingUrl || tab.url || "";
    const parsed = parseLaunchUrl(rawUrl);
    if (parsed) {
      if (parsed.taskId && state.cancelledTasks.has(parsed.taskId)) {
        return;
      }
      await setTabIntent(tab.id, { ...parsed, completed: false });
      return;
    }

    // Propagate tabIntent to child tabs via openerTabId STRICTLY for active notebook/notebooklm parent tabs
    if (tab.openerTabId != null && isGeminiOrGoogleAuthUrl(rawUrl)) {
      const parentIntent = state.tabIntents.get(tab.openerTabId);
      const parentSession = state.sessionsByTab.get(tab.openerTabId);
      const parentPhase = (parentSession && parentSession.phase) || "";
      const parentIsTerminal =
        TERMINAL_PHASES.has(parentPhase) || Boolean(parentIntent && parentIntent.completed);

      if (parentIntent && !parentIsTerminal) {
        const ageMs = Date.now() - (parentIntent.ts || 0);
        const parentMode = String(
          parentIntent.mode || (parentSession && parentSession.mode) || ""
        ).toLowerCase();
        const isNotebookParent =
          parentMode === "notebook" ||
          parentMode === "notebooklm" ||
          String(parentIntent.surface || "").toLowerCase().includes("notebook");
        const hasActiveTask = Boolean(parentIntent.taskId || (parentSession && parentSession.taskId));
        if (isNotebookParent && (hasActiveTask || ageMs < 180000)) {
          const inheritedTaskId =
            parentIntent.taskId || (parentSession && parentSession.taskId) || null;
          if (inheritedTaskId && state.cancelledTasks.has(inheritedTaskId)) {
            return;
          }
          const inheritedPort =
            normalizePort(parentIntent.port) ||
            state.tabPorts.get(tab.openerTabId) ||
            (inheritedTaskId && state.taskPorts.get(inheritedTaskId)) ||
            getPrimaryGatewayPort();

          await setTabIntent(tab.id, {
            taskId: inheritedTaskId,
            mode: parentIntent.mode || "notebook",
            surface: parentIntent.surface || "gemini_web_notebook",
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
            await persistHandedOffTasks();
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

    // Detect Google unusual-traffic / sorry / recaptcha / accounts.google.com sign-out or challenge redirect on any tracked ACP tab
    if (
      UNUSUAL_TRAFFIC_URL_RE.test(rawUrl) &&
      (state.dedicatedAcpTabIds.includes(tabId) ||
        state.sessionsByTab.has(tabId) ||
        state.tabIntents.has(tabId))
    ) {
      state.signedInTabIds.delete(tabId);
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
      const isDedicated = state.dedicatedAcpTabIds.includes(tabId);
      const isRoutineInitialSignIn =
        !isDedicated && !activeTaskId && isRoutineSignInUrl(rawUrl);
      const isSevere = !isRoutineInitialSignIn && SEVERE_ACCOUNT_URL_RE.test(rawUrl);
      const severity = isRoutineInitialSignIn
        ? "signin"
        : isSevere
        ? "severe"
        : "standard";
      const cooldownSecs = isSevere ? SEVERE_COOLDOWN_SECS : STANDARD_COOLDOWN_SECS;
      const reason = isRoutineInitialSignIn
        ? `Awaiting Google sign-in (${rawUrl}) — will resume automatically once signed in`
        : `Google account-safety / verification redirect detected (${severity}): ${rawUrl}`;
      if (
        !isCircuitBreakerActive() ||
        activeTaskId ||
        (isSevere && state.circuitBreakerSeverity !== "severe")
      ) {
        await triggerUnusualTrafficCircuitBreaker({
          tabId,
          taskId: activeTaskId,
          port: activePort,
          cooldownSecs,
          severity,
          reason,
        });
      }
      return;
    }

    const parsed = parseLaunchUrl(rawUrl);
    if (parsed) {
      if (parsed.taskId && state.cancelledTasks.has(parsed.taskId)) {
        return;
      }
      const existingIntent = state.tabIntents.get(tabId);
      if (
        existingIntent &&
        existingIntent.completed === true &&
        (!parsed.taskId || existingIntent.taskId === parsed.taskId)
      ) {
        return;
      }
      await setTabIntent(tabId, { ...parsed, completed: false });
      return;
    }

    // If the tab navigated away from Google / Gemini / Notebook entirely, clear inherited intent
    if (/^https?:\/\//i.test(rawUrl) && !isGeminiOrGoogleAuthUrl(rawUrl)) {
      state.signedInTabIds.delete(tabId);
      await deleteTabIntent(tabId);
    }
  })().catch(() => {});
});

chrome.tabs.onRemoved.addListener((tabId) => {
  (async () => {
    await ensureSessionLoaded();
    state.signedInTabIds.delete(tabId);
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

    const claimantFields = buildClaimantFields(taskId, tabId);

    for (const [pendingTid, entry] of state.pendingDispatches.entries()) {
      if (entry && Number(entry.tabId) === Number(tabId)) {
        bumpTaskTerminalSeq(pendingTid, tabId);
      }
    }
    if (taskId) {
      bumpTaskTerminalSeq(taskId, tabId);
    }

    const deletedSess = state.sessionsByTab.delete(tabId);
    state.tabPorts.delete(tabId);
    state.reservedTabIds.delete(tabId);
    clearPendingDispatchesForTab(tabId);
    if (taskId && state.claimingTasks.get(taskId) === tabId) {
      state.claimingTasks.delete(taskId);
    }
    if (deletedSess) {
      await persistSessionsByTab(true);
    }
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
            ...claimantFields,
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
    if (chrome.alarms && typeof chrome.alarms.get === "function") {
      let handled = false;
      const createIfMissing = (existing) => {
        if (handled) return;
        handled = true;
        if (!existing) {
          try {
            chrome.alarms.create("ap_bridge_heartbeat", { periodInMinutes: 0.5 });
          } catch (_) {}
        }
      };
      const maybePromise = chrome.alarms.get("ap_bridge_heartbeat", createIfMissing);
      if (maybePromise && typeof maybePromise.then === "function") {
        maybePromise.then(createIfMissing).catch(() => {});
      }
      return;
    }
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

async function maybeAutoRecoverSignInBreaker({
  tabId = null,
  tabUrl = null,
  port = null,
  signedInReady = false,
} = {}) {
  if (!signedInReady) return false;
  const url = String(tabUrl || "").trim();
  if (
    url &&
    (UNUSUAL_TRAFFIC_URL_RE.test(url) ||
      !/^https:\/\/(?:gemini|notebooklm|notebook)\.google\.com\//i.test(url))
  ) {
    return false;
  }
  if (tabId != null) {
    state.signedInTabIds.add(tabId);
  }
  if (!isCircuitBreakerActive()) {
    return false;
  }
  if (
    state.circuitBreakerSeverity !== "signin" &&
    !isRoutineSignInBreakerReason(state.circuitBreakerReason)
  ) {
    // NEVER auto-clear genuine abuse / CAPTCHA / unusual-traffic / account-lock breakers
    return false;
  }
  await setCircuitBreaker(0, null, { resetStrikes: true });
  const effectivePort = resolvePortForRequest({ port, tabId });
  const notifyPorts = new Set([effectivePort, ...getConnectedGatewayPorts()]);
  const clearBody = JSON.stringify({
    clear: true,
    auto_signin_recovery: true,
  });
  for (const gp of notifyPorts) {
    await gatewayFetch(
      "/workcell/api/bridge/cooldown",
      {
        method: "POST",
        body: clearBody,
        timeoutMs: HEARTBEAT_TIMEOUT_MS,
      },
      gp
    );
  }
  return true;
}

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
    // Restrict ports from tab/content senders to GATEWAY_PORT_POOL (18090..=18099) or user-saved gatewayPort.
    const isExtSender = isExtensionOriginSender(sender);
    const msgPort = isExtSender
      ? normalizePort(msg.port)
      : normalizeAllowedLaunchPort(msg.port);
    const safeMsgTaskId =
      msg.taskId != null ? normalizeMessageTaskId(msg.taskId) : null;
    if (msgPort) {
      if (tabId != null) state.tabPorts.set(tabId, msgPort);
      if (safeMsgTaskId) state.taskPorts.set(safeMsgTaskId, msgPort);
    }

    switch (msg.type) {
      case "AP_REGISTER_TAB": {
        const regIncomingModel =
          msg.modelName || msg.detectedModel || msg.detected_model || null;
        if (regIncomingModel) {
          ingestDetectedModel(regIncomingModel, tabId);
        }
        ingestDetectedPlan(msg.detectedPlan || msg.detected_plan);
        await persistTabMeta();
        const tabUrl = (sender && sender.tab && sender.tab.url) || msg.url || null;
        const regSignedInReady = Boolean(msg.signedInReady || msg.signed_in_ready);
        if (regSignedInReady) {
          await maybeAutoRecoverSignInBreaker({
            tabId,
            tabUrl,
            port: msgPort,
            signedInReady: true,
          });
        } else if (tabId != null && msg.signedInReady === false) {
          state.signedInTabIds.delete(tabId);
        }
        let storedIntent = tabId != null ? await getTabIntent(tabId) : null;

        // If message carries explicit launch params, persist/merge into tabIntent
        if (tabId != null && (safeMsgTaskId || msg.mode || msg.surface || msgPort)) {
          storedIntent = await setTabIntent(tabId, {
            taskId: safeMsgTaskId || (storedIntent && storedIntent.taskId) || null,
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
          taskId: safeMsgTaskId || (storedIntent && storedIntent.taskId),
          tabId,
        });

        const hb = await sendHeartbeat({ port: effectivePort });
        const pendingTasks = (hb && hb.pendingTasks) || [];
        const serverTimeUnix = hb && hb.serverTimeUnix;

        // Build assignedIntent from chrome.storage.session OR matched unclaimed queued pendingTasks
        let assignedIntent = null;
        if (storedIntent && !storedIntent.completed) {
          const isStale = storedIntent.ts && Date.now() - storedIntent.ts > 300000 && !storedIntent.taskId;
          const isCancelled = storedIntent.taskId && state.cancelledTasks.has(storedIntent.taskId);
          const conflictOwner = storedIntent.taskId
            ? await findConflictingTaskOwnerTab(storedIntent.taskId, tabId)
            : null;
          const otherActive = storedIntent.taskId
            ? await findAnyOtherActiveTaskOwner(storedIntent.taskId, tabId)
            : null;
          const gate = storedIntent.taskId
            ? canDispatchBrowserTaskNow(storedIntent.taskId, { tabId })
            : { allowed: !isCircuitBreakerActive() };
          if (
            gate.allowed &&
            !isStale &&
            !isCancelled &&
            conflictOwner == null &&
            otherActive == null &&
            (storedIntent.taskId || storedIntent.mode)
          ) {
            assignedIntent = { ...storedIntent };
          }
        }

        prunePendingDispatches();
        if (
          !isCircuitBreakerActive() &&
          !assignedIntent &&
          tabId != null &&
          pendingTasks.length > 0 &&
          activeRunningSessionCount() + countUnattachedPendingDispatches() + state.dispatchingCount <
            state.maxConcurrentBrowserTasks
        ) {
          // Reserve dispatchingCount synchronously BEFORE any await to enforce global max_concurrent=1
          state.dispatchingCount += 1;
          try {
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
              if (!canDispatchBrowserTaskNow(task.task_id, { tabId }).allowed) continue;
              // Re-check global concurrency post-await (excluding our own +1 reservation)
              if (
                activeRunningSessionCount() +
                  countUnattachedPendingDispatches() +
                  Math.max(0, state.dispatchingCount - 1) >=
                state.maxConcurrentBrowserTasks
              ) {
                break;
              }
              const otherActive = await findAnyOtherActiveTaskOwner(task.task_id, tabId);
              if (otherActive != null) break;

              const pendingEntry = state.pendingDispatches.get(task.task_id);
              if (pendingEntry && pendingEntry.tabId != null && pendingEntry.tabId !== tabId) {
                continue;
              }
              const owners = findTabsOwningTask(task.task_id, liveTabIds);
              if (owners.length > 0 && !owners.includes(tabId)) continue;

              const tMode = modeForSurface(task.surface, task.mode);
              const matchesTab =
                (isNotebookHost && tMode === "notebook") ||
                (isFreshGeminiLanding && owners.includes(tabId)) ||
                (isFreshGeminiLanding &&
                  owners.length === 0 &&
                  taskAgeMs(task, serverTimeUnix) >= QUEUED_TASK_OPEN_DELAY_MS);

              if (matchesTab) {
                const tPort = normalizeAllowedLaunchPort(task._gateway_port) || effectivePort;
                setPendingDispatch(task.task_id, tabId);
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
                setPendingDispatch(task.task_id, tabId);
                await recordBrowserTaskDispatched(task.task_id);
                break;
              }
            }
          } finally {
            state.dispatchingCount = Math.max(0, state.dispatchingCount - 1);
          }
        }

        const resolvedTaskId =
          safeMsgTaskId || (assignedIntent && assignedIntent.taskId) || null;
        const resolvedMode =
          msg.mode || (assignedIntent && assignedIntent.mode) || "chat";
        const resolvedPort = resolvePortForRequest({
          port: msgPort || (assignedIntent && assignedIntent.port),
          taskId: resolvedTaskId,
          tabId,
        });

        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          let nextPhase;
          if (resolvedTaskId) {
            const curActiveForTask = cur.taskId === resolvedTaskId && isSessionActive(cur);
            const msgPhaseNorm = String(msg.phase || "").trim().toLowerCase();
            if (curActiveForTask) {
              nextPhase = cur.phase;
            } else if (msgPhaseNorm && !TERMINAL_PHASES.has(msgPhaseNorm)) {
              nextPhase = msg.phase;
            } else {
              nextPhase = "starting";
            }
          } else {
            nextPhase = msg.phase || cur.phase || "standby";
          }
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: resolvedTaskId || cur.taskId || null,
            mode: resolvedMode || cur.mode || "chat",
            phase: nextPhase,
            modelName: choosePreferredModelName(
              cur.modelName,
              msg.modelName || msg.detectedModel || msg.detected_model || null
            ),
            url: tabUrl || cur.url || null,
            port: resolvedPort,
            streamBytes: resolvedTaskId && cur.taskId !== resolvedTaskId ? 0 : cur.streamBytes || 0,
            updatedAtMs: Date.now(),
          });
          await persistSessionsByTab(true);
          if (resolvedTaskId) {
            state.claimedTaskTabs.set(resolvedTaskId, tabId);
            state.taskPorts.set(resolvedTaskId, resolvedPort);
            setPendingDispatch(resolvedTaskId, tabId);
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

      case "AP_UPDATE_TAB_META": {
        const prevModel = state.detectedModel;
        const prevPlan = state.detectedPlan;
        const incomingModel =
          msg.modelName || msg.detectedModel || msg.detected_model || null;
        const incomingPlan =
          msg.detectedPlan !== undefined ? msg.detectedPlan : msg.detected_plan;

        if (incomingModel) {
          ingestDetectedModel(incomingModel, tabId);
        }
        ingestDetectedPlan(incomingPlan);

        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId);
          if (cur) {
            state.sessionsByTab.set(tabId, {
              ...cur,
              modelName: choosePreferredModelName(cur.modelName, incomingModel),
              url: (sender && sender.tab && sender.tab.url) || msg.url || cur.url || null,
            });
          }
        }

        const modelChanged = state.detectedModel !== prevModel;
        const planChanged = state.detectedPlan !== prevPlan;
        if (modelChanged || planChanged) {
          await persistTabMeta();
        }

        const metaUrl = (sender && sender.tab && sender.tab.url) || msg.url || null;
        const metaSignedInReady = Boolean(msg.signedInReady || msg.signed_in_ready);
        let autoRecovered = false;
        if (metaSignedInReady) {
          autoRecovered = await maybeAutoRecoverSignInBreaker({
            tabId,
            tabUrl: metaUrl,
            port: msgPort,
            signedInReady: true,
          });
        } else if (tabId != null && msg.signedInReady === false) {
          state.signedInTabIds.delete(tabId);
        }

        let heartbeatTriggered = false;
        if (
          autoRecovered ||
          planChanged ||
          (modelChanged && !isGenericDetectedModel(state.detectedModel))
        ) {
          const effectivePort = resolvePortForRequest({
            port: msgPort,
            tabId,
          });
          heartbeatTriggered = true;
          const hbPromise = triggerDebouncedMetaHeartbeat(effectivePort);
          if (hbPromise) {
            await hbPromise;
          }
        }

        sendResponse({
          ok: true,
          detectedModel: state.detectedModel,
          detectedPlan: state.detectedPlan,
          modelChanged,
          planChanged,
          autoRecovered,
          heartbeatTriggered,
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
          if (msg.taskId) {
            bumpTaskTerminalSeq(msg.taskId, tabId);
          }
          state.sessionsByTab.delete(tabId);
          await persistSessionsByTab(true);
          clearPendingDispatchesForTab(tabId);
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
        ingestDetectedPlan(msg.detectedPlan || msg.detected_plan);
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });

        // Enforce persistent circuit breaker + sliding-window budget/pacing before claiming
        const dispatchGate = canDispatchBrowserTaskNow(msg.taskId, { tabId });
        if (!dispatchGate.allowed) {
          if (msg.taskId) {
            bumpTaskTerminalSeq(msg.taskId, tabId);
          }
          sendResponse({
            ok: false,
            rate_limited: true,
            budget_blocked: true,
            circuit_breaker_open: dispatchGate.reason === "circuit_breaker",
            reason: dispatchGate.reason,
            retryAfterMs: dispatchGate.retryAfterMs,
            budget: dispatchGate.budget,
            error: dispatchGate.message || "browser dispatch paused by safety budget/breaker",
            port,
          });
          return;
        }

        // Local duplicate-claim conflict rejection before hitting gateway
        if (msg.taskId) {
          const conflictTabId = await findConflictingTaskOwnerTab(msg.taskId, tabId);
          if (conflictTabId != null) {
            bumpTaskTerminalSeq(msg.taskId, tabId);
            sendResponse({
              ok: false,
              already_claimed: true,
              conflict: true,
              ownerTabId: conflictTabId,
              error: `Task ${msg.taskId} is already claimed by live tab ${conflictTabId}`,
              port,
            });
            return;
          }
        }

        // Hard-locked global max_concurrent=1 enforcement across ALL distinct tasks & tabs
        const otherActive = await findAnyOtherActiveTaskOwner(msg.taskId || null, tabId);
        if (otherActive != null) {
          if (msg.taskId) {
            bumpTaskTerminalSeq(msg.taskId, tabId);
          }
          sendResponse({
            ok: false,
            concurrency_blocked: true,
            budget_blocked: true,
            conflict: true,
            activeTaskId: otherActive.taskId,
            ownerTabId: otherActive.tabId,
            error: `Browser ACP max_concurrent=1: task ${otherActive.taskId} is already active on live tab ${otherActive.tabId}`,
            port,
          });
          return;
        }

        // Re-check synchronous claimingTasks lock after async live-tab checks (same OR other task!)
        const handoffParentTab =
          msg.taskId && tabId != null ? getHandoffFromTabId(msg.taskId, tabId) : null;
        for (const [claimingTid, ownerTabId] of state.claimingTasks.entries()) {
          const isSameSelf =
            claimingTid === msg.taskId &&
            (Number(ownerTabId) === Number(tabId) ||
              (handoffParentTab != null && Number(ownerTabId) === Number(handoffParentTab)));
          if (isSameSelf) continue;
          if (msg.taskId) {
            bumpTaskTerminalSeq(msg.taskId, tabId);
          }
          sendResponse({
            ok: false,
            already_claimed: claimingTid === msg.taskId,
            concurrency_blocked: claimingTid !== msg.taskId,
            budget_blocked: claimingTid !== msg.taskId,
            conflict: true,
            activeTaskId: claimingTid,
            ownerTabId,
            error:
              claimingTid === msg.taskId
                ? `Task ${msg.taskId} claim is already in flight on tab ${ownerTabId}`
                : `Browser ACP max_concurrent=1: claim for ${claimingTid} is already in flight on tab ${ownerTabId}`,
            port,
          });
          return;
        }

        if (msg.taskId && tabId != null) {
          state.claimingTasks.set(msg.taskId, tabId);
        }

        const prevClaimedOwner = msg.taskId ? state.claimedTaskTabs.get(msg.taskId) : undefined;
        const prevSession = tabId != null ? state.sessionsByTab.get(tabId) : undefined;
        const claimantFields = buildClaimantFields(msg.taskId, tabId);

        try {
          const claimIncomingModel =
            msg.modelName || msg.detectedModel || msg.detected_model || null;
          if (claimIncomingModel) ingestDetectedModel(claimIncomingModel, tabId);
          ingestDetectedPlan(msg.detectedPlan || msg.detected_plan);
          const effectiveClaimModelName =
            choosePreferredModelName(
              prevSession && prevSession.modelName,
              claimIncomingModel
            ) ||
            state.detectedModel ||
            null;
          if (tabId != null && msg.taskId) {
            await registerDedicatedAcpTabId(tabId);
            state.claimedTaskTabs.set(msg.taskId, tabId);
            state.tabPorts.set(tabId, port);
            state.taskPorts.set(msg.taskId, port);
            state.sessionsByTab.set(tabId, {
              taskId: msg.taskId,
              mode: msg.mode || "task",
              phase: "claiming",
              modelName: effectiveClaimModelName,
              url: (sender && sender.tab && sender.tab.url) || null,
              port,
              streamBytes: 0,
              updatedAtMs: Date.now(),
            });
            await persistSessionsByTab(true);
          }
          await persistTabMeta();
          const res = await gatewayFetch(
            "/workcell/api/claim",
            {
              method: "POST",
              body: JSON.stringify({
                task_id: msg.taskId,
                mode: msg.mode,
                model_id: msg.modelId || null,
                model_name: effectiveClaimModelName,
                detected_model: state.detectedModel,
                detected_plan: state.detectedPlan,
                tab_url: (sender && sender.tab && sender.tab.url) || null,
                ...claimantFields,
              }),
              timeoutMs: MCP_TIMEOUT_MS,
            },
            port
          );

          const dataObj = res.data && typeof res.data === "object" ? res.data : {};
          const isClaimSuccess = Boolean(res.ok && dataObj.ok !== false);
          const isConflict = Boolean(
            res.status === 409 ||
              dataObj.already_claimed === true ||
              dataObj.conflict === true
          );

          if (!isClaimSuccess) {
            if (msg.taskId) {
              bumpTaskTerminalSeq(msg.taskId, tabId);
            }
            if (tabId != null && msg.taskId) {
              if (state.claimedTaskTabs.get(msg.taskId) === tabId) {
                if (prevClaimedOwner != null && prevClaimedOwner !== tabId) {
                  state.claimedTaskTabs.set(msg.taskId, prevClaimedOwner);
                } else {
                  state.claimedTaskTabs.delete(msg.taskId);
                }
              }
              const curSess = state.sessionsByTab.get(tabId);
              if (curSess && curSess.taskId === msg.taskId) {
                if (prevSession && prevSession.taskId !== msg.taskId && isSessionActive(prevSession)) {
                  state.sessionsByTab.set(tabId, prevSession);
                } else {
                  state.sessionsByTab.delete(tabId);
                }
              }
              const pending = state.pendingDispatches.get(msg.taskId);
              if (pending && pending.tabId === tabId) {
                state.pendingDispatches.delete(msg.taskId);
              }
              if (isConflict) {
                await markTabIntentFinished(tabId, msg.taskId);
              }
              await persistSessionsByTab(true);
            }
            sendResponse({
              ...dataObj,
              ok: false,
              status: res.status,
              already_claimed: Boolean(isConflict || dataObj.already_claimed),
              conflict: Boolean(isConflict || dataObj.conflict),
              error: res.error || dataObj.error || "failed to claim delegated task",
              port,
            });
            return;
          }

          if (tabId != null && msg.taskId) {
            const existingIntent = state.tabIntents.get(tabId) || {};
            await setTabIntent(tabId, {
              taskId: msg.taskId,
              mode: msg.mode || existingIntent.mode || "task",
              surface: msg.surface || existingIntent.surface || null,
              port,
              model: msg.model || existingIntent.model || null,
              completed: false,
              ts: Date.now(),
            });
            state.pendingDispatches.delete(msg.taskId);
            const fromTabId = getHandoffFromTabId(msg.taskId, tabId);
            if (fromTabId != null && fromTabId !== tabId) {
              const fromSess = state.sessionsByTab.get(fromTabId);
              if (fromSess && fromSess.taskId === msg.taskId) {
                state.sessionsByTab.delete(fromTabId);
              }
            }
            await persistSessionsByTab(true);
            await recordBrowserTaskDispatched(msg.taskId);
          }
          sendResponse({ ...dataObj, ok: true, port });
          return;
        } finally {
          if (msg.taskId && state.claimingTasks.get(msg.taskId) === tabId) {
            state.claimingTasks.delete(msg.taskId);
          }
        }
      }

      case "AP_STREAM_CHUNK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        const prevModel = state.detectedModel;
        const prevPlan = state.detectedPlan;
        const streamIncomingModel =
          msg.modelName || msg.detectedModel || msg.detected_model || null;
        if (streamIncomingModel) ingestDetectedModel(streamIncomingModel, tabId);
        ingestDetectedPlan(msg.detectedPlan || msg.detected_plan);
        const metaChanged =
          state.detectedModel !== prevModel || state.detectedPlan !== prevPlan;
        if (metaChanged) {
          await persistTabMeta();
        }
        let effectiveStreamModelName =
          choosePreferredModelName(
            tabId != null ? state.sessionsByTab.get(tabId)?.modelName : null,
            streamIncomingModel
          ) ||
          state.detectedModel ||
          null;
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId) || {};
          const nextPhase = msg.phase || "streaming";
          const phaseOrTaskChanged =
            cur.taskId !== (msg.taskId || cur.taskId) || cur.phase !== nextPhase;
          effectiveStreamModelName = choosePreferredModelName(
            cur.modelName,
            streamIncomingModel
          );
          state.sessionsByTab.set(tabId, {
            ...cur,
            taskId: msg.taskId || cur.taskId,
            phase: nextPhase,
            modelName: effectiveStreamModelName,
            port,
            streamBytes: msg.streamBytes || cur.streamBytes || 0,
            updatedAtMs: Date.now(),
          });
          await persistSessionsByTab(phaseOrTaskChanged);
        }
        const streamBody = {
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
          model_name: effectiveStreamModelName || msg.modelName || null,
          phase: msg.phase || "streaming",
          ...buildClaimantFields(msg.taskId, tabId),
        };
        if (state.detectedModel) {
          streamBody.detected_model = state.detectedModel;
        }
        if (state.detectedPlan) {
          streamBody.detected_plan = state.detectedPlan;
        }
        const res = await gatewayFetch(
          "/workcell/api/stream",
          {
            method: "POST",
            body: JSON.stringify(streamBody),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        if (res.data && isAbortResponse(res.data)) {
          const cancelStatus =
            (res.data && (res.data.task_status || res.data.status)) || "cancelled";
          const isCancelled =
            String(cancelStatus).toLowerCase() === "cancelled" ||
            String(cancelStatus).toLowerCase() === "aborted";
          await notifyTaskCancelled(msg.taskId, cancelStatus);
          sendResponse({
            ...res.data,
            abort: true,
            cancelled: isCancelled,
            status: cancelStatus,
            task_status: cancelStatus,
          });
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
            updatedAtMs: Date.now(),
          });
          await persistSessionsByTab(true);
        }
        const res = await gatewayFetch(
          "/workcell/api/acp-tool",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              tool: msg.tool,
              arguments: msg.arguments || {},
              ...buildClaimantFields(msg.taskId, tabId),
            }),
            timeoutMs: MCP_TIMEOUT_MS,
          },
          port
        );
        if (res.data && isAbortResponse(res.data)) {
          const cancelStatus =
            (res.data && (res.data.task_status || res.data.status)) || "cancelled";
          const isCancelled =
            String(cancelStatus).toLowerCase() === "cancelled" ||
            String(cancelStatus).toLowerCase() === "aborted";
          await notifyTaskCancelled(msg.taskId, cancelStatus);
          sendResponse({
            ...res.data,
            abort: true,
            cancelled: isCancelled,
            status: cancelStatus,
            task_status: cancelStatus,
          });
          return;
        }
        if (msg.tool === "personas_complete_task" && res.ok && res.data && res.data.ok) {
          if (msg.taskId) {
            bumpTaskTerminalSeq(msg.taskId);
          }
          await markTabIntentFinished(tabId, msg.taskId);
          if (msg.taskId) {
            state.claimedTaskTabs.delete(msg.taskId);
            state.pendingDispatches.delete(msg.taskId);
            state.taskPorts.delete(msg.taskId);
            if (state.handedOffTasks.delete(msg.taskId)) {
              await persistHandedOffTasks();
            }
          }
          if (tabId != null) {
            state.sessionsByTab.delete(tabId);
            await persistSessionsByTab(true);
            clearPendingDispatchesForTab(tabId);
          }
          await recordBrowserTaskFinished(msg.taskId);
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
        if (res.data && isAbortResponse(res.data)) {
          const cancelStatus =
            (res.data && (res.data.task_status || res.data.status)) || "cancelled";
          const isCancelled =
            String(cancelStatus).toLowerCase() === "cancelled" ||
            String(cancelStatus).toLowerCase() === "aborted";
          await notifyTaskCancelled(msg.taskId, cancelStatus);
          sendResponse({
            ...res.data,
            abort: true,
            cancelled: isCancelled,
            status: cancelStatus,
            task_status: cancelStatus,
          });
          return;
        }
        sendResponse(res.ok ? res.data : { ok: false, error: res.error });
        return;
      }

      case "AP_COMPLETE_TASK": {
        const port = resolvePortForRequest({
          port: msgPort,
          taskId: msg.taskId,
          tabId,
        });
        if (msg.taskId) {
          bumpTaskTerminalSeq(msg.taskId);
        }
        const claimantFields = buildClaimantFields(msg.taskId, tabId);
        if (tabId != null) {
          state.sessionsByTab.delete(tabId);
          await persistSessionsByTab(true);
          clearPendingDispatchesForTab(tabId);
        }
        await markTabIntentFinished(tabId, msg.taskId);
        if (msg.taskId) {
          state.claimedTaskTabs.delete(msg.taskId);
          state.pendingDispatches.delete(msg.taskId);
          state.taskPorts.delete(msg.taskId);
          if (state.handedOffTasks.delete(msg.taskId)) {
            await persistHandedOffTasks();
          }
        }
        await recordBrowserTaskFinished(msg.taskId);
        const res = await gatewayFetch(
          "/workcell/api/complete",
          {
            method: "POST",
            body: JSON.stringify({
              task_id: msg.taskId,
              summary: msg.summary || "",
              artifacts: msg.artifacts || [],
              ...claimantFields,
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
        if (msg.taskId) {
          bumpTaskTerminalSeq(msg.taskId);
        }
        const claimantFields = buildClaimantFields(msg.taskId, tabId);
        if (tabId != null) {
          state.sessionsByTab.delete(tabId);
          await persistSessionsByTab(true);
          clearPendingDispatchesForTab(tabId);
        }
        await markTabIntentFinished(tabId, msg.taskId);
        if (msg.taskId) {
          if (tabId == null || state.claimedTaskTabs.get(msg.taskId) === tabId) {
            state.claimedTaskTabs.delete(msg.taskId);
          }
          const pending = state.pendingDispatches.get(msg.taskId);
          if (pending && (tabId == null || pending.tabId === tabId)) {
            state.pendingDispatches.delete(msg.taskId);
          }
          state.taskPorts.delete(msg.taskId);
          if (state.handedOffTasks.delete(msg.taskId)) {
            await persistHandedOffTasks();
          }
        }
        const reason = String(msg.error || msg.reason || "Gemini browser ACP task failed");
        const failBody = {
          task_id: msg.taskId,
          error: reason,
          reason,
          ...claimantFields,
        };
        if (msg.timedOut) {
          failBody.timed_out = true;
        }
        if (msg.timeoutKind) {
          failBody.timeout_kind = String(msg.timeoutKind);
        }
        if (typeof msg.partialOutput === "string" && msg.partialOutput.trim().length > 0) {
          failBody.partial_output = msg.partialOutput.trim().slice(0, 32000);
        }
        if (msg.unusualTraffic) {
          failBody.unusual_traffic = true;
          if (Number(msg.cooldownSecs) > 0) {
            failBody.cooldown_secs = Math.floor(Number(msg.cooldownSecs));
          }
        }
        await recordBrowserTaskFinished(msg.taskId);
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

      case "AP_TASK_FINISHED": {
        const finishedTaskId = msg.taskId || null;
        if (finishedTaskId) {
          bumpTaskTerminalSeq(finishedTaskId, tabId);
        }
        if (tabId != null) {
          const cur = state.sessionsByTab.get(tabId);
          if (!finishedTaskId || !cur || !cur.taskId || cur.taskId === finishedTaskId) {
            state.sessionsByTab.delete(tabId);
            await persistSessionsByTab(true);
          }
          clearPendingDispatchesForTab(tabId);
          await markTabIntentFinished(tabId, finishedTaskId);
        }
        if (finishedTaskId) {
          if (tabId == null || state.claimedTaskTabs.get(finishedTaskId) === tabId) {
            state.claimedTaskTabs.delete(finishedTaskId);
          }
          const pending = state.pendingDispatches.get(finishedTaskId);
          if (pending && (tabId == null || pending.tabId === tabId)) {
            state.pendingDispatches.delete(finishedTaskId);
          }
          if (tabId == null || state.claimingTasks.get(finishedTaskId) === tabId) {
            state.claimingTasks.delete(finishedTaskId);
          }
          if (!msg.handedOff && !msg.conflict) {
            state.taskPorts.delete(finishedTaskId);
            if (state.handedOffTasks.delete(finishedTaskId)) {
              await persistHandedOffTasks();
            }
          }
        }
        if (!msg.conflict && !msg.handedOff && !msg.budgetBlocked && finishedTaskId) {
          await recordBrowserTaskFinished(finishedTaskId);
        }
        sendResponse({ ok: true });
        return;
      }

      case "AP_UNUSUAL_TRAFFIC": {
        const result = await triggerUnusualTrafficCircuitBreaker({
          tabId,
          taskId: msg.taskId || null,
          port: msgPort,
          cooldownSecs: msg.cooldownSecs || null,
          severity: msg.severity || null,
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
        const cbActive = isCircuitBreakerActive();
        const budget = getBrowserBudgetStatus();
        sendResponse({
          ok: true,
          gatewayConnected: state.gatewayConnected,
          gatewayPort: getPrimaryGatewayPort(),
          configuredPort: state.gatewayPort,
          connectedGateways: gateways,
          detectedModel: state.detectedModel,
          detectedPlan: state.detectedPlan,
          extensionVersion: EXTENSION_VERSION,
          expectedExtensionVersion: state.expectedExtensionVersion || null,
          extensionOutdated: Boolean(state.extensionOutdated),
          activeGeminiTabs: tabs.length,
          dedicatedAcpTabIds: state.dedicatedAcpTabIds.slice(),
          maxConcurrentBrowserTasks: state.maxConcurrentBrowserTasks,
          activeRunningSessions: activeRunningSessionCount(),
          circuitBreakerUntilMs: cbActive ? state.circuitBreakerUntilMs : 0,
          circuitBreakerReason: cbActive ? state.circuitBreakerReason : null,
          circuitBreakerSeverity: cbActive ? state.circuitBreakerSeverity : null,
          circuitBreakerAutoRecoverable:
            cbActive &&
            (state.circuitBreakerSeverity === "signin" ||
              isRoutineSignInBreakerReason(state.circuitBreakerReason)),
          circuitBreakerTriggeredAtMs: cbActive ? state.circuitBreakerTriggeredAtMs : 0,
          signedInReady: state.signedInTabIds.size > 0,
          budget,
          sessions: Array.from(state.sessionsByTab.values()),
        });
        return;
      }

      case "AP_SET_PORT": {
        if (!isExtSender) {
          sendResponse({ ok: false, error: "unauthorized sender" });
          return;
        }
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
        if (!isExtSender) {
          sendResponse({ ok: false, error: "unauthorized sender" });
          return;
        }
        const mode = msg.mode || "task";
        const surface =
          mode === "chat"
            ? "gemini_web_chat"
            : mode === "notebook"
            ? "gemini_web_notebook"
            : mode === "agent"
            ? "gemini_web_agent"
            : "gemini_web_tasks";
        const port = normalizeAllowedLaunchPort(msg.port) || getPrimaryGatewayPort();
        const url = buildGeminiLaunchUrl(null, mode, surface, port, msg.model || null);
        const reusableTab = await findReusableGeminiTab();
        let targetTabId = null;
        let reused = false;
        if (reusableTab && reusableTab.id != null) {
          targetTabId = reusableTab.id;
          reused = true;
          await registerDedicatedAcpTabId(targetTabId);
          await setTabIntent(targetTabId, {
            taskId: null,
            mode,
            surface,
            port,
            model: msg.model || null,
            completed: false,
            ts: Date.now(),
          });
          await chrome.tabs.update(targetTabId, { url, active: true });
        } else {
          const created = await chrome.tabs.create({ url, active: true });
          if (created && created.id != null) {
            targetTabId = created.id;
            await registerDedicatedAcpTabId(targetTabId);
            await setTabIntent(targetTabId, {
              taskId: null,
              mode,
              surface,
              port,
              model: msg.model || null,
              completed: false,
              ts: Date.now(),
            });
          }
        }
        sendResponse({ ok: true, tabId: targetTabId, port, reused });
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

if (typeof globalThis !== "undefined" && globalThis.__AP_TEST_HOOKS__) {
  globalThis.__AP_TEST_HOOKS__.background = {
    state,
    EXTENSION_VERSION,
    TERMINAL_PHASES,
    BRIDGE_ID_STORAGE_KEY,
    TAB_META_STORAGE_KEY,
    SESSIONS_BY_TAB_STORAGE_KEY,
    CANCELLED_TASKS_STORAGE_KEY,
    HANDED_OFF_TASKS_STORAGE_KEY,
    CIRCUIT_BREAKER_LOCAL_STORAGE_KEY,
    BROWSER_BUDGET_LOCAL_STORAGE_KEY,
    MAX_BROWSER_CONCURRENCY,
    HARD_MIN_COOLDOWN_MS,
    HARD_MAX_HOURLY_CAP,
    HARD_MAX_DAILY_CAP,
    HARD_MIN_HOURLY_CAP,
    HARD_MIN_DAILY_CAP,
    DEFAULT_HOURLY_BUDGET_CAP,
    DEFAULT_DAILY_BUDGET_CAP,
    DEFAULT_MIN_COOLDOWN_MS,
    MAX_TASKS_PER_HOUR,
    MAX_TASKS_PER_DAY,
    MIN_INTER_TASK_COOLDOWN_MS,
    STANDARD_COOLDOWN_SECS,
    ESCALATED_SECOND_COOLDOWN_SECS,
    SEVERE_COOLDOWN_SECS,
    ESCALATING_COOLDOWN_SECS,
    VALID_AP_TASK_RE,
    ensurePersistentLocalStateLoaded,
    ensureSessionLoaded,
    isAllowedLaunchPort,
    normalizeAllowedLaunchPort,
    normalizeApTaskId,
    isExtensionOriginSender,
    parseLaunchUrl,
    pruneStaleTrackingMaps,
    persistSessionsByTab,
    findAnyOtherActiveTaskOwner,
    hasLiveActiveTabIntent,
    activeRunningSessionCount,
    isTabActivelyRunning,
    ensureHeartbeatAlarm,
    clampBrowserConcurrency,
    normalizePlanTier,
    isGenericDetectedModel,
    choosePreferredModelName,
    ingestDetectedModel,
    ingestDetectedPlan,
    triggerDebouncedMetaHeartbeat,
    clampHourlyBudgetCap,
    clampDailyBudgetCap,
    clampMinCooldownMs,
    syncBrowserBudgetFromGateway,
    isCircuitBreakerActive,
    isRoutineSignInUrl,
    isRoutineSignInBreakerReason,
    maybeAutoRecoverSignInBreaker,
    setCircuitBreaker,
    getBrowserBudgetStatus,
    canDispatchBrowserTaskNow,
    recordBrowserTaskDispatched,
    recordBrowserTaskFinished,
    isAbortResponse,
    probeGatewayPort,
    syncExtensionVersionFromGateway,
    sendHeartbeat,
    sendHeartbeatInternal,
    maybeOpenTabForQueuedTask,
    findReusableGeminiTab,
    registerDedicatedAcpTabId,
    trimDedicatedAcpTabPool,
    notifyTaskCancelled,
    triggerUnusualTrafficCircuitBreaker,
    buildClaimantFields,
    findConflictingTaskOwnerTab,
    isSessionActive,
    setTabIntent,
    markTabIntentFinished,
  };
}

// Initial wake-up discovery + heartbeat
ensureHeartbeatAlarm();
sendHeartbeat({ forceDiscover: true }).catch(() => {});
