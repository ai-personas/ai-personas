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
  const TURN_TIMEOUT_MS = 180000;
  const SEND_POLL_TIMEOUT_MS = 4000;
  const LAUNCH_HASH_MAX_AGE_MS = 5 * 60 * 1000;
  const UNUSUAL_TRAFFIC_COOLDOWN_SECS = 900;
  const UNUSUAL_TRAFFIC_HUD_MESSAGE =
    "PAUSED: Google unusual traffic / verification detected — automated browser dispatch halted";
  const UNUSUAL_TRAFFIC_URL_RE = /\/sorry\b|recaptcha|challenge\/recaptcha/i;
  const UNUSUAL_TRAFFIC_TEXT_RE =
    /our systems have detected unusual traffic|unusual traffic from your computer|verify you(?:'re| are) human|too many requests|you(?:'ve| have) reached your (?:daily |hourly |message )?limit|rate limit exceeded/i;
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
    "personas_consult_persona",
    "personas_poll_consultation",
    "personas_report_progress",
    "personas_complete_task",
    "personas_workspace_list",
    "personas_workspace_search",
    "personas_workspace_read",
  ]);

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
    streamBytes: 0,
    toolCallsCount: 0,
    mcpCalls: 0,
    runningTask: false,
    cancelled: false,
    cancelReason: null,
    unusualTrafficTriggered: false,
    hudDeferred: false,
    logs: [],
  };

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

    const modeVal = pick("ap_mode");
    return {
      taskId: pick("ap_task"),
      mode: modeVal ? modeVal.toLowerCase() : null,
      surface: pick("ap_surface"),
      port: normalizePort(pick("ap_port")),
      model: pick("ap_model"),
    };
  }

  function readSessionBootstrap() {
    try {
      const ts = Number(window.sessionStorage.getItem("__ap_launch_ts") || "0");
      if (ts && Date.now() - ts > LAUNCH_HASH_MAX_AGE_MS) {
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
              taskId: parsed.taskId || obj.taskId || null,
              mode: parsed.mode || (obj.mode ? String(obj.mode).toLowerCase() : null),
              surface: parsed.surface || obj.surface || null,
              port: normalizePort(parsed.port) || normalizePort(obj.port) || null,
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
    } catch (_) {}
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

  function detectUnusualTrafficOrRateLimit(opts = {}) {
    const href = String(window.location.href || "");
    if (UNUSUAL_TRAFFIC_URL_RE.test(href)) {
      return {
        triggered: true,
        reason: `Google unusual traffic / verification URL detected (${href})`,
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
          return {
            triggered: true,
            reason: `Google unusual traffic / rate limit detected: "${match[0]}"`,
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
            return {
              triggered: true,
              reason: `Google unusual traffic / verification interstitial detected: "${match[0]}"`,
            };
          }
        }
      }
    } catch (_) {}

    return null;
  }

  async function handleUnusualTrafficAbort(taskId, detection) {
    const reason =
      (detection && detection.reason) ||
      "Google unusual traffic / verification detected";
    clickStopButton();
    const alreadyTriggered = runtimeState.unusualTrafficTriggered;
    runtimeState.unusualTrafficTriggered = true;
    runtimeState.cancelled = true;
    runtimeState.cancelReason = "unusual_traffic";
    runtimeState.hudDeferred = false;
    runtimeState.phase = "paused_cooldown";
    ensureHud();
    hudLog(UNUSUAL_TRAFFIC_HUD_MESSAGE);
    hudLog(`Detail: ${reason}`);
    updateHud();
    clearSessionBootstrap(taskId || runtimeState.taskId);

    if (!alreadyTriggered) {
      await sendBg({
        type: "AP_UNUSUAL_TRAFFIC",
        taskId: taskId || runtimeState.taskId || null,
        port: runtimeState.port,
        cooldownSecs: UNUSUAL_TRAFFIC_COOLDOWN_SECS,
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

    while (queue.length > 0) {
      const current = queue.shift();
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

  // ── Gemini DOM Model Detection ──

  const MODEL_EXCLUDE_RE =
    /(?:upgrade|try |subscribe|sign in|log in|gemini advanced|get pro|get ultra|new chat|settings|help|activity|gem\b|feedback|share|send|more options|menu|account|notification)/i;

  function detectGeminiModel() {
    const comp = findComposer();
    const compScope = comp ? getComposerContainer(comp) : null;
    const modelWordRe =
      /\b(carbon|neon|helium|hydrogen|gemini|pro|thinking|flash|ultra|3\.1|3\.0|2\.5|fast)\b/i;

    const extractFromRoot = (root, selectors) => {
      for (const sel of selectors) {
        const els = deepQuerySelectorAll(sel, root);
        for (const el of els) {
          if (!isVisible(el)) continue;
          if (
            el.closest &&
            el.closest("bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role='navigation']")
          ) {
            continue;
          }
          const txt = cleanLabel(el);
          if (!txt || txt.length > 48) continue;
          if (MODEL_EXCLUDE_RE.test(txt)) continue;
          if (modelWordRe.test(txt)) {
            const clean = txt.replace(/\s+/g, " ").trim();
            const label = /gemini/i.test(clean) ? clean : `Gemini · ${clean}`;
            return {
              modelId: clean.toLowerCase().replace(/[^a-z0-9._-]+/g, "-"),
              modelName: label,
            };
          }
        }
      }
      return null;
    };

    if (compScope && compScope !== document) {
      const fromComposer = extractFromRoot(compScope, [
        'button[aria-label*="model" i]',
        '[data-test-id*="model-selector"]',
        '[data-test-id*="bard-mode"]',
        "bard-mode-switcher button",
        'button[aria-haspopup="menu"]',
        'button[aria-haspopup="listbox"]',
        "button",
      ]);
      if (fromComposer) return fromComposer;
    }

    const fromPage = extractFromRoot(document, [
      'button[aria-label*="model" i]',
      '[data-test-id*="model-selector"]',
      '[data-test-id*="bard-mode"]',
      "bard-mode-switcher button",
      "header button",
    ]);
    if (fromPage) return fromPage;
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
      if (opts.excludeChatHistory) {
        if (
          el.matches('a[href*="/app/"]') ||
          el.closest(
            'a[href*="/app/"], [data-test-id*="conversation"], .conversation-items-container, conversations-list'
          )
        ) {
          continue;
        }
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
    const onboardingRe = /^(?:let'?s\s+get\s+started|get\s+started|continue|got\s+it|accept)$/i;
    const dialogs = getOpenDialogs();
    const roots = dialogs.length > 0 ? dialogs : [document];
    for (const root of roots) {
      const btn = findClickableMatching(onboardingRe, root, {
        selector: 'button, [role="button"]',
        excludeDisabled: true,
      });
      if (btn && !MODEL_EXCLUDE_RE.test(cleanLabel(btn))) {
        btn.click();
        hudLog(`Clicked onboarding button: ${cleanLabel(btn)}`);
        await sleep(800);
        return true;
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

    // Stage 3: Build Quill <p> lines directly + remove .ql-blank + single Event("input")
    comp.innerHTML = "";
    const lines = String(text).split(/\r?\n/);
    for (const line of lines) {
      const p = document.createElement("p");
      if (line.length === 0) {
        p.appendChild(document.createElement("br"));
      } else {
        p.textContent = line;
      }
      comp.appendChild(p);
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

  async function clickScopedNewChat() {
    const sidebar = await ensureSidebarOpen();
    const searchRoots = [];
    if (sidebar) searchRoots.push(sidebar);
    const header = document.querySelector("header");
    if (header) searchRoots.push(header);
    searchRoots.push(document);

    for (const root of searchRoots) {
      const btn = findClickableMatching(/^new\s+chat$/i, root, {
        selector: 'button, a, [role="button"], [role="menuitem"]',
        excludeDisabled: true,
        excludeChatHistory: true,
      });
      if (btn) {
        btn.click();
        hudLog("Clicked scoped: New chat");
        await sleep(1000);
        return true;
      }
    }
    return false;
  }

  async function selectGeminiSurfaceMode(mode, taskContext = {}) {
    const m = (mode || "task").toLowerCase();
    hudLog(`Selecting Gemini Browser surface: ${m}`);
    await sleep(600);

    // ── AGENT MODE ──
    if (m === "agent") {
      const sidebar = await ensureSidebarOpen();
      const navRoot = sidebar || document;
      let agentNav = findClickableMatching(/^agent$/i, navRoot, {
        selector: 'button, a, [role="button"], [role="menuitem"], [role="tab"], [role="listitem"]',
        excludeChatHistory: true,
      });
      if (agentNav && isControlActive(agentNav) && getUserQueryNodes().length > 0) {
        // Reusing a tab that already completed an Agent task: reset via New chat before re-entering Agent
        await clickScopedNewChat();
        const freshSidebar = await ensureSidebarOpen();
        agentNav = findClickableMatching(/^agent$/i, freshSidebar || document, {
          selector: 'button, a, [role="button"], [role="menuitem"], [role="tab"], [role="listitem"]',
          excludeChatHistory: true,
        });
      }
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
      return { handedOff: false };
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
        const opensBlank =
          (newNb.getAttribute("target") || "").toLowerCase() === "_blank" ||
          /notebook(?:lm)?\.google\.com/i.test(newNb.getAttribute("href") || "");
        newNb.click();
        hudLog(`Clicked: ${cleanLabel(newNb)}`);
        await sleep(1300);

        // Check if clicking + New notebook opened a child Notebook tab that took over the task
        if (taskContext && taskContext.taskId && (opensBlank || document.hidden)) {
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
      const offLanding = !/^\/(?:u\/\d+\/)?app\/?$/i.test(window.location.pathname || "");
      if (getResponseNodes().length > 0 || offLanding) {
        await clickScopedNewChat();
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
      return { handedOff: false };
    }

    // ── TASK MODE (default) ──
    const offLanding = !/^\/(?:u\/\d+\/)?app\/?$/i.test(window.location.pathname || "");
    if (getResponseNodes().length > 0 || offLanding) {
      await clickScopedNewChat();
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
          !(
            el.closest &&
            el.closest("bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role='navigation']")
          )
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
        if (btn && isVisible(btn)) return btn;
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

  function extractNodeThoughtAndText(node) {
    if (!node) return { thought: "", text: "" };

    autoExpandCollapsedThoughts(node);

    // Leaf-only thought extraction (eliminates 2x-8x parent+child duplication)
    const thoughtSelectors =
      'model-thoughts .markdown, model-thoughts .thoughts-content, [data-test-id*="thought-content"], model-thoughts';
    const rawThoughtMatches = deepQuerySelectorAll(thoughtSelectors, node).filter((el) =>
      isVisible(el, { requireInViewport: false })
    );
    const leafThoughtEls = filterLeafElements(rawThoughtMatches);
    const thought = leafThoughtEls
      .map((el) => (el.innerText || "").trim())
      .filter(Boolean)
      .join("\n")
      .replace(/^(?:show|hide)\s+thinking\s*/i, "")
      .trim();

    // Leaf-only response text extraction (excluding model-thoughts & UI action chrome)
    const cleanElText = (el) => {
      try {
        const clone = el.cloneNode(true);
        const uiChrome = clone.querySelectorAll(
          'model-thoughts, [data-test-id*="thought"], mat-icon, .google-symbols, .material-icons, .material-symbols-outlined, .material-symbols-rounded, message-actions, .response-footer, .action-buttons, .feedback-buttons, button[aria-label*="copy" i], button[aria-label*="more" i], button[aria-label*="reply" i], button[aria-label*="thumb" i], button[aria-label*="share" i]'
        );
        for (let i = 0; i < uiChrome.length; i++) {
          if (!uiChrome[i].closest("pre, code")) uiChrome[i].remove();
        }
        return (clone.innerText || clone.textContent || "")
          .replace(/\b(?:replymore_horiz|more_horiz|more_vert|content_copy|thumb_up|thumb_down)\b/g, "")
          .trim();
      } catch (_) {
        return (el.innerText || "").trim();
      }
    };

    const bodySelectors =
      ".markdown, message-content, .response-content, .to-user-message-card-content, labs-tailwind-doc-viewer";
    const rawBodyMatches = deepQuerySelectorAll(bodySelectors, node).filter(
      (el) =>
        isVisible(el, { requireInViewport: false }) &&
        !el.closest('model-thoughts, [data-test-id*="thought"]')
    );
    const leafBodyEls = filterLeafElements(rawBodyMatches);

    let text = "";
    if (leafBodyEls.length > 0) {
      text = leafBodyEls
        .map((el) => cleanElText(el))
        .filter(Boolean)
        .join("\n\n");
    } else {
      text = cleanElText(node);
    }

    if (thought && text.startsWith(thought)) {
      text = text.slice(thought.length).trim();
    }

    return { thought, text };
  }

  // ── Longest-Common-Prefix Streaming Delta ──

  function computeLcpDelta(prev, next) {
    if (!next || next === prev) return "";
    let i = 0;
    const max = Math.min(prev.length, next.length);
    while (i < max && prev.charCodeAt(i) === next.charCodeAt(i)) {
      i += 1;
    }
    return next.slice(i);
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

  function stripCodeHeaderNoise(raw) {
    let s = String(raw || "").trim();
    // Strip markdown code fences
    s = s.replace(/^```(?:acp_call|json|xml|text|plaintext)?\s*/i, "").replace(/\s*```$/i, "").trim();
    // Strip Gemini rendered code-card headers ("json\nCopy code\n", "Copy code\n", etc.)
    s = s.replace(/^(?:(?:acp_call|json|xml|text|plaintext)\s*\n)?\s*(?:Copy\s+code|content_copy)\s*\n?/i, "").trim();
    return s;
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
        if (obj && typeof obj.tool === "string" && obj.tool.trim()) {
          return {
            tool: obj.tool.trim(),
            arguments: obj.arguments && typeof obj.arguments === "object" ? obj.arguments : {},
            raw: candidate,
          };
        }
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
    const len = text.length;
    for (let i = 0; i < len; i++) {
      if (text[i] !== "{") continue;
      // Fast pre-check that this object starts near a "tool":"personas_..." key
      const snippet = text.slice(i, Math.min(len, i + 120));
      if (!/^\{\s*"tool"\s*:\s*"personas_[a-z0-9_]+"/i.test(snippet)) continue;

      let depth = 0;
      let inString = false;
      let escaped = false;
      let endIdx = -1;
      for (let j = i; j < len; j++) {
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
      if (endIdx > i) {
        objects.push(text.slice(i, endIdx + 1));
        i = endIdx;
      }
    }
    return objects;
  }

  function parseAcpCalls(text) {
    const calls = [];
    if (!text) return calls;

    const normalized = decodeHtmlEntities(text);
    const seenKeys = new Set();

    const addIfUnique = (parsed, requireAllowlist) => {
      if (!parsed || !parsed.tool) return;
      if (requireAllowlist && !ALLOWLISTED_ACP_TOOLS.has(parsed.tool)) return;
      const key = `${parsed.tool}::${stableStringify(parsed.arguments)}`;
      if (seenKeys.has(key)) return;
      seenKeys.add(key);
      calls.push(parsed);
    };

    // 1) Explicit <acp_call>...</acp_call> tags
    const tagRe = /<acp_call>\s*([\s\S]*?)\s*<\/acp_call>/gi;
    let m;
    while ((m = tagRe.exec(normalized)) !== null) {
      addIfUnique(tryParseToolJson(m[1]), false);
    }

    // 2) Fenced ```acp_call / ```json blocks
    const fenceRe = /```(?:acp_call|json)\s*\n?([\s\S]*?)\s*```/gi;
    while ((m = fenceRe.exec(normalized)) !== null) {
      const inner = m[1];
      if (/<acp_call>/i.test(inner)) {
        const innerTagRe = /<acp_call>\s*([\s\S]*?)\s*<\/acp_call>/gi;
        let im;
        while ((im = innerTagRe.exec(inner)) !== null) {
          addIfUnique(tryParseToolJson(im[1]), false);
        }
      } else {
        addIfUnique(tryParseToolJson(inner), true);
      }
    }

    // 3) Gemini rendered code cards ("json\nCopy code\n{...}") & standalone allowlisted {"tool":"personas_*"} JSON
    const cleanedCards = normalized.replace(
      /(?:^|\n)\s*(?:acp_call|json)\s*\n\s*(?:Copy\s+code|content_copy)\s*\n/gi,
      "\n"
    );
    const balancedObjs = extractBalancedJsonObjects(cleanedCards);
    for (const rawObj of balancedObjs) {
      addIfUnique(tryParseToolJson(rawObj), true);
    }

    return calls;
  }

  // ── Live Streaming Loop (Set-Based Baseline, LCP Deltas, Serialized Chunks, Abort Check) ──

  function isResponseAborting(resp) {
    if (!resp || typeof resp !== "object") return false;
    if (resp.abort === true || resp.cancelled === true) return true;
    const st = String(resp.status || "").toLowerCase();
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

  function isTransientTaskStatusText(rawText) {
    const t = String(rawText || "").trim();
    if (!t) return true;
    if (parseAcpCalls(t).length > 0) return false;
    const lines = t
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter(Boolean)
      .filter(
        (l) =>
          !/^(?:thinking it through\.{0,3}|putting together your research steps|complete|gemini said|creating .*notebook.*|initializing .*notebook.*|setting up.*notebook.*|connecting to|gemini notebook|gathering .*|structuring .*|aligning .*|extracting .*|answer now)$/i.test(
            l
          )
      );
    if (lines.length === 0) return true;
    if (/\bgemini said\s*$/i.test(t) && t.length < 140) return true;
    if (
      /putting together your research steps/i.test(t) &&
      lines.join(" ").length < 180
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

  async function streamTurnUntilSettled(taskId, baselineNodes, promptMarker) {
    const startMs = Date.now();
    let lastText = "";
    let lastThought = "";
    let lastChangedAt = Date.now();
    let lastTrafficDomCheckAt = 0;
    let sawResponse = false;
    const isMultiStepMode =
      runtimeState.mode === "task" ||
      runtimeState.mode === "agent" ||
      runtimeState.mode === "notebook";
    const effectiveSettleMs = isMultiStepMode ? Math.max(TURN_SETTLE_MS, 7000) : TURN_SETTLE_MS;

    while (Date.now() - startMs < TURN_TIMEOUT_MS) {
      if (runtimeState.cancelled) {
        clickStopButton();
        break;
      }

      await sleep(STREAM_INTERVAL_MS);
      if (runtimeState.cancelled) {
        clickStopButton();
        break;
      }

      const nowCheck = Date.now();
      const doFullDomCheck = nowCheck - lastTrafficDomCheckAt >= 1000;
      if (doFullDomCheck) lastTrafficDomCheckAt = nowCheck;
      const trafficHit = detectUnusualTrafficOrRateLimit({ urlOnly: !doFullDomCheck });
      if (trafficHit) {
        await handleUnusualTrafficAbort(taskId, trafficHit);
        return { text: lastText, thought: lastThought, unusualTraffic: true };
      }

      const generating = isGeminiGenerating();
      const userNodes = getUserQueryNodes();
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
      } else if (promptMarker && userNodes.length > 0 && Date.now() - startMs < 15000) {
        // Wait for our submitted user-query bubble before reading any response node
        newNodes = [];
      }
      // NEVER read nodes[baseline - 1] when no new response node has appeared!
      const targetNode = newNodes.length > 0 ? newNodes[newNodes.length - 1] : null;

      const modelInfo = detectGeminiModel();
      runtimeState.modelId = modelInfo.modelId;
      runtimeState.modelName = modelInfo.modelName;

      if (targetNode) {
        const { thought, text } = extractNodeThoughtAndText(targetNode);

        if (thought && thought !== lastThought) {
          const delta = computeLcpDelta(lastThought, thought);
          lastThought = thought;
          if (delta.length > 0) {
            lastChangedAt = Date.now();
            sawResponse = true;
            runtimeState.streamBytes += delta.length;
            runtimeState.phase = "thinking";
            updateHud();

            const streamResp = await sendBg({
              type: "AP_STREAM_CHUNK",
              taskId,
              port: runtimeState.port,
              sessionUpdate: "agent_thought_chunk",
              delta,
              reasoning: thought.slice(-1800),
              preview: lastText ? lastText.slice(-1800) : null,
              isThought: true,
              streamBytes: runtimeState.streamBytes,
              modelId: modelInfo.modelId,
              modelName: modelInfo.modelName,
              phase: "thinking",
            });
            if (isResponseAborting(streamResp)) {
              runtimeState.cancelled = true;
              runtimeState.cancelReason = (streamResp && streamResp.status) || "cancelled";
              clickStopButton();
              break;
            }
          }
        }

        if (text && text !== lastText) {
          const delta = computeLcpDelta(lastText, text);
          lastText = text;
          if (delta.length > 0) {
            lastChangedAt = Date.now();
            sawResponse = true;
            runtimeState.streamBytes += delta.length;
            runtimeState.phase = "streaming";
            updateHud();

            const streamResp = await sendBg({
              type: "AP_STREAM_CHUNK",
              taskId,
              port: runtimeState.port,
              sessionUpdate: "agent_message_chunk",
              delta,
              preview: text.slice(-1800),
              reasoning: lastThought ? lastThought.slice(-1800) : null,
              isThought: false,
              streamBytes: runtimeState.streamBytes,
              modelId: modelInfo.modelId,
              modelName: modelInfo.modelName,
              phase: "streaming",
            });
            if (isResponseAborting(streamResp)) {
              runtimeState.cancelled = true;
              runtimeState.cancelReason = (streamResp && streamResp.status) || "cancelled";
              clickStopButton();
              break;
            }
          }
        }
      }

      // Settle faster once a complete ACP tool call is emitted
      const hasAcpCall = lastText.includes("</acp_call>") || parseAcpCalls(lastText).length > 0;
      if (
        sawResponse &&
        hasAcpCall &&
        ((!generating && Date.now() - lastChangedAt >= 900) ||
          Date.now() - lastChangedAt >= 3000)
      ) {
        break;
      }

      if (
        sawResponse &&
        !generating &&
        !isTransientTaskStatusText(lastText) &&
        Date.now() - lastChangedAt >= effectiveSettleMs
      ) {
        break;
      }

      // Guard: if stuck on transient status text (e.g., Gemini provisioning a new Notebook) with no generation for >60s, settle anyway
      if (
        sawResponse &&
        !generating &&
        isTransientTaskStatusText(lastText) &&
        Date.now() - lastChangedAt >= 60000
      ) {
        break;
      }
    }

    return { text: lastText, thought: lastThought };
  }

  // ── Bidirectional ACP -> MCP Tool Execution ──

  async function executeAcpCallAndFormat(taskId, call) {
    runtimeState.toolCallsCount += 1;
    runtimeState.mcpCalls = runtimeState.toolCallsCount;
    runtimeState.phase = `MCP:${call.tool}`;
    hudLog(`ACP → MCP: ${call.tool}`);
    updateHud();

    const resp = await sendBg({
      type: "AP_ACP_TOOL",
      taskId,
      port: runtimeState.port,
      tool: call.tool,
      arguments: call.arguments,
    });

    if (isResponseAborting(resp)) {
      runtimeState.cancelled = true;
      runtimeState.cancelReason = (resp && resp.status) || "cancelled";
      clickStopButton();
      return {
        aborted: true,
        completedTask: false,
        resultBlock: "",
      };
    }

    if (
      call.tool === "personas_consult_persona" &&
      resp &&
      resp.ok &&
      resp.result &&
      resp.result.status === "pending" &&
      resp.result.consultation_id
    ) {
      const cid = resp.result.consultation_id;
      hudLog(`Consulting persona (polling ${cid})…`);
      const pollStart = Date.now();
      while (Date.now() - pollStart < 180000) {
        if (runtimeState.cancelled) {
          return { aborted: true, completedTask: false, resultBlock: "" };
        }
        await sleep(2500);
        if (runtimeState.cancelled) {
          return { aborted: true, completedTask: false, resultBlock: "" };
        }
        const pollResp = await sendBg({
          type: "AP_POLL_CONSULTATION",
          taskId,
          port: runtimeState.port,
          consultationId: cid,
        });
        if (pollResp && (pollResp.status === "completed" || pollResp.status === "expired")) {
          hudLog(`Persona answered consultation ${cid}`);
          return {
            aborted: false,
            completedTask: false,
            resultBlock: `<acp_result tool="${call.tool}">${JSON.stringify(pollResp)}</acp_result>`,
          };
        }
      }
    }

    const completedTask = call.tool === "personas_complete_task" && Boolean(resp && resp.ok);
    const body =
      resp && resp.ok ? resp.result : { error: (resp && resp.error) || "tool call failed" };
    hudLog(`MCP ← ${call.tool}: ${resp && resp.ok ? "OK" : "ERR"}`);
    return {
      aborted: false,
      completedTask,
      resultBlock: `<acp_result tool="${call.tool}">${JSON.stringify(body)}</acp_result>`,
    };
  }

  // ── Full Delegated Task Session Lifecycle ──

  async function runAcpTaskSession(taskId, mode, surface, port, model) {
    if (runtimeState.runningTask) return;
    runtimeState.runningTask = true;
    runtimeState.cancelled = false;
    runtimeState.cancelReason = null;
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

    try {
      // PRE-FLIGHT GUARD: check unusual traffic / rate limit BEFORE claiming or starting task
      const preStartTraffic = detectUnusualTrafficOrRateLimit();
      if (preStartTraffic) {
        await handleUnusualTrafficAbort(taskId, preStartTraffic);
        return;
      }

      // STEP 1: CLAIM FIRST before surface selection so watchdog sees claim & Notebook gets brief/title
      const initialModel = detectGeminiModel();
      runtimeState.modelId = initialModel.modelId;
      runtimeState.modelName = initialModel.modelName;

      hudLog(`Claiming task ${taskId} (${initialModel.modelName})…`);
      const claim = await sendBg({
        type: "AP_CLAIM_TASK",
        taskId,
        mode: runtimeState.mode,
        modelId: initialModel.modelId,
        modelName: initialModel.modelName,
        port: runtimeState.port,
      });
      if (!claim || !claim.ok) {
        throw new Error((claim && claim.error) || "failed to claim delegated task");
      }
      if (normalizePort(claim.port) && !runtimeState.port) {
        runtimeState.port = normalizePort(claim.port);
      }

      if (runtimeState.cancelled) {
        runtimeState.hudDeferred = false;
        runtimeState.phase = "cancelled";
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      const taskContext = {
        taskId,
        brief: (claim.claimed && claim.claimed.brief) || claim.brief || "",
        title: (claim.claimed && claim.claimed.title) || claim.title || "",
        bootstrapPrompt: claim.acp_bootstrap_prompt || "",
      };

      // STEP 2: Select Gemini Browser surface mode (Task / Chat / Agent / Notebook)
      runtimeState.phase = "launching";
      updateHud();

      const surfaceRes = await selectGeminiSurfaceMode(runtimeState.mode, taskContext);
      runtimeState.hudDeferred = false;
      ensureHud();
      updateHud();

      if (surfaceRes && surfaceRes.handedOff) {
        runtimeState.phase = "handed_off";
        hudLog(`Handed off ${taskId} to newly opened Notebook tab`);
        updateHud();
        return;
      }

      if (runtimeState.unusualTrafficTriggered) {
        return;
      }
      if (runtimeState.cancelled) {
        runtimeState.phase = "cancelled";
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      const postSurfaceModel = detectGeminiModel();
      runtimeState.modelId = postSurfaceModel.modelId;
      runtimeState.modelName = postSurfaceModel.modelName;

      let nextPrompt = claim.acp_bootstrap_prompt;
      let taskCompleted = false;
      let finalTurnText = "";

      for (let turn = 1; turn <= MAX_ACP_TURNS; turn++) {
        if (runtimeState.cancelled) break;

        // Check for unusual traffic / rate limit BEFORE pacing & submitting each turn
        const preTurnTraffic = detectUnusualTrafficOrRateLimit();
        if (preTurnTraffic) {
          await handleUnusualTrafficAbort(taskId, preTurnTraffic);
          return;
        }

        // Gentle human pacing before submission (1.2-2.0s before Turn 1, 2.8-4.5s before Turn >= 2)
        const paceMs =
          turn === 1
            ? 1200 + Math.floor(Math.random() * 800)
            : 2800 + Math.floor(Math.random() * 1700);
        runtimeState.phase = `pacing (turn ${turn})`;
        hudLog(`Pacing ${paceMs}ms before submitting ACP turn ${turn}…`);
        updateHud();
        await interruptibleSleep(paceMs);
        if (runtimeState.cancelled) break;

        const postPaceTraffic = detectUnusualTrafficOrRateLimit();
        if (postPaceTraffic) {
          await handleUnusualTrafficAbort(taskId, postPaceTraffic);
          return;
        }

        const baselineNodes = new Set(getResponseNodes());
        const promptMarker = turn === 1 ? taskId : "<acp_result";
        runtimeState.phase = `turn ${turn}`;
        hudLog(`Submitting ACP turn ${turn} to Gemini (${runtimeState.mode})…`);
        updateHud();

        await submitPromptToGemini(nextPrompt, baselineNodes);
        if (runtimeState.cancelled) break;

        const turnOut = await streamTurnUntilSettled(taskId, baselineNodes, promptMarker);
        if (runtimeState.unusualTrafficTriggered || (turnOut && turnOut.unusualTraffic)) {
          return;
        }
        if (runtimeState.cancelled) break;

        if (turnOut.text && turnOut.text.trim()) {
          finalTurnText = turnOut.text;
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

        nextPrompt =
          resultBlocks.join("\n\n") +
          "\n\nContinue executing your delegated task using the ACP tool result above. Emit another `<acp_call>` if needed, or finish by calling `<acp_call>{\"tool\":\"personas_complete_task\",\"arguments\":{\"task_id\":\"" +
          taskId +
          "\",\"summary\":\"<grounded summary>\",\"artifacts\":[]}}</acp_call>`.";
      }

      if (runtimeState.unusualTrafficTriggered) {
        return;
      }

      if (runtimeState.cancelled) {
        runtimeState.phase = "cancelled";
        hudLog(`Task ${taskId} stopped (${runtimeState.cancelReason || "cancelled"})`);
        clearSessionBootstrap(taskId);
        updateHud();
        return;
      }

      if (!taskCompleted) {
        if (!finalTurnText.trim()) {
          throw new Error("Gemini returned empty response output before completion");
        }
        hudLog("Auto-completing delegated task with Gemini final response…");
        const cleanSummary = finalTurnText
          .replace(/<acp_call>[\s\S]*?<\/acp_call>/gi, "")
          .trim()
          .slice(0, 32000);
        const compResp = await sendBg({
          type: "AP_COMPLETE_TASK",
          taskId,
          port: runtimeState.port,
          summary: cleanSummary || finalTurnText.trim(),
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
      if (!runtimeState.cancelled && taskId) {
        await sendBg({
          type: "AP_FAIL_TASK",
          taskId,
          port: runtimeState.port,
          error: errMsg,
          reason: errMsg,
        });
      }
      clearSessionBootstrap(taskId);
    } finally {
      runtimeState.hudDeferred = false;
      runtimeState.runningTask = false;
    }
  }

  // ── Background Push Messages (AP_RUN_TASK, AP_CANCEL_TASK) ──

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || !msg.type) return;

    if (msg.type === "AP_CANCEL_TASK") {
      const st = String(msg.status || "").toLowerCase();
      if (
        (!msg.taskId || msg.taskId === runtimeState.taskId) &&
        runtimeState.phase !== "completed" &&
        st !== "completed"
      ) {
        runtimeState.cancelled = true;
        runtimeState.cancelReason = msg.status || "cancelled";
        clickStopButton();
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
        runtimeState.cancelled = false;
        runtimeState.cancelReason = null;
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
        runtimeState.hudDeferred = false;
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

    const reg = await sendBg({
      type: "AP_REGISTER_TAB",
      taskId: initialMerged.taskId,
      mode: initialMerged.mode || (isNotebookHost() ? "notebook" : null),
      surface: initialMerged.surface,
      model: initialMerged.model,
      modelName: modelInfo.modelName,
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
      } else {
        runtimeState.hudDeferred = false;
        ensureHud();
        runtimeState.phase = reg && reg.gatewayConnected ? "connected" : "standby";
        updateHud();
      }
    }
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

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => setTimeout(init, 400));
  } else {
    setTimeout(init, 400);
  }
})();
