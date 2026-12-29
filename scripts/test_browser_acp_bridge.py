"""Unit tests for scripts/browser_acp_bridge.py."""

from __future__ import annotations

from contextlib import ExitStack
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
    assert bridge.UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS == 86400

    # 1. /sorry URL must NEVER click stop button OR inject HUD (strict parity with content_gemini.js)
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
    mock_hud.assert_not_called()
    mock_emit.assert_called_once()
    mock_cooldown.assert_called_once()
    assert mock_cooldown.call_args[0][3] == 21600
    assert mock_cooldown.call_args[1]["severity"] == "standard"

    # 2. reCAPTCHA / sign-in / account-safety URLs must NEVER click stop button OR inject HUD
    #    and severe account challenge URLs must classify as 24h (86400s) severity="severe"
    for blocked_url, eval_hit, expected_cooldown, expected_sev in [
        ("https://www.google.com/recaptcha/api2/anchor", None, 21600, "standard"),
        ("https://g.co/verifyaccount", None, 86400, "severe"),
        (
            "https://accounts.google.com/v3/signin/challenge/pwd",
            'Google ToS / account-safety / rate-limit notice: "verify you are human"',
            86400,
            "severe",
        ),
    ]:
        blocked_page = _FakePage(blocked_url, eval_result=eval_hit)
        with (
            mock.patch.object(bridge, "_click_stop_button_cdp") as mock_stop2,
            mock.patch.object(bridge, "_upsert_hud") as mock_hud2,
            mock.patch.object(bridge, "emit_text_chunk"),
            mock.patch.object(bridge, "_post_bridge_cooldown") as mock_cd2,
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
        mock_hud2.assert_not_called()
        mock_cd2.assert_called_once()
        assert mock_cd2.call_args[0][3] == expected_cooldown
        assert mock_cd2.call_args[1]["severity"] == expected_sev

    # 3. Normal Gemini page with rate-limit alert DOES call _click_stop_button_cdp & _upsert_hud
    normal_alert_page = _FakePage(
        "https://gemini.google.com/app",
        eval_result='Google ToS / account-safety / rate-limit notice: "too many requests"',
    )
    with (
        mock.patch.object(bridge, "_click_stop_button_cdp") as mock_stop3,
        mock.patch.object(bridge, "_upsert_hud") as mock_hud3,
        mock.patch.object(bridge, "emit_text_chunk"),
        mock.patch.object(bridge, "_post_bridge_cooldown") as mock_cd3,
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
    mock_hud3.assert_called_once()
    assert mock_cd3.call_args[0][3] == 21600
    assert mock_cd3.call_args[1]["severity"] == "standard"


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


# ── Area 19 Hardening Tests (P0 Security/ToS & P1 Reliability) ──


def test_dismiss_onboarding_ctas_removes_continue_and_blocks_security_dialogs() -> None:
    # 1. Never runs on /sorry or accounts.google.com
    for blocked_url in (
        "https://www.google.com/sorry/index",
        "https://accounts.google.com/v3/signin",
    ):
        page = _FakePage(blocked_url)
        with mock.patch.object(bridge, "_click_surface_control") as mock_click:
            bridge._dismiss_onboarding_ctas(page, threading.Event())
        mock_click.assert_not_called()
        assert page.eval_calls == 0

    # 2. Skips immediately when a ToS/consent/security/CAPTCHA dialog is present
    tos_page = _FakePage("https://gemini.google.com/app", eval_result=True)
    with mock.patch.object(bridge, "_click_surface_control") as mock_click2:
        bridge._dismiss_onboarding_ctas(tos_page, threading.Event())
    mock_click2.assert_not_called()

    # 3. On normal safe onboarding, passes ONLY safe labels — NEVER "Continue"
    safe_page = _FakePage("https://gemini.google.com/app", eval_result=False)
    with mock.patch.object(bridge, "_click_surface_control", return_value=(False, False)) as mock_click3:
        bridge._dismiss_onboarding_ctas(safe_page, threading.Event())
    mock_click3.assert_called_once()
    labels_arg = mock_click3.call_args[0][1]
    assert "Continue" not in labels_arg
    assert labels_arg == ["Let's get started", "Get started", "Got it"]


def test_upsert_hud_never_injects_on_sorry_signin_or_challenge_pages() -> None:
    for blocked_url in (
        "https://www.google.com/sorry/index",
        "https://accounts.google.com/v3/signin/challenge/pwd",
        "https://g.co/verifyaccount",
        "https://www.google.com/recaptcha/api2/anchor",
    ):
        page = _FakePage(blocked_url)
        bridge._upsert_hud(page, "wc_12345678", "task", "PAUSED", active=False)
        assert page.eval_calls == 0, f"_upsert_hud must never inject HUD on {blocked_url}"


def test_google_signin_redirect_trips_bridge_cooldown_with_24h_severe_severity() -> None:
    page = _FakePage("https://accounts.google.com/ServiceLogin/disabled?continue=https://gemini.google.com/app")
    with mock.patch.object(bridge, "_post_bridge_cooldown") as mock_cd:
        with pytest.raises(RuntimeError, match="severe"):
            bridge._check_google_signin_redirect(
                page,
                gateway_base="http://127.0.0.1:18090",
                task_id="wc_12345678",
            )
    mock_cd.assert_called_once()
    assert mock_cd.call_args[0][3] == 86400
    assert mock_cd.call_args[1]["severity"] == "severe"


def test_loopback_scheme_noproxy_noredirect_enforcement() -> None:
    import urllib.error
    import urllib.request

    # 1. http_json blocks file://, remote hosts, and userinfo tricks
    for bad_url in (
        "file:///etc/passwd",
        "http://evil.example.com:18090/mcp",
        "https://169.254.169.254/latest/meta-data",
        "http://user:pass@127.0.0.1:18090/mcp",
        "ftp://127.0.0.1:18090/mcp",
    ):
        resp = bridge.http_json(bad_url)
        assert resp["ok"] is False
        assert resp.get("security_error") is True

    # 2. _LOOPBACK_OPENER has NO ProxyHandler (ignores HTTP_PROXY/HTTPS_PROXY) and replaces HTTPRedirectHandler with _NoRedirectHandler
    assert not any(isinstance(h, urllib.request.ProxyHandler) for h in bridge._LOOPBACK_OPENER.handlers)
    assert any(isinstance(h, bridge._NoRedirectHandler) for h in bridge._LOOPBACK_OPENER.handlers)
    assert not any(type(h) is urllib.request.HTTPRedirectHandler for h in bridge._LOOPBACK_OPENER.handlers)

    redir_handler = bridge._NoRedirectHandler()
    req = urllib.request.Request("http://127.0.0.1:18090/mcp")
    with pytest.raises(urllib.error.HTTPError, match="redirect blocked"):
        redir_handler.redirect_request(req, None, 302, "Found", {}, "http://evil.example.com/steal")

    # 3. extract_mcp_server_config rejects non-loopback & file:// servers, accepts loopback http/https + bearer token
    bad_url, bad_tok = bridge.extract_mcp_server_config(
        [
            {
                "name": "ai-personas",
                "url": "https://evil.example.com/mcp",
                "headers": {"Authorization": "Bearer secret-lease"},
            },
            {
                "name": "local-file",
                "url": "file:///etc/passwd",
                "headers": {"Authorization": "Bearer secret-lease"},
            },
        ]
    )
    assert bad_url is None and bad_tok is None

    ok_url, ok_tok = bridge.extract_mcp_server_config(
        {
            "other": {"url": "http://127.0.0.1:18099/mcp"},
            "ai-personas": {
                "url": "http://127.0.0.1:18090/mcp",
                "headers": [{"name": "Authorization", "value": "Bearer lease-xyz"}],
            },
        }
    )
    assert ok_url == "http://127.0.0.1:18090/mcp"
    assert ok_tok == "lease-xyz"

    # 4. BrowserAcpServer rejects non-loopback --cdp-url and --relay-url
    with pytest.raises(ValueError, match="Blocked non-loopback"):
        bridge.BrowserAcpServer(cdp_url="http://10.0.0.5:9222", relay_url=None, default_mode="task")
    with pytest.raises(ValueError, match="Blocked non-loopback"):
        bridge.BrowserAcpServer(cdp_url=None, relay_url="https://evil.example/relay", default_mode="task")


def test_global_max_concurrent_1_across_multiple_sessions_and_lockfree_shutdown() -> None:
    sent: List[Dict[str, Any]] = []
    block_ev = threading.Event()
    entered_ev = threading.Event()

    def slow_relay(relay_base: str, sid: str, prompt: str, cancel_ev: threading.Event, **kwargs: Any):
        entered_ev.set()
        while not block_ev.is_set() and not cancel_ev.is_set():
            cancel_ev.wait(0.02)
        return ("cancelled" if cancel_ev.is_set() else "end_turn"), "ok"

    srv = bridge.BrowserAcpServer(cdp_url=None, relay_url="http://127.0.0.1:18090", default_mode="task")
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(bridge, "run_via_extension_relay", side_effect=slow_relay),
    ):
        srv.handle_request({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {}})
        srv.handle_request({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {}})
        sid1 = sent[0]["result"]["sessionId"]
        sid2 = sent[1]["result"]["sessionId"]

        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/prompt",
                "params": {"sessionId": sid1, "prompt": [{"type": "text", "text": "Task wc_11112222"}]},
            }
        )
        assert entered_ev.wait(timeout=2.0)

        # Second distinct session MUST be rejected by hard-locked global max_concurrent=1
        srv.handle_request(
            {
                "jsonrpc": "2.0",
                "id": 11,
                "method": "session/prompt",
                "params": {"sessionId": sid2, "prompt": [{"type": "text", "text": "Task wc_33334444"}]},
            }
        )
        err_resp = [m for m in sent if m.get("id") == 11]
        assert len(err_resp) == 1
        assert "max_concurrent=1" in err_resp[0]["error"]["message"]

        # Verify lock-free signal shutdown works WITHOUT deadlocking even while srv._lock is held!
        with srv._lock:
            srv.request_shutdown_lockfree()
        assert srv.shutdown_event.is_set()
        srv.join_workers(timeout=3.0)

    resp10 = [m for m in sent if m.get("id") == 10]
    assert len(resp10) == 1
    assert resp10[0]["result"]["stopReason"] == "cancelled"


def test_cdp_preflight_breaker_and_turn_timeout_clicks_stop_and_raises() -> None:
    # 1. Pre-flight gateway circuit breaker blocks CDP before Playwright is even touched
    future_unix = int(time.time()) + 3600
    with mock.patch.object(
        bridge,
        "http_json",
        return_value={
            "ok": True,
            "circuit_breaker_until_unix": future_unix,
            "circuit_breaker_reason": "Gateway 24h severe breaker",
        },
    ):
        with pytest.raises(RuntimeError, match="circuit breaker is active"):
            bridge.run_via_cdp(
                "http://127.0.0.1:9222",
                "br_sess_cb_pre",
                "task",
                "Run wc_12345678",
                "http://127.0.0.1:18090/mcp",
                "tok",
                threading.Event(),
            )

    # 2. CDP turn timeout raises CdpTurnTimeoutError and clicks Stop button (never silently auto-completes!)
    class _FakeBrowser:
        def __init__(self, page: Any):
            self.contexts = [mock.Mock(pages=[page])]

        def close(self) -> None:
            pass

    class _FakePwCtx:
        def __init__(self, browser: Any):
            self._browser = browser

        def __enter__(self) -> Any:
            return mock.Mock(chromium=mock.Mock(connect_over_cdp=mock.Mock(return_value=self._browser)))

        def __exit__(self, *args: Any) -> None:
            pass

    fake_page = _FakePage("https://gemini.google.com/app", eval_result=None)
    fake_page.goto = mock.Mock()
    fake_browser = _FakeBrowser(fake_page)

    with ExitStack() as stack:
        stack.enter_context(
            mock.patch.dict(
                sys.modules,
                {"playwright.sync_api": mock.Mock(sync_playwright=lambda: _FakePwCtx(fake_browser))},
            )
        )
        stack.enter_context(mock.patch.object(bridge, "_check_gateway_circuit_breaker_preflight"))
        stack.enter_context(mock.patch.object(bridge, "_select_or_open_page", return_value=(fake_page, False)))
        stack.enter_context(mock.patch.object(bridge, "_wait_for_hydration"))
        stack.enter_context(mock.patch.object(bridge, "_start_fresh_chat_in_tab"))
        stack.enter_context(mock.patch.object(bridge, "_select_surface_mode", return_value=fake_page))
        stack.enter_context(mock.patch.object(bridge, "_detect_model_name", return_value="Gemini"))
        stack.enter_context(mock.patch.object(bridge, "_tag_baseline_response_nodes", return_value="ap_turn_tok"))
        stack.enter_context(mock.patch.object(bridge, "_find_visible_composer", return_value="comp_tok"))
        stack.enter_context(mock.patch.object(bridge, "_fill_composer_and_send"))
        stack.enter_context(
            mock.patch.object(
                bridge,
                "_scrape_turn_snapshot",
                return_value={"generating": True, "thought": "", "text": "Partial truncated text"},
            )
        )
        mock_stop = stack.enter_context(mock.patch.object(bridge, "_click_stop_button_cdp"))
        stack.enter_context(mock.patch.object(bridge, "_upsert_hud"))
        stack.enter_context(mock.patch.object(bridge, "emit_text_chunk"))
        mock_mcp = stack.enter_context(mock.patch.object(bridge, "call_mcp_tool"))
        stack.enter_context(mock.patch.object(bridge, "http_json", return_value={"ok": True}))
        stack.enter_context(mock.patch.object(bridge, "TURN_IDLE_STALL_SECS", 0.08))
        stack.enter_context(mock.patch.object(bridge, "TURN_MAX_TOTAL_SECS", 0.2))
        stack.enter_context(mock.patch.object(bridge, "TURN_HARD_CAP_SECS", 0.2))
        stack.enter_context(mock.patch.object(bridge.random, "uniform", return_value=0.0))

        with pytest.raises(bridge.CdpTurnTimeoutError, match="timed out") as exc_info:
            bridge.run_via_cdp(
                "http://127.0.0.1:9222",
                "br_sess_to",
                "task",
                "Run wc_abcdef12",
                "http://127.0.0.1:18090/mcp",
                "tok",
                threading.Event(),
            )
    mock_stop.assert_called_once_with(fake_page)
    mock_mcp.assert_not_called()
    assert exc_info.value.partial_output == "Partial truncated text"


def test_parse_acp_calls_enforces_allowlist_and_relay_handles_none_seq_and_4xx() -> None:
    # 1. Explicit <acp_call> and fenced ```acp_call must reject non-allowlisted tools
    bad_payload = (
        '<acp_call>{"tool": "shell_exec", "arguments": {"cmd": "rm -rf /"}}</acp_call>\n'
        '```acp_call\n{"tool": "evil_tool", "arguments": {}}\n```\n'
        '<acp_call>{"tool": "personas_workspace_read", "arguments": {"path": "README.md"}}</acp_call>'
    )
    calls = bridge.parse_acp_calls(bad_payload)
    assert calls == [{"tool": "personas_workspace_read", "arguments": {"path": "README.md"}}]

    # 2. compute_lcp_delta handles transient shrink & mid-stream reformat cleanly
    prev = "X" * 80 + " anchor-segment-tail-0123456789 end"
    delta_shrink, base_shrink = bridge.compute_lcp_delta(prev, prev[:-4])
    assert delta_shrink == "" and base_shrink == prev
    reformatted = "HEADER_REWRITE " + prev[20:] + " +NEW"
    delta_ref, base_ref = bridge.compute_lcp_delta(prev, reformatted)
    assert delta_ref == " +NEW" and base_ref == reformatted

    # 3. Relay handles ev["seq"] = None safely without TypeError
    sent: List[Dict[str, Any]] = []
    with (
        mock.patch.object(bridge, "send_rpc", side_effect=lambda msg: sent.append(msg)),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={
                "ok": True,
                "events": [
                    {"seq": None, "session_update": "agent_message_chunk", "text": "Hello"},
                    {"seq": 2, "session_update": "task_completed", "text": "Hello"},
                ],
            },
        ),
    ):
        stop_reason, out = bridge.run_via_extension_relay(
            "http://127.0.0.1:18090", "br_sess_seq", "Task wc_12345678", threading.Event(), timeout_secs=2.0
        )
    assert stop_reason == "end_turn" and out == "Hello"

    # 4. Relay fails fast on permanent HTTP 403/404 instead of waiting for full timeout
    with (
        mock.patch.object(bridge, "send_rpc"),
        mock.patch.object(
            bridge,
            "http_json",
            return_value={"ok": False, "status_code": 404, "error": "task not found"},
        ) as mock_http,
    ):
        with pytest.raises(RuntimeError, match="fatal HTTP 404"):
            bridge.run_via_extension_relay(
                "http://127.0.0.1:18090", "br_sess_404", "Task wc_12345678", threading.Event(), timeout_secs=60.0
            )
    assert mock_http.call_count == 1

    # 5. StreamCoalescer propagates abort response to cancel_event
    cancel_ev = threading.Event()
    with mock.patch.object(
        bridge,
        "http_json",
        return_value={"ok": True, "abort": True, "cancelled": True, "task_status": "cancelled"},
    ):
        sc = bridge.StreamCoalescer("http://127.0.0.1:18090", "wc_12345678", "tok", cancel_event=cancel_ev)
        sc.enqueue("hi", False, "hi", "", 2, "gemini-web-task", "Gemini")
        sc.close(wait_timeout=2.0)
    assert cancel_ev.is_set()
