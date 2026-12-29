// AI-Personas Gemini Browser ACP Bridge — Early Bootstrap Capture (document_start)
// Synchronously captures #ap_* launch parameters before Gemini's Angular router
// redirects /app -> /u/0/app and strips URL hash fragments.

(function () {
  "use strict";

  const GATEWAY_PORT_MIN = 18090;
  const GATEWAY_PORT_MAX = 18099;
  const VALID_AP_TASK_RE = /^wc_[0-9a-fA-F]{8,32}$/;
  const LAUNCH_HASH_MAX_AGE_MS = 300000;

  function normalizeAllowedUrlPort(rawPort) {
    if (rawPort == null || String(rawPort).trim() === "") return null;
    const parsedPort = Number(rawPort);
    return Number.isInteger(parsedPort) &&
      parsedPort >= GATEWAY_PORT_MIN &&
      parsedPort <= GATEWAY_PORT_MAX
      ? parsedPort
      : null;
  }

  function normalizeApTaskId(rawTask) {
    if (rawTask == null) return null;
    const s = String(rawTask).trim();
    return VALID_AP_TASK_RE.test(s) ? s : null;
  }

  function parseApParams(rawHash, rawSearch) {
    const hashStr = String(rawHash || "").replace(/^#/, "");
    const searchStr = String(rawSearch || "").replace(/^\?/, "");
    const hashParams = new URLSearchParams(hashStr);
    const searchParams = new URLSearchParams(searchStr);

    const pick = (key) => {
      const h = hashParams.get(key);
      if (h !== null && h.trim() !== "") return h.trim();
      const s = searchParams.get(key);
      if (s !== null && s.trim() !== "") return s.trim();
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
        hasParams: false,
      };
    }
    const port = normalizeAllowedUrlPort(pick("ap_port"));
    const mode = pick("ap_mode") ? pick("ap_mode").toLowerCase() : null;
    const surface = pick("ap_surface");
    const model = pick("ap_model");

    return {
      taskId,
      mode,
      surface,
      port,
      model,
      hasParams: Boolean(taskId || mode || surface || port || model),
    };
  }

  function serializeSafeHash(parsed) {
    const out = new URLSearchParams();
    if (parsed.taskId) out.set("ap_task", parsed.taskId);
    if (parsed.mode) out.set("ap_mode", parsed.mode);
    if (parsed.surface) out.set("ap_surface", parsed.surface);
    if (parsed.port) out.set("ap_port", String(parsed.port));
    if (parsed.model) out.set("ap_model", parsed.model);
    const qs = out.toString();
    return qs ? "#" + qs : "";
  }

  if (typeof globalThis !== "undefined" && globalThis.__AP_TEST_HOOKS__) {
    globalThis.__AP_TEST_HOOKS__.bootstrap = {
      GATEWAY_PORT_MIN,
      GATEWAY_PORT_MAX,
      VALID_AP_TASK_RE,
      LAUNCH_HASH_MAX_AGE_MS,
      normalizeAllowedUrlPort,
      normalizeApTaskId,
      parseApParams,
      serializeSafeHash,
    };
  }

  try {
    const rawHash = window.location.hash || "";
    const rawSearch = window.location.search || "";
    const rawHref = window.location.href || "";
    const parsed = parseApParams(rawHash, rawSearch);

    const bootstrap = {
      hash: parsed.hasParams ? serializeSafeHash(parsed) : "",
      search: rawSearch,
      href: rawHref,
      taskId: parsed.taskId,
      mode: parsed.mode,
      surface: parsed.surface,
      port: parsed.port,
      model: parsed.model,
      capturedAt: Date.now(),
    };

    if (parsed.hasParams) {
      let completedTask = "";
      try {
        completedTask = window.sessionStorage.getItem("__ap_completed_task") || "";
      } catch (_) {}
      if (parsed.taskId && completedTask && parsed.taskId === completedTask) {
        bootstrap.taskId = null;
      }
      window.__AP_INITIAL_BOOTSTRAP__ = bootstrap;
      try {
        const serializedHash = serializeSafeHash({
          ...parsed,
          taskId: bootstrap.taskId,
        });
        if (serializedHash) {
          window.sessionStorage.setItem("__ap_launch_hash", serializedHash);
          window.sessionStorage.setItem("__ap_launch_ts", String(Date.now()));
          window.sessionStorage.setItem("__ap_launch_bootstrap", JSON.stringify(bootstrap));
        }
      } catch (_) {}
    } else {
      // Preserve any previously captured same-origin redirect launch hash if recent (< 5 min)
      let restored = null;
      try {
        const savedTs = Number(window.sessionStorage.getItem("__ap_launch_ts"));
        const savedHash = window.sessionStorage.getItem("__ap_launch_hash") || "";
        const completedTask = window.sessionStorage.getItem("__ap_completed_task") || "";
        const ageMs = Date.now() - savedTs;
        if (
          savedHash &&
          Number.isFinite(savedTs) &&
          savedTs > 0 &&
          ageMs >= 0 &&
          ageMs < LAUNCH_HASH_MAX_AGE_MS
        ) {
          const fromSaved = parseApParams(savedHash, "");
          if (fromSaved.taskId && completedTask && fromSaved.taskId === completedTask) {
            fromSaved.taskId = null;
            fromSaved.hasParams = Boolean(
              fromSaved.mode || fromSaved.surface || fromSaved.port || fromSaved.model
            );
          }
          if (fromSaved.hasParams) {
            restored = {
              hash: serializeSafeHash(fromSaved),
              search: rawSearch,
              href: rawHref,
              taskId: fromSaved.taskId,
              mode: fromSaved.mode,
              surface: fromSaved.surface,
              port: fromSaved.port,
              model: fromSaved.model,
              capturedAt: savedTs,
            };
          }
        }
      } catch (_) {}

      if (!window.__AP_INITIAL_BOOTSTRAP__) {
        window.__AP_INITIAL_BOOTSTRAP__ = restored || bootstrap;
      }
    }
  } catch (_) {}
})();
