// AI-Personas Gemini Browser ACP Bridge — Early Bootstrap Capture (document_start)
// Synchronously captures #ap_* launch parameters before Gemini's Angular router
// redirects /app -> /u/0/app and strips URL hash fragments.

(function () {
  "use strict";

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

    const rawPort = pick("ap_port");
    const parsedPort = rawPort ? Number(rawPort) : null;
    const port =
      Number.isInteger(parsedPort) && parsedPort > 0 && parsedPort <= 65535
        ? parsedPort
        : null;

    const taskId = pick("ap_task");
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

  try {
    const rawHash = window.location.hash || "";
    const rawSearch = window.location.search || "";
    const rawHref = window.location.href || "";
    const parsed = parseApParams(rawHash, rawSearch);

    const bootstrap = {
      hash: rawHash,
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
      window.__AP_INITIAL_BOOTSTRAP__ = bootstrap;
      try {
        const serializedHash = rawHash && /ap_(?:task|mode|surface|port|model)=/i.test(rawHash)
          ? rawHash
          : (() => {
              const out = new URLSearchParams();
              if (parsed.taskId) out.set("ap_task", parsed.taskId);
              if (parsed.mode) out.set("ap_mode", parsed.mode);
              if (parsed.surface) out.set("ap_surface", parsed.surface);
              if (parsed.port) out.set("ap_port", String(parsed.port));
              if (parsed.model) out.set("ap_model", parsed.model);
              return "#" + out.toString();
            })();
        window.sessionStorage.setItem("__ap_launch_hash", serializedHash);
        window.sessionStorage.setItem("__ap_launch_ts", String(Date.now()));
        window.sessionStorage.setItem("__ap_launch_bootstrap", JSON.stringify(bootstrap));
      } catch (_) {}
    } else {
      // Preserve any previously captured same-origin redirect launch hash if recent (< 5 min)
      let restored = null;
      try {
        const savedTs = Number(window.sessionStorage.getItem("__ap_launch_ts") || "0");
        const savedHash = window.sessionStorage.getItem("__ap_launch_hash") || "";
        if (savedHash && (!savedTs || Date.now() - savedTs < 300000)) {
          const fromSaved = parseApParams(savedHash, "");
          if (fromSaved.hasParams) {
            restored = {
              hash: savedHash,
              search: rawSearch,
              href: rawHref,
              taskId: fromSaved.taskId,
              mode: fromSaved.mode,
              surface: fromSaved.surface,
              port: fromSaved.port,
              model: fromSaved.model,
              capturedAt: savedTs || Date.now(),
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
