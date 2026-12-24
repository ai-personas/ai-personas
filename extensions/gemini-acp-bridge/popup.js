async function refreshPopup() {
  chrome.runtime.sendMessage({ type: "AP_GET_STATUS" }, (resp) => {
    const dot = document.getElementById("dot");
    const statusText = document.getElementById("statusText");
    const portInput = document.getElementById("portInput");
    const sessionsList = document.getElementById("sessionsList");

    if (!resp || !resp.ok) {
      dot.classList.remove("live");
      statusText.textContent = "Bridge background error";
      return;
    }
    portInput.value = String(resp.gatewayPort || 18090);
    if (resp.gatewayConnected) {
      dot.classList.add("live");
      const model = resp.detectedModel ? ` · ${resp.detectedModel}` : "";
      statusText.textContent = `Connected to 127.0.0.1:${resp.gatewayPort} · ${resp.activeGeminiTabs} Gemini tab(s)${model}`;
    } else {
      dot.classList.remove("live");
      statusText.textContent = `Studio gateway offline on 127.0.0.1:${resp.gatewayPort}`;
    }
    const sessions = resp.sessions || [];
    if (!sessions.length) {
      sessionsList.textContent = "No active delegated Gemini tabs.";
    } else {
      sessionsList.innerHTML = sessions
        .map(
          (s) =>
            `<div><code>${s.taskId || "standby"}</code> · ${s.mode || "chat"} · ${s.phase || "ready"}${
              s.modelName ? ` · ${s.modelName}` : ""
            }</div>`
        )
        .join("");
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
