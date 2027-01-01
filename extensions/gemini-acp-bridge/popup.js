function formatPlanTierLabel(rawPlan) {
  if (rawPlan == null) return "Standard";
  const s = String(rawPlan)
    .trim()
    .toLowerCase()
    .replace(/[_-]+/g, " ")
    .replace(/\s+/g, " ");
  if (!s) return "Standard";
  if (/\bultra\b/.test(s)) return "Ultra";
  if (/\bpro\b/.test(s)) return "Pro";
  if (/\badvanced\b/.test(s) || /\bai\s+premium\b/.test(s)) return "Advanced";
  if (/\b(?:standard|free|basic)\b/.test(s)) return "Standard";
  return "Standard";
}

function formatRemainingHoursMinutes(remainingMs) {
  const totalMinutes = Math.max(1, Math.ceil(remainingMs / 60000));
  const hours = Math.floor(totalMinutes / 60);
  const minutes = totalMinutes % 60;
  if (hours > 0) {
    return `${hours}h ${minutes}m`;
  }
  return `${minutes}m`;
}

function ensureSafetyStatusContainer(statusText) {
  let container = document.getElementById("safetyStatus");
  if (!container && statusText && statusText.parentNode) {
    container = document.createElement("div");
    container.id = "safetyStatus";
    container.className = "muted";
    container.style.marginTop = "6px";
    statusText.insertAdjacentElement("afterend", container);
  }
  return container;
}

function refreshPopup() {
  chrome.runtime.sendMessage({ type: "AP_GET_STATUS" }, (resp) => {
    const dot = document.getElementById("dot");
    const statusText = document.getElementById("statusText");
    const portInput = document.getElementById("portInput");
    const sessionsList = document.getElementById("sessionsList");
    const safetyEl = ensureSafetyStatusContainer(statusText);

    if (chrome.runtime.lastError || !resp || !resp.ok) {
      dot.classList.remove("live");
      dot.style.background = "";
      statusText.textContent = "Bridge background error";
      if (safetyEl) safetyEl.textContent = "";
      return;
    }

    portInput.value = String(resp.configuredPort || resp.gatewayPort || 18090);
    const gateways = Array.isArray(resp.connectedGateways) ? resp.connectedGateways : [];

    const now = Date.now();
    const cbUntilMs = Number(resp.circuitBreakerUntilMs) || 0;
    const cbActive = cbUntilMs > now;
    const cbIsSignInPause =
      cbActive &&
      (Boolean(resp.circuitBreakerAutoRecoverable) ||
        resp.circuitBreakerSeverity === "signin");

    if (cbActive) {
      dot.classList.remove("live");
      dot.style.background = cbIsSignInPause ? "#fbbf24" : "#ef4444";
    } else if (resp.gatewayConnected) {
      dot.style.background = "";
      dot.classList.add("live");
    } else {
      dot.style.background = "";
      dot.classList.remove("live");
    }

    if (resp.gatewayConnected) {
      const portsSummary =
        gateways.length > 1
          ? gateways.map((g) => g.port).join(", ")
          : String(resp.gatewayPort || 18090);
      const model = resp.detectedModel ? ` · ${resp.detectedModel}` : "";
      statusText.textContent = `Connected on 127.0.0.1:${portsSummary} · ${resp.activeGeminiTabs} Gemini/Notebook tab(s)${model}`;
    } else {
      statusText.textContent = `Studio gateway offline (pool 18090–18099, port ${resp.gatewayPort || 18090})`;
    }

    if (safetyEl) {
      safetyEl.textContent = "";
      const budget = resp.budget || {};
      const hourCount = Number(budget.hourCount || 0);
      const maxHr = Number(budget.maxTasksPerHour || 6);
      const dayCount = Number(budget.dayCount || 0);
      const maxDay = Number(budget.maxTasksPerDay || 20);
      const cooldownMs = Math.max(0, Number(budget.cooldownRemainingMs || 0));

      const rawPlan = resp.detectedPlan || budget.planTier || null;
      const tierLabel = formatPlanTierLabel(rawPlan);
      const rawPreset = typeof budget.preset === "string" ? budget.preset.trim() : "";
      const presetSuffix =
        rawPreset && rawPreset.toLowerCase() !== tierLabel.toLowerCase()
          ? ` (${rawPreset})`
          : "";
      const minSpacingSecs =
        Number(budget.minSpacingSecs) > 0
          ? Math.round(Number(budget.minSpacingSecs))
          : Number(budget.minCooldownMs) > 0
          ? Math.round(Number(budget.minCooldownMs) / 1000)
          : 60;
      const breakerSuffix = cbActive ? "" : " · Breaker: OK";

      const planLine = document.createElement("div");
      planLine.textContent = `Plan: ${tierLabel}${presetSuffix} · Spacing: ${minSpacingSecs}s${breakerSuffix}`;
      safetyEl.appendChild(planLine);

      const budgetLine = document.createElement("div");
      budgetLine.style.marginTop = "2px";
      const cooldownSuffix =
        cooldownMs > 0 ? ` · Cooldown ${Math.ceil(cooldownMs / 1000)}s` : "";
      budgetLine.textContent = `Budget: ${hourCount}/${maxHr} hr · ${dayCount}/${maxDay} day${cooldownSuffix}`;
      safetyEl.appendChild(budgetLine);

      if (cbActive) {
        const cbLine = document.createElement("div");
        cbLine.style.color = cbIsSignInPause ? "#fbbf24" : "#f87171";
        cbLine.style.marginTop = "4px";
        if (cbIsSignInPause) {
          cbLine.textContent =
            "Awaiting Google sign-in in Chrome — resumes automatically once Gemini loads";
        } else {
          const remaining = formatRemainingHoursMinutes(cbUntilMs - now);
          const sev = resp.circuitBreakerSeverity ? ` (${resp.circuitBreakerSeverity})` : "";
          const reason = resp.circuitBreakerReason ? ` — ${resp.circuitBreakerReason}` : "";
          cbLine.textContent = `Circuit breaker${sev}: ${remaining} remaining${reason}`;
        }
        safetyEl.appendChild(cbLine);
      }

      if (resp.extensionOutdated) {
        const versionLine = document.createElement("div");
        versionLine.style.color = "#fbbf24";
        versionLine.style.marginTop = "4px";
        versionLine.textContent = `Extension v${resp.extensionVersion || "?"} outdated (expected v${resp.expectedExtensionVersion || "?"}) — reload in chrome://extensions`;
        safetyEl.appendChild(versionLine);
      }
    }

    const sessions = Array.isArray(resp.sessions) ? resp.sessions : [];
    sessionsList.textContent = "";
    if (!sessions.length) {
      sessionsList.textContent = "No active delegated Gemini tabs.";
    } else {
      for (const s of sessions) {
        const row = document.createElement("div");
        const code = document.createElement("code");
        code.textContent = s.taskId || "standby";
        row.appendChild(code);
        const portTag = s.port ? ` :${s.port}` : "";
        const modelTag = s.modelName ? ` · ${s.modelName}` : "";
        row.appendChild(
          document.createTextNode(
            `${portTag} · ${s.mode || "chat"} · ${s.phase || "ready"}${modelTag}`
          )
        );
        sessionsList.appendChild(row);
      }
    }
  });
}

const savePortBtn = document.getElementById("savePortBtn");
savePortBtn.addEventListener("click", () => {
  const statusText = document.getElementById("statusText");
  const rawVal = String(document.getElementById("portInput").value || "").trim();
  const port = Number(rawVal);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    if (statusText) {
      statusText.textContent = "Invalid gateway port (must be 1–65535)";
    }
    return;
  }
  savePortBtn.disabled = true;
  chrome.runtime.sendMessage({ type: "AP_SET_PORT", port }, (resp) => {
    savePortBtn.disabled = false;
    if (chrome.runtime.lastError) {
      if (statusText) {
        statusText.textContent = `Port save error: ${chrome.runtime.lastError.message}`;
      }
      return;
    }
    if (!resp || resp.error) {
      if (statusText) {
        statusText.textContent = `Port error: ${(resp && resp.error) || "failed to save port"}`;
      }
      return;
    }
    refreshPopup();
  });
});

for (const [id, mode] of [
  ["btnTask", "task"],
  ["btnChat", "chat"],
  ["btnAgent", "agent"],
  ["btnNotebook", "notebook"],
]) {
  document.getElementById(id).addEventListener("click", () => {
    chrome.runtime.sendMessage({ type: "AP_LAUNCH_SURFACE", mode }, (resp) => {
      const statusText = document.getElementById("statusText");
      if (chrome.runtime.lastError) {
        if (statusText) {
          statusText.textContent = `Launch error: ${chrome.runtime.lastError.message}`;
        }
        return;
      }
      if (resp && resp.ok === false && resp.error && statusText) {
        statusText.textContent = `Launch blocked: ${resp.error}`;
      }
    });
  });
}

refreshPopup();
