#!/usr/bin/env python3
"""
AI-Personas Browser ACP Bridge (`ai-personas-browser-acp`)

A real Agent Client Protocol (ACP) JSON-RPC 2.0 stdio server that drives
Google Gemini Browser surfaces (`task`, `chat`, `agent`, `notebook` / NotebookLM)
inside Google Chrome via EITHER:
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
import errno
import html
import json
import os
import random
import re
import select
import signal
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from typing import Any, Dict, List, Optional, Tuple


BRIDGE_HEADER = ("X-AI-Personas-Bridge", "gemini-acp-v1")
BRIDGE_VERSION = "0.2.5"
GATEWAY_PORT_POOL = tuple(range(18090, 18100))
ISOLATED_SESSION_BOUNDARY = (
    "[NEW ISOLATED WORKCELL SESSION — IGNORE ALL PRIOR CONVERSATION TURNS ABOVE]"
)
MAX_ACP_TURNS = 8
TURN_SETTLE_SECS = 2.4
TURN_IDLE_STALL_SECS = 120.0
TURN_MAX_TOTAL_SECS = 600.0
TURN_ACTIVE_EXTENSION_SECS = 180.0
TURN_HARD_CAP_SECS = 1200.0
TURN_TIMEOUT_SECS = TURN_MAX_TOTAL_SECS
DEFAULT_RELAY_TIMEOUT_SECS = 1200.0
CONSULT_POLL_TIMEOUT_SECS = 180.0
CONSULT_KEEPALIVE_SECS = 15.0
CDP_HEARTBEAT_INTERVAL_SECS = 10.0
UNUSUAL_TRAFFIC_COOLDOWN_SECS = 21600  # 6 hours (standard)
UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS = 86400  # 24 hours (severe)
UNUSUAL_TRAFFIC_URL_RE = re.compile(
    r"/sorry\b|recaptcha|challenge/recaptcha|g\.co/verifyaccount|"
    r"accounts\.google\.com/(?:.*?(?:challenge|disabled|locked|suspended|signin|servicelogin|"
    r"interactivelogin|accountchooser|logout|signout|verify|recovery|rejected|denied|v3/signin))",
    re.IGNORECASE,
)
SEVERE_ACCOUNT_URL_RE = re.compile(
    r"g\.co/verifyaccount|accounts\.google\.com/(?:.*?(?:disabled|locked|suspended|challenge|verify|rejected|denied))",
    re.IGNORECASE,
)
_SORRY_CAPTCHA_OR_SIGNIN_URL_RE = re.compile(
    r"/sorry\b|recaptcha|challenge/recaptcha|g\.co/verifyaccount|"
    r"accounts\.google\.com(?:/|\b)",
    re.IGNORECASE,
)
SEVERE_ACCOUNT_SAFETY_TEXT_RE = re.compile(
    r"account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|"
    r"your\s+(?:google\s+)?account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|"
    r"access\s+(?:to\s+gemini\s+)?(?:has\s+been\s+|is\s+)?(?:suspended|disabled|restricted)|"
    r"you(?:'ve| have)\s+been\s+signed\s+out|"
    r"signed\s+out\s+of\s+your\s+(?:google\s+)?account|"
    r"sign\s+in\s+to\s+continue|please\s+sign\s+in\s+again|session\s+(?:has\s+)?expired|"
    r"verify\s+your\s+identity|verify\s+your\s+account|verify\s+it(?:'s| is)\s+you|"
    r"confirm\s+it(?:'s| is)\s+you|identity\s+verification|"
    r"automated\s+(?:queries|requests|traffic|access|activity)|suspicious\s+activity|"
    r"policy\s+violation|violat(?:ed|ing)\s+(?:our\s+|google(?:'s)?\s+)?(?:terms|policies|policy)|prohibited\s+use",
    re.IGNORECASE,
)
UNUSUAL_TRAFFIC_TEXT_PATTERN = (
    r"our\s+systems\s+have\s+detected\s+unusual\s+traffic|"
    r"unusual\s+traffic\s+from\s+your\s+computer|unusual\s+traffic|"
    r"verify\s+you(?:'re| are)\s+human|verify\s+your\s+identity|verify\s+your\s+account|"
    r"verify\s+it(?:'s| is)\s+you|confirm\s+it(?:'s| is)\s+you|identity\s+verification|"
    r"you(?:'ve| have)\s+been\s+signed\s+out|signed\s+out\s+of\s+your\s+(?:google\s+)?account|"
    r"sign\s+in\s+to\s+continue|please\s+sign\s+in\s+again|session\s+(?:has\s+)?expired|"
    r"account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|"
    r"your\s+(?:google\s+)?account\s+(?:has\s+been\s+|was\s+|is\s+)?(?:suspended|disabled|locked|restricted|flagged|deactivated|terminated)|"
    r"access\s+(?:to\s+gemini\s+)?(?:has\s+been\s+|is\s+)?(?:suspended|disabled|restricted)|"
    r"automated\s+(?:queries|requests|traffic|access|activity)|suspicious\s+activity|"
    r"too\s+many\s+requests|"
    r"you(?:'ve| have)\s+reached\s+your\s+(?:daily\s+|hourly\s+|message\s+|usage\s+)?limit|"
    r"rate\s+limit(?:\s+exceeded)?|quota\s+(?:exceeded|limit|reached)|usage\s+limit(?:\s+reached)?|"
    r"policy\s+violation|violat(?:ed|ing)\s+(?:our\s+|google(?:'s)?\s+)?(?:terms|policies|policy)|"
    r"acceptable\s+use\s+policy|terms\s+of\s+service|updated\s+(?:our\s+)?(?:terms|policies)|privacy\s+policy\s+update"
)
UNUSUAL_TRAFFIC_TEXT_RE = re.compile(UNUSUAL_TRAFFIC_TEXT_PATTERN, re.IGNORECASE)
SECURITY_OR_TOS_DIALOG_PATTERN = (
    r"\b(?:terms(?:\s+of\s+service|\s+and\s+conditions)?|tos|privacy|policy|policies|"
    r"consent|cookie(?:s)?|agree|verify|verification|captcha|recaptcha|"
    r"unusual\s+(?:traffic|activity)|suspicious|sign\s*in|signed\s*out|log\s*in|"
    r"account|suspended|disabled|locked|restricted|flagged|quota|limit|"
    r"billing|upgrade|subscribe|subscription|payment)\b"
)
SECURITY_OR_TOS_DIALOG_RE = re.compile(SECURITY_OR_TOS_DIALOG_PATTERN, re.IGNORECASE)
UNUSUAL_TRAFFIC_HUD_MESSAGE = (
    "PAUSED: Google ToS / account-safety / unusual traffic check detected — automated browser dispatch halted"
)

ALLOWLISTED_ACP_TOOLS = frozenset(
    {
        "personas_claim_delegated_task",
        "personas_claim_task",
        "personas_consult_persona",
        "personas_poll_consultation",
        "personas_report_progress",
        "personas_complete_task",
        "personas_workspace_list",
        "personas_workspace_search",
        "personas_workspace_read",
    }
)

ACP_MODELS: List[Dict[str, str]] = [
    {
        "id": "gemini-web-task",
        "modelId": "gemini-web-task",
        "name": "Gemini Browser Task (Ultra ACP)",
        "description": "Google Gemini Web Task mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-chat",
        "modelId": "gemini-web-chat",
        "name": "Gemini Browser Chat (Ultra ACP)",
        "description": "Google Gemini Web Chat mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-agent",
        "modelId": "gemini-web-agent",
        "name": "Gemini Browser Agent (Ultra ACP)",
        "description": "Google Gemini Web Agent mode bridged via real-time ACP",
    },
    {
        "id": "gemini-web-notebook",
        "modelId": "gemini-web-notebook",
        "name": "Gemini Browser Notebook (Ultra ACP)",
        "description": "Google Gemini Web Notebook / NotebookLM mode bridged via real-time ACP",
    },
]

_WRITE_LOCK = threading.Lock()


def normalize_mode(raw: Optional[str]) -> str:
    low = (raw or "").strip().lower()
    if not low:
        return "task"
    if low in ("planning", "chat", "gemini_web_chat", "gemini_chat", "gemini-web-chat"):
        return "chat"
    if low in (
        "notebooklm",
        "notebook",
        "gemini_web_notebook",
        "gemini_notebook",
        "gemini-web-notebook",
    ):
        return "notebook"
    if low in ("agent", "gemini_web_agent", "gemini_agent", "gemini-web-agent"):
        return "agent"
    if low in ("task", "tasks", "gemini_web_tasks", "gemini_tasks", "gemini-web-task", "gemini"):
        return "task"
    if "notebook" in low:
        return "notebook"
    if "agent" in low:
        return "agent"
    if "chat" in low or "planning" in low:
        return "chat"
    return "task"


def _build_model_config_option(current_model_id: str) -> Dict[str, Any]:
    return {
        "id": "model",
        "name": "Gemini Browser Surface",
        "type": "select",
        "category": "model",
        "currentValue": current_model_id,
        "options": [
            {"value": m["id"], "name": m["name"], "description": m["description"]}
            for m in ACP_MODELS
        ],
    }


def send_rpc(msg: Dict[str, Any]) -> None:
    line = json.dumps(msg, ensure_ascii=False)
    with _WRITE_LOCK:
        try:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()
        except BrokenPipeError:
            pass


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
    *,
    is_start: Optional[bool] = None,
) -> None:
    raw_status = (status or "").strip().lower()
    if raw_status == "ok":
        norm_status = "completed"
    elif raw_status == "running":
        norm_status = "in_progress"
    elif raw_status:
        norm_status = raw_status
    else:
        norm_status = "in_progress" if is_start else "completed"

    update_kind = (
        "tool_call"
        if (is_start is True or (is_start is None and norm_status == "in_progress"))
        else "tool_call_update"
    )
    emit_session_update(
        session_id,
        {
            "sessionUpdate": update_kind,
            "toolCallId": call_id,
            "title": tool_name,
            "kind": "other",
            "status": norm_status,
            "content": [{"type": "content", "content": {"type": "text", "text": detail}}]
            if detail
            else [],
        },
    )


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Fail-closed redirect blocker so loopback requests with bearer tokens never follow redirects."""

    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> Optional[urllib.request.Request]:
        raise urllib.error.HTTPError(
            req.full_url,
            code,
            f"HTTP redirect blocked on loopback client ({code})",
            headers,
            fp,
        )


_LOOPBACK_OPENER = urllib.request.build_opener(
    urllib.request.ProxyHandler({}),
    _NoRedirectHandler(),
)


def http_json(
    url: str,
    method: str = "GET",
    payload: Optional[Dict[str, Any]] = None,
    headers: Optional[Dict[str, str]] = None,
    timeout: float = 30.0,
) -> Dict[str, Any]:
    if not _is_loopback_origin(url):
        return {
            "ok": False,
            "error": f"Blocked non-loopback or invalid URL scheme: {url}",
            "security_error": True,
        }
    hdrs = {BRIDGE_HEADER[0]: BRIDGE_HEADER[1]}
    if headers:
        hdrs.update(headers)
    data = None
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    try:
        with _LOOPBACK_OPENER.open(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return json.loads(raw) if raw.strip() else {}
    except urllib.error.HTTPError as e:
        try:
            raw = e.read().decode("utf-8", errors="replace")
        except Exception:
            raw = ""
        try:
            err_json = json.loads(raw)
        except Exception:
            err_json = {"error": raw or f"HTTP {e.code}"}
        if not isinstance(err_json, dict):
            err_json = {"error": str(err_json)}
        err_json.setdefault("ok", False)
        err_json.setdefault("status_code", e.code)
        return err_json
    except (urllib.error.URLError, TimeoutError, OSError) as e:
        return {"ok": False, "error": str(e), "network_error": True}


def _origin_from_url(url: Optional[str]) -> Optional[str]:
    if not url:
        return None
    raw = url.strip()
    if not raw:
        return None
    parsed = urllib.parse.urlparse(raw)
    if parsed.scheme in ("http", "https") and parsed.netloc:
        return f"{parsed.scheme}://{parsed.netloc}"
    return None


def _normalize_workspace_path(path: Optional[str]) -> Optional[str]:
    if not path or not isinstance(path, str):
        return None
    raw = path.strip()
    if not raw:
        return None
    try:
        norm = os.path.normcase(os.path.realpath(raw))
    except Exception:
        norm = os.path.normcase(os.path.abspath(raw))
    return norm.rstrip("/\\") or norm


def _probe_gateway_healthz(origin: str, timeout: float = 0.8) -> Optional[Dict[str, Any]]:
    url = f"{origin.rstrip('/')}/healthz"
    resp = http_json(url, method="GET", timeout=timeout)
    if isinstance(resp, dict) and resp.get("ok") is True:
        return resp
    return None


def _workspace_matches(candidate_ws: Optional[str], targets: List[str]) -> bool:
    norm_cand = _normalize_workspace_path(candidate_ws)
    if not norm_cand:
        return False
    for tgt in targets:
        norm_tgt = _normalize_workspace_path(tgt)
        if norm_tgt and norm_cand == norm_tgt:
            return True
    return False


def _scan_gateway_port_pool(
    target_workspaces: List[str],
    skip_origin: Optional[str] = None,
) -> Optional[str]:
    norm_targets = [w for w in (_normalize_workspace_path(t) for t in target_workspaces) if w]
    if not norm_targets:
        return None
    skip_norm = skip_origin.rstrip("/") if skip_origin else None
    for port in GATEWAY_PORT_POOL:
        origin = f"http://127.0.0.1:{port}"
        if skip_norm and origin == skip_norm:
            continue
        hz = _probe_gateway_healthz(origin, timeout=0.4)
        if not hz:
            continue
        if _workspace_matches(hz.get("workspace_root"), norm_targets):
            return origin
    return None


def _read_gateway_base_from_cwd(cwd: Optional[str]) -> Optional[str]:
    start_dir = os.path.abspath(cwd or os.getcwd())
    cur = start_dir
    ancestor_dirs: List[str] = []
    fallback_origin: Optional[str] = None
    fallback_workspaces: List[str] = []

    for _ in range(4):
        ancestor_dirs.append(cur)
        meta_path = os.path.join(cur, ".agents", "mcp_gateway.json")
        if os.path.isfile(meta_path):
            try:
                with open(meta_path, "r", encoding="utf-8") as fh:
                    meta = json.load(fh)
                if isinstance(meta, dict):
                    meta_origin: Optional[str] = None
                    for key in ("mcp_url", "workcell_companion_url", "oauth_authorize_url"):
                        origin = _origin_from_url(meta.get(key))
                        if origin:
                            meta_origin = origin
                            break
                    if not meta_origin:
                        port = meta.get("port")
                        if isinstance(port, int) and 1 <= port <= 65535:
                            meta_origin = f"http://127.0.0.1:{port}"

                    target_ws: List[str] = []
                    if isinstance(meta.get("workspace_root"), str) and meta["workspace_root"].strip():
                        target_ws.append(meta["workspace_root"].strip())
                    target_ws.append(cur)
                    if start_dir not in target_ws:
                        target_ws.append(start_dir)

                    if meta_origin:
                        hz = _probe_gateway_healthz(meta_origin, timeout=0.8)
                        if hz is not None:
                            hz_ws = hz.get("workspace_root")
                            if not hz_ws or _workspace_matches(hz_ws, target_ws):
                                return meta_origin
                            # Live gateway on saved port belongs to a different workspace: scan pool for ours first
                            scanned = _scan_gateway_port_pool(target_ws, skip_origin=meta_origin)
                            if scanned:
                                return scanned
                            return meta_origin
                        # Saved port is dead: scan 18090..=18099 matching workspace_root before falling back
                        scanned = _scan_gateway_port_pool(target_ws, skip_origin=meta_origin)
                        if scanned:
                            return scanned
                        if fallback_origin is None:
                            fallback_origin = meta_origin
                            fallback_workspaces = target_ws
            except Exception:
                pass
        parent = os.path.dirname(cur)
        if parent == cur:
            break
        cur = parent

    # If no mcp_gateway.json was found at all, still check live gateways matching cwd/ancestors
    if fallback_origin is None:
        scanned = _scan_gateway_port_pool(ancestor_dirs)
        if scanned:
            return scanned
    return fallback_origin


class CdpUnreachableError(RuntimeError):
    """Raised when Chrome DevTools Protocol cannot be reached (e.g. connection refused)."""


class CdpTurnTimeoutError(RuntimeError):
    """Raised when a CDP Gemini turn hits its idle-stall or max-total/hard-cap timeout."""

    def __init__(
        self,
        message: str,
        *,
        timeout_kind: str = "idle_stall",
        partial_output: str = "",
        turn_num: int = 1,
    ) -> None:
        super().__init__(message)
        self.timeout_kind = timeout_kind
        self.partial_output = partial_output
        self.turn_num = turn_num


_CDP_UNREACHABLE_RE = re.compile(
    r"econnrefused|connection\s+refused|err_connection_refused|"
    r"cdp\s+unreachable|cannot\s+connect|could\s+not\s+connect|failed\s+to\s+connect|"
    r"ehostunreach|enetunreach|enotfound|econnreset|socket\s+hang\s+up|"
    r"connect_over_cdp.*(?:refused|unreachable|timed?\s*out|timeout|failed|error|closed|reset)",
    re.IGNORECASE,
)


def _is_cdp_unreachable_error(exc: BaseException) -> bool:
    if isinstance(
        exc,
        (
            CdpUnreachableError,
            ConnectionRefusedError,
            ConnectionResetError,
            ConnectionAbortedError,
        ),
    ):
        return True
    if isinstance(exc, OSError) and getattr(exc, "errno", None) in (
        errno.ECONNREFUSED,
        errno.EHOSTUNREACH,
        errno.ENETUNREACH,
        errno.ETIMEDOUT,
        errno.ECONNRESET,
    ):
        return True
    return bool(_CDP_UNREACHABLE_RE.search(str(exc)))


def _is_loopback_origin(origin: Optional[str]) -> bool:
    if not origin or not isinstance(origin, str):
        return False
    raw = origin.strip()
    if not raw:
        return False
    try:
        parsed = urllib.parse.urlparse(raw)
        _ = parsed.port  # validates numeric port if present
    except ValueError:
        return False
    if parsed.scheme not in ("http", "https"):
        return False
    if parsed.username is not None or parsed.password is not None:
        return False
    return (parsed.hostname or "").lower() in ("127.0.0.1", "localhost", "::1")


def _is_loopback_cdp_url(cdp_url: Optional[str]) -> bool:
    if not cdp_url or not isinstance(cdp_url, str):
        return False
    raw = cdp_url.strip()
    if not raw:
        return False
    try:
        parsed = urllib.parse.urlparse(raw)
        _ = parsed.port
    except ValueError:
        return False
    if parsed.scheme not in ("http", "https", "ws", "wss"):
        return False
    if parsed.username is not None or parsed.password is not None:
        return False
    return (parsed.hostname or "").lower() in ("127.0.0.1", "localhost", "::1")


def _is_extension_bridge_connected(status_resp: Any) -> bool:
    if not isinstance(status_resp, dict):
        return False
    if status_resp.get("ok") is False or status_resp.get("network_error"):
        return False
    nested = status_resp.get("bridge")
    src = nested if isinstance(nested, dict) else status_resp
    if src.get("connected") is not True:
        return False
    bridge_id = str(src.get("bridge_id") or "")
    ext_ver = str(src.get("extension_version") or "")
    if bridge_id.startswith("cdp-") or ext_ver.startswith("cdp-bridge-"):
        return False
    return True


def _find_connected_extension_relay(
    prompt_text: str,
    mcp_url: Optional[str],
    relay_url: Optional[str],
    cwd: Optional[str],
) -> Optional[str]:
    if not extract_task_id_from_prompt(prompt_text):
        return None
    relay_base = discover_gateway_base(mcp_url, relay_url, cwd)
    if not relay_base or not _is_loopback_origin(relay_base):
        return None
    clean_base = relay_base.rstrip("/")
    status_resp = http_json(
        f"{clean_base}/workcell/api/bridge/status",
        method="GET",
        timeout=2.0,
    )
    if _is_extension_bridge_connected(status_resp):
        return clean_base
    return None


def _format_cdp_unreachable_error(cdp_url: str, exc: BaseException) -> str:
    return (
        f"Chrome CDP unreachable at {cdp_url} ({exc}) and no connected Chrome extension relay was found. "
        "Chrome 136+/159 ignores --remote-debugging-port on the default profile directory; launch Chrome with "
        "a non-default --user-data-dir (e.g. --remote-debugging-port=9222 "
        "--user-data-dir=~/.local/share/ai-personas/chrome-acp-profile) or use the extension-first loopback "
        "relay on :18090 (omit --cdp-url with the AI-Personas Gemini ACP Chrome extension connected)."
    )


def _resolve_relay_timeout_secs(explicit: Optional[float] = None) -> float:
    if explicit is not None:
        val = float(explicit)
        if val > 0:
            return val
    raw = os.environ.get("AI_PERSONAS_BROWSER_RELAY_TIMEOUT_SECS")
    if raw is not None and raw.strip():
        try:
            val = float(raw.strip())
            if val > 0:
                return val
        except ValueError:
            pass
    return DEFAULT_RELAY_TIMEOUT_SECS


def discover_gateway_base(
    mcp_url: Optional[str],
    relay_url: Optional[str],
    cwd: Optional[str],
    default: Optional[str] = None,
) -> Optional[str]:
    return (
        _origin_from_url(mcp_url)
        or _origin_from_url(relay_url)
        or _read_gateway_base_from_cwd(cwd)
        or default
    )


def extract_mcp_server_config(mcp_servers: Any) -> Tuple[Optional[str], Optional[str]]:
    """Extract (mcp_url, lease_token) atomically from a single server entry, preferring `ai-personas`."""
    candidates: List[Tuple[str, Dict[str, Any]]] = []
    if isinstance(mcp_servers, list):
        for srv in mcp_servers:
            if isinstance(srv, dict):
                name = str(srv.get("name") or "").strip()
                candidates.append((name, srv))
    elif isinstance(mcp_servers, dict):
        for key, srv in mcp_servers.items():
            if isinstance(srv, dict):
                name = str(srv.get("name") or key or "").strip()
                candidates.append((name, srv))

    def _parse_entry(srv: Dict[str, Any]) -> Tuple[Optional[str], Optional[str]]:
        url_raw = srv.get("url") or srv.get("serverUrl") or srv.get("server_url")
        url = str(url_raw).strip() if isinstance(url_raw, str) and url_raw.strip() else None
        if not url or not _is_loopback_origin(url):
            return None, None
        token: Optional[str] = None
        headers = srv.get("headers")
        if isinstance(headers, dict):
            for k, v in headers.items():
                if str(k).strip().lower() == "authorization" and isinstance(v, str):
                    val = v.strip()
                    if val.lower().startswith("bearer "):
                        token = val[7:].strip() or None
                        break
        elif isinstance(headers, list):
            for h in headers:
                if isinstance(h, dict) and str(h.get("name", "")).strip().lower() == "authorization":
                    val = str(h.get("value", "")).strip()
                    if val.lower().startswith("bearer "):
                        token = val[7:].strip() or None
                        break
        return url, token

    # First pass: strictly prefer `ai-personas`
    for name, srv in candidates:
        if name.lower() == "ai-personas":
            url, token = _parse_entry(srv)
            if url:
                return url, token

    # Second pass: fallback to first server entry with a URL
    for _, srv in candidates:
        url, token = _parse_entry(srv)
        if url:
            return url, token

    return None, None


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
    if resp.get("ok") is False:
        return False, resp
    result = resp.get("result", {})
    if isinstance(result, dict) and result.get("isError"):
        return False, result
    content = result.get("content", []) if isinstance(result, dict) else []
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


def _normalize_scraped_text(text: str) -> str:
    if not text:
        return ""
    norm = html.unescape(text)
    norm = (
        norm.replace("\u201c", '"')
        .replace("\u201d", '"')
        .replace("\u201e", '"')
        .replace("\u201f", '"')
        .replace("\u2018", "'")
        .replace("\u2019", "'")
        .replace("\u00a0", " ")
        .replace("\u200b", "")
        .replace("\u200c", "")
        .replace("\u200d", "")
        .replace("\ufeff", "")
    )
    # Strip Gemini DOM code-block headers/footers rendered into innerText
    norm = re.sub(
        r"(?im)^[ \t]*(?:json|xml|html|text|plaintext|acp_call|acp-call)[ \t]*\r?\n[ \t]*copy code[ \t]*\r?\n",
        "",
        norm,
    )
    norm = re.sub(r"(?im)^[ \t]*copy code[ \t]*\r?\n?", "", norm)
    norm = re.sub(r"(?im)^[ \t]*use code with caution\.?[ \t]*\r?\n?", "", norm)
    return norm


def _clean_json_candidate(raw: str) -> str:
    cleaned = raw.strip()
    cleaned = re.sub(r"^```(?:json|xml|acp_call|acp-call)?\s*", "", cleaned, flags=re.IGNORECASE)
    cleaned = re.sub(r"\s*```$", "", cleaned).strip()
    cleaned = re.sub(
        r"(?is)^(?:json|xml|acp_call|acp-call)\s*(?:\r?\n\s*)?copy code\s*",
        "",
        cleaned,
    ).strip()
    return cleaned


def _decode_call_object(raw: str, require_allowlisted: bool = False) -> Optional[Dict[str, Any]]:
    cleaned = _clean_json_candidate(raw)
    if not cleaned:
        return None
    obj: Any = None
    try:
        obj = json.loads(cleaned)
    except Exception:
        brace = cleaned.find("{")
        if brace != -1:
            try:
                obj, _ = json.JSONDecoder().raw_decode(cleaned, brace)
            except Exception:
                return None
    if not isinstance(obj, dict):
        return None
    tool = obj.get("tool") or obj.get("name")
    if not isinstance(tool, str):
        return None
    tool = tool.strip()
    if not tool:
        return None
    if require_allowlisted and tool not in ALLOWLISTED_ACP_TOOLS:
        return None
    args = obj.get("arguments")
    if args is None:
        args = {}
    elif not isinstance(args, dict):
        return None
    return {"tool": tool, "arguments": args}


def _is_placeholder_example_call(call: Dict[str, Any]) -> bool:
    args = call.get("arguments") or {}
    for v in args.values():
        if isinstance(v, str) and v.strip() in ("...", "<full grounded result>", "<grounded result>"):
            return True
    return False


def parse_acp_calls(text: str) -> List[Dict[str, Any]]:
    if not text:
        return []
    norm = _normalize_scraped_text(text)
    out: List[Dict[str, Any]] = []
    seen = set()

    def _add(call: Optional[Dict[str, Any]], reject_placeholder: bool = False) -> None:
        if not call:
            return
        if reject_placeholder and _is_placeholder_example_call(call):
            return
        try:
            key = (call["tool"], json.dumps(call["arguments"], sort_keys=True, ensure_ascii=False))
        except Exception:
            key = (call["tool"], str(call["arguments"]))
        if key not in seen:
            seen.add(key)
            out.append(call)

    # 1. Explicit <acp_call>...</acp_call> XML tags (strictly allowlisted)
    for match in re.finditer(r"<acp_call(?:\s[^>]*)?>\s*([\s\S]*?)\s*</acp_call>", norm, re.IGNORECASE):
        _add(_decode_call_object(match.group(1), require_allowlisted=True))

    # 2. Fenced ```acp_call / ```acp-call / ```json blocks (strictly allowlisted)
    for match in re.finditer(r"```(?:acp_call|acp-call|json)\s*\r?\n([\s\S]*?)\r?\n?```", norm, re.IGNORECASE):
        _add(_decode_call_object(match.group(1), require_allowlisted=True))

    # 3. Fallback standalone JSON objects invoking allowlisted `personas_*` tools
    decoder = json.JSONDecoder()
    idx = 0
    n = len(norm)
    while idx < n:
        pos = norm.find("{", idx)
        if pos == -1:
            break
        try:
            obj, end = decoder.raw_decode(norm, pos)
            if isinstance(obj, dict):
                tool = obj.get("tool") or obj.get("name")
                if isinstance(tool, str) and tool.strip() in ALLOWLISTED_ACP_TOOLS:
                    args = obj.get("arguments")
                    if args is None or isinstance(args, dict):
                        _add(
                            {"tool": tool.strip(), "arguments": args if isinstance(args, dict) else {}},
                            reject_placeholder=True,
                        )
            idx = max(pos + 1, end)
        except Exception:
            idx = pos + 1

    return out


def strip_acp_calls(text: str) -> str:
    if not text:
        return ""
    cleaned = _normalize_scraped_text(text)
    cleaned = re.sub(
        r"<acp_call(?:\s[^>]*)?>[\s\S]*?</acp_call>",
        "",
        cleaned,
        flags=re.IGNORECASE,
    )
    cleaned = re.sub(
        r"```(?:acp_call|acp-call)\s*\r?\n[\s\S]*?\r?\n?```",
        "",
        cleaned,
        flags=re.IGNORECASE,
    )

    def _strip_json_fence(match: re.Match[str]) -> str:
        if _decode_call_object(match.group(1), require_allowlisted=True) is not None:
            return ""
        return match.group(0)

    cleaned = re.sub(
        r"```json\s*\r?\n([\s\S]*?)\r?\n?```",
        _strip_json_fence,
        cleaned,
        flags=re.IGNORECASE,
    )
    # Strip standalone allowlisted JSON call objects
    decoder = json.JSONDecoder()
    spans: List[Tuple[int, int]] = []
    idx = 0
    n = len(cleaned)
    while idx < n:
        pos = cleaned.find("{", idx)
        if pos == -1:
            break
        try:
            obj, end = decoder.raw_decode(cleaned, pos)
            if isinstance(obj, dict):
                tool = obj.get("tool") or obj.get("name")
                if (
                    isinstance(tool, str)
                    and tool.strip() in ALLOWLISTED_ACP_TOOLS
                    and (obj.get("arguments") is None or isinstance(obj.get("arguments"), dict))
                ):
                    call_obj = {
                        "tool": tool.strip(),
                        "arguments": obj.get("arguments") if isinstance(obj.get("arguments"), dict) else {},
                    }
                    if not _is_placeholder_example_call(call_obj):
                        spans.append((pos, end))
                        idx = end
                        continue
            idx = max(pos + 1, end)
        except Exception:
            idx = pos + 1
    if spans:
        parts: List[str] = []
        cursor = 0
        for s, e in spans:
            parts.append(cleaned[cursor:s])
            cursor = e
        parts.append(cleaned[cursor:])
        cleaned = "".join(parts)

    cleaned = re.sub(r"\n{3,}", "\n\n", cleaned).strip()
    return cleaned


def compute_lcp_delta(prev: str, curr: str) -> Tuple[str, str]:
    """Compute streaming delta using longest-common-prefix, handling mid-stream DOM reformatting safely."""
    if not curr or curr == prev:
        return "", prev
    if not prev:
        return curr, curr
    limit = min(len(prev), len(curr))
    lcp = 0
    while lcp < limit and prev[lcp] == curr[lcp]:
        lcp += 1
    if lcp == len(prev):
        return curr[lcp:], curr
    if lcp == len(curr):
        # Transient DOM shrink (e.g. cursor removed); keep longer baseline until real growth resumes.
        return "", prev
    # Tail reformat/cursor edit near the end of previous text -> emit true LCP suffix.
    if len(prev) - lcp <= 64:
        return curr[lcp:], curr
    # Earlier DOM mutation (e.g. code-block header stripped): locate tail anchor to avoid duplicating prefix.
    anchor_len = min(40, len(prev))
    anchor = prev[-anchor_len:]
    pos = curr.rfind(anchor)
    if pos != -1:
        delta = curr[pos + anchor_len :]
        return delta, curr
    if len(curr) > len(prev):
        return curr[len(prev) :], curr
    return "", prev


class StreamCoalescer:
    """Non-blocking background worker that coalesces & POSTs `/workcell/api/stream` updates."""

    def __init__(
        self,
        gateway_base: Optional[str],
        task_id: str,
        lease_token: Optional[str],
        cancel_event: Optional[threading.Event] = None,
    ):
        self.gateway_base = gateway_base
        self.task_id = task_id
        self.lease_token = lease_token
        self._cancel_event = cancel_event
        self._cond = threading.Condition()
        self._pending: List[Dict[str, Any]] = []
        self._closed = False
        self._thread: Optional[threading.Thread] = None
        if self.gateway_base and self.task_id.startswith("wc_"):
            self._thread = threading.Thread(
                target=self._run,
                name=f"acp-stream-{task_id[:12]}",
                daemon=True,
            )
            self._thread.start()

    def enqueue(
        self,
        delta: str,
        is_thought: bool,
        preview: str,
        reasoning: str,
        total_bytes: int,
        model_id: str,
        model_name: str,
    ) -> None:
        if not self._thread:
            return
        payload = {
            "task_id": self.task_id,
            "lease_token": self.lease_token,
            "session_update": "agent_thought_chunk" if is_thought else "agent_message_chunk",
            "delta": delta,
            "preview": preview[-1800:] if preview else None,
            "reasoning": reasoning[-1800:] if reasoning else None,
            "is_thought": is_thought,
            "stream_bytes": total_bytes,
            "model_id": model_id,
            "model_name": model_name,
            "phase": "thinking" if is_thought else "streaming",
        }
        with self._cond:
            if self._closed:
                return
            if self._pending and self._pending[-1]["is_thought"] == is_thought:
                prev_item = self._pending[-1]
                prev_item["delta"] = (prev_item.get("delta") or "") + delta
                prev_item["preview"] = payload["preview"]
                prev_item["reasoning"] = payload["reasoning"]
                prev_item["stream_bytes"] = total_bytes
                prev_item["model_id"] = model_id
                prev_item["model_name"] = model_name
            else:
                self._pending.append(payload)
                if len(self._pending) > 4:
                    # Coalesce by channel instead of silently dropping deltas
                    merged: Dict[bool, Dict[str, Any]] = {}
                    order: List[bool] = []
                    for item in self._pending:
                        ch = bool(item.get("is_thought"))
                        if ch not in merged:
                            merged[ch] = dict(item)
                            order.append(ch)
                        else:
                            merged[ch]["delta"] = (merged[ch].get("delta") or "") + (item.get("delta") or "")
                            merged[ch]["preview"] = item.get("preview") or merged[ch].get("preview")
                            merged[ch]["reasoning"] = item.get("reasoning") or merged[ch].get("reasoning")
                            merged[ch]["stream_bytes"] = item.get("stream_bytes", merged[ch].get("stream_bytes"))
                            merged[ch]["model_id"] = item.get("model_id") or merged[ch].get("model_id")
                            merged[ch]["model_name"] = item.get("model_name") or merged[ch].get("model_name")
                    self._pending = [merged[ch] for ch in order]
            self._cond.notify()

    def _run(self) -> None:
        assert self.gateway_base is not None
        url = f"{self.gateway_base}/workcell/api/stream"
        while True:
            with self._cond:
                while not self._pending and not self._closed:
                    self._cond.wait(timeout=1.0)
                if not self._pending and self._closed:
                    return
                item = self._pending.pop(0)
            try:
                resp = http_json(url, method="POST", payload=item, timeout=2.0)
                if isinstance(resp, dict) and self._cancel_event is not None:
                    st = str(resp.get("task_status") or resp.get("status") or "").strip().lower()
                    if (
                        resp.get("abort") is True
                        or resp.get("cancelled") is True
                        or st in ("cancelled", "aborted")
                        or (resp.get("ignored") is True and st in ("cancelled", "failed", "uncertain", "completed"))
                    ):
                        self._cancel_event.set()
            except Exception:
                pass

    def close(self, wait_timeout: float = 2.0) -> None:
        with self._cond:
            self._closed = True
            self._cond.notify_all()
        if self._thread and self._thread.is_alive():
            self._thread.join(timeout=wait_timeout)


_CDP_HEARTBEAT_LOCK = threading.Lock()
_CDP_HEARTBEAT_IN_FLIGHT = False


def _post_cdp_heartbeat_async(
    gateway_base: Optional[str],
    session_id: str,
    task_id: str,
    mode: str,
    phase: str,
    model_name: str,
    tab_url: Optional[str],
    stream_bytes: int,
    active_tabs: int,
    active: bool = True,
    sync: bool = False,
    signed_in_ready: Optional[bool] = None,
) -> None:
    global _CDP_HEARTBEAT_IN_FLIGHT
    if not gateway_base:
        return
    sessions = (
        [
            {
                "task_id": task_id,
                "mode": mode,
                "phase": phase,
                "model_name": model_name,
                "tab_url": tab_url,
                "stream_bytes": stream_bytes,
            }
        ]
        if active
        else []
    )
    inferred_signed_in = (
        signed_in_ready
        if signed_in_ready is not None
        else bool(
            tab_url
            and not UNUSUAL_TRAFFIC_URL_RE.search(tab_url)
            and re.match(r"^https://(?:gemini|notebooklm|notebook)\.google\.com/", tab_url, re.I)
            and phase not in ("paused_cooldown", "error", "failed")
        )
    )
    payload = {
        "transport": "cdp",
        "bridge_id": f"cdp-{session_id}",
        "browser": "Chrome CDP",
        "extension_version": f"cdp-bridge-{BRIDGE_VERSION}",
        "active_gemini_tabs": active_tabs,
        "detected_model": model_name,
        "signed_in_ready": inferred_signed_in,
        "active_sessions": sessions,
    }

    def _send_once() -> None:
        try:
            http_json(
                f"{gateway_base}/workcell/api/bridge/heartbeat",
                method="POST",
                payload=payload,
                timeout=2.0,
            )
        except Exception:
            pass

    if sync:
        _send_once()
        return

    with _CDP_HEARTBEAT_LOCK:
        if _CDP_HEARTBEAT_IN_FLIGHT:
            return
        _CDP_HEARTBEAT_IN_FLIGHT = True

    def _send_bg() -> None:
        global _CDP_HEARTBEAT_IN_FLIGHT
        try:
            _send_once()
        finally:
            with _CDP_HEARTBEAT_LOCK:
                _CDP_HEARTBEAT_IN_FLIGHT = False

    threading.Thread(target=_send_bg, daemon=True).start()


def _classify_unusual_traffic_severity(hit_text: str, cur_url: str = "") -> Tuple[str, int]:
    """Return `(severity, cooldown_secs)` matching extension 24h severe vs 6h standard classification."""
    if (cur_url and SEVERE_ACCOUNT_URL_RE.search(cur_url)) or SEVERE_ACCOUNT_SAFETY_TEXT_RE.search(
        hit_text or ""
    ):
        return "severe", UNUSUAL_TRAFFIC_SEVERE_COOLDOWN_SECS
    return "standard", UNUSUAL_TRAFFIC_COOLDOWN_SECS


def _check_google_signin_redirect(
    page: Any,
    *,
    gateway_base: Optional[str] = None,
    task_id: Optional[str] = None,
) -> None:
    url = ""
    try:
        url = page.url or ""
    except Exception:
        return
    if "accounts.google.com" in url.lower() or (url and UNUSUAL_TRAFFIC_URL_RE.search(url)):
        severity, cooldown_secs = _classify_unusual_traffic_severity(url, url)
        reason = (
            f"Google account sign-in / safety redirect detected ({severity}, {url}). "
            "Sign into Gemini in the Chrome window and retry."
        )
        if gateway_base:
            _post_bridge_cooldown(
                gateway_base,
                task_id,
                reason,
                cooldown_secs,
                severity=severity,
            )
        raise RuntimeError(reason)


def _check_unusual_traffic_or_rate_limit(page: Any, *, url_only: bool = False) -> Optional[str]:
    """Detect Google unusual-traffic, account-safety, CAPTCHA, or rate-limit walls without ever clicking or bypassing."""
    if page is None:
        return None
    try:
        if page.is_closed():
            return None
        cur_url = page.url or ""
    except Exception:
        cur_url = ""

    if cur_url and UNUSUAL_TRAFFIC_URL_RE.search(cur_url):
        return f"Google account-safety / unusual traffic URL ({cur_url})"

    if url_only:
        return None

    try:
        hit = page.evaluate(
            f"""() => {{
                const EXCLUDED = 'pre, code, user-query, #ap-browser-acp-hud, #ap-gemini-acp-hud, #ap-cdp-acp-hud';
                const TEXT_RE = new RegExp({json.dumps(UNUSUAL_TRAFFIC_TEXT_PATTERN)}, 'i');
                const INTERSTITIAL = [
                    '[role="alert"]',
                    '[role="alertdialog"]',
                    '[role="dialog"]',
                    '[role="status"]',
                    'mat-dialog-container',
                    'snack-bar-container',
                    '.mat-mdc-snack-bar-container',
                    '.cdk-overlay-pane',
                    'simple-snack-bar',
                    'response-error',
                    'model-response-error',
                    '.error-container',
                    '.error-message',
                    '.rate-limit-banner',
                    '[class*="error" i]',
                    '[class*="toast" i]',
                    '[class*="snackbar" i]',
                    '[class*="banner" i]',
                    '[class*="interstitial" i]',
                    '[class*="captcha" i]',
                    '[data-test-id*="error" i]',
                    '[data-test-id*="toast" i]',
                    '[data-test-id*="banner" i]',
                    '[data-test-id*="limit" i]'
                ].join(', ');
                const isVis = (el) => {{
                    if (!el || !el.isConnected) return false;
                    const st = window.getComputedStyle(el);
                    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                    const r = el.getBoundingClientRect();
                    return r.width > 4 && r.height > 4;
                }};
                const cleanAlertText = (el) => {{
                    try {{
                        const clone = el.cloneNode(true);
                        clone.querySelectorAll(EXCLUDED).forEach(n => n.remove());
                        return String(clone.textContent || '').replace(/\\s+/g, ' ').trim();
                    }} catch (_) {{
                        return String(el.textContent || '').replace(/\\s+/g, ' ').trim();
                    }}
                }};

                for (const frame of document.querySelectorAll('iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]')) {{
                    if (frame.closest(EXCLUDED)) continue;
                    if (isVis(frame)) return 'Google reCAPTCHA verification challenge detected';
                }}

                for (const el of document.querySelectorAll(INTERSTITIAL)) {{
                    if (el.matches(EXCLUDED) || el.closest(EXCLUDED)) continue;
                    if (
                        el.closest('.markdown') &&
                        !el.matches('[role="alert"], [role="alertdialog"], [role="dialog"], mat-dialog-container, snack-bar-container, .mat-mdc-snack-bar-container, response-error, model-response-error')
                    ) {{
                        continue;
                    }}
                    if (!isVis(el)) continue;
                    const txt = cleanAlertText(el);
                    if (!txt) continue;
                    const m = txt.match(TEXT_RE);
                    if (m) return 'Google ToS / account-safety / rate-limit notice: "' + m[0] + '"';
                }}

                // Bare interstitial page fallback when Gemini app UI is not present
                const hasAppUi = Boolean(
                    document.querySelector('div.ql-editor[contenteditable="true"], rich-textarea [contenteditable="true"], textarea.query-box-input, model-response')
                );
                if (!hasAppUi && document.body) {{
                    const bodyTxt = cleanAlertText(document.body);
                    const m = bodyTxt.match(TEXT_RE);
                    if (m) return 'Google ToS / account-safety / verification interstitial: "' + m[0] + '"';
                }}
                return null;
            }}"""
        )
        return str(hit) if hit else None
    except Exception:
        return None


def _is_sorry_captcha_or_signin_url(cur_url: str) -> bool:
    """Return True when `cur_url` is a Google /sorry, reCAPTCHA, or sign-in/account-safety page."""
    return bool(cur_url and _SORRY_CAPTCHA_OR_SIGNIN_URL_RE.search(cur_url))


def _click_stop_button_cdp(page: Any) -> None:
    """Click Gemini's Stop button if visible (never interacts with /sorry, CAPTCHAs, sign-in pages, or dialogs)."""
    if page is None:
        return
    try:
        if page.is_closed():
            return
        cur_url = page.url or ""
        if _is_sorry_captcha_or_signin_url(cur_url):
            return
        page.evaluate(
            """() => {
                const sels = ['button[aria-label*="Stop" i]', 'button[data-test-id*="stop" i]'];
                for (const s of sels) {
                    for (const btn of document.querySelectorAll(s)) {
                        if (btn.closest('#ap-cdp-acp-hud, [role="dialog"], mat-dialog-container, bard-sidenav, mat-sidenav, nav')) continue;
                        const st = window.getComputedStyle(btn);
                        const r = btn.getBoundingClientRect();
                        if (st && st.display !== 'none' && st.visibility !== 'hidden' && r.width > 4 && r.height > 4) {
                            btn.click();
                            return true;
                        }
                    }
                }
                return false;
            }"""
        )
    except Exception:
        pass


def _abort_if_unusual_traffic(
    page: Any,
    *,
    session_id: str,
    task_id: str,
    eff_mode: str,
    gateway_base: Optional[str],
    url_only: bool = False,
) -> None:
    """Detect unusual traffic / account-safety walls and abort cleanly without clicking or injecting HUD on /sorry, CAPTCHA, or sign-in pages."""
    hit = _check_unusual_traffic_or_rate_limit(page, url_only=url_only)
    if not hit:
        return
    cur_url = ""
    try:
        if page is not None and not page.is_closed():
            cur_url = page.url or ""
    except Exception:
        cur_url = ""
    severity, cooldown_secs = _classify_unusual_traffic_severity(hit, cur_url)
    on_blocked_page = _is_sorry_captcha_or_signin_url(cur_url) or ("recaptcha" in hit.lower())
    # NEVER click UI or inject Studio HUD on /sorry, CAPTCHA, or sign-in/challenge pages
    if not on_blocked_page:
        _click_stop_button_cdp(page)
        _upsert_hud(page, task_id, eff_mode, UNUSUAL_TRAFFIC_HUD_MESSAGE, active=False)
    reason = f"Google unusual traffic detected ({severity}, {cooldown_secs}s) — automated browser dispatch halted ({hit})"
    emit_text_chunk(session_id, f"{UNUSUAL_TRAFFIC_HUD_MESSAGE}\nDetail ({severity}, {cooldown_secs}s): {hit}\n", is_thought=True)
    _post_bridge_cooldown(gateway_base, task_id, reason, cooldown_secs, severity=severity)
    raise RuntimeError(reason)


def _post_bridge_cooldown(
    gateway_base: Optional[str],
    task_id: Optional[str],
    reason: str,
    cooldown_secs: int = UNUSUAL_TRAFFIC_COOLDOWN_SECS,
    severity: str = "standard",
) -> None:
    if not gateway_base:
        return
    try:
        http_json(
            f"{gateway_base}/workcell/api/bridge/cooldown",
            method="POST",
            payload={
                "cooldown_secs": cooldown_secs,
                "severity": severity,
                "reason": reason,
                "task_id": task_id,
            },
            timeout=5.0,
        )
    except Exception:
        pass


def _wait_for_hydration(
    page: Any,
    cancel_event: threading.Event,
    timeout_secs: float = 12.0,
) -> None:
    deadline = time.monotonic() + timeout_secs
    while time.monotonic() < deadline:
        if cancel_event.is_set():
            return
        _check_google_signin_redirect(page)
        if _check_unusual_traffic_or_rate_limit(page, url_only=True):
            return
        try:
            ready = page.evaluate(
                """() => {
                    if (document.readyState === 'loading') return false;
                    const isVis = (el) => {
                        if (!el || !el.isConnected) return false;
                        const st = window.getComputedStyle(el);
                        if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 12 && r.height > 12;
                    };
                    const probes = [
                        'div.ql-editor[contenteditable="true"]',
                        'rich-textarea [contenteditable="true"]',
                        'div[role="textbox"][contenteditable="true"]',
                        'textarea',
                        'button',
                        'main',
                        'bard-sidenav',
                        'mat-sidenav'
                    ];
                    for (const sel of probes) {
                        for (const el of document.querySelectorAll(sel)) {
                            if (el.closest('#ap-cdp-acp-hud')) continue;
                            if (isVis(el)) return true;
                        }
                    }
                    return false;
                }"""
            )
            if ready:
                return
        except Exception:
            pass
        cancel_event.wait(0.25)


def _upsert_hud(
    page: Any,
    task_id: str,
    mode: str,
    status: str = "Connected",
    active: bool = True,
) -> None:
    try:
        if page is None or page.is_closed():
            return
        cur_url = page.url or ""
        if _is_sorry_captcha_or_signin_url(cur_url):
            return
        page.evaluate(
            """([taskId, mode, status, active]) => {
                if (!document.body) return;
                let el = document.getElementById('ap-cdp-acp-hud');
                if (!el) {
                    el = document.createElement('div');
                    el.id = 'ap-cdp-acp-hud';
                    Object.assign(el.style, {
                        position: 'fixed', right: '16px', bottom: '16px', zIndex: '2147483640',
                        background: 'rgba(15, 20, 29, 0.92)', color: '#e6edf3',
                        border: '1px solid rgba(45, 212, 191, 0.5)', borderRadius: '12px',
                        padding: '7px 12px', fontSize: '12px', fontFamily: 'system-ui, sans-serif',
                        boxShadow: '0 8px 24px rgba(0,0,0,0.35)', pointerEvents: 'none',
                        userSelect: 'none'
                    });
                    document.body.appendChild(el);
                }
                const stLow = String(status || '').toLowerCase();
                let dot = '●';
                let border = 'rgba(45, 212, 191, 0.55)';
                if (stLow.includes('error') || stLow.includes('fail')) {
                    border = 'rgba(248, 113, 113, 0.75)';
                } else if (stLow.includes('cancel')) {
                    border = 'rgba(251, 191, 36, 0.75)';
                } else if (stLow.includes('complet')) {
                    border = 'rgba(52, 211, 153, 0.75)';
                }
                el.style.borderColor = border;
                el.dataset.apActive = active ? 'true' : 'false';
                el.dataset.apTaskId = taskId;
                el.textContent = `${dot} AI-Personas ACP (${mode}) · ${taskId} · ${status}`;
            }""",
            [task_id, mode, status, active],
        )
    except Exception:
        pass


def _ensure_sidebar_open(page: Any, cancel_event: Optional[threading.Event] = None) -> bool:
    """Ensure the Gemini left navigation sidebar is expanded."""
    try:
        already_open = page.evaluate(
            """() => {
                const isVis = (el) => {
                    if (!el || !el.isConnected) return false;
                    const st = window.getComputedStyle(el);
                    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                    const r = el.getBoundingClientRect();
                    return r.width > 8 && r.height > 8;
                };
                for (const sel of ['bard-sidenav', 'mat-sidenav', 'side-navigation', 'nav[aria-label]', 'aside']) {
                    for (const el of document.querySelectorAll(sel)) {
                        if (el.closest('#ap-cdp-acp-hud')) continue;
                        const r = el.getBoundingClientRect();
                        if (isVis(el) && r.width >= 150) {
                            // Verify it has visible navigation controls inside
                            const text = (el.innerText || '').toLowerCase();
                            if (text.includes('new chat') || text.includes('agent') || text.includes('notebook') || text.includes('gems') || text.includes('my stuff')) {
                                return true;
                            }
                        }
                    }
                }
                return false;
            }"""
        )
        if already_open:
            return True
    except Exception:
        pass

    token = f"ap_sb_{uuid.uuid4().hex[:8]}"
    try:
        found = page.evaluate(
            """(tok) => {
                const isVis = (el) => {
                    if (!el || !el.isConnected) return false;
                    const st = window.getComputedStyle(el);
                    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                    const r = el.getBoundingClientRect();
                    return r.width > 8 && r.height > 8;
                };
                const sels = [
                    'button[data-test-id*="side-nav-menu-button" i]',
                    'button[aria-label*="Main menu" i]',
                    'button[aria-label*="Open menu" i]',
                    'button[aria-label*="Expand menu" i]',
                    'button[aria-label*="Navigation menu" i]',
                    'button[aria-label*="Toggle navigation" i]',
                    'button[aria-label*="menu" i]'
                ];
                for (const sel of sels) {
                    for (const btn of document.querySelectorAll(sel)) {
                        if (btn.closest('#ap-cdp-acp-hud')) continue;
                        if (!isVis(btn) || btn.disabled || btn.getAttribute('aria-disabled') === 'true') continue;
                        const r = btn.getBoundingClientRect();
                        if (r.left > 240 || r.top > 140) continue;
                        btn.setAttribute('data-ap-click', tok);
                        return true;
                    }
                }
                return false;
            }""",
            token,
        )
        if found:
            loc = page.locator(f'[data-ap-click="{token}"]').first
            try:
                loc.click(timeout=2000)
            except Exception:
                page.evaluate(
                    """(tok) => {
                        const el = document.querySelector(`[data-ap-click="${tok}"]`);
                        if (el) el.click();
                    }""",
                    token,
                )
            finally:
                try:
                    page.evaluate(
                        """(tok) => {
                            document.querySelectorAll(`[data-ap-click="${tok}"]`).forEach(e => e.removeAttribute('data-ap-click'));
                        }""",
                        token,
                    )
                except Exception:
                    pass
            if cancel_event:
                cancel_event.wait(0.6)
            else:
                time.sleep(0.6)
            return True
    except Exception:
        pass
    return False


def _click_surface_control(
    page: Any,
    names: List[str],
    exact_first: bool = True,
    *,
    scope_selectors: Optional[List[str]] = None,
    skip_if_active: bool = False,
    allow_dialogs: bool = False,
    timeout_ms: int = 3000,
    cancel_event: Optional[threading.Event] = None,
) -> Tuple[bool, bool]:
    """
    Locate and click a Gemini/NotebookLM UI control by clean label text.

    Strips `<mat-icon>`, `.google-symbols`, and `NEW`/`BETA` badges, and strictly
    excludes `#ap-cdp-acp-hud` and chat history links `a[href*="/app/"]`.

    Returns `(found_or_handled, clicked)`.
    """
    deadline = time.monotonic() + (timeout_ms / 1000.0)
    while True:
        if cancel_event and cancel_event.is_set():
            return False, False
        try:
            if page is None or page.is_closed():
                return False, False
            if _is_sorry_captcha_or_signin_url(page.url or ""):
                return False, False
        except Exception:
            return False, False
        token = f"ap_ctl_{uuid.uuid4().hex[:8]}"
        try:
            res = page.evaluate(
                """([names, exactFirst, scopeSels, allowDialogs, tok, secDialogPattern]) => {
                    const secDialogRe = new RegExp(secDialogPattern, 'i');
                    const isVis = (el) => {
                        if (!el || !el.isConnected) return false;
                        const st = window.getComputedStyle(el);
                        if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 4 && r.height > 4;
                    };
                    const isBlockedSecurityDialog = (dlg) => {
                        if (!dlg) return false;
                        if (dlg.querySelector('iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]')) {
                            return true;
                        }
                        const dlgTxt = String(dlg.innerText || dlg.textContent || '').replace(/\\s+/g, ' ').trim();
                        return Boolean(dlgTxt && secDialogRe.test(dlgTxt));
                    };
                    const cleanText = (el) => {
                        const skipSel = 'mat-icon, .mat-icon, .google-symbols, .material-symbols-outlined, .material-symbols-rounded, .material-icons, svg, [aria-hidden="true"]';
                        const parts = [];
                        const walk = (node) => {
                            if (!node) return;
                            if (node.nodeType === Node.TEXT_NODE) {
                                const v = (node.nodeValue || '').replace(/\\s+/g, ' ').trim();
                                if (v) parts.push(v);
                                return;
                            }
                            if (node.nodeType !== Node.ELEMENT_NODE) return;
                            if (node !== el && node.matches(skipSel)) return;
                            const st = window.getComputedStyle(node);
                            if (st && (st.display === 'none' || st.visibility === 'hidden')) return;
                            for (const ch of node.childNodes) walk(ch);
                        };
                        walk(el);
                        let t = parts.join(' ').replace(/\\s+/g, ' ').trim();
                        t = t.replace(/\\b(?:NEW|BETA|PREVIEW|LABS)\\b/gi, '').replace(/\\s+/g, ' ').trim();
                        return t;
                    };
                    const isActive = (el) => {
                        const ap = (el.getAttribute('aria-pressed') || '').toLowerCase();
                        const asel = (el.getAttribute('aria-selected') || '').toLowerCase();
                        const achk = (el.getAttribute('aria-checked') || '').toLowerCase();
                        const acur = (el.getAttribute('aria-current') || '').toLowerCase();
                        if (ap === 'true' || asel === 'true' || achk === 'true' || acur === 'page' || acur === 'true') {
                            return true;
                        }
                        const cls = (el.className && typeof el.className === 'string') ? el.className.toLowerCase() : '';
                        if (/\\b(selected|is-selected|mdc-tab--active|mat-mdc-tab-active|active-mode|mode-selected)\\b/.test(cls)) {
                            return true;
                        }
                        return false;
                    };

                    const roots = [];
                    if (Array.isArray(scopeSels) && scopeSels.length) {
                        for (const s of scopeSels) {
                            for (const r of document.querySelectorAll(s)) {
                                if (!r.closest('#ap-cdp-acp-hud') && isVis(r)) roots.push(r);
                            }
                        }
                    }
                    if (!roots.length) {
                        if (Array.isArray(scopeSels) && scopeSels.length) return { found: false };
                        roots.push(document.body || document.documentElement);
                    }

                    const normTargets = names.map(n => String(n || '').replace(/\\s+/g, ' ').trim().toLowerCase()).filter(Boolean);
                    const ctrlSel = 'button, [role="button"], [role="tab"], [role="menuitem"], [role="option"], [role="radio"], a, mat-list-item, .mat-mdc-chip';
                    const candidates = [];
                    const seen = new Set();

                    for (const root of roots) {
                        for (const el of root.querySelectorAll(ctrlSel)) {
                            if (seen.has(el)) continue;
                            seen.add(el);
                            if (el.closest('#ap-cdp-acp-hud')) continue;
                            const enclosingDialog = el.closest('[role="dialog"], [role="alertdialog"], mat-dialog-container');
                            if (!allowDialogs && enclosingDialog) continue;
                            if (enclosingDialog && isBlockedSecurityDialog(enclosingDialog)) continue;
                            if (el.matches('a[href*="/app/"]') || el.closest('a[href*="/app/"]')) continue;
                            if (!isVis(el)) continue;
                            if (el.disabled || el.getAttribute('aria-disabled') === 'true') continue;
                            const label = cleanText(el);
                            const aria = (el.getAttribute('aria-label') || '').replace(/\\s+/g, ' ').trim();
                            if (secDialogRe.test(label) || secDialogRe.test(aria)) continue;
                            const labelLow = label.toLowerCase();
                            const ariaLow = aria.toLowerCase();
                            const strippedPlus = labelLow.replace(/^\\+\\s*/, '');
                            if (!labelLow && !ariaLow) continue;

                            let exactRank = -1;
                            let partialRank = -1;
                            for (let i = 0; i < normTargets.length; i++) {
                                const tgt = normTargets[i];
                                const tgtNoPlus = tgt.replace(/^\\+\\s*/, '');
                                if (
                                    labelLow === tgt ||
                                    ariaLow === tgt ||
                                    (tgtNoPlus && (strippedPlus === tgtNoPlus && (tgt.startsWith('+') ? labelLow.startsWith('+') || ariaLow.includes(tgtNoPlus) : true)))
                                ) {
                                    exactRank = i;
                                    break;
                                }
                                if (partialRank === -1 && (labelLow.includes(tgt) || ariaLow.includes(tgt))) {
                                    partialRank = i;
                                }
                            }
                            if (exactRank !== -1 || (!exactFirst && partialRank !== -1) || partialRank !== -1) {
                                candidates.push({
                                    el,
                                    exactRank,
                                    partialRank,
                                    textLen: (label || aria).length,
                                    active: isActive(el)
                                });
                            }
                        }
                    }

                    let chosen = null;
                    const exacts = candidates.filter(c => c.exactRank !== -1);
                    if (exactFirst && exacts.length) {
                        exacts.sort((a, b) => a.exactRank - b.exactRank || a.textLen - b.textLen);
                        chosen = exacts[0];
                    } else if (!exactFirst && candidates.length) {
                        candidates.sort((a, b) => {
                            const ar = a.exactRank !== -1 ? a.exactRank : (100 + a.partialRank);
                            const br = b.exactRank !== -1 ? b.exactRank : (100 + b.partialRank);
                            return ar - br || a.textLen - b.textLen;
                        });
                        chosen = candidates[0];
                    } else if (exacts.length) {
                        exacts.sort((a, b) => a.exactRank - b.exactRank || a.textLen - b.textLen);
                        chosen = exacts[0];
                    } else {
                        const partials = candidates.filter(c => c.partialRank !== -1);
                        if (partials.length) {
                            partials.sort((a, b) => a.partialRank - b.partialRank || a.textLen - b.textLen);
                            chosen = partials[0];
                        }
                    }

                    if (!chosen) return { found: false };
                    chosen.el.setAttribute('data-ap-click', tok);
                    return { found: true, active: chosen.active };
                }""",
                [names, exact_first, scope_selectors or [], allow_dialogs, token, SECURITY_OR_TOS_DIALOG_PATTERN],
            )
            if isinstance(res, dict) and res.get("found"):
                if skip_if_active and res.get("active"):
                    try:
                        page.evaluate(
                            """(tok) => {
                                document.querySelectorAll(`[data-ap-click="${tok}"]`).forEach(e => e.removeAttribute('data-ap-click'));
                            }""",
                            token,
                        )
                    except Exception:
                        pass
                    return True, False
                clicked = False
                try:
                    loc = page.locator(f'[data-ap-click="{token}"]').first
                    loc.scroll_into_view_if_needed(timeout=1500)
                    loc.click(timeout=2000)
                    clicked = True
                except Exception:
                    try:
                        page.evaluate(
                            """(tok) => {
                                const el = document.querySelector(`[data-ap-click="${tok}"]`);
                                if (el) el.click();
                            }""",
                            token,
                        )
                        clicked = True
                    except Exception:
                        clicked = False
                finally:
                    try:
                        page.evaluate(
                            """(tok) => {
                                document.querySelectorAll(`[data-ap-click="${tok}"]`).forEach(e => e.removeAttribute('data-ap-click'));
                            }""",
                            token,
                        )
                    except Exception:
                        pass
                return True, clicked
        except Exception:
            pass
        if time.monotonic() >= deadline:
            return False, False
        if cancel_event:
            cancel_event.wait(0.2)
        else:
            time.sleep(0.2)


def _find_visible_composer(
    page: Any,
    cancel_event: threading.Event,
    timeout_secs: float = 12.0,
) -> Optional[str]:
    """Poll for a visible, enabled composer input (excluding `#ap-cdp-acp-hud` and `[role="dialog"]`).
    Returns a temporary `data-ap-composer` token attribute set on the matched element."""
    deadline = time.monotonic() + timeout_secs
    while True:
        if cancel_event.is_set():
            return None
        _check_google_signin_redirect(page)
        token = f"ap_comp_{uuid.uuid4().hex[:8]}"
        try:
            found = page.evaluate(
                """(tok) => {
                    document.querySelectorAll('[data-ap-composer]').forEach(e => e.removeAttribute('data-ap-composer'));
                    const isVis = (el) => {
                        if (!el || !el.isConnected) return false;
                        const st = window.getComputedStyle(el);
                        if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 20 && r.height > 12;
                    };
                    const isEnabled = (el) => {
                        if (el.disabled || el.readOnly) return false;
                        if ((el.getAttribute('aria-disabled') || '').toLowerCase() === 'true') return false;
                        if (el.getAttribute('contenteditable') === 'false') return false;
                        return true;
                    };
                    const sels = [
                        'div.ql-editor[contenteditable="true"]',
                        'rich-textarea [contenteditable="true"]',
                        'textarea.query-box-input',
                        'textarea[aria-label*="Query" i]',
                        'textarea[aria-label*="Ask" i]',
                        'textarea[placeholder*="Ask" i]',
                        'textarea[placeholder*="Start typing" i]',
                        'div[role="textbox"][contenteditable="true"]',
                        'div[contenteditable="true"]',
                        'textarea'
                    ];
                    for (const sel of sels) {
                        for (const el of document.querySelectorAll(sel)) {
                            if (el.closest('#ap-cdp-acp-hud')) continue;
                            if (el.closest('[role="dialog"], mat-dialog-container')) continue;
                            if (!isVis(el) || !isEnabled(el)) continue;
                            el.setAttribute('data-ap-composer', tok);
                            return true;
                        }
                    }
                    return false;
                }""",
                token,
            )
            if found:
                return token
        except Exception:
            pass
        if time.monotonic() >= deadline:
            return None
        cancel_event.wait(0.25)


def _mark_composer_container(page: Any, composer_tok: str) -> Optional[str]:
    """Tag the nearest composer wrapper container around the composer for scoped Task/Chat switcher search."""
    scope_tok = f"ap_cwrap_{uuid.uuid4().hex[:8]}"
    try:
        tagged = page.evaluate(
            """([compTok, scopeTok]) => {
                document.querySelectorAll('[data-ap-composer-scope]').forEach(e => e.removeAttribute('data-ap-composer-scope'));
                const el = document.querySelector(`[data-ap-composer="${compTok}"]`);
                if (!el) return false;
                let cur = el.parentElement;
                let best = null;
                for (let depth = 0; depth < 7 && cur && cur !== document.body; depth++) {
                    const tag = (cur.tagName || '').toLowerCase();
                    const cls = (cur.className && typeof cur.className === 'string') ? cur.className.toLowerCase() : '';
                    const btns = cur.querySelectorAll('button, [role="button"], [role="tab"], [role="radio"]');
                    if (
                        tag === 'form' ||
                        tag === 'input-container' ||
                        cls.includes('input-area') ||
                        cls.includes('composer') ||
                        cls.includes('prompt-box') ||
                        btns.length >= 2
                    ) {
                        best = cur;
                        if (btns.length >= 2 && (tag === 'form' || tag === 'input-container' || cls.includes('input-area') || cls.includes('composer'))) {
                            break;
                        }
                    }
                    cur = cur.parentElement;
                }
                if (best) {
                    best.setAttribute('data-ap-composer-scope', scopeTok);
                    return true;
                }
                return false;
            }""",
            [composer_tok, scope_tok],
        )
        return f'[data-ap-composer-scope="{scope_tok}"]' if tagged else None
    except Exception:
        return None


def _dismiss_onboarding_ctas(page: Any, cancel_event: threading.Event, rounds: int = 2) -> None:
    """Dismiss ONLY safe Gemini feature onboarding banners — never clicks 'Continue' or ToS/consent/security/CAPTCHA dialogs."""
    if page is None:
        return
    try:
        if page.is_closed() or _is_sorry_captcha_or_signin_url(page.url or ""):
            return
    except Exception:
        return
    for _ in range(rounds):
        if cancel_event.is_set():
            return
        try:
            if page.is_closed() or _is_sorry_captcha_or_signin_url(page.url or ""):
                return
            has_blocked_dialog = bool(
                page.evaluate(
                    f"""() => {{
                        const secRe = new RegExp({json.dumps(SECURITY_OR_TOS_DIALOG_PATTERN)}, 'i');
                        const isVis = (el) => {{
                            if (!el || !el.isConnected) return false;
                            const st = window.getComputedStyle(el);
                            if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                            const r = el.getBoundingClientRect();
                            return r.width > 4 && r.height > 4;
                        }};
                        for (const frame of document.querySelectorAll('iframe[src*="recaptcha" i], iframe[title*="recaptcha" i]')) {{
                            if (isVis(frame)) return true;
                        }}
                        for (const dlg of document.querySelectorAll('[role="dialog"], [role="alertdialog"], mat-dialog-container')) {{
                            if (!isVis(dlg)) continue;
                            const txt = String(dlg.innerText || dlg.textContent || '').replace(/\\s+/g, ' ').trim();
                            if (txt && secRe.test(txt)) return true;
                        }}
                        return false;
                    }}"""
                )
            )
            if has_blocked_dialog:
                return
        except Exception:
            return
        found, clicked = _click_surface_control(
            page,
            ["Let's get started", "Get started", "Got it"],
            exact_first=True,
            allow_dialogs=True,
            timeout_ms=900,
            cancel_event=cancel_event,
        )
        if not (found and clicked):
            break
        cancel_event.wait(0.7)


def _extract_notebook_source_text(prompt_text: str, task_id: str) -> str:
    """Extract grounded brief context to insert as a NotebookLM pasted-text source."""
    text = (prompt_text or "").strip()
    marker = re.search(r"(?:^|\n)Task Brief:\s*\n?", text, flags=re.IGNORECASE)
    if marker:
        body = text[marker.end() :].strip()
        extras: List[str] = []
        for pat in (
            r"(Workspace files snapshot:[^\n]+)",
            r"(Expected deliverable:[^\n]+)",
        ):
            m = re.search(pat, text, flags=re.IGNORECASE)
            if m:
                extras.append(m.group(1).strip())
        header = f"AI-Personas Delegated Task Brief ({task_id})\n"
        if extras:
            header += "\n".join(extras) + "\n\n"
        source = (header + body).strip()
    else:
        source = text
    return source[:80000] if source else f"AI-Personas Task {task_id}"


def _handle_notebook_create_modal(
    page: Any, task_id: str, cancel_event: threading.Event
) -> bool:
    """Handle a Create Notebook title modal if present."""
    try:
        has_modal = page.evaluate(
            """() => {
                const isVis = (el) => {
                    if (!el || !el.isConnected) return false;
                    const st = window.getComputedStyle(el);
                    if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
                    const r = el.getBoundingClientRect();
                    return r.width > 20 && r.height > 20;
                };
                for (const dlg of document.querySelectorAll('[role="dialog"], mat-dialog-container, .cdk-overlay-pane')) {
                    if (!isVis(dlg)) continue;
                    const txt = (dlg.innerText || '').toLowerCase();
                    const inp = dlg.querySelector('input[type="text"], input:not([type]), textarea');
                    if (inp && isVis(inp) && (txt.includes('notebook') || txt.includes('title') || txt.includes('create'))) {
                        if (!txt.includes('add source') && !txt.includes('paste')) {
                            inp.setAttribute('data-ap-nb-title', '1');
                            return true;
                        }
                    }
                }
                return false;
            }"""
        )
        if not has_modal:
            return False
        title = f"AI-Personas · {task_id}"
        page.evaluate(
            """(title) => {
                const inp = document.querySelector('[data-ap-nb-title="1"]');
                if (!inp) return;
                inp.focus();
                const proto = inp.tagName === 'TEXTAREA' ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
                const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                if (setter) setter.call(inp, title);
                else inp.value = title;
                inp.dispatchEvent(new Event('input', { bubbles: true }));
                inp.dispatchEvent(new Event('change', { bubbles: true }));
                inp.removeAttribute('data-ap-nb-title');
            }""",
            title,
        )
        cancel_event.wait(0.25)
        _click_surface_control(
            page,
            ["Create", "Save"],
            exact_first=True,
            scope_selectors=['[role="dialog"]', "mat-dialog-container", ".cdk-overlay-pane"],
            allow_dialogs=True,
            timeout_ms=2500,
            cancel_event=cancel_event,
        )
        cancel_event.wait(1.0)
        return True
    except Exception:
        return False


def _handle_notebooklm_add_sources(
    page: Any,
    task_id: str,
    prompt_text: str,
    cancel_event: threading.Event,
) -> None:
    """If NotebookLM chat composer is disabled or an Add Sources dialog is open, paste the task brief as a source."""
    # Check if an enabled non-dialog composer is already ready AND no Add Sources dialog is blocking
    composer_ready = _find_visible_composer(page, cancel_event, timeout_secs=1.8)
    dialog_open = False
    try:
        dialog_open = bool(
            page.evaluate(
                """() => {
                    const isVis = (el) => {
                        if (!el || !el.isConnected) return false;
                        const st = window.getComputedStyle(el);
                        if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 40 && r.height > 40;
                    };
                    for (const dlg of document.querySelectorAll('[role="dialog"], mat-dialog-container, .cdk-overlay-pane')) {
                        if (!isVis(dlg)) continue;
                        const txt = (dlg.innerText || '').toLowerCase();
                        if (txt.includes('add source') || txt.includes('copied text') || txt.includes('paste text') || txt.includes('upload source')) {
                            return true;
                        }
                    }
                    return false;
                }"""
            )
        )
    except Exception:
        pass

    if composer_ready and not dialog_open:
        return

    if not dialog_open:
        # Try opening Add sources dialog when composer is disabled (e.g. brand-new empty notebook)
        _click_surface_control(
            page,
            ["Add sources", "Add source", "+ Add", "Upload a source"],
            exact_first=True,
            allow_dialogs=True,
            timeout_ms=2500,
            cancel_event=cancel_event,
        )
        cancel_event.wait(0.6)

    # Click "Copied text" / "Paste text" inside the Add sources overlay
    found_paste, _ = _click_surface_control(
        page,
        ["Copied text", "Paste text", "Paste copied text"],
        exact_first=True,
        scope_selectors=['[role="dialog"]', "mat-dialog-container", ".cdk-overlay-pane"],
        allow_dialogs=True,
        timeout_ms=3000,
        cancel_event=cancel_event,
    )
    if not found_paste:
        found_paste, _ = _click_surface_control(
            page,
            ["Copied text", "Paste text", "Paste copied text"],
            exact_first=False,
            allow_dialogs=True,
            timeout_ms=2000,
            cancel_event=cancel_event,
        )

    if found_paste:
        cancel_event.wait(0.5)
        source_text = _extract_notebook_source_text(prompt_text, task_id)
        filled = False
        try:
            filled = bool(
                page.evaluate(
                    """(srcText) => {
                        const isVis = (el) => {
                            if (!el || !el.isConnected) return false;
                            const st = window.getComputedStyle(el);
                            if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
                            const r = el.getBoundingClientRect();
                            return r.width > 30 && r.height > 20;
                        };
                        const scopes = document.querySelectorAll('[role="dialog"], mat-dialog-container, .cdk-overlay-pane');
                        for (const scope of scopes) {
                            if (!isVis(scope)) continue;
                            const ta = scope.querySelector('textarea, [contenteditable="true"]');
                            if (!ta || !isVis(ta)) continue;
                            ta.focus();
                            if (ta.tagName === 'TEXTAREA') {
                                const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value')?.set;
                                if (setter) setter.call(ta, srcText);
                                else ta.value = srcText;
                                ta.dispatchEvent(new InputEvent('input', { bubbles: true, data: srcText, inputType: 'insertFromPaste' }));
                                ta.dispatchEvent(new Event('change', { bubbles: true }));
                                return true;
                            }
                            ta.textContent = srcText;
                            ta.dispatchEvent(new InputEvent('input', { bubbles: true, data: srcText, inputType: 'insertFromPaste' }));
                            return true;
                        }
                        return false;
                    }""",
                    source_text,
                )
            )
        except Exception:
            filled = False

        if filled:
            cancel_event.wait(0.35)
            _click_surface_control(
                page,
                ["Insert", "Save", "Add"],
                exact_first=True,
                scope_selectors=['[role="dialog"]', "mat-dialog-container", ".cdk-overlay-pane"],
                allow_dialogs=True,
                timeout_ms=3000,
                cancel_event=cancel_event,
            )
            cancel_event.wait(1.5)

    # Dismiss any remaining Add sources modal cleanly
    for _ in range(2):
        still_open = False
        try:
            still_open = bool(
                page.evaluate(
                    """() => {
                        const isVis = (el) => {
                            if (!el || !el.isConnected) return false;
                            const st = window.getComputedStyle(el);
                            if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
                            const r = el.getBoundingClientRect();
                            return r.width > 40 && r.height > 40;
                        };
                        return Array.from(document.querySelectorAll('[role="dialog"], mat-dialog-container')).some(isVis);
                    }"""
                )
            )
        except Exception:
            pass
        if not still_open:
            break
        found_close, _ = _click_surface_control(
            page,
            ["Close", "Done", "Dismiss"],
            exact_first=True,
            scope_selectors=['[role="dialog"]', "mat-dialog-container", ".cdk-overlay-pane"],
            allow_dialogs=True,
            timeout_ms=1000,
            cancel_event=cancel_event,
        )
        if not found_close:
            try:
                page.keyboard.press("Escape")
            except Exception:
                pass
        cancel_event.wait(0.4)

    # Wait for NotebookLM chat composer to unlock and become enabled
    _find_visible_composer(page, cancel_event, timeout_secs=12.0)


def _select_surface_mode(
    context: Any,
    page: Any,
    mode: str,
    task_id: str,
    prompt_text: str,
    created_pages: List[Any],
    cancel_event: threading.Event,
) -> Any:
    """Navigate / switch to the requested Gemini surface (`task`, `chat`, `agent`, `notebook`).
    Returns the active Playwright `page` (which may switch to a popup tab for `notebook`)."""
    if mode in ("task", "chat"):
        composer_tok = _find_visible_composer(page, cancel_event, timeout_secs=10.0)
        if not composer_tok:
            _dismiss_onboarding_ctas(page, cancel_event, rounds=2)
            composer_tok = _find_visible_composer(page, cancel_event, timeout_secs=6.0)
        target_label = "Task" if mode == "task" else "Chat"
        scope_sel = _mark_composer_container(page, composer_tok) if composer_tok else None
        handled = False
        if scope_sel:
            handled, clicked = _click_surface_control(
                page,
                [target_label],
                exact_first=True,
                scope_selectors=[scope_sel],
                skip_if_active=True,
                timeout_ms=2200,
                cancel_event=cancel_event,
            )
            if handled and clicked:
                cancel_event.wait(0.5)
        if not handled:
            handled, clicked = _click_surface_control(
                page,
                [target_label],
                exact_first=True,
                scope_selectors=["input-container", ".input-area-container", "bard-mode-switcher", "form"],
                skip_if_active=True,
                timeout_ms=1800,
                cancel_event=cancel_event,
            )
            if handled and clicked:
                cancel_event.wait(0.5)
        _dismiss_onboarding_ctas(page, cancel_event, rounds=1)
        return page

    if mode == "agent":
        cur_path = ""
        try:
            cur_path = urllib.parse.urlparse(page.url or "").path or ""
        except Exception:
            cur_path = ""
        on_agent_path = bool(re.search(r"/agent\b", cur_path, re.IGNORECASE))

        # If already on /agent with prior turns, try an in-view New task / New chat reset if available
        if on_agent_path and _count_response_nodes(page) > 0:
            found_new, clicked_new = _click_surface_control(
                page,
                ["New task", "New chat", "Start new task"],
                exact_first=True,
                scope_selectors=["main", "header"],
                timeout_ms=1500,
                cancel_event=cancel_event,
            )
            if found_new and clicked_new:
                cancel_event.wait(0.8)

        # On a clean /app thread, check for composer Agent pill or Tools -> Agent option first
        selected_clean_app_agent = False
        if not on_agent_path and _count_response_nodes(page) == 0:
            composer_tok = _find_visible_composer(page, cancel_event, timeout_secs=6.0)
            scope_sel = _mark_composer_container(page, composer_tok) if composer_tok else None
            if scope_sel:
                handled_ag, clicked_ag = _click_surface_control(
                    page,
                    ["Agent", "Agent mode", "Gemini Agent"],
                    exact_first=True,
                    scope_selectors=[scope_sel],
                    skip_if_active=True,
                    timeout_ms=1200,
                    cancel_event=cancel_event,
                )
                if handled_ag:
                    selected_clean_app_agent = True
                    if clicked_ag:
                        cancel_event.wait(0.6)
                else:
                    found_tools, clicked_tools = _click_surface_control(
                        page,
                        ["Tools"],
                        exact_first=True,
                        scope_selectors=[scope_sel],
                        timeout_ms=1200,
                        cancel_event=cancel_event,
                    )
                    if found_tools and clicked_tools:
                        cancel_event.wait(0.4)
                        found_menu_ag, clicked_menu_ag = _click_surface_control(
                            page,
                            ["Agent", "Agent mode", "Gemini Agent"],
                            exact_first=True,
                            scope_selectors=['[role="menu"]', ".mat-mdc-menu-panel", ".cdk-overlay-pane"],
                            allow_dialogs=True,
                            timeout_ms=1500,
                            cancel_event=cancel_event,
                        )
                        if found_menu_ag and clicked_menu_ag:
                            selected_clean_app_agent = True
                            cancel_event.wait(0.7)
                        else:
                            try:
                                page.keyboard.press("Escape")
                            except Exception:
                                pass

        if not selected_clean_app_agent:
            _ensure_sidebar_open(page, cancel_event=cancel_event)
            found, clicked = _click_surface_control(
                page,
                ["Agent", "Gemini Agent"],
                exact_first=True,
                scope_selectors=["bard-sidenav", "mat-sidenav", "side-navigation", "nav", "aside"],
                skip_if_active=True,
                timeout_ms=3000,
                cancel_event=cancel_event,
            )
            if not found:
                found, clicked = _click_surface_control(
                    page,
                    ["Agent", "Gemini Agent"],
                    exact_first=True,
                    skip_if_active=True,
                    timeout_ms=2500,
                    cancel_event=cancel_event,
                )
            if clicked:
                cancel_event.wait(1.0)
        _dismiss_onboarding_ctas(page, cancel_event, rounds=2)
        _wait_for_hydration(page, cancel_event, timeout_secs=8.0)
        return page

    if mode == "notebook":
        pages_before = set(context.pages)
        _ensure_sidebar_open(page, cancel_event=cancel_event)
        sidebar_scopes = ["bard-sidenav", "mat-sidenav", "side-navigation", "nav", "aside"]

        found_nb, clicked_nb = _click_surface_control(
            page,
            ["+ New notebook", "New notebook", "Create new notebook"],
            exact_first=True,
            scope_selectors=sidebar_scopes,
            timeout_ms=2500,
            cancel_event=cancel_event,
        )
        if not found_nb:
            # Expand `Notebooks` accordion in sidebar and retry
            exp_found, exp_clicked = _click_surface_control(
                page,
                ["Notebooks"],
                exact_first=True,
                scope_selectors=sidebar_scopes,
                timeout_ms=2200,
                cancel_event=cancel_event,
            )
            if exp_found and exp_clicked:
                cancel_event.wait(0.8)
                found_nb, clicked_nb = _click_surface_control(
                    page,
                    ["+ New notebook", "New notebook", "Create new notebook"],
                    exact_first=True,
                    scope_selectors=sidebar_scopes,
                    timeout_ms=2500,
                    cancel_event=cancel_event,
                )

        if found_nb and clicked_nb:
            # Wait briefly to detect popup tab opening (e.g. NotebookLM in a new tab)
            popup_deadline = time.monotonic() + 3.0
            while time.monotonic() < popup_deadline:
                new_tabs = [p for p in context.pages if p not in pages_before]
                if new_tabs:
                    page = new_tabs[-1]
                    if page not in created_pages:
                        created_pages.append(page)
                    try:
                        page.wait_for_load_state("domcontentloaded", timeout=15000)
                    except Exception:
                        pass
                    break
                if "notebooklm.google.com" in (page.url or "").lower():
                    break
                cancel_event.wait(0.2)
        else:
            # Fallback: navigate directly to NotebookLM
            page.goto("https://notebooklm.google.com/", wait_until="domcontentloaded", timeout=30000)
            _wait_for_hydration(page, cancel_event, timeout_secs=10.0)
            _check_google_signin_redirect(page)
            _dismiss_onboarding_ctas(page, cancel_event, rounds=1)
            pages_before_nl = set(context.pages)
            _click_surface_control(
                page,
                ["+ Create new", "Create new", "+ New notebook", "New notebook", "Create new notebook"],
                exact_first=False,
                allow_dialogs=True,
                timeout_ms=3500,
                cancel_event=cancel_event,
            )
            cancel_event.wait(1.0)
            new_tabs = [p for p in context.pages if p not in pages_before_nl]
            if new_tabs:
                page = new_tabs[-1]
                if page not in created_pages:
                    created_pages.append(page)
                try:
                    page.wait_for_load_state("domcontentloaded", timeout=15000)
                except Exception:
                    pass

        _wait_for_hydration(page, cancel_event, timeout_secs=10.0)
        _check_google_signin_redirect(page)
        _handle_notebook_create_modal(page, task_id, cancel_event)
        _handle_notebooklm_add_sources(page, task_id, prompt_text, cancel_event)
        return page

    return page


def _detect_model_name(page: Any, mode: str) -> str:
    try:
        return str(
            page.evaluate(
                """(mode) => {
                    const isNotebookLm = (window.location.hostname || '').toLowerCase().includes('notebooklm');
                    const clean = (el) => {
                        const skipSel = 'mat-icon, .mat-icon, .google-symbols, .material-symbols-outlined, .material-symbols-rounded, svg, [aria-hidden="true"]';
                        const parts = [];
                        const walk = (node) => {
                            if (!node) return;
                            if (node.nodeType === Node.TEXT_NODE) {
                                const v = (node.nodeValue || '').replace(/\\s+/g, ' ').trim();
                                if (v) parts.push(v);
                                return;
                            }
                            if (node.nodeType !== Node.ELEMENT_NODE) return;
                            if (node !== el && node.matches(skipSel)) return;
                            for (const ch of node.childNodes) walk(ch);
                        };
                        walk(el);
                        const joined = parts.join(' ').replace(/\\s+/g, ' ').trim();
                        return joined || (el.getAttribute('aria-label') || '').replace(/\\s+/g, ' ').trim();
                    };
                    const sels = ['button[aria-label*="model" i]', '[data-test-id*="model"]', 'bard-mode-switcher button', '.logo-pill-label-container', 'input-container button[aria-haspopup="menu"]'];
                    for (const s of sels) {
                        for (const el of document.querySelectorAll(s)) {
                            if (el.closest('#ap-cdp-acp-hud, bard-sidenav, side-navigation-content, mat-sidenav, nav, aside, [role="navigation"]')) continue;
                            const t = clean(el);
                            if (t && t.length < 48 && !/more options/i.test(t) && /carbon|neon|helium|hydrogen|gemini|pro|thinking|flash|ultra|fast|3\\.|2\\.5/i.test(t)) return /gemini/i.test(t) ? t : ('Gemini · ' + t);
                        }
                    }
                    if (isNotebookLm) return 'NotebookLM · Gemini';
                    return 'Gemini Ultra · ' + mode.charAt(0).toUpperCase() + mode.slice(1);
                }""",
                mode,
            )
        )
    except Exception:
        return f"Gemini Ultra · {mode.capitalize()}"


def _fill_composer_and_send(
    page: Any,
    composer_tok: str,
    text: str,
    cancel_event: threading.Event,
) -> None:
    """Clear stale draft, insert prompt via Quill-safe DOM paste/paragraph insertion (race-free across parallel tabs), and click Send."""
    comp_loc = page.locator(f'[data-ap-composer="{composer_tok}"]').first
    try:
        comp_loc.scroll_into_view_if_needed(timeout=1500)
    except Exception:
        pass

    # Clear stale draft if any text is currently in the composer
    has_draft = False
    try:
        has_draft = bool(
            page.evaluate(
                """(tok) => {
                    const el = document.querySelector(`[data-ap-composer="${tok}"]`);
                    if (!el) return false;
                    el.focus();
                    const cur = (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') ? (el.value || '') : (el.innerText || '');
                    return cur.trim().length > 0;
                }""",
                composer_tok,
            )
        )
    except Exception:
        pass

    if has_draft:
        try:
            comp_loc.click(timeout=1500)
            comp_loc.press("ControlOrMeta+A", timeout=1500)
            comp_loc.press("Backspace", timeout=1500)
        except Exception:
            pass

    # Quill-safe DOM paste / paragraph insertion (immune to cross-tab OS keyboard focus races)
    inserted_ok = False
    try:
        inserted_ok = bool(
            page.evaluate(
                """([tok, promptText]) => {
                    const el = document.querySelector(`[data-ap-composer="${tok}"]`);
                    if (!el) return false;
                    el.focus();
                    if (el.tagName === 'TEXTAREA' || el.tagName === 'INPUT') {
                        const proto = el.tagName === 'TEXTAREA'
                            ? window.HTMLTextAreaElement.prototype
                            : window.HTMLInputElement.prototype;
                        const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                        if (setter) setter.call(el, promptText);
                        else el.value = promptText;
                        el.dispatchEvent(new InputEvent('input', { bubbles: true, data: promptText, inputType: 'insertFromPaste' }));
                        el.dispatchEvent(new Event('change', { bubbles: true }));
                        return (el.value || '').trim().length > 0;
                    }

                    // Contenteditable / Quill editor: clear any residual text safely
                    try {
                        const sel = window.getSelection();
                        const range = document.createRange();
                        range.selectNodeContents(el);
                        sel.removeAllRanges();
                        sel.addRange(range);
                    } catch (_) {}

                    // Attempt synthetic ClipboardEvent paste first (handled natively by Quill when supported)
                    let pasted = false;
                    try {
                        if (typeof DataTransfer !== 'undefined' && typeof ClipboardEvent !== 'undefined') {
                            const dt = new DataTransfer();
                            dt.setData('text/plain', promptText);
                            const ev = new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: dt });
                            el.dispatchEvent(ev);
                            const after = (el.innerText || '').trim();
                            if (after.length >= Math.min(promptText.trim().length, 20) && after.length >= promptText.trim().length * 0.7) {
                                pasted = true;
                            }
                        }
                    } catch (_) {}

                    if (!pasted) {
                        // Direct Quill-compatible <p> node construction using textContent (preserves literal <acp_call> XML!)
                        const lines = promptText.split(/\\r?\\n/);
                        const nodes = lines.map((line) => {
                            const p = document.createElement('p');
                            if (line.length === 0) {
                                p.appendChild(document.createElement('br'));
                            } else {
                                p.textContent = line;
                            }
                            return p;
                        });
                        el.replaceChildren(...nodes);
                        el.classList.remove('ql-blank');
                        try {
                            const sel = window.getSelection();
                            const range = document.createRange();
                            range.selectNodeContents(el);
                            range.collapse(false);
                            sel.removeAllRanges();
                            sel.addRange(range);
                        } catch (_) {}
                        el.dispatchEvent(new InputEvent('input', { bubbles: true, data: promptText, inputType: 'insertFromPaste' }));
                        el.dispatchEvent(new Event('change', { bubbles: true }));
                        el.dispatchEvent(new KeyboardEvent('keyup', { bubbles: true, key: ' ' }));
                    }
                    return (el.innerText || '').trim().length > 0;
                }""",
                [composer_tok, text],
            )
        )
    except Exception:
        inserted_ok = False

    if not inserted_ok:
        # Last-resort Playwright input fallback
        try:
            comp_loc.click(timeout=1500)
            page.keyboard.insert_text(text)
        except Exception as exc:
            raise RuntimeError(f"Failed to insert prompt into Gemini composer: {exc}")

    # Poll for enabled Send button up to 4.0s (excluding "Send feedback" and dialogs/HUD)
    send_deadline = time.monotonic() + 4.0
    sent = False
    while time.monotonic() < send_deadline:
        if cancel_event.is_set():
            return
        send_tok = f"ap_send_{uuid.uuid4().hex[:8]}"
        try:
            found_send = bool(
                page.evaluate(
                    """(tok) => {
                        const isVis = (el) => {
                            if (!el || !el.isConnected) return false;
                            const st = window.getComputedStyle(el);
                            if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.1 || st.pointerEvents === 'none') return false;
                            const r = el.getBoundingClientRect();
                            return r.width > 4 && r.height > 4;
                        };
                        const sels = [
                            'button[aria-label*="Send" i]',
                            'button[aria-label*="Submit" i]',
                            'button.send-button',
                            'button[data-test-id*="send" i]',
                            'button[mattooltip*="Send" i]'
                        ];
                        for (const sel of sels) {
                            for (const btn of document.querySelectorAll(sel)) {
                                if (btn.closest('#ap-cdp-acp-hud')) continue;
                                if (btn.closest('[role="dialog"], mat-dialog-container')) continue;
                                if (!isVis(btn)) continue;
                                if (btn.disabled || (btn.getAttribute('aria-disabled') || '').toLowerCase() === 'true') continue;
                                const meta = [
                                    btn.getAttribute('aria-label') || '',
                                    btn.getAttribute('title') || '',
                                    btn.getAttribute('mattooltip') || '',
                                    btn.innerText || ''
                                ].join(' ').toLowerCase();
                                if (meta.includes('feedback') || meta.includes('send to docs') || meta.includes('send to gmail')) continue;
                                btn.setAttribute('data-ap-send', tok);
                                return true;
                            }
                        }
                        return false;
                    }""",
                    send_tok,
                )
            )
            if found_send:
                try:
                    page.locator(f'[data-ap-send="{send_tok}"]').first.click(timeout=1500)
                    sent = True
                except Exception:
                    try:
                        page.evaluate(
                            """(tok) => {
                                const b = document.querySelector(`[data-ap-send="${tok}"]`);
                                if (b) b.click();
                            }""",
                            send_tok,
                        )
                        sent = True
                    except Exception:
                        sent = False
                finally:
                    try:
                        page.evaluate(
                            """(tok) => {
                                document.querySelectorAll(`[data-ap-send="${tok}"]`).forEach(e => e.removeAttribute('data-ap-send'));
                            }""",
                            send_tok,
                        )
                    except Exception:
                        pass
                if sent:
                    break
        except Exception:
            pass
        cancel_event.wait(0.15)

    if not sent:
        try:
            comp_loc.press("Enter", timeout=1500)
        except Exception:
            page.keyboard.press("Enter")


_JS_FIND_RESPONSE_NODES = """
const findResponseNodes = () => {
    const families = [
        'model-response',
        '[data-test-id*="model-response"]',
        '.to-user-message-card-content',
        '.to-user-container',
        'chat-message .message-text-content',
        'labs-tailwind-doc-viewer',
        'message-content'
    ];
    for (const sel of families) {
        let found = Array.from(document.querySelectorAll(sel));
        found = found.filter(el => !el.closest('#ap-cdp-acp-hud') && !el.closest('.from-user-container'));
        // Remove nested duplicates within the same family
        found = found.filter(el => !found.some(other => other !== el && other.contains(el)));
        if (found.length) return found;
    }
    return [];
};
"""


def _count_response_nodes(page: Any) -> int:
    try:
        return int(
            page.evaluate(
                f"""() => {{
                    {_JS_FIND_RESPONSE_NODES}
                    return findResponseNodes().length;
                }}"""
            )
        )
    except Exception:
        return 0


def _tag_baseline_response_nodes(page: Any) -> str:
    """Tag all currently rendered response nodes with a per-turn token so set-based diffing survives DOM virtualization."""
    turn_tok = f"ap_turn_{uuid.uuid4().hex[:10]}"
    try:
        page.evaluate(
            f"""(turnTok) => {{
                {_JS_FIND_RESPONSE_NODES}
                for (const node of findResponseNodes()) {{
                    node.setAttribute('data-ap-baseline-turn', turnTok);
                }}
            }}""",
            turn_tok,
        )
    except Exception:
        pass
    return turn_tok


def _scrape_turn_snapshot(page: Any, baseline: Any) -> Dict[str, Any]:
    return page.evaluate(
        f"""(baseline) => {{
            const isVis = (el) => {{
                if (!el || !el.isConnected) return false;
                const st = window.getComputedStyle(el);
                if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                const r = el.getBoundingClientRect();
                return r.width > 1 && r.height > 1;
            }};
            {_JS_FIND_RESPONSE_NODES}
            const nodes = findResponseNodes();

            const stopSels = [
                'button[aria-label*="Stop" i]',
                'button[data-test-id*="stop" i]',
                '.streaming-indicator',
                '.thinking-indicator'
            ];
            let generating = false;
            for (const s of stopSels) {{
                for (const el of document.querySelectorAll(s)) {{
                    if (el.closest('#ap-cdp-acp-hud')) continue;
                    if (isVis(el)) {{ generating = true; break; }}
                }}
                if (generating) break;
            }}

            // STRICT set-based baseline guard (or legacy integer count fallback)
            let newNodes;
            if (typeof baseline === 'string' && baseline) {{
                newNodes = nodes.filter(n => n.getAttribute('data-ap-baseline-turn') !== baseline);
            }} else {{
                const baseCount = Number(baseline) || 0;
                newNodes = nodes.length > baseCount ? nodes.slice(baseCount) : [];
            }}
            if (!newNodes.length) {{
                return {{ generating, thought: '', text: '', nodeCount: nodes.length }};
            }}

            const node = newNodes[newNodes.length - 1];
            if (!node) return {{ generating, thought: '', text: '', nodeCount: nodes.length }};

            // Auto-expand collapsed model-thoughts ONCE per response node
            if (!node.dataset.apThoughtsExpanded) {{
                const thoughtsRoot = node.querySelector('model-thoughts');
                if (thoughtsRoot) {{
                    const toggle = thoughtsRoot.querySelector(
                        'button[aria-expanded="false"], button.thoughts-header-button, button[aria-label*="thinking" i], button[aria-label*="thought" i]'
                    );
                    if (toggle && isVis(toggle)) {{
                        const expanded = (toggle.getAttribute('aria-expanded') || '').toLowerCase();
                        const lbl = ((toggle.innerText || '') + ' ' + (toggle.getAttribute('aria-label') || '')).toLowerCase();
                        if (expanded === 'false' || lbl.includes('show thinking') || lbl.includes('show thought')) {{
                            node.dataset.apThoughtsExpanded = '1';
                            try {{ toggle.click(); }} catch (_) {{}}
                        }} else {{
                            node.dataset.apThoughtsExpanded = '1';
                        }}
                    }}
                }}
            }}

            const extractCleanText = (rootEl, stripThoughts) => {{
                const removeSels = [
                    '.code-block-decoration',
                    '.copy-button',
                    'button[aria-label*="Copy" i]',
                    'button[aria-label*="Download" i]',
                    '.response-footer',
                    '.message-actions',
                    '.feedback-buttons',
                    'mat-icon',
                    '.mat-icon',
                    '.google-symbols',
                    '.material-symbols-outlined',
                    '.material-symbols-rounded',
                    'svg',
                    'script',
                    'style',
                    'noscript'
                ];
                if (stripThoughts) {{
                    removeSels.push('model-thoughts');
                }} else {{
                    removeSels.push('button.thoughts-header-button', 'button[aria-expanded]');
                }}
                const excludeSelector = removeSels.join(', ');
                const blockRe = /^(P|DIV|SECTION|ARTICLE|LI|UL|OL|H[1-6]|BLOCKQUOTE|TR|PRE|TABLE|HR|HEADER|FOOTER|MAIN|ASIDE|CODE-BLOCK|MODEL-RESPONSE|MESSAGE-CONTENT)$/;
                const walk = (node) => {{
                    if (!node) return '';
                    if (node.nodeType === Node.TEXT_NODE) return node.nodeValue || '';
                    if (node.nodeType !== Node.ELEMENT_NODE) return '';
                    if (node !== rootEl && node.matches(excludeSelector)) return '';
                    if (node.tagName === 'BR') return '\\n';
                    const st = window.getComputedStyle(node);
                    if (st && (st.display === 'none' || st.visibility === 'hidden')) return '';
                    if (!node.querySelector(excludeSelector)) {{
                        return node.innerText || '';
                    }}
                    const parts = [];
                    for (const child of node.childNodes) {{
                        const chunk = walk(child);
                        if (!chunk) continue;
                        const isBlock = child.nodeType === Node.ELEMENT_NODE && blockRe.test(child.tagName);
                        if (isBlock && parts.length && !parts[parts.length - 1].endsWith('\\n')) {{
                            parts.push('\\n');
                        }}
                        parts.push(chunk);
                        if (isBlock && !chunk.endsWith('\\n')) {{
                            parts.push('\\n');
                        }}
                    }}
                    return parts.join('');
                }};
                return walk(rootEl).replace(/\\n{{3,}}/g, '\\n\\n').trim();
            }};

            // Extract thoughts from model-thoughts container
            const thoughtNodes = Array.from(node.querySelectorAll('model-thoughts'));
            const thought = thoughtNodes
                .map(el => extractCleanText(el, false))
                .filter(Boolean)
                .join('\\n')
                .replace(/^(?:show|hide)\\s+thinking\\s*/i, '')
                .trim();

            // Scrape leaf .markdown first to prevent 2x parent+child duplication
            const pickLeafElements = (selector) => {{
                const matched = Array.from(node.querySelectorAll(selector)).filter(e => !e.closest('model-thoughts'));
                return matched.filter(e => !matched.some(other => other !== e && e.contains(other)));
            }};

            let text = '';
            const leafMd = pickLeafElements('.markdown');
            if (leafMd.length) {{
                text = leafMd.map(e => extractCleanText(e, true)).filter(Boolean).join('\\n\\n');
            }} else {{
                const fallbackSels = [
                    'message-content',
                    '.message-text-content',
                    '.to-user-message-card-content',
                    'labs-tailwind-doc-viewer',
                    '.to-user-container'
                ];
                for (const sel of fallbackSels) {{
                    const leaves = pickLeafElements(sel);
                    if (leaves.length) {{
                        text = leaves.map(e => extractCleanText(e, true)).filter(Boolean).join('\\n\\n');
                        if (text) break;
                    }}
                }}
                if (!text) {{
                    text = extractCleanText(node, true);
                }}
            }}

            if (thought && text.startsWith(thought)) {{
                text = text.slice(thought.length).trim();
            }}

            return {{ generating, thought, text, nodeCount: nodes.length }};
        }}""",
        baseline,
    )


def _is_clean_gemini_app_url(url: Optional[str]) -> bool:
    try:
        parsed = urllib.parse.urlparse(url or "")
        return (
            parsed.hostname is not None
            and parsed.hostname.lower() == "gemini.google.com"
            and bool(re.match(r"^/(?:u/\d+/)?app/?$", parsed.path or "", re.IGNORECASE))
        )
    except Exception:
        return False


def _start_fresh_chat_in_tab(page: Any, cancel_event: threading.Event) -> None:
    """Reset a reused Gemini tab in-place via 'New chat', verifying clean /app with 0 responses (fallback to /app navigation)."""
    try:
        cur_url = page.url or ""
        parsed = urllib.parse.urlparse(cur_url)
        is_gemini_host = parsed.hostname is not None and parsed.hostname.lower() == "gemini.google.com"
        off_landing = not _is_clean_gemini_app_url(cur_url)
    except Exception:
        is_gemini_host = False
        off_landing = True

    if not is_gemini_host:
        page.goto("https://gemini.google.com/app", wait_until="domcontentloaded", timeout=30000)
        _wait_for_hydration(page, cancel_event, timeout_secs=12.0)
        return

    if not off_landing and _count_response_nodes(page) == 0:
        return

    _ensure_sidebar_open(page, cancel_event=cancel_event)

    # First try direct clean /app link or aria-label="New chat" button (excluding chat history /app/<id> links)
    clicked_direct = False
    try:
        clicked_direct = bool(
            page.evaluate(
                """() => {
                    const isVis = (el) => {
                        if (!el || !el.isConnected) return false;
                        const st = window.getComputedStyle(el);
                        if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') <= 0.05) return false;
                        const r = el.getBoundingClientRect();
                        return r.width > 4 && r.height > 4;
                    };
                    const sels = [
                        'a[href="/app"]',
                        'a[href*="/u/"][href$="/app"]',
                        'button[aria-label*="new chat" i]',
                        'a[aria-label*="new chat" i]'
                    ];
                    for (const sel of sels) {
                        for (const el of document.querySelectorAll(sel)) {
                            if (el.closest('#ap-cdp-acp-hud')) continue;
                            const a = el.matches('a[href]') ? el : el.closest('a[href]');
                            if (a && /\\/app\\/[^/?#]+/i.test(a.getAttribute('href') || '')) continue;
                            if (!isVis(el) || el.disabled || el.getAttribute('aria-disabled') === 'true') continue;
                            el.click();
                            return true;
                        }
                    }
                    return false;
                }"""
            )
        )
    except Exception:
        clicked_direct = False

    clicked_any = clicked_direct
    if not clicked_any:
        found, clicked = _click_surface_control(
            page,
            ["New chat"],
            exact_first=True,
            scope_selectors=["bard-sidenav", "mat-sidenav", "side-navigation", "nav", "aside", "header"],
            timeout_ms=2500,
            cancel_event=cancel_event,
        )
        clicked_any = bool(found and clicked)

    if clicked_any:
        verify_deadline = time.monotonic() + 2.4
        while time.monotonic() < verify_deadline:
            if cancel_event.is_set():
                return
            cancel_event.wait(0.2)
            if _is_clean_gemini_app_url(page.url) and _count_response_nodes(page) == 0:
                return

    # Fallback: navigate cleanly to /app if still off-landing or prior responses remain
    if not _is_clean_gemini_app_url(page.url) or _count_response_nodes(page) > 0:
        page.goto("https://gemini.google.com/app", wait_until="domcontentloaded", timeout=30000)
        _wait_for_hydration(page, cancel_event, timeout_secs=12.0)


def _select_or_open_page(context: Any, mode: str, tab_policy: str) -> Tuple[Any, bool]:
    """Reuse an existing idle `gemini.google.com` tab in the CDP context; only call `new_page()` when none exists."""
    preferred_hosts = ("gemini.google.com",)
    fallback_hosts = ("notebooklm.google.com", "notebook.google.com") if mode == "notebook" else ()

    def _find_idle_for_hosts(hosts: Tuple[str, ...]) -> Optional[Any]:
        if not hosts:
            return None
        candidates: List[Tuple[int, Any]] = []
        for existing in reversed(list(context.pages)):
            try:
                if existing.is_closed():
                    continue
                url_raw = existing.url or ""
                url_low = url_raw.lower()
                if "accounts.google.com" in url_low or UNUSUAL_TRAFFIC_URL_RE.search(url_raw):
                    continue
                if not any(h in url_low for h in hosts):
                    continue
                is_busy = bool(
                    existing.evaluate(
                        """() => {
                            const cdpHud = document.getElementById('ap-cdp-acp-hud');
                            if (cdpHud && cdpHud.dataset && cdpHud.dataset.apActive === 'true') return true;
                            const extHud = document.getElementById('ap-gemini-acp-hud');
                            if (extHud) {
                                const txt = (extHud.innerText || '').toLowerCase();
                                if (txt && !/(standby|ready|connected|completed|cancelled|failed|error|paused)/.test(txt)) {
                                    return true;
                                }
                            }
                            const stopBtn = document.querySelector('button[aria-label*="Stop" i], button[data-test-id*="stop" i]');
                            if (stopBtn) {
                                const st = window.getComputedStyle(stopBtn);
                                const r = stopBtn.getBoundingClientRect();
                                if (st && st.display !== 'none' && st.visibility !== 'hidden' && r.width > 4 && r.height > 4) {
                                    return true;
                                }
                            }
                            return false;
                        }"""
                    )
                )
                if not is_busy:
                    # Prefer clean /app tabs over deep conversation or notebook tabs
                    priority = 1 if "/app" in url_low else 0
                    candidates.append((priority, existing))
            except Exception:
                continue
        if not candidates:
            return None
        candidates.sort(key=lambda pair: pair[0], reverse=True)
        return candidates[0][1]

    reused = _find_idle_for_hosts(preferred_hosts) or _find_idle_for_hosts(fallback_hosts)
    if reused is not None:
        return reused, False
    return context.new_page(), True


def _check_gateway_circuit_breaker_preflight(gateway_base: Optional[str]) -> None:
    """Fail fast before opening Chrome CDP if the loopback gateway circuit breaker is active."""
    if not gateway_base or not _is_loopback_origin(gateway_base):
        return
    clean_base = gateway_base.rstrip("/")
    status_resp = http_json(f"{clean_base}/workcell/api/bridge/status", method="GET", timeout=2.0)
    if not isinstance(status_resp, dict) or status_resp.get("ok") is False or status_resp.get("network_error"):
        return
    bridge_obj = status_resp.get("bridge") if isinstance(status_resp.get("bridge"), dict) else {}
    raw_until = status_resp.get("circuit_breaker_until_unix")
    if raw_until is None:
        raw_until = bridge_obj.get("circuit_breaker_until_unix")
    if isinstance(raw_until, (int, float)) and not isinstance(raw_until, bool) and raw_until > 0:
        until_secs = raw_until / 1000.0 if raw_until > 1e12 else float(raw_until)
        if until_secs > time.time():
            reason = (
                status_resp.get("circuit_breaker_reason")
                or bridge_obj.get("circuit_breaker_reason")
                or "Google unusual traffic cooldown active"
            )
            remaining = max(1, int(until_secs - time.time()))
            raise RuntimeError(
                f"Browser ACP circuit breaker is active ({remaining}s remaining): {reason}"
            )


def run_via_cdp(
    cdp_url: str,
    session_id: str,
    mode: str,
    prompt_text: str,
    mcp_url: Optional[str],
    lease_token: Optional[str],
    cancel_event: threading.Event,
    *,
    relay_url: Optional[str] = None,
    cwd: Optional[str] = None,
    tab_policy: str = "reuse",
    model_id: Optional[str] = None,
) -> Tuple[str, str]:
    """Drive a live Gemini / NotebookLM tab over Chrome DevTools Protocol (Playwright) with real-time ACP streaming."""
    if not _is_loopback_cdp_url(cdp_url):
        raise ValueError(f"Blocked non-loopback or invalid CDP URL: {cdp_url}")
    if mcp_url is not None and not _is_loopback_origin(mcp_url):
        raise ValueError(f"Blocked non-loopback or invalid MCP URL: {mcp_url}")

    eff_mode = normalize_mode(mode)
    eff_model_id = model_id or f"gemini-web-{eff_mode}"
    task_id = extract_task_id_from_prompt(prompt_text) or f"browser_{session_id[:8]}"
    gateway_base = discover_gateway_base(mcp_url, relay_url, cwd)

    # Pre-flight gateway circuit-breaker check BEFORE touching Chrome CDP
    _check_gateway_circuit_breaker_preflight(gateway_base)

    from playwright.sync_api import sync_playwright

    # Emit immediate progress so `acp.rs`'s first_progress_timeout never trips while SPA loads
    emit_text_chunk(
        session_id,
        f"Connecting to Chrome CDP ({cdp_url}) for Gemini {eff_mode} session ({task_id})…\n",
        is_thought=True,
    )
    if cancel_event.is_set():
        return "cancelled", ""

    stream_worker = StreamCoalescer(gateway_base, task_id, lease_token, cancel_event=cancel_event)
    detected_model = f"Gemini Ultra · {eff_mode.capitalize()}"
    total_bytes = 0
    final_text = ""
    prompt_sent = False
    hud_state = "Error"
    browser = None
    context = None
    page = None
    created_pages: List[Any] = []
    last_hb = 0.0

    def post_stream(delta: str, is_thought: bool, preview: str, reasoning: str) -> None:
        nonlocal total_bytes
        if not delta:
            return
        total_bytes += len(delta.encode("utf-8"))
        # Immediate stdio ACP emission
        emit_text_chunk(session_id, delta, is_thought=is_thought)
        # Non-blocking coalesced gateway mirror
        stream_worker.enqueue(
            delta=delta,
            is_thought=is_thought,
            preview=preview,
            reasoning=reasoning,
            total_bytes=total_bytes,
            model_id=eff_model_id,
            model_name=detected_model,
        )

    def maybe_heartbeat(phase: str, force: bool = False, active: bool = True, sync: bool = False) -> None:
        nonlocal last_hb
        now_t = time.monotonic()
        if not force and not sync and (now_t - last_hb) < CDP_HEARTBEAT_INTERVAL_SECS:
            return
        last_hb = now_t
        cur_url = None
        tab_count = 1
        try:
            if page is not None and not page.is_closed():
                cur_url = page.url
            if context is not None:
                tab_count = max(
                    1,
                    sum(
                        1
                        for p in context.pages
                        if not p.is_closed()
                        and (
                            "gemini.google.com" in (p.url or "").lower()
                            or "notebooklm.google.com" in (p.url or "").lower()
                        )
                    ),
                )
        except Exception:
            pass
        _post_cdp_heartbeat_async(
            gateway_base=gateway_base,
            session_id=session_id,
            task_id=task_id,
            mode=eff_mode,
            phase=phase,
            model_name=detected_model,
            tab_url=cur_url,
            stream_bytes=total_bytes,
            active_tabs=tab_count,
            active=active,
            sync=sync,
        )

    def abort_if_unusual_traffic(*, url_only: bool = False) -> None:
        nonlocal hud_state
        try:
            _abort_if_unusual_traffic(
                page,
                session_id=session_id,
                task_id=task_id,
                eff_mode=eff_mode,
                gateway_base=gateway_base,
                url_only=url_only,
            )
        except RuntimeError:
            hud_state = UNUSUAL_TRAFFIC_HUD_MESSAGE
            raise

    def run_single_turn(turn_num: int, turn_prompt: str, total_turns_label: str) -> Tuple[Optional[str], str]:
        """Submit `turn_prompt` and stream until settled. Returns `(stop_reason_if_cancelled, last_text)`."""
        nonlocal prompt_sent, final_text
        if cancel_event.is_set():
            return "cancelled", ""

        abort_if_unusual_traffic()

        # Gentle human pacing before submission (1.2-2.0s Turn 1; 2.8-4.2s Turn >= 2 <acp_result>)
        pace_secs = random.uniform(1.2, 2.0) if turn_num == 1 else random.uniform(2.8, 4.2)
        emit_text_chunk(
            session_id,
            f"Pacing {pace_secs:.2f}s before submitting turn {turn_num}/{total_turns_label}…\n",
            is_thought=True,
        )
        if cancel_event.wait(pace_secs):
            return "cancelled", ""

        abort_if_unusual_traffic()

        baseline = _tag_baseline_response_nodes(page)
        composer_tok = _find_visible_composer(page, cancel_event, timeout_secs=12.0)
        if not composer_tok:
            if cancel_event.is_set():
                return "cancelled", ""
            abort_if_unusual_traffic()
            _check_google_signin_redirect(page, gateway_base=gateway_base, task_id=task_id)
            raise RuntimeError("Gemini composer input not visible or enabled (verify signed-in Gemini tab)")

        _fill_composer_and_send(page, composer_tok, turn_prompt, cancel_event)
        if cancel_event.is_set():
            _click_stop_button_cdp(page)
            return "cancelled", ""
        prompt_sent = True
        emit_text_chunk(
            session_id,
            f"Submitted prompt to Gemini {eff_mode} (turn {turn_num}/{total_turns_label}); streaming response…\n",
            is_thought=True,
        )
        _upsert_hud(page, task_id, eff_mode, f"Streaming (turn {turn_num})", active=True)
        maybe_heartbeat("streaming", force=True)

        t0 = time.monotonic()
        effective_max_total = float(TURN_MAX_TOTAL_SECS)
        hard_cap_secs = max(effective_max_total, float(TURN_HARD_CAP_SECS))
        idle_stall_secs = float(TURN_IDLE_STALL_SECS)
        last_text = ""
        last_thought = ""
        last_change = t0
        last_traffic_dom_check = 0.0
        saw_output = False
        settled = False
        timeout_kind: Optional[str] = None
        while True:
            if cancel_event.is_set():
                _click_stop_button_cdp(page)
                return "cancelled", last_text
            if cancel_event.wait(0.25):
                _click_stop_button_cdp(page)
                return "cancelled", last_text
            now_mono = time.monotonic()
            do_dom_check = (now_mono - last_traffic_dom_check) >= 1.0
            if do_dom_check:
                last_traffic_dom_check = now_mono
            abort_if_unusual_traffic(url_only=not do_dom_check)
            maybe_heartbeat("streaming")
            try:
                snap = _scrape_turn_snapshot(page, baseline)
            except Exception:
                snap = None
            if isinstance(snap, dict):
                thought = snap.get("thought") or ""
                text = snap.get("text") or ""
                generating = bool(snap.get("generating"))

                t_delta, last_thought = compute_lcp_delta(last_thought, thought)
                if t_delta:
                    last_change = time.monotonic()
                    saw_output = True
                    post_stream(t_delta, True, last_text, last_thought)

                m_delta, last_text = compute_lcp_delta(last_text, text)
                if m_delta:
                    last_change = time.monotonic()
                    saw_output = True
                    post_stream(m_delta, False, last_text, last_thought)

                idle_secs = time.monotonic() - last_change
                if saw_output and not generating and idle_secs >= TURN_SETTLE_SECS:
                    settled = True
                    break
                if saw_output and not generating and "</acp_call>" in last_text.lower() and idle_secs >= 0.9:
                    settled = True
                    break
                if saw_output and not generating and idle_secs >= 1.3 and parse_acp_calls(last_text):
                    settled = True
                    break

            now_after = time.monotonic()
            elapsed_secs = now_after - t0
            idle_secs = now_after - last_change
            if elapsed_secs >= effective_max_total:
                if (
                    saw_output
                    and idle_secs < min(idle_stall_secs, 30.0)
                    and effective_max_total < hard_cap_secs
                ):
                    effective_max_total = min(
                        hard_cap_secs, effective_max_total + float(TURN_ACTIVE_EXTENSION_SECS)
                    )
                    emit_text_chunk(
                        session_id,
                        f"Gemini turn {turn_num} still streaming; extending deadline to {int(effective_max_total)}s…\n",
                        is_thought=True,
                    )
                    continue
                timeout_kind = "max_total"
                break
            if idle_secs >= idle_stall_secs:
                timeout_kind = "idle_stall"
                break

        if not settled and not cancel_event.is_set():
            _click_stop_button_cdp(page)
            clean_partial = strip_acp_calls(last_text)[:32000]
            limit_secs = int(effective_max_total if timeout_kind == "max_total" else idle_stall_secs)
            detail = (
                f"with partial/truncated output ({len(clean_partial)} chars)"
                if clean_partial
                else "with no response output"
            )
            raise CdpTurnTimeoutError(
                f"CDP Gemini turn {turn_num} timed out ({timeout_kind or 'timeout'}, {limit_secs}s) {detail}",
                timeout_kind=timeout_kind or "idle_stall",
                partial_output=clean_partial,
                turn_num=turn_num,
            )

        if last_text:
            final_text = last_text
        return None, last_text

    def execute_acp_calls(turn_num: int, calls: List[Dict[str, Any]]) -> Tuple[Optional[str], List[str], bool]:
        """Execute parsed `<acp_call>` items over `/mcp`. Returns `(cancelled_reason, result_blocks, task_done)`."""
        result_blocks: List[str] = []
        task_done = False
        assert mcp_url is not None
        for idx, call in enumerate(calls):
            if cancel_event.is_set():
                return "cancelled", result_blocks, task_done
            tool_name = str(call.get("tool") or "").strip()
            safe_tool_attr = html.escape(tool_name, quote=True)
            if tool_name not in ALLOWLISTED_ACP_TOOLS:
                result_blocks.append(
                    f'<acp_result tool="{safe_tool_attr}">{json.dumps({"error": f"Tool {tool_name!r} is not allowlisted"}, ensure_ascii=False)}</acp_result>'
                )
                continue
            tool_args = dict(call["arguments"])
            if tool_name == "personas_poll_consultation":
                # `personas_poll_consultation` enforces `additionalProperties: false` and forbids `task_id`
                tool_args.pop("task_id", None)
            elif task_id.startswith("wc_"):
                tool_args.setdefault("task_id", task_id)

            call_id = f"acp_call_{turn_num}_{idx}"
            emit_tool_update(
                session_id,
                call_id,
                tool_name,
                "in_progress",
                json.dumps(tool_args, ensure_ascii=False),
                is_start=True,
            )
            ok, res = call_mcp_tool(mcp_url, lease_token, tool_name, tool_args)

            # Auto-poll BOTH `personas_consult_persona` and `personas_poll_consultation` when pending
            if (
                ok
                and tool_name in ("personas_consult_persona", "personas_poll_consultation")
                and isinstance(res, dict)
                and res.get("status") == "pending"
                and res.get("consultation_id")
            ):
                cid = str(res["consultation_id"])
                poll_start = time.monotonic()
                last_keepalive = poll_start
                while (time.monotonic() - poll_start) < CONSULT_POLL_TIMEOUT_SECS:
                    if cancel_event.is_set():
                        emit_tool_update(
                            session_id,
                            call_id,
                            tool_name,
                            "failed",
                            "Consultation cancelled",
                            is_start=False,
                        )
                        return "cancelled", result_blocks, task_done
                    raw_delay_ms = res.get("poll_after_ms") if isinstance(res, dict) else None
                    try:
                        delay_secs = max(0.5, min(float(raw_delay_ms) / 1000.0, 10.0)) if raw_delay_ms else 2.5
                    except Exception:
                        delay_secs = 2.5
                    if cancel_event.wait(delay_secs):
                        emit_tool_update(
                            session_id,
                            call_id,
                            tool_name,
                            "failed",
                            "Consultation cancelled",
                            is_start=False,
                        )
                        return "cancelled", result_blocks, task_done

                    now_t = time.monotonic()
                    if (now_t - last_keepalive) >= CONSULT_KEEPALIVE_SECS:
                        last_keepalive = now_t
                        elapsed = int(now_t - poll_start)
                        emit_text_chunk(
                            session_id,
                            f"Waiting for persona consultation {cid} reply ({elapsed}s)…\n",
                            is_thought=True,
                        )
                        maybe_heartbeat("waiting_consultation", force=True)

                    p_ok, p_res = call_mcp_tool(
                        mcp_url,
                        lease_token,
                        "personas_poll_consultation",
                        {"consultation_id": cid},
                    )
                    if p_ok and isinstance(p_res, dict):
                        res = p_res
                        if p_res.get("status") in ("completed", "answered", "expired"):
                            break

                if cancel_event.is_set():
                    emit_tool_update(
                        session_id,
                        call_id,
                        tool_name,
                        "failed",
                        "Consultation cancelled",
                        is_start=False,
                    )
                    return "cancelled", result_blocks, task_done
                if isinstance(res, dict) and res.get("status") == "pending":
                    ok = False

            emit_tool_update(
                session_id,
                call_id,
                tool_name,
                "completed" if ok else "failed",
                json.dumps(res, ensure_ascii=False)[:600],
                is_start=False,
            )
            result_blocks.append(
                f'<acp_result tool="{safe_tool_attr}">{json.dumps(res, ensure_ascii=False)}</acp_result>'
            )
            if ok and tool_name == "personas_complete_task":
                task_done = True
                break
        return None, result_blocks, task_done

    with sync_playwright() as pw:
        try:
            try:
                browser = pw.chromium.connect_over_cdp(cdp_url)
            except Exception as exc:
                if _is_cdp_unreachable_error(exc) or "connect_over_cdp" in str(exc).lower():
                    raise CdpUnreachableError(
                        f"Chrome CDP unreachable at {cdp_url}: {exc}"
                    ) from exc
                raise
            if not browser.contexts:
                raise RuntimeError(
                    "Chrome CDP has no active browser context (never creating an unauthenticated incognito context; "
                    "open a signed-in Chrome window with --remote-debugging-port)"
                )
            context = browser.contexts[0]
            page, created_new = _select_or_open_page(context, eff_mode, tab_policy)
            if created_new:
                created_pages.append(page)

            if cancel_event.is_set():
                hud_state = "Cancelled"
                return "cancelled", final_text

            target_url = "https://gemini.google.com/app"
            cur_url_low = (page.url or "").lower()
            if created_new or not (
                "gemini.google.com" in cur_url_low
                or (eff_mode == "notebook" and "notebooklm.google.com" in cur_url_low)
            ):
                page.goto(target_url, wait_until="domcontentloaded", timeout=30000)

            _wait_for_hydration(page, cancel_event, timeout_secs=12.0)
            abort_if_unusual_traffic()
            _check_google_signin_redirect(page, gateway_base=gateway_base, task_id=task_id)

            if not created_new and eff_mode in ("task", "chat", "agent"):
                _start_fresh_chat_in_tab(page, cancel_event)
                abort_if_unusual_traffic()

            emit_text_chunk(
                session_id,
                f"{'Opened' if created_new else 'Reusing'} Gemini tab ({page.url}); selecting {eff_mode} surface…\n",
                is_thought=True,
            )
            maybe_heartbeat("connecting", force=True)

            if cancel_event.is_set():
                hud_state = "Cancelled"
                return "cancelled", final_text

            # Perform mode navigation/selection BEFORE injecting our HUD pill
            page = _select_surface_mode(
                context=context,
                page=page,
                mode=eff_mode,
                task_id=task_id,
                prompt_text=prompt_text,
                created_pages=created_pages,
                cancel_event=cancel_event,
            )
            if cancel_event.is_set():
                hud_state = "Cancelled"
                return "cancelled", final_text
            abort_if_unusual_traffic()

            detected_model = _detect_model_name(page, eff_mode)
            _upsert_hud(page, task_id, eff_mode, "Connected", active=True)
            emit_text_chunk(
                session_id,
                f"Gemini {eff_mode} surface ready ({detected_model}).\n",
                is_thought=True,
            )
            maybe_heartbeat("ready", force=True)

            next_prompt = prompt_text
            if eff_mode == "agent":
                cur_agent_path = ""
                try:
                    cur_agent_path = urllib.parse.urlparse(page.url or "").path or ""
                except Exception:
                    cur_agent_path = ""
                on_persistent_agent = (
                    bool(re.search(r"/agent\b", cur_agent_path, re.IGNORECASE))
                    or _count_response_nodes(page) > 0
                )
                if on_persistent_agent and ISOLATED_SESSION_BOUNDARY not in next_prompt:
                    next_prompt = f"{ISOLATED_SESSION_BOUNDARY}\n\n{next_prompt}"
            task_done = False
            needs_final_synthesis = False
            pending_synthesis_blocks: List[str] = []

            for turn in range(1, MAX_ACP_TURNS + 1):
                cancelled, last_text = run_single_turn(turn, next_prompt, str(MAX_ACP_TURNS))
                if cancelled:
                    hud_state = "Cancelled"
                    return "cancelled", final_text

                calls = parse_acp_calls(last_text)
                if not calls or not mcp_url:
                    break

                cancelled, result_blocks, task_done = execute_acp_calls(turn, calls)
                if cancelled:
                    hud_state = "Cancelled"
                    return "cancelled", final_text
                if task_done:
                    break

                if turn < MAX_ACP_TURNS:
                    next_prompt = (
                        "\n\n".join(result_blocks)
                        + "\n\nContinue your analysis. If you need more workspace evidence or persona input, "
                        "you may emit another `<acp_call>...</acp_call>` tool call; otherwise finish by calling "
                        f'`<acp_call>{{"tool":"personas_complete_task","arguments":{{"task_id":"{task_id}","summary":"<full grounded result>","artifacts":[]}}}}</acp_call>`.'
                    )
                else:
                    needs_final_synthesis = True
                    pending_synthesis_blocks = result_blocks

            # If Turn MAX_ACP_TURNS executed tool calls, run one final synthesis turn so results aren't discarded
            if needs_final_synthesis and not task_done and not cancel_event.is_set():
                synth_prompt = (
                    "\n\n".join(pending_synthesis_blocks)
                    + "\n\nFinal synthesis turn: incorporate all tool results above and produce your complete grounded answer, "
                    f'finishing with `<acp_call>{{"tool":"personas_complete_task","arguments":{{"task_id":"{task_id}","summary":"<full grounded result>","artifacts":[]}}}}</acp_call>`.'
                )
                cancelled, synth_text = run_single_turn(
                    MAX_ACP_TURNS + 1, synth_prompt, f"{MAX_ACP_TURNS}+1"
                )
                if cancelled:
                    hud_state = "Cancelled"
                    return "cancelled", final_text
                synth_calls = [
                    c for c in parse_acp_calls(synth_text) if c["tool"] == "personas_complete_task"
                ]
                if synth_calls and mcp_url:
                    cancelled, _, task_done = execute_acp_calls(MAX_ACP_TURNS + 1, synth_calls[:1])
                    if cancelled:
                        hud_state = "Cancelled"
                        return "cancelled", final_text

            # Auto-complete via `personas_complete_task` if Gemini finished with grounded text without calling it
            if not task_done and not cancel_event.is_set() and mcp_url and task_id.startswith("wc_"):
                clean_summary = strip_acp_calls(final_text)
                if clean_summary:
                    auto_call_id = "acp_call_autocomplete"
                    auto_args = {
                        "task_id": task_id,
                        "summary": clean_summary,
                        "artifacts": [],
                    }
                    emit_tool_update(
                        session_id,
                        auto_call_id,
                        "personas_complete_task",
                        "in_progress",
                        json.dumps({"task_id": task_id, "auto_complete": True}),
                        is_start=True,
                    )
                    ok, res = call_mcp_tool(mcp_url, lease_token, "personas_complete_task", auto_args)
                    emit_tool_update(
                        session_id,
                        auto_call_id,
                        "personas_complete_task",
                        "completed" if ok else "failed",
                        json.dumps(res, ensure_ascii=False)[:600],
                        is_start=False,
                    )

            hud_state = "Cancelled" if cancel_event.is_set() else "Completed"
            return ("cancelled" if cancel_event.is_set() else "end_turn"), final_text
        finally:
            stream_worker.close(wait_timeout=2.0)
            if browser is not None:
                _upsert_hud(page, task_id, eff_mode, hud_state, active=False)
                maybe_heartbeat(hud_state.lower(), force=True, active=False, sync=True)

            should_close_created = tab_policy == "close" or (
                not prompt_sent
                and hud_state != "Completed"
                and not hud_state.startswith("PAUSED:")
            )
            if should_close_created and context is not None:
                for p in reversed(created_pages):
                    try:
                        if not p.is_closed() and len(context.pages) > 1:
                            p.close()
                    except Exception:
                        pass

            if browser is not None:
                try:
                    browser.close()
                except Exception:
                    pass


def run_via_extension_relay(
    relay_base: str,
    session_id: str,
    prompt_text: str,
    cancel_event: threading.Event,
    *,
    timeout_secs: Optional[float] = None,
) -> Tuple[str, str]:
    """Stream real-time ACP updates produced by the Chrome MV3 Extension via the loopback gateway event ring."""
    if not _is_loopback_origin(relay_base):
        raise ValueError(f"Blocked non-loopback or invalid Extension Relay URL: {relay_base}")
    task_id = extract_task_id_from_prompt(prompt_text)
    if not task_id:
        raise RuntimeError(
            "Relay mode requires a delegated task_id (wc_*) in the prompt; pass --cdp-url for direct browser control."
        )

    effective_timeout = _resolve_relay_timeout_secs(timeout_secs)

    # Emit immediate progress so `acp.rs`'s first_progress_timeout never trips while waiting on extension
    emit_text_chunk(
        session_id,
        f"Connected to Browser-ACP Extension Relay ({relay_base}) for {task_id}; awaiting extension session…\n",
        is_thought=True,
    )

    after_seq = 0
    collected: List[str] = []
    active_tool_ids: Dict[str, List[str]] = {}
    consecutive_errors = 0
    start = time.monotonic()

    while time.monotonic() - start < effective_timeout:
        if cancel_event.is_set():
            return "cancelled", "".join(collected)
        qs = urllib.parse.urlencode({"task_id": task_id, "after_seq": after_seq})
        try:
            resp = http_json(f"{relay_base}/workcell/api/bridge/events?{qs}", method="GET", timeout=10.0)
        except Exception as exc:
            resp = {"ok": False, "error": str(exc), "network_error": True}

        if resp.get("ok") is False or resp.get("network_error"):
            status_code = resp.get("status_code")
            if (
                not resp.get("network_error")
                and isinstance(status_code, int)
                and status_code in (401, 403, 404)
            ):
                raise RuntimeError(
                    f"Extension relay fatal HTTP {status_code}: {resp.get('error', 'request rejected')}"
                )
            consecutive_errors += 1
            if consecutive_errors in (4, 20):
                emit_text_chunk(
                    session_id,
                    f"Extension Relay poll transient error ({resp.get('error', 'unreachable')}); retrying…\n",
                    is_thought=True,
                )
            remaining = effective_timeout - (time.monotonic() - start)
            if remaining <= 0:
                break
            backoff = min(2.0, 0.25 * consecutive_errors, remaining)
            if cancel_event.wait(backoff):
                return "cancelled", "".join(collected)
            continue

        consecutive_errors = 0
        events = resp.get("events") or []
        pending_cb_reason: Optional[str] = None
        for ev in events:
            if not isinstance(ev, dict):
                continue
            raw_seq = ev.get("seq", after_seq)
            if isinstance(raw_seq, (int, float)) and not isinstance(raw_seq, bool):
                ev_seq = int(raw_seq)
            else:
                ev_seq = after_seq
            after_seq = max(after_seq, ev_seq)
            kind = str(ev.get("session_update") or "").strip()
            txt = str(ev.get("text") or "")
            tool_name = str(ev.get("tool_name") or "mcp_tool").strip() or "mcp_tool"
            payload = ev.get("payload") if isinstance(ev.get("payload"), dict) else {}
            explicit_cid = (
                ev.get("tool_call_id")
                or ev.get("call_id")
                or payload.get("tool_call_id")
                or payload.get("call_id")
            )

            if kind == "session_claimed":
                emit_text_chunk(
                    session_id,
                    txt or f"Chrome Extension claimed task {task_id}.\n",
                    is_thought=True,
                )
            elif kind == "agent_thought_chunk":
                emit_text_chunk(session_id, txt, is_thought=True)
            elif kind == "agent_message_chunk":
                collected.append(txt)
                emit_text_chunk(session_id, txt, is_thought=False)
            elif kind == "tool_call":
                call_id = str(explicit_cid) if explicit_cid else f"ext_call_{ev_seq}"
                active_tool_ids.setdefault(tool_name, []).append(call_id)
                emit_tool_update(
                    session_id,
                    call_id,
                    tool_name,
                    ev.get("status") or "in_progress",
                    txt,
                    is_start=True,
                )
            elif kind == "tool_call_update":
                if explicit_cid:
                    call_id = str(explicit_cid)
                else:
                    queue = active_tool_ids.get(tool_name)
                    call_id = queue.pop(0) if queue else f"ext_call_{ev_seq}"
                emit_tool_update(
                    session_id,
                    call_id,
                    tool_name,
                    ev.get("status") or "completed",
                    txt,
                    is_start=False,
                )
            elif kind == "circuit_breaker_triggered":
                cb_reason = txt or str(
                    payload.get("reason")
                    or "Google unusual traffic / circuit breaker triggered"
                )
                emit_text_chunk(
                    session_id,
                    f"{UNUSUAL_TRAFFIC_HUD_MESSAGE}\nDetail: {cb_reason}\n",
                    is_thought=True,
                )
                pending_cb_reason = cb_reason
            elif kind == "task_failover":
                target_surface = str(payload.get("execution_surface") or "").strip()
                failover_msg = txt or str(
                    payload.get("failover_reason")
                    or (
                        f"Browser ACP task failed over to {target_surface}"
                        if target_surface
                        else "Browser ACP task failed over to fallback CLI ACP surface"
                    )
                )
                emit_text_chunk(session_id, f"{failover_msg}\n", is_thought=True)
                if not collected:
                    collected.append(failover_msg)
                return "end_turn", "".join(collected)
            elif kind == "task_completed":
                queue = active_tool_ids.get(tool_name)
                if queue:
                    emit_tool_update(
                        session_id,
                        queue.pop(0),
                        tool_name,
                        "completed",
                        txt[:600],
                        is_start=False,
                    )
                if txt and not collected:
                    emit_text_chunk(session_id, txt, is_thought=False)
                    collected.append(txt)
                return "end_turn", "".join(collected)
            elif kind == "task_cancelled":
                return "cancelled", "".join(collected)
            elif kind == "task_failed":
                raise RuntimeError(txt or "Browser ACP task failed")

        if pending_cb_reason is not None:
            raise RuntimeError(
                pending_cb_reason
                if "circuit breaker" in pending_cb_reason.lower()
                else f"Browser ACP circuit breaker triggered: {pending_cb_reason}"
            )

        remaining = effective_timeout - (time.monotonic() - start)
        if remaining <= 0:
            break
        if cancel_event.wait(min(0.25, remaining)):
            return "cancelled", "".join(collected)

    if cancel_event.is_set():
        return "cancelled", "".join(collected)
    raise RuntimeError(
        f"Extension relay timed out waiting for browser task completion "
        f"(task_id={task_id}, timeout={effective_timeout:g}s)"
    )


class BrowserAcpServer:
    def __init__(
        self,
        cdp_url: Optional[str],
        relay_url: Optional[str],
        default_mode: str,
        tab_policy: str = "reuse",
        relay_timeout_secs: Optional[float] = None,
    ):
        if cdp_url is not None and str(cdp_url).strip():
            if not _is_loopback_cdp_url(str(cdp_url).strip()):
                raise ValueError(f"Blocked non-loopback or invalid --cdp-url: {cdp_url}")
            cdp_url = str(cdp_url).strip()
        else:
            cdp_url = None
        if relay_url is not None and str(relay_url).strip():
            if not _is_loopback_origin(str(relay_url).strip()):
                raise ValueError(f"Blocked non-loopback or invalid --relay-url: {relay_url}")
            relay_url = str(relay_url).strip()
        else:
            relay_url = None
        self.cdp_url = cdp_url
        self.relay_url = relay_url
        self.default_mode = normalize_mode(default_mode)
        self.tab_policy = tab_policy if tab_policy in ("keep", "close", "reuse") else "reuse"
        self.relay_timeout_secs = relay_timeout_secs
        self.sessions: Dict[str, Dict[str, Any]] = {}
        self._lock = threading.Lock()
        self._workers: List[threading.Thread] = []
        # Hard-locked global max_concurrent = 1 across ALL sessions
        self._active_prompt_sid: Optional[str] = None
        # Lock-free shutdown flag & copy-on-write cancel event snapshot (safe inside POSIX signal handlers)
        self.shutdown_event = threading.Event()
        self._cancel_events: Tuple[threading.Event, ...] = ()

    def request_shutdown_lockfree(self) -> None:
        """Signal-safe lock-free shutdown trigger: NEVER acquires self._lock."""
        self.shutdown_event.set()
        for ev in self._cancel_events:
            try:
                ev.set()
            except Exception:
                pass

    def cancel_all(self) -> None:
        self.shutdown_event.set()
        with self._lock:
            events = [sess["cancel"] for sess in self.sessions.values()]
        for ev in events:
            ev.set()

    def join_workers(self, timeout: Optional[float] = None) -> None:
        with self._lock:
            workers = list(self._workers)
        deadline = (time.monotonic() + timeout) if timeout is not None else None
        for t in workers:
            if not t.is_alive():
                continue
            rem = None if deadline is None else max(0.0, deadline - time.monotonic())
            t.join(timeout=rem)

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
                        "version": BRIDGE_VERSION,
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
            mcp_url, lease_token = extract_mcp_server_config(params.get("mcpServers"))
            default_model = f"gemini-web-{self.default_mode}"
            with self._lock:
                self.sessions[sid] = {
                    "cwd": params.get("cwd") or os.getcwd(),
                    "mcp_url": mcp_url,
                    "lease_token": lease_token,
                    "model_id": default_model,
                    "mode": self.default_mode,
                    "config": {},
                    "cancel": threading.Event(),
                    "busy": False,
                }
            send_result(
                req_id,
                {
                    "sessionId": sid,
                    "configOptions": [_build_model_config_option(default_model)],
                    "models": {
                        "currentModelId": default_model,
                        "availableModels": ACP_MODELS,
                    },
                },
            )
            return

        if method in ("session/set_config_option", "session/set_model"):
            sid = params.get("sessionId")
            with self._lock:
                sess = self.sessions.get(sid)
                if not sess:
                    send_error(req_id, -32602, f"unknown sessionId: {sid}")
                    return
                config_id = params.get("configId") if "configId" in params else params.get("config_id")
                if method == "session/set_model" or config_id in (None, "", "model"):
                    raw_val = params.get("value") or params.get("modelId") or params.get("model_id") or sess["model_id"]
                    val_str = str(raw_val).strip()
                    new_mode = normalize_mode(val_str)
                    if val_str.lower() in ("task", "tasks", "chat", "planning", "agent", "notebook", "notebooklm"):
                        sess["model_id"] = f"gemini-web-{new_mode}"
                    else:
                        sess["model_id"] = val_str or sess["model_id"]
                    sess["mode"] = new_mode
                else:
                    sess["config"][str(config_id)] = params.get("value")
                cur_model = sess["model_id"]
            send_result(
                req_id,
                {
                    "configOptions": [_build_model_config_option(cur_model)],
                    "models": {
                        "currentModelId": cur_model,
                        "availableModels": ACP_MODELS,
                    },
                },
            )
            return

        if method == "session/cancel":
            sid = params.get("sessionId")
            with self._lock:
                sess = self.sessions.get(sid)
                if sess:
                    sess["cancel"].set()
            if req_id is not None:
                send_result(req_id, {"cancelled": True})
            return

        if method == "session/prompt":
            sid = params.get("sessionId")
            with self._lock:
                sess = self.sessions.get(sid)
                if not sess:
                    send_error(req_id, -32602, f"unknown sessionId: {sid}")
                    return
                if sess.get("busy"):
                    send_error(req_id, -32603, f"session {sid} already has an active prompt")
                    return
                if self._active_prompt_sid is not None or any(
                    s.get("busy") for s in self.sessions.values()
                ):
                    other_sid = self._active_prompt_sid or "another session"
                    send_error(
                        req_id,
                        -32603,
                        f"Browser ACP hard-locked max_concurrent=1: session {other_sid} already has an active prompt",
                    )
                    return
                # Allocate a fresh cancel event per prompt invocation to avoid races with prior cancel
                cancel_ev = threading.Event()
                if self.shutdown_event.is_set():
                    cancel_ev.set()
                sess["cancel"] = cancel_ev
                sess["busy"] = True
                self._active_prompt_sid = sid
                self._cancel_events = tuple(s["cancel"] for s in self.sessions.values())
                snap_mode = sess["mode"]
                snap_model_id = sess["model_id"]
                snap_mcp_url = sess.get("mcp_url")
                snap_lease_token = sess.get("lease_token")
                snap_cwd = sess.get("cwd")

            blocks = params.get("prompt") or []
            prompt_text = "\n".join(
                b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text"
            )

            def _worker() -> None:
                try:
                    if self.cdp_url:
                        try:
                            stop_reason, _ = run_via_cdp(
                                self.cdp_url,
                                sid,
                                snap_mode,
                                prompt_text,
                                snap_mcp_url,
                                snap_lease_token,
                                cancel_ev,
                                relay_url=self.relay_url,
                                cwd=snap_cwd,
                                tab_policy=self.tab_policy,
                                model_id=snap_model_id,
                            )
                        except Exception as cdp_exc:
                            if cancel_ev.is_set() or not _is_cdp_unreachable_error(cdp_exc):
                                raise
                            fallback_relay = _find_connected_extension_relay(
                                prompt_text=prompt_text,
                                mcp_url=snap_mcp_url,
                                relay_url=self.relay_url,
                                cwd=snap_cwd,
                            )
                            if fallback_relay is not None:
                                emit_text_chunk(
                                    sid,
                                    f"Chrome CDP unreachable; falling back to connected Chrome extension relay on {fallback_relay}\n",
                                    is_thought=True,
                                )
                                stop_reason, _ = run_via_extension_relay(
                                    fallback_relay,
                                    sid,
                                    prompt_text,
                                    cancel_ev,
                                    timeout_secs=self.relay_timeout_secs,
                                )
                            else:
                                raise RuntimeError(
                                    _format_cdp_unreachable_error(self.cdp_url, cdp_exc)
                                ) from cdp_exc
                    else:
                        relay_base = discover_gateway_base(
                            snap_mcp_url,
                            self.relay_url,
                            snap_cwd,
                            default="http://127.0.0.1:18090",
                        )
                        assert relay_base is not None
                        stop_reason, _ = run_via_extension_relay(
                            relay_base,
                            sid,
                            prompt_text,
                            cancel_ev,
                            timeout_secs=self.relay_timeout_secs,
                        )
                    send_result(
                        req_id,
                        {
                            "stopReason": stop_reason,
                            "_meta": {"model": snap_model_id, "mode": snap_mode},
                        },
                    )
                except Exception as exc:
                    if cancel_ev.is_set():
                        send_result(
                            req_id,
                            {
                                "stopReason": "cancelled",
                                "_meta": {"model": snap_model_id, "mode": snap_mode},
                            },
                        )
                    else:
                        # Use JSON-RPC -32603 (Internal Error), never -32000 (provider-auth failover)
                        send_error(req_id, -32603, f"Browser ACP error: {exc}")
                finally:
                    with self._lock:
                        s = self.sessions.get(sid)
                        if s:
                            s["busy"] = False
                        if self._active_prompt_sid == sid:
                            self._active_prompt_sid = None
                        self._cancel_events = tuple(
                            item["cancel"] for item in self.sessions.values() if item.get("busy")
                        )

            t = threading.Thread(target=_worker, name=f"acp-prompt-{sid[:12]}", daemon=True)
            with self._lock:
                self._workers = [w for w in self._workers if w.is_alive()]
                self._workers.append(t)
            t.start()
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
        help="Default Gemini browser surface mode (task, chat, planning, agent, notebook, notebooklm)",
    )
    parser.add_argument(
        "--tab-policy",
        default=os.environ.get("AI_PERSONAS_BROWSER_TAB_POLICY", "reuse"),
        choices=["keep", "close", "reuse"],
        help="CDP browser tab lifecycle policy: reuse (default), keep, or close",
    )
    parser.add_argument(
        "--relay-timeout-secs",
        type=float,
        default=None,
        help=(
            "Timeout in seconds for Extension Relay task completion "
            "(default: AI_PERSONAS_BROWSER_RELAY_TIMEOUT_SECS or 1200.0)"
        ),
    )
    args = parser.parse_args()

    server = BrowserAcpServer(
        cdp_url=args.cdp_url,
        relay_url=args.relay_url,
        default_mode=normalize_mode(args.mode),
        tab_policy=args.tab_policy,
        relay_timeout_secs=args.relay_timeout_secs,
    )

    wake_r: Optional[int] = None
    wake_w: Optional[int] = None
    try:
        wake_r, wake_w = os.pipe()
        os.set_blocking(wake_r, False)
        os.set_blocking(wake_w, False)
    except Exception:
        if wake_r is not None:
            try:
                os.close(wake_r)
            except OSError:
                pass
        if wake_w is not None:
            try:
                os.close(wake_w)
            except OSError:
                pass
        wake_r, wake_w = None, None

    def _handle_sig(_signum: int, _frame: Any) -> None:
        # Strictly lock-free inside signal handler to avoid self._lock re-entrancy deadlocks
        server.request_shutdown_lockfree()
        if wake_w is not None:
            try:
                os.write(wake_w, b"x")
            except OSError:
                pass

    for sig in (signal.SIGTERM, signal.SIGINT):
        try:
            signal.signal(sig, _handle_sig)
        except Exception:
            pass

    try:
        stdin_fd: Optional[int] = None
        if wake_r is not None:
            try:
                stdin_fd = sys.stdin.fileno()
                # Probe selectability on stdin_fd
                select.select([stdin_fd, wake_r], [], [], 0.0)
            except Exception:
                stdin_fd = None

        if stdin_fd is not None and wake_r is not None:
            buf = b""
            while not server.shutdown_event.is_set():
                try:
                    readable, _, _ = select.select([stdin_fd, wake_r], [], [], 0.5)
                except InterruptedError:
                    continue
                if wake_r in readable or server.shutdown_event.is_set():
                    break
                if stdin_fd in readable:
                    try:
                        chunk = os.read(stdin_fd, 65536)
                    except InterruptedError:
                        continue
                    except OSError:
                        break
                    if not chunk:
                        break
                    buf += chunk
                    while b"\n" in buf:
                        raw_bytes, buf = buf.split(b"\n", 1)
                        line = raw_bytes.decode("utf-8", errors="replace").strip()
                        if not line:
                            continue
                        try:
                            msg = json.loads(line)
                        except Exception:
                            continue
                        if isinstance(msg, dict) and "method" in msg:
                            server.handle_request(msg)
            if buf.strip() and not server.shutdown_event.is_set():
                try:
                    msg = json.loads(buf.decode("utf-8", errors="replace").strip())
                    if isinstance(msg, dict) and "method" in msg:
                        server.handle_request(msg)
                except Exception:
                    pass
        else:
            for raw_line in sys.stdin:
                if server.shutdown_event.is_set():
                    break
                line = raw_line.strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except Exception:
                    continue
                if isinstance(msg, dict) and "method" in msg:
                    server.handle_request(msg)
    finally:
        server.cancel_all()
        server.join_workers(timeout=10.0)
        for fd in (wake_r, wake_w):
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
