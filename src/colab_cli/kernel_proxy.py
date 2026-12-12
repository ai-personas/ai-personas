#!/usr/bin/env python3
"""Authenticated loopback HTTP-to-Colab-Kernel streaming proxy.

Listens strictly on loopback (127.0.0.1) and forwards OpenAI-compatible HTTP
requests (including live token-by-token text/event-stream SSE responses and
binary-safe JSON payloads) to an inference server bound to 127.0.0.1:<remote_port>
inside a Google Colab VM via Jupyter kernel WebSocket execution.

Maintains a thread-safe pool of 1..max_kernels Jupyter kernels on the remote
Colab runtime (creating secondary kernels via POST /api/kernels when allowed,
falling back gracefully to 1 kernel if rejected), automatically refreshes
expiring Colab runtime proxy tokens, and falls back to `colab exec` subprocess
streaming if internal `colab_cli` APIs change across package versions.
"""

from __future__ import annotations

import argparse
import base64
import codecs
import concurrent.futures
import datetime
import hmac
import ipaddress
import json
import logging
import math
import os
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Callable, Dict, List, Optional, Tuple

META_PREFIX = "__AP_HTTP_META__:"
CHUNK_PREFIX = "__AP_HTTP_CHUNK__:"
END_MARKER = "__AP_HTTP_END__"
ERR_PREFIX = "__AP_HTTP_ERR__:"
HEARTBEAT_MARKER = "__AP_HTTP_PING__"
HEARTBEAT_INTERVAL_SECS = 15.0
SSE_KEEPALIVE_BYTES = b": keep-alive\n\n"

DEFAULT_REMOTE_KEY_FILE = "/tmp/ai-personas-colab/server.key"
DEFAULT_IDLE_TIMEOUT_SECS = 900.0
MIN_IDLE_TIMEOUT_SECS = 30.0
MAX_IDLE_TIMEOUT_SECS = 3600.0
DEFAULT_EXEC_TIMEOUT_SECS = 1860.0
MIN_EXEC_TIMEOUT_SECS = 30.0
MAX_EXEC_TIMEOUT_SECS = 7200.0
MAX_REQUEST_BODY_BYTES = 64 * 1024 * 1024  # 64 MiB safety cap
MAX_STREAM_LINE_BYTES = 4 * 1024 * 1024  # 4 MiB defensive stdout line buffer cap
MAX_CACHED_MODELS_BYTES = 512 * 1024  # 512 KiB cap for cached /v1/models JSON
SUBPROCESS_STDERR_CAP_BYTES = 64 * 1024
TOKEN_REFRESH_MARGIN_SECS = 300.0
HEALTH_BUSY_WAIT_SECS = 1.5
MODELS_BUSY_WAIT_SECS = 8.0
COLD_START_PROBE_WAIT_SECS = 15.0
PROBE_REMOTE_TIMEOUT_SECS = 10.0
PROBE_KERNEL_TIMEOUT_SECS = 15.0
REQUEST_READ_TIMEOUT_SECS = 120.0
DEFAULT_WS_REQUEST_TIMEOUT_SECS = "15"

# Ensure jupyter_kernel_client reads a 15s connect/handshake timeout instead of
# its 10s default (and avoids 45s x 3 = 135s cold-start hangs) before importing
# colab_cli / jupyter_kernel_client.
if not os.environ.get("REQUEST_TIMEOUT", "").strip():
    os.environ["REQUEST_TIMEOUT"] = DEFAULT_WS_REQUEST_TIMEOUT_SECS

HOP_BY_HOP_HEADERS = frozenset(
    {
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailers",
        "transfer-encoding",
        "upgrade",
    }
)

LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})

# Optional google-colab-cli SDK imports (with version-tolerant fallback).
_HAS_COLAB_SDK = False
_ColabStateCls: Any = None
_AuthProviderCls: Any = None
_ColabRuntimeCls: Any = None

try:
    try:
        from colab_cli.common import State as _ImportedState
    except ImportError:
        from colab_cli.state import State as _ImportedState  # type: ignore[attr-defined]
    from colab_cli.auth import AuthProvider as _ImportedAuthProvider
    from colab_cli.runtime import ColabRuntime as _ImportedColabRuntime

    _ColabStateCls = _ImportedState
    _AuthProviderCls = _ImportedAuthProvider
    _ColabRuntimeCls = _ImportedColabRuntime
    _HAS_COLAB_SDK = True
except Exception:
    _HAS_COLAB_SDK = False


_SECRET_PATTERNS: Tuple[Tuple[re.Pattern[str], str], ...] = (
    # Query parameters: ?token=..., &token=..., ?colab-runtime-proxy-token=..., etc.
    (
        re.compile(
            r"([?&](?:access_token|refresh_token|id_token|proxy_token|hf_token|"
            r"(?:x-)?colab-runtime-proxy-token|x-goog-colab-token|token)=)"
            r"(?!\[REDACTED\])([^&\s\"'\\<>)\]]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Colab runtime proxy / auth token headers (quoted JSON, dict, or tuple/list repr).
    (
        re.compile(
            r"((?:\\?[\"'])?(?:(?:X-)?Colab-Runtime-Proxy-Token|X-Goog-Colab-Token)"
            r"(?:\\?[\"'])?\s*[:=,]\s*)(\\?[\"'])(?!\[REDACTED\])([^\"'\r\n]+?)(\2)",
            re.IGNORECASE,
        ),
        r"\1\2[REDACTED]\4",
    ),
    # Colab runtime proxy / auth token headers (unquoted or truncated-quote values).
    (
        re.compile(
            r"((?:\\?[\"'])?(?:(?:X-)?Colab-Runtime-Proxy-Token|X-Goog-Colab-Token)"
            r"(?:\\?[\"'])?\s*[:=,]\s*(?:\\?[\"'])?)"
            r"(?!\[REDACTED\])(?!(?:None|null|true|false)(?![^\"'\\\s,;}\])>&]))"
            r"([^\"'\\\s,;}\])>&]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Authorization: Bearer <token>
    (
        re.compile(
            r"((?:\\?[\"'])?Authorization(?:\\?[\"'])?\s*[:=]\s*(?:\\?[\"'])?Bearer\s+)"
            r"(?!\[REDACTED\])([^\"'\\\s,;}\])>]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Standalone Bearer <token> (preserving prose like "Missing or invalid Bearer API key").
    (
        re.compile(
            r"(\bBearer\s+)(?!\[REDACTED\])"
            r"(?!(?:API|key|keys|token|tokens|auth|authentication|authorization|"
            r"header|headers|credential|credentials|scheme)"
            r"(?![A-Za-z0-9_~+/=:%-]|\.[A-Za-z0-9]))"
            r"([A-Za-z0-9._~+/=:%-]{3,})",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Quoted values for JSON / dict / kwarg token fields: "token": "...", 'token': '...', etc.
    (
        re.compile(
            r"((?:(?:\\?[\"'])?(?:access_token|refresh_token|id_token|proxy_token|hf_token|token)"
            r"(?:\\?[\"'])?)\s*[:=]\s*)(\\?[\"'])(?!\[REDACTED\])([^\"'\r\n]+?)(\2)",
            re.IGNORECASE,
        ),
        r"\1\2[REDACTED]\4",
    ),
    # Quoted keys with unquoted values: "token": <val>, 'token': <val>.
    (
        re.compile(
            r"(\\?[\"'](?:access_token|refresh_token|id_token|proxy_token|hf_token|token)"
            r"\\?[\"']\s*[:=]\s*)(?!\[REDACTED\])"
            r"(?!(?:None|null|true|false)(?![^\"'\\\s,;}\])>&]))"
            r"([^\"'\\\s,;}\])>&]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Unquoted named token fields with ':' or '='.
    (
        re.compile(
            r"(\b(?:access_token|refresh_token|id_token|proxy_token|hf_token)\s*[:=]\s*)"
            r"(?!\[REDACTED\])(?!(?:None|null|true|false)(?![^\"'\\\s,;}\])>&]))"
            r"([^\"'\\\s,;}\])>&]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Unquoted token=<val> assignment.
    (
        re.compile(
            r"(\btoken\s*=\s*)(?!\[REDACTED\])"
            r"(?!(?:None|null|true|false)(?![^\"'\\\s,;}\])>&]))"
            r"([^\"'\\\s,;}\])>&]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Raw Google OAuth access tokens and Hugging Face tokens without key labels.
    (
        re.compile(r"\bya29\.[A-Za-z0-9._-]{10,}"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\bhf_[A-Za-z0-9]{10,}\b"),
        "[REDACTED]",
    ),
)


def _redact_secrets(text: str) -> str:
    """Redact proxy tokens, OAuth tokens, HF tokens, and Bearer credentials."""
    if not text:
        return text
    out = str(text)
    for pattern, repl in _SECRET_PATTERNS:
        out = pattern.sub(repl, out)
    return out


def _sanitize_idle_timeout(
    value: Any, default: float = DEFAULT_IDLE_TIMEOUT_SECS
) -> float:
    """Clamp idle timeout to finite values in [30.0, 3600.0], defaulting to 900.0."""
    try:
        num = float(value)
    except (TypeError, ValueError):
        return default
    if not math.isfinite(num):
        return default
    return max(MIN_IDLE_TIMEOUT_SECS, min(MAX_IDLE_TIMEOUT_SECS, num))


def _sanitize_exec_timeout(
    value: Any, default: float = DEFAULT_EXEC_TIMEOUT_SECS
) -> float:
    """Clamp per-request exec timeout to finite values in [30.0, 7200.0], defaulting to 1860.0."""
    try:
        num = float(value)
    except (TypeError, ValueError):
        return default
    if not math.isfinite(num):
        return default
    return max(MIN_EXEC_TIMEOUT_SECS, min(MAX_EXEC_TIMEOUT_SECS, num))


def _is_pid_alive(ppid: int, initial_ppid: Optional[int] = None) -> bool:
    """Return True while `ppid` is still alive, False once it has exited."""
    if ppid <= 1:
        return True
    if os.name == "nt":
        try:
            import ctypes

            PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
            STILL_ACTIVE = 259
            ERROR_ACCESS_DENIED = 5
            kernel32 = ctypes.windll.kernel32
            handle = kernel32.OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION, False, int(ppid)
            )
            if not handle:
                return kernel32.GetLastError() == ERROR_ACCESS_DENIED
            try:
                exit_code = ctypes.c_ulong(0)
                if kernel32.GetExitCodeProcess(handle, ctypes.byref(exit_code)):
                    return exit_code.value == STILL_ACTIVE
                return False
            finally:
                kernel32.CloseHandle(handle)
        except Exception:
            return True
    if initial_ppid is not None and ppid == initial_ppid:
        try:
            if os.getppid() == 1:
                return False
        except Exception:
            pass
    try:
        os.kill(ppid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False


def _session_auto_stop_enabled(local_key_file: str) -> bool:
    """Return True only if sibling session.json still records auto_stop_on_exit: true."""
    try:
        state_dir = os.path.dirname(os.path.abspath(local_key_file))
        session_path = os.path.join(state_dir, "session.json")
        with open(session_path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        return isinstance(data, dict) and data.get("auto_stop_on_exit") is True
    except Exception:
        return False


def _is_benign_teardown_attr_error(exc: Optional[BaseException]) -> bool:
    """Detect benign jupyter_kernel_client teardown AttributeErrors caused by
    half-initialized KernelClient (`_manager`) or already-closed sockets (`sock`)."""
    if not isinstance(exc, AttributeError):
        return False
    msg = str(exc)
    return (
        "'_manager'" in msg
        or "has no attribute '_manager'" in msg
        or "has no attribute 'sock'" in msg
        or "'sock'" in msg
    )


class _RedactingLogFilter(logging.Filter):
    """Redacts secrets from LogRecord messages, args, tracebacks, and stacks,
    and suppresses noisy benign KernelClient teardown AttributeErrors."""

    def filter(self, record: logging.LogRecord) -> bool:
        if (
            record.exc_info
            and isinstance(record.exc_info, tuple)
            and len(record.exc_info) >= 2
            and _is_benign_teardown_attr_error(record.exc_info[1])
        ):
            return False
        try:
            msg = record.getMessage()
        except Exception:
            msg = str(record.msg)
        if (
            "Error stopping kernel client" in msg
            or "Failed to stop the kernel client" in msg
        ):
            exc_blob = record.exc_text or ""
            if not exc_blob and record.exc_info:
                try:
                    exc_blob = logging.Formatter().formatException(record.exc_info)
                except Exception:
                    exc_blob = ""
            if "'_manager'" in exc_blob or "has no attribute 'sock'" in exc_blob:
                return False
        record.msg = _redact_secrets(msg)
        record.args = None
        if record.exc_info and not record.exc_text:
            try:
                record.exc_text = _redact_secrets(
                    logging.Formatter().formatException(record.exc_info)
                )
            except Exception:
                pass
        elif record.exc_text:
            record.exc_text = _redact_secrets(record.exc_text)
        if record.stack_info:
            record.stack_info = _redact_secrets(str(record.stack_info))
        return True


class _RedactingLogFormatter(logging.Formatter):
    """Wraps a logging.Formatter so formatted log output never leaks secrets."""

    def __init__(self, inner: Optional[logging.Formatter] = None) -> None:
        super().__init__()
        self._inner = inner or logging.Formatter("%(message)s")

    def format(self, record: logging.LogRecord) -> str:
        return _redact_secrets(self._inner.format(record))


_LOGGING_REDACTION_INSTALLED = False
_SAFE_TEARDOWN_INSTALLED = False


def _install_safe_kernel_teardown() -> None:
    """Guard jupyter_kernel_client stop/interrupt/stop_channels against
    AttributeError('_manager') and NoneType.sock during teardown."""
    global _SAFE_TEARDOWN_INSTALLED
    if _SAFE_TEARDOWN_INSTALLED:
        return
    _SAFE_TEARDOWN_INSTALLED = True

    try:
        import jupyter_kernel_client  # type: ignore[import-not-found]
    except Exception:
        return

    client_classes: List[type] = []
    for cls_name in ("ColabKernelClient", "KernelClient", "JupyterKernelClient"):
        cls = getattr(jupyter_kernel_client, cls_name, None)
        if isinstance(cls, type) and cls not in client_classes:
            client_classes.append(cls)
    try:
        from jupyter_kernel_client import client as _jkc_client  # type: ignore[import-not-found]

        for cls_name in ("ColabKernelClient", "KernelClient", "JupyterKernelClient"):
            cls = getattr(_jkc_client, cls_name, None)
            if isinstance(cls, type) and cls not in client_classes:
                client_classes.append(cls)
    except Exception:
        pass

    for cls in client_classes:
        orig_stop = getattr(cls, "stop", None)
        if callable(orig_stop) and not getattr(orig_stop, "_ap_guarded", False):
            def _make_safe_stop(fn: Any) -> Any:
                def _safe_stop(self: Any, *args: Any, **kwargs: Any) -> Any:
                    if getattr(self, "_manager", None) is None:
                        return None
                    try:
                        return fn(self, *args, **kwargs)
                    except AttributeError as exc:
                        if _is_benign_teardown_attr_error(exc):
                            return None
                        raise

                _safe_stop._ap_guarded = True  # type: ignore[attr-defined]
                return _safe_stop

            try:
                cls.stop = _make_safe_stop(orig_stop)  # type: ignore[method-assign]
            except Exception:
                pass

        orig_interrupt = getattr(cls, "interrupt", None)
        if callable(orig_interrupt) and not getattr(orig_interrupt, "_ap_guarded", False):
            def _make_safe_interrupt(fn: Any) -> Any:
                def _safe_interrupt(self: Any, *args: Any, **kwargs: Any) -> Any:
                    if getattr(self, "_manager", None) is None:
                        return None
                    try:
                        return fn(self, *args, **kwargs)
                    except AttributeError as exc:
                        if _is_benign_teardown_attr_error(exc):
                            return None
                        raise

                _safe_interrupt._ap_guarded = True  # type: ignore[attr-defined]
                return _safe_interrupt

            try:
                cls.interrupt = _make_safe_interrupt(orig_interrupt)  # type: ignore[method-assign]
            except Exception:
                pass

        orig_del = getattr(cls, "__del__", None)
        if callable(orig_del) and not getattr(orig_del, "_ap_guarded", False):
            def _make_safe_del(fn: Any) -> Any:
                def _safe_del(self: Any) -> None:
                    if getattr(self, "_manager", None) is None:
                        return
                    try:
                        fn(self)
                    except AttributeError as exc:
                        if _is_benign_teardown_attr_error(exc):
                            return
                    except Exception:
                        return

                _safe_del._ap_guarded = True  # type: ignore[attr-defined]
                return _safe_del

            try:
                cls.__del__ = _make_safe_del(orig_del)  # type: ignore[method-assign]
            except Exception:
                pass

    try:
        from jupyter_kernel_client import wsclient as _jkc_ws  # type: ignore[import-not-found]

        ws_cls = getattr(_jkc_ws, "KernelWebSocketClient", None)
        orig_stop_ch = (
            getattr(ws_cls, "stop_channels", None) if isinstance(ws_cls, type) else None
        )
        if callable(orig_stop_ch) and not getattr(orig_stop_ch, "_ap_guarded", False):
            def _safe_stop_channels(self: Any, *args: Any, **kwargs: Any) -> Any:
                try:
                    ks = getattr(self, "kernel_socket", None)
                    if ks is not None and getattr(ks, "sock", None) is None:
                        self.kernel_socket = None
                except Exception:
                    pass
                try:
                    return orig_stop_ch(self, *args, **kwargs)
                except AttributeError as exc:
                    if _is_benign_teardown_attr_error(exc):
                        try:
                            self.kernel_socket = None
                        except Exception:
                            pass
                        return None
                    raise

            _safe_stop_channels._ap_guarded = True  # type: ignore[attr-defined]
            ws_cls.stop_channels = _safe_stop_channels  # type: ignore[method-assign]
    except Exception:
        pass


def _wrap_handler_for_redaction(handler: logging.Handler) -> None:
    if not any(isinstance(flt, _RedactingLogFilter) for flt in handler.filters):
        handler.addFilter(_RedactingLogFilter())
    if not isinstance(handler.formatter, _RedactingLogFormatter):
        handler.setFormatter(_RedactingLogFormatter(handler.formatter))


def _wrap_logger_for_redaction(logger: logging.Logger) -> None:
    if not any(isinstance(flt, _RedactingLogFilter) for flt in logger.filters):
        logger.addFilter(_RedactingLogFilter())
    for handler in list(logger.handlers):
        _wrap_handler_for_redaction(handler)


def _configure_redacting_logging() -> None:
    """Install secret-redacting filters and formatters across Python logging."""
    global _LOGGING_REDACTION_INSTALLED
    if _LOGGING_REDACTION_INSTALLED:
        return
    _LOGGING_REDACTION_INSTALLED = True

    _wrap_logger_for_redaction(logging.root)
    if isinstance(logging.lastResort, logging.Handler):
        _wrap_handler_for_redaction(logging.lastResort)

    for name in (
        "jupyter_kernel_client",
        "jupyter_kernel_client.wsclient",
        "jupyter_kernel_client.manager",
        "jupyter_kernel_client.client",
        "colab_cli",
        "websocket",
        "urllib3",
    ):
        _wrap_logger_for_redaction(logging.getLogger(name))

    for obj in list(logging.root.manager.loggerDict.values()):
        if isinstance(obj, logging.Logger):
            _wrap_logger_for_redaction(obj)

    orig_add_handler = logging.Logger.addHandler

    def _redacting_add_handler(
        self: logging.Logger, hdlr: logging.Handler
    ) -> None:
        _wrap_handler_for_redaction(hdlr)
        orig_add_handler(self, hdlr)

    logging.Logger.addHandler = _redacting_add_handler  # type: ignore[method-assign]

    orig_set_formatter = logging.Handler.setFormatter

    def _redacting_set_formatter(
        self: logging.Handler, fmt: Optional[logging.Formatter]
    ) -> None:
        if not isinstance(fmt, _RedactingLogFormatter):
            fmt = _RedactingLogFormatter(fmt)
        orig_set_formatter(self, fmt)

    logging.Handler.setFormatter = _redacting_set_formatter  # type: ignore[method-assign]


def _log(msg: str) -> None:
    try:
        safe_msg = _redact_secrets(str(msg))
        sys.stderr.write(f"[kernel-proxy] {safe_msg}\n")
        sys.stderr.flush()
    except Exception:
        pass


class _ClientDisconnected(Exception):
    """Raised when writing to the local HTTP client socket fails mid-stream."""


_HTTP_403_RE = re.compile(
    r"\bhttp\s*403\b|\bstatus(?:\s+code)?\s*[:=]?\s*403\b|\b403\s+forbidden\b"
)
_HTTP_401_RE = re.compile(
    r"\bhttp\s*401\b|\bstatus(?:\s+code)?\s*[:=]?\s*401\b|\b401\s+unauthorized\b"
)

_FORBIDDEN_MARKERS = (
    "access_token_scope_insufficient",
    "insufficient authentication scopes",
    "insufficient_scope",
    "missing required scopes",
    "colaboratory scope",
    "scope incomplete",
    "public api access denied",
    "tunnel api access denied",
    "access denied",
    "permission denied",
    "permission_denied",
    "not entitled",
    "entitlement",
    "forbidden",
    "not authorized",
    "ineligible",
)

_UNAUTHORIZED_MARKERS = (
    "unauthenticated",
    "unauthorized",
    "invalid_grant",
    "no valid default credentials",
    "defaultcredentialserror",
    "application-default login",
    "adc credentials",
    "adc authentication",
    "adc/cli",
    "failed to obtain default credentials",
    "failed to refresh token",
    "token has been expired or revoked",
    "token expired",
    "keyring",
    "oauth token",
    "oauth2",
    "not signed in",
    "re-authenticate",
    "authentication failed",
    "invalid credentials",
    "could not automatically determine credentials",
    "login required",
)


def _classify_colab_error(
    err: Optional[str], exc: Optional[BaseException] = None
) -> Tuple[int, str]:
    """Classify Colab CLI / SDK errors into HTTP status and OpenAI error type."""
    cur: Optional[BaseException] = exc
    seen: set[int] = set()
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        resp = getattr(cur, "response", None)
        code = getattr(resp, "status_code", None)
        if code == 403:
            return 403, "permission_error"
        if code == 401:
            return 401, "authentication_error"
        cls_name = type(cur).__name__
        cls_mod = getattr(type(cur), "__module__", "") or ""
        if cls_name in (
            "DefaultCredentialsError",
            "RefreshError",
            "GoogleAuthError",
            "KeyringError",
            "InitError",
            "PasswordDeleteError",
            "KeyringLocked",
        ) or cls_mod.startswith(("google.auth", "keyring")):
            return 401, "authentication_error"
        cur = getattr(cur, "__cause__", None) or getattr(cur, "__context__", None)

    low = (err or "").lower()
    if low:
        if _HTTP_403_RE.search(low) or any(m in low for m in _FORBIDDEN_MARKERS):
            return 403, "permission_error"
        if _HTTP_401_RE.search(low) or any(m in low for m in _UNAUTHORIZED_MARKERS):
            return 401, "authentication_error"
    return 502, "proxy_error"


def _format_exc_with_status(exc: BaseException) -> str:
    resp = getattr(exc, "response", None)
    code = getattr(resp, "status_code", None)
    text = str(exc)
    if code in (401, 403) and f"{code}" not in text:
        return f"HTTP {code}: {text}"
    return text


def _load_key_file(path: str) -> str:
    with open(path, "r", encoding="utf-8") as fh:
        raw = fh.read(4096)
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        return stripped
    raise ValueError(f"API key file {path!r} is empty")


def _build_remote_forwarder_code(
    remote_port: int,
    method: str,
    path: str,
    headers: List[Tuple[str, str]],
    body: bytes,
    remote_key_file: str,
    send_auth: bool,
    remote_timeout: float = DEFAULT_IDLE_TIMEOUT_SECS,
    send_heartbeat: bool = True,
) -> str:
    """Build a self-contained remote Python snippet that forwards one HTTP
    request to 127.0.0.1:<remote_port> and streams framed base64 chunks back
    over stdout. Never embeds secret Bearer keys in the executed snippet."""
    try:
        rt_val = float(remote_timeout)
        if not math.isfinite(rt_val):
            rt_val = DEFAULT_IDLE_TIMEOUT_SECS
    except (TypeError, ValueError):
        rt_val = DEFAULT_IDLE_TIMEOUT_SECS
    conn_timeout = max(5, min(int(MAX_IDLE_TIMEOUT_SECS), int(round(rt_val))))
    envelope = {
        "port": int(remote_port),
        "method": method,
        "path": path,
        "headers": headers,
        "body_b64": base64.b64encode(body).decode("ascii") if body else "",
        "remote_key_file": remote_key_file or DEFAULT_REMOTE_KEY_FILE,
        "send_auth": bool(send_auth),
        "timeout": conn_timeout,
    }
    payload_b64 = base64.b64encode(
        json.dumps(envelope, separators=(",", ":")).encode("utf-8")
    ).decode("ascii")

    if send_heartbeat:
        hb_setup = (
            "    _out_lock = threading.Lock()\n"
            "    _hb_stop = threading.Event()\n"
            "    def _emit(text):\n"
            "        with _out_lock:\n"
            "            sys.stdout.write(text)\n"
            "            sys.stdout.flush()\n"
            "    def _heartbeat_loop():\n"
            f"        while not _hb_stop.wait({HEARTBEAT_INTERVAL_SECS!r}):\n"
            "            try:\n"
            f"                _emit('\\n' + {HEARTBEAT_MARKER!r} + '\\n')\n"
            "            except Exception:\n"
            "                break\n"
            "    _hb_thread = threading.Thread(target=_heartbeat_loop, daemon=True)\n"
            "    _hb_thread.start()\n"
        )
        hb_teardown = (
            "        _hb_stop.set()\n"
            "        try:\n"
            "            _hb_thread.join(timeout=1.0)\n"
            "        except Exception:\n"
            "            pass\n"
        )
    else:
        hb_setup = (
            "    def _emit(text):\n"
            "        sys.stdout.write(text)\n"
            "        sys.stdout.flush()\n"
        )
        hb_teardown = ""

    return (
        "def _ap_proxy_forward():\n"
        "    import base64, http.client, json, os, socket, sys, threading\n"
        f"    req = json.loads(base64.b64decode({payload_b64!r}).decode('utf-8'))\n"
        "    hdrs = {}\n"
        "    for k, v in req.get('headers') or []:\n"
        "        hdrs[str(k)] = str(v)\n"
        "    if req.get('send_auth'):\n"
        "        rkey = None\n"
        "        for cand in (req.get('remote_key_file'), '/tmp/ai-personas-colab/server.key'):\n"
        "            if cand and os.path.isfile(cand):\n"
        "                try:\n"
        "                    with open(cand, 'r', encoding='utf-8') as _kf:\n"
        "                        for _ln in _kf.read(4096).splitlines():\n"
        "                            _s = _ln.strip()\n"
        "                            if _s and not _s.startswith('#'):\n"
        "                                rkey = _s\n"
        "                                break\n"
        "                except Exception:\n"
        "                    pass\n"
        "            if rkey:\n"
        "                break\n"
        "        if rkey:\n"
        "            hdrs['Authorization'] = 'Bearer ' + rkey\n"
        "    body = base64.b64decode(req['body_b64']) if req.get('body_b64') else b''\n"
        "    if body and 'Content-Length' not in hdrs and 'content-length' not in hdrs:\n"
        "        hdrs['Content-Length'] = str(len(body))\n"
        "    port = int(req['port'])\n"
        "    req_timeout = max(5, int(req.get('timeout') or 10))\n"
        "    conns = globals().setdefault('_AP_PROXY_CONNS', {})\n"
        "    conn = conns.pop(port, None)\n"
        "    if conn is not None and getattr(conn, 'sock', None) is None:\n"
        "        try:\n"
        "            conn.close()\n"
        "        except Exception:\n"
        "            pass\n"
        "        conn = None\n"
        "    reused_conn = conn is not None\n"
        "    if conn is None:\n"
        "        conn = http.client.HTTPConnection('127.0.0.1', port, timeout=req_timeout)\n"
        "    else:\n"
        "        conn.timeout = req_timeout\n"
        "        try:\n"
        "            conn.sock.settimeout(req_timeout)\n"
        "        except Exception:\n"
        "            try:\n"
        "                conn.close()\n"
        "            except Exception:\n"
        "                pass\n"
        "            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=req_timeout)\n"
        "            reused_conn = False\n"
        "    meta_sent = False\n"
        "    stream_ok = False\n"
        "    keep_conn = False\n"
        "    _reconnect_errs = (\n"
        "        http.client.RemoteDisconnected,\n"
        "        http.client.BadStatusLine,\n"
        "        http.client.CannotSendRequest,\n"
        "        http.client.ResponseNotReady,\n"
        "        BrokenPipeError,\n"
        "        ConnectionResetError,\n"
        "        ConnectionAbortedError,\n"
        "        EOFError,\n"
        "    )\n"
        f"{hb_setup}"
        "    try:\n"
        "        resp = None\n"
        "        for _attempt in range(2):\n"
        "            try:\n"
        "                if getattr(conn, 'sock', None) is None:\n"
        "                    conn.connect()\n"
        "                if getattr(conn, 'sock', None) is not None:\n"
        "                    try:\n"
        "                        conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)\n"
        "                    except OSError:\n"
        "                        pass\n"
        "                conn.request(req['method'], req['path'], body=body if body else None, headers=hdrs)\n"
        "                resp = conn.getresponse()\n"
        "                break\n"
        "            except _reconnect_errs:\n"
        "                try:\n"
        "                    conn.close()\n"
        "                except Exception:\n"
        "                    pass\n"
        "                if reused_conn and _attempt == 0:\n"
        "                    conn = http.client.HTTPConnection('127.0.0.1', port, timeout=req_timeout)\n"
        "                    reused_conn = False\n"
        "                    continue\n"
        "                raise\n"
        "        ctype = resp.getheader('Content-Type') or ''\n"
        "        meta = {\n"
        "            'status': int(resp.status),\n"
        "            'reason': str(resp.reason or ''),\n"
        "            'content_type': ctype,\n"
        "            'headers': [[str(k), str(v)] for k, v in resp.getheaders()],\n"
        "        }\n"
        f"        _emit('\\n' + {META_PREFIX!r} + json.dumps(meta, separators=(',', ':')) + '\\n')\n"
        "        meta_sent = True\n"
        "        has_body = req['method'].upper() != 'HEAD' and resp.status not in (204, 304)\n"
        "        if has_body:\n"
        "            read_fn = getattr(resp, 'read1', resp.read)\n"
        "            while True:\n"
        "                chunk = read_fn(16384)\n"
        "                if not chunk:\n"
        "                    break\n"
        f"                _emit('\\n' + {CHUNK_PREFIX!r} + base64.b64encode(chunk).decode('ascii') + '\\n')\n"
        "        if not resp.isclosed():\n"
        "            _tail = resp.read()\n"
        "            if _tail and has_body:\n"
        f"                _emit('\\n' + {CHUNK_PREFIX!r} + base64.b64encode(_tail).decode('ascii') + '\\n')\n"
        "        stream_ok = True\n"
        "        if not resp.will_close and resp.isclosed():\n"
        "            keep_conn = True\n"
        "    except Exception as exc:\n"
        "        if not meta_sent:\n"
        "            err_body = json.dumps({'error': {'message': f'Remote inference server unreachable: {exc}', 'type': 'proxy_error'}}).encode('utf-8')\n"
        "            meta = {\n"
        "                'status': 502,\n"
        "                'reason': 'Bad Gateway',\n"
        "                'content_type': 'application/json',\n"
        "                'headers': [['Content-Type', 'application/json']],\n"
        "            }\n"
        f"            _emit('\\n' + {META_PREFIX!r} + json.dumps(meta, separators=(',', ':')) + '\\n' + {CHUNK_PREFIX!r} + base64.b64encode(err_body).decode('ascii') + '\\n')\n"
        "            stream_ok = True\n"
        "        else:\n"
        f"            _emit('\\n' + {ERR_PREFIX!r} + json.dumps({{'error': str(exc)}}, separators=(',', ':')) + '\\n')\n"
        "    finally:\n"
        f"{hb_teardown}"
        "        if keep_conn and stream_ok:\n"
        "            old_conn = conns.get(port)\n"
        "            if old_conn is not None and old_conn is not conn:\n"
        "                try:\n"
        "                    old_conn.close()\n"
        "                except Exception:\n"
        "                    pass\n"
        "            conns[port] = conn\n"
        "        else:\n"
        "            try:\n"
        "                conn.close()\n"
        "            except Exception:\n"
        "                pass\n"
        "        if stream_ok:\n"
        f"            _emit('\\n' + {END_MARKER!r} + '\\n')\n"
        "try:\n"
        "    _ap_proxy_forward()\n"
        "finally:\n"
        "    try:\n"
        "        del _ap_proxy_forward\n"
        "    except Exception:\n"
        "        pass\n"
    )


class _StreamLineDecoder:
    """Incrementally parses framed stdout lines from a remote kernel execution
    without splitting or corrupting base64 chunks across IOPub stream messages."""

    def __init__(
        self,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        on_heartbeat: Optional[Callable[[], None]] = None,
    ) -> None:
        self._on_meta = on_meta
        self._on_chunk = on_chunk
        self._on_error = on_error
        self._on_heartbeat = on_heartbeat
        self._buf = ""
        self.meta_received = False
        self.ended = False
        self.stream_error: Optional[str] = None

    def feed(self, text: str) -> None:
        if not text or self.stream_error:
            return
        if "\n" not in text:
            if len(self._buf) + len(text) > MAX_STREAM_LINE_BYTES:
                self._buf = ""
                self.stream_error = "Remote response line exceeded 4 MiB buffer limit"
                self._on_error(self.stream_error)
                return
            self._buf += text
            return

        self._buf += text
        lines = self._buf.split("\n")
        self._buf = lines.pop()
        for line in lines:
            if len(line) > MAX_STREAM_LINE_BYTES:
                self._buf = ""
                self.stream_error = "Remote response line exceeded 4 MiB buffer limit"
                self._on_error(self.stream_error)
                return
            self._handle_line(line.rstrip("\r"))
            if self.stream_error:
                self._buf = ""
                return
        if len(self._buf) > MAX_STREAM_LINE_BYTES:
            self._buf = ""
            self.stream_error = "Remote response line exceeded 4 MiB buffer limit"
            self._on_error(self.stream_error)

    def finish(self) -> None:
        if self.stream_error:
            self._buf = ""
            return
        if self._buf:
            rem = self._buf.rstrip("\r")
            self._buf = ""
            if len(rem) > MAX_STREAM_LINE_BYTES:
                self.stream_error = "Remote response line exceeded 4 MiB buffer limit"
                self._on_error(self.stream_error)
                return
            if rem:
                self._handle_line(rem)

    def _handle_line(self, line: str) -> None:
        if line.startswith(META_PREFIX):
            raw = line[len(META_PREFIX) :]
            try:
                meta = json.loads(raw)
            except Exception as exc:
                self.stream_error = f"Malformed response metadata: {exc}"
                self._on_error(self.stream_error)
                return
            if not isinstance(meta, dict):
                self.stream_error = (
                    f"Malformed response metadata: expected JSON object, got {type(meta).__name__}"
                )
                self._on_error(self.stream_error)
                return
            self._on_meta(meta)
            self.meta_received = True
        elif line.startswith(CHUNK_PREFIX):
            raw_b64 = line[len(CHUNK_PREFIX) :]
            try:
                data = base64.b64decode(raw_b64, validate=True)
            except Exception as exc:
                self.stream_error = f"Malformed response chunk: {exc}"
                self._on_error(self.stream_error)
                return
            if data:
                self._on_chunk(data)
        elif line.startswith(ERR_PREFIX):
            raw = line[len(ERR_PREFIX) :]
            try:
                err_obj = json.loads(raw)
                msg = (
                    str(err_obj.get("error") or raw)
                    if isinstance(err_obj, dict)
                    else raw
                )
            except Exception:
                msg = raw
            self.stream_error = msg
            self._on_error(msg)
        elif line == HEARTBEAT_MARKER:
            if self._on_heartbeat is not None:
                self._on_heartbeat()
        elif line == END_MARKER:
            self.ended = True


class _KernelSlot:
    """Single Jupyter kernel worker backed by a ColabRuntime instance."""

    def __init__(
        self,
        slot_index: int,
        url: str,
        token: str,
        kernel_id: Optional[str],
        session_id: Optional[str],
        owned: bool,
        session_name: str,
    ) -> None:
        self.slot_index = slot_index
        self.url = url
        self.token = token
        self.kernel_id = kernel_id
        self.session_id = session_id
        self.owned = owned
        self.session_name = session_name
        self.runtime: Any = None
        # Owned exclusively by _ColabKernelPool._mark_stream_healthy / _mark_stream_in_flight.
        self.active_healthy_stream = False
        self.active_in_flight_stream = False
        self._lock = threading.Lock()
        self._closed = False

    def has_runtime(self) -> bool:
        with self._lock:
            return self.runtime is not None

    @staticmethod
    def _stop_runtime(rt: Any) -> None:
        if rt is None:
            return
        kc = getattr(rt, "_kernel_client", None)
        if kc is None:
            return
        mgr = getattr(kc, "_manager", None)
        if mgr is None:
            try:
                rt._kernel_client = None
            except Exception:
                pass
            return
        ws_client = getattr(mgr, "client", None)
        if ws_client is not None:
            try:
                ks = getattr(ws_client, "kernel_socket", None)
                if ks is not None and getattr(ks, "sock", None) is None:
                    ws_client.kernel_socket = None
            except Exception:
                pass
        try:
            rt.stop(shutdown_kernel=False)
        except TypeError:
            try:
                rt.stop()
            except Exception:
                pass
        except Exception:
            pass
        finally:
            try:
                rt._kernel_client = None
            except Exception:
                pass

    def ensure_runtime(self, url: str, token: str) -> Any:
        with self._lock:
            if self._closed:
                return None
            if self.runtime is not None and self.url == url and self.token == token:
                return self.runtime
            kid = self.kernel_id
            sid = self.session_id

        new_rt = _ColabRuntimeCls(
            url,
            token,
            session_name=self.session_name,
            kernel_id=kid,
            session_id=sid,
            on_kernel_started=self._on_kernel_started,
            on_session_started=self._on_session_started,
        )

        old_rt: Any = None
        discard_new = False
        with self._lock:
            if self._closed:
                discard_new = True
            else:
                old_rt = self.runtime
                self.url = url
                self.token = token
                self.runtime = new_rt

        if old_rt is not None:
            self._stop_runtime(old_rt)
        if discard_new:
            self._stop_runtime(new_rt)
            return None
        return new_rt

    def _on_kernel_started(self, kid: str) -> None:
        if kid:
            with self._lock:
                self.kernel_id = kid

    def _on_session_started(self, sid: str) -> None:
        if sid:
            with self._lock:
                self.session_id = sid

    def close_connection(self, permanent: bool = False) -> None:
        with self._lock:
            if permanent:
                self._closed = True
            rt = self.runtime
            self.runtime = None
        if rt is not None:
            self._stop_runtime(rt)


class _ColabKernelPool:
    """Thread-safe pool of 1..max_kernels Colab Jupyter kernels with automatic
    token refresh and seamless fallback to `colab exec` subprocess streaming."""

    def __init__(
        self,
        session_name: str,
        config_path: Optional[str],
        auth_mode: str,
        max_kernels: int,
        idle_timeout: float,
        colab_bin: Optional[str],
        fresh_kernel: bool = False,
        exec_timeout: float = DEFAULT_EXEC_TIMEOUT_SECS,
    ) -> None:
        self.session_name = session_name
        self.config_path = config_path
        self.auth_mode = auth_mode
        self.max_kernels = max(1, min(int(max_kernels), 12))
        self.idle_timeout = _sanitize_idle_timeout(idle_timeout)
        self.exec_timeout = _sanitize_exec_timeout(exec_timeout)
        self.colab_bin = self._resolve_colab_bin(colab_bin)
        self.fresh_kernel = bool(fresh_kernel)

        self._lock = threading.Lock()
        self._state: Any = None
        self._session: Any = None
        self._available: queue.Queue[_KernelSlot] = queue.Queue()
        self._all_slots: List[_KernelSlot] = []
        self._pending_spawns = 0
        self._secondary_rejected = False
        self._use_subprocess_fallback = not _HAS_COLAB_SDK
        self._subprocess_lock = threading.Lock()
        self._active_subproc: Optional[subprocess.Popen[bytes]] = None
        self._closed = False
        self._active_streams_lock = threading.Lock()
        self._active_healthy_streams = 0
        self._active_in_flight_streams = 0
        self._has_ever_succeeded = False
        self._prewarm_started = False
        self._prewarm_stop = threading.Event()

        if not self._use_subprocess_fallback:
            try:
                self._init_sdk_state()
                self._init_primary_slot()
            except (Exception, SystemExit) as exc:
                _log(
                    f"Colab SDK initialization unavailable ({exc}); "
                    "falling back to 'colab exec' subprocess mode."
                )
                self._use_subprocess_fallback = True

    @staticmethod
    def _resolve_colab_bin(explicit: Optional[str]) -> Optional[str]:
        if explicit and os.path.isfile(explicit):
            return explicit
        bin_dir = os.path.dirname(sys.executable)
        names = (
            ("colab.exe", "colab.cmd", "colab.bat", "colab")
            if os.name == "nt"
            else ("colab",)
        )
        for name in names:
            sibling = os.path.join(bin_dir, name)
            if os.path.isfile(sibling):
                return sibling
        for name in names:
            found = shutil.which(name)
            if found:
                return found
        return None

    def _init_sdk_state(self) -> None:
        _install_safe_kernel_teardown()
        if _ColabStateCls is None or _ColabRuntimeCls is None:
            raise RuntimeError("Colab SDK classes unavailable")
        if not callable(getattr(_ColabRuntimeCls, "execute_code", None)) or not callable(
            getattr(_ColabRuntimeCls, "stop", None)
        ):
            raise RuntimeError("Incompatible colab_cli.runtime.ColabRuntime interface")

        st = _ColabStateCls()
        if not callable(getattr(st, "get_session", None)):
            raise RuntimeError("Incompatible colab_cli State.get_session interface")
        if not (hasattr(type(st), "client") or hasattr(st, "client")):
            raise RuntimeError("Incompatible colab_cli State.client interface")
        if not (hasattr(type(st), "store") or hasattr(st, "store")):
            raise RuntimeError("Incompatible colab_cli State.store interface")

        if self.config_path:
            st.config_path = self.config_path
        if _AuthProviderCls is not None:
            try:
                st.auth_provider = _AuthProviderCls(self.auth_mode)
            except Exception:
                pass
        raw_pub = os.environ.get("COLAB_CLI_PUBLIC_API")
        if raw_pub is not None:
            low_pub = raw_pub.strip().lower()
            if low_pub in ("1", "true", "yes", "on"):
                st.use_public_api = True
            elif low_pub in ("0", "false", "no", "off"):
                st.use_public_api = False

        # Validate State.store interface without touching auth/network.
        if not callable(getattr(st.store, "add", None)):
            raise RuntimeError("Incompatible colab_cli StateStore.add interface")

        self._state = st
        sess = self._refresh_session_locked(force=False)
        if not getattr(sess, "url", None) or not getattr(sess, "token", None):
            raise RuntimeError("Colab session missing proxy url/token attributes")

    def _token_near_expiry(self, session: Any) -> bool:
        exp = getattr(session, "token_expires_at", None)
        if exp is None:
            return True
        try:
            now = datetime.datetime.now(datetime.timezone.utc)
            if exp.tzinfo is None:
                exp = exp.replace(tzinfo=datetime.timezone.utc)
            return (exp - now).total_seconds() <= TOKEN_REFRESH_MARGIN_SECS
        except Exception:
            return True

    def _refresh_session_locked(self, force: bool = False) -> Any:
        if self._state is None:
            raise RuntimeError("Colab SDK state is not initialized")

        if force and self._session is not None:
            # Force backend assignment lookup to re-fetch runtime proxy token.
            ep = getattr(self._session, "endpoint", None)
            assignments: Optional[List[Any]] = None
            try:
                assignments = list(self._state.client.list_assignments())
            except SystemExit as exc:
                raise RuntimeError(
                    f"Colab authentication (ADC/CLI) failed during token refresh (exit {exc.code})"
                ) from exc
            except Exception as exc:
                status_code, _ = _classify_colab_error(str(exc), exc)
                if status_code in (401, 403):
                    raise RuntimeError(
                        f"Colab authentication failed during token refresh: {_format_exc_with_status(exc)}"
                    ) from exc
                _log(f"Direct proxy token refresh failed ({exc}); retrying via get_session")

            if assignments is not None:
                by_ep = {a.endpoint: a for a in assignments}
                if ep and ep in by_ep:
                    info = by_ep[ep].runtime_proxy_info
                    self._session.token = info.token
                    self._session.url = info.url
                    self._session.token_expires_at = info.expires_at()
                    self._state.store.add(self._session)
                    return self._session
                if ep and ep not in by_ep:
                    self._session = None
                    prune_fn = getattr(self._state, "prune_session", None)
                    if callable(prune_fn):
                        try:
                            prune_fn(self.session_name)
                        except Exception:
                            pass
                    raise RuntimeError(
                        f"Colab session {self.session_name!r} terminated remotely"
                    )

        if self._session is None or force or self._token_near_expiry(self._session):
            try:
                try:
                    sess = self._state.get_session(
                        self.session_name, ignore_missing_session=True
                    )
                except TypeError:
                    sess = self._state.get_session(self.session_name)
            except SystemExit as exc:
                raise RuntimeError(
                    f"Colab authentication (ADC/CLI) failed during session {self.session_name!r} lookup (exit {exc.code})"
                ) from exc
            if sess is None:
                raise RuntimeError(
                    f"Colab session {self.session_name!r} not found or terminated"
                )
            self._session = sess
        return self._session

    def _get_fresh_credentials(self, force: bool = False) -> Tuple[str, str]:
        with self._lock:
            sess = self._refresh_session_locked(force=force)
            return str(sess.url), str(sess.token)

    def _init_primary_slot(self) -> None:
        with self._lock:
            sess = self._session
            if sess is None:
                raise RuntimeError("Primary session unavailable")
            if self.fresh_kernel:
                kid = None
                sid = None
            else:
                kid = getattr(sess, "kernel_id", None)
                sid = getattr(sess, "session_id", None)
            primary = _KernelSlot(
                slot_index=0,
                url=str(sess.url),
                token=str(sess.token),
                kernel_id=kid,
                session_id=sid,
                owned=self.fresh_kernel,
                session_name=self.session_name,
            )
            self._all_slots.append(primary)
            self._available.put(primary)
        if self.fresh_kernel:
            _log(
                "Fresh-kernel mode active: slot #0 will allocate a new dedicated "
                "Jupyter kernel instead of reusing persisted kernel_id."
            )

    def _create_secondary_kernel(
        self, url: str, token: str
    ) -> Tuple[Optional[str], bool]:
        """Attempt to spawn a secondary kernel. Returns (kernel_id, permanently_rejected).
        Only explicit 400/403/404/405 rejections set permanently_rejected=True; transient
        network or 401/5xx errors leave secondary kernel creation eligible for retry."""
        endpoint = f"{url.rstrip('/')}/api/kernels"
        body = json.dumps({"name": "python3"}).encode("utf-8")
        headers = {
            "X-Colab-Client-Agent": "colab-cli",
            "X-Colab-Runtime-Proxy-Token": token,
            "Content-Type": "application/json",
            "Accept": "application/json",
        }
        req = urllib.request.Request(endpoint, data=body, headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=12) as resp:
                if resp.status not in (200, 201):
                    return None, resp.status in (400, 403, 404, 405)
                data = json.loads(resp.read().decode("utf-8", errors="replace"))
                kid = data.get("id") if isinstance(data, dict) else None
                return (str(kid) if kid else None), False
        except urllib.error.HTTPError as exc:
            code = getattr(exc, "code", None)
            permanent = code in (400, 403, 404, 405)
            try:
                exc.close()
            except Exception:
                pass
            _log(
                f"Secondary kernel creation returned HTTP {code} ({exc}); "
                + (
                    "disabling secondary kernel spawns and continuing with 1 kernel."
                    if permanent
                    else "will keep continuing with existing kernel(s)."
                )
            )
            return None, permanent
        except Exception as exc:
            _log(
                f"Secondary kernel creation transient error ({exc}); "
                "continuing with existing kernel(s)."
            )
            return None, False

    def _delete_secondary_kernel(self, url: str, token: str, kernel_id: str) -> None:
        endpoint = f"{url.rstrip('/')}/api/kernels/{kernel_id}"
        headers = {
            "X-Colab-Client-Agent": "colab-cli",
            "X-Colab-Runtime-Proxy-Token": token,
        }
        req = urllib.request.Request(endpoint, headers=headers, method="DELETE")
        try:
            with urllib.request.urlopen(req, timeout=5):
                pass
        except Exception:
            pass

    def _try_spawn_secondary_slot(self) -> Optional[_KernelSlot]:
        with self._lock:
            if (
                self._closed
                or self._secondary_rejected
                or len(self._all_slots) + self._pending_spawns >= self.max_kernels
            ):
                return None
            try:
                sess = self._refresh_session_locked(force=False)
                url, token = str(sess.url), str(sess.token)
            except (Exception, SystemExit):
                return None
            with self._active_streams_lock:
                self._pending_spawns += 1

        kid: Optional[str] = None
        permanent_reject = False
        delete_orphan = False
        spawn_released = False
        created_slot: Optional[_KernelSlot] = None
        try:
            # HTTPS POST /api/kernels runs outside self._lock so concurrent
            # multi-persona requests can spawn secondary slots in parallel.
            kid, permanent_reject = self._create_secondary_kernel(url, token)
            with self._lock:
                with self._active_streams_lock:
                    self._pending_spawns = max(0, self._pending_spawns - 1)
                spawn_released = True
                if not kid:
                    if permanent_reject:
                        self._secondary_rejected = True
                    return None
                if self._closed or len(self._all_slots) >= self.max_kernels:
                    delete_orphan = True
                    return None
                slot_idx = len(self._all_slots)
                created_slot = _KernelSlot(
                    slot_index=slot_idx,
                    url=url,
                    token=token,
                    kernel_id=kid,
                    session_id=None,
                    owned=True,
                    session_name=self.session_name,
                )
                self._all_slots.append(created_slot)
        finally:
            if not spawn_released:
                with self._lock:
                    with self._active_streams_lock:
                        self._pending_spawns = max(0, self._pending_spawns - 1)
            if delete_orphan and kid:
                self._delete_secondary_kernel(url, token, kid)

        if created_slot is not None and kid:
            _log(
                f"Started secondary Colab kernel slot #{created_slot.slot_index} "
                f"({kid[:8]}...)"
            )
        return created_slot

    def _sync_slot_ids(self, slot: _KernelSlot, rt: Any) -> None:
        if rt is None:
            return
        kc = getattr(rt, "_kernel_client", None)
        live_kid = getattr(kc, "id", None) if kc is not None else None
        live_sid = None
        if kc is not None:
            mgr = getattr(kc, "_manager", None)
            ws_client = getattr(mgr, "client", None) if mgr is not None else None
            ws_sess = getattr(ws_client, "session", None) if ws_client is not None else None
            live_sid = getattr(ws_sess, "session", None) if ws_sess is not None else None

        with slot._lock:
            if live_kid and str(live_kid) != slot.kernel_id:
                slot.kernel_id = str(live_kid)
            if live_sid and str(live_sid) != slot.session_id:
                slot.session_id = str(live_sid)
            kid_snap = slot.kernel_id
            sid_snap = slot.session_id

        if slot.slot_index == 0 and not self.fresh_kernel and (kid_snap or sid_snap):
            with self._lock:
                if self._session is not None and self._state is not None:
                    needs_save = False
                    if kid_snap and getattr(self._session, "kernel_id", None) != kid_snap:
                        self._session.kernel_id = kid_snap
                        needs_save = True
                    if sid_snap and getattr(self._session, "session_id", None) != sid_snap:
                        self._session.session_id = sid_snap
                        needs_save = True
                    if needs_save:
                        try:
                            self._state.store.add(self._session)
                        except Exception:
                            pass

    def _best_effort_interrupt(self, slot: _KernelSlot) -> None:
        with slot._lock:
            rt = slot.runtime
            slot_kid = slot.kernel_id
            slot_url = slot.url
            slot_token = slot.token
        kc = getattr(rt, "_kernel_client", None) if rt is not None else None
        if kc is not None and getattr(kc, "_manager", None) is not None:
            interrupt_fn = getattr(kc, "interrupt", None)
            if callable(interrupt_fn):
                try:
                    interrupt_fn(timeout=5)
                    return
                except TypeError:
                    try:
                        interrupt_fn()
                        return
                    except Exception:
                        pass
                except Exception:
                    pass
        kid = (getattr(kc, "id", None) if kc is not None else None) or slot_kid
        if kid:
            if self._state is not None:
                try:
                    fresh_url, fresh_token = self._get_fresh_credentials(force=False)
                    if fresh_url and fresh_token:
                        slot_url, slot_token = fresh_url, fresh_token
                except (Exception, SystemExit):
                    pass
            if slot_url and slot_token:
                endpoint = f"{slot_url.rstrip('/')}/api/kernels/{kid}/interrupt"
                headers = {
                    "X-Colab-Client-Agent": "colab-cli",
                    "X-Colab-Runtime-Proxy-Token": slot_token,
                }
                req = urllib.request.Request(endpoint, data=b"", headers=headers, method="POST")
                try:
                    with urllib.request.urlopen(req, timeout=5):
                        pass
                except Exception:
                    pass

    def _retire_slot_kernel(self, slot: _KernelSlot) -> None:
        """Clear slot kernel/session IDs and asynchronously delete owned kernel."""
        with slot._lock:
            kid = slot.kernel_id
            owned = slot.owned
            url = slot.url
            token = slot.token
            slot.kernel_id = None
            slot.session_id = None
        if owned and kid:
            if self._state is not None:
                try:
                    fresh_url, fresh_token = self._get_fresh_credentials(force=False)
                    if fresh_url and fresh_token:
                        url, token = fresh_url, fresh_token
                except (Exception, SystemExit):
                    pass
            if url and token:
                threading.Thread(
                    target=self._delete_secondary_kernel,
                    args=(url, token, kid),
                    name=f"colab-retire-kernel-{slot.slot_index}",
                    daemon=True,
                ).start()

    def has_active_healthy_stream(self) -> bool:
        with self._active_streams_lock:
            return self._active_healthy_streams > 0

    def is_actively_serving(self) -> bool:
        """True when a 2xx inference stream is active OR the remote server has
        already proven healthy and kernel slots are busy executing live
        prefill/inference requests or spawning secondary kernel slots (prevents
        /health & /v1/models 502s during long 30K-token prompt evaluations and
        multi-persona batch bursts)."""
        with self._active_streams_lock:
            return self._active_healthy_streams > 0 or (
                self._has_ever_succeeded
                and (self._active_in_flight_streams > 0 or self._pending_spawns > 0)
            )

    def _mark_ever_succeeded(self, slot: Optional[_KernelSlot] = None) -> bool:
        flipped = False
        with self._active_streams_lock:
            if not self._has_ever_succeeded:
                self._has_ever_succeeded = True
                flipped = True
        if flipped:
            if slot is not None:
                with slot._lock:
                    kid = slot.kernel_id
                kid_info = f" ({kid[:8]}...)" if kid else ""
                _log(
                    f"Kernel slot #{slot.slot_index}{kid_info} established first "
                    "healthy connection to remote inference server."
                )
                if not self._use_subprocess_fallback and self.max_kernels > 1:
                    self._start_prewarm_secondary_kernels()
            else:
                _log(
                    "Established first healthy connection to remote inference server "
                    "(subprocess mode)."
                )
        return flipped

    def _start_prewarm_secondary_kernels(self) -> None:
        with self._lock:
            if self._prewarm_started or self._closed or self._secondary_rejected:
                return
            self._prewarm_started = True
        target_warm = min(self.max_kernels, 6)
        if target_warm <= 1:
            return

        def _prewarm_worker() -> None:
            for _ in range(target_warm - 1):
                if self._closed or self._prewarm_stop.is_set() or self._secondary_rejected:
                    return
                with self._lock:
                    if len(self._all_slots) + self._pending_spawns >= target_warm:
                        return
                # Stagger secondary spawns so Colab's Jupyter gateway never hits
                # thundering-herd 503 / WebSocket drops when multi-persona bursts arrive.
                if self._prewarm_stop.wait(0.85):
                    return
                if self._closed or self._secondary_rejected:
                    return
                slot = self._try_spawn_secondary_slot()
                if slot is None:
                    continue
                try:
                    url, token = self._get_fresh_credentials(force=False)
                    rt = slot.ensure_runtime(url, token)
                    if rt is not None and not self._closed:
                        rt.execute_code("1", timeout=15)
                        self._sync_slot_ids(slot, rt)
                        _log(
                            f"Pre-warmed kernel slot #{slot.slot_index} WebSocket ready for concurrent streaming."
                        )
                except Exception as exc:
                    _log(
                        f"Pre-warm connect for slot #{slot.slot_index} deferred ({exc}); "
                        "slot will connect on first request."
                    )
                    slot.close_connection(permanent=False)
                finally:
                    self._available.put(slot)

        threading.Thread(
            target=_prewarm_worker,
            name="colab-kernel-prewarm",
            daemon=True,
        ).start()

    def _mark_stream_in_flight(self, slot: Optional[_KernelSlot], active: bool) -> None:
        with self._active_streams_lock:
            if slot is not None:
                if slot.active_in_flight_stream == active:
                    return
                slot.active_in_flight_stream = active
            if active:
                self._active_in_flight_streams += 1
            else:
                self._active_in_flight_streams = max(0, self._active_in_flight_streams - 1)

    def _mark_stream_healthy(self, slot: Optional[_KernelSlot], active: bool) -> None:
        with self._active_streams_lock:
            if slot is not None:
                if slot.active_healthy_stream == active:
                    return
                slot.active_healthy_stream = active
            if active:
                self._active_healthy_streams += 1
                self._has_ever_succeeded = True
            else:
                self._active_healthy_streams = max(0, self._active_healthy_streams - 1)

    def _acquire_slot(
        self,
        is_health_probe: bool = False,
        is_models_probe: bool = False,
        is_background_task: bool = False,
        force_live_probe: bool = False,
    ) -> Optional[_KernelSlot]:
        if self._closed:
            return None
        if is_background_task and self.is_actively_serving():
            return None
        try:
            slot = self._available.get_nowait()
            if self._closed:
                self._available.put(slot)
                return None
            return slot
        except queue.Empty:
            if is_background_task:
                return None

        is_lightweight_probe = is_health_probe or is_models_probe

        # If all kernel slots are currently busy executing live inference/prefill,
        # immediately let lightweight /health and /v1/models probes fast-path instead
        # of blocking behind 60-150s streams or spawning extra kernels (unless live
        # recovery probe bypass is explicitly requested).
        if (
            is_lightweight_probe
            and not is_background_task
            and not force_live_probe
            and self.is_actively_serving()
        ):
            return None

        with self._active_streams_lock:
            cold_start = not self._has_ever_succeeded

        # All current slots busy: lazily open a secondary kernel if allowed.
        # Skip secondary spawns for lightweight health/models probes once warm,
        # but ALLOW them during cold start (not _has_ever_succeeded) or live
        # recovery probes so a wedged slot #0 never blocks verification.
        if (not is_lightweight_probe or cold_start or force_live_probe) and not self._closed:
            spawned = self._try_spawn_secondary_slot()
            if spawned is not None:
                if self._closed:
                    self._available.put(spawned)
                    return None
                return spawned

        if self._closed:
            return None

        if is_lightweight_probe:
            with self._active_streams_lock:
                cold_start = not self._has_ever_succeeded
            if cold_start or force_live_probe:
                wait_budget = min(COLD_START_PROBE_WAIT_SECS, self.idle_timeout)
            else:
                wait_budget = (
                    HEALTH_BUSY_WAIT_SECS
                    if is_health_probe
                    else min(MODELS_BUSY_WAIT_SECS, self.idle_timeout)
                )
            deadline = time.monotonic() + wait_budget
            while not self._closed:
                if not force_live_probe and self.is_actively_serving():
                    return None
                rem = deadline - time.monotonic()
                if rem <= 0:
                    return None
                try:
                    slot = self._available.get(timeout=min(0.25, rem))
                    if self._closed:
                        self._available.put(slot)
                        return None
                    return slot
                except queue.Empty:
                    continue
            return None

        # Queue incoming inference requests cleanly with backpressure while
        # polling self._closed every 1s so proxy shutdown never stalls.
        deadline = time.monotonic() + self.idle_timeout
        while not self._closed:
            rem = deadline - time.monotonic()
            if rem <= 0:
                return None
            try:
                slot = self._available.get(timeout=min(1.0, rem))
                if self._closed:
                    self._available.put(slot)
                    return None
                return slot
            except queue.Empty:
                continue
        return None

    def _emit_fast_json_ok(
        self,
        body: bytes,
        content_type: str,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        extra_headers: Optional[List[List[str]]] = None,
    ) -> Tuple[bool, Optional[str]]:
        ctype = content_type or "application/json"
        headers: List[List[str]] = [
            ["Content-Type", ctype],
            ["Content-Length", str(len(body))],
        ]
        if extra_headers:
            headers.extend(extra_headers)
        try:
            on_meta(
                {
                    "status": 200,
                    "reason": "OK",
                    "content_type": ctype,
                    "headers": headers,
                }
            )
            if body:
                on_chunk(body)
        except _ClientDisconnected:
            return True, "Client disconnected"
        return True, None

    def _emit_fast_health_ok(
        self,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
    ) -> Tuple[bool, Optional[str]]:
        return self._emit_fast_json_ok(
            b'{"status":"ok"}',
            "application/json",
            on_meta,
            on_chunk,
        )

    def execute_forward(
        self,
        code: str,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        is_health_probe: bool = False,
        is_models_probe: bool = False,
        get_cached_models: Optional[Callable[[], Optional[Tuple[bytes, str]]]] = None,
        on_heartbeat: Optional[Callable[[], None]] = None,
        is_background_task: bool = False,
        force_live_probe: bool = False,
    ) -> Tuple[bool, Optional[str]]:
        """Execute forwarder snippet in a pooled Colab kernel (or `colab exec`
        fallback). Returns (meta_was_sent, error_message_if_any)."""
        if self._closed:
            return False, "Colab kernel proxy is shutting down"

        if self._use_subprocess_fallback:
            return self._execute_via_subprocess(
                code,
                on_meta,
                on_chunk,
                on_error,
                is_health_probe=is_health_probe,
                is_models_probe=is_models_probe,
                get_cached_models=get_cached_models,
                on_heartbeat=on_heartbeat,
                is_background_task=is_background_task,
                force_live_probe=force_live_probe,
            )

        slot = self._acquire_slot(
            is_health_probe=is_health_probe,
            is_models_probe=is_models_probe,
            is_background_task=is_background_task,
            force_live_probe=force_live_probe,
        )
        if slot is None:
            if self._closed:
                return False, "Colab kernel proxy is shutting down"
            if is_background_task:
                return False, "Skipped background task: no idle Colab kernel slot available"
            if not force_live_probe and is_health_probe and self.is_actively_serving():
                # Remote server is actively prefilling/streaming right now on the busy kernel(s).
                return self._emit_fast_health_ok(on_meta, on_chunk)
            if (
                not force_live_probe
                and is_models_probe
                and self.is_actively_serving()
                and get_cached_models is not None
            ):
                cached = get_cached_models()
                if cached is not None:
                    return self._emit_fast_json_ok(
                        cached[0],
                        cached[1],
                        on_meta,
                        on_chunk,
                        extra_headers=[["X-Colab-Proxy-Cache", "hit"]],
                    )
            return False, "Timed out waiting for an available Colab kernel slot"

        meta_sent_flag = [False]
        marked_healthy = [False]
        marked_in_flight = [False]
        current_attempt = [0]
        is_inference_req = not is_health_probe and not is_models_probe and not is_background_task
        exec_timeout = (
            min(PROBE_KERNEL_TIMEOUT_SECS, self.exec_timeout)
            if not is_inference_req
            else self.exec_timeout
        )

        def wrapped_on_meta(meta: Dict[str, Any]) -> None:
            if meta_sent_flag[0]:
                return
            status = int(meta.get("status", 0) or 0)
            out_meta = meta
            if current_attempt[0] > 0:
                out_meta = dict(meta)
                hdrs = list(meta.get("headers") or [])
                hdrs.append(["X-Colab-Proxy-Retry", str(current_attempt[0])])
                out_meta["headers"] = hdrs
                _log(
                    f"Kernel slot #{slot.slot_index} silent retry succeeded "
                    f"(attempt {current_attempt[0] + 1}, HTTP {status})."
                )
            on_meta(out_meta)
            meta_sent_flag[0] = True
            if status >= 500:
                _log(
                    f"Kernel slot #{slot.slot_index} remote HTTP {status} "
                    f"({meta.get('reason') or 'server error'})."
                )
            if 200 <= status < 300 and not is_background_task:
                self._mark_ever_succeeded(slot)
                if is_inference_req and not marked_healthy[0]:
                    marked_healthy[0] = True
                    self._mark_stream_healthy(slot, True)

        if is_inference_req:
            marked_in_flight[0] = True
            self._mark_stream_in_flight(slot, True)

        try:
            for attempt in range(2):
                current_attempt[0] = attempt
                if self._closed:
                    return meta_sent_flag[0], "Colab kernel proxy is shutting down"
                force_refresh = attempt > 0
                rt: Any = None
                attempt_started = time.monotonic()
                try:
                    url, token = self._get_fresh_credentials(force=force_refresh)
                    if self._closed:
                        return meta_sent_flag[0], "Colab kernel proxy is shutting down"
                    rt = slot.ensure_runtime(url, token)
                    if rt is None or self._closed:
                        if rt is not None:
                            slot.close_connection(permanent=True)
                            _KernelSlot._stop_runtime(rt)
                        return meta_sent_flag[0], "Colab kernel proxy is shutting down"
                    decoder = _StreamLineDecoder(
                        wrapped_on_meta,
                        on_chunk,
                        on_error,
                        on_heartbeat=on_heartbeat,
                    )

                    def output_hook(out: Dict[str, Any]) -> None:
                        if not isinstance(out, dict):
                            return
                        otype = out.get("output_type")
                        if otype == "stream" and out.get("name", "stdout") == "stdout":
                            raw_text = out.get("text") or ""
                            if isinstance(raw_text, list):
                                raw_text = "".join(
                                    str(part) for part in raw_text if part is not None
                                )
                            elif not isinstance(raw_text, str):
                                raw_text = str(raw_text)
                            if raw_text:
                                decoder.feed(raw_text)
                        elif otype == "error":
                            ename = out.get("ename", "Error")
                            evalue = out.get("evalue", "")
                            if ename != "SystemExit":
                                decoder.stream_error = f"Kernel error: {ename}: {evalue}"

                    outputs = rt.execute_code(
                        code,
                        output_hook=output_hook,
                        timeout=exec_timeout,
                    )
                    decoder.finish()
                    self._sync_slot_ids(slot, rt)

                    # Inspect outputs for reply-only synthesized errors not delivered to output_hook.
                    if not decoder.stream_error:
                        for out in outputs or []:
                            if isinstance(out, dict) and out.get("output_type") == "error":
                                ename = out.get("ename", "Error")
                                evalue = out.get("evalue", "")
                                if ename != "SystemExit":
                                    decoder.stream_error = f"Kernel error: {ename}: {evalue}"
                                    break

                    if decoder.stream_error:
                        if attempt == 0 and not meta_sent_flag[0] and not self._closed:
                            with slot._lock:
                                slot.kernel_id = None
                                slot.session_id = None
                            slot.close_connection()
                            _log(
                                f"Kernel slot #{slot.slot_index} pre-meta stream error "
                                f"({decoder.stream_error}); clearing kernel_id and retrying on a fresh kernel."
                            )
                            continue
                        return meta_sent_flag[0], decoder.stream_error

                    if not decoder.meta_received:
                        if attempt == 0 and not meta_sent_flag[0] and not self._closed:
                            with slot._lock:
                                slot.kernel_id = None
                                slot.session_id = None
                            slot.close_connection()
                            _log(
                                f"Kernel slot #{slot.slot_index} returned no HTTP metadata "
                                "before response; clearing kernel_id and retrying on a fresh kernel."
                            )
                            continue
                        slot.close_connection()
                        if self._closed:
                            return False, "Colab kernel proxy is shutting down"
                        return False, "Colab kernel returned no HTTP response metadata"

                    if not decoder.ended:
                        return (
                            meta_sent_flag[0],
                            "Remote response stream ended prematurely without end marker",
                        )

                    return True, None
                except _ClientDisconnected:
                    self._sync_slot_ids(slot, rt)
                    self._best_effort_interrupt(slot)
                    slot.close_connection()
                    return meta_sent_flag[0], "Client disconnected"
                except TimeoutError as exc:
                    elapsed = time.monotonic() - attempt_started
                    self._sync_slot_ids(slot, rt)
                    self._best_effort_interrupt(slot)
                    if not meta_sent_flag[0]:
                        with slot._lock:
                            slot.kernel_id = None
                            slot.session_id = None
                    slot.close_connection()
                    # Pre-meta TimeoutError indicates a stale/wedged kernel or
                    # handshake stall: clear kernel_id/session_id, refresh the
                    # proxy token, and retry once on a fresh kernel.
                    if (
                        attempt == 0
                        and not meta_sent_flag[0]
                        and not self._closed
                        and (
                            not is_inference_req
                            or elapsed < min(90.0, self.idle_timeout * 0.5)
                        )
                    ):
                        _log(
                            f"Kernel slot #{slot.slot_index} pre-meta timeout after "
                            f"{elapsed:.1f}s; clearing kernel_id and retrying on a fresh kernel."
                        )
                        continue
                    return meta_sent_flag[0], f"Colab kernel execution timed out: {exc}"
                except SystemExit as exc:
                    self._sync_slot_ids(slot, rt)
                    slot.close_connection()
                    return (
                        meta_sent_flag[0],
                        f"Colab authentication (ADC/CLI) exited unexpectedly (code {exc.code})",
                    )
                except Exception as exc:
                    self._sync_slot_ids(slot, rt)
                    if rt is not None:
                        self._best_effort_interrupt(slot)
                    formatted = _format_exc_with_status(exc)
                    err_low = formatted.lower()
                    err_status, _ = _classify_colab_error(formatted, exc)
                    will_retry = (
                        attempt == 0
                        and not meta_sent_flag[0]
                        and not self._closed
                        and not (rt is None and err_status in (401, 403))
                    )
                    if meta_sent_flag[0]:
                        _log(
                            f"Kernel slot #{slot.slot_index} mid-stream error ({formatted}); "
                            "retiring kernel to prevent orphaned cell stalls."
                        )
                        self._retire_slot_kernel(slot)
                    elif (
                        will_retry
                        or "404" in err_low
                        or "kernel not found" in err_low
                        or "no such kernel" in err_low
                        or "kernel died" in err_low
                    ):
                        with slot._lock:
                            slot.kernel_id = None
                            slot.session_id = None
                    slot.close_connection()
                    if will_retry:
                        _log(
                            f"Kernel slot #{slot.slot_index} pre-meta error ({formatted}); "
                            "clearing kernel_id, refreshing token, and retrying on a fresh kernel."
                        )
                        continue
                    return meta_sent_flag[0], f"Colab kernel execution failed: {formatted}"
                finally:
                    if self._closed and rt is not None:
                        slot.close_connection(permanent=True)
                        _KernelSlot._stop_runtime(rt)
            return meta_sent_flag[0], "Colab kernel execution failed after retry"
        finally:
            if marked_healthy[0]:
                self._mark_stream_healthy(slot, False)
            if marked_in_flight[0]:
                self._mark_stream_in_flight(slot, False)
            if self._closed:
                slot.close_connection(permanent=True)
            self._available.put(slot)

    def _execute_via_subprocess(
        self,
        code: str,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        is_health_probe: bool = False,
        is_models_probe: bool = False,
        get_cached_models: Optional[Callable[[], Optional[Tuple[bytes, str]]]] = None,
        on_heartbeat: Optional[Callable[[], None]] = None,
        is_background_task: bool = False,
        force_live_probe: bool = False,
    ) -> Tuple[bool, Optional[str]]:
        if not self.colab_bin:
            return False, "Neither colab_cli Python SDK nor 'colab' binary is available"

        if is_background_task and self.is_actively_serving():
            return False, "Skipped background task while inference is active"

        acquired = self._subprocess_lock.acquire(blocking=False)
        if not acquired:
            if is_background_task:
                return False, "Skipped background task: Colab subprocess slot busy"
            with self._active_streams_lock:
                cold_start = not self._has_ever_succeeded
            if is_health_probe:
                if not force_live_probe and self.is_actively_serving():
                    return self._emit_fast_health_ok(on_meta, on_chunk)
                wait_budget = (
                    min(COLD_START_PROBE_WAIT_SECS, self.idle_timeout)
                    if (cold_start or force_live_probe)
                    else HEALTH_BUSY_WAIT_SECS
                )
                deadline = time.monotonic() + wait_budget
                while not acquired and not self._closed:
                    if not force_live_probe and self.is_actively_serving():
                        return self._emit_fast_health_ok(on_meta, on_chunk)
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        break
                    acquired = self._subprocess_lock.acquire(timeout=min(0.25, rem))
                if not acquired:
                    if not force_live_probe and self.is_actively_serving():
                        return self._emit_fast_health_ok(on_meta, on_chunk)
                    return False, "Timed out waiting for Colab subprocess slot"
            elif is_models_probe:
                if (
                    not force_live_probe
                    and self.is_actively_serving()
                    and get_cached_models is not None
                ):
                    cached = get_cached_models()
                    if cached is not None:
                        return self._emit_fast_json_ok(
                            cached[0],
                            cached[1],
                            on_meta,
                            on_chunk,
                            extra_headers=[["X-Colab-Proxy-Cache", "hit"]],
                        )
                wait_budget = (
                    min(COLD_START_PROBE_WAIT_SECS, self.idle_timeout)
                    if (cold_start or force_live_probe)
                    else min(MODELS_BUSY_WAIT_SECS, self.idle_timeout)
                )
                deadline = time.monotonic() + wait_budget
                while not acquired and not self._closed:
                    if (
                        not force_live_probe
                        and self.is_actively_serving()
                        and get_cached_models is not None
                    ):
                        cached = get_cached_models()
                        if cached is not None:
                            return self._emit_fast_json_ok(
                                cached[0],
                                cached[1],
                                on_meta,
                                on_chunk,
                                extra_headers=[["X-Colab-Proxy-Cache", "hit"]],
                            )
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        break
                    acquired = self._subprocess_lock.acquire(timeout=min(0.25, rem))
                if not acquired:
                    if (
                        not force_live_probe
                        and self.is_actively_serving()
                        and get_cached_models is not None
                    ):
                        cached = get_cached_models()
                        if cached is not None:
                            return self._emit_fast_json_ok(
                                cached[0],
                                cached[1],
                                on_meta,
                                on_chunk,
                                extra_headers=[["X-Colab-Proxy-Cache", "hit"]],
                            )
                    return False, "Timed out waiting for Colab subprocess slot"
            else:
                acquired = self._subprocess_lock.acquire(timeout=self.idle_timeout)
                if not acquired:
                    return False, "Timed out waiting for Colab subprocess slot"

        is_inference_req = (
            not is_health_probe and not is_models_probe and not is_background_task
        )
        subproc_timeout = (
            min(PROBE_KERNEL_TIMEOUT_SECS, self.exec_timeout)
            if not is_inference_req
            else self.exec_timeout
        )
        cmd: List[str] = [self.colab_bin]
        if self.config_path:
            cmd.extend(["--config", self.config_path])
        cmd.extend(["--auth", self.auth_mode])
        cmd.extend(
            [
                "exec",
                "-s",
                self.session_name,
                "--timeout",
                str(max(10, int(round(subproc_timeout)))),
            ]
        )

        meta_sent = [False]
        marked_healthy = [False]
        marked_in_flight = [False]
        proc: Optional[subprocess.Popen[bytes]] = None
        stdin_thread: Optional[threading.Thread] = None
        stderr_thread: Optional[threading.Thread] = None
        stderr_chunks: List[bytes] = []
        stderr_total = [0]
        stdout_fallback: List[str] = []
        stdout_fallback_len = [0]

        def wrapped_on_meta(meta: Dict[str, Any]) -> None:
            if meta_sent[0]:
                return
            status = int(meta.get("status", 0) or 0)
            on_meta(meta)
            meta_sent[0] = True
            if 200 <= status < 300 and not is_background_task:
                self._mark_ever_succeeded()
                if is_inference_req and not marked_healthy[0]:
                    marked_healthy[0] = True
                    self._mark_stream_healthy(None, True)

        if is_inference_req:
            marked_in_flight[0] = True
            self._mark_stream_in_flight(None, True)

        try:
            with self._lock:
                if self._closed:
                    return False, "Colab kernel proxy is shutting down"

            decoder = _StreamLineDecoder(
                wrapped_on_meta,
                on_chunk,
                on_error,
                on_heartbeat=on_heartbeat,
            )
            sub_env = os.environ.copy()
            if not sub_env.get("REQUEST_TIMEOUT", "").strip():
                sub_env["REQUEST_TIMEOUT"] = DEFAULT_WS_REQUEST_TIMEOUT_SECS
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=sub_env,
            )
            with self._lock:
                if self._closed:
                    # Proxy closed concurrently with Popen creation.
                    try:
                        proc.terminate()
                    except Exception:
                        pass
                    return False, "Colab kernel proxy is shutting down"
                self._active_subproc = proc

            assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None

            stdin_bytes = code.encode("utf-8")

            def _write_stdin(pipe: Any) -> None:
                try:
                    pipe.write(stdin_bytes)
                    pipe.flush()
                except Exception:
                    pass
                finally:
                    try:
                        pipe.close()
                    except Exception:
                        pass

            def _drain_stderr(pipe: Any) -> None:
                try:
                    while True:
                        chunk = pipe.read(4096)
                        if not chunk:
                            break
                        rem = SUBPROCESS_STDERR_CAP_BYTES - stderr_total[0]
                        if rem > 0:
                            take = chunk[:rem]
                            stderr_chunks.append(take)
                            stderr_total[0] += len(take)
                except Exception:
                    pass
                finally:
                    try:
                        pipe.close()
                    except Exception:
                        pass

            stdin_thread = threading.Thread(
                target=_write_stdin, args=(proc.stdin,), daemon=True
            )
            stderr_thread = threading.Thread(
                target=_drain_stderr, args=(proc.stderr,), daemon=True
            )
            stdin_thread.start()
            stderr_thread.start()

            utf8_dec = codecs.getincrementaldecoder("utf-8")(errors="replace")
            while True:
                raw_chunk = proc.stdout.read(4096)
                if not raw_chunk:
                    tail_txt = utf8_dec.decode(b"", final=True)
                    if tail_txt:
                        if not decoder.meta_received and stdout_fallback_len[0] < 4096:
                            take_txt = tail_txt[: 4096 - stdout_fallback_len[0]]
                            stdout_fallback.append(take_txt)
                            stdout_fallback_len[0] += len(take_txt)
                        decoder.feed(tail_txt)
                    break
                chunk_txt = utf8_dec.decode(raw_chunk, final=False)
                if not chunk_txt:
                    continue
                if (
                    not decoder.meta_received
                    and stdout_fallback_len[0] < 4096
                    and not chunk_txt.lstrip("\r\n").startswith(
                        (
                            META_PREFIX,
                            CHUNK_PREFIX,
                            ERR_PREFIX,
                            END_MARKER,
                            HEARTBEAT_MARKER,
                        )
                    )
                ):
                    take_txt = chunk_txt[: 4096 - stdout_fallback_len[0]]
                    stdout_fallback.append(take_txt)
                    stdout_fallback_len[0] += len(take_txt)
                decoder.feed(chunk_txt)
                if decoder.stream_error:
                    break
            decoder.finish()

            rc = proc.wait(timeout=15)
            stderr_thread.join(timeout=5.0)
            stdin_thread.join(timeout=2.0)

            stderr_txt = b"".join(stderr_chunks).decode("utf-8", errors="replace").strip()
            if decoder.stream_error:
                return meta_sent[0], decoder.stream_error
            if not decoder.meta_received:
                stdout_txt = "".join(stdout_fallback).strip()
                combined = "\n".join(p for p in (stderr_txt, stdout_txt) if p)
                detail = combined or f"colab exec exited with code {rc}"
                return False, detail
            if not decoder.ended:
                detail = (
                    f"Remote response stream ended prematurely without end marker ({stderr_txt})"
                    if stderr_txt
                    else "Remote response stream ended prematurely without end marker"
                )
                return meta_sent[0], detail
            return True, None
        except _ClientDisconnected:
            if proc is not None and proc.poll() is None:
                try:
                    proc.terminate()
                except Exception:
                    pass
            return meta_sent[0], "Client disconnected"
        except Exception as exc:
            return meta_sent[0], f"colab exec fallback failed: {exc}"
        finally:
            if marked_healthy[0]:
                self._mark_stream_healthy(None, False)
            if marked_in_flight[0]:
                self._mark_stream_in_flight(None, False)
            if proc is not None:
                with self._lock:
                    if self._active_subproc is proc:
                        self._active_subproc = None
                if proc.poll() is None:
                    try:
                        proc.kill()
                    except Exception:
                        pass
                try:
                    proc.wait(timeout=5)
                except Exception:
                    pass
            if stdin_thread is not None and stdin_thread.is_alive():
                stdin_thread.join(timeout=1.0)
            if stderr_thread is not None and stderr_thread.is_alive():
                stderr_thread.join(timeout=1.0)
            if proc is not None:
                for pipe in (proc.stdin, proc.stdout, proc.stderr):
                    if pipe is not None:
                        try:
                            pipe.close()
                        except Exception:
                            pass
            self._subprocess_lock.release()

    def close(self) -> None:
        self._prewarm_stop.set()
        with self._lock:
            if self._closed:
                return
            self._closed = True
            slots = list(self._all_slots)
            sess = self._session
            subproc = self._active_subproc
            self._active_subproc = None

        if subproc is not None:
            try:
                if subproc.poll() is None:
                    subproc.terminate()
                    try:
                        subproc.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        subproc.kill()
                        subproc.wait(timeout=5)
                else:
                    subproc.wait(timeout=1)
            except Exception:
                pass

        if not slots:
            return

        def _close_slot(slot: _KernelSlot) -> None:
            try:
                if slot.has_runtime():
                    self._best_effort_interrupt(slot)
                slot.close_connection(permanent=True)
                with slot._lock:
                    kid = slot.kernel_id
                    slot_url = slot.url
                    slot_token = slot.token
                if slot.owned and kid:
                    del_url = (
                        str(sess.url)
                        if sess is not None and getattr(sess, "url", None)
                        else slot_url
                    )
                    del_token = (
                        str(sess.token)
                        if sess is not None and getattr(sess, "token", None)
                        else slot_token
                    )
                    if del_url and del_token:
                        self._delete_secondary_kernel(del_url, del_token, kid)
            except Exception:
                pass

        executor = concurrent.futures.ThreadPoolExecutor(
            max_workers=min(len(slots), 8),
            thread_name_prefix="colab-close",
        )
        try:
            futs = [executor.submit(_close_slot, slot) for slot in slots]
            concurrent.futures.wait(futs, timeout=1.5)
        finally:
            executor.shutdown(wait=False, cancel_futures=True)


class _ProxyHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(
        self,
        server_address: Tuple[str, int],
        handler_cls: type[BaseHTTPRequestHandler],
        pool: _ColabKernelPool,
        local_key: str,
        remote_port: int,
        remote_key_file: str,
        default_model: Optional[str] = None,
        local_key_file: Optional[str] = None,
    ) -> None:
        host, port = server_address
        try:
            req_ip = ipaddress.ip_address(host)
        except ValueError as exc:
            raise ValueError(
                f"Refusing to bind non-IP / non-loopback address {host!r}"
            ) from exc
        if not req_ip.is_loopback:
            raise ValueError(f"Refusing to bind non-loopback address {host!r}")
        if req_ip.version == 6:
            self.address_family = socket.AF_INET6
        super().__init__((str(req_ip), port), handler_cls)
        bound_host = str(self.server_address[0])
        if not ipaddress.ip_address(bound_host).is_loopback:
            try:
                self.server_close()
            except Exception:
                pass
            raise ValueError(f"Refusing non-loopback bound address {bound_host!r}")
        self.pool = pool
        self.local_key = local_key
        self.local_key_file = local_key_file
        self._local_key_lock = threading.Lock()
        self._local_key_stat: Optional[Tuple[int, int]] = None
        if local_key_file:
            try:
                st = os.stat(local_key_file)
                self._local_key_stat = (st.st_mtime_ns, st.st_ino)
            except OSError:
                pass
        self.remote_port = remote_port
        self.remote_key_file = remote_key_file
        self._models_cache_lock = threading.Lock()
        self.cached_models_body: Optional[bytes] = None
        self.cached_models_content_type: str = "application/json"
        self._prefetch_lock = threading.Lock()
        self._prefetch_active: Dict[Tuple[str, str], float] = {}
        self.default_model: Optional[str] = (
            default_model.strip()
            if isinstance(default_model, str) and default_model.strip()
            else None
        )

    def get_local_key(self) -> str:
        key_file = self.local_key_file
        if not key_file:
            return self.local_key
        try:
            st = os.stat(key_file)
            sig = (st.st_mtime_ns, st.st_ino)
        except OSError:
            return self.local_key
        with self._local_key_lock:
            if sig != self._local_key_stat:
                try:
                    new_key = _load_key_file(key_file)
                    self.local_key = new_key
                    self._local_key_stat = sig
                    _log("Reloaded rotated local API key file.")
                except Exception as exc:
                    _log(
                        f"Failed reloading local API key file ({exc}); keeping previous key."
                    )
            return self.local_key

    def set_cached_models(self, body: bytes, content_type: Optional[str]) -> None:
        if not body or len(body) > MAX_CACHED_MODELS_BYTES:
            return
        try:
            parsed = json.loads(body.decode("utf-8"))
            if (
                not isinstance(parsed, dict)
                or not isinstance(parsed.get("data"), list)
                or not parsed["data"]
            ):
                return
        except Exception:
            return
        ctype = (
            content_type.strip()
            if isinstance(content_type, str) and content_type.strip()
            else "application/json"
        )
        with self._models_cache_lock:
            self.cached_models_body = body
            self.cached_models_content_type = ctype

    def get_cached_models(self) -> Optional[Tuple[bytes, str]]:
        with self._models_cache_lock:
            if self.cached_models_body is not None:
                return self.cached_models_body, self.cached_models_content_type
            model_id = self.default_model
        if not model_id:
            return None
        payload = json.dumps(
            {
                "object": "list",
                "data": [
                    {
                        "id": model_id,
                        "object": "model",
                        "owned_by": "colab",
                    }
                ],
            },
            separators=(",", ":"),
        ).encode("utf-8")
        return payload, "application/json"


class _ProxyRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True
    timeout = REQUEST_READ_TIMEOUT_SECS
    server: _ProxyHTTPServer  # type: ignore[assignment]

    def setup(self) -> None:
        self.timeout = min(REQUEST_READ_TIMEOUT_SECS, self.server.pool.idle_timeout)
        super().setup()
        try:
            self.connection.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass

    def log_message(self, format: str, *args: Any) -> None:
        # Suppress default per-request stderr spam and never risk logging auth tokens.
        return

    def _send_json_error(self, status: int, message: str, err_type: str) -> None:
        safe_message = _redact_secrets(message)
        payload = json.dumps(
            {"error": {"message": safe_message, "type": err_type}},
            separators=(",", ":"),
        ).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(payload)
                self.wfile.flush()
        except Exception:
            pass
        self.close_connection = True

    def _is_health_path(self) -> bool:
        path_only = self.path.split("?", 1)[0]
        return path_only == "/health"

    def _is_models_path(self) -> bool:
        path_only = self.path.split("?", 1)[0].rstrip("/")
        return path_only in ("/v1/models", "/models")

    def _is_force_live_probe(self) -> bool:
        hdr = (self.headers.get("X-Colab-Force-Live-Probe") or "").strip().lower()
        if hdr in ("1", "true", "yes"):
            return True
        if "?" in self.path:
            qs = urllib.parse.parse_qs(self.path.split("?", 1)[1], keep_blank_values=False)
            for val in qs.get("live", ()):
                if val.strip().lower() in ("1", "true", "yes"):
                    return True
        return False

    def _send_cached_models(self, body: bytes, content_type: str) -> None:
        try:
            self.send_response(200, "OK")
            self.send_header("Content-Type", content_type or "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("X-Colab-Proxy-Cache", "hit")
            self.send_header("Connection", "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)
                self.wfile.flush()
        except Exception:
            pass
        self.close_connection = True

    def _check_local_auth(self) -> bool:
        # Allow unauthenticated GET/HEAD /health matching llama-server semantics.
        if self._is_health_path() and self.command in ("GET", "HEAD"):
            return True
        auth_header = self.headers.get("Authorization", "")
        if not auth_header:
            return False
        parts = auth_header.split(None, 1)
        if len(parts) != 2 or parts[0].lower() != "bearer":
            return False
        provided = parts[1].strip()
        if not provided:
            return False
        return hmac.compare_digest(
            provided.encode("utf-8"),
            self.server.get_local_key().encode("utf-8"),
        )

    def _read_request_body(self) -> Optional[bytes]:
        try:
            return self._read_request_body_inner()
        except TimeoutError:
            self._send_json_error(
                408, "Timed out reading request body", "invalid_request_error"
            )
            return None
        except OSError:
            self.close_connection = True
            return None

    def _read_request_body_inner(self) -> Optional[bytes]:
        transfer_encoding = (self.headers.get("Transfer-Encoding") or "").lower()
        if "chunked" in transfer_encoding:
            chunks: List[bytes] = []
            total = 0
            saw_terminator = False
            while True:
                size_line = self.rfile.readline(65536)
                if not size_line or not size_line.endswith(b"\n"):
                    self._send_json_error(
                        400, "Truncated chunked request body", "invalid_request_error"
                    )
                    return None
                size_str = size_line.split(b";", 1)[0].strip()
                if not size_str or not all(
                    c in b"0123456789abcdefABCDEF" for c in size_str
                ):
                    self._send_json_error(
                        400, "Invalid chunked request encoding", "invalid_request_error"
                    )
                    return None
                try:
                    chunk_len = int(size_str, 16)
                except ValueError:
                    self._send_json_error(
                        400, "Invalid chunked request encoding", "invalid_request_error"
                    )
                    return None
                if chunk_len < 0:
                    self._send_json_error(
                        400, "Invalid chunked request encoding", "invalid_request_error"
                    )
                    return None
                if chunk_len == 0:
                    # Consume trailing CRLF / trailer headers.
                    while True:
                        trailer = self.rfile.readline(65536)
                        if not trailer:
                            self._send_json_error(
                                400,
                                "Truncated chunked request terminator",
                                "invalid_request_error",
                            )
                            return None
                        if trailer in (b"\r\n", b"\n"):
                            break
                        if not trailer.endswith(b"\n"):
                            self._send_json_error(
                                400,
                                "Invalid chunked request trailer",
                                "invalid_request_error",
                            )
                            return None
                    saw_terminator = True
                    break
                total += chunk_len
                if total > MAX_REQUEST_BODY_BYTES:
                    self._send_json_error(
                        413, "Request body exceeds proxy limit", "invalid_request_error"
                    )
                    return None
                data = self.rfile.read(chunk_len)
                if len(data) != chunk_len:
                    self._send_json_error(
                        400, "Truncated chunked request body", "invalid_request_error"
                    )
                    return None
                crlf = self.rfile.read(2)
                if crlf != b"\r\n":
                    self._send_json_error(
                        400,
                        "Invalid chunked request terminator",
                        "invalid_request_error",
                    )
                    return None
                chunks.append(data)
            if not saw_terminator:
                self._send_json_error(
                    400,
                    "Missing terminating zero-length chunk",
                    "invalid_request_error",
                )
                return None
            return b"".join(chunks)

        cl_raw = self.headers.get("Content-Length")
        if not cl_raw:
            return b""
        cl_stripped = cl_raw.strip()
        if cl_stripped.startswith("-"):
            self._send_json_error(
                400, "Invalid negative Content-Length header", "invalid_request_error"
            )
            return None
        if not (cl_stripped.isascii() and cl_stripped.isdigit()):
            self._send_json_error(
                400, "Invalid Content-Length header", "invalid_request_error"
            )
            return None
        cl = int(cl_stripped)
        if cl < 0:
            self._send_json_error(
                400, "Invalid negative Content-Length header", "invalid_request_error"
            )
            return None
        if cl > MAX_REQUEST_BODY_BYTES:
            self._send_json_error(
                413, "Request body exceeds proxy limit", "invalid_request_error"
            )
            return None
        if cl == 0:
            return b""
        data = self.rfile.read(cl)
        if len(data) != cl:
            self._send_json_error(
                400, "Truncated request body", "invalid_request_error"
            )
            return None
        return data

    def _handle_proxy_request(self) -> None:
        self.close_connection = True
        is_health = self._is_health_path()
        is_unauth_health = is_health and self.command in ("GET", "HEAD")
        is_models_get = self._is_models_path() and self.command in ("GET", "HEAD")
        force_live_probe = (is_unauth_health or is_models_get) and self._is_force_live_probe()

        if not self._check_local_auth():
            self._send_json_error(
                401,
                "Missing or invalid Bearer API key",
                "authentication_error",
            )
            return

        if is_models_get and not force_live_probe and self.server.pool.is_actively_serving():
            cached = self.server.get_cached_models()
            if cached is not None:
                self._send_cached_models(cached[0], cached[1])
                return

        if is_unauth_health or is_models_get:
            body: Optional[bytes] = b""
        else:
            body = self._read_request_body()
            if body is None:
                return

        try:
            self.connection.settimeout(self.server.pool.idle_timeout)
        except Exception:
            pass

        forward_headers: List[Tuple[str, str]] = []
        for k, v in self.headers.items():
            kl = k.lower()
            if kl in HOP_BY_HOP_HEADERS or kl in (
                "host",
                "authorization",
                "content-length",
                "expect",
                "x-colab-force-live-probe",
            ):
                continue
            forward_headers.append((k, v))

        is_lightweight_probe = is_unauth_health or is_models_get
        code = _build_remote_forwarder_code(
            remote_port=self.server.remote_port,
            method=self.command,
            path=self.path,
            headers=forward_headers,
            body=body,
            remote_key_file=self.server.remote_key_file,
            send_auth=not is_health,
            remote_timeout=(
                PROBE_REMOTE_TIMEOUT_SECS
                if is_lightweight_probe
                else self.server.pool.idle_timeout
            ),
            send_heartbeat=not is_lightweight_probe,
        )

        write_lock = threading.Lock()
        response_started = [False]
        use_chunked = [False]
        is_sse = [False]
        client_broken = [False]
        last_write_monotonic = [time.monotonic()]
        keepalive_stop = threading.Event()
        keepalive_thread: List[Optional[threading.Thread]] = [None]
        models_resp_status = [0]
        models_resp_ctype = ["application/json"]
        models_was_cache_hit = [False]
        models_capture_chunks: List[bytes] = []
        models_capture_bytes = [0]
        models_capture_overflow = [False]

        def _write_chunk_locked(data: bytes) -> None:
            header = f"{len(data):x}\r\n".encode("ascii")
            self.wfile.write(header)
            self.wfile.write(data)
            self.wfile.write(b"\r\n")
            self.wfile.flush()
            last_write_monotonic[0] = time.monotonic()

        def _maybe_send_sse_keepalive(min_idle_secs: float = HEARTBEAT_INTERVAL_SECS) -> None:
            with write_lock:
                if (
                    not response_started[0]
                    or not use_chunked[0]
                    or not is_sse[0]
                    or client_broken[0]
                    or keepalive_stop.is_set()
                ):
                    return
                if (time.monotonic() - last_write_monotonic[0]) < min_idle_secs:
                    return
                try:
                    _write_chunk_locked(SSE_KEEPALIVE_BYTES)
                except Exception:
                    client_broken[0] = True

        def _sse_keepalive_worker() -> None:
            while not keepalive_stop.wait(5.0):
                if client_broken[0]:
                    return
                _maybe_send_sse_keepalive(HEARTBEAT_INTERVAL_SECS)

        def on_meta(meta: Dict[str, Any]) -> None:
            with write_lock:
                if response_started[0] or client_broken[0]:
                    return
                status = int(meta.get("status", 502) or 502)
                reason = str(meta.get("reason") or "")
                raw_headers = meta.get("headers") or []
                no_body_status = status in (204, 304) or (100 <= status < 200)
                is_head = self.command == "HEAD"
                has_body = (not is_head) and (not no_body_status)
                use_chunked[0] = has_body
                detected_ctype = str(meta.get("content_type") or "").strip()
                if is_models_get and self.command == "GET":
                    models_resp_status[0] = status
                    if detected_ctype:
                        models_resp_ctype[0] = detected_ctype
                try:
                    self.send_response(status, reason if reason else None)
                    saw_content_type = False
                    for item in raw_headers:
                        if not isinstance(item, (list, tuple)) or len(item) != 2:
                            continue
                        hk, hv = str(item[0]), str(item[1])
                        hkl = hk.lower()
                        if hkl in HOP_BY_HOP_HEADERS or hkl in ("server", "date"):
                            continue
                        if hkl == "content-length":
                            if is_head and not no_body_status:
                                self.send_header(hk, hv)
                            continue
                        if hkl == "content-type":
                            saw_content_type = True
                            if hv.strip():
                                detected_ctype = hv.strip()
                                if is_models_get and self.command == "GET":
                                    models_resp_ctype[0] = detected_ctype
                        if hkl == "x-colab-proxy-cache":
                            models_was_cache_hit[0] = True
                        self.send_header(hk, hv)
                    if not saw_content_type and not no_body_status:
                        if detected_ctype:
                            self.send_header("Content-Type", detected_ctype)
                        elif has_body:
                            self.send_header("Content-Type", "application/octet-stream")
                    if has_body:
                        self.send_header("Transfer-Encoding", "chunked")
                        self.send_header("X-Accel-Buffering", "no")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.flush()
                    response_started[0] = True
                    last_write_monotonic[0] = time.monotonic()
                    is_sse[0] = (
                        has_body
                        and 200 <= status < 300
                        and "text/event-stream" in detected_ctype.lower()
                    )
                    if is_sse[0] and keepalive_thread[0] is None:
                        t = threading.Thread(target=_sse_keepalive_worker, daemon=True)
                        keepalive_thread[0] = t
                        t.start()
                except Exception as exc:
                    client_broken[0] = True
                    raise _ClientDisconnected(
                        "Client disconnected while writing response headers"
                    ) from exc

        def on_chunk(data: bytes) -> None:
            if not data:
                return
            with write_lock:
                if not response_started[0] or not use_chunked[0] or client_broken[0]:
                    return
                if (
                    is_models_get
                    and self.command == "GET"
                    and 200 <= models_resp_status[0] < 300
                    and not models_capture_overflow[0]
                ):
                    if models_capture_bytes[0] + len(data) <= MAX_CACHED_MODELS_BYTES:
                        models_capture_chunks.append(data)
                        models_capture_bytes[0] += len(data)
                    else:
                        models_capture_chunks.clear()
                        models_capture_overflow[0] = True
                try:
                    _write_chunk_locked(data)
                except Exception as exc:
                    client_broken[0] = True
                    raise _ClientDisconnected(
                        "Client disconnected while streaming response body"
                    ) from exc

        def on_heartbeat() -> None:
            _maybe_send_sse_keepalive(min_idle_secs=10.0)

        safe_path = self.path.split("?", 1)[0]

        def on_error(msg: str) -> None:
            _log(
                f"Remote stream error on {self.command} {safe_path}: "
                f"{_redact_secrets(msg)}"
            )

        try:
            meta_sent, err = self.server.pool.execute_forward(
                code=code,
                on_meta=on_meta,
                on_chunk=on_chunk,
                on_error=on_error,
                is_health_probe=is_unauth_health,
                is_models_probe=is_models_get,
                get_cached_models=self.server.get_cached_models if is_models_get else None,
                on_heartbeat=on_heartbeat,
                force_live_probe=force_live_probe,
            )
        finally:
            keepalive_stop.set()
            kt = keepalive_thread[0]
            if kt is not None and kt.is_alive():
                kt.join(timeout=1.0)

        if (
            is_models_get
            and self.command == "GET"
            and err is None
            and not models_was_cache_hit[0]
            and not models_capture_overflow[0]
            and 200 <= models_resp_status[0] < 300
            and models_capture_chunks
        ):
            self.server.set_cached_models(
                b"".join(models_capture_chunks),
                models_resp_ctype[0],
            )

        if not response_started[0] and not meta_sent and not client_broken[0]:
            err_msg = err or "Colab kernel proxy failed to reach remote inference server"
            err_status, err_type = _classify_colab_error(err_msg)
            if err_status >= 500:
                _log(
                    f"Proxy HTTP {err_status} on {self.command} {safe_path}: "
                    f"{_redact_secrets(err_msg)}"
                )
            self._send_json_error(
                err_status,
                err_msg,
                err_type,
            )
            return

        with write_lock:
            if response_started[0] and use_chunked[0] and not client_broken[0] and err is None:
                try:
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                except Exception:
                    pass

    def do_GET(self) -> None:
        self._handle_proxy_request()

    def _send_prefetch_json(self, status: int, obj: Dict[str, Any]) -> None:
        resp = json.dumps(obj).encode("utf-8")
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.send_header("Connection", "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(resp)
                self.wfile.flush()
        except Exception:
            pass
        self.close_connection = True

    def _handle_prefetch_request(self) -> None:
        self.close_connection = True
        if not self._check_local_auth():
            self._send_json_error(
                401,
                "Invalid or missing bearer token",
                "authentication_error",
            )
            return
        body = self._read_request_body()
        if body is None:
            return
        if len(body) > 16384:
            self._send_json_error(413, "Prefetch payload too large", "invalid_request_error")
            return
        try:
            payload = json.loads(body.decode("utf-8") or "{}")
        except Exception:
            self._send_json_error(400, "Invalid JSON body", "invalid_request_error")
            return
        if not isinstance(payload, dict):
            self._send_json_error(400, "JSON object expected", "invalid_request_error")
            return
        raw_repo = payload.get("hf_repo")
        raw_file = payload.get("hf_file")
        raw_model = payload.get("model_id")
        raw_token = payload.get("hf_token")
        hf_repo = raw_repo.strip() if isinstance(raw_repo, str) else ""
        hf_file = raw_file.strip() if isinstance(raw_file, str) and raw_file.strip() else None
        model_id = raw_model.strip() if isinstance(raw_model, str) else ""
        hf_token = (
            raw_token.strip()
            if isinstance(raw_token, str) and raw_token.strip()
            else None
        )
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*/[A-Za-z0-9][A-Za-z0-9._-]*", hf_repo) or len(hf_repo) > 256:
            self._send_prefetch_json(200, {"queued": False, "reason": "no_hf_repo"})
            return
        if hf_file is not None and (
            len(hf_file) > 512
            or hf_file.startswith("/")
            or "\\" in hf_file
            or "?" in hf_file
            or "#" in hf_file
            or any(ord(c) < 32 or ord(c) == 127 for c in hf_file)
            or any(seg in ("", ".", "..") for seg in hf_file.split("/"))
        ):
            self._send_json_error(400, "Invalid hf_file path", "invalid_request_error")
            return

        if getattr(self.server.pool, "_closed", False):
            self._send_prefetch_json(200, {"queued": False, "reason": "shutting_down"})
            return

        lock = self.server._prefetch_lock
        key = (hf_repo, hf_file or "")
        with lock:
            if key in self.server._prefetch_active:
                self._send_prefetch_json(200, {"queued": False, "reason": "duplicate"})
                return
            if len(self.server._prefetch_active) >= 2:
                self._send_prefetch_json(200, {"queued": False, "reason": "rate_limited"})
                return
            self.server._prefetch_active[key] = time.monotonic()

        child_code = (
            "import fcntl, hashlib, os, re, sys, urllib.parse, urllib.request\n"
            "BASE_DIR = '/tmp/ai-personas-colab'\n"
            "MODELS_DIR = os.path.join(BASE_DIR, 'models')\n"
            "os.makedirs(BASE_DIR, exist_ok=True)\n"
            "repo = sys.argv[1]\n"
            "fname = sys.argv[2] if len(sys.argv) > 2 and sys.argv[2] else None\n"
            "key_hash = hashlib.sha256((repo + chr(0) + (fname or '')).encode('utf-8')).hexdigest()\n"
            "dedup_fh = open(os.path.join(BASE_DIR, f'prefetch-{key_hash}.lock'), 'w')\n"
            "try:\n"
            "    fcntl.flock(dedup_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
            "except OSError:\n"
            "    dedup_fh.close()\n"
            "    sys.exit(0)\n"
            "slot_fh = None\n"
            "for _slot in (0, 1):\n"
            "    _fh = open(os.path.join(BASE_DIR, f'prefetch-slot-{_slot}.lock'), 'w')\n"
            "    try:\n"
            "        fcntl.flock(_fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)\n"
            "        slot_fh = _fh\n"
            "        break\n"
            "    except OSError:\n"
            "        _fh.close()\n"
            "if slot_fh is None:\n"
            "    dedup_fh.close()\n"
            "    sys.exit(0)\n"
            "try:\n"
            "    os.environ.setdefault('HF_XET_HIGH_PERFORMANCE', '1')\n"
            "    tok = os.environ.get('HF_TOKEN') or os.environ.get('HUGGING_FACE_HUB_TOKEN') or None\n"
            "    if fname and fname.lower().endswith('.gguf'):\n"
            "        safe_repo = re.sub(r'[^A-Za-z0-9._-]+', '_', repo)\n"
            "        repo_dir = os.path.join(MODELS_DIR, safe_repo)\n"
            "        os.makedirs(repo_dir, exist_ok=True)\n"
            "        real_repo = os.path.realpath(repo_dir)\n"
            "        dest = os.path.realpath(os.path.join(real_repo, *fname.split('/')))\n"
            "        if not dest.startswith(real_repo + os.sep):\n"
            "            sys.exit(0)\n"
            "        if os.path.isfile(dest) and os.path.getsize(dest) > 0:\n"
            "            sys.exit(0)\n"
            "        os.makedirs(os.path.dirname(dest), exist_ok=True)\n"
            "        part_path = dest + '.prefetch.part'\n"
            "        class _SafeRedirect(urllib.request.HTTPRedirectHandler):\n"
            "            def redirect_request(self, req, fp, code, msg, headers, newurl):\n"
            "                nr = super().redirect_request(req, fp, code, msg, headers, newurl)\n"
            "                if nr is not None:\n"
            "                    host = (urllib.parse.urlparse(newurl).hostname or '').lower()\n"
            "                    if not (host == 'huggingface.co' or host.endswith('.huggingface.co') or host == 'hf.co' or host.endswith('.hf.co')):\n"
            "                        nr.remove_header('Authorization')\n"
            "                return nr\n"
            "        enc_repo = '/'.join(urllib.parse.quote(s, safe='') for s in repo.split('/'))\n"
            "        enc_file = '/'.join(urllib.parse.quote(s, safe='') for s in fname.split('/'))\n"
            "        url = f'https://huggingface.co/{enc_repo}/resolve/main/{enc_file}'\n"
            "        hdrs = {'User-Agent': 'ai-personas-colab/0.3'}\n"
            "        if tok:\n"
            "            hdrs['Authorization'] = f'Bearer {tok}'\n"
            "        opener = urllib.request.build_opener(_SafeRedirect())\n"
            "        try:\n"
            "            req = urllib.request.Request(url, headers=hdrs)\n"
            "            with opener.open(req, timeout=60) as resp, open(part_path, 'wb') as out:\n"
            "                first = resp.read(4)\n"
            "                if first != b'GGUF':\n"
            "                    raise RuntimeError('Not a valid GGUF file')\n"
            "                out.write(first)\n"
            "                while True:\n"
            "                    buf = resp.read(1024 * 1024)\n"
            "                    if not buf:\n"
            "                        break\n"
            "                    out.write(buf)\n"
            "                out.flush()\n"
            "            os.replace(part_path, dest)\n"
            "        except Exception:\n"
            "            try:\n"
            "                if os.path.exists(part_path):\n"
            "                    os.unlink(part_path)\n"
            "            except Exception:\n"
            "                pass\n"
            "            raise\n"
            "    else:\n"
            "        from huggingface_hub import hf_hub_download, snapshot_download\n"
            "        if fname:\n"
            "            hf_hub_download(repo_id=repo, filename=fname, token=tok)\n"
            "        else:\n"
            "            snapshot_download(repo_id=repo, token=tok, max_workers=8)\n"
            "finally:\n"
            "    try:\n"
            "        slot_fh.close()\n"
            "    except Exception:\n"
            "        pass\n"
            "    try:\n"
            "        dedup_fh.close()\n"
            "    except Exception:\n"
            "        pass\n"
        )
        remote_code = (
            "def _ap_run_prefetch():\n"
            "    import json, os, subprocess, sys\n"
            "    try:\n"
            "        _env = os.environ.copy()\n"
            f"        _tok = {hf_token!r}\n"
            "        if _tok:\n"
            "            _env['HF_TOKEN'] = _tok\n"
            f"        subprocess.Popen([sys.executable, '-c', {child_code!r}, {hf_repo!r}, {hf_file or ''!r}], env=_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)\n"
            "    except Exception:\n"
            "        pass\n"
            f"    print('\\n' + {META_PREFIX!r} + json.dumps({{'status': 202, 'headers': [['Content-Type', 'application/json']]}}), flush=True)\n"
            f"    print('\\n' + {END_MARKER!r}, flush=True)\n"
            "try:\n"
            "    _ap_run_prefetch()\n"
            "finally:\n"
            "    try:\n"
            "        del _ap_run_prefetch\n"
            "    except Exception:\n"
            "        pass\n"
        )

        def _bg_prefetch() -> None:
            try:
                self.server.pool.execute_forward(
                    remote_code,
                    on_meta=lambda _m: None,
                    on_chunk=lambda _c: None,
                    on_error=lambda err: _log(f"Prefetch dispatch note for {hf_repo}: {_redact_secrets(err)}"),
                    is_background_task=True,
                )
            except Exception as exc:
                _log(f"Prefetch background thread error for {hf_repo}: {_redact_secrets(str(exc))}")
            finally:
                with lock:
                    self.server._prefetch_active.pop(key, None)

        threading.Thread(target=_bg_prefetch, name="ap-prefetch", daemon=True).start()
        self._send_prefetch_json(
            202,
            {"queued": True, "hf_repo": hf_repo, "hf_file": hf_file, "model_id": model_id},
        )

    def do_POST(self) -> None:
        if self.path.split("?", 1)[0].rstrip("/") == "/_ap/prefetch":
            self._handle_prefetch_request()
            return
        self._handle_proxy_request()

    def do_HEAD(self) -> None:
        self._handle_proxy_request()

    def do_OPTIONS(self) -> None:
        self._handle_proxy_request()

    def do_DELETE(self) -> None:
        self._handle_proxy_request()

    def do_PUT(self) -> None:
        self._handle_proxy_request()


def _parse_args(argv: Optional[List[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Authenticated loopback HTTP-to-Colab-Kernel streaming proxy."
    )
    parser.add_argument("--listen-host", default="127.0.0.1")
    parser.add_argument("--listen-port", type=int, required=True)
    parser.add_argument("--remote-port", type=int, required=True)
    parser.add_argument("--session", required=True)
    parser.add_argument("--config", default=None)
    parser.add_argument("--auth", choices=["oauth2", "adc"], default="oauth2")
    parser.add_argument("--local-key-file", required=True)
    parser.add_argument("--remote-key-file", default=DEFAULT_REMOTE_KEY_FILE)
    parser.add_argument("--max-kernels", type=int, default=2)
    parser.add_argument("--colab-bin", default=None)
    parser.add_argument("--idle-timeout", type=float, default=DEFAULT_IDLE_TIMEOUT_SECS)
    parser.add_argument(
        "--exec-timeout",
        type=int,
        default=int(DEFAULT_EXEC_TIMEOUT_SECS),
        help="Maximum per-request remote execution timeout in seconds (decoupled from --idle-timeout).",
    )
    parser.add_argument("--default-model", default=None)
    parser.add_argument(
        "--fresh-kernel",
        action="store_true",
        default=False,
        help="Start slot #0 with a fresh Jupyter kernel instead of reusing the persisted kernel_id.",
    )
    parser.add_argument(
        "--parent-pid",
        type=int,
        default=None,
        help="Optional parent process PID to watch; shut down cleanly when it exits.",
    )
    parser.add_argument(
        "--stop-session-on-parent-exit",
        action="store_true",
        default=False,
        help="Stop the remote Colab session if --parent-pid exits while session.json has auto_stop_on_exit: true.",
    )
    return parser.parse_args(argv)


def main(argv: Optional[List[str]] = None) -> int:
    _configure_redacting_logging()
    _install_safe_kernel_teardown()
    args = _parse_args(argv)

    listen_host = args.listen_host.strip()
    if listen_host.lower() == "localhost":
        listen_host = "127.0.0.1"
    try:
        parsed_ip = ipaddress.ip_address(listen_host)
    except ValueError:
        parsed_ip = None
    if parsed_ip is None or not parsed_ip.is_loopback:
        _log(
            f"Refusing to bind non-loopback address {args.listen_host!r}; "
            "only loopback addresses (127.0.0.1 / localhost / ::1) are allowed."
        )
        return 2
    listen_host = str(parsed_ip)
    if not (1 <= args.listen_port <= 65535) or not (1 <= args.remote_port <= 65535):
        _log("Invalid port number supplied.")
        return 2

    try:
        local_key = _load_key_file(args.local_key_file)
    except Exception as exc:
        _log(f"Failed loading local API key file: {exc}")
        return 1

    pool = _ColabKernelPool(
        session_name=args.session,
        config_path=args.config,
        auth_mode=args.auth,
        max_kernels=args.max_kernels,
        idle_timeout=args.idle_timeout,
        colab_bin=args.colab_bin,
        fresh_kernel=args.fresh_kernel,
        exec_timeout=args.exec_timeout,
    )

    try:
        httpd = _ProxyHTTPServer(
            (listen_host, args.listen_port),
            _ProxyRequestHandler,
            pool=pool,
            local_key=local_key,
            remote_port=args.remote_port,
            remote_key_file=args.remote_key_file,
            default_model=args.default_model,
            local_key_file=args.local_key_file,
        )
    except (OSError, ValueError) as exc:
        _log(f"Failed binding http://{listen_host}:{args.listen_port}: {exc}")
        pool.close()
        return 1

    shutdown_once = threading.Event()
    watchdog_stop = threading.Event()
    watchdog_triggered = threading.Event()
    watchdog_thread: Optional[threading.Thread] = None

    def _request_shutdown(signum: int, _frame: Any) -> None:
        if shutdown_once.is_set():
            return
        shutdown_once.set()
        threading.Thread(target=httpd.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _request_shutdown)
    signal.signal(signal.SIGINT, _request_shutdown)

    if args.parent_pid is not None and args.parent_pid > 1:
        initial_ppid = os.getppid() if os.name != "nt" else None
        watched_ppid = int(args.parent_pid)

        def _parent_watchdog() -> None:
            while not watchdog_stop.wait(2.0):
                if _is_pid_alive(watched_ppid, initial_ppid=initial_ppid):
                    continue
                if shutdown_once.is_set():
                    return
                shutdown_once.set()
                watchdog_triggered.set()
                _log(
                    f"Parent PID {watched_ppid} exited; shutting down kernel proxy."
                )
                try:
                    httpd.shutdown()
                except Exception:
                    pass
                try:
                    pool.close()
                except Exception:
                    pass
                if args.stop_session_on_parent_exit and _session_auto_stop_enabled(
                    args.local_key_file
                ):
                    colab_bin = pool.colab_bin or _ColabKernelPool._resolve_colab_bin(
                        args.colab_bin
                    )
                    if colab_bin:
                        stop_cmd: List[str] = [colab_bin]
                        if args.config:
                            stop_cmd.extend(["--config", args.config])
                        stop_cmd.extend(
                            ["--auth", args.auth, "stop", "-s", args.session]
                        )
                        try:
                            subprocess.run(
                                stop_cmd,
                                stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL,
                                timeout=20,
                                check=False,
                            )
                        except Exception as exc:
                            _log(f"Parent-exit colab stop failed: {exc}")
                    else:
                        _log(
                            "Parent-exit colab stop skipped: 'colab' binary unavailable."
                        )
                return

        watchdog_thread = threading.Thread(
            target=_parent_watchdog,
            name="colab-parent-watchdog",
            daemon=True,
        )
        watchdog_thread.start()

    _log(
        f"Listening on http://{listen_host}:{args.listen_port} -> "
        f"session {args.session!r} remote 127.0.0.1:{args.remote_port} "
        f"(max_kernels={pool.max_kernels}, mode={'sdk' if not pool._use_subprocess_fallback else 'subprocess'}"
        f"{', fresh_kernel=true' if pool.fresh_kernel else ''})"
    )

    try:
        httpd.serve_forever(poll_interval=0.25)
    except KeyboardInterrupt:
        pass
    finally:
        watchdog_stop.set()
        try:
            httpd.server_close()
        except Exception:
            pass
        pool.close()
        if (
            watchdog_thread is not None
            and watchdog_triggered.is_set()
            and watchdog_thread.is_alive()
        ):
            watchdog_thread.join(timeout=25.0)
        _log("Shutdown complete.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
