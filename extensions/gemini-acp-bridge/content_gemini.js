// AI-Personas Gemini Browser ACP Bridge — Content Script
// Runs inside https://gemini.google.com/* and https://notebooklm.google.com/*
// Launches Chat / Task / Agent / Notebook modes, streams real-time thinking & tokens
// as ACP session updates to Persona Studio, and executes bidirectional <acp_call> MCP tools.

(function () {
  if (window.__AP_GEMINI_ACP_BRIDGE_LOADED__) return;
  window.__AP_GEMINI_ACP_BRIDGE_LOADED__ = true;

  const MAX_ACP_TURNS = 8;
  const STREAM_INTERVAL_MS = 250;
  const TURN_SETTLE_MS = 2400;
  const TURN_TIMEOUT_MS = 180000;

  const runtimeState = {
    taskId: null,
    mode: "task",
    surface: "gemini_web_tasks",
    port: null,
    phase: "standby",
    modelId: null,
    modelName: null,
    streamBytes: 0,
    toolCallsCount: 0,
    runningTask: false,
    logs: [],
  };

  function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  function parseHashParams() {
    const hash = (window.location.hash || "").replace(/^#/, "");
    const params = new URLSearchParams(hash);
    return {
      taskId: params.get("ap_task") || null,
      mode: (params.get("ap_mode") || "").toLowerCase() || null,
      surface: params.get("ap_surface") || null,
      port: params.get("ap_port") ? Number(params.get("ap_port")) : null,
      model: params.get("ap_model") || null,
    };
  }

  function sendBg(msg) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(msg, (resp) => {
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
    if (runtimeState.logs.length > 40) runtimeState.logs.shift();
    updateHud();
  }

  function updateHud() {
    ensureHud();
    if (!hudTextEl || !hudDotEl) return;
    const phaseColor =
      runtimeState.phase === "completed"
        ? "#4ade80"
        : runtimeState.phase === "error"
        ? "#f87171"
        : runtimeState.runningTask
        ? "#2dd4bf"
        : "#fbbf24";
    hudDotEl.style.background = phaseColor;
    const tid = runtimeState.taskId ? ` · ${runtimeState.taskId}` : "";
    const mod = runtimeState.modelName ? ` · ${runtimeState.modelName}` : "";
    const stats =
      runtimeState.streamBytes > 0
        ? ` · ${runtimeState.streamBytes}B / ${runtimeState.toolCallsCount} MCP`
        : "";
    hudTextEl.textContent = `AI-Personas ACP (${runtimeState.mode})${tid} · ${runtimeState.phase}${mod}${stats}`;
    if (hudLogEl) {
      hudLogEl.textContent = runtimeState.logs.join("\n") || "Standby — awaiting Persona Studio task.";
    }
  }

  // ── Gemini DOM Model Detection ──
  function detectGeminiModel() {
    const candidates = [
      'button[aria-label*="model" i]',
      '[data-test-id*="model-selector"]',
      '[data-test-id*="bard-mode"]',
      "bard-mode-switcher button",
      'button[aria-haspopup="menu"]',
      "header button",
    ];
    for (const sel of candidates) {
      const els = document.querySelectorAll(sel);
      for (const el of els) {
        const txt = (el.innerText || el.getAttribute("aria-label") || "").trim();
        if (!txt || txt.length > 64) continue;
        if (
          /\b(gemini|pro|thinking|flash|ultra|3\.1|3\.0|2\.5|fast|agent)\b/i.test(txt) &&
          !/^(new chat|settings|help|activity|gem)/i.test(txt)
        ) {
          const clean = txt.replace(/\s+/g, " ").trim();
          const label = /gemini/i.test(clean) ? clean : `Gemini Ultra · ${clean}`;
          return {
            modelId: clean.toLowerCase().replace(/[^a-z0-9._-]+/g, "-"),
            modelName: label,
          };
        }
      }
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
      modelName: `Gemini Ultra · ${modeLabel}`,
    };
  }

  // ── Resilient Semantic Element Helpers ──
  function isVisible(el) {
    if (!el) return false;
    const rect = el.getBoundingClientRect();
    const style = window.getComputedStyle(el);
    return (
      rect.width > 4 &&
      rect.height > 4 &&
      style.visibility !== "hidden" &&
      style.display !== "none" &&
      Number(style.opacity || "1") > 0
    );
  }

  function findClickableByText(exactOrPrefix, options = {}) {
    const needle = exactOrPrefix.toLowerCase().trim();
    const allowIncludes = Boolean(options.includes);
    const selectors = 'button, a, [role="button"], [role="menuitem"], [role="tab"], mat-chip, [role="option"]';
    const els = Array.from(document.querySelectorAll(selectors));
    for (const el of els) {
      if (!isVisible(el)) continue;
      const text = (el.innerText || el.textContent || "").replace(/\s+/g, " ").trim().toLowerCase();
      const aria = (el.getAttribute("aria-label") || "").replace(/\s+/g, " ").trim().toLowerCase();
      if (text === needle || aria === needle) return el;
      if (allowIncludes && (text.includes(needle) || aria.includes(needle))) return el;
    }
    return null;
  }

  function findComposer() {
    const selectors = [
      'div.ql-editor[contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      'div[role="textbox"][contenteditable="true"]',
      '[contenteditable="true"][aria-label*="Ask" i]',
      '[contenteditable="true"][aria-label*="prompt" i]',
      '[contenteditable="true"][aria-label*="message" i]',
      'textarea[placeholder*="Ask" i]',
      'textarea[placeholder*="Start typing" i]',
      'div[contenteditable="true"]',
      "textarea",
    ];
    for (const sel of selectors) {
      const els = Array.from(document.querySelectorAll(sel));
      for (const el of els) {
        if (isVisible(el) && !el.closest("#ap-gemini-acp-hud")) {
          return el;
        }
      }
    }
    return null;
  }

  async function waitForComposer(timeoutMs = 20000) {
    const start = Date.now();
    while (Date.now() - start < timeoutMs) {
      const comp = findComposer();
      if (comp) return comp;
      await sleep(300);
    }
    return null;
  }

  async function selectGeminiSurfaceMode(mode) {
    const m = (mode || "task").toLowerCase();
    hudLog(`Selecting Gemini Browser surface: ${m}`);
    await sleep(900);

    if (m === "agent") {
      const agentNav =
        findClickableByText("Agent", { includes: false }) ||
        findClickableByText("Agent NEW", { includes: true }) ||
        findClickableByText("Agent", { includes: true });
      if (agentNav) {
        agentNav.click();
        hudLog("Clicked sidebar: Agent");
        await sleep(1200);
      }
      const getStarted = findClickableByText("Let's get started", { includes: true });
      if (getStarted) {
        getStarted.click();
        await sleep(900);
      }
      await waitForComposer(12000);
      return;
    }

    if (m === "notebook" || m === "notebooklm") {
      const newNb =
        findClickableByText("+ New notebook", { includes: true }) ||
        findClickableByText("New notebook", { includes: true }) ||
        findClickableByText("Create new", { includes: true });
      if (newNb) {
        newNb.click();
        hudLog("Clicked sidebar: + New notebook");
        await sleep(1500);
      } else {
        const nbSection = findClickableByText("Notebooks", { includes: true });
        if (nbSection) {
          nbSection.click();
          await sleep(1000);
        }
      }
      await waitForComposer(12000);
      return;
    }

    // For Chat / Task modes: click New chat if not on a blank landing composer, then click Chat or Task pill.
    if (window.location.pathname.includes("/app/")) {
      const newChatBtn = findClickableByText("New chat", { includes: true });
      if (newChatBtn) {
        newChatBtn.click();
        await sleep(1000);
      }
    }
    await waitForComposer(12000);

    if (m === "task") {
      const taskBtn = findClickableByText("Task", { includes: false });
      if (taskBtn) {
        taskBtn.click();
        hudLog("Selected composer mode: Task");
        await sleep(500);
      }
    } else if (m === "chat" || m === "planning") {
      const chatBtn = findClickableByText("Chat", { includes: false });
      if (chatBtn) {
        chatBtn.click();
        hudLog("Selected composer mode: Chat");
        await sleep(500);
      }
    }
  }

  function findSendButton() {
    const selectors = [
      'button[aria-label*="Send" i]',
      'button[aria-label*="Submit" i]',
      'button[data-test-id*="send" i]',
      "button.send-button",
      'button[mattooltip*="Send" i]',
    ];
    for (const sel of selectors) {
      const els = Array.from(document.querySelectorAll(sel));
      for (const el of els) {
        if (isVisible(el) && !el.disabled && el.getAttribute("aria-disabled") !== "true") {
          return el;
        }
      }
    }
    return null;
  }

  function isGeminiGenerating() {
    const stopSelectors = [
      'button[aria-label*="Stop" i]',
      'button[data-test-id*="stop" i]',
      '[aria-label*="Stop generating" i]',
      '[aria-label*="Stop response" i]',
    ];
    for (const sel of stopSelectors) {
      const els = Array.from(document.querySelectorAll(sel));
      if (els.some(isVisible)) return true;
    }
    return false;
  }

  async function submitPromptToGemini(text) {
    const comp = await waitForComposer(15000);
    if (!comp) {
      throw new Error("Could not find Gemini composer input on page");
    }
    comp.focus();
    await sleep(120);

    if (comp.tagName === "TEXTAREA" || comp.tagName === "INPUT") {
      const setter = Object.getOwnPropertyDescriptor(
        window.HTMLTextAreaElement.prototype,
        "value"
      )?.set;
      if (setter) setter.call(comp, text);
      else comp.value = text;
      comp.dispatchEvent(new Event("input", { bubbles: true }));
      comp.dispatchEvent(new Event("change", { bubbles: true }));
    } else {
      // Contenteditable rich-textarea / Quill editor
      try {
        const sel = window.getSelection();
        const range = document.createRange();
        range.selectNodeContents(comp);
        sel.removeAllRanges();
        sel.addRange(range);
        document.execCommand("delete", false, null);
        const inserted = document.execCommand("insertText", false, text);
        if (!inserted || !(comp.innerText || "").trim()) {
          comp.textContent = text;
        }
      } catch (_) {
        comp.textContent = text;
      }
      comp.dispatchEvent(
        new InputEvent("input", {
          bubbles: true,
          cancelable: true,
          inputType: "insertText",
          data: text,
        })
      );
    }

    await sleep(350);
    const sendBtn = findSendButton();
    if (sendBtn) {
      sendBtn.click();
    } else {
      comp.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          which: 13,
          bubbles: true,
        })
      );
    }
  }

  // ── Response & Thought Extraction ──
  function getResponseNodes() {
    const selectors = [
      "model-response",
      '[data-test-id*="model-response"]',
      "response-container",
      ".model-response-text",
      "message-content",
      ".chat-message-assistant",
    ];
    for (const sel of selectors) {
      const found = Array.from(document.querySelectorAll(sel)).filter(
        (el) => isVisible(el) && !el.closest("#ap-gemini-acp-hud")
      );
      if (found.length > 0) return found;
    }
    return [];
  }

  function extractNodeThoughtAndText(node) {
    if (!node) return { thought: "", text: "" };
    const thoughtParts = [];
    const thoughtEls = node.querySelectorAll(
      'model-thoughts, [class*="thought"], [data-test-id*="thought"], [aria-label*="thinking" i]'
    );
    thoughtEls.forEach((el) => {
      const t = (el.innerText || "").trim();
      if (t) thoughtParts.push(t);
    });
    const thought = thoughtParts.join("\n").trim();

    // Clone or read main markdown content excluding thought container text
    const mdEls = node.querySelectorAll(".markdown, message-content, .response-content");
    let text = "";
    if (mdEls.length > 0) {
      text = Array.from(mdEls)
        .filter((el) => !el.closest("model-thoughts"))
        .map((el) => (el.innerText || "").trim())
        .filter(Boolean)
        .join("\n\n");
    } else {
      text = (node.innerText || "").trim();
    }
    if (thought && text.startsWith(thought)) {
      text = text.slice(thought.length).trim();
    }
    return { thought, text };
  }

  // ── Parse Structured <acp_call>...</acp_call> Blocks ──
  function parseAcpCalls(text) {
    const calls = [];
    if (!text) return calls;
    const normalized = text
      .replace(/&lt;acp_call&gt;/gi, "<acp_call>")
      .replace(/&lt;\/acp_call&gt;/gi, "</acp_call>");
    const regex = /<acp_call>\s*([\s\S]*?)\s*<\/acp_call>/gi;
    let match;
    while ((match = regex.exec(normalized)) !== null) {
      let raw = match[1].trim();
      raw = raw.replace(/^```(?:json)?\s*/i, "").replace(/\s*```$/i, "").trim();
      try {
        const obj = JSON.parse(raw);
        if (obj && typeof obj.tool === "string") {
          calls.push({
            tool: obj.tool.trim(),
            arguments: obj.arguments && typeof obj.arguments === "object" ? obj.arguments : {},
            raw,
          });
        }
      } catch (_) {}
    }
    return calls;
  }

  async function streamTurnUntilSettled(taskId, baselineCount) {
    const startMs = Date.now();
    let lastText = "";
    let lastThought = "";
    let lastChangedAt = Date.now();
    let sawResponse = false;
    let sawGenerating = false;

    while (Date.now() - startMs < TURN_TIMEOUT_MS) {
      await sleep(STREAM_INTERVAL_MS);
      const generating = isGeminiGenerating();
      if (generating) sawGenerating = true;

      const nodes = getResponseNodes();
      const targetNode =
        nodes.length > baselineCount
          ? nodes[nodes.length - 1]
          : sawGenerating && nodes.length > 0
          ? nodes[nodes.length - 1]
          : null;

      const modelInfo = detectGeminiModel();
      runtimeState.modelId = modelInfo.modelId;
      runtimeState.modelName = modelInfo.modelName;

      if (targetNode) {
        const { thought, text } = extractNodeThoughtAndText(targetNode);
        if (thought.length > lastThought.length) {
          const delta = thought.slice(lastThought.length);
          lastThought = thought;
          lastChangedAt = Date.now();
          sawResponse = true;
          runtimeState.streamBytes += delta.length;
          runtimeState.phase = "thinking";
          updateHud();
          sendBg({
            type: "AP_STREAM_CHUNK",
            taskId,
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
        }
        if (text.length > lastText.length) {
          const delta = text.slice(lastText.length);
          lastText = text;
          lastChangedAt = Date.now();
          sawResponse = true;
          runtimeState.streamBytes += delta.length;
          runtimeState.phase = "streaming";
          updateHud();
          sendBg({
            type: "AP_STREAM_CHUNK",
            taskId,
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
        }
      }

      if (sawResponse && !generating && Date.now() - lastChangedAt >= TURN_SETTLE_MS) {
        break;
      }
      // If we have a complete <acp_call>...</acp_call> and generation stopped, settle faster
      if (
        sawResponse &&
        !generating &&
        lastText.includes("</acp_call>") &&
        Date.now() - lastChangedAt >= 900
      ) {
        break;
      }
    }

    return { text: lastText, thought: lastThought };
  }

  async function executeAcpCallAndFormat(taskId, call) {
    runtimeState.toolCallsCount += 1;
    runtimeState.phase = `MCP:${call.tool}`;
    hudLog(`ACP → MCP: ${call.tool}`);
    updateHud();

    const resp = await sendBg({
      type: "AP_ACP_TOOL",
      taskId,
      tool: call.tool,
      arguments: call.arguments,
    });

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
        await sleep(2500);
        const pollResp = await sendBg({
          type: "AP_POLL_CONSULTATION",
          taskId,
          consultationId: cid,
        });
        if (pollResp && (pollResp.status === "completed" || pollResp.status === "expired")) {
          hudLog(`Persona answered consultation ${cid}`);
          return {
            completedTask: false,
            resultBlock: `<acp_result tool="${call.tool}">${JSON.stringify(pollResp)}</acp_result>`,
          };
        }
      }
    }

    const completedTask = call.tool === "personas_complete_task" && Boolean(resp && resp.ok);
    const body = resp && resp.ok ? resp.result : { error: (resp && resp.error) || "tool call failed" };
    hudLog(`MCP ← ${call.tool}: ${resp && resp.ok ? "OK" : "ERR"}`);
    return {
      completedTask,
      resultBlock: `<acp_result tool="${call.tool}">${JSON.stringify(body)}</acp_result>`,
    };
  }

  async function runAcpTaskSession(taskId, mode, surface, port) {
    if (runtimeState.runningTask) return;
    runtimeState.runningTask = true;
    runtimeState.taskId = taskId;
    runtimeState.mode = mode || "task";
    runtimeState.surface = surface || "gemini_web_tasks";
    runtimeState.port = port || runtimeState.port;
    runtimeState.phase = "launching";
    updateHud();

    try {
      await selectGeminiSurfaceMode(runtimeState.mode);
      const modelInfo = detectGeminiModel();
      runtimeState.modelId = modelInfo.modelId;
      runtimeState.modelName = modelInfo.modelName;

      hudLog(`Claiming task ${taskId} (${modelInfo.modelName})…`);
      const claim = await sendBg({
        type: "AP_CLAIM_TASK",
        taskId,
        mode: runtimeState.mode,
        modelId: modelInfo.modelId,
        modelName: modelInfo.modelName,
        port: runtimeState.port,
      });
      if (!claim || !claim.ok) {
        throw new Error((claim && claim.error) || "failed to claim delegated task");
      }

      let nextPrompt = claim.acp_bootstrap_prompt;
      let taskCompleted = false;
      let finalTurnText = "";

      for (let turn = 1; turn <= MAX_ACP_TURNS; turn++) {
        const baselineCount = getResponseNodes().length;
        runtimeState.phase = `turn ${turn}`;
        hudLog(`Submitting ACP turn ${turn} to Gemini (${runtimeState.mode})…`);
        updateHud();

        await submitPromptToGemini(nextPrompt);
        const turnOut = await streamTurnUntilSettled(taskId, baselineCount);
        finalTurnText = turnOut.text || finalTurnText;

        const calls = parseAcpCalls(turnOut.text);
        if (calls.length === 0) {
          hudLog(`Turn ${turn} settled with grounded text (${finalTurnText.length} chars)`);
          break;
        }

        const resultBlocks = [];
        for (const call of calls) {
          const execRes = await executeAcpCallAndFormat(taskId, call);
          resultBlocks.push(execRes.resultBlock);
          if (execRes.completedTask) {
            taskCompleted = true;
            break;
          }
        }
        if (taskCompleted) break;

        nextPrompt =
          resultBlocks.join("\n\n") +
          "\n\nContinue executing your delegated task using the ACP tool result above. Emit another `<acp_call>` if needed, or finish by calling `<acp_call>{\"tool\":\"personas_complete_task\",\"arguments\":{\"task_id\":\"" +
          taskId +
          "\",\"summary\":\"<grounded summary>\",\"artifacts\":[]}}</acp_call>`.";
      }

      if (!taskCompleted && finalTurnText.trim()) {
        hudLog("Auto-completing delegated task with Gemini final response…");
        const cleanSummary = finalTurnText
          .replace(/<acp_call>[\s\S]*?<\/acp_call>/gi, "")
          .trim()
          .slice(0, 32000);
        await sendBg({
          type: "AP_COMPLETE_TASK",
          taskId,
          summary: cleanSummary || finalTurnText.trim(),
          artifacts: [],
        });
      }

      runtimeState.phase = "completed";
      hudLog(`Task ${taskId} completed via Browser ACP!`);
      updateHud();
    } catch (err) {
      runtimeState.phase = "error";
      hudLog(`Error: ${String(err)}`);
      updateHud();
    } finally {
      runtimeState.runningTask = false;
    }
  }

  async function init() {
    const hashInfo = parseHashParams();
    if (hashInfo.port) runtimeState.port = hashInfo.port;
    if (hashInfo.mode) runtimeState.mode = hashInfo.mode;
    if (hashInfo.surface) runtimeState.surface = hashInfo.surface;

    ensureHud();
    const modelInfo = detectGeminiModel();
    runtimeState.modelId = modelInfo.modelId;
    runtimeState.modelName = modelInfo.modelName;

    const reg = await sendBg({
      type: "AP_REGISTER_TAB",
      taskId: hashInfo.taskId,
      mode: runtimeState.mode,
      modelName: modelInfo.modelName,
      port: runtimeState.port,
      phase: hashInfo.taskId ? "starting" : "standby",
    });

    if (reg && reg.gatewayConnected) {
      hudLog(`Connected to Persona Studio gateway (127.0.0.1:${reg.gatewayPort})`);
    } else {
      hudLog("Waiting for Persona Studio MCP gateway…");
    }

    if (hashInfo.taskId) {
      runAcpTaskSession(
        hashInfo.taskId,
        hashInfo.mode || "task",
        hashInfo.surface || "gemini_web_tasks",
        hashInfo.port
      );
    } else if (hashInfo.mode) {
      // Manual mode launch from Studio button (Chat / Task / Agent / Notebook)
      await selectGeminiSurfaceMode(hashInfo.mode);
      runtimeState.phase = "ready";
      hudLog(`Gemini ${hashInfo.mode} mode ready for ACP`);
      updateHud();
    } else {
      runtimeState.phase = reg && reg.gatewayConnected ? "connected" : "standby";
      updateHud();
    }
  }

  window.addEventListener("hashchange", () => {
    const h = parseHashParams();
    if (h.taskId && h.taskId !== runtimeState.taskId && !runtimeState.runningTask) {
      runAcpTaskSession(h.taskId, h.mode || "task", h.surface || "gemini_web_tasks", h.port);
    }
  });

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => setTimeout(init, 500));
  } else {
    setTimeout(init, 500);
  }
})();
