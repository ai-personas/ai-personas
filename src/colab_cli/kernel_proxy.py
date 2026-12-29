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
import collections
import copy
import datetime
import errno
import hashlib
import hmac
import ipaddress
import json
import logging
import math
import os
import queue
import re
import secrets
import select
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import zlib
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
MUX_FRAME_PREFIX = "__AP_MUX2__:"
DEFAULT_MAX_STREAMS_PER_KERNEL = 16
MUX_MAX_SHARD_KERNELS = 3
MUX_SHARD_STREAM_THRESHOLD = 4
RECENT_HEALTH_FASTPATH_SECS = 10.0
RECENT_MODELS_FASTPATH_SECS = 30.0
ACTIVE_MODELS_CACHE_MAX_AGE_SECS = 300.0

DEFAULT_REMOTE_KEY_FILE = "/tmp/ai-personas-colab/server.key"
DEFAULT_IDLE_TIMEOUT_SECS = 900.0
MIN_IDLE_TIMEOUT_SECS = 30.0
MAX_IDLE_TIMEOUT_SECS = 3600.0
DEFAULT_EXEC_TIMEOUT_SECS = 1860.0
MIN_EXEC_TIMEOUT_SECS = 30.0
MAX_EXEC_TIMEOUT_SECS = 7200.0
DEFAULT_VM_IDLE_STOP_SECS = 1800
SECONDARY_IDLE_CLOSE_SECS = 600.0
WS_UPGRADE_BLOCK_COOLDOWN_SECS = 300.0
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
if not os.environ.get("GOOGLE_APPLICATION_CREDENTIALS", "").strip():
    if os.environ.get("NO_GCE_CHECK", "").strip().lower() in ("", "true", "1", "yes"):
        os.environ["NO_GCE_CHECK"] = "True"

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
    # PEM private key blocks (must run early so partial tokens inside PEM bodies are never left half-redacted).
    (
        re.compile(
            r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?"
            r"(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----|$)"
        ),
        "[REDACTED]",
    ),
    # URL embedded userinfo credentials: scheme://user:pass@host -> scheme://[REDACTED]@host
    (
        re.compile(
            r"([A-Za-z][A-Za-z0-9+.-]{1,15}://)(?!\[REDACTED\]@)"
            r"([^\s\"'<>()\[\]{}`|/@]+@)"
        ),
        r"\1[REDACTED]@",
    ),
    # Query parameters: ?token=..., &api_key=..., ?colab-runtime-proxy-token=..., etc.
    (
        re.compile(
            r"([?&](?:access_token|refresh_token|id_token|proxy_token|hf_token|"
            r"api_key|client_secret|oauth_token|xsrf_token|runtime_proxy_token|"
            r"(?:x-)?colab-runtime-proxy-token|x-goog-colab-token|x-api-key|token)=)"
            r"(?!\[REDACTED\])([^&\s\"'\\<>)\]]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Colab runtime proxy / auth / API key headers (quoted JSON, dict, or tuple/list repr).
    (
        re.compile(
            r"((?:\\?[\"'])?(?:(?:X-)?Colab-Runtime-Proxy-Token|X-Goog-Colab-Token|X-Api-Key)"
            r"(?:\\?[\"'])?\s*[:=,]\s*)(\\?[\"'])(?!\[REDACTED\])([^\"'\r\n]+?)(\2)",
            re.IGNORECASE,
        ),
        r"\1\2[REDACTED]\4",
    ),
    # Colab runtime proxy / auth / API key headers (unquoted or truncated-quote values).
    (
        re.compile(
            r"((?:\\?[\"'])?(?:(?:X-)?Colab-Runtime-Proxy-Token|X-Goog-Colab-Token|X-Api-Key)"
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
    # Quoted values for JSON / dict / kwarg / Python assignment token fields:
    # "token": "...", "api_key": "...", _tok = '...', etc.
    (
        re.compile(
            r"((?:(?:\\?[\"'])?(?:access_token|refresh_token|id_token|proxy_token|hf_token|"
            r"api_key|client_secret|oauth_token|xsrf_token|runtime_proxy_token|_tok|token)"
            r"(?:\\?[\"'])?)\s*[:=]\s*)(\\?[\"'])(?!\[REDACTED\])([^\"'\r\n]+?)(\2)",
            re.IGNORECASE,
        ),
        r"\1\2[REDACTED]\4",
    ),
    # Quoted keys with unquoted values: "token": <val>, "api_key": <val>.
    (
        re.compile(
            r"(\\?[\"'](?:access_token|refresh_token|id_token|proxy_token|hf_token|"
            r"api_key|client_secret|oauth_token|xsrf_token|runtime_proxy_token|_tok|token)"
            r"\\?[\"']\s*[:=]\s*)(?!\[REDACTED\])"
            r"(?!(?:None|null|true|false)(?![^\"'\\\s,;}\])>&]))"
            r"([^\"'\\\s,;}\])>&]+)",
            re.IGNORECASE,
        ),
        r"\1[REDACTED]",
    ),
    # Unquoted named token/key fields with ':' or '='.
    (
        re.compile(
            r"(\b(?:access_token|refresh_token|id_token|proxy_token|hf_token|"
            r"api_key|client_secret|oauth_token|xsrf_token|runtime_proxy_token|_tok)\s*[:=]\s*)"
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
    # Raw Colab managed server keys (`colab-<hex>` / long `colab-<secret>`),
    # excluding non-secret identifiers like `colab-cli`, `colab-runtime`, `colab-sessions`.
    (
        re.compile(r"\bcolab-[0-9a-fA-F]{16,}\b"),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"\bcolab-(?!runtime\b|sessions\b|pending-cleanup\b|race-)"
            r"[A-Za-z0-9._~+/=-]{20,}\b"
        ),
        "[REDACTED]",
    ),
    # Raw vendor API keys, OAuth tokens, and JWTs without key labels.
    (
        re.compile(r"\bya29\.[A-Za-z0-9._-]{10,}"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\bhf_[A-Za-z0-9]{10,}\b"),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"\bsk-ant-(?:(?:api|admin|sid|oat)\d{2}-[A-Za-z0-9_-]{20,}|[A-Za-z0-9_-]{32,})"
        ),
        "[REDACTED]",
    ),
    (
        re.compile(r"\bsk-or-(?:v1-[0-9a-fA-F]{32,}|[A-Za-z0-9_-]{32,})"),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"\bsk-(?:(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}|"
            r"(?:None-)?[A-Za-z0-9]{16,}T3BlbkFJ[A-Za-z0-9]{16,}|[A-Za-z0-9]{32,})"
        ),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,})"
        ),
        "[REDACTED]",
    ),
    (
        re.compile(r"\b(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}\b"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\b(?:sk|rk)_live_[0-9A-Za-z]{20,}\b"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\b(?:xox[baprs]-[0-9A-Za-z-]{18,}|xapp-\d-[A-Za-z0-9-]{20,})"),
        "[REDACTED]",
    ),
    (
        re.compile(r"\b(?:glpat|gldt|gloas|glrt|glcbt)-[A-Za-z0-9_-]{20,}"),
        "[REDACTED]",
    ),
    (
        re.compile(
            r"\b(?:npm_[A-Za-z0-9]{30,}|pypi-AgEI[A-Za-z0-9_-]{30,}|"
            r"pypi-[A-Za-z0-9_-]{40,}|dckr_pat_[A-Za-z0-9_-]{20,}|rubygems_[0-9a-f]{48})"
        ),
        "[REDACTED]",
    ),
    (
        re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{16,}"),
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


def _session_json_path(local_key_file: str) -> str:
    state_dir = os.path.dirname(os.path.abspath(local_key_file))
    return os.path.join(state_dir, "session.json")


def _read_session_json(local_key_file: str) -> Optional[Dict[str, Any]]:
    try:
        with open(_session_json_path(local_key_file), "r", encoding="utf-8") as fh:
            data = json.load(fh)
        return data if isinstance(data, dict) else None
    except Exception:
        return None


def _session_owner_and_auto_stop(
    local_key_file: str,
    *,
    default_auto_stop: bool = False,
) -> Tuple[Optional[int], bool]:
    """Return (owner_pid, auto_stop_on_exit) from sibling session.json if readable,
    falling back to default_auto_stop while session.json has not been persisted yet."""
    data = _read_session_json(local_key_file)
    if not isinstance(data, dict):
        return None, default_auto_stop
    raw_owner = data.get("owner_pid")
    owner_pid: Optional[int] = None
    if isinstance(raw_owner, int) and not isinstance(raw_owner, bool) and raw_owner > 1:
        owner_pid = raw_owner
    return owner_pid, data.get("auto_stop_on_exit") is True


def _session_endpoint_id(local_key_file: str) -> Optional[str]:
    """Return colab_endpoint_id from sibling session.json when available."""
    data = _read_session_json(local_key_file)
    if not isinstance(data, dict):
        return None
    raw = data.get("colab_endpoint_id")
    if isinstance(raw, str):
        ep = raw.strip()
        if ep and len(ep) <= 160 and not any(ch.isspace() for ch in ep):
            return ep
    return None


def _update_or_remove_session_json(
    local_key_file: str,
    session_name: str,
    status: str,
    *,
    remove: bool = False,
) -> None:
    """Best-effort remove or mark sibling session.json stopped/terminated when it
    still belongs to this proxy process (or this session)."""
    try:
        session_path = _session_json_path(local_key_file)
        data = _read_session_json(local_key_file)
        if not isinstance(data, dict):
            return
        recorded_pid = data.get("bridge_pid")
        recorded_sess = data.get("colab_session_name")
        my_pid = os.getpid()
        if recorded_pid != my_pid and recorded_sess != session_name:
            return
        if remove:
            try:
                os.unlink(session_path)
                return
            except FileNotFoundError:
                return
            except OSError:
                pass
        data["status"] = status
        data["bridge_pid"] = 0
        tmp_path = f"{session_path}.{my_pid}.{secrets.token_hex(4)}.tmp"
        payload = (json.dumps(data, indent=2) + "\n").encode("utf-8")
        fd = os.open(
            tmp_path,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL,
            0o600,
        )
        try:
            os.write(fd, payload)
        finally:
            os.close(fd)
        os.replace(tmp_path, session_path)
    except Exception:
        pass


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

    _install_env_websocket_transport()


_ENV_WS_TRANSPORT_INSTALLED = False


def _resolve_env_ca_bundle() -> Optional[str]:
    for var in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"):
        val = (os.environ.get(var) or "").strip()
        if val and os.path.isfile(val):
            return val
    return None


def _host_matches_no_proxy(host: str) -> bool:
    raw = (os.environ.get("NO_PROXY") or os.environ.get("no_proxy") or "").strip()
    if not raw or not host:
        return False
    low_host = host.lower().strip(".")
    for entry in raw.split(","):
        token = entry.strip().lower()
        if not token:
            continue
        if token == "*":
            return True
        if token.startswith("["):
            token = token[1:].split("]", 1)[0]
        elif token.count(":") == 1:
            token = token.split(":", 1)[0]
        token = token.lstrip(".")
        if low_host == token or low_host.endswith("." + token):
            return True
    return False


def _resolve_ws_proxy_kwargs(ws_url: str) -> Dict[str, Any]:
    parsed_target = urllib.parse.urlparse(ws_url or "")
    target_host = parsed_target.hostname or ""
    if target_host and _host_matches_no_proxy(target_host):
        return {}
    scheme = (parsed_target.scheme or "").lower()
    env_order = (
        ("HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy")
        if scheme == "wss"
        else ("HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy")
    )
    proxy_raw = ""
    for var in env_order:
        val = (os.environ.get(var) or "").strip()
        if val:
            proxy_raw = val
            break
    if not proxy_raw:
        return {}
    if "://" not in proxy_raw:
        proxy_raw = "http://" + proxy_raw
    parsed = urllib.parse.urlparse(proxy_raw)
    if not parsed.hostname:
        return {}
    p_scheme = (parsed.scheme or "http").lower()
    proxy_type = "http"
    if p_scheme.startswith("socks5"):
        proxy_type = "socks5h" if p_scheme == "socks5h" else "socks5"
    elif p_scheme.startswith("socks4"):
        proxy_type = "socks4a" if p_scheme == "socks4a" else "socks4"
    default_port = 1080 if proxy_type.startswith("socks") else 8080
    out: Dict[str, Any] = {
        "http_proxy_host": parsed.hostname,
        "http_proxy_port": parsed.port or default_port,
        "proxy_type": proxy_type,
    }
    if parsed.username is not None:
        out["http_proxy_auth"] = (
            urllib.parse.unquote(parsed.username),
            urllib.parse.unquote(parsed.password or ""),
        )
    return out


def _is_ws_proxy_upgrade_block(exc: BaseException) -> bool:
    """Detect explicit egress-proxy WebSocket upgrade rejections (HTTP 400/403/501,
    or 502 protocol/upgrade errors). Never classify transient disconnects or timeouts
    (WebSocketConnectionClosedException / WebSocketTimeoutException) as upgrade blocks."""
    status = getattr(exc, "status_code", None)
    msg = str(exc).lower()
    if status in (400, 403, 501):
        return True
    if status == 502 and (
        "protocol error" in msg
        or "upstream connect error" in msg
        or "upgrade" in msg
    ):
        return True
    return (
        ("handshake status 502" in msg and ("protocol error" in msg or "upgrade" in msg or "upstream connect error" in msg))
        or ("handshake status 400" in msg and ("websocket" in msg or "bad request" in msg or "upgrade" in msg))
        or ("handshake status 403" in msg and ("websocket" in msg or "upgrade" in msg))
        or ("handshake status 501" in msg)
    )


def _install_env_websocket_transport() -> None:
    """Ensure websocket-client honors SSL_CERT_FILE/REQUESTS_CA_BUNDLE,
    HTTP(S)_PROXY/NO_PROXY, and fails fast when an egress proxy blocks WebSocket upgrades."""
    global _ENV_WS_TRANSPORT_INSTALLED
    if _ENV_WS_TRANSPORT_INSTALLED:
        return
    _ENV_WS_TRANSPORT_INSTALLED = True

    try:
        import websocket  # type: ignore[import-not-found]
    except Exception:
        return

    ws_app_cls = getattr(websocket, "WebSocketApp", None)
    orig_run_forever = (
        getattr(ws_app_cls, "run_forever", None)
        if isinstance(ws_app_cls, type)
        else None
    )
    if not callable(orig_run_forever) or getattr(orig_run_forever, "_ap_env_wrapped", False):
        return

    def _env_run_forever(self: Any, *args: Any, **kwargs: Any) -> Any:
        ca_bundle = _resolve_env_ca_bundle()
        if ca_bundle:
            sslopt = dict(kwargs.get("sslopt") or {})
            if "ca_certs" not in sslopt and "context" not in sslopt:
                sslopt["ca_certs"] = ca_bundle
                kwargs["sslopt"] = sslopt

        if not kwargs.get("http_proxy_host"):
            ws_url = str(getattr(self, "url", "") or "")
            proxy_kw = _resolve_ws_proxy_kwargs(ws_url)
            if proxy_kw:
                kwargs.update(proxy_kw)

        orig_on_error = getattr(self, "on_error", None)

        def _guarded_on_error(ws_obj: Any, error: Any) -> None:
            if isinstance(error, BaseException) and _is_ws_proxy_upgrade_block(error):
                setattr(self, "_ap_ws_proxy_blocked", str(error))
                logging.getLogger(__name__).error(
                    "AI_PERSONAS_WS_PROXY_BLOCKED: %s", error
                )
                try:
                    self.keep_running = False
                except Exception:
                    pass
            if callable(orig_on_error):
                orig_on_error(ws_obj, error)

        try:
            self.on_error = _guarded_on_error
        except Exception:
            pass
        return orig_run_forever(self, *args, **kwargs)

    _env_run_forever._ap_env_wrapped = True  # type: ignore[attr-defined]
    try:
        ws_app_cls.run_forever = _env_run_forever  # type: ignore[method-assign]
    except Exception:
        pass

    orig_create_conn = getattr(websocket, "create_connection", None)
    if callable(orig_create_conn) and not getattr(orig_create_conn, "_ap_env_wrapped", False):
        def _env_create_connection(url: str, *args: Any, **kwargs: Any) -> Any:
            ca_bundle = _resolve_env_ca_bundle()
            if ca_bundle:
                sslopt = dict(kwargs.get("sslopt") or {})
                if "ca_certs" not in sslopt and "context" not in sslopt:
                    sslopt["ca_certs"] = ca_bundle
                    kwargs["sslopt"] = sslopt
            if not kwargs.get("http_proxy_host"):
                proxy_kw = _resolve_ws_proxy_kwargs(str(url or ""))
                if proxy_kw:
                    kwargs.update(proxy_kw)
            return orig_create_conn(url, *args, **kwargs)

        _env_create_connection._ap_env_wrapped = True  # type: ignore[attr-defined]
        try:
            websocket.create_connection = _env_create_connection  # type: ignore[attr-defined]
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


class _RemoteSessionTerminated(RuntimeError):
    """Raised when the remote Colab VM/session has been terminated on Google's backend."""


def _is_session_terminated_error(
    err: Optional[str], exc: Optional[BaseException] = None
) -> bool:
    cur: Optional[BaseException] = exc
    seen: set[int] = set()
    while cur is not None and id(cur) not in seen:
        seen.add(id(cur))
        if isinstance(cur, _RemoteSessionTerminated):
            return True
        cur = getattr(cur, "__cause__", None) or getattr(cur, "__context__", None)
    low = (err or "").lower()
    if not low:
        return False
    return (
        "terminated remotely" in low
        or "not found or terminated" in low
        or "colab_session_terminated" in low
    )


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
    if _is_session_terminated_error(err, exc):
        return 503, "colab_session_terminated"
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
        if (
            "ai_personas_ws_proxy_blocked" in low
            or "websocket_upgrade_blocked_by_proxy" in low
            or ("handshake status 502" in low and "protocol error" in low)
            or ("handshake status 400" in low and "websocket" in low)
            or ("handshake status 501" in low)
        ):
            return 502, "websocket_upgrade_blocked_by_proxy"
        if _HTTP_403_RE.search(low) or any(m in low for m in _FORBIDDEN_MARKERS):
            return 403, "permission_error"
        if _HTTP_401_RE.search(low) or any(m in low for m in _UNAUTHORIZED_MARKERS):
            return 401, "authentication_error"
        if "busy/unverified" in low:
            return 503, "service_unavailable_error"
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
        "    resp = None\n"
        "    try:\n"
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
        "            _sock = getattr(conn, 'sock', None)\n"
        "            if _sock is not None:\n"
        "                try:\n"
        "                    _sock.shutdown(socket.SHUT_RDWR)\n"
        "                except Exception:\n"
        "                    pass\n"
        "            if resp is not None:\n"
        "                try:\n"
        "                    resp.close()\n"
        "                except Exception:\n"
        "                    pass\n"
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



def _chunk_string_exact(s: str) -> List[str]:
    """Losslessly partition strings >= 512 chars along newline and JSON field
    boundaries (`,"`) so `"".join(chunks) == s` holds identically while maximizing
    cross-persona and cross-turn segment cache hits."""
    if len(s) < 512:
        return [s]
    if s.startswith("data:"):
        return [s]
    out: List[str] = []
    cur: List[str] = []
    cur_len = 0
    for line in s.splitlines(keepends=True):
        if len(line) >= 1024:
            if cur:
                out.append("".join(cur))
                cur.clear()
                cur_len = 0
            pieces = line.split(',"')
            if len(pieces) == 1:
                for off in range(0, len(line), 2048):
                    out.append(line[off : off + 2048])
            else:
                seg_parts: List[str] = [pieces[0]]
                seg_len = len(pieces[0])
                for p in pieces[1:]:
                    frag = ',"' + p
                    if seg_len >= 1024:
                        out.append("".join(seg_parts))
                        seg_parts = [frag]
                        seg_len = len(frag)
                    else:
                        seg_parts.append(frag)
                        seg_len += len(frag)
                if seg_parts:
                    out.append("".join(seg_parts))
        else:
            cur.append(line)
            cur_len += len(line)
            if cur_len >= 2048:
                out.append("".join(cur))
                cur.clear()
                cur_len = 0
    if cur:
        out.append("".join(cur))
    return out


_RF_INV_SENTINEL = "__AP_INV__"
_RF_TS_SENTINEL_BASE = 9007199254740000
_RF_MAX_TS_BOUNDS = 64
_RF_TS_BOUND_KEYS = ("minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum")
_RF_INV_SAFE_KEYS = frozenset({"const", "type", "description", "title", "$comment"})


def _rf_value_contains_str(value: Any, needle: str) -> bool:
    if isinstance(value, str):
        return len(value) >= len(needle) and needle in value
    if isinstance(value, list):
        return any(_rf_value_contains_str(item, needle) for item in value)
    if isinstance(value, dict):
        for k, v in value.items():
            if (isinstance(k, str) and len(k) >= len(needle) and needle in k) or _rf_value_contains_str(v, needle):
                return True
    return False


def _rf_value_contains_ts_sentinel(value: Any) -> bool:
    lo_int = _RF_TS_SENTINEL_BASE
    hi_int = _RF_TS_SENTINEL_BASE + _RF_MAX_TS_BOUNDS
    lo_flt = float(lo_int) - 1.0
    hi_flt = float(hi_int) + 1.0
    stack: List[Any] = [value]
    while stack:
        cur = stack.pop()
        if type(cur) is int:
            if lo_int <= cur < hi_int:
                return True
        elif isinstance(cur, float):
            if lo_flt <= cur <= hi_flt:
                return True
        elif isinstance(cur, list):
            stack.extend(cur)
        elif isinstance(cur, dict):
            stack.extend(cur.values())
    return False


def _rf_extract_obj_invocation_const(obj: Dict[str, Any]) -> Tuple[bool, Optional[str]]:
    if "properties" not in obj:
        return True, None
    props = obj["properties"]
    if not isinstance(props, dict):
        return False, None
    if "invocation" not in props:
        return True, None
    inv_obj = props["invocation"]
    if not isinstance(inv_obj, dict):
        return False, None
    const_val = inv_obj.get("const")
    if not isinstance(const_val, str):
        return False, None
    for k, v in inv_obj.items():
        if k == "const":
            continue
        if k not in _RF_INV_SAFE_KEYS or not isinstance(v, str):
            return False, None
    return True, const_val


def _rf_extract_normalizable_invocation(rf: Dict[str, Any], schema: Dict[str, Any]) -> Optional[str]:
    ok, found = _rf_extract_obj_invocation_const(schema)
    if not ok:
        return None
    for branch_key in ("oneOf", "anyOf"):
        if branch_key in schema:
            branches = schema[branch_key]
            if not isinstance(branches, list):
                return None
            for branch in branches:
                if not isinstance(branch, dict):
                    return None
                b_ok, b_inv = _rf_extract_obj_invocation_const(branch)
                if not b_ok:
                    return None
                if b_inv is not None:
                    if found is not None and found != b_inv:
                        return None
                    found = b_inv
    if found is None:
        return None
    if _rf_value_contains_str(rf, _RF_INV_SENTINEL):
        return None
    return found


def _rf_patch_obj_invocation_const(obj: Dict[str, Any], replacement: str) -> None:
    props = obj.get("properties")
    if isinstance(props, dict):
        inv = props.get("invocation")
        if isinstance(inv, dict) and "const" in inv:
            inv["const"] = replacement


def _rf_patch_schema_invocation_const(schema: Dict[str, Any], replacement: str) -> None:
    _rf_patch_obj_invocation_const(schema, replacement)
    for branch_key in ("oneOf", "anyOf"):
        branches = schema.get(branch_key)
        if isinstance(branches, list):
            for branch in branches:
                if isinstance(branch, dict):
                    _rf_patch_obj_invocation_const(branch, replacement)


def _rf_is_unix_timestamp_prop(key: str) -> bool:
    return key.endswith("_unix") or ("timestamp" in key)


def _rf_prop_has_int_ts_bound(node: Any) -> bool:
    if not isinstance(node, dict):
        return False
    for k in _RF_TS_BOUND_KEYS:
        if type(node.get(k)) is int:
            return True
    for bk in ("oneOf", "anyOf", "allOf"):
        branches = node.get(bk)
        if isinstance(branches, list):
            for b in branches:
                if _rf_prop_has_int_ts_bound(b):
                    return True
    return False


def _rf_schema_has_normalizable_ts_bounds(node: Any) -> bool:
    if not isinstance(node, dict):
        return False
    props = node.get("properties")
    if isinstance(props, dict):
        for prop_name, prop_schema in props.items():
            if isinstance(prop_name, str) and _rf_is_unix_timestamp_prop(prop_name):
                if _rf_prop_has_int_ts_bound(prop_schema):
                    return True
            if _rf_schema_has_normalizable_ts_bounds(prop_schema):
                return True
    for key in ("$defs", "definitions", "patternProperties", "dependentSchemas"):
        fields = node.get(key)
        if isinstance(fields, dict):
            for child in fields.values():
                if _rf_schema_has_normalizable_ts_bounds(child):
                    return True
    for key in ("oneOf", "anyOf", "allOf", "prefixItems"):
        branches = node.get(key)
        if isinstance(branches, list):
            for branch in branches:
                if _rf_schema_has_normalizable_ts_bounds(branch):
                    return True
    items = node.get("items")
    if isinstance(items, list):
        for elem in items:
            if _rf_schema_has_normalizable_ts_bounds(elem):
                return True
    elif isinstance(items, dict):
        if _rf_schema_has_normalizable_ts_bounds(items):
            return True
    for key in ("additionalProperties", "unevaluatedProperties", "additionalItems", "contains", "not"):
        child = node.get(key)
        if isinstance(child, dict) and _rf_schema_has_normalizable_ts_bounds(child):
            return True
    return False


def _rf_replace_ts_bounds_in_prop(node: Any, saved: List[int]) -> None:
    if not isinstance(node, dict):
        return
    for key in _RF_TS_BOUND_KEYS:
        if len(saved) >= _RF_MAX_TS_BOUNDS:
            return
        if key in node and type(node[key]) is int:
            sentinel = _RF_TS_SENTINEL_BASE + len(saved)
            saved.append(node[key])
            node[key] = sentinel
    for bk in ("oneOf", "anyOf", "allOf"):
        if len(saved) >= _RF_MAX_TS_BOUNDS:
            return
        branches = node.get(bk)
        if isinstance(branches, list):
            for branch in branches:
                _rf_replace_ts_bounds_in_prop(branch, saved)


def _rf_replace_schema_ts_bounds(node: Any, saved: List[int]) -> None:
    if len(saved) >= _RF_MAX_TS_BOUNDS or not isinstance(node, dict):
        return
    props = node.get("properties")
    if isinstance(props, dict):
        for prop_name, prop_schema in props.items():
            if isinstance(prop_name, str) and _rf_is_unix_timestamp_prop(prop_name):
                _rf_replace_ts_bounds_in_prop(prop_schema, saved)
            _rf_replace_schema_ts_bounds(prop_schema, saved)
    for key in ("$defs", "definitions", "patternProperties", "dependentSchemas"):
        fields = node.get(key)
        if isinstance(fields, dict):
            for child in fields.values():
                _rf_replace_schema_ts_bounds(child, saved)
    for key in ("oneOf", "anyOf", "allOf", "prefixItems"):
        branches = node.get(key)
        if isinstance(branches, list):
            for branch in branches:
                _rf_replace_schema_ts_bounds(branch, saved)
    items = node.get("items")
    if isinstance(items, list):
        for elem in items:
            _rf_replace_schema_ts_bounds(elem, saved)
    elif isinstance(items, dict):
        _rf_replace_schema_ts_bounds(items, saved)
    for key in ("additionalProperties", "unevaluatedProperties", "additionalItems", "contains", "not"):
        child = node.get(key)
        if isinstance(child, dict):
            _rf_replace_schema_ts_bounds(child, saved)


def _normalize_rf_for_cache(rf: Dict[str, Any]) -> Tuple[Dict[str, Any], Optional[str], List[int]]:
    js = rf.get("json_schema")
    if not isinstance(js, dict):
        return rf, None, []
    schema = js.get("schema")
    if not isinstance(schema, dict):
        return rf, None, []
    rf_inv = _rf_extract_normalizable_invocation(rf, schema)
    can_normalize_ts = (
        _rf_schema_has_normalizable_ts_bounds(schema)
        and not _rf_value_contains_ts_sentinel(rf)
    )
    if rf_inv is None and not can_normalize_ts:
        return rf, None, []
    rf_copy = copy.deepcopy(rf)
    sc_copy = rf_copy["json_schema"]["schema"]
    if rf_inv is not None:
        _rf_patch_schema_invocation_const(sc_copy, _RF_INV_SENTINEL)
    ts_bounds: List[int] = []
    if can_normalize_ts:
        _rf_replace_schema_ts_bounds(sc_copy, ts_bounds)
    if rf_inv is None and not ts_bounds:
        return rf, None, []
    return rf_copy, rf_inv, ts_bounds


_REMOTE_MUX_DAEMON_BOOT_SRC = r"""
def _ap_boot_mux(driver_gen=None):
    import base64, builtins, collections, http.client, json, os, socket, struct, sys, threading, time, uuid, zlib
    existing = getattr(builtins, '_AP_MUX', None)
    if (
        existing is not None
        and getattr(existing, 'VERSION', 0) == 6
        and not getattr(existing, '_closed', True)
        and driver_gen is not None
        and getattr(existing, 'driver_gen', None) == driver_gen
    ):
        existing.emit_boot()
        return
    if existing is not None and not getattr(existing, '_closed', True):
        try:
            if callable(getattr(existing, 'shutdown', None)):
                existing.shutdown()
            else:
                existing._closed = True
                for _ev_name in ('_urgent_evt', '_dirty_evt', '_stop_evt'):
                    _ev = getattr(existing, _ev_name, None)
                    if _ev is not None:
                        _ev.set()
                _old_conns = getattr(existing, '_active_conns', None) or {}
                for _entry in list(_old_conns.values()):
                    _c = _entry[0] if isinstance(_entry, tuple) else _entry
                    _s = _entry[1] if (isinstance(_entry, tuple) and len(_entry) > 1) else getattr(_c, 'sock', None)
                    if _s is not None:
                        try:
                            _s.shutdown(socket.SHUT_RDWR)
                        except Exception:
                            pass
        except Exception:
            pass

    class _ApRemoteMuxV2:
        VERSION = 6
        MAX_CACHE_BYTES = 32 * 1024 * 1024
        URGENT_BATCH_BYTES = 16384
        MAX_FRAME_RAW_BYTES = 2 * 1024 * 1024
        MAX_CHUNK_SLICE_BYTES = 1024 * 1024
        _HDR_PACK = struct.Struct('!BHI').pack

        def __init__(self, driver_gen=None):
            self.boot_id = uuid.uuid4().hex[:12]
            self.driver_gen = driver_gen
            self._closed = False
            self._stdout = sys.stdout
            self._out_lock = threading.Lock()
            self._q_lock = threading.Lock()
            self._cache_lock = threading.Lock()
            self._rf_cache = collections.OrderedDict()
            self._seg_cache = collections.OrderedDict()
            self._cache_bytes = 0
            self._conns_lock = threading.Lock()
            self._conn_pools = {}
            self._key_cache = {}
            self._active_lock = threading.Lock()
            self._active_conns = {}
            self._cancel_evts = {}
            self._active_streams = 0
            self._cancelled = collections.OrderedDict()
            self._q = []
            self._q_bytes = 0
            self._dirty_evt = threading.Event()
            self._urgent_evt = threading.Event()
            self._stop_evt = threading.Event()
            self._req_zdec = zlib.decompressobj()
            self._req_seq = 0
            self._req_chunks = []
            self._req_chunk_seq = 0
            self._pool = __import__('concurrent.futures').futures.ThreadPoolExecutor(
                max_workers=32, thread_name_prefix='ap-mux'
            )
            self._flusher = threading.Thread(target=self._flusher_loop, daemon=True, name='ap-mux-flush')
            self._flusher.start()
            self._hb = threading.Thread(target=self._hb_loop, daemon=True, name='ap-mux-hb')
            self._hb.start()

        def _enqueue(self, item, nbytes=0, urgent=False):
            with self._q_lock:
                self._q.append(item)
                if nbytes:
                    self._q_bytes += nbytes
                self._dirty_evt.set()
                if urgent or self._q_bytes >= self.URGENT_BATCH_BYTES:
                    self._urgent_evt.set()

        def _enqueue_many(self, items, nbytes=0, urgent=False):
            with self._q_lock:
                self._q.extend(items)
                if nbytes:
                    self._q_bytes += nbytes
                self._dirty_evt.set()
                if urgent or self._q_bytes >= self.URGENT_BATCH_BYTES:
                    self._urgent_evt.set()

        def _encode_and_write(self, batch):
            if not batch:
                return
            pack = self._HDR_PACK
            max_frame = self.MAX_FRAME_RAW_BYTES
            max_slice = self.MAX_CHUNK_SLICE_BYTES
            records = []
            d_buf = {}

            def _flush_rid(rid):
                chunks = d_buf.pop(rid, None)
                if chunks:
                    data = chunks[0] if len(chunks) == 1 else b''.join(chunks)
                    rid_b = rid.encode('ascii')
                    if len(data) <= max_slice:
                        records.append((pack(100, len(rid_b), len(data)), rid_b, data))
                    else:
                        for off in range(0, len(data), max_slice):
                            piece = data[off : off + max_slice]
                            records.append((pack(100, len(rid_b), len(piece)), rid_b, piece))

            for kind, rid, val in batch:
                if kind == 'd':
                    if val:
                        lst = d_buf.get(rid)
                        if lst is None:
                            d_buf[rid] = [val]
                        else:
                            lst.append(val)
                    continue
                if rid and rid in d_buf:
                    _flush_rid(rid)
                if kind == 'm':
                    rid_b = rid.encode('ascii')
                    pb = json.dumps(val, separators=(',', ':')).encode('utf-8')
                    records.append((pack(109, len(rid_b), len(pb)), rid_b, pb))
                elif kind == 'e':
                    rid_b = rid.encode('ascii')
                    records.append((pack(101, len(rid_b), 0), rid_b, b''))
                elif kind == 'x':
                    rid_b = rid.encode('ascii')
                    pb = str(val or '').encode('utf-8', errors='replace')
                    records.append((pack(120, len(rid_b), len(pb)), rid_b, pb))
                elif kind == 'M':
                    rid_b = rid.encode('ascii')
                    pb = json.dumps(val, separators=(',', ':')).encode('utf-8')
                    records.append((pack(77, len(rid_b), len(pb)), rid_b, pb))
                elif kind == 'p':
                    records.append((pack(112, 0, 0), b'', b''))
                elif kind == 'B':
                    rid_b = str(rid).encode('utf-8')
                    records.append((pack(66, len(rid_b), 0), rid_b, b''))
                elif kind == 'F':
                    pb = str(val or '').encode('utf-8', errors='replace')
                    records.append((pack(70, 0, len(pb)), b'', pb))

            for rid in list(d_buf.keys()):
                _flush_rid(rid)

            if not records:
                return

            def _write_frame(frame_parts):
                if len(frame_parts) <= 1:
                    return
                raw = b''.join(frame_parts)
                payload = raw if len(raw) < 512 else zlib.compress(raw, 1)
                b85 = base64.b85encode(payload).decode('ascii')
                line = '\n__AP_MUX2__:' + b85 + '\n'
                with self._out_lock:
                    self._stdout.write(line)
                    self._stdout.flush()

            parts = [b'\x01']
            frame_bytes = 1
            for hdr, rid_b, pay_b in records:
                rec_len = len(hdr) + len(rid_b) + len(pay_b)
                if len(parts) > 1 and (frame_bytes + rec_len) > max_frame:
                    _write_frame(parts)
                    parts = [b'\x01']
                    frame_bytes = 1
                parts.append(hdr)
                if rid_b:
                    parts.append(rid_b)
                if pay_b:
                    parts.append(pay_b)
                frame_bytes += rec_len
            _write_frame(parts)

        def emit_boot(self):
            self._encode_and_write([('B', self.boot_id, None)])

        def _flusher_loop(self):
            while not self._closed:
                if not self._dirty_evt.wait(0.25):
                    continue
                if self._closed:
                    break
                if not self._urgent_evt.is_set():
                    delay = 0.002 if self._active_streams <= 2 else 0.005
                    self._urgent_evt.wait(delay)
                if self._closed:
                    break
                with self._q_lock:
                    batch = self._q
                    self._q = []
                    self._q_bytes = 0
                    self._dirty_evt.clear()
                    self._urgent_evt.clear()
                if batch:
                    try:
                        self._encode_and_write(batch)
                    except Exception as exc:
                        try:
                            self._encode_and_write([('F', '', f'Remote mux flusher error: {exc}')])
                        except Exception:
                            pass
                        self.shutdown()
                        break

        def _hb_loop(self):
            while not self._stop_evt.wait(15.0):
                if self._closed:
                    break
                if self._active_streams > 0:
                    self._enqueue(('p', '', None), urgent=True)

        def _put_cache(self, blobs):
            if not blobs:
                return
            with self._cache_lock:
                for k, v in blobs.items():
                    if k.startswith('rf:'):
                        old_rf = self._rf_cache.pop(k, None)
                        if old_rf is not None:
                            self._cache_bytes = max(0, self._cache_bytes - old_rf[1])
                        parsed = json.loads(v) if isinstance(v, str) else v
                        sz = len(v) if isinstance(v, str) else 4096
                        self._rf_cache[k] = (parsed, sz)
                        self._cache_bytes += sz
                    else:
                        old_seg = self._seg_cache.pop(k, None)
                        if old_seg is not None:
                            self._cache_bytes = max(0, self._cache_bytes - len(old_seg))
                        s = str(v)
                        sz = len(s)
                        self._seg_cache[k] = s
                        self._cache_bytes += sz
                while self._cache_bytes > self.MAX_CACHE_BYTES and (self._seg_cache or self._rf_cache):
                    if self._seg_cache:
                        _, old_s = self._seg_cache.popitem(last=False)
                        self._cache_bytes = max(0, self._cache_bytes - len(old_s))
                    elif self._rf_cache:
                        _, (_, old_sz) = self._rf_cache.popitem(last=False)
                        self._cache_bytes = max(0, self._cache_bytes - old_sz)

        def _rehydrate_body(self, doc, missing):
            if not isinstance(doc, dict):
                return doc
            with self._cache_lock:
                rf = doc.get('response_format')
                if isinstance(rf, dict) and '$ap_rf' in rf:
                    rk = rf['$ap_rf']
                    entry = self._rf_cache.get(rk)
                    if entry is None:
                        missing.append(rk)
                    else:
                        self._rf_cache.move_to_end(rk)
                        rf_tpl = entry[0]
                        if 'inv' not in rf and 'ts' not in rf:
                            doc['response_format'] = rf_tpl
                        else:
                            inv_val = rf.get('inv')
                            ts_vals = rf.get('ts')
                            ts_base = 9007199254740000
                            ts_hi = ts_base + (len(ts_vals) if isinstance(ts_vals, list) else 0)

                            def _restore_rf(node, in_inv=False):
                                if isinstance(node, dict):
                                    out = {}
                                    for k, v in node.items():
                                        if in_inv and k == 'const' and inv_val is not None and v == '__AP_INV__':
                                            out[k] = inv_val
                                        elif k == 'invocation' and isinstance(v, dict) and inv_val is not None and v.get('const') == '__AP_INV__':
                                            out[k] = _restore_rf(v, in_inv=True)
                                        else:
                                            out[k] = _restore_rf(v, False)
                                    return out
                                if isinstance(node, list):
                                    return [_restore_rf(x, False) for x in node]
                                if ts_vals and type(node) is int and ts_base <= node < ts_hi:
                                    return ts_vals[node - ts_base]
                                return node

                            doc['response_format'] = _restore_rf(rf_tpl)

                def _fix_val(val):
                    if isinstance(val, dict):
                        if '$ap_s' in val and len(val) == 1:
                            keys = val['$ap_s']
                            parts = []
                            ok = True
                            for sk in keys:
                                seg = self._seg_cache.get(sk)
                                if seg is None:
                                    missing.append(sk)
                                    ok = False
                                else:
                                    self._seg_cache.move_to_end(sk)
                                    parts.append(seg)
                            return ''.join(parts) if ok else ''
                        return {k: _fix_val(v) for k, v in val.items()}
                    if isinstance(val, list):
                        return [_fix_val(x) for x in val]
                    return val

                for field in ('messages', 'input', 'system', 'prompt'):
                    if field in doc:
                        doc[field] = _fix_val(doc[field])
            return doc

        def _load_rkey(self, path):
            for cand in (path, '/tmp/ai-personas-colab/server.key'):
                if cand and os.path.isfile(cand):
                    try:
                        st = os.stat(cand)
                        sig = (st.st_mtime_ns, st.st_size)
                        cached = self._key_cache.get(cand)
                        if cached and cached[0] == sig:
                            return cached[1]
                        with open(cand, 'r', encoding='utf-8') as fh:
                            for ln in fh.read(4096).splitlines():
                                s = ln.strip()
                                if s and not s.startswith('#'):
                                    self._key_cache[cand] = (sig, s)
                                    return s
                    except Exception:
                        pass
            return None

        def _pop_conn(self, port, timeout):
            with self._conns_lock:
                dq = self._conn_pools.get(port)
                while dq:
                    c = dq.pop()
                    if getattr(c, 'sock', None) is not None:
                        c.timeout = timeout
                        try:
                            c.sock.settimeout(timeout)
                            return c, True
                        except Exception:
                            try:
                                c.close()
                            except Exception:
                                pass
            return http.client.HTTPConnection('127.0.0.1', port, timeout=timeout), False

        def _push_conn(self, port, conn):
            with self._conns_lock:
                dq = self._conn_pools.setdefault(port, collections.deque())
                if len(dq) < 24:
                    dq.append(conn)
                    return
            try:
                conn.close()
            except Exception:
                pass

        def _register_active_conn(self, rid, conn, cancel_evt):
            sock = getattr(conn, 'sock', None)
            with self._active_lock:
                cancelled = cancel_evt.is_set() or (rid in self._cancelled)
                if not cancelled:
                    self._active_conns[rid] = (conn, sock)
            if cancelled:
                cancel_evt.set()
                if sock is not None:
                    try:
                        sock.shutdown(socket.SHUT_RDWR)
                    except Exception:
                        pass
                raise RuntimeError('request cancelled')

        def c(self, rid):
            # Non-blocking per-request cancellation: MUST NEVER call conn.close() on the
            # Jupyter kernel main thread because HTTPConnection.close() calls resp.fp.close(),
            # which blocks on BufferedReader's lock while _run_one is inside resp.read1(),
            # freezing all concurrent streams on this kernel. Calling socket.shutdown(SHUT_RDWR)
            # returns immediately, sends TCP FIN/EOF to vLLM so GPU generation aborts at once,
            # and unblocks _run_one so its worker thread closes resp & conn cleanly in finally.
            try:
                rid = str(rid)
                with self._active_lock:
                    self._cancelled[rid] = None
                    self._cancelled.move_to_end(rid)
                    while len(self._cancelled) > 4096:
                        self._cancelled.popitem(last=False)
                    ev = self._cancel_evts.get(rid)
                    entry = self._active_conns.pop(rid, None)
                if ev is not None:
                    ev.set()
                if entry is not None:
                    conn, sock = entry
                    live_sock = sock if sock is not None else getattr(conn, 'sock', None)
                    if live_sock is not None:
                        try:
                            live_sock.shutdown(socket.SHUT_RDWR)
                        except Exception:
                            pass
            except Exception:
                pass

        def szc(self, seq, part_b85):
            if seq != self._req_chunk_seq:
                self._req_chunks = []
                self._req_chunk_seq = seq
            self._req_chunks.append(part_b85)

        def sz(self, seq, packed_b85, chunked=False):
            if chunked:
                if seq != self._req_chunk_seq:
                    self._req_chunks = []
                    raise ValueError(f'chunked mux seq mismatch {seq} != {self._req_chunk_seq}')
                self._req_chunks.append(packed_b85)
                packed_b85 = ''.join(self._req_chunks)
                self._req_chunks = []
                self._req_chunk_seq = 0
            else:
                self._req_chunks = []
                self._req_chunk_seq = 0
            if seq == 1:
                self._req_zdec = zlib.decompressobj()
                self._req_seq = 0
            elif seq != self._req_seq + 1:
                raise ValueError(f'out-of-order mux seq {seq} != {self._req_seq + 1}')
            self._req_seq = seq
            raw = self._req_zdec.decompress(base64.b85decode(packed_b85))
            self._dispatch_env(json.loads(raw.decode('utf-8')))

        def _dispatch_env(self, env):
            blobs = env.get('blobs')
            if blobs:
                self._put_cache(blobs)
            for req in env['reqs']:
                self._pool.submit(self._run_one, req)

        def _run_one(self, req):
            rid = str(req['id'])
            cancel_evt = threading.Event()
            with self._active_lock:
                if rid in self._cancelled:
                    self._cancelled.pop(rid, None)
                    return
                self._cancel_evts[rid] = cancel_evt
                self._active_streams += 1
            port = int(req['port'])
            conn = None
            resp = None
            meta_sent = False
            keep_conn = False
            try:
                if 'doc' in req:
                    missing = []
                    doc = self._rehydrate_body(req['doc'], missing)
                    if missing:
                        seen = set()
                        uniq = [x for x in missing if not (x in seen or seen.add(x))]
                        self._enqueue(('M', rid, uniq), urgent=True)
                        return
                    body = json.dumps(doc, separators=(',', ':'), ensure_ascii=False).encode('utf-8')
                elif req.get('body_b85'):
                    body = base64.b85decode(req['body_b85'])
                else:
                    body = b''

                if cancel_evt.is_set():
                    return

                hdrs = {str(k): str(v) for k, v in (req.get('headers') or [])}
                if req.get('send_auth'):
                    rkey = self._load_rkey(req.get('rkey'))
                    if rkey:
                        hdrs['Authorization'] = 'Bearer ' + rkey
                if body and 'Content-Length' not in hdrs and 'content-length' not in hdrs:
                    hdrs['Content-Length'] = str(len(body))

                req_timeout = max(5, int(req.get('timeout') or 30))
                conn, reused = self._pop_conn(port, req_timeout)
                _reconnect_errs = (
                    http.client.RemoteDisconnected,
                    http.client.BadStatusLine,
                    http.client.CannotSendRequest,
                    http.client.ResponseNotReady,
                    BrokenPipeError,
                    ConnectionResetError,
                    ConnectionAbortedError,
                    EOFError,
                )
                self._register_active_conn(rid, conn, cancel_evt)
                for attempt in range(2):
                    try:
                        if cancel_evt.is_set():
                            raise RuntimeError('request cancelled')
                        if getattr(conn, 'sock', None) is None:
                            conn.connect()
                        self._register_active_conn(rid, conn, cancel_evt)
                        if getattr(conn, 'sock', None) is not None:
                            try:
                                conn.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                            except OSError:
                                pass
                        conn.request(req['method'], req['path'], body=body if body else None, headers=hdrs)
                        resp = conn.getresponse()
                        break
                    except _reconnect_errs:
                        try:
                            conn.close()
                        except Exception:
                            pass
                        if reused and attempt == 0 and not cancel_evt.is_set():
                            conn = http.client.HTTPConnection('127.0.0.1', port, timeout=req_timeout)
                            self._register_active_conn(rid, conn, cancel_evt)
                            reused = False
                            continue
                        raise

                if cancel_evt.is_set():
                    return
                ctype = resp.getheader('Content-Type') or ''
                meta = {
                    'status': int(resp.status),
                    'reason': str(resp.reason or ''),
                    'content_type': ctype,
                    'headers': [[str(k), str(v)] for k, v in resp.getheaders()],
                }
                has_body = req['method'].upper() != 'HEAD' and resp.status not in (204, 304)
                is_sse = has_body and 'text/event-stream' in ctype.lower()
                first_chunk = b''
                read_fn = getattr(resp, 'read1', resp.read)
                if not has_body:
                    if not resp.isclosed():
                        resp.read()
                    if cancel_evt.is_set():
                        return
                    if not resp.will_close and resp.isclosed():
                        keep_conn = True
                    self._enqueue_many([('m', rid, meta), ('e', rid, None)], urgent=True)
                    meta_sent = True
                    return

                if not is_sse and not cancel_evt.is_set():
                    first_chunk = read_fn(16384) or b''
                    if cancel_evt.is_set():
                        return
                    if resp.isclosed():
                        if not resp.will_close:
                            keep_conn = True
                        items = [('m', rid, meta)]
                        if first_chunk:
                            items.append(('d', rid, first_chunk))
                        items.append(('e', rid, None))
                        self._enqueue_many(items, nbytes=len(first_chunk), urgent=True)
                        meta_sent = True
                        return

                if cancel_evt.is_set():
                    return
                if first_chunk:
                    self._enqueue_many(
                        [('m', rid, meta), ('d', rid, first_chunk)],
                        nbytes=len(first_chunk),
                        urgent=True,
                    )
                else:
                    self._enqueue(('m', rid, meta), urgent=True)
                meta_sent = True

                if is_sse or first_chunk:
                    sent_first_data = bool(first_chunk)
                    while not cancel_evt.is_set():
                        chunk = read_fn(16384)
                        if not chunk:
                            break
                        if cancel_evt.is_set():
                            break
                        urgent = not sent_first_data
                        if urgent:
                            sent_first_data = True
                        self._enqueue(('d', rid, chunk), nbytes=len(chunk), urgent=urgent)

                if not cancel_evt.is_set():
                    tail = b''
                    if not resp.isclosed():
                        tail = resp.read() or b''
                    if not resp.will_close and resp.isclosed() and not cancel_evt.is_set():
                        keep_conn = True
                    if not cancel_evt.is_set():
                        if tail:
                            self._enqueue_many(
                                [('d', rid, tail), ('e', rid, None)],
                                nbytes=len(tail),
                                urgent=True,
                            )
                        else:
                            self._enqueue(('e', rid, None), urgent=True)
            except Exception as exc:
                if cancel_evt.is_set():
                    pass
                elif not meta_sent:
                    err_body = json.dumps({
                        'error': {'message': f'Remote inference server unreachable: {exc}', 'type': 'proxy_error'}
                    }).encode('utf-8')
                    meta = {
                        'status': 502,
                        'reason': 'Bad Gateway',
                        'content_type': 'application/json',
                        'headers': [['Content-Type', 'application/json']],
                    }
                    self._enqueue_many(
                        [('m', rid, meta), ('d', rid, err_body), ('e', rid, None)],
                        nbytes=len(err_body),
                        urgent=True,
                    )
                else:
                    self._enqueue(('x', rid, str(exc)), urgent=True)
            finally:
                with self._active_lock:
                    was_cancelled = (self._cancelled.pop(rid, None) is not None) or cancel_evt.is_set()
                    self._cancel_evts.pop(rid, None)
                    self._active_conns.pop(rid, None)
                    self._active_streams = max(0, self._active_streams - 1)
                if conn is not None:
                    if keep_conn and not was_cancelled and not self._closed:
                        self._push_conn(port, conn)
                    else:
                        if resp is not None:
                            try:
                                resp.close()
                            except Exception:
                                pass
                        try:
                            conn.close()
                        except Exception:
                            pass

        def shutdown(self):
            self._closed = True
            self._stop_evt.set()
            self._urgent_evt.set()
            self._dirty_evt.set()
            with self._active_lock:
                entries = list(self._active_conns.values())
                self._active_conns.clear()
                evts = list(self._cancel_evts.values())
            for ev in evts:
                ev.set()
            for conn, sock in entries:
                live_sock = sock if sock is not None else getattr(conn, 'sock', None)
                if live_sock is not None:
                    try:
                        live_sock.shutdown(socket.SHUT_RDWR)
                    except Exception:
                        pass
            with self._conns_lock:
                for dq in self._conn_pools.values():
                    while dq:
                        try:
                            dq.pop().close()
                        except Exception:
                            pass
                self._conn_pools.clear()
            try:
                self._pool.shutdown(wait=False, cancel_futures=True)
            except Exception:
                pass

    mux = _ApRemoteMuxV2(driver_gen=driver_gen)
    builtins._AP_MUX = mux
    mux.emit_boot()
"""


def _enable_ws_tcp_nodelay(ws_client: Any) -> None:
    """Best-effort enable TCP_NODELAY on the underlying Colab Jupyter WebSocket TCP socket."""
    if ws_client is None:
        return
    visited: set[int] = set()
    stack: List[Any] = [ws_client]
    while stack:
        obj = stack.pop()
        if obj is None or id(obj) in visited:
            continue
        visited.add(id(obj))
        setsockopt = getattr(obj, "setsockopt", None)
        if callable(setsockopt):
            try:
                setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                return
            except Exception:
                pass
        for attr in ("kernel_socket", "_ws", "ws", "sock", "_sock"):
            try:
                child = getattr(obj, attr, None)
            except Exception:
                child = None
            if child is not None and id(child) not in visited:
                stack.append(child)


class _MuxStreamHandle:
    """Per-request state for an in-flight multiplexed stream on a single kernel."""

    __slots__ = ("req_id", "events")

    def __init__(self, req_id: str) -> None:
        self.req_id = req_id
        self.events: queue.Queue[Tuple[str, Any]] = queue.Queue()


class _SlotMuxDriver:
    """Multiplexes up to `max_streams` concurrent HTTP/SSE requests simultaneously
    over a single Jupyter KernelWebSocketClient with content-addressed schema and
    prompt segment deduplication, zero IPython history leaks, and single-pass
    zlib(1)+Base85 batch framing."""

    MAX_KNOWN_KEYS = 8192
    MAX_BG_MSG_IDS = 256
    MAX_BG_RECENT_ERRORS = 64
    MAX_BATCH_RAW_BYTES = 1_500_000   # Cap coalesced batch size at ~1.5 MiB uncompressed
    MAX_WS_CHUNK_CHARS = 768 * 1024   # Cap each execute_request WS frame at ~768 KiB Base85
    _BIN_HDR_UNPACK = struct.Struct("!BHI").unpack_from

    def __init__(
        self,
        ws_client: Any,
        max_streams: int = DEFAULT_MAX_STREAMS_PER_KERNEL,
        on_release: Optional[Callable[[], None]] = None,
    ) -> None:
        self.ws = ws_client
        self.max_streams = max(1, int(max_streams))
        self._on_release = on_release
        _enable_ws_tcp_nodelay(ws_client)
        self._ws_send_lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._cache_lock = threading.Lock()
        self._driver_gen: str = secrets.token_hex(4)
        self._known_remote_keys: collections.OrderedDict[str, None] = collections.OrderedDict()
        self._tx_zcomp = zlib.compressobj(6)
        self._tx_seq = 0
        self._streams: Dict[str, _MuxStreamHandle] = {}
        self._bg_msg_ids: collections.OrderedDict[str, None] = collections.OrderedDict()
        self._bg_recent_errors: collections.OrderedDict[str, None] = collections.OrderedDict()
        self._reserved = 0
        self._unreserved_streams = 0
        self._next_id = 0
        self._closed = False
        self._broken_reason: Optional[str] = None
        self._boot_id: Optional[str] = None
        self._boot_evt = threading.Event()
        self._line_buf = ""
        self._batch_lock = threading.Lock()
        self._batch_queue: List[Tuple[Dict[str, Any], Dict[str, Any], threading.Event, List[Optional[BaseException]]]] = []
        self._batch_sending = False
        self._reader = threading.Thread(
            target=self._demux_loop,
            name="colab-mux-demux",
            daemon=True,
        )
        self._reader.start()

    @property
    def is_healthy(self) -> bool:
        return not self._closed and self._broken_reason is None

    def active_count(self) -> int:
        with self._state_lock:
            return self._reserved + self._unreserved_streams

    def try_reserve_capacity(self, max_load: Optional[int] = None) -> bool:
        """Atomically reserve one stream slot under `_state_lock` before dispatching."""
        with self._state_lock:
            if self._closed or self._broken_reason is not None:
                return False
            limit = self.max_streams if max_load is None else min(self.max_streams, max_load)
            if (self._reserved + self._unreserved_streams) >= limit:
                return False
            self._reserved += 1
            return True

    def release_capacity(self) -> None:
        with self._state_lock:
            self._reserved = max(0, self._reserved - 1)
        cb = self._on_release
        if cb is not None:
            try:
                cb()
            except Exception:
                pass

    def _ws_execute_silent(self, code: str, *, background: bool = False) -> str:
        with self._ws_send_lock:
            if self._closed:
                raise RuntimeError("Mux driver is closed")
            try:
                raw_id = self.ws.execute(
                    code,
                    silent=True,
                    store_history=False,
                    allow_stdin=False,
                    stop_on_error=False,
                )
            except TypeError:
                try:
                    raw_id = self.ws.execute(code, silent=True, store_history=False)
                except TypeError:
                    raw_id = self.ws.execute(code)
            msg_id = str(raw_id) if raw_id is not None else ""
            if background and msg_id:
                with self._state_lock:
                    self._bg_msg_ids[msg_id] = None
                    self._bg_msg_ids.move_to_end(msg_id)
                    while len(self._bg_msg_ids) > self.MAX_BG_MSG_IDS:
                        self._bg_msg_ids.popitem(last=False)
            return msg_id

    def ensure_bootstrapped(self, timeout: float = 15.0) -> None:
        if self._boot_evt.is_set() and self.is_healthy:
            return
        boot_code = (
            _REMOTE_MUX_DAEMON_BOOT_SRC
            + f"\n_ap_boot_mux({self._driver_gen!r})\ndel _ap_boot_mux\n"
        )
        self._ws_execute_silent(boot_code)
        if not self._boot_evt.wait(timeout=max(2.0, timeout)):
            self._fail_all("Timed out bootstrapping remote Colab multiplexer daemon")
            raise TimeoutError("Timed out bootstrapping remote Colab multiplexer daemon")
        if not self.is_healthy:
            raise RuntimeError(self._broken_reason or "Mux bootstrap failed")
        _enable_ws_tcp_nodelay(self.ws)

    def _fail_all(self, reason: str) -> None:
        with self._state_lock:
            if self._broken_reason is None:
                self._broken_reason = reason
            self._closed = True
            handles = list(self._streams.values())
            self._streams.clear()
        self._boot_evt.set()
        for h in handles:
            h.events.put(("transport_err", reason))
        cb = self._on_release
        if cb is not None:
            try:
                cb()
            except Exception:
                pass

    def _demux_loop(self) -> None:
        idle_polls = 0
        while not self._closed:
            got_any = False
            try:
                msg = self.ws.get_iopub_msg(timeout=0.25)
                got_any = True
                self._on_iopub_msg(msg)
                for _ in range(64):
                    if self._closed:
                        break
                    msg = self.ws.get_iopub_msg(timeout=0.0)
                    self._on_iopub_msg(msg)
            except queue.Empty:
                pass
            except Exception as exc:
                if not self._closed:
                    self._fail_all(f"WebSocket IOPub closed: {exc}")
                return

            try:
                while not self._closed:
                    smsg = self.ws.get_shell_msg(timeout=0.0)
                    got_any = True
                    content = smsg.get("content") if isinstance(smsg, dict) else None
                    parent_header = smsg.get("parent_header") if isinstance(smsg, dict) else None
                    parent_msg_id = (
                        str(parent_header.get("msg_id") or "")
                        if isinstance(parent_header, dict)
                        else ""
                    )
                    if isinstance(content, dict) and content.get("status") == "error":
                        ename = content.get("ename", "Error")
                        evalue = content.get("evalue", "")
                        is_bg = False
                        if parent_msg_id:
                            with self._state_lock:
                                if self._bg_msg_ids.pop(parent_msg_id, None) is not None:
                                    is_bg = True
                                    self._bg_recent_errors[parent_msg_id] = None
                                    self._bg_recent_errors.move_to_end(parent_msg_id)
                                    while len(self._bg_recent_errors) > self.MAX_BG_RECENT_ERRORS:
                                        self._bg_recent_errors.popitem(last=False)
                        if is_bg:
                            _log(
                                f"Warning: ignoring isolated background mux shell error "
                                f"(msg_id={parent_msg_id}): {ename}: {evalue}"
                            )
                            continue
                        self._fail_all(f"Mux shell error: {ename}: {evalue}")
                        return
                    elif parent_msg_id:
                        with self._state_lock:
                            self._bg_msg_ids.pop(parent_msg_id, None)
            except queue.Empty:
                pass
            except Exception:
                pass

            if not got_any:
                idle_polls += 1
                # Verify underlying ws is still open when idle
                raw_ws = getattr(self.ws, "_ws", None)
                if raw_ws is not None and getattr(raw_ws, "close_code", None) is not None:
                    self._fail_all("Colab kernel WebSocket closed remotely")
                    return
                conn_ready = getattr(self.ws, "connection_ready", None)
                if isinstance(conn_ready, threading.Event) and not conn_ready.is_set():
                    self._fail_all("Colab kernel WebSocket closed remotely")
                    return
                conn_thread = getattr(self.ws, "connection_thread", None)
                if (
                    conn_thread is not None
                    and callable(getattr(conn_thread, "is_alive", None))
                    and not conn_thread.is_alive()
                ):
                    self._fail_all("Colab kernel WebSocket reader thread exited")
                    return
            else:
                idle_polls = 0

    def _on_iopub_msg(self, msg: Any) -> None:
        if not isinstance(msg, dict):
            return
        mtype = (msg.get("header") or {}).get("msg_type")
        content = msg.get("content") or {}
        if mtype == "stream" and content.get("name", "stdout") == "stdout":
            txt = content.get("text") or ""
            if isinstance(txt, list):
                txt = "".join(str(x) for x in txt if x is not None)
            elif not isinstance(txt, str):
                txt = str(txt)
            if txt:
                self._feed_stdout(txt)
        elif mtype == "error":
            ename = content.get("ename", "Error")
            evalue = content.get("evalue", "")
            parent_header = msg.get("parent_header")
            parent_msg_id = (
                str(parent_header.get("msg_id") or "")
                if isinstance(parent_header, dict)
                else ""
            )
            is_bg = False
            if parent_msg_id:
                with self._state_lock:
                    if parent_msg_id in self._bg_msg_ids:
                        is_bg = True
                    elif self._bg_recent_errors.pop(parent_msg_id, None) is not None:
                        is_bg = True
            if is_bg:
                _log(
                    f"Warning: ignoring isolated background mux IOPub error "
                    f"(msg_id={parent_msg_id}): {ename}: {evalue}"
                )
                return
            self._fail_all(f"Remote kernel mux error: {ename}: {evalue}")

    def _handle_boot_id(self, new_boot: str) -> None:
        if self._boot_id is not None and self._boot_id != new_boot:
            with self._ws_send_lock:
                with self._cache_lock:
                    self._known_remote_keys.clear()
                self._tx_seq = 0
        self._boot_id = new_boot
        self._boot_evt.set()

    def _process_mux_frame(self, raw: bytes) -> None:
        if not raw:
            return
        if raw[0] != 1:
            msg = f"Unsupported mux frame version byte: {raw[0]}"
            _log(msg)
            self._fail_all(msg)
            return
        n = len(raw)
        pos = 1
        unpack_hdr = self._BIN_HDR_UNPACK
        while pos + 7 <= n:
            kind_code, rid_len, pay_len = unpack_hdr(raw, pos)
            pos += 7
            end = pos + rid_len + pay_len
            if end > n:
                self._fail_all("Truncated binary mux frame")
                return
            rid_bytes = raw[pos : pos + rid_len]
            pay_bytes = raw[pos + rid_len : end]
            pos = end

            if kind_code == 100:  # 'd' raw data chunk (hot path)
                if not pay_bytes:
                    continue
                rid = rid_bytes.decode("ascii")
                with self._state_lock:
                    handle = self._streams.get(rid)
                if handle is not None:
                    handle.events.put(("d", pay_bytes))
            elif kind_code == 109:  # 'm' metadata JSON
                rid = rid_bytes.decode("ascii")
                try:
                    meta = json.loads(pay_bytes.decode("utf-8"))
                except Exception as exc:
                    _log(f"Malformed mux meta payload: {exc}")
                    self._fail_all(f"Malformed mux meta payload: {exc}")
                    return
                with self._state_lock:
                    handle = self._streams.get(rid)
                if handle is not None:
                    handle.events.put(("m", meta))
            elif kind_code == 101:  # 'e' stream end
                rid = rid_bytes.decode("ascii")
                with self._state_lock:
                    handle = self._streams.get(rid)
                if handle is not None:
                    handle.events.put(("e", None))
            elif kind_code == 120:  # 'x' stream error
                rid = rid_bytes.decode("ascii")
                err_msg = pay_bytes.decode("utf-8", errors="replace")
                with self._state_lock:
                    handle = self._streams.get(rid)
                if handle is not None:
                    handle.events.put(("x", err_msg))
            elif kind_code == 77:  # 'M' cache miss
                rid = rid_bytes.decode("ascii")
                try:
                    missed = json.loads(pay_bytes.decode("utf-8"))
                except Exception:
                    missed = []
                with self._state_lock:
                    handle = self._streams.get(rid)
                if handle is not None:
                    handle.events.put(("miss", missed))
            elif kind_code == 112:  # 'p' heartbeat ping
                with self._state_lock:
                    handles = list(self._streams.values())
                for h in handles:
                    h.events.put(("p", None))
            elif kind_code == 66:  # 'B' boot
                self._handle_boot_id(rid_bytes.decode("utf-8", errors="replace"))
            elif kind_code == 70:  # 'F' fatal remote mux flusher error
                err_msg = (
                    pay_bytes.decode("utf-8", errors="replace")
                    or "Remote mux flusher failed"
                )
                self._fail_all(err_msg)
                return

    def _feed_stdout(self, text: str) -> None:
        if "\n" not in text:
            if len(self._line_buf) + len(text) > MAX_STREAM_LINE_BYTES * 2:
                self._line_buf = ""
                self._fail_all("Mux stdout frame exceeded buffer limit")
                return
            self._line_buf += text
            return
        self._line_buf += text
        lines = self._line_buf.split("\n")
        self._line_buf = lines.pop()
        if len(self._line_buf) > MAX_STREAM_LINE_BYTES * 2:
            self._line_buf = ""
            self._fail_all("Mux stdout frame exceeded buffer limit")
            return
        for raw_line in lines:
            if self._closed:
                return
            line = raw_line.rstrip("\r")
            if not line.startswith(MUX_FRAME_PREFIX):
                continue
            b85_payload = line[len(MUX_FRAME_PREFIX) :]
            try:
                decoded = base64.b85decode(b85_payload)
                # Tiny uncompressed frames (< 512 bytes) start with mux version
                # byte 0x01; zlib-compressed frames start with CMF (low nibble 8).
                raw_bytes = decoded if decoded[:1] == b"\x01" else zlib.decompress(decoded)
            except Exception as exc:
                _log(f"Mux frame decode failed: {exc}")
                self._fail_all(f"Mux frame decode error: {exc}")
                return
            self._process_mux_frame(raw_bytes)

    def _remember_keys_locked(self, keys: List[str]) -> None:
        for k in keys:
            self._known_remote_keys[k] = None
            self._known_remote_keys.move_to_end(k)
        while len(self._known_remote_keys) > self.MAX_KNOWN_KEYS:
            self._known_remote_keys.popitem(last=False)

    def _pack_request(
        self,
        req_id: str,
        remote_port: int,
        method: str,
        path: str,
        headers: List[Tuple[str, str]],
        body: bytes,
        remote_key_file: str,
        send_auth: bool,
        conn_timeout: int,
    ) -> Tuple[Dict[str, Any], Dict[str, Any]]:
        req_obj: Dict[str, Any] = {
            "id": req_id,
            "port": int(remote_port),
            "method": method,
            "path": path,
            "headers": headers,
            "rkey": remote_key_file or DEFAULT_REMOTE_KEY_FILE,
            "send_auth": bool(send_auth),
            "timeout": conn_timeout,
        }
        candidate_blobs: Dict[str, Any] = {}
        if body and body[:1] == b"{":
            try:
                doc = json.loads(body.decode("utf-8"))
            except Exception:
                doc = None
            if isinstance(doc, dict):
                with self._cache_lock:
                    rf = doc.get("response_format")
                    if isinstance(rf, dict):
                        rf_norm, rf_inv, rf_ts = _normalize_rf_for_cache(rf)
                        rf_canon = json.dumps(rf_norm, separators=(",", ":"), ensure_ascii=False)
                        rf_digest_hex = hashlib.blake2b(
                            rf_canon.encode("utf-8"), digest_size=12
                        ).hexdigest()
                        rf_key = f"rf:{rf_digest_hex[:16]}"
                        candidate_blobs[rf_key] = rf_canon
                        rf_ref: Dict[str, Any] = {"$ap_rf": rf_key}
                        if rf_inv is not None:
                            rf_ref["inv"] = rf_inv
                        if rf_ts:
                            rf_ref["ts"] = rf_ts
                        doc["response_format"] = rf_ref

                    def _dedup_val(val: Any) -> Any:
                        if isinstance(val, str):
                            if len(val) < 512:
                                return val
                            segs = _chunk_string_exact(val)
                            if len(segs) == 1 and len(segs[0]) > 8 * 1024 * 1024:
                                return val
                            seg_keys: List[str] = []
                            for seg in segs:
                                s_digest_hex = hashlib.blake2b(
                                    seg.encode("utf-8"), digest_size=12
                                ).hexdigest()
                                sk = f"s:{s_digest_hex[:16]}"
                                if sk not in candidate_blobs:
                                    candidate_blobs[sk] = seg
                                seg_keys.append(sk)
                            return {"$ap_s": seg_keys}
                        if isinstance(val, list):
                            return [_dedup_val(x) for x in val]
                        if isinstance(val, dict):
                            return {k: _dedup_val(v) for k, v in val.items()}
                        return val

                    for field in ("messages", "input", "system", "prompt"):
                        if field in doc:
                            doc[field] = _dedup_val(doc[field])

                req_obj["doc"] = doc
                return req_obj, candidate_blobs

        if body:
            req_obj["body_b85"] = base64.b85encode(body).decode("ascii")
        return req_obj, candidate_blobs

    def _submit_batched(self, req_obj: Dict[str, Any], new_blobs: Dict[str, Any]) -> None:
        """Coalesce concurrent persona submissions arriving within the same ~1ms burst
        into a single compressed WebSocket execute_request frame."""
        done = threading.Event()
        err_box: List[Optional[BaseException]] = [None]
        with self._batch_lock:
            self._batch_queue.append((req_obj, new_blobs, done, err_box))
            if self._batch_sending:
                is_leader = False
            else:
                self._batch_sending = True
                is_leader = True

        if not is_leader:
            if not done.wait(timeout=30.0):
                removed_from_queue = False
                with self._batch_lock:
                    for idx, item in enumerate(self._batch_queue):
                        if item[2] is done:
                            self._batch_queue.pop(idx)
                            removed_from_queue = True
                            break
                rid = str(req_obj.get("id") or "")
                if not removed_from_queue and rid and not self._closed:
                    threading.Thread(
                        target=self._cancel_remote,
                        args=(rid,),
                        name="colab-mux-cancel-timeout",
                        daemon=True,
                    ).start()
                raise TimeoutError("Timed out waiting for mux batch submission")
            if err_box[0] is not None:
                raise err_box[0]
            return

        try:
            first_iter = True
            while True:
                other_active = self.active_count() > 1
                with self._batch_lock:
                    if not self._batch_queue:
                        self._batch_sending = False
                        break
                    # Only yield briefly once to coalesce co-waking burst requests
                    # when other submitters are active or already queued; never
                    # double-sleep after the queue is drained.
                    should_coalesce = first_iter and (
                        len(self._batch_queue) > 1 or other_active
                    )
                if should_coalesce:
                    time.sleep(0.0015)
                first_iter = False
                def _est_str_bytes(s: str) -> int:
                    return len(s) if s.isascii() else len(s.encode("utf-8"))

                def _est_json_bytes(obj: Any) -> int:
                    if isinstance(obj, str):
                        return _est_str_bytes(obj) + 2
                    if isinstance(obj, dict):
                        total = 2
                        for k, v in obj.items():
                            total += _est_str_bytes(k) + 4 + _est_json_bytes(v)
                        return total
                    if isinstance(obj, list):
                        total = 2
                        for item in obj:
                            total += _est_json_bytes(item) + 1
                        return total
                    return 8

                def _est_item_bytes(r_obj: Dict[str, Any], r_blobs: Dict[str, Any]) -> int:
                    est = 1024 + len(str(r_obj.get("body_b85") or ""))
                    doc = r_obj.get("doc")
                    if doc is not None:
                        est += _est_json_bytes(doc)
                    if r_blobs:
                        for v in r_blobs.values():
                            est += _est_str_bytes(v) if isinstance(v, str) else 4096
                    return est

                with self._batch_lock:
                    if not self._batch_queue:
                        self._batch_sending = False
                        break
                    batch = []
                    est_total = 0
                    while self._batch_queue:
                        nxt = self._batch_queue[0]
                        nxt_sz = _est_item_bytes(nxt[0], nxt[1])
                        if batch and (est_total + nxt_sz) > self.MAX_BATCH_RAW_BYTES:
                            break
                        batch.append(self._batch_queue.pop(0))
                        est_total += nxt_sz

                send_exc: Optional[BaseException] = None
                ws_desynced = False
                try:
                    reqs_list: List[Dict[str, Any]] = [r_obj for r_obj, _, _, _ in batch]
                    with self._ws_send_lock:
                        if self._closed:
                            raise RuntimeError("Mux driver is closed")
                        merged_blobs: Dict[str, Any] = {}
                        touched_keys: List[str] = []
                        newly_remembered: List[str] = []
                        with self._cache_lock:
                            for _, r_blobs, _, _ in batch:
                                if not r_blobs:
                                    continue
                                for k, v in r_blobs.items():
                                    touched_keys.append(k)
                                    if k not in self._known_remote_keys and k not in merged_blobs:
                                        merged_blobs[k] = v
                            if touched_keys:
                                newly_remembered = list(merged_blobs.keys())
                                self._remember_keys_locked(touched_keys)
                        try:
                            env: Dict[str, Any] = {"reqs": reqs_list}
                            if merged_blobs:
                                env["blobs"] = merged_blobs
                            raw_env = json.dumps(
                                env, separators=(",", ":"), ensure_ascii=False
                            ).encode("utf-8")
                            self._tx_seq += 1
                            if self._tx_seq == 1:
                                self._tx_zcomp = zlib.compressobj(1)
                            zbytes = self._tx_zcomp.compress(raw_env) + self._tx_zcomp.flush(
                                zlib.Z_SYNC_FLUSH
                            )
                            ws_desynced = True
                            packed = base64.b85encode(zbytes).decode("ascii")

                            def _exec_ws(code_str: str) -> None:
                                try:
                                    self.ws.execute(
                                        code_str,
                                        silent=True,
                                        store_history=False,
                                        allow_stdin=False,
                                        stop_on_error=False,
                                    )
                                except TypeError:
                                    try:
                                        self.ws.execute(
                                            code_str, silent=True, store_history=False
                                        )
                                    except TypeError:
                                        self.ws.execute(code_str)

                            chunk_lim = self.MAX_WS_CHUNK_CHARS
                            if len(packed) <= chunk_lim:
                                _exec_ws(
                                    f"__import__('builtins')._AP_MUX.sz({self._tx_seq},{packed!r})"
                                )
                            else:
                                for off in range(0, len(packed), chunk_lim):
                                    piece = packed[off : off + chunk_lim]
                                    is_last = (off + chunk_lim) >= len(packed)
                                    if is_last:
                                        _exec_ws(
                                            f"__import__('builtins')._AP_MUX.sz({self._tx_seq},{piece!r},True)"
                                        )
                                    else:
                                        _exec_ws(
                                            f"__import__('builtins')._AP_MUX.szc({self._tx_seq},{piece!r})"
                                        )
                            ws_desynced = False
                        except BaseException:
                            if newly_remembered:
                                with self._cache_lock:
                                    for k in newly_remembered:
                                        self._known_remote_keys.pop(k, None)
                            raise
                except BaseException as exc:
                    send_exc = exc
                    if ws_desynced:
                        self._fail_all(f"Mux WebSocket execute failed: {exc}")
                for _, _, d_evt, e_box in batch:
                    e_box[0] = send_exc
                    d_evt.set()
                with self._batch_lock:
                    if not self._batch_queue:
                        self._batch_sending = False
                        break
        finally:
            orphans = []
            with self._batch_lock:
                if self._batch_sending:
                    self._batch_sending = False
                    if self._batch_queue:
                        orphans = self._batch_queue
                        self._batch_queue = []
            for _, _, d_evt, e_box in orphans:
                if e_box[0] is None:
                    e_box[0] = RuntimeError("Mux batch leader terminated unexpectedly")
                d_evt.set()

        if err_box[0] is not None:
            raise err_box[0]

    def _cancel_remote(self, req_id: str) -> None:
        try:
            self._ws_execute_silent(
                "try:\n"
                "    _m = getattr(__import__('builtins'), '_AP_MUX', None)\n"
                f"    if _m is not None: _m.c({req_id!r})\n"
                "except Exception:\n"
                "    pass",
                background=True,
            )
        except Exception:
            pass

    def execute_http(
        self,
        remote_port: int,
        method: str,
        path: str,
        headers: List[Tuple[str, str]],
        body: bytes,
        remote_key_file: str,
        send_auth: bool,
        remote_timeout: float,
        exec_timeout: float,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        on_heartbeat: Optional[Callable[[], None]] = None,
        is_disconnected: Optional[Callable[[], bool]] = None,
        _pre_reserved: bool = False,
    ) -> Tuple[bool, Optional[str]]:
        if is_disconnected is not None and is_disconnected():
            return False, "Client disconnected"
        self.ensure_bootstrapped(timeout=min(15.0, exec_timeout))
        try:
            rt_val = float(remote_timeout)
            if not math.isfinite(rt_val):
                rt_val = DEFAULT_IDLE_TIMEOUT_SECS
        except (TypeError, ValueError):
            rt_val = DEFAULT_IDLE_TIMEOUT_SECS
        conn_timeout = max(5, min(int(MAX_IDLE_TIMEOUT_SECS), int(round(rt_val))))

        for _miss_retry in range(2):
            if is_disconnected is not None and is_disconnected():
                return False, "Client disconnected"
            counted_unreserved = False
            with self._state_lock:
                if self._closed or self._broken_reason is not None:
                    return False, self._broken_reason or "Mux driver closed"
                self._next_id += 1
                req_id = f"{self._driver_gen}:{self._next_id:x}"
                handle = _MuxStreamHandle(req_id)
                self._streams[req_id] = handle
                if not _pre_reserved:
                    self._unreserved_streams += 1
                    counted_unreserved = True

            meta_received = False
            try:
                req_obj, new_blobs = self._pack_request(
                    req_id=req_id,
                    remote_port=remote_port,
                    method=method,
                    path=path,
                    headers=headers,
                    body=body,
                    remote_key_file=remote_key_file,
                    send_auth=send_auth,
                    conn_timeout=conn_timeout,
                )
                self._submit_batched(req_obj, new_blobs)

                deadline = time.monotonic() + exec_timeout
                last_disc_check = time.monotonic()
                missed_keys: Optional[List[str]] = None
                while True:
                    now = time.monotonic()
                    if is_disconnected is not None and (now - last_disc_check) >= 0.25:
                        last_disc_check = now
                        if is_disconnected():
                            raise _ClientDisconnected("Client disconnected")
                    rem = deadline - now
                    if rem <= 0:
                        self._cancel_remote(req_id)
                        return meta_received, "Colab kernel multiplexed stream timed out"
                    try:
                        kind, payload = handle.events.get(timeout=min(5.0, rem))
                    except queue.Empty:
                        if self._closed:
                            return meta_received, self._broken_reason or "Colab kernel proxy shutting down"
                        if is_disconnected is not None:
                            last_disc_check = time.monotonic()
                            if is_disconnected():
                                raise _ClientDisconnected("Client disconnected")
                        if on_heartbeat is not None:
                            on_heartbeat()
                        continue

                    if kind == "d":
                        if payload:
                            on_chunk(payload)
                    elif kind == "m":
                        if isinstance(payload, dict):
                            on_meta(payload)
                            meta_received = True
                    elif kind == "e":
                        if not meta_received:
                            return False, "Remote mux stream ended without HTTP metadata"
                        return True, None
                    elif kind == "p":
                        if on_heartbeat is not None:
                            on_heartbeat()
                    elif kind == "miss":
                        missed_keys = [str(k) for k in (payload or [])]
                        break
                    elif kind == "x":
                        msg = str(payload or "Remote stream error")
                        on_error(msg)
                        return meta_received, msg
                    elif kind == "transport_err":
                        msg = str(payload or "WebSocket transport error")
                        return meta_received, msg

                if missed_keys is not None and _miss_retry == 0:
                    with self._cache_lock:
                        for mk in missed_keys:
                            self._known_remote_keys.pop(mk, None)
                    continue
                return False, "Remote mux cache miss recovery exhausted"
            except _ClientDisconnected:
                _log(f"Client disconnected mid-stream (mux req {req_id}); aborting remote request.")
                self._cancel_remote(req_id)
                return meta_received, "Client disconnected"
            finally:
                with self._state_lock:
                    self._streams.pop(req_id, None)
                    if counted_unreserved:
                        self._unreserved_streams = max(0, self._unreserved_streams - 1)
                if counted_unreserved and self._on_release is not None:
                    try:
                        self._on_release()
                    except Exception:
                        pass

        return False, "Multiplexed request retry exhausted"

    def close(self) -> None:
        if self._closed:
            return
        try:
            self._ws_execute_silent(
                "try:\n"
                "    _m = getattr(__import__('builtins'), '_AP_MUX', None)\n"
                f"    if _m is not None and getattr(_m, 'driver_gen', None) == {self._driver_gen!r}: _m.shutdown()\n"
                "except Exception:\n"
                "    pass",
                background=True,
            )
        except Exception:
            pass
        self._fail_all("Mux driver closed")


_HTTPS_RPC_ROOT = "tmp/ap_https_rpc"
_HTTPS_RPC_STARTUP = "root/.ipython/profile_default/startup/00_ap_https_rpc.py"
_HTTPS_RPC_DAEMON_VERSION = "ap-https-rpc-v4"

_REMOTE_HTTPS_DAEMON_SOURCE = r"""#!/usr/bin/env python3
import base64
import concurrent.futures
import http.client
import json
import os
import re
import selectors
import signal
import subprocess
import sys
import threading
import time

ROOT = "/tmp/ap_https_rpc"
VERSION = "ap-https-rpc-v4"
_REQ_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,96}$")
HOP_HEADERS = frozenset({
    "connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
    "te", "trailers", "transfer-encoding", "upgrade",
})

def _is_valid_req_id(req_id: str) -> bool:
    return isinstance(req_id, str) and bool(_REQ_ID_RE.fullmatch(req_id))

os.makedirs(ROOT, mode=0o700, exist_ok=True)
try:
    os.chmod(ROOT, 0o700)
except OSError:
    pass
for sub in ("req", "work", "out", "done", "stream", "cancel"):
    sdir = os.path.join(ROOT, sub)
    os.makedirs(sdir, mode=0o700, exist_ok=True)
    try:
        os.chmod(sdir, 0o700)
    except OSError:
        pass

lock_path = os.path.join(ROOT, "daemon.pid")
ready_path = os.path.join(ROOT, "ready.json")
try:
    if os.path.isfile(lock_path):
        old_pid = int(open(lock_path, "r").read().strip() or "0")
        if old_pid > 1 and old_pid != os.getpid():
            os.kill(old_pid, 0)
            old_ver = None
            try:
                if os.path.isfile(ready_path):
                    old_ver = json.load(open(ready_path, "r", encoding="utf-8")).get("version")
            except Exception:
                old_ver = None
            if old_ver == VERSION:
                sys.exit(0)
            # Upgrade in place: terminate older daemon version before taking over.
            try:
                os.kill(old_pid, 15)
                for _ in range(25):
                    time.sleep(0.1)
                    try:
                        os.kill(old_pid, 0)
                    except OSError:
                        break
            except Exception:
                pass
except Exception:
    pass

def _open_private_file(path: str, mode: str):
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_NOFOLLOW", 0)
    if "a" in mode:
        flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(path, flags, 0o600)
    try:
        os.fchmod(fd, 0o600)
    except OSError:
        pass
    encoding = None if "b" in mode else "utf-8"
    return os.fdopen(fd, mode, encoding=encoding)

with _open_private_file(lock_path, "w") as lf:
    lf.write(str(os.getpid()))

def _write_json_atomic(target: str, obj: dict) -> None:
    tmp = f"{target}.{os.getpid()}.{threading.get_ident()}.tmp"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(tmp, flags, 0o600)
    try:
        try:
            os.fchmod(fd, 0o600)
        except OSError:
            pass
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(obj, fh)
        os.replace(tmp, target)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise

_write_json_atomic(ready_path, {"ok": True, "pid": os.getpid(), "version": VERSION})

def _kill_proc_tree(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except Exception:
        try:
            proc.kill()
        except Exception:
            pass

def _handle_exec(req_id: str, spec: dict) -> None:
    if not _is_valid_req_id(req_id):
        return
    code = spec.get("code", "")
    timeout = float(spec.get("timeout", 600.0) or 600.0)
    script_path = os.path.join(ROOT, "work", f"{req_id}.py")
    out_path = os.path.join(ROOT, "out", f"{req_id}.log")
    done_path = os.path.join(ROOT, "done", f"{req_id}.json")
    with _open_private_file(script_path, "w") as sf:
        sf.write(code)
    rc = 1
    total_bytes = 0
    try:
        with _open_private_file(out_path, "wb") as out_fh:
            proc = subprocess.Popen(
                [sys.executable, "-u", script_path],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                bufsize=0,
                start_new_session=True,
            )
            deadline = time.monotonic() + max(5.0, timeout)
            assert proc.stdout is not None
            stdout_fd = proc.stdout.fileno()
            sel = selectors.DefaultSelector()
            sel.register(stdout_fd, selectors.EVENT_READ)
            try:
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0.0:
                        _kill_proc_tree(proc)
                        try:
                            proc.wait(timeout=5)
                        except Exception:
                            pass
                        out_fh.write(b"\n[ap-https-rpc] execution timed out\n")
                        out_fh.flush()
                        rc = 124
                        break
                    events = sel.select(timeout=min(0.5, remaining))
                    if events:
                        chunk = os.read(stdout_fd, 4096)
                        if chunk:
                            out_fh.write(chunk)
                            out_fh.flush()
                            total_bytes += len(chunk)
                        else:
                            # EOF on stdout pipe
                            break
                    elif proc.poll() is not None:
                        # Process exited; drain any residual bytes without blocking.
                        while True:
                            if not sel.select(timeout=0.0):
                                break
                            tail = os.read(stdout_fd, 4096)
                            if not tail:
                                break
                            out_fh.write(tail)
                            out_fh.flush()
                            total_bytes += len(tail)
                        break
            finally:
                try:
                    sel.close()
                except Exception:
                    pass
                try:
                    proc.stdout.close()
                except Exception:
                    pass
            if rc != 124:
                try:
                    rc = proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    _kill_proc_tree(proc)
                    rc = 124
    except Exception as exc:
        with _open_private_file(out_path, "ab") as out_fh:
            out_fh.write(f"\n[ap-https-rpc] exec error: {exc}\n".encode("utf-8"))
        rc = 1
    finally:
        try:
            os.unlink(script_path)
        except Exception:
            pass
    _write_json_atomic(done_path, {"returncode": rc, "bytes": total_bytes})

def _handle_http(req_id: str, spec: dict) -> None:
    if not _is_valid_req_id(req_id):
        return
    stream_dir = os.path.join(ROOT, "stream")
    cancel_path = os.path.join(ROOT, "cancel", req_id)
    port = int(spec.get("remote_port", 8090))
    method = str(spec.get("method", "GET"))
    path = str(spec.get("path", "/health"))
    raw_headers = spec.get("headers") or []
    body = base64.b64decode(spec.get("body_b64") or "")
    remote_key_file = str(spec.get("remote_key_file") or "")
    send_auth = bool(spec.get("send_auth", False))
    remote_timeout = float(spec.get("remote_timeout", 600.0) or 600.0)

    hdrs = {}
    for pair in raw_headers:
        if isinstance(pair, (list, tuple)) and len(pair) == 2:
            k, v = str(pair[0]), str(pair[1])
            if k.lower() not in HOP_HEADERS and k.lower() != "host":
                hdrs[k] = v
    if send_auth and remote_key_file and os.path.isfile(remote_key_file):
        try:
            rkey = open(remote_key_file, "r", encoding="utf-8").read().strip()
            if rkey:
                for ek in [k for k in hdrs if k.lower() == "authorization"]:
                    del hdrs[ek]
                hdrs["Authorization"] = f"Bearer {rkey}"
        except Exception:
            pass
    hdrs["Host"] = f"127.0.0.1:{port}"
    if body and "content-length" not in {k.lower() for k in hdrs}:
        hdrs["Content-Length"] = str(len(body))

    seq = 0
    def write_seq(frames: list) -> None:
        nonlocal seq
        target = os.path.join(stream_dir, f"{req_id}_{seq:06d}.json")
        _write_json_atomic(target, {"frames": frames})
        seq += 1

    conn = None
    try:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=max(5.0, remote_timeout))
        conn.request(method, path, body=body if body else None, headers=hdrs)
        resp = conn.getresponse()
        resp_headers = []
        ctype = "application/json"
        for hk, hv in resp.getheaders():
            if hk.lower() not in HOP_HEADERS:
                resp_headers.append([hk, hv])
            if hk.lower() == "content-type":
                ctype = hv
        write_seq([{
            "t": "meta",
            "meta": {
                "status": int(resp.status),
                "reason": str(resp.reason or "OK"),
                "content_type": ctype,
                "headers": resp_headers,
            },
        }])
        read_fn = getattr(resp, "read1", resp.read)
        pending = bytearray()
        last_flush = time.monotonic()
        while True:
            if os.path.exists(cancel_path):
                return
            chunk = read_fn(16384)
            if not chunk:
                break
            pending.extend(chunk)
            now_m = time.monotonic()
            # Flush first chunk immediately for lowest TTFT; thereafter coalesce ~120ms or 16 KiB
            # into O(1) incremental sequence files (eliminates O(N^2) Tornado full-file reads).
            if seq == 1 or len(pending) >= 16384 or (now_m - last_flush) >= 0.12:
                write_seq([{
                    "t": "chunk",
                    "b64": base64.b64encode(bytes(pending)).decode("ascii"),
                }])
                pending.clear()
                last_flush = now_m
        final_frames = []
        if pending:
            final_frames.append({
                "t": "chunk",
                "b64": base64.b64encode(bytes(pending)).decode("ascii"),
            })
            pending.clear()
        final_frames.append({"t": "end"})
        write_seq(final_frames)
    except Exception as exc:
        try:
            write_seq([{"t": "err", "msg": str(exc)}])
        except Exception:
            pass
    finally:
        if conn is not None:
            try:
                conn.close()
            except Exception:
                pass
        try:
            if os.path.exists(cancel_path):
                os.unlink(cancel_path)
        except Exception:
            pass

_state_lock = threading.Lock()
_in_flight = set()
_active_req_ids = set()

def _dispatch_file(fname: str) -> None:
    if not (fname.endswith(".json") and _is_valid_req_id(fname[:-5])):
        with _state_lock:
            _in_flight.discard(fname)
        return
    src = os.path.join(ROOT, "req", fname)
    claim_path = os.path.join(ROOT, "work", f"{fname}.claimed")
    req_id = None
    try:
        if os.path.exists(claim_path):
            return
        try:
            with open(src, "r", encoding="utf-8") as fh:
                spec = json.load(fh)
        except Exception:
            # File may still be mid-write by Jupyter ContentsManager; retry next tick.
            return
        if not isinstance(spec, dict):
            return
        raw_req_id = str(spec.get("id") or fname[:-5])
        if not _is_valid_req_id(raw_req_id):
            # Reject invalid / path-traversal req_id immediately without touching any work/out/stream paths.
            try:
                os.unlink(src)
            except OSError:
                pass
            return
        # Atomically claim without moving or unlinking req/<fname>, so Jupyter's
        # FileContentsManager.save() -> self.get(path) never hits HTTP 404.
        try:
            fd = os.open(claim_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            os.close(fd)
        except FileExistsError:
            return
        req_id = raw_req_id
        with _state_lock:
            _active_req_ids.add(req_id)
        if spec.get("kind") == "exec":
            _handle_exec(req_id, spec)
        else:
            _handle_http(req_id, spec)
    finally:
        with _state_lock:
            _in_flight.discard(fname)
            if req_id is not None:
                _active_req_ids.discard(req_id)

def _extract_stream_req_id(fn: str):
    if fn.endswith(".json") and "_" in fn:
        base = fn[:-5]
        rid, seq_part = base.rsplit("_", 1)
        if seq_part.isdigit() and _is_valid_req_id(rid):
            return rid
    return None

pool = concurrent.futures.ThreadPoolExecutor(max_workers=24, thread_name_prefix="ap-https")
req_dir = os.path.join(ROOT, "req")
work_dir = os.path.join(ROOT, "work")
stream_dir = os.path.join(ROOT, "stream")
last_sweep = time.monotonic()
while True:
    try:
        for name in os.listdir(req_dir):
            if not (name.endswith(".json") and not name.startswith(".")):
                continue
            if not _is_valid_req_id(name[:-5]):
                continue
            if os.path.exists(os.path.join(work_dir, f"{name}.claimed")):
                continue
            with _state_lock:
                if name in _in_flight:
                    continue
                _in_flight.add(name)
            pool.submit(_dispatch_file, name)
        now = time.monotonic()
        if now - last_sweep > 5.0:
            last_sweep = now
            with _state_lock:
                protected = set(_active_req_ids)
            active_req_files = set(os.listdir(req_dir))
            # Immediately purge stream sequence files and claimed markers once the client
            # has deleted req/<req_id>.json (signalling request completion).
            for fn in os.listdir(stream_dir):
                rid = _extract_stream_req_id(fn)
                if rid is not None and rid not in protected and f"{rid}.json" not in active_req_files:
                    try:
                        os.unlink(os.path.join(stream_dir, fn))
                    except Exception:
                        pass
            for fn in os.listdir(work_dir):
                if fn.endswith(".json.claimed"):
                    req_name = fn[:-8]
                    rid = req_name[:-5]
                    if rid not in protected and req_name not in active_req_files:
                        try:
                            os.unlink(os.path.join(work_dir, fn))
                        except Exception:
                            pass
            req_cutoff = time.time() - 120.0
            for fn in list(active_req_files):
                if any(fn.startswith(rid) for rid in protected):
                    continue
                fp = os.path.join(req_dir, fn)
                try:
                    if os.path.getmtime(fp) < req_cutoff:
                        os.unlink(fp)
                except Exception:
                    pass
            cutoff = time.time() - 180.0
            for sub in ("work", "out", "done", "stream", "cancel"):
                sdir = os.path.join(ROOT, sub)
                for fn in os.listdir(sdir):
                    if any(fn.startswith(rid) for rid in protected):
                        continue
                    fp = os.path.join(sdir, fn)
                    try:
                        if os.path.getmtime(fp) < cutoff:
                            os.unlink(fp)
                    except Exception:
                        pass
    except Exception:
        pass
    time.sleep(0.04)
"""


class _HttpsContentsRpcDriver:
    """Pure-HTTPS Colab execution and HTTP/SSE forwarding driver over Jupyter Contents REST API.

    Used automatically whenever an enterprise or sandbox egress proxy blocks outbound
    `Upgrade: websocket` (`502 Bad Gateway` / `400` / `501`) while permitting standard HTTPS REST.
    """

    def __init__(
        self,
        get_credentials: Callable[[bool], Tuple[str, str]],
    ) -> None:
        self._get_credentials = get_credentials
        self._boot_lock = threading.Lock()
        self._bootstrapped_url: Optional[str] = None
        self._keepalive_lock = threading.Lock()
        self._keepalive_kernel_id: Optional[str] = None
        self._last_keepalive_ts: float = 0.0
        self._keepalive_in_flight: bool = False
        self._token_in_query_fallback: bool = False
        self._tls = threading.local()
        self._cleanup_pool = concurrent.futures.ThreadPoolExecutor(
            max_workers=2, thread_name_prefix="ap-https-clean"
        )

    def _runtime_request(
        self,
        method: str,
        target: str,
        token: str,
        *,
        params: Optional[Dict[str, str]] = None,
        json_body: Optional[Dict[str, Any]] = None,
        timeout: Tuple[float, float] = (10.0, 20.0),
        allow_query_fallback: bool = True,
    ) -> Any:
        """Send proxy auth strictly via X-Colab-Runtime-Proxy-Token header, only
        falling back to the legacy query parameter if an endpoint rejects header-only auth."""
        sess = self._session()
        req_params: Dict[str, str] = dict(params or {})
        headers = {"X-Colab-Runtime-Proxy-Token": token}
        if self._token_in_query_fallback:
            req_params["colab-runtime-proxy-token"] = token
            return sess.request(
                method,
                target,
                params=req_params,
                headers=headers,
                json=json_body,
                timeout=timeout,
            )
        resp = sess.request(
            method,
            target,
            params=req_params,
            headers=headers,
            json=json_body,
            timeout=timeout,
        )
        if allow_query_fallback and resp.status_code in (401, 403):
            fb_params = dict(req_params)
            fb_params["colab-runtime-proxy-token"] = token
            fb_resp = sess.request(
                method,
                target,
                params=fb_params,
                headers=headers,
                json=json_body,
                timeout=timeout,
            )
            if fb_resp.status_code in (200, 201, 204):
                self._token_in_query_fallback = True
            return fb_resp
        return resp

    def _ensure_keepalive_kernel_locked(self, url: str, token: str) -> None:
        """Keep one lightweight idle Jupyter kernel alive so Google Colab's ~20m
        zero-kernel orphan reaper never terminates an active pure-HTTPS RPC VM."""
        base = url.rstrip("/")
        params = {"authuser": "0"}
        try:
            rl = self._runtime_request(
                "GET", f"{base}/api/kernels", token, params=params, timeout=(8.0, 12.0)
            )
            if rl.status_code == 200:
                kernels = rl.json()
                if isinstance(kernels, list) and kernels:
                    kid = kernels[0].get("id")
                    if kid:
                        self._keepalive_kernel_id = str(kid)
                        self._last_keepalive_ts = time.monotonic()
                        return
            rk = self._runtime_request(
                "POST",
                f"{base}/api/kernels",
                token,
                params=params,
                json_body={"name": "python3"},
                timeout=(10.0, 15.0),
            )
            if rk.ok:
                kid = rk.json().get("id")
                if kid:
                    self._keepalive_kernel_id = str(kid)
                    self._last_keepalive_ts = time.monotonic()
        except Exception:
            pass

    def _maybe_touch_keepalive(self) -> None:
        """Periodically refresh Jupyter kernel activity over pure HTTPS (every 8 min)
        in a background thread so active long runs never hit Colab's 20-minute reaper."""
        now_m = time.monotonic()
        with self._keepalive_lock:
            if self._keepalive_in_flight or (now_m - self._last_keepalive_ts) < 480.0:
                return
            self._keepalive_in_flight = True
            kid = self._keepalive_kernel_id

        def _bg() -> None:
            try:
                url, token = self._get_credentials(False)
                base = url.rstrip("/")
                params = {"authuser": "0"}
                new_kid = kid
                restarted = False
                if new_kid:
                    r = self._runtime_request(
                        "POST",
                        f"{base}/api/kernels/{new_kid}/restart",
                        token,
                        params=params,
                        timeout=(10.0, 20.0),
                    )
                    restarted = r.status_code in (200, 201, 204)
                if not restarted:
                    rk = self._runtime_request(
                        "POST",
                        f"{base}/api/kernels",
                        token,
                        params=params,
                        json_body={"name": "python3"},
                        timeout=(10.0, 20.0),
                    )
                    if rk.ok and rk.json().get("id"):
                        new_kid = str(rk.json()["id"])
                        restarted = True
                with self._keepalive_lock:
                    if new_kid:
                        self._keepalive_kernel_id = new_kid
                    if restarted:
                        self._last_keepalive_ts = time.monotonic()
            except Exception:
                pass
            finally:
                with self._keepalive_lock:
                    self._keepalive_in_flight = False

        threading.Thread(target=_bg, name="ap-https-keepalive", daemon=True).start()

    def close(self) -> None:
        """Clean up the keepalive kernel and background stream-cleanup pool on shutdown."""
        with self._keepalive_lock:
            kid = self._keepalive_kernel_id
            self._keepalive_kernel_id = None
        if kid:
            try:
                url, token = self._get_credentials(False)
                base = url.rstrip("/")
                self._runtime_request(
                    "DELETE",
                    f"{base}/api/kernels/{kid}",
                    token,
                    params={"authuser": "0"},
                    timeout=(5.0, 6.0),
                )
            except Exception:
                pass
        try:
            self._cleanup_pool.shutdown(wait=False, cancel_futures=True)
        except Exception:
            pass

    def _schedule_delete(self, rel_path: str) -> None:
        def _do_del() -> None:
            try:
                self._contents_req("DELETE", rel_path, timeout=6.0)
            except Exception:
                pass
        try:
            self._cleanup_pool.submit(_do_del)
        except Exception:
            pass

    def _session(self) -> Any:
        import requests  # type: ignore[import-not-found]

        sess = getattr(self._tls, "requests_session", None)
        if sess is None:
            sess = requests.Session()
            ca = _resolve_env_ca_bundle()
            if ca:
                sess.verify = ca
            sess.headers.update(
                {
                    "User-Agent": "Mozilla/5.0 (compatible; Google-Agent; +https://developers.google.com/crawling/docs/crawlers-fetchers/google-agent)",
                    "X-Colab-Client-Agent": "colab-cli",
                }
            )
            self._tls.requests_session = sess
        return sess

    def _contents_req(
        self,
        method: str,
        rel_path: str,
        *,
        json_body: Optional[Dict[str, Any]] = None,
        with_content: bool = False,
        timeout: float = 20.0,
        force_refresh: bool = False,
    ) -> Any:
        url, token = self._get_credentials(force_refresh)
        base = url.rstrip("/")
        clean = urllib.parse.quote(rel_path.strip("/"), safe="/")
        target = f"{base}/api/contents/{clean}" if clean else f"{base}/api/contents"
        params: Dict[str, str] = {
            "authuser": "0",
            "content": "1" if with_content else "0",
        }
        eff_timeout = float(timeout)
        # First try header-only auth; only fall back to query-param token after
        # credential refresh still yields 401/403 (so stale tokens refresh cleanly
        # without ever placing proxy credentials in URL query strings).
        resp = self._runtime_request(
            method,
            target,
            token,
            params=params,
            json_body=json_body,
            timeout=(min(10.0, eff_timeout), eff_timeout),
            allow_query_fallback=force_refresh,
        )
        if resp.status_code in (401, 403) and not force_refresh:
            return self._contents_req(
                method,
                rel_path,
                json_body=json_body,
                with_content=with_content,
                timeout=timeout,
                force_refresh=True,
            )
        # Colab Go-proxy returns plain-text `404 page not found` when the remote VM was
        # preempted/terminated (distinct from Jupyter JSON `404 No such file or directory`).
        if resp.status_code == 404:
            ct = (resp.headers.get("content-type") or "").lower()
            if "json" not in ct and "page not found" in (resp.text or "").lower():
                self._bootstrapped_url = None
                if not force_refresh:
                    return self._contents_req(
                        method,
                        rel_path,
                        json_body=json_body,
                        with_content=with_content,
                        timeout=timeout,
                        force_refresh=True,
                    )
                raise RuntimeError(
                    f"Colab runtime proxy returned HTTP 404 page not found for {rel_path} "
                    "(session terminated or preempted)"
                )
        return resp

    def _put_bytes(self, rel_path: str, raw: bytes) -> None:
        fname = rel_path.rstrip("/").rsplit("/", 1)[-1]
        payload = {
            "name": fname,
            "path": rel_path.strip("/"),
            "type": "file",
            "format": "base64",
            "content": base64.b64encode(raw).decode("ascii"),
        }
        last_err: Optional[str] = None
        for attempt in range(3):
            try:
                resp = self._contents_req("PUT", rel_path, json_body=payload, timeout=25.0)
                if resp.status_code in (200, 201):
                    return
                last_err = f"HTTP {resp.status_code} {resp.text[:200]}"
                if resp.status_code not in (429, 500, 502, 503, 504):
                    break
            except Exception as exc:
                last_err = str(exc)
                if "session terminated" in last_err.lower() or "preempted" in last_err.lower():
                    raise
            if attempt < 2:
                time.sleep(0.5 * (attempt + 1))
        raise RuntimeError(f"HTTPS Contents PUT {rel_path} failed: {last_err}")

    def _ensure_dir(self, rel_path: str) -> None:
        r = self._contents_req("GET", rel_path, with_content=False, timeout=15.0)
        if r.status_code == 404:
            rc = self._contents_req(
                "PUT", rel_path, json_body={"type": "directory"}, timeout=15.0
            )
            if rc.status_code not in (200, 201):
                raise RuntimeError(
                    f"HTTPS Contents mkdir {rel_path} failed: HTTP {rc.status_code}"
                )

    def _decode_file_bytes(self, data: Dict[str, Any]) -> bytes:
        content = data.get("content", "")
        fmt = data.get("format")
        if fmt == "base64":
            return base64.b64decode(content)
        if fmt == "json" and not isinstance(content, str):
            return json.dumps(content).encode("utf-8")
        return str(content).encode("utf-8")

    def ensure_daemon(self) -> None:
        url, _ = self._get_credentials(False)
        if self._bootstrapped_url == url:
            return
        with self._boot_lock:
            url, token = self._get_credentials(False)
            if self._bootstrapped_url == url:
                return
            r_ready = self._contents_req(
                "GET", f"{_HTTPS_RPC_ROOT}/ready.json", with_content=True, timeout=12.0
            )
            if r_ready.status_code == 200:
                try:
                    meta = json.loads(self._decode_file_bytes(r_ready.json()).decode("utf-8"))
                    if meta.get("version") == _HTTPS_RPC_DAEMON_VERSION:
                        self._ensure_keepalive_kernel_locked(url, token)
                        self._bootstrapped_url = url
                        return
                except Exception:
                    pass

            for d in (
                _HTTPS_RPC_ROOT,
                f"{_HTTPS_RPC_ROOT}/req",
                f"{_HTTPS_RPC_ROOT}/work",
                f"{_HTTPS_RPC_ROOT}/out",
                f"{_HTTPS_RPC_ROOT}/done",
                f"{_HTTPS_RPC_ROOT}/stream",
                f"{_HTTPS_RPC_ROOT}/cancel",
                "root/.ipython",
                "root/.ipython/profile_default",
                "root/.ipython/profile_default/startup",
            ):
                self._ensure_dir(d)

            daemon_path = f"{_HTTPS_RPC_ROOT}/daemon.py"
            self._put_bytes(daemon_path, _REMOTE_HTTPS_DAEMON_SOURCE.encode("utf-8"))

            launcher = (
                "import os, subprocess, sys\n"
                "dp = '/tmp/ap_https_rpc/daemon.py'\n"
                "if os.path.isfile(dp):\n"
                "    subprocess.Popen([sys.executable, '-u', dp], start_new_session=True,"
                " stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
            )
            self._put_bytes(_HTTPS_RPC_STARTUP, launcher.encode("utf-8"))

            # Trigger IPython startup via pure-HTTPS POST /api/kernels. Keep this lightweight
            # idle kernel alive (after deleting 00_ap_https_rpc.py) so Colab's ~20-minute
            # zero-kernel reaper never terminates the VM during long pure-HTTPS inference runs.
            base = url.rstrip("/")
            rk = self._runtime_request(
                "POST",
                f"{base}/api/kernels",
                token,
                params={"authuser": "0"},
                json_body={"name": "python3"},
                timeout=(15.0, 20.0),
            )
            kid = rk.json().get("id") if rk.ok else None
            daemon_ready = False
            try:
                deadline = time.monotonic() + 20.0
                while time.monotonic() < deadline:
                    time.sleep(0.45)
                    rr = self._contents_req(
                        "GET",
                        f"{_HTTPS_RPC_ROOT}/ready.json",
                        with_content=True,
                        timeout=10.0,
                    )
                    if rr.status_code == 200:
                        try:
                            rmeta = json.loads(
                                self._decode_file_bytes(rr.json()).decode("utf-8")
                            )
                        except Exception:
                            rmeta = {}
                        if rmeta.get("version") == _HTTPS_RPC_DAEMON_VERSION:
                            daemon_ready = True
                            self._bootstrapped_url = url
                            if kid:
                                with self._keepalive_lock:
                                    self._keepalive_kernel_id = str(kid)
                                    self._last_keepalive_ts = time.monotonic()
                            _log(
                                "Pure-HTTPS Colab RPC daemon ready on remote VM "
                                "(WebSocket-free fallback active; keepalive kernel retained)."
                            )
                            return
                raise RuntimeError("Timed out waiting for pure-HTTPS Colab daemon ready.json")
            finally:
                try:
                    self._contents_req("DELETE", _HTTPS_RPC_STARTUP, timeout=8.0)
                except Exception:
                    pass
                if kid and not daemon_ready:
                    try:
                        self._runtime_request(
                            "DELETE",
                            f"{base}/api/kernels/{kid}",
                            token,
                            params={"authuser": "0"},
                            timeout=(8.0, 8.0),
                        )
                    except Exception:
                        pass

    def execute_code_streaming(
        self,
        code: str,
        timeout: float,
        on_stdout_chunk: Optional[Callable[[str], None]] = None,
    ) -> int:
        self.ensure_daemon()
        self._maybe_touch_keepalive()
        req_id = f"ex_{int(time.time() * 1000)}_{secrets.token_hex(6)}"
        spec = {
            "id": req_id,
            "kind": "exec",
            "code": code,
            "timeout": float(timeout),
        }
        req_rel = f"{_HTTPS_RPC_ROOT}/req/{req_id}.json"
        self._put_bytes(
            req_rel,
            json.dumps(spec).encode("utf-8"),
        )
        out_rel = f"{_HTTPS_RPC_ROOT}/out/{req_id}.log"
        done_rel = f"{_HTTPS_RPC_ROOT}/done/{req_id}.json"
        consumed = 0
        consecutive_errors = 0
        deadline = time.monotonic() + max(15.0, float(timeout) + 30.0)
        try:
            while time.monotonic() < deadline:
                try:
                    ro = self._contents_req("GET", out_rel, with_content=True, timeout=25.0)
                    if ro.status_code == 200:
                        raw = self._decode_file_bytes(ro.json())
                        if len(raw) > consumed:
                            delta = raw[consumed:].decode("utf-8", errors="replace")
                            consumed = len(raw)
                            if on_stdout_chunk is not None and delta:
                                on_stdout_chunk(delta)
                    rd = self._contents_req("GET", done_rel, with_content=True, timeout=25.0)
                    consecutive_errors = 0
                except Exception as exc:
                    consecutive_errors += 1
                    err_low = str(exc).lower()
                    if (
                        "session terminated" in err_low
                        or "preempted" in err_low
                        or consecutive_errors >= 4
                    ):
                        raise
                    time.sleep(min(2.0, 0.5 * consecutive_errors))
                    continue
                if rd.status_code == 200:
                    try:
                        ro2 = self._contents_req("GET", out_rel, with_content=True, timeout=20.0)
                        if ro2.status_code == 200:
                            raw2 = self._decode_file_bytes(ro2.json())
                            if len(raw2) > consumed:
                                delta2 = raw2[consumed:].decode("utf-8", errors="replace")
                                consumed = len(raw2)
                                if on_stdout_chunk is not None and delta2:
                                    on_stdout_chunk(delta2)
                    except Exception:
                        pass
                    done_meta = json.loads(self._decode_file_bytes(rd.json()).decode("utf-8"))
                    return int(done_meta.get("returncode", 0))
                time.sleep(0.35)
            raise TimeoutError(f"HTTPS Colab execution timed out after {timeout:.0f}s")
        finally:
            for p in (req_rel, out_rel, done_rel):
                try:
                    self._contents_req("DELETE", p, timeout=8.0)
                except Exception:
                    pass

    def execute_http(
        self,
        *,
        remote_port: int,
        method: str,
        path: str,
        headers: List[Tuple[str, str]],
        body: bytes,
        remote_key_file: str,
        send_auth: bool,
        remote_timeout: float,
        exec_timeout: float,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        on_heartbeat: Optional[Callable[[], None]] = None,
        is_disconnected: Optional[Callable[[], bool]] = None,
    ) -> Tuple[bool, Optional[str]]:
        self.ensure_daemon()
        self._maybe_touch_keepalive()
        req_id = f"ht_{int(time.time() * 1000)}_{secrets.token_hex(6)}"
        spec = {
            "id": req_id,
            "kind": "http",
            "remote_port": int(remote_port),
            "method": method,
            "path": path,
            "headers": [[k, v] for k, v in headers],
            "body_b64": base64.b64encode(body).decode("ascii") if body else "",
            "remote_key_file": remote_key_file,
            "send_auth": bool(send_auth),
            "remote_timeout": float(remote_timeout),
        }
        req_rel = f"{_HTTPS_RPC_ROOT}/req/{req_id}.json"
        cancel_rel = f"{_HTTPS_RPC_ROOT}/cancel/{req_id}"
        self._put_bytes(
            req_rel,
            json.dumps(spec).encode("utf-8"),
        )
        next_seq = 0
        meta_sent = False
        consecutive_errors = 0
        deadline = time.monotonic() + max(15.0, float(exec_timeout))
        last_hb = time.monotonic()
        try:
            while time.monotonic() < deadline:
                if is_disconnected is not None and is_disconnected():
                    try:
                        self._put_bytes(cancel_rel, b"1")
                    except Exception:
                        pass
                    return meta_sent, "Client disconnected"
                seq_rel = f"{_HTTPS_RPC_ROOT}/stream/{req_id}_{next_seq:06d}.json"
                try:
                    rs = self._contents_req("GET", seq_rel, with_content=True, timeout=30.0)
                except Exception as exc:
                    consecutive_errors += 1
                    err_str = str(exc)
                    if (
                        "session terminated" in err_str.lower()
                        or "preempted" in err_str.lower()
                        or consecutive_errors >= 4
                    ):
                        # Force credential check to catch remote preemption promptly.
                        try:
                            self._get_credentials(True)
                        except Exception as cred_exc:
                            err_str = str(cred_exc)
                        on_error(err_str)
                        return meta_sent, err_str
                    time.sleep(min(3.0, 0.5 * consecutive_errors))
                    continue

                if rs.status_code == 200:
                    consecutive_errors = 0
                    payload = json.loads(
                        self._decode_file_bytes(rs.json()).decode("utf-8", errors="replace")
                    )
                    frames = payload.get("frames") or []
                    self._schedule_delete(seq_rel)
                    next_seq += 1
                    for frame in frames:
                        ft = frame.get("t")
                        if ft == "meta":
                            on_meta(frame["meta"])
                            meta_sent = True
                        elif ft == "chunk":
                            chunk_bytes = base64.b64decode(frame.get("b64") or "")
                            if chunk_bytes:
                                on_chunk(chunk_bytes)
                        elif ft == "end":
                            return True, None
                        elif ft == "err":
                            msg = str(frame.get("msg") or "remote HTTP forward error")
                            on_error(msg)
                            return meta_sent, msg
                    # Immediately drain any subsequent sequence file without sleeping.
                    now = time.monotonic()
                    if on_heartbeat is not None and (now - last_hb) >= HEARTBEAT_INTERVAL_SECS:
                        last_hb = now
                        on_heartbeat()
                    continue
                elif rs.status_code == 404:
                    # Expected Jupyter JSON 404 while next sequence file is not written yet.
                    consecutive_errors = 0
                    now = time.monotonic()
                    if on_heartbeat is not None and (now - last_hb) >= HEARTBEAT_INTERVAL_SECS:
                        last_hb = now
                        on_heartbeat()
                    time.sleep(0.18 if next_seq > 0 else 0.35)
                else:
                    consecutive_errors += 1
                    if consecutive_errors >= 4:
                        msg = (
                            f"HTTPS Contents poll {seq_rel} failed repeatedly: "
                            f"HTTP {rs.status_code} {rs.text[:160]}"
                        )
                        try:
                            self._get_credentials(True)
                        except Exception as cred_exc:
                            msg = str(cred_exc)
                        on_error(msg)
                        return meta_sent, msg
                    time.sleep(min(3.0, 0.5 * consecutive_errors))
            timeout_msg = f"HTTPS Colab HTTP forward timed out after {exec_timeout:.0f}s"
            on_error(timeout_msg)
            return meta_sent, timeout_msg
        finally:
            try:
                self._contents_req("DELETE", req_rel, timeout=6.0)
            except Exception:
                pass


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
        self.mux_driver: Optional[_SlotMuxDriver] = None
        self.is_mux_slot = False
        self._lock = threading.Lock()
        self._init_lock = threading.Lock()
        self._closed = False

    def has_runtime(self) -> bool:
        with self._lock:
            return self.runtime is not None

    @staticmethod
    def _safe_manager_client(mgr: Any) -> Any:
        if mgr is None:
            return None
        try:
            return getattr(mgr, "client", None)
        except Exception:
            return None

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
        ws_client = _KernelSlot._safe_manager_client(mgr)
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

    @staticmethod
    def _is_valid_ws_client(cand: Any) -> bool:
        return (
            cand is not None
            and callable(getattr(cand, "execute", None))
            and callable(getattr(cand, "get_iopub_msg", None))
            and callable(getattr(cand, "get_shell_msg", None))
        )

    @staticmethod
    def _is_ws_alive(ws: Any) -> bool:
        if ws is None:
            return False
        raw_ws = getattr(ws, "_ws", None)
        if raw_ws is not None and getattr(raw_ws, "close_code", None) is not None:
            return False
        conn_ready = getattr(ws, "connection_ready", None)
        if isinstance(conn_ready, threading.Event) and not conn_ready.is_set():
            return False
        conn_thread = getattr(ws, "connection_thread", None)
        if (
            conn_thread is not None
            and callable(getattr(conn_thread, "is_alive", None))
            and not conn_thread.is_alive()
        ):
            return False
        ks = getattr(ws, "kernel_socket", None)
        if ks is not None and getattr(ks, "sock", None) is None and getattr(ks, "connected", None) is False:
            return False
        return True

    @staticmethod
    def _extract_ws_from_kc(kc: Any) -> Any:
        if kc is None:
            return None
        for cand in (
            _KernelSlot._safe_manager_client(getattr(kc, "_manager", None)),
            _KernelSlot._safe_manager_client(getattr(kc, "manager", None)),
            getattr(kc, "_ws_client", None),
            getattr(kc, "ws_client", None),
            getattr(kc, "client", None),
        ):
            if _KernelSlot._is_valid_ws_client(cand):
                return cand
        return None

    @staticmethod
    def _is_kernel_client_alive(rt: Any) -> bool:
        if rt is None:
            return False
        kc = getattr(rt, "_kernel_client", None)
        if kc is None:
            return False
        is_alive_fn = getattr(kc, "is_alive", None)
        if callable(is_alive_fn):
            try:
                if not is_alive_fn():
                    return False
            except Exception:
                pass
        mgr = getattr(kc, "_manager", None) or getattr(kc, "manager", None)
        if mgr is not None:
            mgr_alive = getattr(mgr, "is_alive", None)
            if callable(mgr_alive):
                try:
                    if not mgr_alive():
                        return False
                except Exception:
                    pass
        ws = _KernelSlot._extract_ws_from_kc(kc)
        if ws is not None:
            return _KernelSlot._is_ws_alive(ws)
        return mgr is not None

    @staticmethod
    def _extract_ws_client(rt: Any) -> Any:
        if rt is None:
            return None
        for direct_attr in ("_ws_client", "ws_client"):
            cand = getattr(rt, direct_attr, None)
            if _KernelSlot._is_valid_ws_client(cand):
                return cand
        kc = getattr(rt, "_kernel_client", None)
        cand = _KernelSlot._extract_ws_from_kc(kc)
        if cand is not None:
            return cand
        return None

    def ensure_mux_driver(
        self,
        url: str,
        token: str,
        max_streams: int = DEFAULT_MAX_STREAMS_PER_KERNEL,
        on_release: Optional[Callable[[], None]] = None,
    ) -> Optional[_SlotMuxDriver]:
        rt = self.ensure_runtime(url, token)
        if rt is None:
            return None
        with self._lock:
            if self._closed:
                return None
            if self.mux_driver is not None and self.mux_driver.is_healthy:
                return self.mux_driver
            self.mux_driver = None

        ws = self._extract_ws_client(rt)
        if ws is not None and not self._is_ws_alive(ws):
            ws = None
        if ws is None:
            # If kernel_client is already attached, try starting channels / extracting WS
            # without incurring a wasted dummy execute_code("") cold-start RTT.
            kc = getattr(rt, "_kernel_client", None)
            if kc is not None:
                for kc_meth in ("start", "start_channels"):
                    fn = getattr(kc, kc_meth, None)
                    if callable(fn):
                        try:
                            fn()
                        except Exception:
                            pass
                        ws = self._extract_ws_client(rt)
                        if ws is not None and self._is_ws_alive(ws):
                            break
                        ws = None
        if ws is None:
            for connect_meth in (
                "_ensure_connected",
                "_connect",
                "connect",
                "_get_kernel_client",
                "_ensure_kernel_client",
                "_start",
                "start",
            ):
                fn = getattr(rt, connect_meth, None)
                if callable(fn):
                    try:
                        fn()
                    except Exception:
                        pass
                    ws = self._extract_ws_client(rt)
                    if ws is not None and self._is_ws_alive(ws):
                        break
                    ws = None
        if ws is None:
            # Try property-based lazy kernel_client accessor if present.
            try:
                kc_prop = getattr(rt, "kernel_client", None)
            except Exception as kc_exc:
                if _is_ws_proxy_upgrade_block(kc_exc) or "handshake status 502" in str(kc_exc).lower() or "ai_personas_ws_proxy_blocked" in str(kc_exc).lower():
                    raise
                kc_prop = None
            if kc_prop is not None:
                cand = self._extract_ws_from_kc(kc_prop)
                if cand is not None and self._is_ws_alive(cand):
                    ws = cand
        if ws is None and not self._is_kernel_client_alive(rt):
            try:
                rt.execute_code("", timeout=15)
                ws = self._extract_ws_client(rt)
            except Exception as ws_exc:
                if _is_ws_proxy_upgrade_block(ws_exc) or "handshake status 502" in str(ws_exc).lower():
                    raise
                ws = None
        if ws is None:
            return None

        _enable_ws_tcp_nodelay(ws)
        with self._lock:
            if self._closed:
                return None
            if self.mux_driver is not None and self.mux_driver.is_healthy:
                return self.mux_driver
            drv = _SlotMuxDriver(ws, max_streams=max_streams, on_release=on_release)
            self.mux_driver = drv
            return drv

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
            drv = self.mux_driver
            self.mux_driver = None
            rt = self.runtime
            self.runtime = None
        if drv is not None:
            drv.close()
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
        max_streams_per_kernel: int = DEFAULT_MAX_STREAMS_PER_KERNEL,
        on_session_terminated: Optional[Callable[[str], None]] = None,
    ) -> None:
        self.session_name = session_name
        self.config_path = config_path
        self.auth_mode = auth_mode
        self.max_kernels = max(1, min(int(max_kernels), 12))
        self.max_streams_per_kernel = max(1, min(int(max_streams_per_kernel), 64))
        self.idle_timeout = _sanitize_idle_timeout(idle_timeout)
        self.exec_timeout = _sanitize_exec_timeout(exec_timeout)
        self.colab_bin = self._resolve_colab_bin(colab_bin)
        self.fresh_kernel = bool(fresh_kernel)
        self._on_session_terminated = on_session_terminated

        self._lock = threading.Lock()
        self._state: Any = None
        self._session: Any = None
        self._all_slots: List[_KernelSlot] = []
        self._pending_spawns = 0
        self._secondary_rejected = False
        self._use_subprocess_fallback = not _HAS_COLAB_SDK
        self._subprocess_lock = threading.Lock()
        self._active_subproc: Optional[subprocess.Popen[bytes]] = None
        self._closed = False
        self._session_terminated = False
        self._terminated_reason: Optional[str] = None
        self._active_streams_lock = threading.Lock()
        self._active_healthy_streams = 0
        self._active_in_flight_streams = 0
        self._has_ever_succeeded = False
        self._last_healthy_monotonic = 0.0
        self._last_inference_activity_monotonic = time.monotonic()
        self._mux_init_lock = threading.Lock()
        self._mux_cap_cond = threading.Condition()
        self._mux_shard_lock = threading.Lock()
        self._mux_shard_spawning = 0
        self._prewarm_started = False
        self._prewarm_stop = threading.Event()
        self._ws_force_https = os.environ.get("AI_PERSONAS_COLAB_HTTPS_RPC", "").strip().lower() in ("1", "true", "yes")
        self._ws_blocked_until: float = 0.0
        self._https_rpc_driver: Optional[_HttpsContentsRpcDriver] = None

        if not self._use_subprocess_fallback:
            sdk_init_backoffs = (0.5, 1.5)
            max_sdk_init_attempts = len(sdk_init_backoffs) + 1
            last_exc: Optional[BaseException] = None
            attempts_made = 0
            for attempt in range(1, max_sdk_init_attempts + 1):
                attempts_made = attempt
                try:
                    self._state = None
                    self._session = None
                    self._all_slots.clear()
                    self._init_sdk_state()
                    self._init_primary_slot()
                    last_exc = None
                    break
                except (Exception, SystemExit) as exc:
                    last_exc = exc
                    msg = str(exc)
                    is_incompatible = (
                        "Colab SDK classes unavailable" in msg
                        or "Incompatible colab_cli" in msg
                    )
                    if is_incompatible or attempt >= max_sdk_init_attempts:
                        break
                    delay = sdk_init_backoffs[attempt - 1]
                    _log(
                        f"Colab SDK initialization attempt {attempt}/{max_sdk_init_attempts} "
                        f"failed transiently ({exc}); retrying in {delay:.1f}s..."
                    )
                    time.sleep(delay)
            if last_exc is not None:
                _log(
                    f"Colab SDK initialization failed after {attempts_made}/{max_sdk_init_attempts} "
                    f"attempt(s) ({last_exc}); falling back to 1-by-1 'colab exec' subprocess mode."
                )
                self._state = None
                self._session = None
                self._all_slots.clear()
                self._use_subprocess_fallback = True

    @property
    def _ws_upgrade_blocked(self) -> bool:
        if self._ws_force_https:
            return True
        return self._ws_blocked_until > 0.0 and time.monotonic() < self._ws_blocked_until

    @_ws_upgrade_blocked.setter
    def _ws_upgrade_blocked(self, blocked: bool) -> None:
        if blocked:
            self._ws_blocked_until = time.monotonic() + WS_UPGRADE_BLOCK_COOLDOWN_SECS
        else:
            self._ws_blocked_until = 0.0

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
        if self._session_terminated:
            raise _RemoteSessionTerminated(
                self._terminated_reason
                or f"Colab session {self.session_name!r} terminated remotely"
            )
        if self._state is None:
            raise RuntimeError("Colab SDK state is not initialized")

        if (force or self._token_near_expiry(self._session)) and self._session is not None:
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
                    raise _RemoteSessionTerminated(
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
                raise _RemoteSessionTerminated(
                    f"Colab session {self.session_name!r} not found or terminated"
                )
            self._session = sess
        return self._session

    def _ensure_https_rpc_driver(self) -> _HttpsContentsRpcDriver:
        with self._lock:
            if self._https_rpc_driver is None:
                self._https_rpc_driver = _HttpsContentsRpcDriver(self._get_fresh_credentials)
            return self._https_rpc_driver

    def _get_fresh_credentials(self, force: bool = False) -> Tuple[str, str]:
        try:
            with self._lock:
                sess = self._refresh_session_locked(force=force)
                return str(sess.url), str(sess.token)
        except _RemoteSessionTerminated as exc:
            self.mark_session_terminated(str(exc))
            raise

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
        if self.fresh_kernel:
            _log(
                "Fresh-kernel mode active: slot #0 will allocate a new dedicated "
                "Jupyter kernel instead of reusing persisted kernel_id."
            )

    @staticmethod
    def _build_runtime_urllib_opener() -> urllib.request.OpenerDirector:
        class _NoCrossOriginAuthRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(self, req, fp, code, msg, headers, newurl):
                resolved = urllib.parse.urljoin(req.full_url, newurl)
                p_old = urllib.parse.urlparse(req.full_url)
                p_new = urllib.parse.urlparse(resolved)
                if (p_new.scheme or "").lower() != "https":
                    raise urllib.error.HTTPError(
                        resolved,
                        code,
                        f"Refusing non-HTTPS redirect to scheme {p_new.scheme!r}",
                        headers,
                        fp,
                    )
                nr = super().redirect_request(req, fp, code, msg, headers, resolved)
                if nr is not None and (p_old.netloc or "").lower() != (p_new.netloc or "").lower():
                    for h in ("Authorization", "authorization", "X-Colab-Runtime-Proxy-Token"):
                        nr.remove_header(h)
                        if hasattr(nr, "unredirected_hdrs"):
                            nr.unredirected_hdrs.pop(h, None)
                return nr

        handlers: List[Any] = [_NoCrossOriginAuthRedirect()]
        ca_bundle = _resolve_env_ca_bundle()
        if ca_bundle:
            ctx = ssl.create_default_context(cafile=ca_bundle)
            handlers.append(urllib.request.HTTPSHandler(context=ctx))
        return urllib.request.build_opener(*handlers)

    @staticmethod
    def _validate_runtime_https_url(url: str) -> str:
        parsed = urllib.parse.urlparse(url.strip())
        if (parsed.scheme or "").lower() != "https" or not parsed.hostname:
            raise ValueError(f"Refusing non-HTTPS Colab runtime URL: {url!r}")
        return url.strip().rstrip("/")

    def _create_secondary_kernel(
        self, url: str, token: str
    ) -> Tuple[Optional[str], bool]:
        """Attempt to spawn a secondary kernel. Returns (kernel_id, permanently_rejected).
        Only explicit 400/403/404/405 rejections set permanently_rejected=True; transient
        network or 401/5xx errors leave secondary kernel creation eligible for retry."""
        try:
            safe_base = self._validate_runtime_https_url(url)
        except ValueError as exc:
            _log(str(exc))
            return None, True
        endpoint = f"{safe_base}/api/kernels"
        body = json.dumps({"name": "python3"}).encode("utf-8")
        headers = {
            "X-Colab-Client-Agent": "colab-cli",
            "X-Colab-Runtime-Proxy-Token": token,
            "Content-Type": "application/json",
            "Accept": "application/json",
        }
        ap = getattr(self._state, "auth_provider", None) if self._state is not None else None
        tok_fn = getattr(ap, "get_access_token", None) if ap is not None else None
        if callable(tok_fn):
            try:
                oauth_tok = tok_fn()
                if isinstance(oauth_tok, str) and oauth_tok.strip():
                    headers["Authorization"] = f"Bearer {oauth_tok.strip()}"
            except Exception:
                pass
        req = urllib.request.Request(endpoint, data=body, headers=headers, method="POST")
        opener = self._build_runtime_urllib_opener()
        try:
            with opener.open(req, timeout=12) as resp:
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
        try:
            safe_base = self._validate_runtime_https_url(url)
        except ValueError:
            return
        endpoint = f"{safe_base}/api/kernels/{urllib.parse.quote(str(kernel_id), safe='')}"
        headers = {
            "X-Colab-Client-Agent": "colab-cli",
            "X-Colab-Runtime-Proxy-Token": token,
        }
        req = urllib.request.Request(endpoint, headers=headers, method="DELETE")
        try:
            opener = self._build_runtime_urllib_opener()
            with opener.open(req, timeout=5):
                pass
        except Exception:
            pass

    def _try_spawn_secondary_slot(
        self,
        is_mux_slot: bool = False,
        max_slots: Optional[int] = None,
    ) -> Optional[_KernelSlot]:
        cap = (
            self.max_kernels
            if max_slots is None
            else min(self.max_kernels, max(1, int(max_slots)))
        )
        with self._lock:
            if (
                self._closed
                or self._secondary_rejected
                or len(self._all_slots) + self._pending_spawns >= cap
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
                if self._closed or len(self._all_slots) >= cap:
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
                created_slot.is_mux_slot = bool(is_mux_slot)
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
            ws_client = _KernelSlot._safe_manager_client(mgr)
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

    def is_session_terminated(self) -> bool:
        return self._session_terminated

    def terminated_reason(self) -> Optional[str]:
        return self._terminated_reason

    def mark_session_terminated(self, reason: str) -> None:
        clean_reason = reason or f"Colab session {self.session_name!r} terminated remotely"
        self._prewarm_stop.set()
        with self._lock:
            already = self._session_terminated
            self._session_terminated = True
            if self._terminated_reason is None:
                self._terminated_reason = clean_reason
            self._session = None
            slots = list(self._all_slots)
        for sl in slots:
            with sl._lock:
                sl.is_mux_slot = False
                drv = sl.mux_driver
                sl.mux_driver = None
            if drv is not None:
                try:
                    drv._fail_all(clean_reason)
                except Exception:
                    pass
        self._notify_mux_capacity()
        if not already:
            _log(
                f"Terminal remote session termination detected ({clean_reason}); "
                "clearing mux slots, fast-failing requests with HTTP 503, and initiating proxy shutdown."
            )
            cb = self._on_session_terminated
            if cb is not None:
                threading.Thread(
                    target=cb,
                    args=(clean_reason,),
                    name="colab-term-shutdown",
                    daemon=True,
                ).start()

    def record_inference_activity(self) -> None:
        with self._active_streams_lock:
            self._last_inference_activity_monotonic = time.monotonic()

    @property
    def last_inference_activity_monotonic(self) -> float:
        with self._active_streams_lock:
            return self._last_inference_activity_monotonic

    def has_active_inference_streams(self) -> bool:
        with self._active_streams_lock:
            if self._active_in_flight_streams > 0 or self._active_healthy_streams > 0:
                return True
        with self._lock:
            slots = list(self._all_slots)
        return any(
            s.mux_driver is not None and s.mux_driver.active_count() > 0
            for s in slots
        )

    def close_secondary_idle_slots(self) -> int:
        """Close secondary pre-warmed kernel WebSockets (slot #1..) when idle
        so they stop sending keepalive pings."""
        with self._lock:
            secondary_slots = [s for s in self._all_slots if s.slot_index > 0]
        closed_count = 0
        for sl in secondary_slots:
            with sl._lock:
                drv = sl.mux_driver
                if drv is not None and drv.active_count() > 0:
                    continue
                has_live = sl.runtime is not None or drv is not None
            if has_live:
                try:
                    sl.close_connection(permanent=False)
                    closed_count += 1
                except Exception:
                    pass
        return closed_count

    def has_active_healthy_stream(self) -> bool:
        with self._active_streams_lock:
            return self._active_healthy_streams > 0

    def is_actively_serving(self) -> bool:
        """True when a 2xx inference stream is active OR the remote server has
        already proven healthy and kernel slots are busy executing live
        prefill/inference requests or spawning secondary kernel slots (prevents
        /health & /v1/models 502s during long 30K-token prompt evaluations and
        multi-persona batch bursts)."""
        if self._session_terminated:
            return False
        with self._active_streams_lock:
            return self._active_healthy_streams > 0 or (
                self._has_ever_succeeded
                and (self._active_in_flight_streams > 0 or self._pending_spawns > 0)
            )

    def is_recently_healthy(self, max_age_secs: float = RECENT_HEALTH_FASTPATH_SECS) -> bool:
        if self._session_terminated:
            return False
        with self._active_streams_lock:
            if self._active_healthy_streams > 0:
                return True
            if self._has_ever_succeeded and (
                self._active_in_flight_streams > 0
                or self._pending_spawns > 0
                or (time.monotonic() - self._last_healthy_monotonic) <= max_age_secs
            ):
                return True
            return False

    def _mark_ever_succeeded(
        self,
        slot: Optional[_KernelSlot] = None,
        mode_label: Optional[str] = None,
    ) -> bool:
        flipped = False
        now = time.monotonic()
        with self._active_streams_lock:
            self._last_healthy_monotonic = now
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
                label = mode_label or "subprocess mode"
                _log(
                    f"Established first healthy connection to remote inference server ({label})."
                )
        return flipped

    def _notify_mux_capacity(self) -> None:
        with self._mux_cap_cond:
            self._mux_cap_cond.notify_all()

    def _has_any_healthy_mux_driver(self) -> bool:
        with self._lock:
            slots = list(self._all_slots)
        return any(
            s.mux_driver is not None and s.mux_driver.is_healthy
            for s in slots
        )

    def _bootstrap_mux_on_slot(
        self, slot: _KernelSlot, force_refresh: bool = False
    ) -> Optional[_SlotMuxDriver]:
        with slot._init_lock:
            if self._closed:
                return None
            with slot._lock:
                existing = slot.mux_driver
                if existing is not None and existing.is_healthy:
                    slot.is_mux_slot = True
                    return existing
            if existing is not None and not existing.is_healthy:
                slot.close_connection(permanent=False)
            url, token = self._get_fresh_credentials(force=force_refresh)
            drv = slot.ensure_mux_driver(
                url,
                token,
                max_streams=self.max_streams_per_kernel,
                on_release=self._notify_mux_capacity,
            )
            if drv is None:
                return None
            drv.ensure_bootstrapped(timeout=15.0)
            self._sync_slot_ids(slot, slot.runtime)
            if drv.is_healthy:
                with slot._lock:
                    slot.is_mux_slot = True
                self._notify_mux_capacity()
                return drv
            return None

    def _maybe_trigger_mux_shard(self, target_shards: int) -> None:
        if (
            self._closed
            or self._secondary_rejected
            or self._use_subprocess_fallback
            or self.max_kernels < 2
        ):
            return
        capped_target = min(self.max_kernels, MUX_MAX_SHARD_KERNELS, max(2, target_shards))
        with self._mux_shard_lock:
            with self._lock:
                slots = list(self._all_slots)
                pending = self._pending_spawns
            healthy_mux = sum(
                1 for s in slots if s.mux_driver is not None and s.mux_driver.is_healthy
            )
            if healthy_mux + self._mux_shard_spawning >= capped_target:
                return
            dead_mux_slots = [
                s
                for s in slots
                if s.is_mux_slot
                and (s.mux_driver is None or not s.mux_driver.is_healthy)
            ]
            if not dead_mux_slots and (len(slots) + pending) >= capped_target:
                return
            self._mux_shard_spawning += 1
            revive_slot = dead_mux_slots[0] if dead_mux_slots else None

        def _shard_worker() -> None:
            try:
                if self._closed or self._prewarm_stop.is_set() or self._secondary_rejected:
                    return
                slot = revive_slot
                if slot is None:
                    slot = self._try_spawn_secondary_slot(
                        is_mux_slot=True, max_slots=capped_target
                    )
                if slot is None or self._closed:
                    return
                try:
                    drv = self._bootstrap_mux_on_slot(slot, force_refresh=False)
                    if drv is not None:
                        _log(
                            f"Sharded mux kernel slot #{slot.slot_index} ready "
                            f"(capacity={drv.max_streams} streams)."
                        )
                except Exception as exc:
                    _log(
                        f"Mux shard bootstrap for slot #{slot.slot_index} deferred ({exc}); "
                        "continuing with existing mux kernel(s)."
                    )
                    slot.close_connection(permanent=False)
            finally:
                with self._mux_shard_lock:
                    self._mux_shard_spawning = max(0, self._mux_shard_spawning - 1)

        threading.Thread(
            target=_shard_worker,
            name="colab-mux-shard",
            daemon=True,
        ).start()

    def _start_prewarm_secondary_kernels(self) -> None:
        with self._lock:
            if self._prewarm_started or self._closed or self._secondary_rejected:
                return
            self._prewarm_started = True
        target_warm = min(self.max_kernels, 2)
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
                if self._prewarm_stop.wait(0.25):
                    return
                if self._closed or self._secondary_rejected:
                    return
                slot = self._try_spawn_secondary_slot(
                    is_mux_slot=True, max_slots=target_warm
                )
                if slot is None:
                    continue
                try:
                    drv = self._bootstrap_mux_on_slot(slot, force_refresh=False)
                    if drv is not None:
                        _log(
                            f"Pre-warmed mux kernel slot #{slot.slot_index} "
                            f"ready for sharded streaming (capacity={drv.max_streams})."
                        )
                except Exception as exc:
                    _log(
                        f"Pre-warm mux connect for slot #{slot.slot_index} deferred ({exc}); "
                        "slot will connect on demand."
                    )
                    slot.close_connection(permanent=False)

        threading.Thread(
            target=_prewarm_worker,
            name="colab-kernel-prewarm",
            daemon=True,
        ).start()

    def _mark_stream_in_flight(self, active: bool) -> None:
        with self._active_streams_lock:
            if active:
                self._active_in_flight_streams += 1
            else:
                self._active_in_flight_streams = max(0, self._active_in_flight_streams - 1)

    def _mark_stream_healthy(self, active: bool) -> None:
        now = time.monotonic()
        with self._active_streams_lock:
            if active:
                self._active_healthy_streams += 1
                self._has_ever_succeeded = True
                self._last_healthy_monotonic = now
            else:
                self._active_healthy_streams = max(0, self._active_healthy_streams - 1)
                self._last_healthy_monotonic = now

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

    def _try_pick_least_loaded_mux(
        self, max_load: Optional[int] = None
    ) -> Optional[Tuple[_KernelSlot, _SlotMuxDriver]]:
        """Atomically reserve one stream slot on the least-loaded healthy mux kernel,
        and proactively trigger sharded secondary mux kernels when load grows."""
        with self._lock:
            slots = list(self._all_slots)
        healthy: List[Tuple[int, int, _KernelSlot, _SlotMuxDriver]] = []
        for sl in slots:
            drv = sl.mux_driver
            if drv is not None and drv.is_healthy:
                healthy.append((drv.active_count(), sl.slot_index, sl, drv))
        if not healthy:
            return None
        healthy.sort(key=lambda t: (t[0], t[1]))
        picked: Optional[Tuple[_KernelSlot, _SlotMuxDriver]] = None
        for _, _, sl, drv in healthy:
            if drv.try_reserve_capacity(max_load=max_load):
                picked = (sl, drv)
                break
        if picked is not None and self.max_kernels >= 2 and not self._secondary_rejected:
            shard_cap = min(self.max_kernels, MUX_MAX_SHARD_KERNELS)
            if len(healthy) < shard_cap:
                # Re-evaluate load after atomic reservation (this stream is now counted).
                post_loads = [d.active_count() for _, _, _, d in healthy]
                min_load = min(post_loads)
                total_active = sum(post_loads)
                if (
                    min_load >= MUX_SHARD_STREAM_THRESHOLD
                    or (len(healthy) == 1 and total_active >= MUX_SHARD_STREAM_THRESHOLD)
                ):
                    self._maybe_trigger_mux_shard(
                        target_shards=min(shard_cap, len(healthy) + 1)
                    )
        return picked

    def _select_mux_slot(
        self,
        is_disconnected: Optional[Callable[[], bool]] = None,
        wait_timeout: Optional[float] = None,
    ) -> Optional[Tuple[_KernelSlot, _SlotMuxDriver]]:
        """Atomically reserve and return a (_KernelSlot, _SlotMuxDriver) with free
        concurrent stream capacity, sharding across up to `min(max_kernels, 3)`
        active mux kernels by least-loaded routing."""
        if (
            self._closed
            or self._session_terminated
            or self._use_subprocess_fallback
        ):
            return None

        # Fast path: atomically reserve on least-loaded healthy mux kernel.
        picked = self._try_pick_least_loaded_mux()
        if picked is not None:
            return picked

        # Slow path: bootstrap primary slot (or revive dead mux slot / spawn overflow shard).
        with self._mux_init_lock:
            if self._closed or self._session_terminated:
                return None
            picked = self._try_pick_least_loaded_mux()
            if picked is not None:
                return picked
            with self._lock:
                slots = list(self._all_slots)
            if not slots:
                return None

            # Try bootstrapping slot #0 or any designated mux slot whose driver died.
            candidates = [
                sl
                for sl in slots
                if (sl.slot_index == 0 or sl.is_mux_slot)
                and (sl.mux_driver is None or not sl.mux_driver.is_healthy)
            ]
            for target_slot in candidates:
                existing_drv = target_slot.mux_driver
                for boot_attempt in range(2 if existing_drv is None else 1):
                    try:
                        drv = self._bootstrap_mux_on_slot(
                            target_slot,
                            force_refresh=(existing_drv is not None or boot_attempt > 0),
                        )
                        if drv is not None and drv.try_reserve_capacity():
                            self._ws_blocked_until = 0.0
                            return target_slot, drv
                        if drv is None:
                            break
                    except Exception as exc:
                        formatted = _format_exc_with_status(exc)
                        _log(
                            f"Mux initialization note on slot #{target_slot.slot_index}: {formatted}"
                        )
                        low_fmt = formatted.lower()
                        if (
                            _is_ws_proxy_upgrade_block(exc)
                            or "ai_personas_ws_proxy_blocked" in low_fmt
                            or "websocket_upgrade_blocked_by_proxy" in low_fmt
                            or ("handshake status 502" in low_fmt and "protocol error" in low_fmt)
                        ):
                            self._ws_upgrade_blocked = True
                            _log(
                                "Outbound WebSocket upgrade blocked by proxy; switching Colab "
                                "bridge seamlessly to pure-HTTPS Contents RPC transport."
                            )
                            return None
                        if _is_session_terminated_error(formatted, exc):
                            with target_slot._lock:
                                target_slot.is_mux_slot = False
                            self.mark_session_terminated(formatted)
                            return None
                        err_status, _ = _classify_colab_error(formatted, exc)
                        if err_status in (401, 403):
                            raise RuntimeError(formatted) from exc
                        if boot_attempt == 0 and existing_drv is None and not self._closed:
                            err_low = formatted.lower()
                            if (
                                isinstance(exc, TimeoutError)
                                or "404" in err_low
                                or "kernel not found" in err_low
                                or "no such kernel" in err_low
                                or "kernel died" in err_low
                            ):
                                with target_slot._lock:
                                    target_slot.kernel_id = None
                                    target_slot.session_id = None
                            target_slot.close_connection(permanent=False)
                            continue
                        break

            # All existing mux slots are at max_streams capacity; lazily spawn a secondary mux kernel.
            if not self._session_terminated and self._has_any_healthy_mux_driver():
                spawned = self._try_spawn_secondary_slot(is_mux_slot=True)
                if spawned is not None:
                    try:
                        drv = self._bootstrap_mux_on_slot(spawned, force_refresh=False)
                        if drv is not None and drv.try_reserve_capacity():
                            return spawned, drv
                    except Exception as exc:
                        if _is_session_terminated_error(str(exc), exc):
                            with spawned._lock:
                                spawned.is_mux_slot = False
                            self.mark_session_terminated(str(exc))
                            return None
                        spawned.close_connection(permanent=False)

        # Wait cleanly for mux capacity release when healthy mux drivers are saturated.
        # NEVER wait 15s-900s on _mux_cap_cond when 0 healthy mux drivers exist or session is terminated!
        if self._session_terminated or not self._has_any_healthy_mux_driver():
            return None
        budget = self.idle_timeout if wait_timeout is None else max(0.5, float(wait_timeout))
        deadline = time.monotonic() + budget
        while not self._closed and not self._session_terminated:
            if is_disconnected is not None and is_disconnected():
                return None
            picked = self._try_pick_least_loaded_mux()
            if picked is not None:
                return picked
            if not self._has_any_healthy_mux_driver():
                return None
            rem = deadline - time.monotonic()
            if rem <= 0:
                return None
            with self._mux_cap_cond:
                self._mux_cap_cond.wait(timeout=min(0.25, rem))
        return None

    def execute_http_forward(
        self,
        remote_port: int,
        method: str,
        path: str,
        headers: List[Tuple[str, str]],
        body: bytes,
        remote_key_file: str,
        send_auth: bool,
        remote_timeout: float,
        on_meta: Callable[[Dict[str, Any]], None],
        on_chunk: Callable[[bytes], None],
        on_error: Callable[[str], None],
        is_health_probe: bool = False,
        is_models_probe: bool = False,
        get_cached_models: Optional[Callable[[], Optional[Tuple[bytes, str]]]] = None,
        on_heartbeat: Optional[Callable[[], None]] = None,
        force_live_probe: bool = False,
        is_disconnected: Optional[Callable[[], bool]] = None,
    ) -> Tuple[bool, Optional[str]]:
        if self._session_terminated:
            return False, (
                self._terminated_reason
                or f"Colab session {self.session_name!r} terminated remotely"
            )
        if self._closed:
            return False, "Colab kernel proxy is shutting down"
        if is_disconnected is not None and is_disconnected():
            return False, "Client disconnected"

        if not force_live_probe:
            if is_health_probe and self.is_recently_healthy(RECENT_HEALTH_FASTPATH_SECS):
                return self._emit_fast_health_ok(on_meta, on_chunk)
            if (
                is_models_probe
                and get_cached_models is not None
                and self.is_recently_healthy(RECENT_MODELS_FASTPATH_SECS)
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

        if self._use_subprocess_fallback:
            code = _build_remote_forwarder_code(
                remote_port=remote_port,
                method=method,
                path=path,
                headers=headers,
                body=body,
                remote_key_file=remote_key_file,
                send_auth=send_auth,
                remote_timeout=remote_timeout,
                send_heartbeat=not (is_health_probe or is_models_probe),
            )
            return self._execute_via_subprocess(
                code=code,
                on_meta=on_meta,
                on_chunk=on_chunk,
                on_error=on_error,
                is_health_probe=is_health_probe,
                is_models_probe=is_models_probe,
                get_cached_models=get_cached_models,
                on_heartbeat=on_heartbeat,
                force_live_probe=force_live_probe,
                is_disconnected=is_disconnected,
            )

        mux_wait_timeout = (
            min(PROBE_KERNEL_TIMEOUT_SECS, self.idle_timeout)
            if (is_health_probe or is_models_probe)
            else self.idle_timeout
        )
        mux_pair = None
        if not self._ws_upgrade_blocked:
            try:
                mux_pair = self._select_mux_slot(
                    is_disconnected=is_disconnected,
                    wait_timeout=mux_wait_timeout,
                )
            except Exception as exc:
                low_e = str(exc).lower()
                if (
                    _is_ws_proxy_upgrade_block(exc)
                    or "ai_personas_ws_proxy_blocked" in low_e
                    or ("handshake status 502" in low_e and "protocol error" in low_e)
                ):
                    self._ws_upgrade_blocked = True
                else:
                    return False, f"Colab mux initialization failed: {_format_exc_with_status(exc)}"

        if self._ws_upgrade_blocked and self._state is not None:
            is_inference_req = not is_health_probe and not is_models_probe
            exec_timeout = (
                min(PROBE_KERNEL_TIMEOUT_SECS * 2.0, self.exec_timeout)
                if not is_inference_req
                else self.exec_timeout
            )
            meta_sent_flag = [False]
            marked_healthy = [False]
            marked_in_flight = [False]

            def wrapped_https_meta(meta: Dict[str, Any]) -> None:
                if meta_sent_flag[0]:
                    return
                status = int(meta.get("status", 0) or 0)
                on_meta(meta)
                meta_sent_flag[0] = True
                if 200 <= status < 300:
                    self._mark_ever_succeeded(mode_label="pure-HTTPS Contents RPC v3 mode")
                    if is_inference_req and not marked_healthy[0]:
                        marked_healthy[0] = True
                        self._mark_stream_healthy(True)

            if is_inference_req:
                marked_in_flight[0] = True
                self._mark_stream_in_flight(True)
            try:
                drv_https = self._ensure_https_rpc_driver()
                return drv_https.execute_http(
                    remote_port=remote_port,
                    method=method,
                    path=path,
                    headers=headers,
                    body=body,
                    remote_key_file=remote_key_file,
                    send_auth=send_auth,
                    remote_timeout=remote_timeout,
                    exec_timeout=exec_timeout,
                    on_meta=wrapped_https_meta,
                    on_chunk=on_chunk,
                    on_error=on_error,
                    on_heartbeat=on_heartbeat,
                    is_disconnected=is_disconnected,
                )
            except Exception as exc:
                err_text = f"Colab pure-HTTPS forward failed: {_format_exc_with_status(exc)}"
                if _is_session_terminated_error(str(exc), exc):
                    self.mark_session_terminated(str(exc))
                on_error(err_text)
                return meta_sent_flag[0], err_text
            finally:
                if marked_healthy[0]:
                    self._mark_stream_healthy(False)
                if marked_in_flight[0]:
                    self._mark_stream_in_flight(False)
        if mux_pair is not None:
            slot, drv = mux_pair
            reserved_drv: Optional[_SlotMuxDriver] = drv
            is_inference_req = not is_health_probe and not is_models_probe
            exec_timeout = (
                min(PROBE_KERNEL_TIMEOUT_SECS, self.exec_timeout)
                if not is_inference_req
                else self.exec_timeout
            )
            meta_sent_flag = [False]
            marked_healthy = [False]
            marked_in_flight = [False]

            def wrapped_mux_meta(meta: Dict[str, Any]) -> None:
                if meta_sent_flag[0]:
                    return
                status = int(meta.get("status", 0) or 0)
                on_meta(meta)
                meta_sent_flag[0] = True
                if 200 <= status < 300:
                    self._mark_ever_succeeded(slot)
                    if is_inference_req and not marked_healthy[0]:
                        marked_healthy[0] = True
                        self._mark_stream_healthy(True)

            if is_inference_req:
                marked_in_flight[0] = True
                self._mark_stream_in_flight(True)

            try:
                for attempt in range(2):
                    if self._closed:
                        return meta_sent_flag[0], "Colab kernel proxy is shutting down"
                    if is_disconnected is not None and is_disconnected():
                        return meta_sent_flag[0], "Client disconnected"
                    if attempt > 0:
                        if reserved_drv is not None:
                            reserved_drv.release_capacity()
                            reserved_drv = None
                        # Prefer another already-healthy mux shard if one has free capacity.
                        alt = self._try_pick_least_loaded_mux()
                        if alt is not None:
                            slot, drv = alt
                            reserved_drv = drv
                        else:
                            try:
                                new_drv = self._bootstrap_mux_on_slot(
                                    slot, force_refresh=True
                                )
                            except Exception as exc:
                                if _is_session_terminated_error(str(exc), exc):
                                    with slot._lock:
                                        slot.is_mux_slot = False
                                    self.mark_session_terminated(str(exc))
                                    return meta_sent_flag[0], (
                                        self._terminated_reason or str(exc)
                                    )
                                return meta_sent_flag[0], f"Colab mux reconnect failed: {exc}"
                            if new_drv is None:
                                return (
                                    meta_sent_flag[0],
                                    "Colab mux reconnect failed: WebSocket client unavailable",
                                )
                            drv = new_drv
                            if drv.try_reserve_capacity():
                                reserved_drv = drv
                            else:
                                return (
                                    meta_sent_flag[0],
                                    "Colab mux reconnect capacity exhausted",
                                )
                    try:
                        ok, err = drv.execute_http(
                            remote_port=remote_port,
                            method=method,
                            path=path,
                            headers=headers,
                            body=body,
                            remote_key_file=remote_key_file,
                            send_auth=send_auth,
                            remote_timeout=remote_timeout,
                            exec_timeout=exec_timeout,
                            on_meta=wrapped_mux_meta,
                            on_chunk=on_chunk,
                            on_error=on_error,
                            on_heartbeat=on_heartbeat,
                            is_disconnected=is_disconnected,
                            _pre_reserved=(reserved_drv is drv),
                        )
                        if err == "Client disconnected":
                            return meta_sent_flag[0], err
                        if (
                            not ok
                            and not meta_sent_flag[0]
                            and attempt == 0
                            and not drv.is_healthy
                            and not (is_disconnected is not None and is_disconnected())
                        ):
                            continue
                        return meta_sent_flag[0] or ok, err
                    except Exception as exc:
                        if (
                            not meta_sent_flag[0]
                            and attempt == 0
                            and not self._closed
                            and not (is_disconnected is not None and is_disconnected())
                        ):
                            slot.close_connection(permanent=False)
                            continue
                        return meta_sent_flag[0], f"Colab mux execution failed: {_format_exc_with_status(exc)}"
            finally:
                if reserved_drv is not None:
                    reserved_drv.release_capacity()
                if marked_healthy[0]:
                    self._mark_stream_healthy(False)
                if marked_in_flight[0]:
                    self._mark_stream_in_flight(False)

        if self._session_terminated:
            return False, (
                self._terminated_reason
                or f"Colab session {self.session_name!r} terminated remotely"
            )
        if self._closed:
            return False, "Colab kernel proxy is shutting down"
        if is_disconnected is not None and is_disconnected():
            return False, "Client disconnected"
        if not self._has_any_healthy_mux_driver():
            return False, "No healthy Colab mux kernel driver available"
        return False, "Timed out waiting for an available Colab mux stream slot"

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
        is_disconnected: Optional[Callable[[], bool]] = None,
    ) -> Tuple[bool, Optional[str]]:
        """Execute a background snippet on a pooled mux kernel or fall back to
        `colab exec` subprocess streaming. Returns (meta_was_sent, error_message_if_any)."""
        if self._session_terminated:
            return False, (
                self._terminated_reason
                or f"Colab session {self.session_name!r} terminated remotely"
            )
        if self._closed:
            return False, "Colab kernel proxy is shutting down"
        if is_disconnected is not None and is_disconnected():
            return False, "Client disconnected"

        if self._ws_upgrade_blocked and self._state is not None:
            if is_background_task:
                try:
                    drv_https = self._ensure_https_rpc_driver()
                    threading.Thread(
                        target=drv_https.execute_code_streaming,
                        args=(code, 60.0, None),
                        daemon=True,
                    ).start()
                    return True, None
                except Exception as exc:
                    return False, f"HTTPS background task failed: {exc}"
            try:
                drv_https = self._ensure_https_rpc_driver()
                decoder = _StreamLineDecoder(
                    on_meta, on_chunk, on_error, on_heartbeat=on_heartbeat
                )
                rc = drv_https.execute_code_streaming(
                    code,
                    self.exec_timeout,
                    on_stdout_chunk=decoder.feed,
                )
                decoder.finish()
                if decoder.stream_error:
                    return decoder.meta_received, decoder.stream_error
                if rc != 0 and not decoder.meta_received:
                    return False, f"HTTPS remote exec exited with code {rc}"
                return decoder.meta_received, None
            except Exception as exc:
                return False, f"HTTPS remote exec failed: {exc}"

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
                is_disconnected=is_disconnected,
            )

        if is_background_task:
            with self._lock:
                mux_slots = list(self._all_slots)
            safe_bg_code = (
                "try:\n"
                f"    exec({code!r}, {{}})\n"
                "except Exception:\n"
                "    pass"
            )
            for mslot in mux_slots:
                mdrv = mslot.mux_driver
                if mdrv is not None and mdrv.is_healthy:
                    try:
                        mdrv._ws_execute_silent(safe_bg_code, background=True)
                        return True, None
                    except Exception as exc:
                        return False, f"Background mux dispatch failed: {exc}"
            return False, "Skipped background task: no healthy Colab mux kernel driver available"

        return False, "Non-multiplexed SDK execution is unavailable"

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
        is_disconnected: Optional[Callable[[], bool]] = None,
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
                        return False, "remote /v1/models busy/unverified"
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
                    self._mark_stream_healthy(True)

        if is_inference_req:
            marked_in_flight[0] = True
            self._mark_stream_in_flight(True)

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
                bufsize=0,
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
                if is_disconnected is not None and is_disconnected():
                    raise _ClientDisconnected("Client disconnected")
                if os.name != "nt" and is_disconnected is not None:
                    rlist, _, _ = select.select([proc.stdout], [], [], 0.25)
                    if not rlist:
                        if proc.poll() is not None:
                            # Drain any remaining bytes after process exit.
                            pass
                        else:
                            if on_heartbeat is not None:
                                on_heartbeat()
                            continue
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
            _log("Client disconnected mid-stream (subprocess mode); interrupting colab exec.")
            if proc is not None and proc.poll() is None:
                if os.name != "nt":
                    try:
                        proc.send_signal(signal.SIGINT)
                        proc.wait(timeout=1.0)
                    except Exception:
                        pass
                if proc.poll() is None:
                    try:
                        proc.terminate()
                    except Exception:
                        pass
            return meta_sent[0], "Client disconnected"
        except Exception as exc:
            return meta_sent[0], f"colab exec fallback failed: {exc}"
        finally:
            if marked_healthy[0]:
                self._mark_stream_healthy(False)
            if marked_in_flight[0]:
                self._mark_stream_in_flight(False)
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
            https_drv = self._https_rpc_driver
            self._https_rpc_driver = None
        self._notify_mux_capacity()

        if https_drv is not None:
            try:
                https_drv.close()
            except Exception:
                pass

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
    block_on_close = False
    request_queue_size = 128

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
        self.cached_models_monotonic: float = 0.0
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
            self.cached_models_monotonic = time.monotonic()

    def get_cached_models(
        self, max_age_secs: Optional[float] = RECENT_MODELS_FASTPATH_SECS
    ) -> Optional[Tuple[bytes, str]]:
        # Never fabricate a `/v1/models` list from `self.default_model`; only serve
        # a real cached response previously observed from the remote server while fresh.
        with self._models_cache_lock:
            if self.cached_models_body is None:
                return None
            if (
                max_age_secs is not None
                and (time.monotonic() - self.cached_models_monotonic) > max_age_secs
            ):
                return None
            return self.cached_models_body, self.cached_models_content_type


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

    def _is_inference_path(self) -> bool:
        path_only = self.path.split("?", 1)[0].rstrip("/")
        return path_only in (
            "/v1/chat/completions",
            "/chat/completions",
            "/v1/completions",
            "/completions",
            "/v1/responses",
            "/responses",
            "/v1/messages",
            "/messages",
        )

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

    def _send_cached_models(
        self, body: bytes, content_type: str, keep_alive: bool = False
    ) -> None:
        try:
            self.send_response(200, "OK")
            self.send_header("Content-Type", content_type or "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("X-Colab-Proxy-Cache", "hit")
            self.send_header("Connection", "keep-alive" if keep_alive else "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)
                self.wfile.flush()
            self.close_connection = not keep_alive
        except Exception:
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

        if self.server.pool.is_session_terminated():
            self._send_json_error(
                503,
                self.server.pool.terminated_reason()
                or f"Colab session {self.server.pool.session_name!r} terminated remotely",
                "colab_session_terminated",
            )
            return

        is_inference_path = self._is_inference_path()
        if is_inference_path:
            self.server.pool.record_inference_activity()

        conn_hdr = (self.headers.get("Connection") or "").lower()
        want_close = "close" in conn_hdr or (
            self.request_version < "HTTP/1.1" and "keep-alive" not in conn_hdr
        )
        if is_unauth_health and not force_live_probe and self.server.pool.is_recently_healthy(RECENT_HEALTH_FASTPATH_SECS):
            body_ok = b'{"status":"ok"}'
            try:
                self.send_response(200, "OK")
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body_ok)))
                self.send_header("Connection", "close" if want_close else "keep-alive")
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(body_ok)
                    self.wfile.flush()
                self.close_connection = want_close
            except Exception:
                self.close_connection = True
            return

        if is_models_get and not force_live_probe:
            actively_serving = self.server.pool.is_actively_serving()
            cached = self.server.get_cached_models(
                ACTIVE_MODELS_CACHE_MAX_AGE_SECS
                if actively_serving
                else RECENT_MODELS_FASTPATH_SECS
            )
            if cached is not None and (
                actively_serving
                or self.server.pool.is_recently_healthy(RECENT_MODELS_FASTPATH_SECS)
            ):
                self._send_cached_models(cached[0], cached[1], keep_alive=not want_close)
                return
            # When the cache is absent or older than the active-serving window, fall
            # through to forward `GET /v1/models` over the multiplexed kernel channel
            # so a real remote response can refresh the cache rather than locking out
            # health probes with 503 for the rest of a streaming burst.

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
        remote_req_timeout = (
            PROBE_REMOTE_TIMEOUT_SECS
            if is_lightweight_probe
            else self.server.pool.idle_timeout
        )

        write_lock = threading.Lock()
        response_started = [False]
        use_chunked = [False]
        is_sse = [False]
        client_broken = [False]
        fin_probe_sent = [False]
        bytes_written = [0]
        last_tail_bytes = [b""]
        last_write_monotonic = [time.monotonic()]
        models_resp_status = [0]
        models_resp_ctype = ["application/json"]
        models_was_cache_hit = [False]
        models_capture_chunks: List[bytes] = []
        models_capture_bytes = [0]
        models_capture_overflow = [False]

        def _is_sse_boundary_locked() -> bool:
            return (
                bytes_written[0] == 0
                or last_tail_bytes[0].endswith(b"\n\n")
                or last_tail_bytes[0].endswith(b"\r\n\r\n")
            )

        def _write_chunk_locked(data: bytes) -> None:
            self.wfile.write(f"{len(data):x}\r\n".encode("ascii") + data + b"\r\n")
            self.wfile.flush()
            last_write_monotonic[0] = time.monotonic()

        def _maybe_send_sse_keepalive(
            min_idle_secs: float = HEARTBEAT_INTERVAL_SECS,
            raise_on_broken: bool = False,
        ) -> None:
            with write_lock:
                if client_broken[0]:
                    if raise_on_broken:
                        raise _ClientDisconnected("Client disconnected")
                    return
                if (
                    not response_started[0]
                    or not use_chunked[0]
                    or not is_sse[0]
                ):
                    return
                if not _is_sse_boundary_locked():
                    return
                if (time.monotonic() - last_write_monotonic[0]) < min_idle_secs:
                    return
                try:
                    _write_chunk_locked(SSE_KEEPALIVE_BYTES)
                except Exception as exc:
                    client_broken[0] = True
                    if raise_on_broken:
                        raise _ClientDisconnected(
                            "Client disconnected while writing SSE keep-alive"
                        ) from exc

        def _is_client_disconnected() -> bool:
            if client_broken[0]:
                return True
            sock = getattr(self, "connection", None)
            if sock is None:
                with write_lock:
                    client_broken[0] = True
                return True
            try:
                if sock.fileno() < 0:
                    with write_lock:
                        client_broken[0] = True
                    return True
                so_err = sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
                if so_err != 0:
                    with write_lock:
                        client_broken[0] = True
                    return True
                rlist, _, xlist = select.select([sock], [], [sock], 0.0)
                if not rlist and not xlist:
                    return False
                if hasattr(socket, "MSG_DONTWAIT"):
                    peek = sock.recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT)
                else:
                    with write_lock:
                        prev_timeout = sock.gettimeout()
                        try:
                            sock.setblocking(False)
                            peek = sock.recv(1, socket.MSG_PEEK)
                        finally:
                            sock.settimeout(prev_timeout)
                if peek == b"":
                    # Peer sent TCP FIN.
                    # On an HTTP/1.1 keep-alive connection prior to headers, clients
                    # do not half-close while waiting for a response.
                    if not response_started[0]:
                        if not want_close:
                            with write_lock:
                                client_broken[0] = True
                            return True
                        return False
                    # Once SSE headers are sent, probe once with an SSE keep-alive
                    # comment (ONLY on a clean SSE event boundary): a closed peer
                    # triggers an immediate RST/EPIPE, while a half-closed reader
                    # accepts the comment cleanly.
                    if is_sse[0] and not fin_probe_sent[0]:
                        probed_now = False
                        try:
                            with write_lock:
                                if (
                                    response_started[0]
                                    and use_chunked[0]
                                    and is_sse[0]
                                    and not client_broken[0]
                                    and _is_sse_boundary_locked()
                                ):
                                    fin_probe_sent[0] = True
                                    probed_now = True
                                    _write_chunk_locked(SSE_KEEPALIVE_BYTES)
                        except Exception:
                            with write_lock:
                                client_broken[0] = True
                            return True
                        if probed_now:
                            try:
                                if sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR) != 0:
                                    with write_lock:
                                        client_broken[0] = True
                                    return True
                            except OSError:
                                with write_lock:
                                    client_broken[0] = True
                                return True
                return False
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                with write_lock:
                    client_broken[0] = True
                return True
            except OSError as exc:
                if exc.errno in (errno.EAGAIN, errno.EWOULDBLOCK, errno.EINTR):
                    return False
                with write_lock:
                    client_broken[0] = True
                return True
            except Exception:
                return client_broken[0]

        def on_meta(meta: Dict[str, Any]) -> None:
            with write_lock:
                if client_broken[0]:
                    raise _ClientDisconnected("Client disconnected before response headers")
                if response_started[0]:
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
                    self.send_header("Connection", "close" if want_close else "keep-alive")
                    self.end_headers()
                    self.wfile.flush()
                    response_started[0] = True
                    last_write_monotonic[0] = time.monotonic()
                    is_sse[0] = (
                        has_body
                        and 200 <= status < 300
                        and "text/event-stream" in detected_ctype.lower()
                    )
                except Exception as exc:
                    client_broken[0] = True
                    raise _ClientDisconnected(
                        "Client disconnected while writing response headers"
                    ) from exc

        def on_chunk(data: bytes) -> None:
            if not data:
                return
            with write_lock:
                if client_broken[0]:
                    raise _ClientDisconnected("Client disconnected during response stream")
                if not response_started[0] or not use_chunked[0]:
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
                    bytes_written[0] += len(data)
                    last_tail_bytes[0] = (last_tail_bytes[0] + data)[-4:]
                except Exception as exc:
                    client_broken[0] = True
                    raise _ClientDisconnected(
                        "Client disconnected while streaming response body"
                    ) from exc

        def on_heartbeat() -> None:
            _maybe_send_sse_keepalive(
                min_idle_secs=max(1.0, HEARTBEAT_INTERVAL_SECS - 1.0),
                raise_on_broken=True,
            )

        safe_path = self.path.split("?", 1)[0]

        def on_error(msg: str) -> None:
            _log(
                f"Remote stream error on {self.command} {safe_path}: "
                f"{_redact_secrets(msg)}"
            )

        try:
            meta_sent, err = self.server.pool.execute_http_forward(
                remote_port=self.server.remote_port,
                method=self.command,
                path=self.path,
                headers=forward_headers,
                body=body,
                remote_key_file=self.server.remote_key_file,
                send_auth=not is_health,
                remote_timeout=remote_req_timeout,
                on_meta=on_meta,
                on_chunk=on_chunk,
                on_error=on_error,
                is_health_probe=is_unauth_health,
                is_models_probe=is_models_get,
                get_cached_models=self.server.get_cached_models if is_models_get else None,
                on_heartbeat=on_heartbeat,
                force_live_probe=force_live_probe,
                is_disconnected=_is_client_disconnected,
            )
        finally:
            if is_inference_path:
                self.server.pool.record_inference_activity()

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

        if response_started[0] and err is not None and not client_broken[0]:
            _log(
                f"Mid-stream proxy error on {self.command} {safe_path}: "
                f"{_redact_secrets(err)}"
            )

        with write_lock:
            if response_started[0] and not client_broken[0] and err is None:
                if use_chunked[0]:
                    try:
                        self.wfile.write(b"0\r\n\r\n")
                        self.wfile.flush()
                        self.close_connection = want_close
                    except Exception:
                        self.close_connection = True
                else:
                    self.close_connection = want_close
            else:
                self.close_connection = True

        if not self.close_connection:
            try:
                self.connection.settimeout(self.timeout)
            except Exception:
                self.close_connection = True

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
        hf_repo = raw_repo.strip() if isinstance(raw_repo, str) else ""
        hf_file = raw_file.strip() if isinstance(raw_file, str) and raw_file.strip() else None
        model_id = raw_model.strip() if isinstance(raw_model, str) else ""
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

        if getattr(self.server.pool, "_closed", False) or self.server.pool.is_session_terminated():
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
            "import fcntl, hashlib, os, re, shutil, sys, urllib.parse, urllib.request\n"
            "BASE_DIR = '/tmp/ai-personas-colab'\n"
            "os.makedirs(BASE_DIR, mode=0o700, exist_ok=True)\n"
            "def _is_tmpfs_path(path):\n"
            "    try:\n"
            "        real = os.path.realpath(path)\n"
            "        best_mount = ''\n"
            "        best_fstype = ''\n"
            "        with open('/proc/mounts', 'r', encoding='utf-8', errors='replace') as fh:\n"
            "            for ln in fh:\n"
            "                parts = ln.split()\n"
            "                if len(parts) < 3:\n"
            "                    continue\n"
            "                mnt = parts[1].replace('\\\\040', ' ')\n"
            "                fstype = parts[2].lower()\n"
            "                if real == mnt or real.startswith(mnt.rstrip('/') + '/'):\n"
            "                    if len(mnt) >= len(best_mount):\n"
            "                        best_mount = mnt\n"
            "                        best_fstype = fstype\n"
            "        return best_fstype in ('tmpfs', 'ramfs')\n"
            "    except OSError:\n"
            "        return False\n"
            "def _resolve_storage_root():\n"
            "    content_dir = '/content'\n"
            "    if os.path.isdir(content_dir) and os.access(content_dir, os.W_OK):\n"
            "        try:\n"
            "            tmp_is_tmpfs = _is_tmpfs_path('/tmp')\n"
            "            tmp_free = shutil.disk_usage('/tmp').free\n"
            "            content_free = shutil.disk_usage(content_dir).free\n"
            "            if tmp_is_tmpfs or (content_free - tmp_free) > (4 * 1024 * 1024 * 1024):\n"
            "                cand = os.path.join(content_dir, '.ai-personas-colab')\n"
            "                os.makedirs(cand, mode=0o700, exist_ok=True)\n"
            "                try:\n"
            "                    os.chmod(cand, 0o700)\n"
            "                except OSError:\n"
            "                    pass\n"
            "                return cand\n"
            "        except OSError:\n"
            "            pass\n"
            "    return BASE_DIR\n"
            "STORAGE_ROOT = _resolve_storage_root()\n"
            "MODELS_DIR = os.path.join(STORAGE_ROOT, 'models')\n"
            "HF_HOME_DIR = os.path.join(STORAGE_ROOT, 'hf')\n"
            "HF_HUB_CACHE_DIR = os.path.join(HF_HOME_DIR, 'hub')\n"
            "for _d in (MODELS_DIR, HF_HOME_DIR, HF_HUB_CACHE_DIR):\n"
            "    os.makedirs(_d, mode=0o700, exist_ok=True)\n"
            "os.environ['HF_HOME'] = HF_HOME_DIR\n"
            "os.environ['HF_HUB_CACHE'] = HF_HUB_CACHE_DIR\n"
            "os.environ['HF_HUB_DISABLE_IMPLICIT_TOKEN'] = '1'\n"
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
            "    if not tok:\n"
            "        for _cand in (os.path.join(BASE_DIR, 'hf.token'), os.path.join(STORAGE_ROOT, 'hf.token'), os.path.expanduser('~/.cache/huggingface/token')):\n"
            "            try:\n"
            "                if os.path.isfile(_cand) and not os.path.islink(_cand):\n"
            "                    with open(_cand, 'r', encoding='utf-8') as _tf:\n"
            "                        _v = _tf.read(4096).strip()\n"
            "                        if _v:\n"
            "                            tok = _v\n"
            "                            break\n"
            "            except Exception:\n"
            "                pass\n"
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
            "                resolved = urllib.parse.urljoin(req.full_url, newurl)\n"
            "                parsed = urllib.parse.urlparse(resolved)\n"
            "                if (parsed.scheme or '').lower() != 'https':\n"
            "                    raise urllib.error.HTTPError(resolved, code, f'Refusing non-HTTPS redirect to {parsed.scheme!r}', headers, fp)\n"
            "                nr = super().redirect_request(req, fp, code, msg, headers, resolved)\n"
            "                if nr is not None:\n"
            "                    host = (parsed.hostname or '').lower().rstrip('.')\n"
            "                    if not (host == 'huggingface.co' or host.endswith('.huggingface.co') or host == 'hf.co' or host.endswith('.hf.co')):\n"
            "                        nr.remove_header('Authorization')\n"
            "                        nr.remove_header('authorization')\n"
            "                        if hasattr(nr, 'unredirected_hdrs'):\n"
            "                            nr.unredirected_hdrs.pop('Authorization', None)\n"
            "                            nr.unredirected_hdrs.pop('authorization', None)\n"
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
        # Never interpolate raw hf_token into IPython cell source / kernel history.
        # Remote background prefetch uses only credentials already present in the VM environment.
        remote_code = (
            "def _ap_run_prefetch():\n"
            "    import json, os, subprocess, sys\n"
            "    try:\n"
            "        _env = os.environ.copy()\n"
            f"        subprocess.Popen([sys.executable, '-c', {child_code!r}, {hf_repo!r}, {hf_file or ''!r}], env=_env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)\n"
            "    except Exception:\n"
            "        pass\n"
            "    if getattr(__import__('builtins'), '_AP_MUX', None) is None:\n"
            f"        print('\\n' + {META_PREFIX!r} + json.dumps({{'status': 202, 'headers': [['Content-Type', 'application/json']]}}), flush=True)\n"
            f"        print('\\n' + {END_MARKER!r}, flush=True)\n"
            "try:\n"
            "    _ap_run_prefetch()\n"
            "except Exception:\n"
            "    pass\n"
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
    parser.add_argument("--https-exec", action="store_true", default=False)
    parser.add_argument(
        "--ssh-watchdog",
        action="store_true",
        default=False,
        help="Run as a parent-exit and idle CU-leak watchdog for a managed OpenSSH tunnel.",
    )
    parser.add_argument(
        "--watch-pid",
        type=int,
        default=None,
        help="Managed tunnel PID to monitor and reap in --ssh-watchdog mode.",
    )
    parser.add_argument("--listen-host", default="127.0.0.1")
    parser.add_argument("--listen-port", type=int, default=0)
    parser.add_argument("--remote-port", type=int, default=8090)
    parser.add_argument("--session", required=True)
    parser.add_argument("--endpoint-id", default=None)
    parser.add_argument("--config", default=None)
    parser.add_argument("--auth", choices=["oauth2", "adc"], default="oauth2")
    parser.add_argument("--local-key-file", default="")
    parser.add_argument("--remote-key-file", default=DEFAULT_REMOTE_KEY_FILE)
    parser.add_argument("--max-kernels", type=int, default=2)
    parser.add_argument(
        "--max-streams-per-kernel",
        type=int,
        default=DEFAULT_MAX_STREAMS_PER_KERNEL,
        help="Maximum concurrent HTTP/SSE streams multiplexed over each Colab Jupyter kernel.",
    )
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
    parser.add_argument(
        "--auto-stop-default",
        action="store_true",
        default=False,
        help="Default auto_stop_on_exit value if parent exits before session.json is written.",
    )
    parser.add_argument(
        "--vm-idle-stop-secs",
        type=int,
        default=DEFAULT_VM_IDLE_STOP_SECS,
        help="Stop the remote Colab VM and exit cleanly after N seconds without inference activity (0 disables).",
    )
    return parser.parse_args(argv)


def _stop_remote_colab_session_cmd(
    colab_bin: Optional[str],
    auth_mode: str,
    config_path: Optional[str],
    session_name: str,
    local_key_file: str,
    trigger_label: str,
    endpoint_id: Optional[str] = None,
) -> bool:
    resolved_bin = colab_bin or _ColabKernelPool._resolve_colab_bin(None)
    if not resolved_bin:
        _log(f"{trigger_label} colab stop skipped: 'colab' binary unavailable.")
        return False

    def _run_stop(target: str) -> Tuple[int, str]:
        stop_cmd: List[str] = [resolved_bin]
        if config_path:
            stop_cmd.extend(["--config", config_path])
        stop_cmd.extend(["--auth", auth_mode, "stop", "-s", target])
        res = subprocess.run(
            stop_cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=30,
            check=False,
        )
        out_blob = (
            (res.stderr or b"").decode("utf-8", errors="replace")
            + "\n"
            + (res.stdout or b"").decode("utf-8", errors="replace")
        )
        return res.returncode, out_blob

    def _is_already_gone(blob: str) -> bool:
        low = blob.lower()
        return (
            "not found" in low
            or "already stopped" in low
            or "already terminated" in low
            or "no active session" in low
        )

    eff_ep = (endpoint_id or "").strip() or (_session_endpoint_id(local_key_file) or "")
    try:
        rc, out_blob = _run_stop(session_name)
        if rc == 0:
            return True
        # If local colab-sessions.json desynced, `colab stop -s <name>` may return
        # "not found" while the remote VM is still alive at eff_ep; try endpoint fallback.
        if eff_ep and eff_ep != session_name:
            ep_rc, ep_blob = _run_stop(eff_ep)
            if ep_rc == 0 or _is_already_gone(ep_blob):
                return True
            _log(
                f"{trigger_label} colab stop fallback for endpoint {eff_ep!r} exited {ep_rc}: "
                f"{_redact_secrets(ep_blob.strip())[:240]}"
            )
            return False
        if _is_already_gone(out_blob):
            return True
        _log(
            f"{trigger_label} colab stop exited with code {rc}: "
            f"{_redact_secrets(out_blob.strip())[:240]}"
        )
        return False
    except Exception as exc:
        _log(f"{trigger_label} colab stop failed: {_redact_secrets(str(exc))}")
        return False


def _has_active_loopback_tcp_clients(listen_port: int) -> bool:
    """Return True if any local TCP client currently has an ESTABLISHED connection
    to 127.0.0.1:<listen_port> (used by --ssh-watchdog to detect inference activity)."""
    if listen_port <= 0 or listen_port > 65535:
        return False
    port_hex = f"{listen_port:04X}"
    loopback_local = f"0100007F:{port_hex}"
    proc_net_tcp = "/proc/net/tcp"
    if os.path.isfile(proc_net_tcp):
        try:
            with open(proc_net_tcp, "r", encoding="utf-8", errors="replace") as fh:
                next(fh, None)
                for line in fh:
                    parts = line.split()
                    if len(parts) < 4:
                        continue
                    # State 01 == TCP_ESTABLISHED; local_addr == 127.0.0.1:<listen_port>
                    if parts[1].upper() == loopback_local and parts[3].upper() == "01":
                        return True
            return False
        except OSError:
            pass
    if sys.platform == "darwin" and shutil.which("lsof"):
        try:
            res = subprocess.run(
                ["lsof", "-nP", f"-iTCP:{listen_port}", "-sTCP:ESTABLISHED"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=3,
                check=False,
            )
            return res.returncode == 0 and len((res.stdout or b"").splitlines()) > 1
        except Exception:
            pass
    return False


def _terminate_watched_pid(pid: int) -> None:
    if pid <= 1 or pid == os.getpid():
        return
    if os.name == "nt":
        try:
            subprocess.run(
                ["taskkill", "/PID", str(pid), "/T", "/F"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
                check=False,
            )
        except Exception:
            pass
        return
    try:
        try:
            pgid = os.getpgid(pid)
        except OSError:
            pgid = None
        if pgid is not None and pgid == pid and pgid > 1:
            try:
                os.killpg(pgid, signal.SIGTERM)
            except OSError:
                pass
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            return
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and _is_pid_alive(pid):
            time.sleep(0.1)
        if _is_pid_alive(pid):
            if pgid is not None and pgid == pid and pgid > 1:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except OSError:
                    pass
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass
    except Exception:
        pass


def _run_ssh_watchdog(args: argparse.Namespace) -> int:
    """Watchdog sidecar for OpenSSH tunnels: prevents CU leaks on parent exit
    (including SIGKILL) and after vm_idle_stop_secs with no local TCP activity."""
    watch_pid = int(args.watch_pid or 0)
    if watch_pid <= 1:
        _log("SSH watchdog requires --watch-pid > 1.")
        return 2
    watched_ppid = int(args.parent_pid) if (args.parent_pid and args.parent_pid > 1) else None
    initial_ppid = os.getppid() if os.name != "nt" else None
    vm_idle_stop_secs = max(0, int(args.vm_idle_stop_secs))
    last_activity = time.monotonic()
    last_session_mtime = 0.0
    session_json_path = _session_json_path(args.local_key_file) if args.local_key_file else ""
    if session_json_path:
        try:
            last_session_mtime = os.path.getmtime(session_json_path)
        except OSError:
            pass

    stop_event = threading.Event()

    def _on_sig(_signum: int, _frame: Any) -> None:
        stop_event.set()

    signal.signal(signal.SIGTERM, _on_sig)
    signal.signal(signal.SIGINT, _on_sig)

    _log(
        f"SSH tunnel watchdog started for tunnel PID {watch_pid} "
        f"(session={args.session!r}, port={args.listen_port}, "
        f"parent_pid={watched_ppid}, vm_idle_stop_secs={vm_idle_stop_secs})."
    )

    last_tcp_poll = 0.0
    while not stop_event.wait(2.0):
        # If the OpenSSH tunnel already exited (e.g., stopped cleanly by parent),
        # exit quietly without double-stopping anything.
        if not _is_pid_alive(watch_pid):
            _log(f"Watched OpenSSH tunnel PID {watch_pid} exited; watchdog exiting.")
            return 0

        if session_json_path:
            try:
                cur_mtime = os.path.getmtime(session_json_path)
                if cur_mtime > last_session_mtime:
                    last_session_mtime = cur_mtime
                    last_activity = time.monotonic()
            except OSError:
                pass

        if watched_ppid is not None and args.stop_session_on_parent_exit:
            owner_pid, auto_stop = _session_owner_and_auto_stop(
                args.local_key_file,
                default_auto_stop=bool(args.auto_stop_default),
            )
            effective_pid = owner_pid if (owner_pid is not None and owner_pid > 1) else watched_ppid
            eff_initial = initial_ppid if effective_pid == watched_ppid else None
            if not _is_pid_alive(effective_pid, initial_ppid=eff_initial) and auto_stop:
                _log(
                    f"Owner PID {effective_pid} exited with auto_stop_on_exit=true; "
                    f"reaping OpenSSH tunnel PID {watch_pid} and stopping Colab session {args.session!r}."
                )
                _terminate_watched_pid(watch_pid)
                stopped_ok = _stop_remote_colab_session_cmd(
                    args.colab_bin,
                    args.auth,
                    args.config,
                    args.session,
                    args.local_key_file,
                    "SSH-parent-exit",
                    endpoint_id=args.endpoint_id,
                )
                _update_or_remove_session_json(
                    args.local_key_file,
                    args.session,
                    "stopped" if stopped_ok else "stop_failed",
                    remove=stopped_ok,
                )
                return 0

        now_m = time.monotonic()
        if vm_idle_stop_secs > 0:
            if (now_m - last_tcp_poll) >= 5.0:
                last_tcp_poll = now_m
                if _has_active_loopback_tcp_clients(args.listen_port):
                    last_activity = now_m
            idle_secs = max(0.0, now_m - last_activity)
            if idle_secs >= float(vm_idle_stop_secs):
                if _has_active_loopback_tcp_clients(args.listen_port):
                    last_activity = now_m
                    continue
                _log(
                    f"OpenSSH tunnel PID {watch_pid} idle for {int(idle_secs)}s "
                    f"(vm-idle-stop-secs={vm_idle_stop_secs}); reaping tunnel and "
                    f"stopping remote Colab session {args.session!r}."
                )
                _terminate_watched_pid(watch_pid)
                stopped_ok = _stop_remote_colab_session_cmd(
                    args.colab_bin,
                    args.auth,
                    args.config,
                    args.session,
                    args.local_key_file,
                    "SSH-idle-timeout",
                    endpoint_id=args.endpoint_id,
                )
                _update_or_remove_session_json(
                    args.local_key_file,
                    args.session,
                    "idle_stopped" if stopped_ok else "stop_failed",
                    remove=stopped_ok,
                )
                return 0
    return 0


def main(argv: Optional[List[str]] = None) -> int:
    _configure_redacting_logging()
    _install_safe_kernel_teardown()
    args = _parse_args(argv)

    if args.ssh_watchdog:
        return _run_ssh_watchdog(args)

    if args.https_exec:
        code_stdin = sys.stdin.read()
        if not _HAS_COLAB_SDK or _ColabStateCls is None:
            sys.stderr.write("Colab Python SDK unavailable for --https-exec\n")
            return 1
        st = _ColabStateCls()
        if args.config:
            st.config_path = args.config
        if _AuthProviderCls is not None:
            try:
                st.auth_provider = _AuthProviderCls(args.auth)
            except Exception:
                pass
        raw_pub = os.environ.get("COLAB_CLI_PUBLIC_API")
        if raw_pub is not None:
            low_pub = raw_pub.strip().lower()
            if low_pub in ("1", "true", "yes", "on"):
                st.use_public_api = True
            elif low_pub in ("0", "false", "no", "off"):
                st.use_public_api = False

        sess_lock = threading.Lock()
        cached_sess: List[Any] = [None]

        def _creds(force: bool = False) -> Tuple[str, str]:
            with sess_lock:
                if cached_sess[0] is None or force:
                    try:
                        s = st.get_session(args.session, ignore_missing_session=True)
                    except TypeError:
                        s = st.get_session(args.session)
                    if s is None:
                        raise RuntimeError(f"Colab session {args.session!r} not found")
                    if force:
                        by_ep = {a.endpoint: a for a in st.client.list_assignments()}
                        if s.endpoint in by_ep:
                            info = by_ep[s.endpoint].runtime_proxy_info
                            s.url = info.url
                            s.token = info.token
                            s.token_expires_at = info.expires_at()
                            st.store.add(s)
                    cached_sess[0] = s
                return str(cached_sess[0].url), str(cached_sess[0].token)

        drv = _HttpsContentsRpcDriver(_creds)

        def _emit_stdout(chunk_str: str) -> None:
            sys.stdout.write(chunk_str)
            sys.stdout.flush()

        try:
            return drv.execute_code_streaming(
                code_stdin,
                float(args.exec_timeout or DEFAULT_EXEC_TIMEOUT_SECS),
                on_stdout_chunk=_emit_stdout,
            )
        except Exception as exc:
            sys.stderr.write(f"[ap-https-exec] {_redact_secrets(str(exc))}\n")
            return 1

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

    shutdown_once = threading.Event()
    watchdog_stop = threading.Event()
    watchdog_triggered = threading.Event()
    idle_watchdog_triggered = threading.Event()
    watchdog_thread: Optional[threading.Thread] = None
    idle_watchdog_thread: Optional[threading.Thread] = None
    httpd_holder: List[Optional[_ProxyHTTPServer]] = [None]
    pool_holder: List[Optional[_ColabKernelPool]] = [None]

    def _on_remote_session_terminated(_reason: str) -> None:
        # Allow any in-flight HTTP 503 colab_session_terminated response a brief
        # window to flush cleanly to local callers before shutting down.
        time.sleep(0.25)
        if shutdown_once.is_set():
            return
        shutdown_once.set()
        _update_or_remove_session_json(
            args.local_key_file,
            args.session,
            "terminated",
            remove=True,
        )
        srv = httpd_holder[0]
        if srv is not None:
            try:
                srv.shutdown()
            except Exception:
                pass
        p = pool_holder[0]
        if p is not None:
            try:
                p.close()
            except Exception:
                pass

    pool = _ColabKernelPool(
        session_name=args.session,
        config_path=args.config,
        auth_mode=args.auth,
        max_kernels=args.max_kernels,
        idle_timeout=args.idle_timeout,
        colab_bin=args.colab_bin,
        fresh_kernel=args.fresh_kernel,
        exec_timeout=args.exec_timeout,
        max_streams_per_kernel=args.max_streams_per_kernel,
        on_session_terminated=_on_remote_session_terminated,
    )
    pool_holder[0] = pool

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
        httpd_holder[0] = httpd
    except (OSError, ValueError) as exc:
        _log(f"Failed binding http://{listen_host}:{args.listen_port}: {exc}")
        pool.close()
        return 1

    def _stop_remote_colab_session(trigger_label: str) -> bool:
        colab_bin = pool.colab_bin or _ColabKernelPool._resolve_colab_bin(args.colab_bin)
        return _stop_remote_colab_session_cmd(
            colab_bin,
            args.auth,
            args.config,
            args.session,
            args.local_key_file,
            trigger_label,
            endpoint_id=args.endpoint_id,
        )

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
                if shutdown_once.is_set():
                    return
                if args.stop_session_on_parent_exit:
                    owner_pid, auto_stop = _session_owner_and_auto_stop(
                        args.local_key_file,
                        default_auto_stop=bool(args.auto_stop_default),
                    )
                    effective_pid = owner_pid if (owner_pid is not None and owner_pid > 1) else watched_ppid
                    eff_initial = initial_ppid if effective_pid == watched_ppid else None
                    if _is_pid_alive(effective_pid, initial_ppid=eff_initial):
                        continue
                    if not auto_stop:
                        # Detached CLI or keep-alive session (auto_stop_on_exit: false):
                        # keep serving until idle-stop watchdog triggers or a new live owner
                        # adopts the session and enables auto_stop_on_exit.
                        continue
                    if shutdown_once.is_set():
                        return
                    shutdown_once.set()
                    watchdog_triggered.set()
                    _log(
                        f"Owner PID {effective_pid} exited with auto_stop_on_exit=true; "
                        f"shutting down proxy and stopping remote Colab session {args.session!r}."
                    )
                    try:
                        httpd.shutdown()
                    except Exception:
                        pass
                    try:
                        pool.close()
                    except Exception:
                        pass
                    stopped_ok = _stop_remote_colab_session("Parent-exit")
                    _update_or_remove_session_json(
                        args.local_key_file,
                        args.session,
                        "stopped" if stopped_ok else "stop_failed",
                        remove=stopped_ok,
                    )
                    return
                else:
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
                    return

        watchdog_thread = threading.Thread(
            target=_parent_watchdog,
            name="colab-parent-watchdog",
            daemon=True,
        )
        watchdog_thread.start()

    vm_idle_stop_secs = max(0, int(args.vm_idle_stop_secs))

    def _idle_watchdog() -> None:
        secondary_closed_for_act = 0.0
        while not watchdog_stop.wait(5.0):
            if shutdown_once.is_set():
                return
            if pool.has_active_inference_streams():
                continue
            last_act = pool.last_inference_activity_monotonic
            idle_secs = max(0.0, time.monotonic() - last_act)
            if (
                idle_secs >= SECONDARY_IDLE_CLOSE_SECS
                and secondary_closed_for_act < last_act
            ):
                closed_n = pool.close_secondary_idle_slots()
                secondary_closed_for_act = last_act
                if closed_n > 0:
                    _log(
                        f"Idle for {int(idle_secs)}s with 0 active streams; "
                        f"closed {closed_n} secondary pre-warmed kernel WebSocket(s)."
                    )
            if vm_idle_stop_secs > 0 and idle_secs >= float(vm_idle_stop_secs):
                if pool.has_active_inference_streams() or shutdown_once.is_set():
                    continue
                shutdown_once.set()
                idle_watchdog_triggered.set()
                _log(
                    f"No inference activity for {int(idle_secs)}s "
                    f"(vm-idle-stop-secs={vm_idle_stop_secs}); closing WebSockets, "
                    f"stopping remote Colab session {args.session!r}, and exiting cleanly."
                )
                try:
                    httpd.shutdown()
                except Exception:
                    pass
                try:
                    pool.close()
                except Exception:
                    pass
                stopped_ok = _stop_remote_colab_session("Idle-timeout")
                _update_or_remove_session_json(
                    args.local_key_file,
                    args.session,
                    "idle_stopped" if stopped_ok else "stop_failed",
                    remove=stopped_ok,
                )
                return

    idle_watchdog_thread = threading.Thread(
        target=_idle_watchdog,
        name="colab-idle-watchdog",
        daemon=True,
    )
    idle_watchdog_thread.start()

    _log(
        f"Listening on http://{listen_host}:{args.listen_port} -> "
        f"session {args.session!r} remote 127.0.0.1:{args.remote_port} "
        f"(max_kernels={pool.max_kernels}, mode={'sdk' if not pool._use_subprocess_fallback else 'subprocess'}"
        f"{', fresh_kernel=true' if pool.fresh_kernel else ''}"
        f", vm_idle_stop_secs={vm_idle_stop_secs})"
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
            watchdog_thread.join(timeout=35.0)
        if (
            idle_watchdog_thread is not None
            and idle_watchdog_triggered.is_set()
            and idle_watchdog_thread.is_alive()
        ):
            idle_watchdog_thread.join(timeout=35.0)
        _log("Shutdown complete.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
