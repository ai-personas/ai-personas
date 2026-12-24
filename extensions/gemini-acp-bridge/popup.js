async function refreshPopup() {
  chrome.runtime.sendMessage({ type: "AP_GET_STATUS" }, (resp) => {
    const dot = document.getElementById("dot");
    const statusText = document.getElementById("statusText");
    const portInput = document.getElementById("portInput");
    const sessionsList = document.getElementById("sessionsList");

    if (chrome.runtime.lastError || !resp || !resp.ok) {
      dot.classList.remove("live");
      statusText.textContent = "Bridge background error";
      return;
    }

    portInput.value = String(resp.configuredPort || resp.gatewayPort || 18090);
    const gateways = Array.isArray(resp.connectedGateways) ? resp.connectedGateways : [];

    if (resp.gatewayConnected) {
      dot.classList.add("live");
      const portsSummary =
        gateways.length > 1
          ? gateways.map((g) => g.port).join(", ")
          : String(resp.gatewayPort || 18090);
      const model = resp.detectedModel ? ` · ${resp.detectedModel}` : "";
      statusText.textContent = `Connected on 127.0.0.1:${portsSummary} · ${resp.activeGeminiTabs} Gemini/Notebook tab(s)${model}`;
    } else {
      dot.classList.remove("live");
      statusText.textContent = `Studio gateway offline (pool 18090–18099, port ${resp.gatewayPort || 18090})`;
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

document.getElementById("savePortBtn").addEventListener("click", () => {
  const port = Number(document.getElementById("portInput").value);
  chrome.runtime.sendMessage({ type: "AP_SET_PORT", port }, () => refreshPopup());
});

for (const [id, mode] of [
  ["btnTask", "task"],
  ["btnChat", "chat"],
  ["btnAgent", "agent"],
  ["btnNotebook", "notebook"],
]) {
  document.getElementById(id).addEventListener("click", () => {
    chrome.runtime.sendMessage({ type: "AP_LAUNCH_SURFACE", mode });
  });
}

refreshPopup();
