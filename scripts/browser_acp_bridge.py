#!/usr/bin/env python3
"""
AI-Personas Browser ACP Bridge (`ai-personas-browser-acp`)

A real Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server that drives
Google Gemini Browser surfaces (`task`, `chat`, `agent`, `notebook`) inside
Google Chrome via EITHER:
  1. Chrome DevTools Protocol (CDP) via Playwright (`--cdp-url` or
     `AI_PERSONAS_CHROME_CDP_URL`), OR
  2. The AI-Personas Chrome MV3 Extension Relay over loopback
     (`http://127.0.0.1:<port>/workcell/api/bridge/*`).

Agents inside the Gemini browser tab stream thinking & tokens in real time as
ACP `session/update` notifications (`agent_thought_chunk`, `agent_message_chunk`,
`tool_call`, `tool_call_update`) and execute bidirectional MCP tool calls
(`<acp_call>...</acp_call>` <-> `/mcp` JSON-RPC 2.0).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from typing import Any, Dict, List, Optional, Tuple


BRIDGE_HEADER = ("X-AI-Personas-Bridge", "gemini-acp-v1")
MAX_ACP_TURNS = 8
TURN_SETTLE_SECS = 2.4
TURN_TIMEOUT_SECS = 180.0

ACP_MODELS = [
    {
        "id": "gemini-web-task",
        "name": "Gemini Browser Task (Ultra ACP)",
        "description": "Google Gemini Web Task mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-chat",
        "name": "Gemini Browser Chat (Ultra ACP)",
        "description": "Google Gemini Web Chat mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-agent",
        "name": "Gemini Browser Agent (Ultra ACP)",
        "description": "Google Gemini Web Agent mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-notebook",
        "name": "Gemini Browser Notebook (Ultra ACP)",
        "description": "Google Gemini Web Notebook mode bridged via real-time ACP",
    },
]

_WRITE_LOCK = threading.Lock()


def send_rpc(msg: Dict[str, Any]) -> None:
    line = json.dumps(msg, ensure_ascii=False)
    with _WRITE_LOCK:
        sys.stdout.write(line + "\n")
        sys.stdout.flush()


def send_result(req_id: Any, result: Dict[str, Any]) -> None:
    send_rpc({"jsonrpc": "2.0", "id": req_id, "result": result})


def send_error(req_id: Any, code: int, message: str) -> None:
    send_rpc({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})


def emit_session_update(session_id: str, update: Dict[str, Any]) -> None:
    send_rpc(
        {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            },
        }
    )


def emit_text_chunk(session_id: str, text: str, is_thought: bool = False) -> None:
    if not text:
        return
    emit_session_update(
        session_id,
        {
            "sessionUpdate": "agent_thought_chunk" if is_thought else "agent_message_chunk",
            "content": {"type": "text", "text": text},
        },
    )


def emit_tool_update(
    session_id: str,
    call_id: str,
    tool_name: str,
    status: str,
    detail: str = "",
) -> None:
    emit_session_update(
        session_id,
        {
            "sessionUpdate": "tool_call" if status == "in_progress" else "tool_call_update",
            "toolCallId": call_id,
            "title": f"{tool_name} ({status})",
            "kind": "other",
            "status": status,
            "content": [{"type": "content", "content": {"type": "text", "text": detail}}]
            if detail
            else [],
        },
    )


def http_json(
    url: str,
    method: str = "GET",
    payload: Optional[Dict[str, Any]] = None,
    headers: Optional[Dict[str, str]] = None,
    timeout: float = 30.0,
) -> Dict[str, Any]:
    hdrs = {BRIDGE_HEADER[0]: BRIDGE_HEADER[1]}
    if headers:
        hdrs.update(headers)
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        try:
            err_json = json.loads(raw)
        except Exception:
            err_json = {"error": raw or f"HTTP {e.code}"}
        err_json.setdefault("ok", False)
        return err_json


def call_mcp_tool(
    mcp_url: str,
    lease_token: Optional[str],
    tool_name: str,
    arguments: Dict[str, Any],
) -> Tuple[bool, Any]:
    headers = {
        "Accept": "application/json",
        "MCP-Protocol-Version": "2025-11-25",
    }
    if lease_token:
        headers["Authorization"] = f"Bearer {lease_token}"
    rpc = {
        "jsonrpc": "2.0",
        "id": str(uuid.uuid4()),
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments,
        },
    }
    resp = http_json(mcp_url, method="POST", payload=rpc, headers=headers, timeout=30.0)
    if "error" in resp:
        return False, resp["error"]
    result = resp.get("result", {})
    if result.get("isError"):
        return False, result
    content = result.get("content", [])
    if content and isinstance(content, list) and isinstance(content[0], dict):
        txt = content[0].get("text", "")
        try:
            return True, json.loads(txt)
        except Exception:
            return True, {"text": txt}
    return True, result


def extract_task_id_from_prompt(prompt: str) -> Optional[str]:
    m = re.search(r"\b(wc_[0-9a-fA-F]{8,32})\b", prompt or "")
    return m.group(1) if m else None


def parse_acp_calls(text: str) -> List[Dict[str, Any]]:
    if not text:
        return []
    norm = (
        text.replace("&lt;acp_call&gt;", "<acp_call>")
        .replace("&lt;/acp_call&gt;", "</acp_call>")
    )
    out: List[Dict[str, Any]] = []
    for match in re.finditer(r"<acp_call>\s*([\s\S]*?)\s*</acp_call>", norm, re.IGNORECASE):
        raw = match.group(1).strip()
        raw = re.sub(r"^```(?:json)?\s*", "", raw, flags=re.IGNORECASE)
        raw = re.sub(r"\s*```$", "", raw).strip()
        try:
            obj = json.loads(raw)
            if isinstance(obj, dict) and isinstance(obj.get("tool"), str):
                out.append(
                    {
                        "tool": obj["tool"].strip(),
                        "arguments": obj.get("arguments")
                        if isinstance(obj.get("arguments"), dict)
                        else {},
                    }
                )
        except Exception:
            continue
    return out


def mode_from_model_id(model_id: str) -> str:
    low = (model_id or "").lower()
    if "notebook" in low:
        return "notebook"
    if "agent" in low:
        return "agent"
    if "chat" in low:
        return "chat"
    return "task"


def run_via_cdp(
    cdp_url: str,
    session_id: str,
    mode: str,
    prompt_text: str,
    mcp_url: Optional[str],
    lease_token: Optional[str],
    cancel_event: threading.Event,
) -> Tuple[str, str]:
    """Drive a live Gemini tab over Chrome DevTools Protocol (Playwright) with real-time ACP streaming."""
    from playwright.sync_api import sync_playwright

    task_id = extract_task_id_from_prompt(prompt_text) or f"browser_{session_id[:8]}"
    gateway_base = None
    if mcp_url:
        parsed = urllib.parse.urlparse(mcp_url)
        gateway_base = f"{parsed.scheme}://{parsed.netloc}"

    def post_stream(delta: str, is_thought: bool, preview: str, reasoning: str, total_bytes: int, model_name: str):
        emit_text_chunk(session_id, delta, is_thought=is_thought)
        if gateway_base and task_id.startswith("wc_"):
            try:
                http_json(
                    f"{gateway_base}/workcell/api/stream",
                    method="POST",
                    payload={
                        "task_id": task_id,
                        "lease_token": lease_token,
                        "session_update": "agent_thought_chunk" if is_thought else "agent_message_chunk",
                        "delta": delta,
                        "preview": preview[-1800:] if preview else None,
                        "reasoning": reasoning[-1800:] if reasoning else None,
                        "is_thought": is_thought,
                        "stream_bytes": total_bytes,
                        "model_id": f"gemini-web-{mode}",
                        "model_name": model_name,
                        "phase": "thinking" if is_thought else "streaming",
                    },
                    timeout=5.0,
                )
            except Exception:
                pass

    with sync_playwright() as pw:
        browser = pw.chromium.connect_over_cdp(cdp_url)
        context = browser.contexts[0] if browser.contexts else browser.new_context()
        page = context.new_page()
        page.goto("https://gemini.google.com/app", wait_until="domcontentloaded", timeout=30000)
        time.sleep(1.5)

        # Inject visible ACP HUD pill inside the Gemini tab
        page.evaluate(
            """([taskId, mode]) => {
                if (document.getElementById('ap-cdp-acp-hud')) return;
                const el = document.createElement('div');
                el.id = 'ap-cdp-acp-hud';
                Object.assign(el.style, {
                    position: 'fixed', right: '16px', bottom: '16px', zIndex: '2147483640',
                    background: 'rgba(15, 20, 29, 0.92)', color: '#e6edf3',
                    border: '1px solid rgba(45, 212, 191, 0.5)', borderRadius: '12px',
                    padding: '7px 12px', fontSize: '12px', fontFamily: 'system-ui, sans-serif',
                    boxShadow: '0 8px 24px rgba(0,0,0,0.35)'
                });
                el.textContent = `● AI-Personas ACP (${mode}) · ${taskId} · Connected`;
                document.body.appendChild(el);
            }""",
            [task_id, mode],
        )

        # Select requested surface mode (chat / task / agent / notebook)
        if mode == "agent":
            for label in ["Agent", "Let's get started"]:
                try:
                    loc = page.get_by_text(label, exact=False).first
                    if loc.is_visible(timeout=2500):
                        loc.click()
                        time.sleep(1.0)
                except Exception:
                    pass
        elif mode == "notebook":
            for label in ["+ New notebook", "New notebook"]:
                try:
                    loc = page.get_by_text(label, exact=False).first
                    if loc.is_visible(timeout=2500):
                        loc.click()
                        time.sleep(1.5)
                        break
                except Exception:
                    pass
        elif mode in ("task", "chat"):
            target_label = "Task" if mode == "task" else "Chat"
            try:
                loc = page.get_by_role("button", name=target_label, exact=True).first
                if loc.is_visible(timeout=3000):
                    loc.click()
                    time.sleep(0.5)
            except Exception:
                pass

        detected_model = page.evaluate(
            """(mode) => {
                const sels = ['button[aria-label*="model" i]', '[data-test-id*="model"]', 'bard-mode-switcher button'];
                for (const s of sels) {
                    for (const el of document.querySelectorAll(s)) {
                        const t = (el.innerText || el.getAttribute('aria-label') || '').trim();
                        if (t && t.length < 48 && /gemini|pro|thinking|flash|ultra|3\\./i.test(t)) return t;
                    }
                }
                return 'Gemini Ultra · ' + mode.charAt(0).toUpperCase() + mode.slice(1);
            }""",
            mode,
        )

        next_prompt = prompt_text
        total_bytes = 0
        final_text = ""

        for turn in range(1, MAX_ACP_TURNS + 1):
            if cancel_event.is_set():
                return "cancelled", final_text

            baseline = page.evaluate(
                """() => {
                    for (const s of ['model-response', '[data-test-id*="model-response"]', 'message-content']) {
                        const els = document.querySelectorAll(s);
                        if (els.length) return els.length;
                    }
                    return 0;
                }"""
            )

            composer = None
            for sel in [
                'div.ql-editor[contenteditable="true"]',
                'rich-textarea [contenteditable="true"]',
                'div[role="textbox"][contenteditable="true"]',
                'div[contenteditable="true"]',
                "textarea",
            ]:
                loc = page.locator(sel).first
                try:
                    if loc.is_visible(timeout=2000):
                        composer = loc
                        break
                except Exception:
                    continue
            if composer is None:
                raise RuntimeError("Gemini composer input not visible (verify signed-in Gemini tab)")

            composer.click()
            page.keyboard.insert_text(next_prompt)
            time.sleep(0.3)
            sent = False
            for send_sel in [
                'button[aria-label*="Send" i]',
                'button[aria-label*="Submit" i]',
                "button.send-button",
            ]:
                btn = page.locator(send_sel).first
                try:
                    if btn.is_visible(timeout=1000) and btn.is_enabled():
                        btn.click()
                        sent = True
                        break
                except Exception:
                    continue
            if not sent:
                page.keyboard.press("Enter")

            # Stream turn output in real time
            t0 = time.monotonic()
            last_text = ""
            last_thought = ""
            last_change = time.monotonic()
            saw_output = False
            while time.monotonic() - t0 < TURN_TIMEOUT_SECS:
                if cancel_event.is_set():
                    return "cancelled", final_text
                time.sleep(0.25)
                snap = page.evaluate(
                    """(baseline) => {
                        let nodes = [];
                        for (const s of ['model-response', '[data-test-id*="model-response"]', 'message-content']) {
                            const found = Array.from(document.querySelectorAll(s));
                            if (found.length) { nodes = found; break; }
                        }
                        const generating = Array.from(document.querySelectorAll('button[aria-label*="Stop" i]')).some(e => e.offsetParent !== null);
                        if (nodes.length <= baseline && !generating) return { generating, thought: '', text: '' };
                        const node = nodes[nodes.length - 1];
                        if (!node) return { generating, thought: '', text: '' };
                        const tEls = node.querySelectorAll('model-thoughts, [class*="thought"]');
                        const thought = Array.from(tEls).map(e => (e.innerText || '').trim()).filter(Boolean).join('\\n');
                        const mdEls = node.querySelectorAll('.markdown, message-content');
                        let text = mdEls.length
                            ? Array.from(mdEls).filter(e => !e.closest('model-thoughts')).map(e => (e.innerText || '').trim()).filter(Boolean).join('\\n\\n')
                            : (node.innerText || '').trim();
                        if (thought && text.startsWith(thought)) text = text.slice(thought.length).trim();
                        return { generating, thought, text };
                    }""",
                    baseline,
                )
                thought = snap.get("thought") or ""
                text = snap.get("text") or ""
                generating = bool(snap.get("generating"))
                if len(thought) > len(last_thought):
                    delta = thought[len(last_thought):]
                    last_thought = thought
                    total_bytes += len(delta.encode("utf-8"))
                    last_change = time.monotonic()
                    saw_output = True
                    post_stream(delta, True, last_text, last_thought, total_bytes, detected_model)
                if len(text) > len(last_text):
                    delta = text[len(last_text):]
                    last_text = text
                    total_bytes += len(delta.encode("utf-8"))
                    last_change = time.monotonic()
                    saw_output = True
                    post_stream(delta, False, last_text, last_thought, total_bytes, detected_model)
                if saw_output and not generating and (time.monotonic() - last_change >= TURN_SETTLE_SECS):
                    break
                if saw_output and not generating and "</acp_call>" in last_text and (time.monotonic() - last_change >= 0.9):
                    break

            final_text = last_text or final_text
            calls = parse_acp_calls(last_text)
            if not calls or not mcp_url:
                break

            result_blocks: List[str] = []
            task_done = False
            for idx, call in enumerate(calls):
                tool_name = call["tool"]
                tool_args = dict(call["arguments"])
                if task_id.startswith("wc_"):
                    tool_args.setdefault("task_id", task_id)
                call_id = f"acp_call_{turn}_{idx}"
                emit_tool_update(session_id, call_id, tool_name, "in_progress", json.dumps(tool_args))
                ok, res = call_mcp_tool(mcp_url, lease_token, tool_name, tool_args)
                if (
                    ok
                    and tool_name == "personas_consult_persona"
                    and isinstance(res, dict)
                    and res.get("status") == "pending"
                    and res.get("consultation_id")
                ):
                    cid = res["consultation_id"]
                    poll_start = time.monotonic()
                    while time.monotonic() - poll_start < 180.0 and not cancel_event.is_set():
                        time.sleep(2.5)
                        p_ok, p_res = call_mcp_tool(
                            mcp_url, lease_token, "personas_poll_consultation", {"consultation_id": cid}
                        )
                        if p_ok and isinstance(p_res, dict) and p_res.get("status") in ("completed", "expired"):
                            res = p_res
                            break
                emit_tool_update(
                    session_id,
                    call_id,
                    tool_name,
                    "completed" if ok else "failed",
                    json.dumps(res)[:600],
                )
                result_blocks.append(f'<acp_result tool="{tool_name}">{json.dumps(res)}</acp_result>')
                if ok and tool_name == "personas_complete_task":
                    task_done = True
                    break
            if task_done:
                break
            next_prompt = (
                "\n\n".join(result_blocks)
                + f'\n\nContinue and finish by calling `<acp_call>{{"tool":"personas_complete_task","arguments":{{"task_id":"{task_id}","summary":"<grounded result>","artifacts":[]}}}}</acp_call>`.'
            )

        browser.close()
        return "end_turn", final_text


def run_via_extension_relay(
    relay_base: str,
    session_id: str,
    prompt_text: str,
    cancel_event: threading.Event,
) -> Tuple[str, str]:
    """Stream real-time ACP updates produced by the Chrome MV3 Extension via the loopback gateway event ring."""
    task_id = extract_task_id_from_prompt(prompt_text)
    if not task_id:
        raise RuntimeError(
            "Relay mode requires a delegated task_id (wc_*) in the prompt; pass --cdp-url for direct browser control."
        )
    after_seq = 0
    collected: List[str] = []
    start = time.monotonic()
    while time.monotonic() - start < 300.0:
        if cancel_event.is_set():
            return "cancelled", "".join(collected)
        qs = urllib.parse.urlencode({"task_id": task_id, "after_seq": after_seq})
        resp = http_json(f"{relay_base}/workcell/api/bridge/events?{qs}", method="GET", timeout=10.0)
        events = resp.get("events") or []
        for ev in events:
            after_seq = max(after_seq, int(ev.get("seq", after_seq)))
            kind = ev.get("session_update") or ""
            txt = ev.get("text") or ""
            if kind == "agent_thought_chunk":
                emit_text_chunk(session_id, txt, is_thought=True)
            elif kind == "agent_message_chunk":
                collected.append(txt)
                emit_text_chunk(session_id, txt, is_thought=False)
            elif kind in ("tool_call", "tool_call_update"):
                emit_tool_update(
                    session_id,
                    f"ext_{after_seq}",
                    ev.get("tool_name") or "mcp_tool",
                    ev.get("status") or ("in_progress" if kind == "tool_call" else "completed"),
                    txt,
                )
            elif kind == "task_completed":
                if txt and not collected:
                    emit_text_chunk(session_id, txt, is_thought=False)
                    collected.append(txt)
                return "end_turn", "".join(collected)
            elif kind == "task_failed":
                raise RuntimeError(txt or "Browser ACP task failed")
        time.sleep(0.25)
    return "end_turn", "".join(collected)


class BrowserAcpServer:
    def __init__(self, cdp_url: Optional[str], relay_url: Optional[str], default_mode: str):
        self.cdp_url = cdp_url
        self.relay_url = relay_url
        self.default_mode = default_mode
        self.sessions: Dict[str, Dict[str, Any]] = {}

    def handle_request(self, msg: Dict[str, Any]) -> None:
        req_id = msg.get("id")
        method = msg.get("method")
        params = msg.get("params") or {}

        if method == "initialize":
            send_result(
                req_id,
                {
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "ai-personas-browser-acp",
                        "version": "0.1.0",
                    },
                    "agentCapabilities": {
                        "loadSession": False,
                        "mcpCapabilities": {"http": True},
                    },
                },
            )
            return

        if method == "session/new":
            sid = f"br_sess_{uuid.uuid4().hex[:12]}"
            mcp_url = None
            lease_token = None
            for srv in params.get("mcpServers") or []:
                if not isinstance(srv, dict):
                    continue
                if srv.get("url"):
                    mcp_url = srv["url"]
                for h in srv.get("headers") or []:
                    if isinstance(h, dict) and str(h.get("name", "")).lower() == "authorization":
                        val = str(h.get("value", ""))
                        if val.lower().startswith("bearer "):
                            lease_token = val[7:].strip()
            default_model = f"gemini-web-{self.default_mode}"
            self.sessions[sid] = {
                "cwd": params.get("cwd") or os.getcwd(),
                "mcp_url": mcp_url,
                "lease_token": lease_token,
                "model_id": default_model,
                "mode": self.default_mode,
                "cancel": threading.Event(),
            }
            send_result(
                req_id,
                {
                    "sessionId": sid,
                    "configOptions": [
                        {
                            "id": "model",
                            "name": "Gemini Browser Surface",
                            "category": "model",
                            "currentValue": default_model,
                            "options": [
                                {"value": m["id"], "name": m["name"], "description": m["description"]}
                                for m in ACP_MODELS
                            ],
                        }
                    ],
                    "models": {
                        "currentModelId": default_model,
                        "availableModels": ACP_MODELS,
                    },
                },
            )
            return

        if method in ("session/set_config_option", "session/set_model"):
            sid = params.get("sessionId")
            sess = self.sessions.get(sid)
            if not sess:
                send_error(req_id, -32602, f"unknown sessionId: {sid}")
                return
            val = params.get("value") or params.get("modelId") or sess["model_id"]
            sess["model_id"] = str(val)
            sess["mode"] = mode_from_model_id(str(val))
            send_result(
                req_id,
                {
                    "configOptions": [
                        {
                            "id": "model",
                            "category": "model",
                            "currentValue": sess["model_id"],
                            "options": [
                                {"value": m["id"], "name": m["name"], "description": m["description"]}
                                for m in ACP_MODELS
                            ],
                        }
                    ]
                },
            )
            return

        if method == "session/cancel":
            sid = params.get("sessionId")
            sess = self.sessions.get(sid)
            if sess:
                sess["cancel"].set()
            if req_id is not None:
                send_result(req_id, {"cancelled": True})
            return

        if method == "session/prompt":
            sid = params.get("sessionId")
            sess = self.sessions.get(sid)
            if not sess:
                send_error(req_id, -32602, f"unknown sessionId: {sid}")
                return
            sess["cancel"].clear()
            blocks = params.get("prompt") or []
            prompt_text = "\n".join(
                b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text"
            )
            try:
                if self.cdp_url:
                    stop_reason, _ = run_via_cdp(
                        self.cdp_url,
                        sid,
                        sess["mode"],
                        prompt_text,
                        sess.get("mcp_url"),
                        sess.get("lease_token"),
                        sess["cancel"],
                    )
                else:
                    relay_base = self.relay_url
                    if not relay_base and sess.get("mcp_url"):
                        p = urllib.parse.urlparse(sess["mcp_url"])
                        relay_base = f"{p.scheme}://{p.netloc}"
                    relay_base = relay_base or "http://127.0.0.1:18090"
                    stop_reason, _ = run_via_extension_relay(
                        relay_base, sid, prompt_text, sess["cancel"]
                    )
                send_result(
                    req_id,
                    {
                        "stopReason": stop_reason,
                        "_meta": {"model": sess["model_id"], "mode": sess["mode"]},
                    },
                )
            except Exception as exc:
                send_error(req_id, -32000, f"Browser ACP error: {exc}")
            return

        if req_id is not None:
            send_error(req_id, -32601, f"method not found: {method}")


def main() -> int:
    parser = argparse.ArgumentParser(description="AI-Personas Gemini Browser ACP Stdio Bridge")
    parser.add_argument(
        "--cdp-url",
        default=os.environ.get("AI_PERSONAS_CHROME_CDP_URL"),
        help="Optional Chrome DevTools Protocol HTTP URL (e.g. http://127.0.0.1:9222)",
    )
    parser.add_argument(
        "--relay-url",
        default=os.environ.get("AI_PERSONAS_GATEWAY_URL"),
        help="Optional AI-Personas loopback gateway URL for Extension Relay mode",
    )
    parser.add_argument(
        "--mode",
        default="task",
        choices=["task", "chat", "agent", "notebook"],
        help="Default Gemini browser surface mode",
    )
    args = parser.parse_args()

    server = BrowserAcpServer(args.cdp_url, args.relay_url, args.mode)
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except Exception:
            continue
        if isinstance(msg, dict) and "method" in msg:
            server.handle_request(msg)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
