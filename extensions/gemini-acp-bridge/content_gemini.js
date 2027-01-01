// AI-Personas Gemini Browser ACP Bridge — Content Script (document_idle)
// Runs inside https://gemini.google.com/*, https://notebooklm.google.com/*,
// and https://notebook.google.com/*.
// Launches Chat / Task / Agent / Notebook sessions, streams real-time thinking & tokens
// as ACP session updates to Persona Studio, and executes bidirectional <acp_call> MCP tools.

(function () {
  "use strict";
  if (window.__AP_GEMINI_ACP_BRIDGE_LOADED__) return;
  window.__AP_GEMINI_ACP_BRIDGE_LOADED__ = true;

  const MAX_ACP_TURNS = 8;
  const STREAM_INTERVAL_MS = 250;
  const TURN_SETTLE_MS = 2400;
  const TURN_IDLE_STALL_MS = 120000;
  const TURN_MAX_TOTAL_MS = 600000;
  const TURN_ACTIVE_EXTENSION_MS = 180000;
  const TURN_HARD_CAP_MS = 1200000;
  const STREAM_KEEPALIVE_INTERVAL_MS = 25000;
  const MODEL_DETECT_THROTTLE_MS = 5000;
  const SUBSTANTIAL_FALLBACK_MIN_CHARS = 1200;
  const SEND_POLL_TIMEOUT_MS = 4000;
  const LAUNCH_HASH_MAX_AGE_MS = 5 * 60 * 1000;
  const GATEWAY_PORT_MIN = 18090;
  const GATEWAY_PORT_MAX = 18099;
  const VALID_AP_TASK_RE = /^wc_[0-9a-fA-F]{8,32}$/;
  const UNUSUAL_TRAFFIC_STANDARD_COOLDOWN_SECS = 21600; // 6 hours
  const UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS = 86400; // 24 hours
  const UNUSUAL_TRAFFIC_HUD_MESSAGE =
    "PAUSED: Google ToS / account-safety / unusual traffic check detected — automated browser dispatch halted";
  const UNUSUAL_TRAFFIC_URL_RE =
    /\/sorry\b|recaptcha|challenge\/recaptcha|g\.co\/verifyaccount|accounts\.google\.com\/(?:.*?(?:challenge|disabled|locked|suspended|signin|servicelogin|interactivelogin|accountchooser|logout|signout|verify|recovery|rejected|denied|v3\/signin))/i;
  const SEVERE_ACCOUNT_URL_RE =
    /g\.co\/verifyaccount|accounts\.google\.com\/(?:.*?(?:disabled|locked|suspended|challenge|verify|rejected|denied))/i;
  const SEVERE_ACCOUNT_SAFETY_TEXT_RE =
    /account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|your\s+(?:google\s+)?account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|access\s+(?:to\s+gemini\s+)?(?:has\s+been\s+|is\s+)?(?:suspended|disabled|restricted)|you(?:'ve| have)\s+been\s+signed\s+out|signed\s+out\s+of\s+your\s+(?:google\s+)?account|sign\s+in\s+to\s+continue|please\s+sign\s+in\s+again|session\s+(?:has\s+)?expired|verify\s+your\s+identity|verify\s+your\s+account|verify\s+it(?:'s| is)\s+you|confirm\s+it(?:'s| is)\s+you|identity\s+verification|automated\s+(?:queries|requests|traffic|access|activity)|suspicious\s+activity|policy\s+violation|violat(?:ed|ing)\s+(?:our\s+|google(?:'s)?\s+)?(?:terms|policies|policy)|prohibited\s+use/i;
  const UNUSUAL_TRAFFIC_TEXT_RE =
    /our\s+systems\s+have\s+detected\s+unusual\s+traffic|unusual\s+traffic\s+from\s+your\s+computer|unusual\s+traffic|verify\s+you(?:'re| are)\s+human|verify\s+your\s+identity|verify\s+your\s+account|verify\s+it(?:'s| is)\s+you|confirm\s+it(?:'s| is)\s+you|identity\s+verification|you(?:'ve| have)\s+been\s+signed\s+out|signed\s+out\s+of\s+your\s+(?:google\s+)?account|sign\s+in\s+to\s+continue|please\s+sign\s+in\s+again|session\s+(?:has\s+)?expired|account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|your\s+(?:google\s+)?account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|access\s+(?:to\s+gemini\s+)?(?:has\s+been\s+|is\s+)?(?:suspended|disabled|restricted)|automated\s+(?:queries|requests|traffic|access|activity)|suspicious\s+activity|too\s+many\s+requests|you(?:'ve| have)\s+reached\s+your\s+(?:daily\s+|hourly\s+|message\s+|usage\s+)?limit|rate\s+limit(?:\s+exceeded)?|quota\s+(?:exceeded|limit|reached)|usage\s+limit(?:\s+reached)?|policy\s+violation|violat(?:ed|ing)\s+(?:our\s+|google(?:'s)?\s+)?(?:terms|policies|policy)|acceptable\s+use\s+policy|terms\s+of\s+service|updated\s+(?:our\s+)?(?:terms|policies)|privacy\s+policy\s+update/i;
  const SECURITY_OR_TOS_DIALOG_RE =
    /\b(?:terms(?:\s+of\s+service|\s+and\s+conditions)?|tos|privacy|policy|policies|consent|cookie(?:s)?|agree|verify|verification|captcha|recaptcha|unusual\s+(?:traffic|activity)|suspicious|sign\s*in|signed\s*out|log\s*in|account|suspended|disabled|locked|restricted|flagged|quota|limit|billing|upgrade|subscribe|subscription|payment)\b/i;
  const CANCEL_GENERATION_DIALOG_RE = /cancel\s+response\s+generation\??/i;
  const YES_CANCEL_BTN_RE = /^yes,?\s*cancel$/i;
  const UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR =
    "pre, code, user-query, #ap-browser-acp-hud, #ap-gemini-acp-hud, #ap-cdp-acp-hud";
  const UNUSUAL_TRAFFIC_INTERSTITIAL_SELECTOR = [
    '[role="alert"]',
    '[role="alertdialog"]',
    '[role="dialog"]',
    '[role="status"]',
    "mat-dialog-container",
    "snack-bar-container",
    ".mat-mdc-snack-bar-container",
    ".cdk-overlay-pane",
    "simple-snack-bar",
    "response-error",
    "model-response-error",
    ".error-container",
    ".error-message",
    ".rate-limit-banner",
    '[class*="error" i]',
    '[class*="toast" i]',
    '[class*="snackbar" i]',
    '[class*="banner" i]',
    '[class*="interstitial" i]',
    '[class*="captcha" i]',
    '[data-test-id*="error" i]',
    '[data-test-id*="toast" i]',
    '[data-test-id*="banner" i]',
    '[data-test-id*="limit" i]',
  ].join(", ");

  const ALLOWLISTED_ACP_TOOLS = new Set([
    "personas_claim_delegated_task",
    "personas_claim_task",
    "personas_consult_persona",
    "personas_poll_consultation",
    "personas_report_progress",
    "personas_complete_task",
    "personas_workspace_list",
    "personas_workspace_search",
    "personas_workspace_read",
  ]);

  const SIDEBAR_EXCLUDE_SELECTOR =
    "bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role='navigation']";
  const ISOLATED_SESSION_BOUNDARY =
    "[NEW ISOLATED WORKCELL SESSION — IGNORE ALL PRIOR CONVERSATION TURNS ABOVE]";
  const CLAIMED_RESUME_STORAGE_KEY = "__ap_claimed_resume";
  const FRESH_NAV_GUARD_STORAGE_KEY = "__ap_fresh_nav_guard";
  const CLAIMED_RESUME_MAX_AGE_MS = 60 * 1000;
  const FRESH_NAV_GUARD_MAX_AGE_MS = 20 * 1000;

  const expandedThoughtNodes = new WeakSet();

  const runtimeState = {
    taskId: null,
    mode: "task",
    surface: "gemini_web_tasks",
    port: null,
    model: null,
    phase: "standby",
    modelId: null,
    modelName: null,
    detectedPlan: null,
    signedInReady: false,
    streamBytes: 0,
    toolCallsCount: 0,
    mcpCalls: 0,
    runningTask: false,
    cancelled: false,
    cancelReason: null,
    timedOut: false,
    unusualTrafficTriggered: false,
    hudDeferred: false,
    logs: [],
  };

  function getEffectiveTurnIdleStallMs() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.turnIdleStallMs) > 0) {
      return Number(hooks.turnIdleStallMs);
    }
    if (hooks && Number(hooks.turnTimeoutMs) > 0) {
      return Number(hooks.turnTimeoutMs);
    }
    return TURN_IDLE_STALL_MS;
  }

  function getEffectiveTurnMaxTotalMs() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.turnMaxTotalMs) > 0) {
      return Number(hooks.turnMaxTotalMs);
    }
    if (hooks && !(Number(hooks.turnIdleStallMs) > 0) && Number(hooks.turnTimeoutMs) > 0) {
      return Number(hooks.turnTimeoutMs);
    }
    return TURN_MAX_TOTAL_MS;
  }

  function getEffectiveTurnHardCapMs(baseMaxTotalMs) {
    const base = Number(baseMaxTotalMs) > 0 ? Number(baseMaxTotalMs) : getEffectiveTurnMaxTotalMs();
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.turnHardCapMs) > 0) {
      return Math.max(base, Number(hooks.turnHardCapMs));
    }
    if (hooks && (Number(hooks.turnMaxTotalMs) > 0 || Number(hooks.turnTimeoutMs) > 0)) {
      return base;
    }
    return Math.max(base, TURN_HARD_CAP_MS);
  }

  function getEffectiveTurnActiveExtensionMs() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.turnActiveExtensionMs) > 0) {
      return Number(hooks.turnActiveExtensionMs);
    }
    return TURN_ACTIVE_EXTENSION_MS;
  }

  function getEffectiveStreamKeepaliveIntervalMs() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.streamKeepaliveIntervalMs) > 0) {
      return Number(hooks.streamKeepaliveIntervalMs);
    }
    return STREAM_KEEPALIVE_INTERVAL_MS;
  }

  function getEffectiveSubstantialFallbackMinChars() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.substantialFallbackMinChars) > 0) {
      return Number(hooks.substantialFallbackMinChars);
    }
    return SUBSTANTIAL_FALLBACK_MIN_CHARS;
  }

  function getEffectiveTurnSettleMs(isMultiStepMode) {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Number(hooks.turnSettleMs) > 0) {
      return Number(hooks.turnSettleMs);
    }
    return isMultiStepMode ? Math.max(TURN_SETTLE_MS, 7000) : TURN_SETTLE_MS;
  }

  function getEffectiveStreamIntervalMs() {
    if (
      typeof globalThis !== "undefined" &&
      globalThis.__AP_TEST_HOOKS__ &&
      Number(globalThis.__AP_TEST_HOOKS__.streamIntervalMs) > 0
    ) {
      return Number(globalThis.__AP_TEST_HOOKS__.streamIntervalMs);
    }
    return STREAM_INTERVAL_MS;
  }

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  async function interruptibleSleep(ms) {
    const deadline = Date.now() + Math.max(0, ms);
    while (Date.now() < deadline) {
      if (runtimeState.cancelled) return;
      const remaining = deadline - Date.now();
      await sleep(Math.min(200, Math.max(0, remaining)));
    }
  }

  function normalizePort(p) {
    const n = Number(p);
    return Number.isInteger(n) && n > 0 && n <= 65535 ? n : null;
  }

  function normalizeUrlPort(p) {
    if (p == null || String(p).trim() === "") return null;
    const n = Number(p);
    return Number.isInteger(n) && n >= GATEWAY_PORT_MIN && n <= GATEWAY_PORT_MAX
      ? n
      : null;
  }

  function normalizeApTaskId(raw) {
    if (raw == null) return null;
    const s = String(raw).trim();
    return VALID_AP_TASK_RE.test(s) ? s : null;
  }

  // ── Bootstrap & Launch Parameter Resolution ──

  function parseHashParams(hashOverride, searchOverride) {
    const rawHash =
      hashOverride !== undefined ? String(hashOverride || "") : window.location.hash || "";
    const rawSearch =
      searchOverride !== undefined ? String(searchOverride || "") : window.location.search || "";
    const hashParams = new URLSearchParams(rawHash.replace(/^#/, ""));
    const searchParams = new URLSearchParams(rawSearch.replace(/^\?/, ""));

    const pick = (key) => {
      const hv = hashParams.get(key);
      if (hv !== null && hv.trim() !== "") return hv.trim();
      const sv = searchParams.get(key);
      if (sv !== null && sv.trim() !== "") return sv.trim();
      return null;
    };

    const rawTask = pick("ap_task");
    const taskId = normalizeApTaskId(rawTask);
    if (rawTask !== null && !taskId) {
      return {
        taskId: null,
        mode: null,
        surface: null,
        port: null,
        model: null,
      };
    }
    const modeVal = pick("ap_mode");
    return {
      taskId,
      mode: modeVal ? modeVal.toLowerCase() : null,
      surface: pick("ap_surface"),
      port: normalizeUrlPort(pick("ap_port")),
      model: pick("ap_model"),
    };
  }

  function readSessionBootstrap() {
    try {
      const ts = Number(window.sessionStorage.getItem("__ap_launch_ts"));
      const ageMs = Date.now() - ts;
      if (!Number.isFinite(ts) || ts <= 0 || ageMs < 0 || ageMs > LAUNCH_HASH_MAX_AGE_MS) {
        return {};
      }
      const completedTask = window.sessionStorage.getItem("__ap_completed_task") || "";
      const rawHash = window.sessionStorage.getItem("__ap_launch_hash") || "";
      let parsed = rawHash ? parseHashParams(rawHash, "") : {};

      const rawJson = window.sessionStorage.getItem("__ap_launch_bootstrap");
      if (rawJson) {
        try {
          const obj = JSON.parse(rawJson);
          if (obj && typeof obj === "object") {
            parsed = {
              taskId: parsed.taskId || normalizeApTaskId(obj.taskId),
              mode: parsed.mode || (obj.mode ? String(obj.mode).toLowerCase() : null),
              surface: parsed.surface || obj.surface || null,
              port: normalizeUrlPort(parsed.port) || normalizeUrlPort(obj.port) || null,
              model: parsed.model || obj.model || null,
            };
          }
        } catch (_) {}
      }

      if (parsed.taskId && completedTask && parsed.taskId === completedTask) {
        return {};
      }
      return parsed;
    } catch (_) {
      return {};
    }
  }

  function clearSessionBootstrap(finishedTaskId) {
    try {
      if (finishedTaskId) {
        window.sessionStorage.setItem("__ap_completed_task", String(finishedTaskId));
      }
      window.sessionStorage.removeItem("__ap_launch_hash");
      window.sessionStorage.removeItem("__ap_launch_bootstrap");
      window.sessionStorage.removeItem("__ap_launch_ts");
      window.sessionStorage.removeItem(CLAIMED_RESUME_STORAGE_KEY);
      window.sessionStorage.removeItem(FRESH_NAV_GUARD_STORAGE_KEY);
    } catch (_) {}
  }

  function saveClaimedResumeForReload(taskId, claimData, meta = {}) {
    if (!taskId) return;
    try {
      const completedTask = window.sessionStorage.getItem("__ap_completed_task") || "";
      if (completedTask === String(taskId)) {
        window.sessionStorage.removeItem("__ap_completed_task");
      }
      const bootstrap = {
        taskId: String(taskId),
        mode: meta.mode || runtimeState.mode || "task",
        surface: meta.surface || runtimeState.surface || "gemini_web_tasks",
        port: normalizePort(meta.port) || runtimeState.port || null,
        model: meta.model || runtimeState.model || null,
        capturedAt: Date.now(),
      };
      window.sessionStorage.setItem("__ap_launch_bootstrap", JSON.stringify(bootstrap));
      window.sessionStorage.setItem("__ap_launch_ts", String(Date.now()));
      if (claimData && typeof claimData === "object") {
        window.sessionStorage.setItem(
          CLAIMED_RESUME_STORAGE_KEY,
          JSON.stringify({ taskId: String(taskId), claim: claimData, ts: Date.now() })
        );
      }
      window.sessionStorage.setItem(
        FRESH_NAV_GUARD_STORAGE_KEY,
        JSON.stringify({ taskId: String(taskId), ts: Date.now() })
      );
    } catch (_) {}
  }

  function consumeClaimedResume(taskId) {
    if (!taskId) return null;
    try {
      const raw = window.sessionStorage.getItem(CLAIMED_RESUME_STORAGE_KEY);
      if (!raw) return null;
      window.sessionStorage.removeItem(CLAIMED_RESUME_STORAGE_KEY);
      const parsed = JSON.parse(raw);
      if (
        parsed &&
        parsed.taskId === String(taskId) &&
        parsed.claim &&
        (!parsed.ts || Date.now() - Number(parsed.ts) <= CLAIMED_RESUME_MAX_AGE_MS)
      ) {
        return parsed.claim;
      }
    } catch (_) {}
    return null;
  }

  function hasRecentFreshNavGuard(taskId) {
    if (!taskId) return false;
    try {
      const raw = window.sessionStorage.getItem(FRESH_NAV_GUARD_STORAGE_KEY);
      if (!raw) return false;
      const parsed = JSON.parse(raw);
      return Boolean(
        parsed &&
          parsed.taskId === String(taskId) &&
          parsed.ts &&
          Date.now() - Number(parsed.ts) <= FRESH_NAV_GUARD_MAX_AGE_MS
      );
    } catch (_) {
      return false;
    }
  }

  function mergeLaunchSources(...sources) {
    const out = {
      taskId: null,
      mode: null,
      surface: null,
      port: null,
      model: null,
    };
    for (const src of sources) {
      if (!src || typeof src !== "object") continue;
      if (!out.taskId && src.taskId) out.taskId = String(src.taskId).trim();
      if (!out.mode && src.mode) out.mode = String(src.mode).trim().toLowerCase();
      if (!out.surface && src.surface) out.surface = String(src.surface).trim();
      if (!out.port && normalizePort(src.port)) out.port = normalizePort(src.port);
      if (!out.model && src.model) out.model = String(src.model).trim();
    }
    return out;
  }

  function sendBg(msg) {
    const payload =
      msg && typeof msg === "object"
        ? { ...msg, port: normalizePort(msg.port) || runtimeState.port || undefined }
        : msg;
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(payload, (resp) => {
          if (chrome.runtime.lastError) {
            resolve({ ok: false, error: chrome.runtime.lastError.message });
          } else {
            resolve(resp || { ok: false, error: "empty response" });
          }
        });
      } catch (err) {
        resolve({ ok: false, error: String(err) });
      }
    });
  }

  // ── Floating Live ACP HUD Pill ──
  let hudEl = null;
  let hudTextEl = null;
  let hudDotEl = null;
  let hudLogEl = null;

  function ensureHud() {
    if (runtimeState.hudDeferred) return;
    if (isSorryCaptchaOrSignInPage()) return;
    if (hudEl && document.body && document.body.contains(hudEl)) return;
    if (!document.body) return;
    hudEl = document.createElement("div");
    hudEl.id = "ap-gemini-acp-hud";
    Object.assign(hudEl.style, {
      position: "fixed",
      right: "16px",
      bottom: "16px",
      zIndex: "2147483640",
      fontFamily: "system-ui, -apple-system, Segoe UI, sans-serif",
      fontSize: "12px",
      lineHeight: "1.35",
      color: "#e6edf3",
      background: "rgba(15, 20, 29, 0.92)",
      border: "1px solid rgba(45, 212, 191, 0.45)",
      borderRadius: "12px",
      padding: "7px 11px",
      boxShadow: "0 8px 24px rgba(0, 0, 0, 0.35)",
      backdropFilter: "blur(8px)",
      maxWidth: "380px",
      cursor: "pointer",
      userSelect: "none",
    });

    const row = document.createElement("div");
    Object.assign(row.style, { display: "flex", alignItems: "center", gap: "8px" });

    hudDotEl = document.createElement("span");
    Object.assign(hudDotEl.style, {
      width: "8px",
      height: "8px",
      borderRadius: "999px",
      background: "#2dd4bf",
      flexShrink: "0",
    });

    hudTextEl = document.createElement("span");
    hudTextEl.textContent = "AI-Personas ACP · Connecting…";

    hudLogEl = document.createElement("pre");
    Object.assign(hudLogEl.style, {
      display: "none",
      margin: "8px 0 0",
      padding: "6px 8px",
      background: "rgba(9, 13, 20, 0.85)",
      borderRadius: "8px",
      fontSize: "11px",
      fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
      color: "#cbd5e1",
      maxHeight: "180px",
      overflowY: "auto",
      whiteSpace: "pre-wrap",
      wordBreak: "break-word",
    });

    row.appendChild(hudDotEl);
    row.appendChild(hudTextEl);
    hudEl.appendChild(row);
    hudEl.appendChild(hudLogEl);
    hudEl.addEventListener("click", () => {
      hudLogEl.style.display = hudLogEl.style.display === "none" ? "block" : "none";
    });
    document.body.appendChild(hudEl);
  }

  function hudLog(line) {
    const ts = new Date().toLocaleTimeString();
    runtimeState.logs.push(`[${ts}] ${line}`);
    if (runtimeState.logs.length > 50) runtimeState.logs.shift();
    updateHud();
  }

  function updateHud() {
    if (runtimeState.hudDeferred) return;
    ensureHud();
    if (!hudTextEl || !hudDotEl) return;
    const phaseColor =
      runtimeState.phase === "paused_cooldown"
        ? "#ef4444"
        : runtimeState.phase === "completed"
        ? "#4ade80"
        : runtimeState.phase === "error" || runtimeState.phase === "failed"
        ? "#f87171"
        : runtimeState.phase === "cancelled"
        ? "#fb923c"
        : runtimeState.runningTask
        ? "#2dd4bf"
        : "#fbbf24";
    hudDotEl.style.background = phaseColor;
    if (runtimeState.phase === "paused_cooldown") {
      hudTextEl.textContent = UNUSUAL_TRAFFIC_HUD_MESSAGE;
    } else {
      const tid = runtimeState.taskId ? ` · ${runtimeState.taskId}` : "";
      const mod = runtimeState.modelName ? ` · ${runtimeState.modelName}` : "";
      const stats =
        runtimeState.streamBytes > 0
          ? ` · ${runtimeState.streamBytes}B / ${runtimeState.toolCallsCount} MCP`
          : "";
      hudTextEl.textContent = `AI-Personas ACP (${runtimeState.mode})${tid} · ${runtimeState.phase}${mod}${stats}`;
    }
    if (hudLogEl) {
      hudLogEl.textContent =
        runtimeState.logs.join("\n") || "Standby — awaiting Persona Studio task.";
    }
  }

  // ── Unusual Traffic / Rate-Limit Detector (Never Clicks, Solves, Retries, or Bypasses) ──

  function extractSanitizedAlertText(el) {
    if (!el || !(el instanceof Element)) return "";
    try {
      const clone = el.cloneNode(true);
      const excluded = clone.querySelectorAll(UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR);
      for (let i = 0; i < excluded.length; i++) {
        excluded[i].remove();
      }
      return String(clone.textContent || "").replace(/\s+/g, " ").trim();
    } catch (_) {
      return String(el.textContent || "").replace(/\s+/g, " ").trim();
    }
  }

  function classifyTextSafetySeverity(text) {
    if (SEVERE_ACCOUNT_SAFETY_TEXT_RE.test(String(text || ""))) {
      return {
        severity: "severe",
        cooldownSecs: UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS,
      };
    }
    return {
      severity: "standard",
      cooldownSecs: UNUSUAL_TRAFFIC_STANDARD_COOLDOWN_SECS,
    };
  }

  function isSorryCaptchaOrSignInPage() {
    const href = String(window.location.href || "");
    if (UNUSUAL_TRAFFIC_URL_RE.test(href)) {
      return true;
    }
    try {
      const iframes = document.querySelectorAll(
        'iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]'
      );
      for (let i = 0; i < iframes.length; i++) {
        const frame = iframes[i];
        if (frame.closest(UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR)) continue;
        if (isVisible(frame, { requireInViewport: false })) {
          return true;
        }
      }
    } catch (_) {}
    return false;
  }

  function detectUnusualTrafficOrRateLimit(opts = {}) {
    const href = String(window.location.href || "");
    if (UNUSUAL_TRAFFIC_URL_RE.test(href)) {
      const isSevere = SEVERE_ACCOUNT_URL_RE.test(href);
      return {
        triggered: true,
        severity: isSevere ? "severe" : "standard",
        cooldownSecs: isSevere
          ? UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS
          : UNUSUAL_TRAFFIC_STANDARD_COOLDOWN_SECS,
        reason: `Google account-safety / verification URL detected (${href})`,
      };
    }

    if (opts.urlOnly) return null;

    // Check visible reCAPTCHA challenge iframes
    try {
      const iframes = document.querySelectorAll(
        'iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]'
      );
      for (let i = 0; i < iframes.length; i++) {
        const frame = iframes[i];
        if (frame.closest(UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR)) continue;
        if (isVisible(frame, { requireInViewport: false })) {
          return {
            triggered: true,
            severity: "standard",
            cooldownSecs: UNUSUAL_TRAFFIC_STANDARD_COOLDOWN_SECS,
            reason: "Google reCAPTCHA verification challenge detected",
          };
        }
      }
    } catch (_) {}

    // Check visible interstitial / dialog / alert / toast / error elements
    try {
      const candidates = document.querySelectorAll(UNUSUAL_TRAFFIC_INTERSTITIAL_SELECTOR);
      for (let i = 0; i < candidates.length; i++) {
        const el = candidates[i];
        if (el.matches(UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR)) continue;
        if (el.closest(UNUSUAL_TRAFFIC_EXCLUDED_SELECTOR)) continue;
        if (
          el.closest(".markdown") &&
          !el.matches(
            '[role="alert"], [role="alertdialog"], [role="dialog"], mat-dialog-container, snack-bar-container, .mat-mdc-snack-bar-container, response-error, model-response-error'
          )
        ) {
          continue;
        }
        if (!isVisible(el, { requireInViewport: false })) continue;
        const txt = extractSanitizedAlertText(el);
        if (!txt) continue;
        const match = txt.match(UNUSUAL_TRAFFIC_TEXT_RE);
        if (match) {
          const { severity, cooldownSecs } = classifyTextSafetySeverity(txt);
          return {
            triggered: true,
            severity,
            cooldownSecs,
            reason: `Google ToS / account-safety / rate-limit notice detected (${severity}): "${match[0]}"`,
          };
        }
      }
    } catch (_) {}

    // Full-page interstitial fallback ONLY when neither Gemini composer nor responses are present
    try {
      if (document.body && !findComposer() && getResponseNodes().length === 0) {
        const bodyText = extractSanitizedAlertText(document.body);
        if (bodyText) {
          const match = bodyText.match(UNUSUAL_TRAFFIC_TEXT_RE);
          if (match) {
            const { severity, cooldownSecs } = classifyTextSafetySeverity(bodyText);
            return {
              triggered: true,
              severity,
              cooldownSecs,
              reason: `Google ToS / account-safety / verification interstitial detected (${severity}): "${match[0]}"`,
            };
          }
        }
      }
    } catch (_) {}

    return null;
  }

  async function handleUnusualTrafficAbort(taskId, detection) {
    const severity =
      detection && detection.severity === "severe" ? "severe" : "standard";
    const cooldownSecs =
      Number(detection && detection.cooldownSecs) > 0
        ? Math.floor(Number(detection.cooldownSecs))
        : severity === "severe"
        ? UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS
        : UNUSUAL_TRAFFIC_STANDARD_COOLDOWN_SECS;
    const reason =
      (detection && detection.reason) ||
      "Google unusual traffic / verification detected";

    // Only attempt to stop generation on normal Gemini pages — NEVER click UI or inject HUD on /sorry, CAPTCHA, or sign-in pages
    const onBlockedPage = isSorryCaptchaOrSignInPage();
    if (!onBlockedPage) {
      await stopGenerationAndConfirm({ waitForModalMs: 1200 });
    }

    const alreadyTriggered = runtimeState.unusualTrafficTriggered;
    runtimeState.unusualTrafficTriggered = true;
    runtimeState.cancelled = true;
    runtimeState.cancelReason = "unusual_traffic";
    runtimeState.hudDeferred = onBlockedPage;
    runtimeState.phase = "paused_cooldown";
    if (!onBlockedPage) {
      ensureHud();
      hudLog(UNUSUAL_TRAFFIC_HUD_MESSAGE);
      hudLog(`Detail (${severity}, ${cooldownSecs}s): ${reason}`);
      updateHud();
    }
    clearSessionBootstrap(taskId || runtimeState.taskId);

    if (!alreadyTriggered) {
      await sendBg({
        type: "AP_UNUSUAL_TRAFFIC",
        taskId: taskId || runtimeState.taskId || null,
        port: runtimeState.port,
        cooldownSecs,
        severity,
        reason,
      });
    }
  }

  // ── Deep DOM Traversal, Visibility, & Icon-Stripped Label Helpers ──

  function isInsideHud(el) {
    if (!el || !(el instanceof Element)) return false;
    return el.id === "ap-gemini-acp-hud" || Boolean(el.closest("#ap-gemini-acp-hud"));
  }

  function deepQuerySelectorAll(selector, root = document) {
    const results = [];
    const seen = new Set();
    if (!root || !selector) return results;

    const visitedRoots = new Set();
    const queue = [root];
    let head = 0;

    while (head < queue.length) {
      const current = queue[head++];
      if (!current || visitedRoots.has(current)) continue;
      if (current instanceof Element && isInsideHud(current)) continue;
      visitedRoots.add(current);

      try {
        if (typeof current.querySelectorAll === "function") {
          const matches = current.querySelectorAll(selector);
          for (let i = 0; i < matches.length; i++) {
            const el = matches[i];
            if (!seen.has(el) && !isInsideHud(el)) {
              seen.add(el);
              results.push(el);
            }
          }
          // Walk descendants for open shadow roots
          const all = current.querySelectorAll("*");
          for (let i = 0; i < all.length; i++) {
            const node = all[i];
            if (node.id === "ap-gemini-acp-hud") continue;
            if (node.shadowRoot && !visitedRoots.has(node.shadowRoot)) {
              queue.push(node.shadowRoot);
            }
          }
        }
      } catch (_) {}

      if (current instanceof Element && current.shadowRoot && !visitedRoots.has(current.shadowRoot)) {
        queue.push(current.shadowRoot);
      }
    }

    return results;
  }

  function isVisible(el, opts = {}) {
    if (!el || !(el instanceof Element) || !el.isConnected) return false;
    if (isInsideHud(el)) return false;
    if (el.getAttribute("aria-hidden") === "true" || el.closest('[aria-hidden="true"]')) {
      return false;
    }
    if (el.inert === true || el.hasAttribute("inert") || el.closest("[inert]")) {
      return false;
    }
    const style = window.getComputedStyle(el);
    if (
      !style ||
      style.display === "none" ||
      style.visibility === "hidden" ||
      style.visibility === "collapse" ||
      parseFloat(style.opacity || "1") <= 0.01
    ) {
      return false;
    }
    const rect = el.getBoundingClientRect();
    if (rect.width <= 4 || rect.height <= 4) return false;

    const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
    const vh = window.innerHeight || document.documentElement.clientHeight || 800;

    if (opts.requireInViewport === false) {
      // Still reject off-screen collapsed drawers horizontally
      return rect.right > 0 && rect.left < vw;
    }
    return rect.right > 0 && rect.left < vw && rect.bottom > 0 && rect.top < vh;
  }

  function stripTrailingBadges(raw) {
    let s = String(raw || "").replace(/\s+/g, " ").trim();
    // Strip spaced trailing badges like "Agent NEW", "Task BETA"
    s = s.replace(/(?:\s+(?:NEW|BETA|PREVIEW|LABS|ALPHA))+\s*$/i, "").trim();
    // Strip concatenated uppercase badges like "AgentNEW" or "NotebookBETA"
    s = s.replace(/([a-z])(?:NEW|BETA|PREVIEW|LABS)\s*$/, "$1").trim();
    return s;
  }

  function cleanText(el) {
    if (!el || !(el instanceof Element)) return "";
    try {
      const clone = el.cloneNode(true);
      const noise = clone.querySelectorAll(
        'mat-icon, .google-symbols, .material-icons, .material-symbols-outlined, .material-symbols-rounded, svg, [aria-hidden="true"]'
      );
      for (let i = 0; i < noise.length; i++) {
        noise[i].remove();
      }
      return stripTrailingBadges(clone.textContent || "");
    } catch (_) {
      return stripTrailingBadges(el.innerText || el.textContent || "");
    }
  }

  function cleanLabel(el) {
    const txt = cleanText(el);
    if (txt) return txt;
    const aria =
      (el &&
        (el.getAttribute("aria-label") ||
          el.getAttribute("mattooltip") ||
          el.getAttribute("title"))) ||
      "";
    return stripTrailingBadges(aria);
  }

  function isControlActive(el) {
    if (!el || !(el instanceof Element)) return false;
    if (
      el.getAttribute("aria-pressed") === "true" ||
      el.getAttribute("aria-checked") === "true" ||
      el.getAttribute("aria-selected") === "true" ||
      el.getAttribute("aria-current") === "page" ||
      el.classList.contains("selected") ||
      el.classList.contains("active") ||
      el.classList.contains("mdc-chip--selected") ||
      el.classList.contains("mat-mdc-chip-selected") ||
      el.classList.contains("mat-button-toggle-checked")
    ) {
      return true;
    }
    const parentToggle = el.closest(
      'mat-button-toggle, mat-chip-option, [role="radio"], [role="tab"]'
    );
    if (parentToggle && parentToggle !== el) {
      if (
        parentToggle.classList.contains("mat-button-toggle-checked") ||
        parentToggle.classList.contains("selected") ||
        parentToggle.classList.contains("mdc-chip--selected") ||
        parentToggle.getAttribute("aria-selected") === "true" ||
        parentToggle.getAttribute("aria-checked") === "true"
      ) {
        return true;
      }
    }
    return false;
  }

  function isNotebookHost() {
    return /^notebook(?:lm)?\.google\.com$/i.test(window.location.hostname || "");
  }

  function normalizeGeminiBrandText(input) {
    if (input == null) return "";
    let raw = "";
    if (typeof input === "string") {
      raw = input;
    } else if (input instanceof Element) {
      try {
        const clone = input.cloneNode(true);
        const noise = clone.querySelectorAll(
          'mat-icon, .google-symbols, .material-icons, .material-symbols-outlined, .material-symbols-rounded, svg, [aria-hidden="true"]'
        );
        for (let i = 0; i < noise.length; i++) {
          noise[i].remove();
        }
        const parts = [];
        const walk = (node) => {
          if (!node) return;
          if (node.nodeType === 3) {
            const txt = String(node.nodeValue || "").replace(/\s+/g, " ").trim();
            if (txt) parts.push(txt);
            return;
          }
          const children = node.childNodes || [];
          for (let i = 0; i < children.length; i++) {
            walk(children[i]);
          }
        };
        walk(clone);
        raw = parts.join(" ");
      } catch (_) {
        raw = String(input.innerText || input.textContent || "");
      }
    } else {
      raw = String(input);
    }
    let s = stripTrailingBadges(raw);
    s = s
      .replace(
        /\b(gemini)(?=(?:carbon|neon|helium|hydrogen|ultra|pro|advanced|flash|thinking|fast|nano|lite)\b|\d+(?:\.\d+)?(?:\b|(?=(?:carbon|neon|helium|hydrogen|ultra|pro|advanced|flash|thinking|fast|nano|lite)\b)))/gi,
        "$1 "
      )
      .replace(
        /\b(gemini\s+\d+(?:\.\d+)?)(?=(?:carbon|neon|helium|hydrogen|ultra|pro|advanced|flash|thinking|fast|nano|lite)\b)/gi,
        "$1 "
      );
    return s.replace(/\s+/g, " ").trim();
  }

  function getElementAllLabelText(el) {
    if (!el || !(el instanceof Element)) return "";
    const candidates = [
      normalizeGeminiBrandText(el),
      normalizeGeminiBrandText(el.getAttribute("aria-label") || ""),
      normalizeGeminiBrandText(el.getAttribute("title") || ""),
      normalizeGeminiBrandText(el.getAttribute("mattooltip") || ""),
    ];
    const out = [];
    const seen = new Set();
    for (const part of candidates) {
      if (!part) continue;
      const key = part.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      out.push(part);
    }
    return out.join(" ").replace(/\s+/g, " ").trim();
  }

  // ── Gemini DOM Model & Read-Only Plan Tier Detection ──

  const GEMINI_FRONTIER_ULTRA_RE =
    /\bgemini(?:\s+\d+(?:\.\d+)?)?\s+(?:carbon|neon|hydrogen)\b/i;

  const MODEL_EXCLUDE_RE =
    /(?:upgrade|try |subscribe|sign in|log in|gemini advanced|get pro|get ultra|new chat|settings|help|activity|gem\b|feedback|share|send|more options|menu|account|notification)/i;

  const PLAN_UPSELL_EXCLUDE_RE =
    /\b(?:upgrade(?:\s+to)?|try\s+(?:gemini|google|ai|pro|ultra|advanced|for\s+free)|get\s+(?:gemini|google|ai|pro|ultra|advanced)|subscribe|subscription|free\s+trial|start\s+trial|unlock|switch\s+to|see\s+plans|compare\s+plans|view\s+plans|billing|buy\s+now|pricing|go\s+pro|go\s+ultra)\b/i;

  const PLAN_UPSELL_HREF_RE =
    /(?:one\.google\.com|\/(?:upgrade|subscriptions?|pricing|plans?|explore-plan|ai-plans?|gemini-advanced)\b|[?&](?:plan|upgrade|subscribe|utm_[^=]*=[^&]*(?:upgrade|upsell|promo)))/i;

  const PLAN_UPSELL_LINK_SELECTOR = [
    'a[href*="one.google.com" i]',
    'a[href*="upgrade" i]',
    'a[href*="gemini-advanced" i]',
    'a[href*="ai-plans" i]',
    'a[href*="explore-plan" i]',
    'a[href*="subscriptions" i]',
    'a[href*="pricing" i]',
  ].join(", ");

  // Excludes conversation/response prose, editable prompt bodies, chat history, HUD, and dialogs,
  // while permitting composer/top-bar chrome (input-area-v2, input-container, chat-window-content)
  // to be inspected passively for upsell CTAs, model pickers, and paid mode selector chips.
  const PLAN_NON_CHROME_EXCLUDE_SELECTOR = [
    "model-response",
    "user-query",
    "message-content",
    "response-container",
    "model-thoughts",
    "chat-message",
    ".conversation-turn",
    ".conversation-container",
    ".markdown",
    ".model-response-text",
    ".response-content",
    ".user-query-container",
    ".query-text",
    '[data-test-id*="model-response" i]',
    '[data-test-id*="user-query" i]',
    "[data-message-author-role]",
    "pre",
    "code",
    "immersive-panel",
    "deep-research-immersive-panel",
    "artifact-container",
    "labs-tailwind-doc-viewer",
    "rich-textarea",
    ".ql-editor",
    '[contenteditable="true"]',
    "textarea",
    "conversations-list",
    ".conversation-items-container",
    '[data-test-id*="conversation" i]',
    "#ap-gemini-acp-hud",
    "#ap-browser-acp-hud",
    "#ap-cdp-acp-hud",
    "mat-dialog-container",
    '[role="dialog"]',
    '[role="alertdialog"]',
    '[role="alert"]',
    "snack-bar-container",
    ".mat-mdc-snack-bar-container",
  ].join(", ");

  const PLAN_CONTENT_EXCLUDE_SELECTOR = [
    PLAN_NON_CHROME_EXCLUDE_SELECTOR,
    "input-area-v2",
    "input-container",
  ].join(", ");

  const PLAN_MODEL_SWITCHER_SELECTOR = [
    'button[aria-label*="model" i]',
    '[data-test-id*="model-selector" i]',
    '[data-test-id*="model-picker" i]',
    '[data-test-id*="bard-mode" i]',
    "bard-mode-switcher",
    "model-picker",
  ].join(", ");

  const PLAN_BADGE_SELECTORS = [
    "bard-logo",
    "pillbox",
    "upgrade-button",
    "subscription-badge",
    '[data-test-id*="bard-logo" i]',
    '[data-test-id*="logo" i]',
    '[data-test-id*="plan" i]',
    '[data-test-id*="tier" i]',
    '[data-test-id*="badge" i]',
    '[data-test-id*="pill" i]',
    '[data-test-id*="subscription" i]',
    '[data-test-id*="membership" i]',
    '[data-test-id*="gemini-advanced" i]',
    '[data-test-id*="ultra" i]',
    '[data-test-id*="pro-badge" i]',
    '[data-test-id*="upgrade" i]',
    '[data-test-id*="upsell" i]',
    '[class*="plan-badge" i]',
    '[class*="tier-badge" i]',
    '[class*="plan-pill" i]',
    '[class*="subscription" i]',
    '[class*="bard-logo" i]',
    '[class*="logo-pill" i]',
    '[class*="pillbox" i]',
    '[class*="badge" i]',
    '[class*="pill" i]',
    '[class*="logo" i]',
    '[class*="upgrade" i]',
    '[class*="upsell" i]',
    "header a",
    "header button",
    "header span",
    "header div",
    'header [role="button"]',
    "top-bar-actions a",
    "top-bar-actions button",
    "top-bar-actions span",
    "top-bar-actions div",
    'top-bar-actions [role="button"]',
    '[role="banner"] a',
    '[role="banner"] button',
    '[role="banner"] span',
    '[role="banner"] div',
    '[role="banner"] [role="button"]',
    "bard-sidenav a",
    "bard-sidenav button",
    "nav a",
    "nav button",
    'a[href*="one.google.com" i]',
    'a[href*="upgrade" i]',
    'a[href*="gemini-advanced" i]',
    'a[href*="ai-plans" i]',
    'a[href*="explore-plan" i]',
    'a[href*="subscriptions" i]',
  ];

  const PLAN_BADGE_PRIORITY = {
    ultra: 3,
    pro: 2,
    advanced: 1,
  };

  const PLAN_MODEL_VERSION_RE = /\b\d+\.\d+\b/;
  const PLAN_MODEL_VARIANT_RE = /\b(?:flash|thinking|fast|experimental|reasoning|nano|lite)\b/i;
  const PLAN_ACCOUNT_CHROME_RE = /(?:google\s+account|sign\s+out|switch\s+account|profile\s+picture)/i;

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

  function isGenericGeminiModelName(name) {
    const s = String(name || "").replace(/\s+/g, " ").trim();
    if (!s) return true;
    return /^(?:gemini(?:\s*(?:[·•:\-|]\s*)?(?:chat|task|agent|notebook|app|web|auto))?|auto)$/i.test(
      s
    );
  }

  function isSignedInGeminiTabReady() {
    if (runtimeState.unusualTrafficTriggered || isSorryCaptchaOrSignInPage()) {
      return false;
    }
    const host = String(window.location.hostname || "").toLowerCase();
    const isGemini = host === "gemini.google.com";
    const isNotebook = host === "notebooklm.google.com" || host === "notebook.google.com";
    if (!isGemini && !isNotebook) {
      return false;
    }
    if (hasVisibleSignInPrompt()) {
      return false;
    }
    if (detectUnusualTrafficOrRateLimit()) {
      return false;
    }
    if (isGemini) {
      return Boolean(findComposer() || getResponseNodes().length > 0);
    }
    return Boolean(document.body && document.body.children && document.body.children.length > 0);
  }

  function planTierRank(tier) {
    const norm = normalizePlanTier(tier);
    if (norm === "ultra") return 3;
    if (norm === "pro" || norm === "advanced") return 2;
    if (norm === "standard") return 1;
    return 0;
  }

  function isPlanUpsellLink(el) {
    if (!el || !(el instanceof Element)) return false;
    const anchor = el.matches("a[href]") ? el : el.closest("a[href]");
    if (!anchor) return false;
    const href = String(anchor.getAttribute("href") || "");
    return PLAN_UPSELL_HREF_RE.test(href);
  }

  function isInsideUpsellControl(el) {
    if (!el || !(el instanceof Element)) return false;
    if (isPlanUpsellLink(el)) return true;
    const control = el.closest(
      'button, a, [role="button"], upgrade-button, [data-test-id*="upgrade" i], [data-test-id*="upsell" i], [class*="upgrade" i], [class*="upsell" i]'
    );
    if (!control) return false;
    if (control !== el) {
      if (isPlanUpsellLink(control)) return true;
      const ctrlLabel = getElementAllLabelText(control);
      if (ctrlLabel && PLAN_UPSELL_EXCLUDE_RE.test(ctrlLabel)) return true;
    }
    return false;
  }

  function isExcludedFromPlanChrome(el) {
    if (!el || !(el instanceof Element)) return true;
    if (isInsideHud(el)) return true;
    if (
      el.matches(PLAN_NON_CHROME_EXCLUDE_SELECTOR) ||
      el.closest(PLAN_NON_CHROME_EXCLUDE_SELECTOR)
    ) {
      return true;
    }
    if (isChatHistoryLink(el)) return true;
    return false;
  }

  function isExcludedFromPlanDetection(el) {
    if (!el || !(el instanceof Element)) return true;
    if (isInsideHud(el)) return true;
    if (el.matches(PLAN_CONTENT_EXCLUDE_SELECTOR) || el.closest(PLAN_CONTENT_EXCLUDE_SELECTOR)) {
      return true;
    }
    if (isChatHistoryLink(el)) return true;
    return false;
  }

  function hasVisibleSignInPrompt() {
    const els = deepQuerySelectorAll('a, button, [role="button"]');
    for (const el of els) {
      if (!isVisible(el, { requireInViewport: false })) continue;
      if (isExcludedFromPlanDetection(el)) continue;
      const href = String(el.getAttribute("href") || "");
      if (/accounts\.google\.com\/.*(?:signin|servicelogin)/i.test(href)) {
        return true;
      }
      const label = cleanLabel(el);
      if (/^(?:sign\s+in|log\s+in)$/i.test(label)) {
        return true;
      }
    }
    return false;
  }

  function isGeminiPageHydrated() {
    if (isNotebookHost() || isSorryCaptchaOrSignInPage()) return false;
    const host = String(window.location.hostname || "").toLowerCase();
    if (host !== "gemini.google.com") return false;
    if (findComposer()) return true;
    if (getResponseNodes().length > 0) return true;
    if (hasVisibleSignInPrompt()) return false;
    const shellSelectors = [
      "bard-sidenav",
      "side-navigation-content",
      "bard-mode-switcher",
      "model-picker",
      "chat-window",
      "input-area-v2",
      "bard-logo",
      "top-bar-actions",
      '[data-test-id*="model-selector" i]',
      '[data-test-id*="new-chat" i]',
    ];
    for (const sel of shellSelectors) {
      const els = deepQuerySelectorAll(sel);
      if (els.some((el) => isVisible(el, { requireInViewport: false }))) {
        return true;
      }
    }
    return false;
  }

  function collectModelSwitcherPlanTexts(modelInfo) {
    const texts = [];
    const seen = new Set();
    const pushText = (raw) => {
      const s = normalizeGeminiBrandText(raw);
      if (!s || s.length > 64) return;
      if (PLAN_UPSELL_EXCLUDE_RE.test(s)) return;
      const key = s.toLowerCase();
      if (seen.has(key)) return;
      seen.add(key);
      texts.push(s);
    };

    if (modelInfo && typeof modelInfo === "object") {
      pushText(modelInfo.modelName);
      pushText(modelInfo.modelId);
    }

    const switcherSelectors = [
      'button[aria-label*="model" i]',
      '[data-test-id*="model-selector" i]',
      '[data-test-id*="model-picker" i]',
      '[data-test-id*="bard-mode" i]',
      "bard-mode-switcher button",
      'bard-mode-switcher [role="button"]',
      "model-picker button",
      'model-picker [role="button"]',
      "model-picker",
      "bard-logo",
      "top-bar-actions button",
      'top-bar-actions [role="button"]',
      'top-bar-actions [aria-haspopup="menu"]',
      'top-bar-actions [aria-haspopup="listbox"]',
      "top-bar-actions",
      '[role="banner"] button',
      '[role="banner"] [role="button"]',
      '[role="banner"] [aria-haspopup="menu"]',
      '[role="banner"] [aria-haspopup="listbox"]',
      'header [role="button"]',
      'header button[aria-haspopup="menu"]',
      'header button[aria-haspopup="listbox"]',
      'header [aria-haspopup="menu"]',
      'header [aria-haspopup="listbox"]',
      "header button",
    ];

    const collectFromSelector = (sel, topChromeOnly = false) => {
      const els = deepQuerySelectorAll(sel);
      for (const el of els) {
        if (!isVisible(el, { requireInViewport: false })) continue;
        if (
          el.closest &&
          el.closest('bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role="navigation"]')
        ) {
          continue;
        }
        if (isExcludedFromPlanChrome(el)) continue;
        if (isInsideUpsellControl(el)) continue;
        if (el.querySelector && el.querySelector(PLAN_UPSELL_LINK_SELECTOR)) continue;
        if (topChromeOnly) {
          const inKnownChrome = Boolean(
            el.closest &&
              el.closest(
                'header, [role="banner"], top-bar-actions, bard-logo, model-picker, bard-mode-switcher, input-area-v2, input-container'
              )
          );
          if (!inKnownChrome) {
            const rect = el.getBoundingClientRect();
            if (rect.top > 180) continue;
          }
        }
        const allLabel = getElementAllLabelText(el);
        if (allLabel && PLAN_UPSELL_EXCLUDE_RE.test(allLabel)) continue;
        const txt =
          normalizeGeminiBrandText(el) ||
          normalizeGeminiBrandText(
            el.getAttribute("aria-label") ||
              el.getAttribute("mattooltip") ||
              el.getAttribute("title") ||
              ""
          );
        if (txt) pushText(txt);
      }
    };

    for (const sel of switcherSelectors) {
      collectFromSelector(sel, false);
    }
    collectFromSelector('[aria-haspopup="menu"]', true);
    collectFromSelector('[aria-haspopup="listbox"]', true);
    return texts;
  }

  function isModeControlEnabled(el) {
    if (!el || !(el instanceof Element)) return false;
    if (!isVisible(el, { requireInViewport: false })) return false;
    if (el.disabled === true || el.hasAttribute("disabled")) return false;
    if (el.getAttribute("aria-disabled") === "true") return false;
    if (
      el.classList.contains("disabled") ||
      el.classList.contains("mat-button-toggle-disabled") ||
      el.classList.contains("mat-mdc-chip-disabled") ||
      el.classList.contains("mdc-chip--disabled")
    ) {
      return false;
    }
    const parentToggle = el.closest(
      'mat-button-toggle, mat-chip-option, mat-chip, [role="radio"], [role="tab"]'
    );
    if (parentToggle && parentToggle !== el) {
      if (
        parentToggle.disabled === true ||
        parentToggle.hasAttribute("disabled") ||
        parentToggle.getAttribute("aria-disabled") === "true" ||
        parentToggle.classList.contains("disabled") ||
        parentToggle.classList.contains("mat-button-toggle-disabled")
      ) {
        return false;
      }
    }
    return true;
  }

  function sharesLocalChromeContainer(a, b, compScope) {
    if (!a || !b || a === b) return false;
    if (a.contains(b) || b.contains(a)) return false;
    const ancestorsA = new Set();
    let cur = a.parentElement;
    for (let depth = 0; depth < 4 && cur; depth++) {
      ancestorsA.add(cur);
      cur = cur.parentElement;
    }
    cur = b.parentElement;
    for (let depth = 0; depth < 4 && cur; depth++) {
      if (ancestorsA.has(cur)) return true;
      cur = cur.parentElement;
    }
    const chromeSel =
      '[role="tablist"], [role="radiogroup"], mat-button-toggle-group, input-area-v2, input-container, .input-area-container, .bottom-container, .query-box, .omnibox-container, .chat-input-container, header, [role="banner"], top-bar-actions';
    const ca = a.closest(chromeSel);
    const cb = b.closest(chromeSel);
    if (ca && cb && ca === cb) return true;
    if (compScope && compScope !== document && compScope.contains(a) && compScope.contains(b)) {
      return true;
    }
    return false;
  }

  // Strictly read-only passive inspection of visible enabled header/composer mode selectors
  // (e.g. Chat | Task segmented control or enabled Agent mode button/tab).
  // ONLY called after Pass 3 (!sawFreeUpsellCta) gate in detectGeminiPlanTier().
  function detectPaidGeminiModeSelector() {
    if (isNotebookHost() || isSorryCaptchaOrSignInPage()) return null;
    const comp = findComposer();
    const compScope = comp ? getComposerContainer(comp) : null;
    const modeSelector =
      'button, [role="tab"], [role="radio"], [role="button"], [role="switch"], mat-button-toggle, mat-button-toggle button, mat-chip, mat-chip-option';
    const chromeContainerSel =
      'header, [role="banner"], top-bar-actions, input-area-v2, input-container, .input-area-container, .bottom-container, .query-box, .omnibox-container, .chat-input-container, [role="tablist"], [role="radiogroup"], mat-button-toggle-group, bard-mode-switcher';

    const els = deepQuerySelectorAll(modeSelector);
    const chatControls = [];
    const taskControls = [];

    for (const el of els) {
      if (!isModeControlEnabled(el)) continue;
      if (isExcludedFromPlanChrome(el)) continue;
      if (
        el.closest &&
        el.closest('bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role="navigation"]')
      ) {
        continue;
      }
      if (isInsideUpsellControl(el)) continue;
      const allLabel = getElementAllLabelText(el);
      if (
        allLabel &&
        (PLAN_UPSELL_EXCLUDE_RE.test(allLabel) || /\b(?:locked|unavailable)\b/i.test(allLabel))
      ) {
        continue;
      }

      const txt =
        normalizeGeminiBrandText(el) ||
        normalizeGeminiBrandText(
          el.getAttribute("aria-label") ||
            el.getAttribute("mattooltip") ||
            el.getAttribute("title") ||
            ""
        );
      if (!txt || txt.length > 32) continue;

      if (/^chat$/i.test(txt)) {
        chatControls.push(el);
      } else if (/^tasks?$/i.test(txt)) {
        taskControls.push(el);
      } else if (/^(?:agent|agent\s+mode)$/i.test(txt)) {
        const inChrome = Boolean(
          (el.closest && el.closest(chromeContainerSel)) ||
            (compScope && compScope !== document && compScope.contains(el)) ||
            el.matches(
              '[role="tab"], [role="radio"], [role="switch"], mat-button-toggle, mat-chip, mat-chip-option'
            )
        );
        if (inChrome) {
          return "pro";
        }
      }
    }

    for (const chatEl of chatControls) {
      for (const taskEl of taskControls) {
        if (sharesLocalChromeContainer(chatEl, taskEl, compScope)) {
          return "pro";
        }
      }
    }
    return null;
  }

  function detectGeminiPlanTier(modelInfo = null) {
    if (isNotebookHost() || isSorryCaptchaOrSignInPage()) {
      return null;
    }
    const host = String(window.location.hostname || "").toLowerCase();
    if (host && host !== "gemini.google.com") {
      return null;
    }
    if (!findComposer() && getResponseNodes().length === 0 && hasVisibleSignInPrompt()) {
      return null;
    }

    let bestBadgePlan = null;
    let bestBadgeRank = 0;
    let sawFreeUpsellCta = false;

    const considerBadgeTier = (tier) => {
      const rank = PLAN_BADGE_PRIORITY[tier] || 0;
      if (rank > bestBadgeRank) {
        bestBadgeRank = rank;
        bestBadgePlan = tier;
      }
    };

    // Pass 1: Explicit visible active plan badge/logo/header pill (strictly read-only).
    // Tracks sawFreeUpsellCta while prioritizing visible active badges (ultra > pro > advanced).
    const visitedPass1 = new Set();
    for (const sel of PLAN_BADGE_SELECTORS) {
      const els = deepQuerySelectorAll(sel);
      for (const el of els) {
        if (visitedPass1.has(el)) continue;
        visitedPass1.add(el);
        if (!isVisible(el, { requireInViewport: false })) continue;
        if (isExcludedFromPlanDetection(el)) continue;
        if (
          el.matches(PLAN_MODEL_SWITCHER_SELECTOR) ||
          el.closest(PLAN_MODEL_SWITCHER_SELECTOR)
        ) {
          continue;
        }
        if (el.querySelector && el.querySelector(PLAN_MODEL_SWITCHER_SELECTOR)) {
          continue;
        }

        const txt = normalizeGeminiBrandText(el);
        const combined = getElementAllLabelText(el);
        if (!combined || combined.length > 120) continue;
        if (PLAN_ACCOUNT_CHROME_RE.test(combined)) continue;

        const upsellLink = isInsideUpsellControl(el);
        if (upsellLink || PLAN_UPSELL_EXCLUDE_RE.test(combined)) {
          sawFreeUpsellCta = true;
          continue;
        }

        // Skip wrapper containers that enclose an upsell link so the link text cannot bleed in
        if (el.querySelector && el.querySelector(PLAN_UPSELL_LINK_SELECTOR)) {
          continue;
        }

        // Skip interactive menu/listbox triggers or model-version labels (handled in Passes 2 & 4)
        const hasPopup = el.getAttribute("aria-haspopup");
        if (hasPopup === "menu" || hasPopup === "listbox") continue;
        if (PLAN_MODEL_VERSION_RE.test(combined) || PLAN_MODEL_VARIANT_RE.test(combined)) {
          continue;
        }
        if ((txt && txt.length > 48) || (!txt && combined.length > 48)) continue;

        const candidateTier = normalizePlanTier(txt) || normalizePlanTier(combined);
        if (candidateTier && PLAN_BADGE_PRIORITY[candidateTier]) {
          considerBadgeTier(candidateTier);
        }
      }
    }

    // Also scan visible chrome/composer controls (outside conversation turns) for free-user upsell CTAs,
    // checking text + aria-label + title + mattooltip via getElementAllLabelText().
    if (!bestBadgePlan && !sawFreeUpsellCta) {
      const ctaEls = deepQuerySelectorAll(
        'button, a[href], [role="button"], upgrade-button, [data-test-id*="upgrade" i], [data-test-id*="upsell" i], [mattooltip], [title], [aria-label*="upgrade" i], [aria-label*="try " i]'
      );
      for (const el of ctaEls) {
        if (!isVisible(el, { requireInViewport: false })) continue;
        if (isExcludedFromPlanChrome(el)) continue;
        if (
          el.matches(PLAN_MODEL_SWITCHER_SELECTOR) ||
          el.closest(PLAN_MODEL_SWITCHER_SELECTOR)
        ) {
          continue;
        }
        const allLabel = getElementAllLabelText(el);
        if (
          isPlanUpsellLink(el) ||
          (allLabel && allLabel.length <= 120 && PLAN_UPSELL_EXCLUDE_RE.test(allLabel))
        ) {
          sawFreeUpsellCta = true;
          break;
        }
      }
    }

    if (bestBadgePlan) {
      return bestBadgePlan;
    }

    // Pass 2: Model switcher / top-bar explicit "ultra" (incl. Gemini Carbon/Neon/4 Hydrogen) / "advanced"
    const resolvedModel = modelInfo || detectGeminiModelBase();
    const switcherTexts = collectModelSwitcherPlanTexts(resolvedModel);
    for (const s of switcherTexts) {
      const t = normalizePlanTier(s);
      if (t === "ultra") return "ultra";
    }
    for (const s of switcherTexts) {
      const t = normalizePlanTier(s);
      if (t === "advanced") return "advanced";
    }

    // Pass 3: If a free-user upsell CTA is visible, return "standard"
    // (prevents free user on 2.5 Pro preview or teaser mode chips from falsely reporting "pro")
    if (sawFreeUpsellCta) {
      return "standard";
    }

    // Pass 4: Model switcher "pro" fallback
    for (const s of switcherTexts) {
      const t = normalizePlanTier(s);
      if (t === "pro") return "pro";
    }

    // Pass 4b: Read-only paid mode selector chips (Chat | Task or enabled Agent), strictly after !sawFreeUpsellCta
    const paidModeTier = detectPaidGeminiModeSelector();
    if (paidModeTier) {
      return paidModeTier;
    }

    // Pass 5: Hydrated gemini.google.com -> "standard"; unhydrated/sorry/sign-in/notebook -> null
    if (isGeminiPageHydrated()) {
      return "standard";
    }
    return null;
  }

  function detectGeminiModelBase() {
    const comp = findComposer();
    const compScope = comp ? getComposerContainer(comp) : null;
    const specificModelWordRe =
      /\b(?:gemini(?:\s+\d+(?:\.\d+)?)?\s+(?:carbon|neon|helium|hydrogen)|pro|thinking|flash|ultra|3\.1|3\.0|2\.5|fast|nano|lite)\b/i;
    const genericGeminiRe = /\bgemini\b/i;

    const extractFromRoot = (root, selectors, opts = {}) => {
      let genericFallback = null;
      const seen = new Set();
      for (const sel of selectors) {
        const els = deepQuerySelectorAll(sel, root);
        for (const el of els) {
          if (seen.has(el)) continue;
          seen.add(el);
          if (!isVisible(el, { requireInViewport: false })) continue;
          if (
            el.closest &&
            el.closest('bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role="navigation"]')
          ) {
            continue;
          }
          if (isExcludedFromPlanChrome(el)) continue;
          if (isInsideUpsellControl(el)) continue;
          if (el.querySelector && el.querySelector(PLAN_UPSELL_LINK_SELECTOR)) continue;
          if (opts.topChromeOnly) {
            const inKnownChrome = Boolean(
              el.closest &&
                el.closest(
                  'header, [role="banner"], top-bar-actions, bard-logo, model-picker, bard-mode-switcher, input-area-v2, input-container'
                )
            );
            if (!inKnownChrome) {
              const rect = el.getBoundingClientRect();
              if (rect.top > 180) continue;
            }
          }

          const allLabel = getElementAllLabelText(el);
          if (allLabel && PLAN_UPSELL_EXCLUDE_RE.test(allLabel)) continue;

          const txt =
            normalizeGeminiBrandText(el) ||
            normalizeGeminiBrandText(
              el.getAttribute("aria-label") ||
                el.getAttribute("mattooltip") ||
                el.getAttribute("title") ||
                ""
            );
          if (!txt || txt.length > 48) continue;
          if (MODEL_EXCLUDE_RE.test(txt) || PLAN_UPSELL_EXCLUDE_RE.test(txt)) continue;

          if (specificModelWordRe.test(txt)) {
            const clean = txt.replace(/\s+/g, " ").trim();
            const label = /gemini/i.test(clean) ? clean : `Gemini · ${clean}`;
            return {
              modelId: clean.toLowerCase().replace(/[^a-z0-9._-]+/g, "-"),
              modelName: label,
            };
          }
          if (!genericFallback && genericGeminiRe.test(txt) && !isGenericGeminiModelName(txt)) {
            const clean = txt.replace(/\s+/g, " ").trim();
            genericFallback = {
              modelId: clean.toLowerCase().replace(/[^a-z0-9._-]+/g, "-"),
              modelName: clean,
            };
          }
        }
      }
      return genericFallback;
    };

    if (compScope && compScope !== document) {
      const fromComposerPicker = extractFromRoot(compScope, [
        'button[aria-label*="model" i]',
        '[data-test-id*="model-selector" i]',
        '[data-test-id*="model-picker" i]',
        '[data-test-id*="bard-mode" i]',
        "bard-mode-switcher button",
        'bard-mode-switcher [role="button"]',
        "model-picker button",
        'model-picker [role="button"]',
        "model-picker",
        'button[aria-haspopup="menu"]',
        'button[aria-haspopup="listbox"]',
        '[aria-haspopup="menu"]',
        '[aria-haspopup="listbox"]',
      ]);
      if (fromComposerPicker) return fromComposerPicker;
    }

    const fromPage = extractFromRoot(document, [
      'button[aria-label*="model" i]',
      '[data-test-id*="model-selector" i]',
      '[data-test-id*="model-picker" i]',
      '[data-test-id*="bard-mode" i]',
      "bard-mode-switcher button",
      'bard-mode-switcher [role="button"]',
      "model-picker button",
      'model-picker [role="button"]',
      "model-picker",
      "bard-logo",
      "top-bar-actions button",
      'top-bar-actions [role="button"]',
      'top-bar-actions [aria-haspopup="menu"]',
      'top-bar-actions [aria-haspopup="listbox"]',
      "top-bar-actions",
      '[role="banner"] button',
      '[role="banner"] [role="button"]',
      '[role="banner"] [aria-haspopup="menu"]',
      '[role="banner"] [aria-haspopup="listbox"]',
      'header [role="button"]',
      "header button",
      'header [aria-haspopup="menu"]',
      'header [aria-haspopup="listbox"]',
    ]);
    if (fromPage) return fromPage;

    const fromTopChromePopup = extractFromRoot(
      document,
      ['[aria-haspopup="menu"]', '[aria-haspopup="listbox"]'],
      { topChromeOnly: true }
    );
    if (fromTopChromePopup) return fromTopChromePopup;

    if (compScope && compScope !== document) {
      const fromComposerFallback = extractFromRoot(compScope, ["button", '[role="button"]']);
      if (fromComposerFallback) return fromComposerFallback;
    }

    if (isNotebookHost()) {
      return {
        modelId: "gemini-web-notebook",
        modelName: "NotebookLM · Gemini",
      };
    }
    const modeLabel =
      runtimeState.mode === "notebook"
        ? "Notebook"
        : runtimeState.mode === "agent"
        ? "Agent"
        : runtimeState.mode === "chat"
        ? "Chat"
        : "Task";
    return {
      modelId: `gemini-web-${runtimeState.mode}`,
      modelName: `Gemini · ${modeLabel}`,
    };
  }

  function detectGeminiModel() {
    const base = detectGeminiModelBase();
    const planTier = detectGeminiPlanTier(base);
    return {
      modelId: base.modelId,
      modelName: base.modelName,
      planTier,
    };
  }

  const IDLE_REPROBE_DELAYS_MS = [1500, 4000];
  let idleReprobeTimers = [];
  let lastPassiveReprobeAtMs = 0;

  function isHighConfidencePlanAndModelLocked() {
    const tier = normalizePlanTier(runtimeState.detectedPlan);
    const hasUltraTier = tier === "ultra";
    const hasSpecificModel = Boolean(
      runtimeState.modelName && !isGenericGeminiModelName(runtimeState.modelName)
    );
    return hasUltraTier && hasSpecificModel;
  }

  function cancelIdleHydrationReprobes() {
    for (const id of idleReprobeTimers) {
      clearTimeout(id);
    }
    idleReprobeTimers = [];
  }

  function getEffectiveIdleReprobeDelaysMs() {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    if (hooks && Array.isArray(hooks.reprobeDelaysMs)) {
      return hooks.reprobeDelaysMs
        .map((n) => Number(n))
        .filter((n) => Number.isFinite(n) && n >= 0)
        .slice(0, IDLE_REPROBE_DELAYS_MS.length);
    }
    return IDLE_REPROBE_DELAYS_MS;
  }

  function runIdleHydrationReprobe() {
    if (runtimeState.unusualTrafficTriggered || isNotebookHost() || isSorryCaptchaOrSignInPage()) {
      cancelIdleHydrationReprobes();
      return false;
    }
    if (isHighConfidencePlanAndModelLocked()) {
      cancelIdleHydrationReprobes();
      return false;
    }

    const probed = detectGeminiModel();
    const prevModel = runtimeState.modelName;
    const prevPlan = runtimeState.detectedPlan;
    const prevSignedInReady = Boolean(runtimeState.signedInReady);
    const nowSignedInReady = isSignedInGeminiTabReady();

    const probedModel = String(probed.modelName || "").replace(/\s+/g, " ").trim();
    const modelImproved = Boolean(
      probedModel &&
        probedModel !== prevModel &&
        !isGenericGeminiModelName(probedModel)
    );
    const planUpgraded = Boolean(
      probed.planTier && planTierRank(probed.planTier) > planTierRank(prevPlan)
    );
    const signedInBecameReady = nowSignedInReady && !prevSignedInReady;

    if (modelImproved) {
      runtimeState.modelId = probed.modelId;
      runtimeState.modelName = probedModel;
    }
    if (planUpgraded) {
      runtimeState.detectedPlan = probed.planTier;
    }
    if (nowSignedInReady) {
      runtimeState.signedInReady = true;
    }

    if (modelImproved || planUpgraded || signedInBecameReady) {
      updateHud();
      sendBg({
        type: "AP_UPDATE_TAB_META",
        modelId: runtimeState.modelId,
        modelName: runtimeState.modelName,
        detectedModel: runtimeState.modelName,
        detectedPlan: runtimeState.detectedPlan,
        detected_plan: runtimeState.detectedPlan,
        signedInReady: Boolean(runtimeState.signedInReady),
        signed_in_ready: Boolean(runtimeState.signedInReady),
        port: runtimeState.port,
        url: window.location.href,
      }).catch(() => {});
    }

    if (isHighConfidencePlanAndModelLocked()) {
      cancelIdleHydrationReprobes();
    }
    return modelImproved || planUpgraded || signedInBecameReady;
  }

  function maybePassiveReprobeOnVisible() {
    if (runtimeState.runningTask || runtimeState.unusualTrafficTriggered) return;
    if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
    const now = Date.now();
    if (now - lastPassiveReprobeAtMs < MODEL_DETECT_THROTTLE_MS) return;
    lastPassiveReprobeAtMs = now;
    const probed = detectGeminiModel();
    const probedModel = String(probed.modelName || "").replace(/\s+/g, " ").trim();
    const nowSignedInReady = isSignedInGeminiTabReady();
    const modelChanged = Boolean(
      probedModel &&
        probedModel !== runtimeState.modelName &&
        !isGenericGeminiModelName(probedModel)
    );
    const planUpgraded = Boolean(
      probed.planTier && planTierRank(probed.planTier) > planTierRank(runtimeState.detectedPlan)
    );
    const signedInChanged = nowSignedInReady && !runtimeState.signedInReady;
    if (modelChanged) {
      runtimeState.modelId = probed.modelId;
      runtimeState.modelName = probedModel;
    }
    if (planUpgraded) {
      runtimeState.detectedPlan = probed.planTier;
    }
    if (nowSignedInReady) {
      runtimeState.signedInReady = true;
    }
    if (modelChanged || planUpgraded || signedInChanged) {
      updateHud();
      sendBg({
        type: "AP_UPDATE_TAB_META",
        modelId: runtimeState.modelId,
        modelName: runtimeState.modelName,
        detectedModel: runtimeState.modelName,
        detectedPlan: runtimeState.detectedPlan,
        detected_plan: runtimeState.detectedPlan,
        signedInReady: Boolean(runtimeState.signedInReady),
        signed_in_ready: Boolean(runtimeState.signedInReady),
        port: runtimeState.port,
        url: window.location.href,
      }).catch(() => {});
    }
  }

  function scheduleIdleHydrationReprobes() {
    cancelIdleHydrationReprobes();
    if (isNotebookHost() || isSorryCaptchaOrSignInPage()) return;
    if (isHighConfidencePlanAndModelLocked()) return;
    const delays = getEffectiveIdleReprobeDelaysMs();
    for (const delayMs of delays) {
      const timerId = setTimeout(() => {
        idleReprobeTimers = idleReprobeTimers.filter((id) => id !== timerId);
        runIdleHydrationReprobe();
      }, delayMs);
      idleReprobeTimers.push(timerId);
    }
  }

  // ── Backdrop & Editable Composer Detection ──

  function deepElementFromPoint(x, y) {
    let el = document.elementFromPoint(x, y);
    let guard = 0;
    while (el && el.shadowRoot && guard < 8) {
      guard += 1;
      const inner = el.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === el) break;
      el = inner;
    }
    return el;
  }

  function getOpenDialogs() {
    return deepQuerySelectorAll(
      'mat-dialog-container, [role="dialog"], [role="alertdialog"], .cdk-overlay-pane dialog'
    ).filter((el) => isVisible(el));
  }

  function isBackdropObscured(el) {
    if (!el) return true;
    const inDialog = Boolean(el.closest('mat-dialog-container, [role="dialog"], [role="alertdialog"]'));
    if (!inDialog) {
      const openDialogs = getOpenDialogs();
      if (openDialogs.length > 0) return true;
      const backdrops = deepQuerySelectorAll(".cdk-overlay-backdrop.cdk-overlay-backdrop-showing");
      if (backdrops.some((b) => isVisible(b))) return true;
    }
    const rect = el.getBoundingClientRect();
    const cx = Math.min(Math.max(rect.left + rect.width / 2, 1), window.innerWidth - 1);
    const cy = Math.min(Math.max(rect.top + rect.height / 2, 1), window.innerHeight - 1);
    const hit = deepElementFromPoint(cx, cy);
    if (!hit) return false;
    if (hit === el || el.contains(hit) || hit.contains(el)) return false;
    if (hit.classList && hit.classList.contains("cdk-overlay-backdrop")) return true;
    const hitDialog = hit.closest && hit.closest('mat-dialog-container, [role="dialog"]');
    if (hitDialog && !hitDialog.contains(el)) return true;
    return false;
  }

  function isEditableInput(el, opts = {}) {
    if (!isVisible(el)) return false;
    if (isInsideHud(el)) return false;
    if (el.disabled === true || el.hasAttribute("disabled")) return false;
    if (el.readOnly === true || el.hasAttribute("readonly")) return false;
    if (el.getAttribute("aria-disabled") === "true") return false;
    if (el.getAttribute("contenteditable") === "false") return false;
    if (!opts.allowBehindBackdrop && isBackdropObscured(el)) return false;
    return true;
  }

  function findComposer(root = document, opts = {}) {
    const selectors = [
      'div.ql-editor[contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      'div[role="textbox"][contenteditable="true"]',
      '[contenteditable="true"][aria-label*="Ask" i]',
      '[contenteditable="true"][aria-label*="prompt" i]',
      '[contenteditable="true"][aria-label*="message" i]',
      "textarea.query-box-input",
      'textarea[placeholder*="Start typing" i]',
      'textarea[placeholder*="Ask" i]',
      'textarea[aria-label*="Query" i]',
      'textarea[aria-label*="Ask" i]',
      'div[contenteditable="true"]',
      "textarea",
    ];
    for (const sel of selectors) {
      const els = deepQuerySelectorAll(sel, root);
      for (const el of els) {
        if (!opts.allowInDialog && el.closest('mat-dialog-container, [role="dialog"]')) {
          continue;
        }
        if (isEditableInput(el, opts)) {
          return el;
        }
      }
    }
    return null;
  }

  async function waitForComposer(timeoutMs = 20000) {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (runtimeState.cancelled) return null;
      const comp = findComposer();
      if (comp) return comp;
      await sleep(300);
    }
    return null;
  }

  function getComposerContainer(comp) {
    if (!comp) return document;
    const named = comp.closest(
      "input-area-v2, input-container, .input-area-container, .bottom-container, .query-box, .omnibox-container, .chat-input-container, form"
    );
    if (named && isVisible(named, { requireInViewport: false })) {
      return named;
    }
    let cur = comp.parentElement;
    let best = comp.parentElement || document;
    const maxH = (window.innerHeight || 800) * 0.6;
    for (let depth = 0; depth < 6 && cur && cur !== document.body; depth++) {
      const rect = cur.getBoundingClientRect();
      if (rect.height > maxH) break;
      best = cur;
      if (cur.querySelectorAll("button").length >= 2) {
        return cur;
      }
      cur = cur.parentElement;
    }
    return best;
  }

  // ── Sidebar & Navigation Helpers ──

  function findVisibleSidebar() {
    const selectors = [
      "bard-sidenav",
      "side-navigation-content",
      "mat-sidenav",
      '[data-test-id*="side-nav"]',
      'nav[aria-label*="menu" i]',
      "nav",
    ];
    for (const sel of selectors) {
      const els = deepQuerySelectorAll(sel);
      for (const el of els) {
        const rect = el.getBoundingClientRect();
        if (
          isVisible(el) &&
          rect.width >= 140 &&
          rect.height >= 200 &&
          rect.left >= -24 &&
          rect.right >= 120
        ) {
          return el;
        }
      }
    }
    return null;
  }

  async function ensureSidebarOpen() {
    const existing = findVisibleSidebar();
    if (existing) return existing;

    const toggleSelectors = [
      'button[aria-label*="Main menu" i]',
      'button[aria-label*="Open menu" i]',
      'button[aria-label*="Expand menu" i]',
      'button[aria-label*="Navigation menu" i]',
      'button[data-test-id*="side-nav-menu-button"]',
      'button[aria-label*="menu" i]',
    ];
    let toggleBtn = null;
    for (const sel of toggleSelectors) {
      const els = deepQuerySelectorAll(sel);
      for (const el of els) {
        if (!isVisible(el)) continue;
        const rect = el.getBoundingClientRect();
        if (sel.includes('*="menu"') && (rect.left > 220 || rect.top > 140)) continue;
        toggleBtn = el;
        break;
      }
      if (toggleBtn) break;
    }

    if (toggleBtn) {
      toggleBtn.click();
      hudLog("Opened Gemini sidebar navigation");
      const start = Date.now();
      while (Date.now() - start < 1600) {
        await sleep(150);
        const opened = findVisibleSidebar();
        if (opened) return opened;
      }
    }
    return findVisibleSidebar();
  }

  function isChatHistoryLink(el) {
    if (!el || !(el instanceof Element)) return false;
    const anchor = el.matches("a[href]") ? el : el.closest("a[href]");
    if (anchor) {
      const href = anchor.getAttribute("href") || "";
      // Exclude specific chat history threads (/app/<id> or /u/0/app/<id>), NOT clean /app links
      if (/\/app\/[^/?#]+/i.test(href)) return true;
    }
    if (
      el.closest(
        '[data-test-id*="conversation"], .conversation-items-container, conversations-list'
      )
    ) {
      return true;
    }
    return false;
  }

  function isCleanGeminiAppUrl(urlStr) {
    try {
      const raw = urlStr !== undefined ? String(urlStr || "") : window.location.href || "";
      const u = new URL(raw, window.location.origin);
      return (
        u.hostname.toLowerCase() === "gemini.google.com" &&
        /^\/(?:u\/\d+\/)?app\/?$/i.test(u.pathname || "")
      );
    } catch (_) {
      return /^\/(?:u\/\d+\/)?app\/?$/i.test(window.location.pathname || "");
    }
  }

  function getCleanGeminiAppUrl() {
    const m = String(window.location.pathname || "").match(/^(\/u\/\d+)?\//i);
    const prefix = m && m[1] ? m[1] : "";
    return `https://gemini.google.com${prefix}/app`;
  }

  function findClickableMatching(regex, root = document, opts = {}) {
    const selector =
      opts.selector ||
      'button, a, [role="button"], [role="menuitem"], [role="tab"], [role="radio"], [role="switch"], [role="option"], [role="listitem"], mat-button-toggle button, mat-chip, mat-chip-option';
    const els = deepQuerySelectorAll(selector, root);
    for (const el of els) {
      if (!isVisible(el)) continue;
      if (opts.excludeDisabled && (el.disabled || el.getAttribute("aria-disabled") === "true")) {
        continue;
      }
      if (opts.excludeChatHistory && isChatHistoryLink(el)) {
        continue;
      }
      const label = cleanLabel(el);
      const txt = cleanText(el);
      if (regex.test(txt) || regex.test(label)) {
        return el;
      }
    }
    return null;
  }

  async function clickOnboardingButtons() {
    const onboardingRe = /^(?:let'?s\s+get\s+started|get\s+started|got\s+it)$/i;
    const dialogs = getOpenDialogs();
    const roots = dialogs.length > 0 ? dialogs : [document];
    for (const root of roots) {
      if (root !== document) {
        const dlgText = String(root.innerText || root.textContent || "")
          .replace(/\s+/g, " ")
          .trim();
        if (SECURITY_OR_TOS_DIALOG_RE.test(dlgText)) {
          hudLog("Skipping security/ToS/account dialog in clickOnboardingButtons");
          continue;
        }
      }
      const btn = findClickableMatching(onboardingRe, root, {
        selector: 'button, [role="button"]',
        excludeDisabled: true,
      });
      if (btn) {
        const enclosingDialog =
          btn.closest &&
          btn.closest('mat-dialog-container, [role="dialog"], [role="alertdialog"]');
        if (enclosingDialog) {
          const dlgText = String(enclosingDialog.innerText || enclosingDialog.textContent || "")
            .replace(/\s+/g, " ")
            .trim();
          if (SECURITY_OR_TOS_DIALOG_RE.test(dlgText)) {
            hudLog("Skipping button inside security/ToS/account dialog");
            continue;
          }
        }
        const label = cleanLabel(btn);
        if (!MODEL_EXCLUDE_RE.test(label) && !SECURITY_OR_TOS_DIALOG_RE.test(label)) {
          btn.click();
          hudLog(`Clicked onboarding button: ${label}`);
          await sleep(800);
          return true;
        }
      }
    }
    return false;
  }

  // ── Native Input & Quill Composer Writing ──

  function setNativeInputValue(el, text) {
    const proto =
      el.tagName === "INPUT"
        ? window.HTMLInputElement.prototype
        : window.HTMLTextAreaElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
    if (setter) setter.call(el, text);
    else el.value = text;
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  }

  function getComposerText(comp) {
    if (!comp) return "";
    if (comp.tagName === "TEXTAREA" || comp.tagName === "INPUT") {
      return String(comp.value || "");
    }
    return String(comp.innerText || comp.textContent || "").replace(/\u200b/g, "");
  }

  async function fillContentEditableComposer(comp, text) {
    comp.focus();
    await sleep(60);

    // Clear existing content cleanly
    try {
      const sel = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(comp);
      sel.removeAllRanges();
      sel.addRange(range);
      document.execCommand("delete", false, null);
    } catch (_) {}

    // Stage 1: Try ClipboardEvent("paste") with DataTransfer (best for Quill / Angular)
    try {
      const dt = new DataTransfer();
      dt.setData("text/plain", text);
      const pasteEvent = new ClipboardEvent("paste", {
        bubbles: true,
        cancelable: true,
        clipboardData: dt,
      });
      comp.dispatchEvent(pasteEvent);
    } catch (_) {}

    await sleep(60);
    if (getComposerText(comp).trim().length >= Math.min(text.trim().length, 16)) {
      if (comp.classList.contains("ql-blank")) {
        comp.classList.remove("ql-blank");
        comp.dispatchEvent(new Event("input", { bubbles: true }));
      }
      return;
    }

    // Stage 2: Try document.execCommand("insertText")
    try {
      comp.focus();
      const sel = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(comp);
      sel.removeAllRanges();
      sel.addRange(range);
      document.execCommand("insertText", false, text);
    } catch (_) {}

    await sleep(60);
    if (getComposerText(comp).trim().length >= Math.min(text.trim().length, 16)) {
      if (comp.classList.contains("ql-blank")) {
        comp.classList.remove("ql-blank");
        comp.dispatchEvent(new Event("input", { bubbles: true }));
      }
      return;
    }

    // Stage 3: Build Quill <p> lines directly using Trusted Types-safe replaceChildren (no innerHTML)
    const lines = String(text).split(/\r?\n/);
    const nodes = lines.map((line) => {
      const p = document.createElement("p");
      if (line.length === 0) {
        p.appendChild(document.createElement("br"));
      } else {
        p.textContent = line;
      }
      return p;
    });
    if (typeof comp.replaceChildren === "function") {
      comp.replaceChildren(...nodes);
    } else {
      while (comp.firstChild) {
        comp.removeChild(comp.firstChild);
      }
      for (const node of nodes) {
        comp.appendChild(node);
      }
    }
    comp.classList.remove("ql-blank");
    comp.dispatchEvent(new Event("input", { bubbles: true }));
  }

  // ── Notebook / NotebookLM Creation & "Add sources" Automation ──

  function buildNotebookSourceText(taskContext) {
    const parts = [];
    if (taskContext && taskContext.taskId) {
      parts.push(`AI-Personas Task ID: ${taskContext.taskId}`);
    }
    if (taskContext && taskContext.title) {
      parts.push(`Title: ${taskContext.title}`);
    }
    if (taskContext && taskContext.brief) {
      parts.push(`\nTask Brief:\n${taskContext.brief}`);
    } else if (taskContext && taskContext.bootstrapPrompt) {
      parts.push(`\n${taskContext.bootstrapPrompt}`);
    }
    return parts.join("\n").trim() || "AI-Personas Notebook workcell context.";
  }

  function hasDisabledChatComposer() {
    const els = deepQuerySelectorAll(
      'textarea.query-box-input, textarea[placeholder*="Ask" i], textarea[placeholder*="Start typing" i], textarea[aria-label*="Query" i], textarea'
    );
    return els.some(
      (el) =>
        isVisible(el) &&
        !el.closest('mat-dialog-container, [role="dialog"]') &&
        (el.disabled || el.getAttribute("aria-disabled") === "true")
    );
  }

  async function handleNotebookAddSources(taskContext) {
    // Wait briefly to see if "Add sources" dialog auto-opens on NotebookLM
    await sleep(600);

    let dialogs = getOpenDialogs();
    let addSourcesDialog = dialogs.find((d) =>
      /(?:add sources?|upload sources?|copied text|paste text)/i.test(d.innerText || "")
    );

    // If no dialog yet, check if chat composer is disabled/missing and click "Add source"
    if (!addSourcesDialog && (!findComposer() || hasDisabledChatComposer())) {
      const addSourceBtn = findClickableMatching(
        /^(?:\+\s*)?(?:add\s+sources?|upload\s+a?\s*source)$/i,
        document,
        { selector: 'button, [role="button"]', excludeDisabled: true }
      );
      if (addSourceBtn) {
        addSourceBtn.click();
        hudLog("Clicked: Add sources");
        await sleep(900);
        dialogs = getOpenDialogs();
        addSourcesDialog =
          dialogs.find((d) =>
            /(?:add sources?|upload sources?|copied text|paste text)/i.test(d.innerText || "")
          ) || dialogs[0];
      }
    }

    if (!addSourcesDialog) return false;

    hudLog("Detected Notebook 'Add sources' dialog — inserting task brief…");

    // Step 1: Click "Copied text" / "Paste text"
    const copiedTextBtn = findClickableMatching(
      /(?:copied\s+text|paste\s+(?:copied\s+)?text)/i,
      addSourcesDialog,
      {
        selector: 'button, [role="button"], mat-chip, mat-chip-option, [role="option"], a, div[tabindex]',
        excludeDisabled: true,
      }
    );
    if (copiedTextBtn) {
      copiedTextBtn.click();
      hudLog(`Clicked source type: ${cleanLabel(copiedTextBtn)}`);
      await sleep(700);
    }

    // Re-query open dialog after transition to Paste Text view
    const activeDialog = getOpenDialogs()[0] || addSourcesDialog;

    // Step 2: Find enabled textarea/input inside dialog and fill task brief
    const dialogInputs = deepQuerySelectorAll("textarea, input[type='text'], input:not([type])", activeDialog)
      .filter((el) => isEditableInput(el, { allowBehindBackdrop: true }));
    const pasteArea =
      dialogInputs.find((el) => el.tagName === "TEXTAREA") || dialogInputs[0] || null;

    if (pasteArea) {
      pasteArea.focus();
      await sleep(80);
      setNativeInputValue(pasteArea, buildNotebookSourceText(taskContext));
      hudLog("Pasted task brief into Notebook source input");
      await sleep(400);

      // Step 3: Click "Insert" / "Add" / "Save"
      const insertStart = Date.now();
      let insertBtn = null;
      while (Date.now() - insertStart < 4000) {
        insertBtn = findClickableMatching(/^(?:insert|add|save|submit)$/i, activeDialog, {
          selector: 'button, [role="button"]',
          excludeDisabled: true,
        });
        if (insertBtn) break;
        await sleep(150);
      }
      if (insertBtn) {
        insertBtn.click();
        hudLog(`Clicked: ${cleanLabel(insertBtn)}`);
        // Wait for source indexing & enabled composer
        const compStart = Date.now();
        while (Date.now() - compStart < 20000) {
          if (runtimeState.cancelled) return false;
          await sleep(400);
          if (findComposer()) {
            hudLog("NotebookLM chat composer is enabled and ready");
            return true;
          }
        }
      }
    }
    return false;
  }

  // ── Surface Mode Selection (Task / Chat / Agent / Notebook) ──

  async function clickScopedNewChat(taskContext = {}) {
    await confirmCancelGenerationDialog(0);
    const sidebar = await ensureSidebarOpen();
    const searchRoots = [];
    if (sidebar) searchRoots.push(sidebar);
    const header = document.querySelector("header");
    if (header) searchRoots.push(header);
    searchRoots.push(document);

    const directNewChatSelectors = [
      'a[href="/app"]',
      'a[href*="/u/"][href$="/app"]',
      'button[aria-label*="new chat" i]',
      'a[aria-label*="new chat" i]',
      '[data-test-id*="new-chat" i]',
    ];

    let clickedBtn = null;
    for (const root of searchRoots) {
      for (const sel of directNewChatSelectors) {
        const els = deepQuerySelectorAll(sel, root);
        for (const el of els) {
          if (!isVisible(el)) continue;
          if (el.disabled || el.getAttribute("aria-disabled") === "true") continue;
          if (isChatHistoryLink(el)) continue;
          clickedBtn = el;
          break;
        }
        if (clickedBtn) break;
      }
      if (clickedBtn) break;

      const textBtn = findClickableMatching(/^new\s+chat$/i, root, {
        selector: 'button, a, [role="button"], [role="menuitem"]',
        excludeDisabled: true,
        excludeChatHistory: true,
      });
      if (textBtn) {
        clickedBtn = textBtn;
        break;
      }
    }

    if (clickedBtn) {
      clickedBtn.click();
      hudLog(`Clicked scoped New chat: ${cleanLabel(clickedBtn) || clickedBtn.tagName}`);
      // Verify post-click that responses cleared and URL is clean /app
      const verifyDeadline = Date.now() + 2400;
      while (Date.now() < verifyDeadline) {
        await sleep(200);
        if (getResponseNodes().length === 0 && isCleanGeminiAppUrl()) {
          return { reset: true, navigated: false };
        }
      }
      if (getResponseNodes().length === 0 && isCleanGeminiAppUrl()) {
        return { reset: true, navigated: false };
      }
      hudLog("New chat click did not yield clean /app thread — falling back to clean /app navigation");
    }

    // Fallback: navigate to clean /app with tabIntent + sessionStorage resume preserved (avoiding double-claim)
    if (!isCleanGeminiAppUrl() || getResponseNodes().length > 0) {
      const tid = (taskContext && taskContext.taskId) || runtimeState.taskId || null;
      if (tid && hasRecentFreshNavGuard(tid)) {
        hudLog("Clean /app reload already attempted recently for this task — continuing in place");
        return { reset: false, navigated: false };
      }
      if (tid) {
        saveClaimedResumeForReload(tid, taskContext && taskContext.claim, {
          mode: runtimeState.mode,
          surface: runtimeState.surface,
          port: runtimeState.port,
          model: runtimeState.model,
        });
      }
      const cleanUrl = getCleanGeminiAppUrl();
      hudLog(`Navigating to clean Gemini thread: ${cleanUrl}`);
      try {
        window.location.assign(cleanUrl);
      } catch (_) {
        window.location.href = cleanUrl;
      }
      return { reset: false, navigated: true };
    }

    return { reset: true, navigated: false };
  }

  async function trySelectAgentOnCleanApp() {
    const comp = await waitForComposer(6000);
    if (!comp) return false;
    const scope = getComposerContainer(comp);
    const pillSelector =
      'button, [role="radio"], [role="tab"], [role="switch"], [role="menuitem"], mat-button-toggle button, mat-chip, mat-chip-option';

    // 1. Direct Agent pill in composer toolbar
    const directAgentPill = findClickableMatching(/^(?:agent(?:\s+mode)?|gemini\s+agent)$/i, scope, {
      selector: pillSelector,
      excludeDisabled: true,
      excludeChatHistory: true,
    });
    if (directAgentPill) {
      if (!isControlActive(directAgentPill)) {
        directAgentPill.click();
        hudLog(`Selected composer Agent mode: ${cleanLabel(directAgentPill)}`);
        await sleep(600);
      } else {
        hudLog("Composer Agent mode already active on clean /app");
      }
      return true;
    }

    // 2. Tools -> Agent option in composer toolbar
    const toolsBtn = findClickableMatching(/^tools$/i, scope, {
      selector: 'button, [role="button"]',
      excludeDisabled: true,
      excludeChatHistory: true,
    });
    if (toolsBtn) {
      toolsBtn.click();
      hudLog("Opened composer Tools menu to check for Agent option");
      await sleep(450);
      const overlayRoots = deepQuerySelectorAll(
        '[role="menu"], .mat-mdc-menu-panel, .cdk-overlay-pane'
      ).filter((el) => isVisible(el));
      for (const overlay of overlayRoots) {
        const agentItem = findClickableMatching(
          /^(?:agent(?:\s+mode)?|gemini\s+agent)$/i,
          overlay,
          {
            selector: 'button, [role="menuitem"], [role="option"], [role="button"], mat-list-item',
            excludeDisabled: true,
          }
        );
        if (agentItem) {
          agentItem.click();
          hudLog(`Selected Tools → ${cleanLabel(agentItem)} on clean /app`);
          await sleep(700);
          return true;
        }
      }
      // Close Tools menu cleanly if Agent wasn't in it
      try {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      } catch (_) {}
      await sleep(200);
    }
    return false;
  }

  async function selectGeminiSurfaceMode(mode, taskContext = {}) {
    const m = (mode || "task").toLowerCase();
    hudLog(`Selecting Gemini Browser surface: ${m}`);
    await sleep(600);

    // ── AGENT MODE ──
    if (m === "agent") {
      const onAgentPath = /\/agent\b/i.test(window.location.pathname || "");

      // If currently on /agent with prior turns, first check for an in-view New task / New chat control
      if (onAgentPath && (getResponseNodes().length > 0 || getUserQueryNodes().length > 0)) {
        const mainOrHeader = [document.querySelector("main"), document.querySelector("header")].filter(Boolean);
        for (const root of mainOrHeader) {
          const inViewNew = findClickableMatching(/^(?:new\s+(?:task|chat)|start\s+new\s+(?:task|chat))$/i, root, {
            selector: 'button, [role="button"]',
            excludeDisabled: true,
            excludeChatHistory: true,
          });
          if (inViewNew) {
            inViewNew.click();
            hudLog(`Clicked in-view Agent reset: ${cleanLabel(inViewNew)}`);
            await sleep(1000);
            break;
          }
        }
      }

      // If not on /agent yet, ensure a clean /app thread and try Tools -> Agent / composer Agent first
      let selectedCleanAppAgent = false;
      if (!onAgentPath) {
        if (!isCleanGeminiAppUrl() || getResponseNodes().length > 0) {
          const resetRes = await clickScopedNewChat(taskContext);
          if (resetRes && resetRes.navigated) {
            return { handedOff: false, navigated: true, persistentAgent: false };
          }
        }
        if (isCleanGeminiAppUrl() && getResponseNodes().length === 0) {
          selectedCleanAppAgent = await trySelectAgentOnCleanApp();
        }
      }

      if (!selectedCleanAppAgent) {
        const sidebar = await ensureSidebarOpen();
        const navRoot = sidebar || document;
        const agentNav = findClickableMatching(/^agent$/i, navRoot, {
          selector: 'button, a, [role="button"], [role="menuitem"], [role="tab"], [role="listitem"]',
          excludeChatHistory: true,
        });
        if (agentNav) {
          if (!isControlActive(agentNav)) {
            agentNav.click();
            hudLog("Clicked sidebar: Agent");
            await sleep(1600);
          } else {
            hudLog("Sidebar Agent mode already active");
          }
        } else {
          hudLog("Sidebar Agent nav item not found — continuing on current view");
        }
      }

      await clickOnboardingButtons();
      await waitForComposer(15000);
      // Let Agent/Daily Brief view finish hydrating existing response nodes BEFORE snapshotting baselineNodes
      let prevCnt = getResponseNodes().length;
      let stableFor = 0;
      const settleDeadline = Date.now() + 3500;
      while (Date.now() < settleDeadline && stableFor < 1000) {
        await sleep(250);
        const curCnt = getResponseNodes().length;
        if (curCnt !== prevCnt) {
          prevCnt = curCnt;
          stableFor = 0;
        } else {
          stableFor += 250;
        }
      }
      const persistentAgent =
        /\/agent\b/i.test(window.location.pathname || "") || getResponseNodes().length > 0;
      return { handedOff: false, navigated: false, persistentAgent };
    }

    // ── NOTEBOOK / NOTEBOOKLM MODE ──
    if (m === "notebook" || m === "notebooklm") {
      // Already on notebooklm.google.com or notebook.google.com
      if (isNotebookHost()) {
        const isNotebookDetail = /\/notebook\/[^/]+/i.test(window.location.pathname || "");
        if (!isNotebookDetail) {
          const createNewBtn = findClickableMatching(
            /^(?:\+\s*)?(?:create\s+new(?:\s+notebook)?|new\s+notebook)$/i,
            document,
            { selector: 'button, a, [role="button"]', excludeDisabled: true }
          );
          if (createNewBtn) {
            createNewBtn.click();
            hudLog(`Clicked NotebookLM: ${cleanLabel(createNewBtn)}`);
            await sleep(1800);
          }
        }
        await handleNotebookAddSources(taskContext);
        await waitForComposer(15000);
        return { handedOff: false };
      }

      // On gemini.google.com: open sidebar -> New notebook (or expand Notebooks header first)
      const sidebar = await ensureSidebarOpen();
      const navRoot = sidebar || document;

      let newNb = findClickableMatching(/^(?:\+\s*)?new\s+notebook$/i, navRoot, {
        selector: 'button, a, [role="button"], [role="menuitem"], [role="listitem"]',
        excludeChatHistory: true,
      });

      if (!newNb) {
        const nbHeader = findClickableMatching(/^notebooks$/i, navRoot, {
          selector: 'button, a, [role="button"], [role="menuitem"], [role="listitem"], div[tabindex]',
          excludeChatHistory: true,
        });
        if (nbHeader) {
          nbHeader.click();
          hudLog("Expanded sidebar: Notebooks");
          await sleep(600);
          newNb = findClickableMatching(/^(?:\+\s*)?new\s+notebook$/i, navRoot, {
            selector: 'button, a, [role="button"], [role="menuitem"], [role="listitem"]',
            excludeChatHistory: true,
          });
        }
      }

      if (!newNb) {
        newNb = findClickableMatching(/^(?:\+\s*)?(?:new\s+notebook|create\s+new)$/i, document, {
          selector: 'button, a, [role="button"]',
          excludeChatHistory: true,
        });
      }

      if (newNb) {
        newNb.click();
        hudLog(`Clicked: ${cleanLabel(newNb)}`);
        await sleep(1300);

        // Unconditionally check if clicking + New notebook opened a child Notebook tab (incl. button-triggered background tabs)
        if (taskContext && taskContext.taskId) {
          const handoff = await sendBg({
            type: "AP_CHECK_HANDOFF",
            taskId: taskContext.taskId,
            port: runtimeState.port,
          });
          if (handoff && handoff.handedOff) {
            hudLog(`Notebook task handed off to child tab #${handoff.toTabId}`);
            return { handedOff: true };
          }
        }

        // Case (a): Modal dialog asking for notebook title (not Add sources)
        const dialogs = getOpenDialogs();
        for (const dlg of dialogs) {
          const dlgText = dlg.innerText || "";
          if (/(?:add sources?|copied text|paste text)/i.test(dlgText)) {
            continue;
          }
          const titleInput = deepQuerySelectorAll(
            'input[type="text"], input:not([type]), textarea',
            dlg
          ).find((el) => isEditableInput(el, { allowBehindBackdrop: true }));
          const confirmBtn = findClickableMatching(/^(?:create|save|done|continue)$/i, dlg, {
            selector: 'button, [role="button"]',
          });
          if (titleInput && confirmBtn) {
            const nbTitle = `AI-Personas · ${taskContext.taskId || "Notebook"}`;
            titleInput.focus();
            await sleep(80);
            setNativeInputValue(titleInput, nbTitle);
            hudLog(`Filled notebook title: ${nbTitle}`);
            await sleep(300);
            // Re-find confirmBtn after input enables it
            const enabledConfirm =
              findClickableMatching(/^(?:create|save|done|continue)$/i, dlg, {
                selector: 'button, [role="button"]',
                excludeDisabled: true,
              }) || confirmBtn;
            enabledConfirm.click();
            hudLog(`Clicked dialog confirm: ${cleanLabel(enabledConfirm)}`);
            await sleep(1600);
            break;
          }
        }

        // Case (b): If still on NotebookLM dashboard after SPA navigation
        if (isNotebookHost()) {
          const createNewBtn = findClickableMatching(
            /^(?:\+\s*)?(?:create\s+new(?:\s+notebook)?|new\s+notebook)$/i,
            document,
            { selector: 'button, a, [role="button"]', excludeDisabled: true }
          );
          if (createNewBtn && !findComposer()) {
            createNewBtn.click();
            await sleep(1600);
          }
        }

        // Case (c): Handle "Add sources" dialog / disabled chat textarea
        await handleNotebookAddSources(taskContext);
      } else {
        hudLog("New notebook button not found — checking Add sources / composer");
        await handleNotebookAddSources(taskContext);
      }

      await waitForComposer(15000);
      return { handedOff: false };
    }

    // ── CHAT MODE ──
    if (m === "chat" || m === "planning") {
      const offLanding = !isCleanGeminiAppUrl();
      if (getResponseNodes().length > 0 || offLanding) {
        const resetRes = await clickScopedNewChat(taskContext);
        if (resetRes && resetRes.navigated) {
          return { handedOff: false, navigated: true };
        }
      }
      const comp = await waitForComposer(15000);
      const scope = getComposerContainer(comp);
      const pillSelector =
        'button, [role="radio"], [role="tab"], [role="switch"], mat-button-toggle button, mat-chip, mat-chip-option';
      const chatPill = findClickableMatching(/^chat$/i, scope, { selector: pillSelector });
      if (chatPill) {
        if (isControlActive(chatPill)) {
          hudLog("Composer mode already active: Chat");
        } else {
          chatPill.click();
          hudLog("Selected composer mode: Chat");
          await sleep(500);
        }
      }
      return { handedOff: false, navigated: false };
    }

    // ── TASK MODE (default) ──
    const offLanding = !isCleanGeminiAppUrl();
    if (getResponseNodes().length > 0 || offLanding) {
      const resetRes = await clickScopedNewChat(taskContext);
      if (resetRes && resetRes.navigated) {
        return { handedOff: false, navigated: true };
      }
    }
    const comp = await waitForComposer(15000);
    const scope = getComposerContainer(comp);
    const pillSelector =
      'button, [role="radio"], [role="tab"], [role="switch"], mat-button-toggle button, mat-chip, mat-chip-option';
    const taskPill =
      findClickableMatching(/^tasks?$/i, scope, { selector: pillSelector }) ||
      findClickableMatching(/^tasks?$/i, document.querySelector("main") || document, {
        selector: pillSelector,
        excludeChatHistory: true,
      });

    if (taskPill) {
      if (isControlActive(taskPill)) {
        hudLog("Composer mode already active: Task");
      } else {
        taskPill.click();
        hudLog(`Selected composer mode: ${cleanLabel(taskPill)}`);
        await sleep(600);
      }
    }
    if (await clickOnboardingButtons()) {
      await waitForComposer(12000);
    }
    return { handedOff: false };
  }

  // ── Send Button, Stop Button, & Generation State ──

  const SEND_EXCLUDE_RE = /(?:feedback|share|email)/i;

  function isCandidateSendButton(el) {
    if (!isVisible(el)) return false;
    if (el.disabled || el.getAttribute("aria-disabled") === "true") return false;
    if (el.classList.contains("disabled")) return false;
    const checks = [
      el.getAttribute("aria-label") || "",
      el.getAttribute("mattooltip") || "",
      el.getAttribute("title") || "",
      cleanLabel(el),
      el.innerText || "",
    ];
    for (const c of checks) {
      if (SEND_EXCLUDE_RE.test(c)) return false;
    }
    return true;
  }

  function findSendButton(comp) {
    const selectors = [
      'button[aria-label*="Send" i]',
      'button[aria-label*="Submit" i]',
      'button[data-test-id*="send" i]',
      "button.send-button",
      "button.submit-button",
      'button[mattooltip*="Send" i]',
      'button[type="submit"]',
    ];
    const scope = getComposerContainer(comp);
    const roots = scope && scope !== document ? [scope, document] : [document];

    for (const root of roots) {
      for (const sel of selectors) {
        const els = deepQuerySelectorAll(sel, root);
        for (const el of els) {
          if (root === document && el.closest("header, bard-sidenav, side-navigation-content, mat-sidenav")) {
            continue;
          }
          if (isCandidateSendButton(el)) {
            return el;
          }
        }
      }
    }
    return null;
  }

  async function waitForEnabledSendButton(comp, timeoutMs = SEND_POLL_TIMEOUT_MS) {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      if (runtimeState.cancelled) return null;
      const btn = findSendButton(comp);
      if (btn) return btn;
      await sleep(120);
    }
    return null;
  }

  function findStopButton() {
    const selectors = [
      'button[aria-label*="Stop" i]',
      'button[data-test-id*="stop" i]',
      '[aria-label*="Stop generating" i]',
      '[aria-label*="Stop response" i]',
    ];
    for (const sel of selectors) {
      const els = deepQuerySelectorAll(sel);
      for (const el of els) {
        if (
          isVisible(el) &&
          !(el.closest && el.closest(SIDEBAR_EXCLUDE_SELECTOR))
        ) {
          return el;
        }
      }
    }
    const stopIcons = deepQuerySelectorAll(
      'mat-icon[fonticon="stop"], mat-icon[data-mat-icon-name="stop"], mat-icon'
    );
    for (const icon of stopIcons) {
      if (!isVisible(icon)) continue;
      if (icon.closest && icon.closest(SIDEBAR_EXCLUDE_SELECTOR)) continue;
      const iconName = (
        icon.getAttribute("fonticon") ||
        icon.getAttribute("data-mat-icon-name") ||
        icon.textContent ||
        ""
      )
        .trim()
        .toLowerCase();
      if (iconName === "stop" || iconName === "stop_circle") {
        const btn = icon.closest('button, [role="button"]');
        if (
          btn &&
          isVisible(btn) &&
          !(btn.closest && btn.closest(SIDEBAR_EXCLUDE_SELECTOR))
        ) {
          return btn;
        }
      }
    }
    return null;
  }

  function clickStopButton() {
    const stopBtn = findStopButton();
    if (stopBtn) {
      try {
        stopBtn.click();
        hudLog("Clicked Gemini Stop button");
        return true;
      } catch (_) {}
    }
    return false;
  }

  function findCancelGenerationModal() {
    if (isSorryCaptchaOrSignInPage()) {
      return null;
    }
    const dialogs = getOpenDialogs();
    for (const dialog of dialogs) {
      const rawText = String(dialog.innerText || dialog.textContent || "")
        .replace(/\s+/g, " ")
        .trim();
      if (!rawText) continue;
      if (!CANCEL_GENERATION_DIALOG_RE.test(rawText)) continue;
      if (SECURITY_OR_TOS_DIALOG_RE.test(rawText)) continue;

      // Reject any dialog hosting a reCAPTCHA iframe
      try {
        const captchaFrames = deepQuerySelectorAll(
          'iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]',
          dialog
        );
        if (captchaFrames.some((f) => isVisible(f, { requireInViewport: false }))) {
          continue;
        }
      } catch (_) {}

      const buttons = deepQuerySelectorAll('button, [role="button"]', dialog);
      for (const btn of buttons) {
        if (!isVisible(btn)) continue;
        if (btn.disabled || btn.getAttribute("aria-disabled") === "true") continue;
        const txt = cleanText(btn);
        const label = cleanLabel(btn);
        const matched = YES_CANCEL_BTN_RE.test(txt) || YES_CANCEL_BTN_RE.test(label);
        if (!matched) continue;
        if (SECURITY_OR_TOS_DIALOG_RE.test(txt) || SECURITY_OR_TOS_DIALOG_RE.test(label)) {
          continue;
        }
        return { dialog, confirmButton: btn };
      }
    }
    return null;
  }

  async function confirmCancelGenerationDialog(maxWaitMs = 1800) {
    const waitMs = Math.max(0, Number(maxWaitMs) || 0);
    const deadline = Date.now() + waitMs;
    while (true) {
      const modal = findCancelGenerationModal();
      if (modal && modal.confirmButton) {
        try {
          modal.confirmButton.click();
          hudLog("Confirmed Gemini 'Cancel response generation?' dialog (Yes, cancel)");
        } catch (_) {
          return false;
        }
        if (waitMs > 0) {
          const closeDeadline = Date.now() + Math.min(350, waitMs);
          while (Date.now() < closeDeadline) {
            await sleep(40);
            if (!findCancelGenerationModal()) break;
          }
        }
        return true;
      }
      if (Date.now() >= deadline) {
        return false;
      }
      await sleep(Math.min(80, Math.max(15, deadline - Date.now())));
    }
  }

  async function stopGenerationAndConfirm({ waitForModalMs = 1800 } = {}) {
    const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
    const effectiveWaitMs =
      waitForModalMs === 1800 &&
      hooks &&
      hooks.cancelModalWaitMs !== undefined &&
      Number.isFinite(Number(hooks.cancelModalWaitMs)) &&
      Number(hooks.cancelModalWaitMs) >= 0
        ? Number(hooks.cancelModalWaitMs)
        : Math.max(0, Number(waitForModalMs) || 0);

    if (isSorryCaptchaOrSignInPage()) {
      return { stopped: false, confirmedModal: false };
    }

    let confirmedModal = false;
    const existingModal = findCancelGenerationModal();
    if (existingModal && existingModal.confirmButton) {
      try {
        existingModal.confirmButton.click();
        hudLog("Confirmed Gemini 'Cancel response generation?' dialog (Yes, cancel)");
        confirmedModal = true;
      } catch (_) {}
    }

    const stopped = clickStopButton();
    if (!confirmedModal && stopped) {
      confirmedModal = await confirmCancelGenerationDialog(effectiveWaitMs);
    } else if (!confirmedModal) {
      confirmedModal = await confirmCancelGenerationDialog(0);
    }
    return { stopped, confirmedModal };
  }

  function isGeminiGenerating() {
    if (findStopButton()) return true;
    const spinnerSelectors = [
      'mat-icon[fonticon="stop"]',
      'mat-icon[data-mat-icon-name="stop"]',
      '[aria-busy="true"]',
      ".loading-indicator",
      "mat-progress-spinner",
      ".response-streaming",
      ".thinking-indicator",
      'bard-avatar[aria-label*="thinking" i]',
    ];
    for (const sel of spinnerSelectors) {
      const els = deepQuerySelectorAll(sel);
      if (
        els.some(
          (el) =>
            isVisible(el) &&
            !(
              el.closest &&
              el.closest("bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role='navigation']")
            )
        )
      ) {
        return true;
      }
    }
    return false;
  }

  async function verifySubmission(comp, baselineNodes, initialLen, waitMs = 2800) {
    const start = Date.now();
    while (Date.now() - start < waitMs) {
      if (runtimeState.cancelled) return true;
      if (isGeminiGenerating()) return true;
      const currentNodes = getResponseNodes();
      if (currentNodes.some((n) => !baselineNodes.has(n))) return true;
      const curTextLen = getComposerText(comp).trim().length;
      if (curTextLen === 0 || (initialLen > 20 && curTextLen < initialLen * 0.25)) {
        return true;
      }
      await sleep(150);
    }
    return false;
  }

  async function submitPromptToGemini(text, baselineNodes) {
    const comp = await waitForComposer(15000);
    if (!comp) {
      throw new Error("Could not find enabled Gemini/Notebook composer input on page");
    }

    if (comp.tagName === "TEXTAREA" || comp.tagName === "INPUT") {
      comp.focus();
      await sleep(80);
      setNativeInputValue(comp, text);
    } else {
      await fillContentEditableComposer(comp, text);
    }

    const initialLen = getComposerText(comp).trim().length;
    if (initialLen === 0) {
      throw new Error("Failed to insert prompt text into composer");
    }

    // Poll Send button up to 4s until enabled
    const sendBtn = await waitForEnabledSendButton(comp, SEND_POLL_TIMEOUT_MS);
    if (sendBtn) {
      sendBtn.click();
    } else {
      comp.focus();
      comp.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          which: 13,
          bubbles: true,
          cancelable: true,
        })
      );
    }

    // Verify composer cleared or generation started
    let submitted = await verifySubmission(comp, baselineNodes, initialLen, 2800);
    if (!submitted && !runtimeState.cancelled) {
      hudLog("Submission not yet detected — retrying Send…");
      const retryBtn = findSendButton(comp);
      if (retryBtn) {
        retryBtn.click();
      } else {
        comp.focus();
        comp.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "Enter",
            code: "Enter",
            keyCode: 13,
            which: 13,
            bubbles: true,
            cancelable: true,
          })
        );
      }
      submitted = await verifySubmission(comp, baselineNodes, initialLen, 2500);
    }

    if (!submitted && !runtimeState.cancelled) {
      throw new Error("Prompt submission did not clear composer or start generation");
    }
  }

  // ── Response & Thought Extraction (Gemini + NotebookLM, Leaf-Only) ──

  function filterOuterElements(els) {
    return els.filter((el) => !els.some((other) => other !== el && other.contains(el)));
  }

  function filterLeafElements(els) {
    return els.filter((el) => !els.some((other) => other !== el && el.contains(other)));
  }

  function getResponseNodes() {
    const selectors = isNotebookHost()
      ? [
          "chat-message .to-user-container",
          ".to-user-message-card-content",
          "chat-panel labs-tailwind-doc-viewer",
          "labs-tailwind-doc-viewer",
          ".chat-message-assistant",
        ]
      : [
          "model-response",
          '[data-test-id*="model-response"]',
          "response-container",
          "message-content",
          "chat-message .to-user-container",
          ".to-user-message-card-content",
          "labs-tailwind-doc-viewer",
          ".chat-message-assistant",
        ];

    for (const sel of selectors) {
      const found = deepQuerySelectorAll(sel).filter((el) =>
        isVisible(el, { requireInViewport: false })
      );
      if (found.length > 0) {
        return filterOuterElements(found);
      }
    }
    return [];
  }

  function getArtifactNodes() {
    const selectors = [
      "immersive-panel",
      "deep-research-immersive-panel",
      "artifact-container",
      '[data-test-id*="artifact" i]',
      '[data-test-id*="canvas" i]',
      ".canvas-container",
      ".immersive-editor",
    ];
    const found = [];
    for (const sel of selectors) {
      const els = deepQuerySelectorAll(sel).filter((el) =>
        isVisible(el, { requireInViewport: false })
      );
      for (const el of els) found.push(el);
    }
    return filterOuterElements(found);
  }

  function autoExpandCollapsedThoughts(node) {
    const thoughtContainers = deepQuerySelectorAll("model-thoughts", node);
    for (const tc of thoughtContainers) {
      if (expandedThoughtNodes.has(tc)) continue;
      const toggle =
        deepQuerySelectorAll(
          'button[aria-expanded="false"], button[aria-label*="thought" i], button[aria-label*="thinking" i], [data-test-id*="thought"] button, .thoughts-header button',
          tc
        ).find((b) => isVisible(b, { requireInViewport: false })) || null;
      if (!toggle) continue;

      const ariaExpanded = toggle.getAttribute("aria-expanded");
      const contentEl = deepQuerySelectorAll(".markdown, .thoughts-content", tc)[0];
      const looksCollapsed =
        ariaExpanded === "false" ||
        !contentEl ||
        !isVisible(contentEl, { requireInViewport: false }) ||
        contentEl.getBoundingClientRect().height < 12;

      expandedThoughtNodes.add(tc);
      if (looksCollapsed) {
        try {
          toggle.click();
        } catch (_) {}
      }
    }
  }

  const LIVE_DOM_BASE_EXCLUDE_SELECTOR = [
    "mat-icon",
    ".mat-icon",
    ".google-symbols",
    ".material-icons",
    ".material-symbols-outlined",
    ".material-symbols-rounded",
    "message-actions",
    ".message-actions",
    ".response-footer",
    ".action-buttons",
    ".feedback-buttons",
    ".code-block-decoration",
    ".copy-button",
    ".cdk-visually-hidden",
    ".sr-only",
    ".visually-hidden",
    '[aria-hidden="true"]',
    "svg",
    "script",
    "style",
    "noscript",
    'button[aria-label*="copy" i]',
    'button[aria-label*="more" i]',
    'button[aria-label*="reply" i]',
    'button[aria-label*="thumb" i]',
    'button[aria-label*="share" i]',
    'button[aria-label*="download" i]',
  ].join(", ");

  const LIVE_DOM_TOOL_TRACE_SELECTOR = [
    '[data-test-id*="search" i]',
    '[data-test-id*="memory" i]',
    '[data-test-id*="tool-call" i]',
    '[data-test-id*="tool-step" i]',
    '[data-test-id*="research-step" i]',
    '[data-test-id*="task-progress" i]',
    '[data-test-id*="progress-step" i]',
    '[data-test-id*="step" i]',
    '[class*="tool-call" i]',
    '[class*="tool-step" i]',
    '[class*="tool-trace" i]',
    '[class*="memory-trace" i]',
    '[class*="memory-recall" i]',
    '[class*="memory-chip" i]',
    '[class*="memory-card" i]',
    '[class*="search-chip" i]',
    '[class*="search-step" i]',
    '[class*="search-query" i]',
    '[class*="research-step" i]',
    '[class*="task-progress" i]',
    '[class*="step" i]',
    "search-entry-point",
    "sources-carousel",
    "deep-research",
    "deep-research-steps",
    "research-steps",
    "task-progress",
    "tool-call",
    "tool-calls",
    "memory-card",
    "memory-recall",
    "search-chip",
    "search-chips",
  ].join(", ");
  const LIVE_DOM_DEDICATED_TRACE_TAG_SELECTOR =
    "search-entry-point, sources-carousel, deep-research-steps, research-steps, task-progress, tool-call, tool-calls, memory-card, memory-recall, search-chip, search-chips";
  const LIVE_DOM_PRIMARY_BODY_SELECTOR =
    "model-response, response-container, message-content, .markdown, .response-content, .to-user-message-card-content, labs-tailwind-doc-viewer, immersive-panel, deep-research-immersive-panel, artifact-container";
  const LIVE_DOM_THOUGHT_EXCLUDE_SELECTOR = `model-thoughts, [data-test-id*="thought" i], ${LIVE_DOM_DEDICATED_TRACE_TAG_SELECTOR}`;
  const LIVE_DOM_THOUGHT_HEADER_EXCLUDE_SELECTOR =
    "button.thoughts-header-button, button[aria-expanded], .thoughts-header";
  const LIVE_DOM_BLOCK_TAG_RE =
    /^(?:ADDRESS|ARTICLE|ASIDE|BLOCKQUOTE|DD|DETAILS|DIALOG|DIV|DL|DT|FIELDSET|FIGCAPTION|FIGURE|FOOTER|FORM|H[1-6]|HEADER|HGROUP|HR|LI|MAIN|NAV|OL|P|PRE|SECTION|SUMMARY|TABLE|TBODY|TFOOT|THEAD|TR|UL|CODE-BLOCK|MODEL-RESPONSE|MESSAGE-CONTENT|RESPONSE-CONTAINER|EXPANSION-PANEL|MAT-EXPANSION-PANEL|TASK-CARD|RESEARCH-STEPS|DEEP-RESEARCH-CARD|IMMERSIVE-PANEL|ARTIFACT-CONTAINER)$/i;
  const LIVE_DOM_CELL_TAG_RE = /^(?:TD|TH)$/i;

  function matchesDomSelector(el, selector) {
    if (!el || typeof el.matches !== "function" || !selector) return false;
    try {
      return el.matches(selector);
    } catch (_) {
      return false;
    }
  }

  function extractLiveDomText(rootEl, opts = {}) {
    if (!rootEl) return "";
    const stripThoughts = opts.stripThoughts !== false;
    const excludeNodes = opts.excludeNodes instanceof Set ? opts.excludeNodes : null;
    const getStyle =
      typeof opts.getComputedStyle === "function"
        ? opts.getComputedStyle
        : typeof window !== "undefined" && typeof window.getComputedStyle === "function"
        ? (el) => window.getComputedStyle(el)
        : null;
    const excludeSelector = stripThoughts
      ? `${LIVE_DOM_BASE_EXCLUDE_SELECTOR}, ${LIVE_DOM_THOUGHT_EXCLUDE_SELECTOR}`
      : `${LIVE_DOM_BASE_EXCLUDE_SELECTOR}, ${LIVE_DOM_THOUGHT_HEADER_EXCLUDE_SELECTOR}`;

    const endsWithNewline = (arr) => arr.length > 0 && arr[arr.length - 1].endsWith("\n");
    const endsWithWhitespace = (arr) => arr.length > 0 && /\s$/.test(arr[arr.length - 1]);

    const walk = (node, inPre, preserveNewlines) => {
      if (!node) return "";
      const nodeType = node.nodeType;
      if (nodeType === 3) {
        // TEXT_NODE
        const raw = String(node.nodeValue || "");
        if (!raw) return "";
        if (inPre) return raw;
        if (preserveNewlines) {
          return raw.replace(/\r\n?/g, "\n").replace(/[ \t]+/g, " ");
        }
        const collapsed = raw.replace(/[ \t\r\n]+/g, " ");
        return collapsed;
      }
      if (nodeType !== 1 && nodeType !== 11) {
        // Not ELEMENT_NODE or DOCUMENT_FRAGMENT_NODE (ShadowRoot)
        return "";
      }

      const tag = String(node.tagName || "").toUpperCase();
      let nodeStyle = null;
      if (nodeType === 1 && getStyle) {
        try {
          nodeStyle = getStyle(node);
        } catch (_) {}
      }
      if (nodeType === 1 && node !== rootEl) {
        if (stripThoughts && excludeNodes && excludeNodes.has(node)) {
          return "";
        }
        if (
          typeof node.getAttribute === "function" &&
          node.getAttribute("aria-hidden") === "true"
        ) {
          return "";
        }
        if (matchesDomSelector(node, excludeSelector)) {
          return "";
        }
        if (
          nodeStyle &&
          (nodeStyle.display === "none" ||
            nodeStyle.visibility === "hidden" ||
            nodeStyle.visibility === "collapse")
        ) {
          return "";
        }
      }

      if (tag === "BR" || tag === "HR") {
        return "\n";
      }

      const nextInPre = inPre || tag === "PRE" || tag === "CODE";
      const ws = String((nodeStyle && nodeStyle.whiteSpace) || "").toLowerCase();
      const nextPreserveNewlines =
        preserveNewlines || ws === "pre" || ws === "pre-wrap" || ws === "pre-line";
      const children = node.shadowRoot
        ? Array.from(node.shadowRoot.childNodes || [])
        : Array.from(node.childNodes || []);

      const parts = [];
      for (let i = 0; i < children.length; i++) {
        const child = children[i];
        const chunk = walk(child, nextInPre, nextPreserveNewlines);
        if (!chunk) continue;

        if (child.nodeType === 1 && !nextInPre) {
          const childTag = String(child.tagName || "").toUpperCase();
          let childStyle = null;
          if (getStyle) {
            try {
              childStyle = getStyle(child);
            } catch (_) {}
          }
          const display = String((childStyle && childStyle.display) || "").toLowerCase();
          const isBlock =
            LIVE_DOM_BLOCK_TAG_RE.test(childTag) ||
            /^(?:block|flex|grid|list-item|table|table-row|flow-root)$/.test(display);
          const isSpacedInline =
            !isBlock &&
            (LIVE_DOM_CELL_TAG_RE.test(childTag) ||
              /^(?:inline-block|inline-flex|inline-grid|table-cell)$/.test(display) ||
              childTag.includes("-"));

          const trimmedChunk = isBlock ? chunk.replace(/^[ \t]+|[ \t]+$/g, "") : chunk;
          if (!trimmedChunk) continue;

          if (isBlock) {
            if (parts.length > 0 && !endsWithNewline(parts)) {
              parts.push("\n");
            }
            parts.push(trimmedChunk);
            if (!trimmedChunk.endsWith("\n")) {
              parts.push("\n");
            }
          } else if (isSpacedInline) {
            const cleanedInline = trimmedChunk.replace(/^[ \t]+/, "");
            if (!cleanedInline) continue;
            if (parts.length > 0 && !endsWithWhitespace(parts) && !/^\s/.test(cleanedInline)) {
              parts.push(" ");
            }
            parts.push(cleanedInline);
          } else {
            parts.push(trimmedChunk);
          }
        } else {
          if (!nextInPre && chunk === " " && (parts.length === 0 || endsWithWhitespace(parts))) {
            continue;
          }
          parts.push(chunk);
        }
      }
      return parts.join("");
    };

    return walk(rootEl, false, false)
      .replace(/\b(?:replymore_horiz|more_horiz|more_vert|content_copy|thumb_up|thumb_down)\b/g, "")
      .replace(/[ \t]+\n/g, "\n")
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  function isToolTraceContainer(el) {
    if (!el || !matchesDomSelector(el, LIVE_DOM_TOOL_TRACE_SELECTOR)) return false;
    if (matchesDomSelector(el, LIVE_DOM_PRIMARY_BODY_SELECTOR)) return false;

    const rawText = extractLiveDomText(el, { stripThoughts: false });
    if (rawText && parseAcpCalls(rawText).length > 0) {
      return false;
    }

    // If a generic class/data-test-id match sits inside .markdown prose and holds real non-transient content, preserve it
    if (
      typeof el.closest === "function" &&
      el.closest(".markdown") &&
      !matchesDomSelector(el, LIVE_DOM_DEDICATED_TRACE_TAG_SELECTOR) &&
      rawText &&
      !isTransientTaskStatusText(rawText)
    ) {
      return false;
    }

    // Protect wrappers (e.g. <deep-research> or search-grounded parents) that enclose a real non-transient answer body
    const nestedBodies = deepQuerySelectorAll(
      ".markdown, message-content, .response-content, .to-user-message-card-content, labs-tailwind-doc-viewer, immersive-panel, deep-research-immersive-panel, artifact-container",
      el
    ).filter((b) => isVisible(b, { requireInViewport: false }));
    for (const bodyEl of nestedBodies) {
      const bodyText = extractLiveDomText(bodyEl, { stripThoughts: false });
      if (bodyText && !isTransientTaskStatusText(bodyText)) {
        return false;
      }
    }

    return true;
  }

  function isContainedInAny(el, containers) {
    for (let i = 0; i < containers.length; i++) {
      const c = containers[i];
      if (c === el || (typeof c.contains === "function" && c.contains(el))) {
        return true;
      }
    }
    return false;
  }

  function extractNodeThoughtAndText(node) {
    if (!node) return { thought: "", text: "" };

    autoExpandCollapsedThoughts(node);

    // Leaf-only thought extraction via live-DOM walker (eliminates 2x-8x parent+child duplication)
    const thoughtSelectors =
      'model-thoughts .markdown, model-thoughts .thoughts-content, [data-test-id*="thought-content" i], model-thoughts';
    const rawThoughtMatches = deepQuerySelectorAll(thoughtSelectors, node).filter((el) =>
      isVisible(el, { requireInViewport: false })
    );
    const leafThoughtEls = filterLeafElements(rawThoughtMatches);

    // Also route Gemini Carbon tool-step / search-chip / memory-trace / research-progress containers to thought
    const rawTraceMatches = deepQuerySelectorAll(LIVE_DOM_TOOL_TRACE_SELECTOR, node).filter(
      (el) =>
        isVisible(el, { requireInViewport: false }) &&
        !el.closest('model-thoughts, [data-test-id*="thought" i]') &&
        isToolTraceContainer(el)
    );
    const traceEls = filterOuterElements(rawTraceMatches);
    const traceElSet = new Set(traceEls);

    const thoughtChunks = [];
    const seenThoughtChunks = new Set();
    const pushThoughtChunk = (rawChunk) => {
      const cleaned = String(rawChunk || "")
        .replace(/^(?:show|hide)\s+thinking\s*/i, "")
        .trim();
      if (!cleaned || seenThoughtChunks.has(cleaned)) return;
      seenThoughtChunks.add(cleaned);
      thoughtChunks.push(cleaned);
    };
    for (const el of leafThoughtEls) {
      pushThoughtChunk(extractLiveDomText(el, { stripThoughts: false }));
    }
    for (const el of traceEls) {
      pushThoughtChunk(extractLiveDomText(el, { stripThoughts: false }));
    }
    const thought = thoughtChunks.join("\n").trim();

    const bodySelectors =
      ".markdown, message-content, .response-content, .to-user-message-card-content, labs-tailwind-doc-viewer";
    const rawBodyMatches = deepQuerySelectorAll(bodySelectors, node).filter(
      (el) =>
        isVisible(el, { requireInViewport: false }) &&
        !el.closest('model-thoughts, [data-test-id*="thought" i]') &&
        !isContainedInAny(el, traceEls)
    );
    const leafBodyEls = filterLeafElements(rawBodyMatches);

    let text = "";
    if (leafBodyEls.length > 0) {
      text = leafBodyEls
        .map((el) => extractLiveDomText(el, { stripThoughts: true, excludeNodes: traceElSet }))
        .filter(Boolean)
        .join("\n\n");
    } else {
      text = extractLiveDomText(node, { stripThoughts: true, excludeNodes: traceElSet });
    }

    if (thought && text.startsWith(thought)) {
      text = text.slice(thought.length).trim();
    }

    return { thought, text };
  }

  // ── Longest-Common-Prefix Streaming Delta (Guarded Against Mid-Stream Reformat / Shrink) ──

  function computeLcpDeltaWithBaseline(prev, next) {
    const p = String(prev || "");
    const n = String(next || "");
    if (!n || n === p) return { delta: "", baseline: p };
    if (!p) return { delta: n, baseline: n };

    let lcp = 0;
    const max = Math.min(p.length, n.length);
    while (lcp < max && p.charCodeAt(lcp) === n.charCodeAt(lcp)) {
      lcp += 1;
    }

    if (lcp === p.length) {
      return { delta: n.slice(lcp), baseline: n };
    }
    if (lcp === n.length) {
      // Transient DOM shrink (e.g. cursor/loading token removed): keep longer baseline until growth resumes
      return { delta: "", baseline: p };
    }
    if (p.length - lcp <= 64) {
      // Small tail edit/reformat near the end of previous text
      return { delta: n.slice(lcp), baseline: n };
    }
    // Earlier DOM mutation (e.g. markdown/table/code-block reformat near the top):
    // locate tail anchor so we never re-emit thousands of already-streamed characters.
    const anchorLen = Math.min(40, p.length);
    const anchor = p.slice(-anchorLen);
    const pos = n.lastIndexOf(anchor);
    if (pos !== -1) {
      return { delta: n.slice(pos + anchorLen), baseline: n };
    }
    if (n.length > p.length) {
      return { delta: n.slice(p.length), baseline: n };
    }
    return { delta: "", baseline: p };
  }

  function computeLcpDelta(prev, next) {
    return computeLcpDeltaWithBaseline(prev, next).delta;
  }

  // ── Robust <acp_call> / Fenced / Standalone Allowlisted JSON Parsing ──

  function decodeHtmlEntities(str) {
    return String(str || "")
      .replace(/&lt;/gi, "<")
      .replace(/&gt;/gi, ">")
      .replace(/&quot;/gi, '"')
      .replace(/&#39;|&apos;/gi, "'")
      .replace(/&amp;/gi, "&");
  }

  function normalizeScrapedText(text) {
    if (!text) return "";
    let norm = decodeHtmlEntities(text);
    norm = norm
      .replace(/[\u201c\u201d\u201e\u201f]/g, '"')
      .replace(/[\u2018\u2019]/g, "'")
      .replace(/\u00a0/g, " ")
      .replace(/[\u200b\u200c\u200d\ufeff]/g, "");
    // Strip Gemini DOM code-block headers/footers rendered into text
    norm = norm.replace(
      /^[ \t]*(?:json|xml|html|text|plaintext|acp_call|acp-call)[ \t]*\r?\n[ \t]*(?:copy code|content_copy)[ \t]*\r?\n/gim,
      ""
    );
    norm = norm.replace(/^[ \t]*(?:copy code|content_copy)[ \t]*\r?\n?/gim, "");
    norm = norm.replace(/^[ \t]*use code with caution\.?[ \t]*\r?\n?/gim, "");
    return norm;
  }

  function stripCodeHeaderNoise(raw) {
    let s = normalizeScrapedText(raw).trim();
    // Strip markdown code fences
    s = s
      .replace(/^```(?:acp_call|acp-call|json|xml|text|plaintext)?\s*/i, "")
      .replace(/\s*```$/i, "")
      .trim();
    // Strip Gemini rendered code-card headers ("json\nCopy code\n", "Copy code ", etc.)
    s = s
      .replace(
        /^(?:(?:acp_call|acp-call|json|xml|text|plaintext)\s*(?:\r?\n\s*)?)?(?:copy\s+code|content_copy)\s*/i,
        ""
      )
      .trim();
    return s;
  }

  function isPlaceholderExampleCall(call) {
    const args = (call && call.arguments) || {};
    for (const v of Object.values(args)) {
      if (
        typeof v === "string" &&
        (v.trim() === "..." ||
          v.trim() === "<full grounded result>" ||
          v.trim() === "<grounded result>")
      ) {
        return true;
      }
    }
    return false;
  }

  function tryParseToolJson(rawCandidate) {
    const cleaned = stripCodeHeaderNoise(rawCandidate);
    if (!cleaned) return null;
    const attempts = [cleaned];
    // Fallback: extract outer {...} if extra prose surrounds JSON inside a tag/block
    const firstBrace = cleaned.indexOf("{");
    const lastBrace = cleaned.lastIndexOf("}");
    if (firstBrace >= 0 && lastBrace > firstBrace && (firstBrace > 0 || lastBrace < cleaned.length - 1)) {
      attempts.push(cleaned.slice(firstBrace, lastBrace + 1));
    }
    for (const candidate of attempts) {
      try {
        const obj = JSON.parse(candidate);
        if (!obj || typeof obj !== "object" || Array.isArray(obj)) continue;
        const rawTool =
          typeof obj.tool === "string" && obj.tool.trim()
            ? obj.tool.trim()
            : typeof obj.name === "string" && obj.name.trim()
            ? obj.name.trim()
            : null;
        if (!rawTool) continue;
        const args = obj.arguments === undefined || obj.arguments === null ? {} : obj.arguments;
        if (typeof args !== "object" || Array.isArray(args)) continue;
        return {
          tool: rawTool,
          arguments: args,
          raw: candidate,
        };
      } catch (_) {}
    }
    return null;
  }

  function stableStringify(value) {
    if (value === null || typeof value !== "object") {
      return JSON.stringify(value);
    }
    if (Array.isArray(value)) {
      return "[" + value.map(stableStringify).join(",") + "]";
    }
    const keys = Object.keys(value).sort();
    return "{" + keys.map((k) => JSON.stringify(k) + ":" + stableStringify(value[k])).join(",") + "}";
  }

  function extractBalancedJsonObjects(text) {
    const objects = [];
    if (!text) return objects;
    const len = text.length;
    let i = 0;
    while (i < len) {
      const start = text.indexOf("{", i);
      if (start === -1) break;
      // Fast exit if no personas_ tool reference remains in the rest of text
      if (text.indexOf("personas_", start) === -1) break;

      let depth = 0;
      let inString = false;
      let escaped = false;
      let endIdx = -1;
      for (let j = start; j < len; j++) {
        const ch = text[j];
        if (inString) {
          if (escaped) {
            escaped = false;
          } else if (ch === "\\") {
            escaped = true;
          } else if (ch === '"') {
            inString = false;
          }
        } else {
          if (ch === '"') {
            inString = true;
          } else if (ch === "{") {
            depth += 1;
          } else if (ch === "}") {
            depth -= 1;
            if (depth === 0) {
              endIdx = j;
              break;
            }
          }
        }
      }
      if (endIdx > start) {
        const slice = text.slice(start, endIdx + 1);
        if (slice.includes("personas_")) {
          const parsed = tryParseToolJson(slice);
          if (parsed) {
            objects.push(slice);
            i = endIdx + 1;
            continue;
          }
        }
      }
      i = start + 1;
    }
    return objects;
  }

  function parseAcpCalls(text) {
    const calls = [];
    if (!text) return calls;

    const normalized = normalizeScrapedText(text);
    const seenKeys = new Set();

    const addIfUnique = (parsed, requireAllowlist, rejectPlaceholder = false) => {
      if (!parsed || !parsed.tool) return;
      if (requireAllowlist && !ALLOWLISTED_ACP_TOOLS.has(parsed.tool)) return;
      if (rejectPlaceholder && isPlaceholderExampleCall(parsed)) return;
      const key = `${parsed.tool}::${stableStringify(parsed.arguments)}`;
      if (seenKeys.has(key)) return;
      seenKeys.add(key);
      calls.push(parsed);
    };

    // 1) Explicit <acp_call>...</acp_call> tags (with optional attributes) — strictly allowlisted
    const tagRe = /<acp_call(?:\s[^>]*)?>\s*([\s\S]*?)\s*<\/acp_call>/gi;
    let m;
    while ((m = tagRe.exec(normalized)) !== null) {
      addIfUnique(tryParseToolJson(m[1]), true, false);
    }

    // 2) Fenced ```acp_call / ```acp-call / ```json blocks — strictly allowlisted
    const fenceRe = /```(?:acp_call|acp-call|json)\s*\r?\n?([\s\S]*?)\s*```/gi;
    while ((m = fenceRe.exec(normalized)) !== null) {
      const inner = m[1];
      if (/<acp_call(?:\s[^>]*)?>/i.test(inner)) {
        const innerTagRe = /<acp_call(?:\s[^>]*)?>\s*([\s\S]*?)\s*<\/acp_call>/gi;
        let im;
        while ((im = innerTagRe.exec(inner)) !== null) {
          addIfUnique(tryParseToolJson(im[1]), true, false);
        }
      } else {
        addIfUnique(tryParseToolJson(inner), true, false);
      }
    }

    // 3) Gemini rendered code cards & standalone allowlisted JSON objects ("tool" or "name" in any key order)
    const balancedObjs = extractBalancedJsonObjects(normalized);
    for (const rawObj of balancedObjs) {
      addIfUnique(tryParseToolJson(rawObj), true, true);
    }

    return calls;
  }

  // ── Live Streaming Loop (Set-Based Baseline, LCP Deltas, Serialized Chunks, Abort Check) ──

  function isResponseAborting(resp) {
    if (!resp || typeof resp !== "object") return false;
    if (resp.abort === true || resp.cancelled === true) return true;
    const st = String(resp.task_status || resp.status || "").toLowerCase();
    if (st === "cancelled" || st === "aborted") return true;
    if (resp.ignored === true && st && st !== "running") return true;
    return false;
  }

  function getUserQueryNodes() {
    const sels = [
      "user-query",
      ".user-query-container",
      '[data-test-id*="user-query"]',
      '[data-message-author-role="user"]',
      ".query-text",
    ];
    for (const sel of sels) {
      const els = deepQuerySelectorAll(sel).filter((el) =>
        isVisible(el, { requireInViewport: false })
      );
      if (els.length > 0) return els;
    }
    return [];
  }

  const TRANSIENT_EXACT_HEADER_RE =
    /^(?:thinking(?:\s+it\s+through)?(?:\.{0,3}|…)?|putting\s+together\s+your\s+research\s+steps(?:\.{0,3}|…)?|complete|gemini\s+said|gemini\s+notebook|gemini\s+research|answer\s+now|google\s+search|web\s+search|deep\s+research|google\s+workspace|google\s+drive|google\s+docs|google\s+sheets|google\s+slides|google\s+calendar|google\s+maps|google\s+flights|google\s+hotels|google\s+keep|google\s+tasks|gmail|youtube|code\s+execution|memory|personal\s+context|saved\s+info|sources|search\s+results|research\s+steps|research\s+plan|thinking\s+process|working(?:\s+on\s+it)?(?:\.{0,3}|…)?|loading(?:\.{0,3}|…)?|searching(?:\.{0,3}|…)?|researching(?:\.{0,3}|…)?|processing(?:\.{0,3}|…)?|analyzing(?:\.{0,3}|…)?|analysing(?:\.{0,3}|…)?|browsing(?:\.{0,3}|…)?|fetching(?:\.{0,3}|…)?|scanning(?:\.{0,3}|…)?|inspecting(?:\.{0,3}|…)?|checking(?:\.{0,3}|…)?|reading(?:\.{0,3}|…)?|reviewing(?:\.{0,3}|…)?|gathering(?:\.{0,3}|…)?|just\s+a\s+(?:sec|second|moment)(?:\.{0,3}|…)?|one\s+moment(?:\.{0,3}|…)?|please\s+wait(?:\.{0,3}|…)?|(?:show|hide)\s+(?:thinking|thoughts|steps|sources|details|research\s+steps)|(?:thought|thinking)\s+for\s+\d+\s*(?:s|sec|secs|seconds?|m|min|mins|minutes?)\.?|(?:searched|read|reviewed|found|browsed|analyzed|analysed|checked|visited|consulted)\s+\d+\s+(?:websites?|web\s*pages?|pages?|sources?|results?|documents?|files?|links?)\.?|memory\s+updated\.?|connecting\s+to(?:\s+.{1,120})?|creating\s+.*notebook.*|initializing\s+.*notebook.*|setting\s+up\s*.*notebook.*)$/i;

  const TRANSIENT_MEMORY_STATUS_RE =
    /^(?:(?:i(?:'ve| have)?\s+)?(?:reviewed|checked|accessed|scanned|consulted|recalled|read|retrieved|referenced|used)\s+(?:["“'][^"”'\n]{1,100}["”']|your\s+(?:memory|profile|saved\s+info|personal\s+context))\s+(?:from\s+memory|in\s+memory|for\s+.*|to\s+check\b.*)|(?:i(?:'ve| have)?\s+)?(?:reviewed|checked|accessed|scanned|consulted|recalled|read|retrieved|referenced)\s+.{1,100}\bfrom\s+memory\b.{0,120}|searched\s+for\s+.{1,140})$/i;

  const TRANSIENT_GERUND_PREFIX_RE =
    /^(?:(?:i(?:'m| am)\s+)?(?:scanning|searching|gathering|inspecting|checking|reading|reviewing|analyzing|analysing|browsing|fetching|loading|thinking|researching|exploring|querying|looking\s+(?:up|for|into|through|at)|finding|collecting|compiling|synthesizing|synthesising|structuring|aligning|extracting|retrieving|examining|investigating|verifying|cross-checking|cross-referencing|consulting|accessing|opening|evaluating|comparing|organizing|organising|preparing|planning|processing|working\s+on|putting\s+together|recalling|running\s+(?:search|a\s+search|query|code|tool|tools)|executing\s+(?:search|query|code|tool|tools)|drafting\s+(?:research|a\s+research|plan|steps|response|report)|updating\s+(?:research|plan|steps|memory)|using\s+(?:google\s+search|web\s+search|search|memory|google\s+workspace|google\s+drive|workspace)))\b/i;

  const TRANSIENT_DECLARATIVE_VERB_RE =
    /\b(?:is|are|was|were|should|must|can|cannot|can't|will|won't|would|doesn't|didn't|has|have|had|blocks|blocked|reveals|revealed|shows|showed|means|meant|caused|returns|returned|produces|produced|requires|required|indicates|indicated|confirms|confirmed|suggests|suggested|demonstrates|demonstrated|proves|proved|implies|implied|gives|gave|yields|yielded|fails|failed|passes|passed|worked|looks|looked|seems|seemed|remains|remained|becomes|became|found)\b/i;

  const TRANSIENT_SUBORDINATOR_RE =
    /\b(?:if|whether|that|which|what|where|when|how|why|who)\b/i;

  const TRANSIENT_TOOL_CHIP_PREFIX_RE =
    /^(?:google\s+search|web\s+search|deep\s+research|google\s+workspace|memory|personal\s+context)\s+/i;

  function isTransientStatusLine(rawLine) {
    let line = String(rawLine || "").trim();
    if (!line) return true;
    if (line.length > 240) return false;
    if (/[?!]$/.test(line)) return false;
    // Reject multi-sentence prose on a single line (e.g. "Done. All tests passed.")
    if (/[.!?]\s+[A-Z0-9]/.test(line)) return false;

    if (TRANSIENT_EXACT_HEADER_RE.test(line)) return true;
    if (TRANSIENT_MEMORY_STATUS_RE.test(line)) return true;

    // Handle inline tool-chip prefix immediately followed by a transient step line
    // (e.g. "Google Search Searching online for 2027 venues") without matching prose like "Google Search is a search engine."
    if (TRANSIENT_TOOL_CHIP_PREFIX_RE.test(line)) {
      const stripped = line.replace(TRANSIENT_TOOL_CHIP_PREFIX_RE, "").trim();
      if (stripped && stripped !== line) {
        return isTransientStatusLine(stripped);
      }
    }

    if (TRANSIENT_GERUND_PREFIX_RE.test(line)) {
      // Reject colon-delimited answer stubs like "Checking: all tests pass" or "Reviewing: LGTM"
      if (/:\s+/.test(line)) return false;
      // Trailing ellipsis ("Searching the web...", "Loading…") is an explicit in-progress status line
      if (/(?:\.{2,3}|…)$/.test(line)) return true;
      // Guard against declarative factual statements using a gerund subject
      // (e.g. "Reading files synchronously blocks the event loop." or "Analyzing the trace reveals a bug.")
      const verbMatch = line.match(TRANSIENT_DECLARATIVE_VERB_RE);
      if (verbMatch) {
        const prefixBeforeVerb = line.slice(0, verbMatch.index);
        if (!TRANSIENT_SUBORDINATOR_RE.test(prefixBeforeVerb)) {
          return false;
        }
      }
      return true;
    }

    return false;
  }

  function isTransientTaskStatusText(rawText) {
    const t = String(rawText || "").trim();
    if (!t) return true;
    if (parseAcpCalls(t).length > 0) return false;

    // Real markdown deliverables (headings, lists, code fences, blockquotes, tables) are never transient traces
    if (
      /(?:^|\n)\s*(?:```|#{1,6}\s+\S|(?:[-*+]|\d+[.)])\s+\S|>\s+\S|\|.+\||:?-{3,}:?\s*\|)/.test(
        t
      )
    ) {
      return false;
    }

    const rawLines = t
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean);
    if (rawLines.length === 0) return true;

    const nonTransientLines = rawLines.filter((l) => !isTransientStatusLine(l));
    if (nonTransientLines.length === 0) return true;
    if (/\bgemini said\s*$/i.test(t) && t.length < 140) return true;
    if (
      /putting together your research steps/i.test(t) &&
      nonTransientLines.join(" ").length < 180
    ) {
      return true;
    }
    return false;
  }

  function isNodeAfterAnchor(node, anchorEl) {
    if (!anchorEl || !node || !anchorEl.compareDocumentPosition) return true;
    try {
      const pos = anchorEl.compareDocumentPosition(node);
      return Boolean(pos & Node.DOCUMENT_POSITION_FOLLOWING);
    } catch (_) {
      return true;
    }
  }

  function hasTaskCardCompleteSignal(nodes, rawText) {
    if (/(?:^|\n)\s*(?:complete|completed)\s*(?:\n|$)/i.test(String(rawText || ""))) {
      return true;
    }
    const list = Array.isArray(nodes) ? nodes : nodes ? [nodes] : [];
    for (const node of list) {
      if (!node || typeof node.querySelectorAll !== "function") continue;
      const badges = deepQuerySelectorAll(
        '[data-test-id*="status" i], [class*="status" i], [class*="complete" i], [role="status"], span, div',
        node
      );
      for (const el of badges) {
        if (!isVisible(el, { requireInViewport: false })) continue;
        const txt = String(el.textContent || "").replace(/\s+/g, " ").trim();
        if (/^(?:complete|completed|task complete)$/i.test(txt)) {
          return true;
        }
      }
    }
    return false;
  }

  function hasResponseCompletionActions(nodes) {
    const list = Array.isArray(nodes) ? nodes : nodes ? [nodes] : [];
    const selector = [
      "message-actions",
      '[data-test-id*="copy-button" i]',
      'button[aria-label*="Good response" i]',
      'button[aria-label*="Copy response" i]',
      'button[aria-label*="Share & export" i]',
    ].join(", ");
    for (const node of list) {
      if (!node || typeof node.querySelectorAll !== "function") continue;
      if (
        typeof node.matches === "function" &&
        node.matches(selector) &&
        isVisible(node, { requireInViewport: false })
      ) {
        return true;
      }
      const matches = deepQuerySelectorAll(selector, node);
      for (const el of matches) {
        if (isVisible(el, { requireInViewport: false })) {
          return true;
        }
      }
    }
    return false;
  }

  function escapeXmlAttr(str) {
    return String(str || "")
      .replace(/&/g, "&amp;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;");
  }

  function stripAcpCallMarkup(text) {
    let cleaned = decodeHtmlEntities(String(text || ""));
    cleaned = cleaned
      .replace(/```(?:acp_call|acp-call)\s*\r?\n?[\s\S]*?```/gi, "")
      .replace(/<acp_call(?:\s[^>]*)?>[\s\S]*?<\/acp_call>/gi, "");
    // Strip fenced ```json blocks whose body is an allowlisted ACP tool call
    cleaned = cleaned.replace(/```json\s*\r?\n?([\s\S]*?)\s*```/gi, (full, inner) => {
      const parsed = tryParseToolJson(inner);
      if (parsed && ALLOWLISTED_ACP_TOOLS.has(parsed.tool)) {
        return "";
      }
      return full;
    });
    // Strip standalone allowlisted JSON tool-call objects
    const standaloneObjs = extractBalancedJsonObjects(cleaned);
    for (const rawObj of standaloneObjs) {
      const parsed = tryParseToolJson(rawObj);
      if (parsed && ALLOWLISTED_ACP_TOOLS.has(parsed.tool) && !isPlaceholderExampleCall(parsed)) {
        cleaned = cleaned.replace(rawObj, "");
      }
    }
    return cleaned.replace(/\n{3,}/g, "\n\n").trim();
  }

  function isComposerIdle() {
    const comp = findComposer();
    if (!comp) return false;
    const stopBtn = findStopButton();
    if (!stopBtn) return true;
    const compScope = getComposerContainer(comp);
    return !(compScope && compScope !== document && compScope.contains(stopBtn));
  }

  function extractCombinedNodesThoughtAndText(nodes) {
    const thoughts = [];
    const texts = [];
    const seenTexts = new Set();
    for (const node of nodes) {
      const { thought, text } = extractNodeThoughtAndText(node);
      if (thought && !thoughts.includes(thought)) {
        thoughts.push(thought);
      }
      if (text && !seenTexts.has(text)) {
        seenTexts.add(text);
        texts.push(text);
      }
    }
    return {
      thought: thoughts.join("\n").trim(),
      text: texts.join("\n\n").trim(),
    };
  }

  async function streamTurnUntilSettled(
    taskId,
    baselineNodes,
    promptMarker,
    baselineUserNodes = null
  ) {
    const startMs = Date.now();
    const turnIdleStallMs = getEffectiveTurnIdleStallMs();
    const baseMaxTotalMs = getEffectiveTurnMaxTotalMs();
    let effectiveMaxTotalMs = baseMaxTotalMs;
    const turnHardCapMs = getEffectiveTurnHardCapMs(baseMaxTotalMs);
    const turnActiveExtensionMs = getEffectiveTurnActiveExtensionMs();
    const keepaliveIntervalMs = getEffectiveStreamKeepaliveIntervalMs();
    const streamIntervalMs = getEffectiveStreamIntervalMs();
    let lastText = "";
    let lastThought = "";
    let lastTransientRaw = "";
    let lastTransientText = "";
    let lastTransientStreamed = "";
    let lastChangedAt = startMs;
    let lastSettleResetAt = startMs;
    let lastKeepaliveAt = startMs;
    let lastTrafficDomCheckAt = 0;
    let cachedModelInfo = detectGeminiModel();
    let lastModelDetectAt = startMs;
    if (
      cachedModelInfo.modelName &&
      (!runtimeState.modelName ||
        !isGenericGeminiModelName(cachedModelInfo.modelName) ||
        isGenericGeminiModelName(runtimeState.modelName))
    ) {
      runtimeState.modelId = cachedModelInfo.modelId;
      runtimeState.modelName = cachedModelInfo.modelName;
    }
    if (cachedModelInfo.planTier) {
      runtimeState.detectedPlan = cachedModelInfo.planTier;
    }
    let sawResponse = false;
    let settled = false;
    let timeoutKind = null;
    const isMultiStepMode =
      runtimeState.mode === "task" ||
      runtimeState.mode === "agent" ||
      runtimeState.mode === "notebook";
    const effectiveSettleMs = getEffectiveTurnSettleMs(isMultiStepMode);
    const hasCustomSettleHook = Boolean(
      typeof globalThis !== "undefined" &&
        globalThis.__AP_TEST_HOOKS__ &&
        Number(globalThis.__AP_TEST_HOOKS__.turnSettleMs) > 0
    );
    const acpSettleMs = hasCustomSettleHook ? Math.min(900, effectiveSettleMs) : 900;
    const acpForceSettleMs = hasCustomSettleHook ? Math.min(3000, effectiveSettleMs * 2) : 3000;

    while (true) {
      if (runtimeState.cancelled) {
        await stopGenerationAndConfirm();
        break;
      }

      await sleep(streamIntervalMs);
      if (runtimeState.cancelled) {
        await stopGenerationAndConfirm();
        break;
      }

      const nowCheck = Date.now();
      const doFullDomCheck = nowCheck - lastTrafficDomCheckAt >= 1000;
      if (doFullDomCheck) lastTrafficDomCheckAt = nowCheck;
      const trafficHit = detectUnusualTrafficOrRateLimit({ urlOnly: !doFullDomCheck });
      if (trafficHit) {
        await handleUnusualTrafficAbort(taskId, trafficHit);
        return {
          text: lastText,
          thought: lastThought,
          unusualTraffic: true,
          timedOut: false,
          timeoutKind: null,
          effectiveMaxTotalMs,
        };
      }

      const generating = isGeminiGenerating();
      const allUserNodes = getUserQueryNodes();
      const userNodes =
        baselineUserNodes && baselineUserNodes.size > 0
          ? allUserNodes.filter((u) => !baselineUserNodes.has(u))
          : allUserNodes;
      let promptAnchor = null;
      if (promptMarker && userNodes.length > 0) {
        for (let i = userNodes.length - 1; i >= 0; i--) {
          if ((userNodes[i].innerText || "").includes(promptMarker)) {
            promptAnchor = userNodes[i];
            break;
          }
        }
      }
      const currentNodes = getResponseNodes();
      let newNodes = currentNodes.filter((n) => !baselineNodes.has(n));
      if (promptAnchor) {
        newNodes = newNodes.filter((n) => isNodeAfterAnchor(n, promptAnchor));
      } else if (promptMarker && allUserNodes.length > 0 && Date.now() - startMs < 15000) {
        // Wait for our submitted user-query bubble before reading any response node
        newNodes = [];
      }

      // Also capture any newly added artifact/canvas panels for this turn
      const newArtifacts = getArtifactNodes().filter(
        (a) =>
          !baselineNodes.has(a) &&
          (!promptAnchor || isNodeAfterAnchor(a, promptAnchor) || !a.closest("main, chat-window"))
      );
      const turnNodes = filterOuterElements([...newNodes, ...newArtifacts]);

      // Throttle full-DOM detectGeminiModel() inside the 250ms stream loop (skip once high-confidence locked)
      if (
        !isHighConfidencePlanAndModelLocked() &&
        nowCheck - lastModelDetectAt >= MODEL_DETECT_THROTTLE_MS
      ) {
        lastModelDetectAt = nowCheck;
        cachedModelInfo = detectGeminiModel();
        if (
          cachedModelInfo.modelName &&
          (!runtimeState.modelName ||
            !isGenericGeminiModelName(cachedModelInfo.modelName) ||
            isGenericGeminiModelName(runtimeState.modelName))
        ) {
          runtimeState.modelId = cachedModelInfo.modelId;
          runtimeState.modelName = cachedModelInfo.modelName;
        }
        if (cachedModelInfo.planTier) {
          runtimeState.detectedPlan = cachedModelInfo.planTier;
        }
      }
      const modelInfo = cachedModelInfo;
      const detectedPlan = modelInfo.planTier || runtimeState.detectedPlan || null;

      if (turnNodes.length > 0) {
        const { thought, text } = extractCombinedNodesThoughtAndText(turnNodes);
        const textIsTransient = Boolean(text) && isTransientTaskStatusText(text);

        if (thought && thought !== lastThought) {
          const { delta, baseline: nextThoughtBaseline } = computeLcpDeltaWithBaseline(
            lastThought,
            thought
          );
          lastThought = nextThoughtBaseline;
          if (delta.length > 0) {
            const changedNow = Date.now();
            lastChangedAt = changedNow;
            lastKeepaliveAt = changedNow;
            sawResponse = true;
            runtimeState.streamBytes += delta.length;
            runtimeState.phase = "thinking";
            updateHud();

            const reasoningPreview = [lastThought, lastTransientStreamed]
              .filter(Boolean)
              .join("\n")
              .slice(-1800);
            const streamResp = await sendBg({
              type: "AP_STREAM_CHUNK",
              taskId,
              port: runtimeState.port,
              sessionUpdate: "agent_thought_chunk",
              delta,
              reasoning: reasoningPreview,
              preview: lastText ? lastText.slice(-1800) : null,
              isThought: true,
              streamBytes: runtimeState.streamBytes,
              modelId: modelInfo.modelId,
              modelName: modelInfo.modelName,
              detectedPlan,
              detected_plan: detectedPlan,
              phase: "thinking",
            });
            if (isResponseAborting(streamResp)) {
              runtimeState.cancelled = true;
              runtimeState.cancelReason =
                (streamResp && (streamResp.task_status || streamResp.status)) || "cancelled";
              await stopGenerationAndConfirm();
              break;
            }
          }
        }

        if (textIsTransient) {
          if (text !== lastTransientRaw) {
            lastTransientRaw = text;
            if (!lastTransientText || text.startsWith(lastTransientText)) {
              lastTransientText = text;
            } else if (!lastTransientText.startsWith(text)) {
              lastTransientText = `${lastTransientText}\n${text}`;
            }
            const changedNow = Date.now();
            lastChangedAt = changedNow;
            sawResponse = true;
          }

          if (
            lastTransientText &&
            lastTransientText !== lastTransientStreamed &&
            !(lastThought && lastThought.includes(lastTransientText))
          ) {
            const { delta, baseline: nextTransientBaseline } = computeLcpDeltaWithBaseline(
              lastTransientStreamed,
              lastTransientText
            );
            lastTransientStreamed = nextTransientBaseline;
            if (delta.length > 0) {
              const changedNow = Date.now();
              lastChangedAt = changedNow;
              lastKeepaliveAt = changedNow;
              sawResponse = true;
              runtimeState.streamBytes += delta.length;
              runtimeState.phase = "thinking";
              updateHud();

              const reasoningPreview = [lastThought, lastTransientStreamed]
                .filter(Boolean)
                .join("\n")
                .slice(-1800);
              const streamResp = await sendBg({
                type: "AP_STREAM_CHUNK",
                taskId,
                port: runtimeState.port,
                sessionUpdate: "agent_thought_chunk",
                delta,
                reasoning: reasoningPreview,
                preview: lastText ? lastText.slice(-1800) : null,
                isThought: true,
                streamBytes: runtimeState.streamBytes,
                modelId: modelInfo.modelId,
                modelName: modelInfo.modelName,
                detectedPlan,
                detected_plan: detectedPlan,
                phase: "thinking",
              });
              if (isResponseAborting(streamResp)) {
                runtimeState.cancelled = true;
                runtimeState.cancelReason =
                  (streamResp && (streamResp.task_status || streamResp.status)) || "cancelled";
                await stopGenerationAndConfirm();
                break;
              }
            }
          }
        } else if (text) {
          // If Gemini appended the real final answer below an already-streamed transient trace in the same node, strip the trace prefix
          let answerText = text;
          for (const transientPrefix of [lastTransientRaw, lastTransientText]) {
            if (transientPrefix && answerText.startsWith(transientPrefix)) {
              const remainder = answerText.slice(transientPrefix.length).trim();
              if (remainder && !isTransientTaskStatusText(remainder)) {
                answerText = remainder;
                break;
              }
            }
          }

          if (answerText && answerText !== lastText) {
            const { delta, baseline: nextTextBaseline } = computeLcpDeltaWithBaseline(
              lastText,
              answerText
            );
            lastText = nextTextBaseline;
            if (delta.length > 0) {
              const changedNow = Date.now();
              lastChangedAt = changedNow;
              lastKeepaliveAt = changedNow;
              sawResponse = true;
              runtimeState.streamBytes += delta.length;
              runtimeState.phase = "streaming";
              updateHud();

              const reasoningPreview = [lastThought, lastTransientStreamed]
                .filter(Boolean)
                .join("\n")
                .slice(-1800);
              const streamResp = await sendBg({
                type: "AP_STREAM_CHUNK",
                taskId,
                port: runtimeState.port,
                sessionUpdate: "agent_message_chunk",
                delta,
                preview: lastText.slice(-1800),
                reasoning: reasoningPreview || null,
                isThought: false,
                streamBytes: runtimeState.streamBytes,
                modelId: modelInfo.modelId,
                modelName: modelInfo.modelName,
                detectedPlan,
                detected_plan: detectedPlan,
                phase: "streaming",
              });
              if (isResponseAborting(streamResp)) {
                runtimeState.cancelled = true;
                runtimeState.cancelReason =
                  (streamResp && (streamResp.task_status || streamResp.status)) || "cancelled";
                await stopGenerationAndConfirm();
                break;
              }
            }
          }
        }
      }

      const nowMs = Date.now();
      const elapsedMs = nowMs - startMs;
      const idleMs = nowMs - lastChangedAt;
      const hasCompletionActions = hasResponseCompletionActions(turnNodes);

      // Evaluate ALL settle checks BEFORE timeout break so a just-completed turn never falsely times out

      // Settle faster once a complete ACP tool call is emitted
      const hasAcpCall = lastText.includes("</acp_call>") || parseAcpCalls(lastText).length > 0;
      if (
        sawResponse &&
        hasAcpCall &&
        ((!generating && idleMs >= acpSettleMs) || idleMs >= acpForceSettleMs)
      ) {
        settled = true;
        break;
      }

      const transient = isTransientTaskStatusText(lastText);

      // Never allow TURN_SETTLE_MS to prematurely settle when only transient status/thinking lines exist without completion actions
      if (transient && !hasCompletionActions) {
        lastSettleResetAt = nowMs;
      }
      const settleIdleMs = nowMs - Math.max(lastChangedAt, lastSettleResetAt);

      if (
        sawResponse &&
        !generating &&
        !transient &&
        settleIdleMs >= effectiveSettleMs
      ) {
        settled = true;
        break;
      }

      // If Gemini visibly rendered response completion actions (Copy/Good response) while emitting ONLY transient status text,
      // settle cleanly so runAcpTaskSession can immediately fail with a clean transient-only error instead of hanging until idle stall.
      if (
        sawResponse &&
        !generating &&
        transient &&
        hasCompletionActions &&
        settleIdleMs >= effectiveSettleMs
      ) {
        settled = true;
        break;
      }

      // Stale-generating safety valves: response completion actions, Gemini Task cards showing "Complete", or idle composer
      if (sawResponse && generating && !transient) {
        const composerIdle = isComposerIdle();
        if (
          hasCompletionActions &&
          composerIdle &&
          settleIdleMs >= Math.min(effectiveSettleMs, 4000)
        ) {
          hudLog("Response completion actions visible with idle composer — settling turn");
          settled = true;
          break;
        }
        const taskCompleteSignal = hasTaskCardCompleteSignal(turnNodes, lastText);
        if (taskCompleteSignal && composerIdle && settleIdleMs >= 12000) {
          hudLog("Task card shows Complete with unchanged output and idle composer — settling turn");
          settled = true;
          break;
        }
        if (composerIdle && settleIdleMs >= 20000) {
          hudLog("Output unchanged for 20s with idle composer — settling turn");
          settled = true;
          break;
        }
        if (taskCompleteSignal && settleIdleMs >= 35000) {
          hudLog("Task card Complete and output unchanged for 35s — settling turn");
          settled = true;
          break;
        }
      }

      // Emit periodic keepalive during silent deep-thinking or transient tool/search progress so backend lease & watchdog stay fresh
      if (
        (generating || (sawResponse && transient && !hasCompletionActions)) &&
        nowMs - lastKeepaliveAt >= keepaliveIntervalMs
      ) {
        lastKeepaliveAt = nowMs;
        const kaPhase = runtimeState.phase === "streaming" && !transient ? "streaming" : "thinking";
        const kaReasoning = [lastThought, lastTransientStreamed]
          .filter(Boolean)
          .join("\n")
          .slice(-1800);
        const kaResp = await sendBg({
          type: "AP_STREAM_CHUNK",
          taskId,
          port: runtimeState.port,
          sessionUpdate:
            kaPhase === "thinking" ? "agent_thought_chunk" : "agent_message_chunk",
          delta: "",
          preview: lastText ? lastText.slice(-1800) : null,
          reasoning: kaReasoning || null,
          isThought: kaPhase === "thinking",
          keepalive: true,
          streamBytes: runtimeState.streamBytes,
          modelId: modelInfo.modelId,
          modelName: modelInfo.modelName,
          detectedPlan,
          detected_plan: detectedPlan,
          phase: kaPhase,
        });
        if (isResponseAborting(kaResp)) {
          runtimeState.cancelled = true;
          runtimeState.cancelReason =
            (kaResp && (kaResp.task_status || kaResp.status)) || "cancelled";
          await stopGenerationAndConfirm();
          break;
        }
      }

      // Idle-stall timeout (fires ONLY when zero new DOM text/thought chars arrive for turnIdleStallMs)
      // plus activity-extended max-total cap (effectiveMaxTotalMs up to turnHardCapMs).
      if (elapsedMs >= effectiveMaxTotalMs) {
        if (
          sawResponse &&
          idleMs < Math.min(turnIdleStallMs, 30000) &&
          effectiveMaxTotalMs < turnHardCapMs
        ) {
          const prevCapSecs = Math.round(effectiveMaxTotalMs / 1000);
          effectiveMaxTotalMs = Math.min(
            turnHardCapMs,
            effectiveMaxTotalMs + turnActiveExtensionMs
          );
          hudLog(
            `Turn still actively progressing at ${prevCapSecs}s — extending deadline to ${Math.round(effectiveMaxTotalMs / 1000)}s`
          );
          continue;
        }
        if (
          sawResponse &&
          !transient &&
          (!generating ||
            isComposerIdle() ||
            hasCompletionActions ||
            hasTaskCardCompleteSignal(turnNodes, lastText))
        ) {
          hudLog(
            "Turn reached max total deadline with completion signal — settling cleanly"
          );
          settled = true;
          break;
        }
        timeoutKind = "max_total";
        break;
      }
      if (idleMs >= turnIdleStallMs) {
        timeoutKind = "idle_stall";
        break;
      }
    }

    const combinedThought =
      lastThought && lastTransientStreamed && lastThought.includes(lastTransientStreamed)
        ? lastThought
        : [lastThought, lastTransientStreamed].filter(Boolean).join("\n").trim();
    const transientOnly =
      !lastText.trim() && Boolean(lastTransientText.trim() || combinedThought);

    const timedOut = !settled && !runtimeState.cancelled && Boolean(timeoutKind);
    if (timedOut) {
      runtimeState.timedOut = true;
      await stopGenerationAndConfirm();
      const limitSecs = Math.max(
        1,
        Math.round(
          (timeoutKind === "max_total" ? effectiveMaxTotalMs : turnIdleStallMs) / 1000
        )
      );
      hudLog(
        `Turn timed out (${timeoutKind}, ${limitSecs}s)` +
          (lastText
            ? ` with partial output (${lastText.length} chars)`
            : transientOnly
            ? ` with transient status trace only (${(lastTransientText || combinedThought).length} chars)`
            : " with no output")
      );
    }

    return {
      text: lastText,
      thought: combinedThought,
      transientText: lastTransientText,
      transientOnly,
      timedOut,
      timeoutKind,
      effectiveMaxTotalMs,
    };
  }

  // ── Bidirectional ACP -> MCP Tool Execution ──

  async function executeAcpCallAndFormat(taskId, call) {
    const toolName = String((call && call.tool) || "").trim();
    const safeAttrTool = escapeXmlAttr(toolName);
    if (!ALLOWLISTED_ACP_TOOLS.has(toolName)) {
      hudLog(`Rejected non-allowlisted ACP tool: ${toolName || "(empty)"}`);
      return {
        aborted: false,
        completedTask: false,
        resultBlock: `<acp_result tool="${safeAttrTool}">${JSON.stringify({
          error: `Tool "${toolName}" is not allowlisted for Browser ACP`,
        })}</acp_result>`,
      };
    }

    runtimeState.toolCallsCount += 1;
    runtimeState.mcpCalls = runtimeState.toolCallsCount;
    runtimeState.phase = `MCP:${toolName}`;
    hudLog(`ACP → MCP: ${toolName}`);
    updateHud();

    const resp = await sendBg({
      type: "AP_ACP_TOOL",
      taskId,
      port: runtimeState.port,
      tool: toolName,
      arguments: call.arguments,
    });

    if (isResponseAborting(resp)) {
      runtimeState.cancelled = true;
      runtimeState.cancelReason =
        (resp && (resp.task_status || resp.status)) || "cancelled";
      await stopGenerationAndConfirm();
      return {
        aborted: true,
        completedTask: String(runtimeState.cancelReason).toLowerCase() === "completed",
        resultBlock: "",
      };
    }

    if (
      (toolName === "personas_consult_persona" || toolName === "personas_poll_consultation") &&
      resp &&
      resp.ok &&
      resp.result &&
      resp.result.status === "pending" &&
      resp.result.consultation_id
    ) {
      const cid = resp.result.consultation_id;
      hudLog(`Consulting persona (polling ${cid})…`);
      const pollStart = Date.now();
      let lastKeepaliveAt = pollStart;
      const keepaliveMs = getEffectiveStreamKeepaliveIntervalMs();
      const hooks = typeof globalThis !== "undefined" ? globalThis.__AP_TEST_HOOKS__ : null;
      const pollTimeoutMs =
        hooks && Number(hooks.consultPollTimeoutMs) > 0
          ? Number(hooks.consultPollTimeoutMs)
          : 180000;
      const pollIntervalMs =
        hooks && Number(hooks.consultPollIntervalMs) > 0
          ? Number(hooks.consultPollIntervalMs)
          : 2500;
      while (Date.now() - pollStart < pollTimeoutMs) {
        if (runtimeState.cancelled) {
          return { aborted: true, completedTask: false, resultBlock: "" };
        }
        await sleep(pollIntervalMs);
        if (runtimeState.cancelled) {
          return { aborted: true, completedTask: false, resultBlock: "" };
        }
        const nowPoll = Date.now();
        if (nowPoll - lastKeepaliveAt >= keepaliveMs) {
          lastKeepaliveAt = nowPoll;
          const kaResp = await sendBg({
            type: "AP_STREAM_CHUNK",
            taskId,
            port: runtimeState.port,
            sessionUpdate: "agent_thought_chunk",
            delta: "",
            isThought: true,
            keepalive: true,
            streamBytes: runtimeState.streamBytes,
            modelId: runtimeState.modelId,
            modelName: runtimeState.modelName,
            detectedPlan: runtimeState.detectedPlan,
            detected_plan: runtimeState.detectedPlan,
            phase: "waiting_consultation",
          });
          if (isResponseAborting(kaResp)) {
            runtimeState.cancelled = true;
            runtimeState.cancelReason =
              (kaResp && (kaResp.task_status || kaResp.status)) || "cancelled";
            await stopGenerationAndConfirm();
            return {
              aborted: true,
              completedTask: String(runtimeState.cancelReason).toLowerCase() === "completed",
              resultBlock: "",
            };
          }
        }
        const pollResp = await sendBg({
          type: "AP_POLL_CONSULTATION",
          taskId,
          port: runtimeState.port,
          consultationId: cid,
        });
        if (isResponseAborting(pollResp)) {
          runtimeState.cancelled = true;
          runtimeState.cancelReason =
            (pollResp && (pollResp.task_status || pollResp.status)) || "cancelled";
          await stopGenerationAndConfirm();
          return {
            aborted: true,
            completedTask: String(runtimeState.cancelReason).toLowerCase() === "completed",
            resultBlock: "",
          };
        }
        if (
          pollResp &&
          (pollResp.status === "completed" ||
            pollResp.status === "answered" ||
            pollResp.status === "expired")
        ) {
          hudLog(`Persona answered consultation ${cid}`);
          return {
            aborted: false,
            completedTask: false,
            resultBlock: `<acp_result tool="${safeAttrTool}">${JSON.stringify(pollResp)}</acp_result>`,
          };
        }
      }
      hudLog(`Persona consultation ${cid} timed out while pending`);
      return {
        aborted: false,
        completedTask: false,
        resultBlock: `<acp_result tool="${safeAttrTool}">${JSON.stringify({
          error: `Consultation ${cid} timed out waiting for persona reply`,
          status: "timeout",
          consultation_id: cid,
        })}</acp_result>`,
      };
    }

    const completedTask = toolName === "personas_complete_task" && Boolean(resp && resp.ok);
    const body =
      resp && resp.ok ? resp.result : { error: (resp && resp.error) || "tool call failed" };
    hudLog(`MCP ← ${toolName}: ${resp && resp.ok ? "OK" : "ERR"}`);
    return {
      aborted: false,
      completedTask,
      resultBlock: `<acp_result tool="${safeAttrTool}">${JSON.stringify(body)}</acp_result>`,
    };
  }

  // ── Full Delegated Task Session Lifecycle ──

  async function runAcpTaskSession(taskId, mode, surface, port, model) {
    if (runtimeState.runningTask) return;
    runtimeState.runningTask = true;
    runtimeState.cancelled = false;
    runtimeState.cancelReason = null;
    runtimeState.timedOut = false;
    runtimeState.unusualTrafficTriggered = false;
    runtimeState.taskId = taskId;
    runtimeState.mode = (mode || "task").toLowerCase();
    runtimeState.surface = surface || "gemini_web_tasks";
    runtimeState.port = normalizePort(port) || runtimeState.port;
    runtimeState.model = model || runtimeState.model;
    runtimeState.streamBytes = 0;
    runtimeState.toolCallsCount = 0;
    runtimeState.mcpCalls = 0;
    runtimeState.phase = "claiming";

    // Defer HUD injection during Agent mode selection so HUD never interferes
    runtimeState.hudDeferred = runtimeState.mode === "agent";
    updateHud();

    let claimConflict = false;
    let navigatingForFreshChat = false;
    let handedOff = false;
    let budgetBlocked = false;
    let finalTurnText = "";
    let lastTurnTransientTrace = "";

    try {
      // PRE-FLIGHT GUARD: check unusual traffic / rate limit BEFORE claiming or starting task
      const preStartTraffic = detectUnusualTrafficOrRateLimit();
      if (preStartTraffic) {
        await handleUnusualTrafficAbort(taskId, preStartTraffic);
        return;
      }

      // Clean up any leftover "Cancel response generation?" modal before starting a new task
      await confirmCancelGenerationDialog(0);

      // STEP 1: CLAIM FIRST before surface selection so watchdog sees claim & Notebook gets brief/title
      const initialModel = detectGeminiModel();
      if (
        initialModel.modelName &&
        (!runtimeState.modelName ||
          !isGenericGeminiModelName(initialModel.modelName) ||
          isGenericGeminiModelName(runtimeState.modelName))
      ) {
        runtimeState.modelId = initialModel.modelId;
        runtimeState.modelName = initialModel.modelName;
      }
      if (initialModel.planTier) {
        runtimeState.detectedPlan = initialModel.planTier;
      }
      const initialDetectedPlan = initialModel.planTier || runtimeState.detectedPlan || null;

      // Check if we just navigated cleanly to /app for this already-claimed task (avoid double-claiming)
      let claim = consumeClaimedResume(taskId);
      if (claim) {
        hudLog(`Resuming already-claimed task ${taskId} on clean /app thread…`);
      } else {
        hudLog(`Claiming task ${taskId} (${runtimeState.modelName || initialModel.modelName})…`);
        claim = await sendBg({
          type: "AP_CLAIM_TASK",
          taskId,
          mode: runtimeState.mode,
          surface: runtimeState.surface,
          model: runtimeState.model,
          modelId: runtimeState.modelId || initialModel.modelId,
          modelName: runtimeState.modelName || initialModel.modelName,
          detectedPlan: initialDetectedPlan,
          detected_plan: initialDetectedPlan,
          port: runtimeState.port,
        });
      }

      const isClaimConflict = Boolean(
        claim &&
          (claim.already_claimed === true ||
            claim.conflict === true ||
            Number(claim.status) === 409 ||
            Number(claim.status_code) === 409)
      );
      if (isClaimConflict) {
        claimConflict = true;
        runtimeState.hudDeferred = false;
        runtimeState.phase = "standby";
        runtimeState.taskId = null;
        clearSessionBootstrap(taskId);
        hudLog(`Task ${taskId} is already claimed by another tab — standing down cleanly`);
        updateHud();
        return;
      }
      const isBudgetBlocked = Boolean(
        claim &&
          (claim.budget_blocked === true || claim.circuit_breaker_open === true)
      );
      if (isBudgetBlocked) {
        budgetBlocked = true;
        runtimeState.hudDeferred = false;
        runtimeState.phase =
          claim.circuit_breaker_open === true || claim.reason === "circuit_breaker"
            ? "paused_cooldown"
            : "standby";
        runtimeState.taskId = null;
        clearSessionBootstrap(null);
        hudLog(
          `Task ${taskId} dispatch deferred (${
            (claim && (claim.error || claim.reason)) || "budget/circuit breaker active"
          }) — standing down cleanly`
        );
        updateHud();
        return;
      }
      if (!claim || !claim.ok) {
        throw new Error((claim && claim.error) || "failed to claim delegated task");
      }
      if (normalizePort(claim.port) && !runtimeState.port) {
        runtimeState.port = normalizePort(claim.port);
      }

      if (runtimeState.cancelled) {
        runtimeState.hudDeferred = false;
        runtimeState.phase =
          String(runtimeState.cancelReason || "").toLowerCase() === "completed"
            ? "completed"
            : "cancelled";
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      const taskContext = {
        taskId,
        brief: (claim.claimed && claim.claimed.brief) || claim.brief || "",
        title: (claim.claimed && claim.claimed.title) || claim.title || "",
        bootstrapPrompt: claim.acp_bootstrap_prompt || "",
        claim,
      };

      // STEP 2: Select Gemini Browser surface mode (Task / Chat / Agent / Notebook)
      runtimeState.phase = "launching";
      updateHud();

      const surfaceRes = await selectGeminiSurfaceMode(runtimeState.mode, taskContext);
      if (surfaceRes && surfaceRes.navigated) {
        navigatingForFreshChat = true;
        hudLog(`Reloading clean /app to resume ${taskId} without prior thread pollution`);
        return;
      }

      runtimeState.hudDeferred = false;
      ensureHud();
      updateHud();

      if (surfaceRes && surfaceRes.handedOff) {
        handedOff = true;
        runtimeState.phase = "handed_off";
        hudLog(`Handed off ${taskId} to newly opened Notebook tab`);
        updateHud();
        return;
      }

      if (runtimeState.unusualTrafficTriggered) {
        return;
      }
      if (runtimeState.cancelled) {
        runtimeState.phase =
          String(runtimeState.cancelReason || "").toLowerCase() === "completed"
            ? "completed"
            : "cancelled";
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      const postSurfaceModel = detectGeminiModel();
      if (
        postSurfaceModel.modelName &&
        (!runtimeState.modelName ||
          !isGenericGeminiModelName(postSurfaceModel.modelName) ||
          isGenericGeminiModelName(runtimeState.modelName))
      ) {
        runtimeState.modelId = postSurfaceModel.modelId;
        runtimeState.modelName = postSurfaceModel.modelName;
      }
      if (postSurfaceModel.planTier) {
        runtimeState.detectedPlan = postSurfaceModel.planTier;
      }

      let nextPrompt = claim.acp_bootstrap_prompt || "";
      const needsAgentIsolationBoundary =
        runtimeState.mode === "agent" &&
        Boolean(
          (surfaceRes && surfaceRes.persistentAgent) ||
            /\/agent\b/i.test(window.location.pathname || "") ||
            getResponseNodes().length > 0
        );
      if (needsAgentIsolationBoundary && !nextPrompt.includes(ISOLATED_SESSION_BOUNDARY)) {
        nextPrompt = `${ISOLATED_SESSION_BOUNDARY}\n\n${nextPrompt}`;
      }

      let taskCompleted = false;
      let needsFinalSynthesis = false;
      let pendingSynthesisBlocks = [];
      finalTurnText = "";

      const executeSingleAcpTurn = async (turnNum, promptText, markerText) => {
        // Check for unusual traffic / rate limit BEFORE pacing & submitting each turn
        const preTurnTraffic = detectUnusualTrafficOrRateLimit();
        if (preTurnTraffic) {
          await handleUnusualTrafficAbort(taskId, preTurnTraffic);
          return { unusualTraffic: true, turnOut: null };
        }

        // Gentle human pacing before submission (2.0-4.0s before Turn 1, 4.0-7.5s before Turn >= 2)
        const skipPacing = Boolean(
          typeof globalThis !== "undefined" &&
            globalThis.__AP_TEST_HOOKS__ &&
            globalThis.__AP_TEST_HOOKS__.skipPacing
        );
        const paceMs = skipPacing
          ? 0
          : turnNum === 1
          ? 2000 + Math.floor(Math.random() * 2000)
          : 4000 + Math.floor(Math.random() * 3500);
        runtimeState.phase = `pacing (turn ${turnNum})`;
        if (paceMs > 0) {
          hudLog(`Pacing ${paceMs}ms before submitting ACP turn ${turnNum}…`);
          updateHud();
          await interruptibleSleep(paceMs);
          if (runtimeState.cancelled) return { unusualTraffic: false, turnOut: null };
        }

        const postPaceTraffic = detectUnusualTrafficOrRateLimit();
        if (postPaceTraffic) {
          await handleUnusualTrafficAbort(taskId, postPaceTraffic);
          return { unusualTraffic: true, turnOut: null };
        }

        const baselineNodes = new Set([...getResponseNodes(), ...getArtifactNodes()]);
        const baselineUserNodes = new Set(getUserQueryNodes());
        runtimeState.phase = `turn ${turnNum}`;
        hudLog(`Submitting ACP turn ${turnNum} to Gemini (${runtimeState.mode})…`);
        updateHud();

        await submitPromptToGemini(promptText, baselineNodes);
        if (runtimeState.cancelled) return { unusualTraffic: false, turnOut: null };

        const turnOut = await streamTurnUntilSettled(
          taskId,
          baselineNodes,
          markerText,
          baselineUserNodes
        );
        if (runtimeState.unusualTrafficTriggered || (turnOut && turnOut.unusualTraffic)) {
          return { unusualTraffic: true, turnOut };
        }
        return { unusualTraffic: false, turnOut };
      };

      for (let turn = 1; turn <= MAX_ACP_TURNS; turn++) {
        if (runtimeState.cancelled) break;

        const promptMarker = turn === 1 ? taskId : "<acp_result";
        const { unusualTraffic, turnOut } = await executeSingleAcpTurn(
          turn,
          nextPrompt,
          promptMarker
        );
        if (unusualTraffic) return;
        if (runtimeState.cancelled || !turnOut) break;

        finalTurnText = turnOut.text || "";
        const turnTransientTrace = String(
          turnOut.transientText ||
            turnOut.thought ||
            (isTransientTaskStatusText(finalTurnText) ? finalTurnText : "")
        ).trim();
        if (turnTransientTrace && (!finalTurnText.trim() || isTransientTaskStatusText(finalTurnText))) {
          lastTurnTransientTrace = turnTransientTrace;
        }

        if (turnOut.timedOut) {
          const timeoutKind = turnOut.timeoutKind || "idle_stall";
          const cleanedSubstantial = stripAcpCallMarkup(turnOut.text || "");
          const hasUnexecutedNonCompleteCall = parseAcpCalls(turnOut.text || "").some(
            (c) => c.tool !== "personas_complete_task"
          );
          if (
            timeoutKind === "max_total" &&
            cleanedSubstantial.length >= getEffectiveSubstantialFallbackMinChars() &&
            !isTransientTaskStatusText(cleanedSubstantial) &&
            !hasUnexecutedNonCompleteCall
          ) {
            runtimeState.timedOut = false;
            finalTurnText = cleanedSubstantial;
            hudLog(
              `Turn ${turn} reached max_total with substantial grounded output (${cleanedSubstantial.length} chars) — auto-completing task`
            );
            break;
          }

          runtimeState.timedOut = true;
          const limitSecs = Math.max(
            1,
            Math.round(
              (timeoutKind === "max_total"
                ? turnOut.effectiveMaxTotalMs || getEffectiveTurnMaxTotalMs()
                : getEffectiveTurnIdleStallMs()) / 1000
            )
          );
          const kindDesc =
            timeoutKind === "max_total"
              ? `max total cap ${limitSecs}s`
              : `idle stall ${limitSecs}s`;
          const isTransientOnly =
            (!cleanedSubstantial || isTransientTaskStatusText(cleanedSubstantial)) &&
            Boolean(turnOut.transientOnly || turnTransientTrace);
          const partialLen = (turnOut.text || "").trim().length;
          const timeoutErr = new Error(
            isTransientOnly
              ? `Gemini turn ${turn} timed out (${kindDesc}): Gemini only emitted transient search/thinking status steps (${turnTransientTrace.length} chars) and never produced a final response`
              : partialLen > 0
              ? `Gemini turn ${turn} timed out (${kindDesc}) with partial/truncated output (${partialLen} chars)`
              : `Gemini turn ${turn} timed out (${kindDesc}) with no response output`
          );
          timeoutErr.timedOut = true;
          timeoutErr.timeoutKind = timeoutKind;
          timeoutErr.partialOutput = isTransientOnly
            ? (
                "Gemini only emitted transient search/thinking status steps and never produced a final response:\n\n" +
                turnTransientTrace
              ).slice(0, 32000)
            : cleanedSubstantial.slice(0, 32000);
          throw timeoutErr;
        }

        const calls = parseAcpCalls(turnOut.text);
        if (calls.length === 0) {
          hudLog(`Turn ${turn} settled with grounded text (${finalTurnText.length} chars)`);
          break;
        }

        const resultBlocks = [];
        for (const call of calls) {
          if (runtimeState.cancelled) break;
          const execRes = await executeAcpCallAndFormat(taskId, call);
          if (execRes.aborted || runtimeState.cancelled) break;
          resultBlocks.push(execRes.resultBlock);
          if (execRes.completedTask) {
            taskCompleted = true;
            break;
          }
        }
        if (taskCompleted || runtimeState.cancelled) break;

        if (turn === MAX_ACP_TURNS - 1) {
          // Explicit Turn-8 synthesis nudge when approaching the turn limit
          nextPrompt =
            resultBlocks.join("\n\n") +
            `\n\nAPPROACHING TURN LIMIT (Turn ${MAX_ACP_TURNS}/${MAX_ACP_TURNS} next): Synthesize all findings from the ACP tool results above into your complete grounded final answer now, and finish by calling <acp_call>{"tool":"personas_complete_task","arguments":{"task_id":"${taskId}","summary":"<grounded summary>","artifacts":[]}}</acp_call>. Avoid extra exploratory tool calls unless strictly required.`;
        } else if (turn < MAX_ACP_TURNS) {
          nextPrompt =
            resultBlocks.join("\n\n") +
            "\n\nContinue executing your delegated task using the ACP tool result above. Emit another `<acp_call>` if needed, or finish by calling `<acp_call>{\"tool\":\"personas_complete_task\",\"arguments\":{\"task_id\":\"" +
            taskId +
            "\",\"summary\":\"<grounded summary>\",\"artifacts\":[]}}</acp_call>`.";
        } else {
          needsFinalSynthesis = true;
          pendingSynthesisBlocks = resultBlocks;
        }
      }

      // If Turn MAX_ACP_TURNS executed tool calls, run one final synthesis turn (MAX_ACP_TURNS + 1) so results aren't discarded
      if (needsFinalSynthesis && !taskCompleted && !runtimeState.cancelled && !runtimeState.unusualTrafficTriggered) {
        const synthPrompt =
          pendingSynthesisBlocks.join("\n\n") +
          `\n\nFinal synthesis turn (Turn ${MAX_ACP_TURNS + 1}): incorporate all ACP tool results above and produce your complete grounded final answer, finishing with <acp_call>{"tool":"personas_complete_task","arguments":{"task_id":"${taskId}","summary":"<grounded summary>","artifacts":[]}}</acp_call>. Do NOT emit further exploratory tool calls.`;
        const { unusualTraffic, turnOut: synthOut } = await executeSingleAcpTurn(
          MAX_ACP_TURNS + 1,
          synthPrompt,
          "<acp_result"
        );
        if (unusualTraffic) return;
        if (!runtimeState.cancelled && synthOut) {
          finalTurnText = synthOut.text || "";
          const synthTransient = String(
            synthOut.transientText ||
              synthOut.thought ||
              (isTransientTaskStatusText(finalTurnText) ? finalTurnText : "")
          ).trim();
          if (synthTransient && (!finalTurnText.trim() || isTransientTaskStatusText(finalTurnText))) {
            lastTurnTransientTrace = synthTransient;
          }
          if (!synthOut.timedOut) {
            const completeCalls = parseAcpCalls(synthOut.text).filter(
              (c) => c.tool === "personas_complete_task"
            );
            if (completeCalls.length > 0) {
              const execRes = await executeAcpCallAndFormat(taskId, completeCalls[0]);
              if (execRes.completedTask) {
                taskCompleted = true;
              }
            }
          }
        }
      }

      if (runtimeState.unusualTrafficTriggered) {
        return;
      }

      if (runtimeState.cancelled) {
        const stopReason = String(runtimeState.cancelReason || "cancelled");
        runtimeState.phase =
          stopReason.toLowerCase() === "completed" ? "completed" : "cancelled";
        hudLog(`Task ${taskId} stopped (${stopReason})`);
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      if (!taskCompleted) {
        const cleanSummary = stripAcpCallMarkup(finalTurnText).slice(0, 32000);
        const hasOnlyTransientOutput =
          !cleanSummary || isTransientTaskStatusText(cleanSummary);
        if (hasOnlyTransientOutput) {
          const traceText = String(
            cleanSummary || finalTurnText.trim() || lastTurnTransientTrace || ""
          ).trim();
          if (traceText) {
            const transientErr = new Error(
              `Gemini only emitted transient search/thinking status steps (${traceText.length} chars) and never produced a final response`
            );
            transientErr.partialOutput = (
              "Gemini only emitted transient search/thinking status steps and never produced a final response:\n\n" +
              traceText
            ).slice(0, 32000);
            throw transientErr;
          }
          throw new Error("Gemini returned empty response output before completion");
        }
        hudLog("Auto-completing delegated task with Gemini final response…");
        const compResp = await sendBg({
          type: "AP_COMPLETE_TASK",
          taskId,
          port: runtimeState.port,
          summary: cleanSummary,
          artifacts: [],
        });
        if (!compResp || !compResp.ok) {
          throw new Error((compResp && compResp.error) || "failed to submit task completion");
        }
      }

      runtimeState.phase = "completed";
      clearSessionBootstrap(taskId);
      hudLog(`Task ${taskId} completed via Browser ACP!`);
      updateHud();
    } catch (err) {
      runtimeState.hudDeferred = false;
      if (runtimeState.unusualTrafficTriggered) {
        return;
      }
      const errMsg = String((err && err.message) || err || "unknown Gemini ACP error");
      runtimeState.phase = "error";
      hudLog(`Error: ${errMsg}`);
      updateHud();
      if (!runtimeState.cancelled && !claimConflict && !budgetBlocked && taskId) {
        await sendBg({
          type: "AP_FAIL_TASK",
          taskId,
          port: runtimeState.port,
          error: errMsg,
          reason: errMsg,
          timedOut: Boolean((err && err.timedOut) || runtimeState.timedOut),
          timeoutKind: (err && err.timeoutKind) || null,
          partialOutput:
            (err && err.partialOutput) ||
            stripAcpCallMarkup(finalTurnText).slice(0, 32000) ||
            null,
        });
      }
      clearSessionBootstrap(taskId);
    } finally {
      runtimeState.hudDeferred = false;
      runtimeState.runningTask = false;
      if (!navigatingForFreshChat && taskId) {
        sendBg({
          type: "AP_TASK_FINISHED",
          taskId,
          phase: runtimeState.phase,
          conflict: claimConflict,
          handedOff,
          budgetBlocked,
          port: runtimeState.port,
        }).catch(() => {});
      }
    }
  }

  // ── Background Push Messages (AP_RUN_TASK, AP_CANCEL_TASK) ──

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || !msg.type) return;

    if (msg.type === "AP_CANCEL_TASK") {
      const st = String(msg.task_status || msg.status || "").toLowerCase();
      if (
        (!msg.taskId || msg.taskId === runtimeState.taskId) &&
        runtimeState.phase !== "completed" &&
        st !== "completed"
      ) {
        runtimeState.cancelled = true;
        runtimeState.cancelReason = msg.task_status || msg.status || "cancelled";
        stopGenerationAndConfirm().catch(() => {});
        runtimeState.hudDeferred = false;
        runtimeState.phase = "cancelled";
        hudLog(`Cancelled by Persona Studio (${runtimeState.cancelReason})`);
        updateHud();
      }
      sendResponse({ ok: true });
      return;
    }

    if (msg.type === "AP_RUN_TASK") {
      if (msg.taskId && !runtimeState.runningTask) {
        cancelIdleHydrationReprobes();
        runtimeState.cancelled = false;
        runtimeState.cancelReason = null;
        runtimeState.timedOut = false;
        runtimeState.unusualTrafficTriggered = false;
        runtimeState.streamBytes = 0;
        runtimeState.toolCallsCount = 0;
        runtimeState.mcpCalls = 0;
        runtimeState.phase = "starting";
        runtimeState.taskId = msg.taskId;
        runtimeState.mode = (msg.mode || "task").toLowerCase();
        runtimeState.surface = msg.surface || "gemini_web_tasks";
        runtimeState.port = normalizePort(msg.port) || runtimeState.port;
        runtimeState.model = msg.model || null;
        runtimeState.hudDeferred = runtimeState.mode === "agent";
        updateHud();

        runAcpTaskSession(
          runtimeState.taskId,
          runtimeState.mode,
          runtimeState.surface,
          runtimeState.port,
          runtimeState.model
        );
        sendResponse({ ok: true, started: true });
      } else if (runtimeState.runningTask) {
        sendResponse({
          ok: false,
          busy: true,
          currentTaskId: runtimeState.taskId,
          phase: runtimeState.phase,
          error: "tab busy",
        });
      } else {
        sendResponse({ ok: false, error: "missing taskId" });
      }
      return;
    }
  });

  // ── Initialization ──

  async function init() {
    const initialMerged = mergeLaunchSources(
      parseHashParams(),
      window.__AP_INITIAL_BOOTSTRAP__,
      readSessionBootstrap()
    );

    if (initialMerged.port) runtimeState.port = initialMerged.port;
    if (initialMerged.mode) runtimeState.mode = initialMerged.mode;
    if (initialMerged.surface) runtimeState.surface = initialMerged.surface;
    if (initialMerged.model) runtimeState.model = initialMerged.model;

    // Defer HUD mount during Agent mode launch so it never competes with nav selection
    if (initialMerged.mode === "agent") {
      runtimeState.hudDeferred = true;
    } else {
      ensureHud();
    }

    const modelInfo = detectGeminiModel();
    runtimeState.modelId = modelInfo.modelId;
    runtimeState.modelName = modelInfo.modelName;
    if (modelInfo.planTier) {
      runtimeState.detectedPlan = modelInfo.planTier;
    }
    const initDetectedPlan = modelInfo.planTier || runtimeState.detectedPlan || null;
    const initSignedInReady = isSignedInGeminiTabReady();
    runtimeState.signedInReady = initSignedInReady;

    const reg = await sendBg({
      type: "AP_REGISTER_TAB",
      taskId: initialMerged.taskId,
      mode: initialMerged.mode || (isNotebookHost() ? "notebook" : null),
      surface: initialMerged.surface,
      model: initialMerged.model,
      modelName: modelInfo.modelName,
      detectedPlan: initDetectedPlan,
      detected_plan: initDetectedPlan,
      signedInReady: initSignedInReady,
      signed_in_ready: initSignedInReady,
      port: runtimeState.port,
      phase: initialMerged.taskId ? "starting" : "standby",
      url: window.location.href,
    });

    const finalIntent = mergeLaunchSources(initialMerged, reg && reg.assignedIntent);
    if (!finalIntent.port && reg && normalizePort(reg.gatewayPort)) {
      finalIntent.port = normalizePort(reg.gatewayPort);
    }

    if (finalIntent.port) runtimeState.port = finalIntent.port;
    if (finalIntent.mode) runtimeState.mode = finalIntent.mode;
    if (finalIntent.surface) runtimeState.surface = finalIntent.surface;
    if (finalIntent.model) runtimeState.model = finalIntent.model;

    if (reg && reg.gatewayConnected) {
      hudLog(`Connected to Persona Studio gateway (127.0.0.1:${runtimeState.port || reg.gatewayPort})`);
    } else {
      hudLog("Waiting for Persona Studio MCP gateway…");
    }

    if (finalIntent.taskId) {
      runAcpTaskSession(
        finalIntent.taskId,
        finalIntent.mode || (isNotebookHost() ? "notebook" : "task"),
        finalIntent.surface || (isNotebookHost() ? "gemini_web_notebook" : "gemini_web_tasks"),
        finalIntent.port,
        finalIntent.model
      );
    } else {
      const initTraffic = detectUnusualTrafficOrRateLimit();
      if (initTraffic) {
        await handleUnusualTrafficAbort(null, initTraffic);
      } else if (finalIntent.mode) {
        // Manual surface launch from Studio / popup button (Chat / Task / Agent / Notebook)
        runtimeState.hudDeferred = finalIntent.mode === "agent";
        await selectGeminiSurfaceMode(finalIntent.mode, {});
        runtimeState.hudDeferred = false;
        ensureHud();
        runtimeState.phase = "ready";
        hudLog(`Gemini ${finalIntent.mode} mode ready for ACP`);
        updateHud();
        scheduleIdleHydrationReprobes();
      } else {
        runtimeState.hudDeferred = false;
        ensureHud();
        runtimeState.phase = reg && reg.gatewayConnected ? "connected" : "standby";
        updateHud();
        scheduleIdleHydrationReprobes();
      }
    }
  }

  window.addEventListener("pagehide", cancelIdleHydrationReprobes);
  window.addEventListener("focus", maybePassiveReprobeOnVisible);
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("visibilitychange", maybePassiveReprobeOnVisible);
  }

  window.addEventListener("hashchange", () => {
    const h = parseHashParams();
    if (h.taskId && h.taskId !== runtimeState.taskId && !runtimeState.runningTask) {
      runAcpTaskSession(
        h.taskId,
        h.mode || "task",
        h.surface || "gemini_web_tasks",
        h.port || runtimeState.port,
        h.model
      );
    }
  });

  if (typeof globalThis !== "undefined" && globalThis.__AP_TEST_HOOKS__) {
    globalThis.__AP_TEST_HOOKS__.content = {
      runtimeState,
      MAX_ACP_TURNS,
      MODEL_DETECT_THROTTLE_MS,
      GATEWAY_PORT_MIN,
      GATEWAY_PORT_MAX,
      VALID_AP_TASK_RE,
      ISOLATED_SESSION_BOUNDARY,
      ALLOWLISTED_ACP_TOOLS,
      IDLE_REPROBE_DELAYS_MS,
      normalizeUrlPort,
      normalizeApTaskId,
      parseHashParams,
      readSessionBootstrap,
      computeLcpDelta,
      computeLcpDeltaWithBaseline,
      fillContentEditableComposer,
      ensureHud,
      handleUnusualTrafficAbort,
      normalizeScrapedText,
      normalizeGeminiBrandText,
      getElementAllLabelText,
      isGenericGeminiModelName,
      isSignedInGeminiTabReady,
      stripCodeHeaderNoise,
      tryParseToolJson,
      extractBalancedJsonObjects,
      parseAcpCalls,
      extractLiveDomText,
      extractNodeThoughtAndText,
      findStopButton,
      findCancelGenerationModal,
      confirmCancelGenerationDialog,
      stopGenerationAndConfirm,
      clickOnboardingButtons,
      detectUnusualTrafficOrRateLimit,
      detectGeminiModel,
      detectGeminiModelBase,
      detectGeminiPlanTier,
      detectPaidGeminiModeSelector,
      collectModelSwitcherPlanTexts,
      normalizePlanTier,
      PLAN_UPSELL_EXCLUDE_RE,
      PLAN_NON_CHROME_EXCLUDE_SELECTOR,
      SECURITY_OR_TOS_DIALOG_RE,
      TURN_IDLE_STALL_MS,
      TURN_MAX_TOTAL_MS,
      TURN_ACTIVE_EXTENSION_MS,
      TURN_HARD_CAP_MS,
      STREAM_KEEPALIVE_INTERVAL_MS,
      SUBSTANTIAL_FALLBACK_MIN_CHARS,
      getEffectiveTurnHardCapMs,
      getEffectiveTurnActiveExtensionMs,
      getEffectiveStreamKeepaliveIntervalMs,
      getEffectiveSubstantialFallbackMinChars,
      hasResponseCompletionActions,
      stripAcpCallMarkup,
      isTransientTaskStatusText,
      isResponseAborting,
      executeAcpCallAndFormat,
      hasTaskCardCompleteSignal,
      isCleanGeminiAppUrl,
      isChatHistoryLink,
      clickScopedNewChat,
      selectGeminiSurfaceMode,
      streamTurnUntilSettled,
      runAcpTaskSession,
      init,
      scheduleIdleHydrationReprobes,
      cancelIdleHydrationReprobes,
      runIdleHydrationReprobe,
      isHighConfidencePlanAndModelLocked,
      saveClaimedResumeForReload,
      consumeClaimedResume,
    };
  }

  if (typeof globalThis === "undefined" || !globalThis.__AP_TEST_HOOKS__ || !globalThis.__AP_TEST_HOOKS__.skipAutoInit) {
    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", () => setTimeout(init, 400));
    } else {
      setTimeout(init, 400);
    }
  }
})();
