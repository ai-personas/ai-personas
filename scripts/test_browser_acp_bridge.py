"""Unit tests for scripts/browser_acp_bridge.py."""

from __future__ import annotations

import json
import os
import sys
import threading
import time
from pathlib import Path
from typing import Any, Dict, List
from unittest import mock

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import browser_acp_bridge as bridge  # noqa: E402


# ── Gateway discovery & /healthz fallback ──


def test_read_gateway_base_returns_alive_configured_port(tmp_path: Path) -> None:
    agents_dir = tmp_path / ".agents"
    agents_dir.mkdir()
    (agents_dir / "mcp_gateway.json").write_text(
        json.dumps({"port": 18090, "workspace_root": str(tmp_path)}),
        encoding="utf-8",
    )

    def fake_http_json(url: str, method: str = "GET", **kwargs: Any) -> Dict[str, Any]:
        if url == "http://127.0.0.1:18090/healthz":
            return {"ok": True, "port": 18090, "workspace_root": str(tmp_path)}
        return {"ok": False, "network_error": True}

    with mock.patch.object(bridge, "http_json", side_effect=fake_http_json):
        assert bridge._read_gateway_base_from_cwd(str(tmp_path)) == "http://127.0.0.1:18090"


def test_read_gateway_base_scans_pool_when_saved_port_dead(tmp_path: Path) -> None:
    agents_dir = tmp_path / ".agents"
    agents_dir.mkdir()
    (agents_dir / "mcp_gateway.json").write_text(
        json.dumps({"mcp_url": "http://127.0.0.1:18090/mcp", "workspace_root": str(tmp_path)}),
        encoding="utf-8",
    )

    probed: List[str] = []

    def fake_http_json(url: str, method: str = "GET", **kwargs: Any) -> Dict[str, Any]:
        probed.append(url)
        if url == "http://127.0.0.1:18091/healthz":
            # Alive, but belongs to a DIFFERENT workspace
            return {"ok": True, "port": 18091, "workspace_root": "/tmp/other-workspace"}
        if url == "http://127.0.0.1:18094/healthz":
            # Alive and matches our workspace_root!
            return {"ok": True, "port": 18094, "workspace_root": str(tmp_path)}
        return {"ok": False, "network_error": True, "error": "connection refused"}

    with mock.patch.object(bridge, "http_json", side_effect=fake_http_json):
        result = bridge._read_gateway_base_from_cwd(str(tmp_path))

    assert result == "http://127.0.0.1:18094"
    assert "http://127.0.0.1:18090/healthz" in probed
    assert "http://127.0.0.1:18094/healthz" in probed


def test_read_gateway_base_falls_back_to_saved_origin_when_all_dead(tmp_path: Path) -> None:
    agents_dir = tmp_path / ".agents"
    agents_dir.mkdir()
    (agents_dir / "mcp_gateway.json").write_text(
        json.dumps({"port": 18092, "workspace_root": str(tmp_path)}),
        encoding="utf-8",
    )

    with mock.patch.object(
        bridge,
        "http_json",
        return_value={"ok": False, "network_error": True, "error": "connection refused"},
    ):
        assert bridge._read_gateway_base_from_cwd(str(tmp_path)) == "http://127.0.0.1:18092"


def test_read_gateway_base_prefers_matching_workspace_over_different_workspace_on_saved_port(
    tmp_path: Path,
) -> None:
    agents_dir = tmp_path / ".agents"
    agents_dir.mkdir()
    (agents_dir / "mcp_gateway.json").write_text(
        json.dumps({"port": 18090, "workspace_root": str(tmp_path)}),
        encoding="utf-8",
    )

    def fake_http_json(url: str, method: str = "GET", **kwargs: Any) -> Dict[str, Any]:
        if url == "http://127.0.0.1:18090/healthz":
            return {"ok": True, "port": 18090, "workspace_root": "/tmp/unrelated-repo"}
        if url == "http://127.0.0.1:18095/healthz":
            return {"ok": True, "port": 18095, "workspace_root": str(tmp_path)}
        return {"ok": False, "network_error": True}

    with mock.patch.object(bridge, "http_json", side_effect=fake_http_json):
        assert bridge._read_gateway_base_from_cwd(str(tmp_path)) == "http://127.0.0.1:18095"


# ── normalize_mode ──


@pytest.mark.parametrize(
    "raw,expected",
    [
        (None, "task"),
        ("", "task"),
        ("task", "task"),
        ("tasks", "task"),
        ("gemini_web_tasks", "task"),
        ("gemini-web-task", "task"),
        ("chat", "chat"),
        ("planning", "chat"),
        ("gemini-web-chat", "chat"),
        ("agent", "agent"),
        ("gemini_web_agent", "agent"),
        ("notebook", "notebook"),
        ("notebooklm", "notebook"),
        ("gemini-web-notebook", "notebook"),
        ("Custom NotebookLM Surface", "notebook"),
        ("My Agent Mode", "agent"),
    ],
)
def test_normalize_mode(raw: Any, expected: str) -> None:
    assert bridge.normalize_mode(raw) == expected


# ── parse_acp_calls & strip_acp_calls ──


def test_parse_acp_calls_variants() -> None:
    # 1. Explicit <acp_call> tag
    text_tag = '<acp_call>{"tool": "personas_report_progress", "arguments": {"message": "halfway"}}</acp_call>'
    calls = bridge.parse_acp_calls(text_tag)
    assert calls == [{"tool": "personas_report_progress", "arguments": {"message": "halfway"}}]

    # 2. Standalone JSON with reversed keys, "name" alias, smart quotes, zero-width chars, and Copy code header
    text_noisy = (
        "json\nCopy code\n"
        "\u200b{\u201carguments\u201d: {\u201ctask_id\u201d: \u201cwc_12345678\u201d, \u201csummary\u201d: \u201cVerified\u201d}, "
        "\u201cname\u201d: \u201cpersonas_complete_task\u201d}\ufeff"
    )
    calls2 = bridge.parse_acp_calls(text_noisy)
    assert calls2 == [
        {
            "tool": "personas_complete_task",
            "arguments": {"task_id": "wc_12345678", "summary": "Verified"},
        }
    ]

    # 3. Placeholder standalone call is ignored
    text_placeholder = '{"tool": "personas_complete_task", "arguments": {"summary": "<full grounded result>"}}'
    assert bridge.parse_acp_calls(text_placeholder) == []

    # 4. strip_acp_calls removes tagged and fenced calls cleanly
    mixed = f"Final answer.\n{text_tag}\n```acp_call\n{{\"tool\":\"personas_complete_task\",\"arguments\":{{}}}}\n```"
    assert bridge.strip_acp_calls(mixed) == "Final answer."


# ── StreamCoalescer ──


def test_stream_coalescer_merges_adjacent_same_channel_chunks() -> None:
    posted: List[Dict[str, Any]] = []
    gate = threading.Event()

    def slow_http_json(url: str, method: str = "POST", payload: Any = None, **kwargs: Any) -> Dict[str, Any]:
        gate.wait(timeout=1.0)
        posted.append({"url": url, "payload": payload})
        return {"ok": True}

    with mock.patch.object(bridge, "http_json", side_effect=slow_http_json):
        coalescer = bridge.StreamCoalescer("http://127.0.0.1:18090", "wc_12345678", "lease-tok")
        coalescer.enqueue("Hel", False, "Hel", "", 3, "gemini-web-task", "Gemini")
        # Give background worker a brief moment to pop first item or coalesce remaining
        time.sleep(0.03)
        coalescer.enqueue("lo ", False, "Hello ", "", 6, "gemini-web-task", "Gemini")
        coalescer.enqueue("world", False, "Hello world", "", 11, "gemini-web-task", "Gemini")
        coalescer.enqueue("thinking...", True, "Hello world", "thinking...", 22, "gemini-web-task", "Gemini")
        gate.set()
        coalescer.close(wait_timeout=2.0)

    # All non-thought deltas concatenated equal "Hello world" and coalesced into <= 2 message POSTs + 1 thought POST
    msg_deltas = "".join(p["payload"]["delta"] for p in posted if not p["payload"]["is_thought"])
    thought_deltas = "".join(p["payload"]["delta"] for p in posted if p["payload"]["is_thought"])
    assert msg_deltas == "Hello world"
    assert thought_deltas == "thinking..."
    assert len([p for p in posted if not p["payload"]["is_thought"]]) <= 2
    assert all(p["url"] == "http://127.0.0.1:18090/workcell/api/stream" for p in posted)


# ── Unusual-traffic detection ──


class _FakePage:
    def __init__(self, url: str, eval_result: Any = None, closed: bool = False):
        self.url = url
        self._eval_result = eval_result
        self._closed = closed
        self.eval_calls = 0

    def is_closed(self) -> bool:
        return self._closed

    def evaluate(self, _script: str) -> Any:
        self.eval_calls += 1
        return self._eval_result


def test_unusual_traffic_detection() -> None:
    sorry_page = _FakePage("https://www.google.com/sorry/index?continue=https://gemini.google.com/app")
    hit = bridge._check_unusual_traffic_or_rate_limit(sorry_page, url_only=True)
    assert hit is not None and "/sorry" in hit
    assert sorry_page.eval_calls == 0

    normal_page = _FakePage("https://gemini.google.com/app", eval_result=None)
    assert bridge._check_unusual_traffic_or_rate_limit(normal_page) is None
    assert normal_page.eval_calls == 1

    alert_page = _FakePage(
        "https://gemini.google.com/app",
        eval_result='Google unusual traffic / rate limit message: "too many requests"',
    )
    hit2 = bridge._check_unusual_traffic_or_rate_limit(alert_page)
    assert hit2 is not None and "too many requests" in hit2

    closed_page = _FakePage("https://www.google.com/sorry/index", closed=True)
    assert bridge._check_unusual_traffic_or_rate_limit(closed_page) is None


def test_abort_if_unusual_traffic_skips_click_stop_on_sorry_recaptcha_and_signin() -> None:
    assert bridge.UNUSUAL_TRAFFIC_COOLDOWN_SECS == 21600

    # 1. /sorry URL must NEVER click stop button (strict parity with content_gemini.js)
    sorry_page = _FakePage("https://www.google.com/sorry/index?continue=https://gemini.google.com/app")
    with (
        mock.patch.object(bridge, "_click_stop_button_cdp") as mock_stop,
        mock.patch.object(bridge, "_upsert_hud") as mock_hud,
        mock.patch.object(bridge, "emit_text_chunk") as mock_emit,
        mock.patch.object(bridge, "_post_bridge_cooldown") as mock_cooldown,
    ):
        with pytest.raises(RuntimeError, match=r"/sorry"):
            bridge._abort_if_unusual_traffic(
                sorry_page,
                session_id="br_sess_sorry",
                task_id="wc_sorry_1",
                eff_mode="task",
                gateway_base="http://127.0.0.1:18090",
                url_only=True,
            )
    mock_stop.assert_not_called()
    mock_hud.assert_called_once()
    mock_emit.assert_called_once()
    mock_cooldown.assert_called_once()
    assert mock_cooldown.call_args[0][3] == 21600

    # 2. reCAPTCHA / sign-in URLs must also NEVER click stop button
    for blocked_url, eval_hit in [
        ("https://www.google.com/recaptcha/api2/anchor", None),
        (
            "https://accounts.google.com/v3/signin/challenge/pwd",
            'Google unusual traffic / rate limit message: "verify you are human"',
        ),
    ]:
        blocked_page = _FakePage(blocked_url, eval_result=eval_hit)
        with (
            mock.patch.object(bridge, "_click_stop_button_cdp") as mock_stop2,
            mock.patch.object(bridge, "_upsert_hud"),
            mock.patch.object(bridge, "emit_text_chunk"),
            mock.patch.object(bridge, "_post_bridge_cooldown"),
        ):
            with pytest.raises(RuntimeError, match="Google unusual traffic detected"):
                bridge._abort_if_unusual_traffic(
                    blocked_page,
                    session_id="br_sess_blocked",
                    task_id="wc_blocked_1",
                    eff_mode="task",
                    gateway_base="http://127.0.0.1:18090",
                )
        mock_stop2.assert_not_called()

    # 3. Normal Gemini page with rate-limit alert DOES call _click_stop_button_cdp
    normal_alert_page = _FakePage(
        "https://gemini.google.com/app",
        eval_result='Google unusual traffic / rate limit message: "too many requests"',
    )
    with (
        mock.patch.object(bridge, "_click_stop_button_cdp") as mock_stop3,
        mock.patch.object(bridge, "_upsert_hud"),
        mock.patch.object(bridge, "emit_text_chunk"),
        mock.patch.object(bridge, "_post_bridge_cooldown"),
    ):
        with pytest.raises(RuntimeError, match="too many requests"):
            bridge._abort_if_unusual_traffic(
                normal_alert_page,
                session_id="br_sess_alert",
                task_id="wc_alert_1",
                eff_mode="task",
                gateway_base="http://127.0.0.1:18090",
            )
    mock_stop3.assert_called_once_with(normal_alert_page)


# ── Version reporting ──


def test_bridge_initialize_reports_version_0_2_5() -> None:
    assert bridge.BRIDGE_VERSION == "0.2.5"
    sent: List[Dict[str, Any]] = []
    srv = bridge.BrowserAcpServer(cdp_url=None, relay_url=None, default_mode="task")
    with mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)):
        srv.handle_request({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
    assert len(sent) == 1
    assert sent[0]["result"]["agentInfo"]["version"] == "0.2.5"


# ── CDP-unreachable -> Extension Relay fallback & Relay timeout error ──


def test_cdp_unreachable_falls_back_to_connected_extension_relay() -> None:
    sent: List[Dict[str, Any]] = []
    srv = bridge.BrowserAcpServer(
        cdp_url="http://127.0.0.1:9222",
        relay_url=None,
        default_mode="task",
    )

    def fake_http_json(url: str, method: str = "GET", **kwargs: Any) -> Dict[str, Any]:
        if url == "http://127.0.0.1:18090/workcell/api/bridge/status":
            return {
                "ok": True,
                "port": 18090,
                "workspace_root": "/tmp/ws",
                "bridge": {
                    "connected": True,
                    "bridge_id": "ext-a1b2c3d4",
                    "extension_version": "0.2.5",
                    "active_gemini_tabs": 1,
                    "active_sessions": [],
                    "circuit_breaker_until_unix": 0,
                },
            }
        if url.startswith("http://127.0.0.1:18090/workcell/api/bridge/events"):
            return {
                "ok": True,
                "events": [
                    {
                        "seq": 1,
                        "session_update": "agent_message_chunk",
                        "text": "Completed via extension relay.",
                    },
                    {
                        "seq": 2,
                        "session_update": "task_completed",
                        "text": "Completed via extension relay.",
                    },
                ],
            }
        return {"ok": False, "network_error": True}

    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(
            bridge,
            "run_via_cdp",
            side_effect=RuntimeError(
                "BrowserType.connect_over_cdp: connect ECONNREFUSED 127.0.0.1:9222"
            ),
        ),
        mock.patch.object(bridge, "http_json", side_effect=fake_http_json),
    ):
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/new",
                "params": {
                    "cwd": "/tmp/ws",
                    "mcpServers": [
                        {"name": "ai-personas", "url": "http://127.0.0.1:18090/mcp"}
                    ],
                },
            }
        )
        sid = sent[0]["result"]["sessionId"]
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 11,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [
                        {
                            "type": "text",
                            "text": "Execute delegated task wc_deadbeef12 via Gemini",
                        }
                    ],
                },
            }
        )
        srv.join_workers(timeout=5.0)

    thought_texts = [
        m["params"]["update"]["content"]["text"]
        for m in sent
        if m.get("method") == "session/update"
        and m["params"]["update"].get("sessionUpdate") == "agent_thought_chunk"
    ]
    assert any(
        "Chrome CDP unreachable; falling back to connected Chrome extension relay on http://127.0.0.1:18090"
        in t
        for t in thought_texts
    )
    msg_texts = [
        m["params"]["update"]["content"]["text"]
        for m in sent
        if m.get("method") == "session/update"
        and m["params"]["update"].get("sessionUpdate") == "agent_message_chunk"
    ]
    assert "".join(msg_texts) == "Completed via extension relay."
    prompt_resps = [m for m in sent if m.get("id") == 11]
    assert len(prompt_resps) == 1
    assert prompt_resps[0]["result"]["stopReason"] == "end_turn"


def test_cdp_unreachable_raises_actionable_chrome_136_error_when_extension_disconnected() -> None:
    sent: List[Dict[str, Any]] = []
    srv = bridge.BrowserAcpServer(
        cdp_url="http://127.0.0.1:9222",
        relay_url=None,
        default_mode="task",
    )

    def fake_http_json(url: str, method: str = "GET", **kwargs: Any) -> Dict[str, Any]:
        if url == "http://127.0.0.1:18090/workcell/api/bridge/status":
            return {
                "ok": True,
                "port": 18090,
                "bridge": {
                    "connected": False,
                    "active_gemini_tabs": 0,
                    "active_sessions": [],
                },
            }
        return {"ok": False, "network_error": True}

    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(
            bridge,
            "run_via_cdp",
            side_effect=ConnectionRefusedError("connect ECONNREFUSED 127.0.0.1:9222"),
        ),
        mock.patch.object(bridge, "http_json", side_effect=fake_http_json),
    ):
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 20,
                "method": "session/new",
                "params": {
                    "cwd": "/tmp/ws",
                    "mcpServers": [
                        {"name": "ai-personas", "url": "http://127.0.0.1:18090/mcp"}
                    ],
                },
            }
        )
        sid = sent[0]["result"]["sessionId"]
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 21,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": "Run task wc_abcdef1234"}],
                },
            }
        )
        srv.join_workers(timeout=5.0)

    err_resps = [m for m in sent if m.get("id") == 21]
    assert len(err_resps) == 1
    assert "error" in err_resps[0]
    assert err_resps[0]["error"]["code"] == -32603
    err_msg = err_resps[0]["error"]["message"]
    assert "Chrome 136+" in err_msg
    assert "--user-data-dir=~/.local/share/ai-personas/chrome-acp-profile" in err_msg
    assert ":18090" in err_msg


def test_cdp_non_connectivity_error_does_not_fallback() -> None:
    sent: List[Dict[str, Any]] = []
    srv = bridge.BrowserAcpServer(
        cdp_url="http://127.0.0.1:9222",
        relay_url=None,
        default_mode="task",
    )

    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(
            bridge,
            "run_via_cdp",
            side_effect=RuntimeError("Google unusual traffic detected"),
        ),
        mock.patch.object(bridge, "http_json") as mock_http,
    ):
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 30,
                "method": "session/new",
                "params": {
                    "cwd": "/tmp/ws",
                    "mcpServers": [
                        {"name": "ai-personas", "url": "http://127.0.0.1:18090/mcp"}
                    ],
                },
            }
        )
        sid = sent[0]["result"]["sessionId"]
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 31,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": "Run task wc_abcdef1234"}],
                },
            }
        )
        srv.join_workers(timeout=5.0)

    mock_http.assert_not_called()
    err_resps = [m for m in sent if m.get("id") == 31]
    assert len(err_resps) == 1
    assert "Google unusual traffic detected" in err_resps[0]["error"]["message"]


def test_extension_relay_timeout_raises_error_instead_of_silent_end_turn(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    # Default timeout is 1200.0s (matching TURN_HARD_CAP_MS) when env is unset
    monkeypatch.delenv("AI_PERSONAS_BROWSER_RELAY_TIMEOUT_SECS", raising=False)
    assert bridge._resolve_relay_timeout_secs() == 1200.0

    # Env override controls relay timeout and raises explicit RuntimeError on expiry
    monkeypatch.setenv("AI_PERSONAS_BROWSER_RELAY_TIMEOUT_SECS", "0.05")
    assert bridge._resolve_relay_timeout_secs() == pytest.approx(0.05)

    sent: List[Dict[str, Any]] = []
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={"ok": True, "events": []},
        ),
    ):
        with pytest.raises(
            RuntimeError,
            match="Extension relay timed out waiting for browser task completion",
        ):
            bridge.run_via_extension_relay(
                "http://127.0.0.1:18090",
                "br_sess_timeout",
                "Delegated task wc_99887766",
                threading.Event(),
            )

    # Through BrowserAcpServer, relay timeout surfaces as JSON-RPC -32603 error (never stopReason="end_turn")
    sent_srv: List[Dict[str, Any]] = []
    srv = bridge.BrowserAcpServer(
        cdp_url=None,
        relay_url="http://127.0.0.1:18090",
        default_mode="task",
        relay_timeout_secs=0.05,
    )
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent_srv.append(msg)),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={"ok": True, "events": []},
        ),
    ):
        srv.handle_request({"jsonrpc": "2.0", "id": 40, "method": "session/new", "params": {}})
        sid = sent_srv[0]["result"]["sessionId"]
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 41,
                "method": "session/prompt",
                "params": {
                    "sessionId": sid,
                    "prompt": [{"type": "text", "text": "Delegated task wc_99887766"}],
                },
            }
        )
        srv.join_workers(timeout=5.0)

    resps = [m for m in sent_srv if m.get("id") == 41]
    assert len(resps) == 1
    assert "error" in resps[0]
    assert "result" not in resps[0]
    assert resps[0]["error"]["code"] == -32603
    assert "Extension relay timed out waiting for browser task completion" in resps[0]["error"]["message"]


def test_extension_relay_handles_circuit_breaker_and_task_failover() -> None:
    # 1. Standalone circuit_breaker_triggered emits thought chunk and raises RuntimeError cleanly
    sent_cb: List[Dict[str, Any]] = []
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent_cb.append(msg)),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={
                "ok": True,
                "events": [
                    {
                        "seq": 1,
                        "session_update": "circuit_breaker_triggered",
                        "text": "Google account-safety check detected",
                        "payload": {"circuit_breaker_until_unix": 1800000000},
                    }
                ],
            },
        ),
    ):
        with pytest.raises(RuntimeError, match="circuit breaker triggered"):
            bridge.run_via_extension_relay(
                "http://127.0.0.1:18090",
                "br_sess_cb",
                "Delegated task wc_cb112233",
                threading.Event(),
                timeout_secs=2.0,
            )
    cb_thoughts = [
        m["params"]["update"]["content"]["text"]
        for m in sent_cb
        if m.get("method") == "session/update"
        and m["params"]["update"].get("sessionUpdate") == "agent_thought_chunk"
    ]
    assert any("Google account-safety check detected" in t for t in cb_thoughts)

    # 2. task_failover (even following circuit_breaker_triggered in the same batch) emits thought and returns end_turn cleanly
    sent_fo: List[Dict[str, Any]] = []
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent_fo.append(msg)),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={
                "ok": True,
                "events": [
                    {
                        "seq": 1,
                        "session_update": "circuit_breaker_triggered",
                        "text": "Rate limit triggered",
                    },
                    {
                        "seq": 2,
                        "session_update": "task_failover",
                        "text": "Browser extension failed; failed over to codex",
                        "payload": {
                            "execution_surface": "codex",
                            "execution_transport": "cli_acp_failover",
                        },
                    },
                ],
            },
        ),
    ):
        stop_reason, out_text = bridge.run_via_extension_relay(
            "http://127.0.0.1:18090",
            "br_sess_fo",
            "Delegated task wc_f0112233",
            threading.Event(),
            timeout_secs=2.0,
        )
    assert stop_reason == "end_turn"
    assert "failed over to codex" in out_text
    fo_thoughts = [
        m["params"]["update"]["content"]["text"]
        for m in sent_fo
        if m.get("method") == "session/update"
        and m["params"]["update"].get("sessionUpdate") == "agent_thought_chunk"
    ]
    assert any("failed over to codex" in t for t in fo_thoughts)
