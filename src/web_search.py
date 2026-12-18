"""General-purpose web search worker for AI Personas (stdin JSON -> stdout JSON)."""

from datetime import datetime, timedelta, timezone
import html as html_mod
from html.parser import HTMLParser
import ipaddress
import json
import os
import re
import socket
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

# Prevent cwd or the temp script directory from shadowing installed search packages.
_SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path = [p for p in sys.path if p not in ("", _SCRIPT_DIR)]


USER_AGENT = (
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36"
)

BOT_MARKERS = (
    "verify you are human",
    "unusual traffic",
    "captcha",
    "cf-turnstile",
    "attention required! | cloudflare",
    "are you a robot",
)

BOT_ERROR_MARKERS = (
    "ratelimit",
    "rate limit",
    "too many requests",
    "bot challenge",
    "bot-challenge",
    "anti-bot",
    "human verification",
    "cloudflare",
)

TOTAL_TIME_BUDGET_SECS = 32.0
DDGS_TIME_BUDGET_SECS = 22.0
PREFERRED_DDGS_BACKENDS = ["auto", "startpage", "yahoo", "duckduckgo", "brave", "mojeek"]
EXA_HIGHLIGHT_CHARS = 500
MAX_URL_CHARS = 2048
MAX_RESPONSE_BYTES = 4 * 1024 * 1024
MAX_RAW_RESPONSE_BYTES = 2 * 1024 * 1024
MAX_ERROR_RAW_BYTES = 64 * 1024
MAX_ERROR_RESPONSE_BYTES = 256 * 1024
SOCKET_READ_CHUNK_BYTES = 16 * 1024
MAX_STDIN_BYTES = 1024 * 1024
MAX_HTTP_REDIRECTS = 5
_JUNK_STUB_HOSTS = frozenset({"grokipedia.com"})
_ENCYCLOPEDIA_HOSTS = frozenset({"wikipedia.org", "grokipedia.com"})
_TITLE_TRAILING_SEP = frozenset("-|—–:/·•")
_TIMELIMIT_ALIASES = {
    "d": "d",
    "day": "d",
    "w": "w",
    "week": "w",
    "m": "m",
    "month": "m",
    "y": "y",
    "year": "y",
}

# Precompiled module-level regular expressions.
_HTTP_429_RE = re.compile(r"\b429\b")
_HTTP_403_RE = re.compile(
    r"\b(?:http(?:\s+error)?|status(?:\s+code)?)\s*[:=]?\s*403\b|\b403\s+forbidden\b"
)
_WHITESPACE_RE = re.compile(r"\s+")
_URL_USERINFO_RE = re.compile(r"([a-zA-Z][a-zA-Z0-9+.-]*://)([^\s/@'\"<>]+@)")
_AUTH_HEADER_RE = re.compile(
    r"(?i)\b(Bearer|Basic|Bot|Token)\s+[A-Za-z0-9._~+/=-]{8,}"
)
_SECRET_TOKEN_RE = re.compile(
    r"\b(?:sk-(?:proj-|ant-|or-v1-)?[A-Za-z0-9_-]{16,}|AIza[0-9A-Za-z_-]{30,}|"
    r"gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|"
    r"xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16})\b"
)
_SECRET_QUERY_RE = re.compile(
    r"(?i)([?&](?:api_?key|access_?token|auth_?token|token|secret|password|passwd|auth|key|signature|sig)=)([^&\s'\"<>]+)"
)
_SECRET_ENV_KEY_RE = re.compile(
    r"(?i)(?:KEY|TOKEN|SECRET|PASSWORD|PASSWD|CREDENTIAL|AUTH|PRIVATE|COOKIE|SESSION)"
)


def _redact_error_text(value, extra_secrets=()):
    text = str(value or "")
    if not text:
        return ""
    text = _URL_USERINFO_RE.sub(r"\1[REDACTED]@", text)
    text = _AUTH_HEADER_RE.sub(r"\1 [REDACTED]", text)
    text = _SECRET_TOKEN_RE.sub("[REDACTED]", text)
    text = _SECRET_QUERY_RE.sub(r"\1[REDACTED]", text)
    secrets = []
    for s in extra_secrets or ():
        s_str = str(s or "").strip()
        if len(s_str) >= 6:
            secrets.append(s_str)
    for k, v in os.environ.items():
        if v and len(v) >= 6 and _SECRET_ENV_KEY_RE.search(k):
            secrets.append(v)
    for secret in sorted(set(secrets), key=len, reverse=True):
        if secret in text:
            text = text.replace(secret, "[REDACTED]")
    return text


def is_bot_challenge_error(msg):
    low = str(msg or "").lower()
    if any(m in low for m in BOT_MARKERS):
        return True
    if any(m in low for m in BOT_ERROR_MARKERS):
        return True
    if _HTTP_429_RE.search(low):
        return True
    if _HTTP_403_RE.search(low):
        return True
    return False


def cap_url_checked(url, limit=MAX_URL_CHARS):
    """Strip userinfo and return (http(s) url or None, dropped_overlong_bool); never slice paths or query params."""
    url = str(url or "").strip()
    if not url:
        return None, False
    try:
        parsed = urllib.parse.urlsplit(url)
    except Exception:
        return None, False
    scheme = (parsed.scheme or "").lower()
    if scheme not in ("http", "https") or not parsed.netloc:
        return None, False
    host = (parsed.hostname or "").strip()
    if not host:
        return None, False
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    try:
        port = parsed.port
    except ValueError:
        return None, False
    if port is not None and not (
        (scheme == "http" and port == 80) or (scheme == "https" and port == 443)
    ):
        netloc = f"{host}:{port}"
    else:
        netloc = host
    cleaned = urllib.parse.urlunsplit(
        (scheme, netloc, parsed.path, parsed.query, parsed.fragment)
    )
    if len(cleaned) <= limit:
        return cleaned, False
    if parsed.fragment:
        no_frag = urllib.parse.urlunsplit(
            (scheme, netloc, parsed.path, parsed.query, "")
        )
        if len(no_frag) <= limit:
            return no_frag, False
    return None, True


def cap_url(url, limit=MAX_URL_CHARS):
    """Strip userinfo and return http(s) url if <= limit (optionally stripping only #fragment); never slice paths or query params."""
    cleaned, _dropped = cap_url_checked(url, limit=limit)
    return cleaned


def _normalize_uncapped_result(item, stats=None):
    title = _WHITESPACE_RE.sub(" ", str(item.get("title") or "")).strip()
    url = str(item.get("href") or item.get("url") or item.get("link") or "").strip()
    snippet = _WHITESPACE_RE.sub(
        " ",
        str(item.get("body") or item.get("snippet") or item.get("description") or ""),
    ).strip()
    if not url or not (url.startswith("http://") or url.startswith("https://")):
        return None
    url, dropped_overlong = cap_url_checked(url, MAX_URL_CHARS)
    if dropped_overlong and stats is not None:
        stats["dropped_overlong_urls"] = int(stats.get("dropped_overlong_urls", 0)) + 1
    if not url or not (url.startswith("http://") or url.startswith("https://")):
        return None
    return {
        "title": title,
        "url": url,
        "snippet": snippet,
    }


def clean_concatenated_results(entries):
    """Strip leaked neighbor titles/snippets caused by nested search-engine HTML containers (e.g. Yahoo)."""
    if len(entries) < 2:
        return entries
    titles = [it["title"] for it in entries]
    snippets = [it["snippet"] for it in entries]
    cleaned = []
    for idx, it in enumerate(entries):
        title = it["title"]
        snippet = it["snippet"]

        # Yahoo/ddgs joins nested <h3> text nodes with "" (no space), gluing neighbor titles
        # directly onto the previous title (e.g. "...Built InBrowse AI Jobs...").
        cut_t = None
        for j, other in enumerate(titles):
            if j == idx or len(other) < 14:
                continue
            probe = other.rstrip(" .…")
            if len(probe) < 14:
                continue
            candidates = [probe]
            if len(probe) > 36:
                candidates.append(probe[:36])
            for cand in candidates:
                pos = title.find(cand, 10)
                if pos != -1:
                    if title[pos - 1].isspace():
                        continue
                    prefix = title[:pos].rstrip()
                    if prefix and len(prefix) >= 10 and prefix[-1] not in _TITLE_TRAILING_SEP:
                        if cut_t is None or pos < cut_t:
                            cut_t = pos
                        break
        if cut_t is not None:
            title = title[:cut_t].strip()

        cut_s = None
        if len(snippet) >= 120:
            for j, other_s in enumerate(snippets):
                if j == idx or len(other_s) < 40:
                    continue
                probe_s = other_s[:48].strip()
                if len(probe_s) < 36:
                    continue
                pos = snippet.find(probe_s, 30)
                if pos != -1:
                    if cut_s is None or pos < cut_s:
                        cut_s = pos
        if cut_s is not None:
            snippet = snippet[:cut_s].strip()

        cleaned.append({"title": title, "url": it["url"], "snippet": snippet})
    return cleaned


def finalize_results(raw_items, max_results, stats=None):
    deduped = []
    seen = set()
    for item in raw_items:
        if not isinstance(item, dict):
            continue
        norm = _normalize_uncapped_result(item, stats=stats)
        if norm and norm["url"] not in seen:
            seen.add(norm["url"])
            deduped.append(norm)
            if len(deduped) >= max_results:
                break
    cleaned = clean_concatenated_results(deduped)
    return [
        {
            "title": it["title"],
            "url": it["url"],
            "snippet": it["snippet"],
        }
        for it in cleaned
    ]


def _url_host(url):
    try:
        return (urllib.parse.urlsplit(str(url or "")).hostname or "").lower().rstrip(".")
    except Exception:
        return ""


def _is_junk_stub_result(item):
    host = _url_host(item.get("url"))
    if any(host == dom or host.endswith("." + dom) for dom in _JUNK_STUB_HOSTS):
        return True
    title = (item.get("title") or "").strip()
    snippet = (item.get("snippet") or "").strip()
    if not title and len(snippet) < 20:
        return True
    return False


def _is_encyclopedia_only(results):
    if not results:
        return False
    for r in results:
        host = _url_host(r.get("url"))
        if not any(host == dom or host.endswith("." + dom) for dom in _ENCYCLOPEDIA_HOSTS):
            return False
    return True


def _rank_and_merge_results(result_lists, max_results, stats=None):
    """Deduplicate and merge result lists, ordering substantive web hits ahead of junk stubs."""
    primary = []
    stubs = []
    seen = set()
    for items in result_lists:
        for item in items or []:
            if not isinstance(item, dict):
                continue
            norm = _normalize_uncapped_result(item, stats=stats)
            if not norm or norm["url"] in seen:
                continue
            seen.add(norm["url"])
            if _is_junk_stub_result(norm):
                stubs.append(norm)
            else:
                primary.append(norm)
    ordered = (primary + stubs)[:max_results]
    cleaned = clean_concatenated_results(ordered)
    return [
        {
            "title": it["title"],
            "url": it["url"],
            "snippet": it["snippet"],
        }
        for it in cleaned
    ]


def _has_strong_results(results, max_results):
    if not results:
        return False
    non_junk = [r for r in results if not _is_junk_stub_result(r)]
    if not non_junk or _is_encyclopedia_only(non_junk):
        return False
    target = min(3, max(1, int(max_results)))
    return len(non_junk) >= target


def normalize_timelimit(timelimit):
    if not timelimit:
        return None
    return _TIMELIMIT_ALIASES.get(str(timelimit).strip().lower())


def resolve_ddgs_backends(pkg_name):
    if pkg_name != "ddgs":
        return ["auto"]
    available = None
    try:
        from ddgs.engines import ENGINES
        text_engines = ENGINES.get("text") if isinstance(ENGINES, dict) else None
        if isinstance(text_engines, dict) and text_engines:
            available = set(text_engines.keys())
    except Exception:
        available = None
    if available:
        filtered = [b for b in PREFERRED_DDGS_BACKENDS if b == "auto" or b in available]
        if filtered:
            return filtered
    return list(PREFERRED_DDGS_BACKENDS)


_REGION_ALIASES = {
    "global": "wt-wt",
    "world": "wt-wt",
    "worldwide": "wt-wt",
    "any": "wt-wt",
    "all": "wt-wt",
    "europe": "wt-wt",
    "eu": "wt-wt",
    "remote": "wt-wt",
    "us": "us-en",
    "usa": "us-en",
    "united states": "us-en",
    "en-us": "us-en",
    "uk": "uk-en",
    "gb": "uk-en",
    "united kingdom": "uk-en",
    "en-gb": "uk-en",
    "en-uk": "uk-en",
    "ca": "ca-en",
    "canada": "ca-en",
    "en-ca": "ca-en",
    "au": "au-en",
    "australia": "au-en",
    "en-au": "au-en",
    "nz": "nz-en",
    "en-nz": "nz-en",
    "in": "in-en",
    "india": "in-en",
    "en-in": "in-en",
    "ie": "ie-en",
    "en-ie": "ie-en",
    "sg": "sg-en",
    "en-sg": "sg-en",
    "de": "de-de",
    "germany": "de-de",
    "fr": "fr-fr",
    "france": "fr-fr",
    "es": "es-es",
    "it": "it-it",
    "nl": "nl-nl",
    "jp": "jp-jp",
    "kr": "kr-kr",
    "cn": "cn-zh",
    "br": "br-pt",
}
_VALID_REGION_RE = re.compile(r"^[a-z]{2,3}-[a-z]{2,3}$")


def normalize_ddgs_region(region):
    """Ensure region is a valid xx-yy code so ddgs backends never crash unpacking region.split('-')."""
    if not region:
        return None
    cleaned = str(region).strip().lower().replace("_", "-")
    if not cleaned:
        return None
    if cleaned in _REGION_ALIASES:
        return _REGION_ALIASES[cleaned]
    if _VALID_REGION_RE.match(cleaned):
        return cleaned
    return "wt-wt"


def _has_requested_filter(val):
    return bool(val is not None and str(val).strip())


def _is_recognized_region(region):
    if not _has_requested_filter(region):
        return True
    cleaned = str(region).strip().lower().replace("_", "-")
    return cleaned in _REGION_ALIASES or bool(_VALID_REGION_RE.match(cleaned))


def search_ddgs(query, max_results, region, timelimit, deadline=None):
    ddgs_cls = None
    pkg_name = "ddgs"
    try:
        from ddgs import DDGS
        ddgs_cls = DDGS
    except ImportError:
        try:
            from duckduckgo_search import DDGS
            ddgs_cls = DDGS
            pkg_name = "duckduckgo_search"
        except ImportError:
            return None

    if deadline is None:
        deadline = time.monotonic() + DDGS_TIME_BUDGET_SECS

    norm_region = normalize_ddgs_region(region)
    norm_timelimit = normalize_timelimit(timelimit)
    region_requested = _has_requested_filter(region)
    timelimit_requested = _has_requested_filter(timelimit)
    region_unrecognized = region_requested and not _is_recognized_region(region)
    backends = resolve_ddgs_backends(pkg_name)
    backend_errors = []
    bot_challenge_detected = False
    collected_batches = []
    contributing_engines = []
    contributing_ignored = []
    clean_zero_engine = None
    clean_zero_ignored = []
    seen_urls = set()
    stats = {"dropped_overlong_urls": 0}
    for backend in backends:
        remaining = deadline - time.monotonic()
        if remaining <= 1.0:
            backend_errors.append("time budget exhausted")
            break
        per_backend_timeout = max(2, min(8, int(remaining)))
        kwargs = {"max_results": max_results}
        backend_ignored = []
        # Only duckduckgo accepts "wt-wt"; Startpage/Mojeek/Wikipedia fail on "wt_WT"/"wt.wikipedia.org".
        if norm_region and (norm_region != "wt-wt" or backend == "duckduckgo"):
            kwargs["region"] = norm_region
            if region_unrecognized:
                backend_ignored.append("region")
        elif region_requested:
            backend_ignored.append("region")
        if norm_timelimit:
            kwargs["timelimit"] = norm_timelimit
        elif timelimit_requested:
            backend_ignored.append("timelimit")
        if pkg_name == "ddgs":
            kwargs["backend"] = backend
        try:
            try:
                client_cm = ddgs_cls(timeout=per_backend_timeout)
            except TypeError:
                client_cm = ddgs_cls()
            with client_cm as client:
                raw = list(client.text(query, **kwargs) or [])
        except TypeError:
            backend_ignored = []
            if region_requested:
                backend_ignored.append("region")
            if timelimit_requested:
                backend_ignored.append("timelimit")
            try:
                with ddgs_cls() as client:
                    raw = list(client.text(query, max_results=max_results) or [])
            except Exception as exc:
                backend_errors.append(f"{backend}: {_redact_error_text(exc)}")
                if is_bot_challenge_error(exc):
                    bot_challenge_detected = True
                continue
        except Exception as exc:
            backend_errors.append(f"{backend}: {_redact_error_text(exc)}")
            if is_bot_challenge_error(exc):
                bot_challenge_detected = True
            continue

        results = finalize_results(raw, max_results, stats=stats)
        if results:
            added_new = False
            for r in results:
                if r["url"] not in seen_urls:
                    seen_urls.add(r["url"])
                    added_new = True
            if added_new:
                contributing_engines.append(f"{pkg_name}:{backend}")
                contributing_ignored.append(set(backend_ignored))
                collected_batches.append(results)
            merged = _rank_and_merge_results(collected_batches, max_results)
            if _has_strong_results(merged, max_results):
                ignored = sorted(set().union(*contributing_ignored)) if contributing_ignored else []
                return {
                    "success": True,
                    "engine": "+".join(contributing_engines) or f"{pkg_name}:{backend}",
                    "results": merged,
                    "bot_challenge_detected": False,
                    "dropped_overlong_urls": stats["dropped_overlong_urls"],
                    "ignored_filters": ignored,
                }
        elif clean_zero_engine is None:
            clean_zero_engine = f"{pkg_name}:{backend}"
            clean_zero_ignored = sorted(set(backend_ignored))
    if collected_batches:
        merged = _rank_and_merge_results(collected_batches, max_results)
        if merged:
            ignored = sorted(set().union(*contributing_ignored)) if contributing_ignored else []
            return {
                "success": True,
                "engine": "+".join(contributing_engines) or pkg_name,
                "results": merged,
                "bot_challenge_detected": bot_challenge_detected,
                "dropped_overlong_urls": stats["dropped_overlong_urls"],
                "ignored_filters": ignored,
            }
    if clean_zero_engine and not bot_challenge_detected:
        return {
            "success": True,
            "engine": clean_zero_engine,
            "results": [],
            "bot_challenge_detected": False,
            "dropped_overlong_urls": stats["dropped_overlong_urls"],
            "ignored_filters": clean_zero_ignored,
            "error": None,
        }
    return {
        "success": False,
        "engine": pkg_name,
        "results": [],
        "bot_challenge_detected": bot_challenge_detected,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": [],
        "error": "; ".join(backend_errors[:4]) or "No search results returned",
    }


def decode_ddg_href(href):
    href = html_mod.unescape(href)
    if href.startswith("//"):
        href = "https:" + href
    parsed = urllib.parse.urlsplit(href)
    if "duckduckgo.com" in parsed.netloc and parsed.path.startswith("/l/"):
        qs = urllib.parse.parse_qs(parsed.query)
        if "uddg" in qs and qs["uddg"]:
            return qs["uddg"][0]
    return href


class DdgLiteParser(HTMLParser):
    """Parse DuckDuckGo Lite HTML regardless of attribute order and align snippets cleanly."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.entries = []
        self._in_link = False
        self._link_href = None
        self._title_parts = []
        self._in_snippet = False
        self._snippet_tag = None
        self._snippet_depth = 0
        self._snippet_parts = []

    def _finish_link(self):
        if self._in_link and self._link_href:
            title = _WHITESPACE_RE.sub(" ", "".join(self._title_parts)).strip()
            self.entries.append({
                "href": self._link_href,
                "title": title,
                "snippet": "",
            })
        self._in_link = False
        self._link_href = None
        self._title_parts = []

    def handle_starttag(self, tag, attrs):
        t = tag.lower()
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        classes = attr_map.get("class", "").split()

        if t == "a" and "result-link" in classes:
            if self._in_link:
                self._finish_link()
            href = attr_map.get("href", "").strip()
            if href:
                self._in_link = True
                self._link_href = href
                self._title_parts = []
            return

        if self._in_link:
            if t in ("br", "p", "div"):
                self._title_parts.append(" ")
            return

        if self._in_snippet:
            if t == self._snippet_tag:
                self._snippet_depth += 1
            elif t in ("br", "p", "div"):
                self._snippet_parts.append(" ")
            return

        if "result-snippet" in classes:
            self._in_snippet = True
            self._snippet_tag = t
            self._snippet_depth = 1
            self._snippet_parts = []

    def handle_endtag(self, tag):
        t = tag.lower()
        if self._in_link and t == "a":
            self._finish_link()
            return

        if self._in_snippet and t == self._snippet_tag:
            self._snippet_depth -= 1
            if self._snippet_depth <= 0:
                snippet = _WHITESPACE_RE.sub(" ", "".join(self._snippet_parts)).strip()
                if self.entries and not self.entries[-1]["snippet"]:
                    self.entries[-1]["snippet"] = snippet
                self._in_snippet = False
                self._snippet_tag = None
                self._snippet_depth = 0
                self._snippet_parts = []

    def handle_data(self, data):
        if self._in_link:
            self._title_parts.append(data)
        elif self._in_snippet:
            self._snippet_parts.append(data)


def _extract_content_encoding(headers):
    if headers is None:
        return "identity"
    raw_enc = ""
    if hasattr(headers, "get"):
        raw_enc = headers.get("Content-Encoding") or headers.get("content-encoding") or ""
    tokens = [
        tok.strip().lower()
        for tok in str(raw_enc).split(",")
        if tok.strip() and tok.strip().lower() != "identity"
    ]
    if not tokens:
        return "identity"
    if len(tokens) > 1:
        raise ValueError(f"Unsupported stacked Content-Encoding: {raw_enc}")
    enc = tokens[0]
    if enc in ("gzip", "x-gzip"):
        return "gzip"
    if enc == "deflate":
        return "deflate"
    raise ValueError(f"Unsupported Content-Encoding: {raw_enc}")


def read_bounded_http_body(
    stream,
    headers=None,
    max_raw_bytes=MAX_RAW_RESPONSE_BYTES,
    max_decompressed_bytes=MAX_RESPONSE_BYTES,
    deadline=None,
):
    """Read an HTTP body with strict raw-socket and streaming-decompression caps.

    Raises ValueError instead of silently truncating when raw wire bytes or
    decompressed output bytes exceed the configured cap.
    """
    enc = _extract_content_encoding(headers)
    if headers is not None and hasattr(headers, "get"):
        raw_cl = headers.get("Content-Length") or headers.get("content-length")
        if raw_cl is not None:
            try:
                declared = int(str(raw_cl).strip())
            except ValueError:
                declared = None
            raw_limit = min(max_raw_bytes, max_decompressed_bytes) if enc == "identity" else max_raw_bytes
            if declared is not None and declared > raw_limit:
                raise ValueError(
                    f"HTTP response Content-Length ({declared} bytes) exceeds {raw_limit} byte cap"
                )

    if enc == "identity":
        raw_cap = min(max_raw_bytes, max_decompressed_bytes)
        out = bytearray()
        while len(out) <= raw_cap:
            if deadline is not None and time.monotonic() >= deadline:
                raise TimeoutError("Timed out reading HTTP response body")
            to_read = min(SOCKET_READ_CHUNK_BYTES, raw_cap + 1 - len(out))
            chunk = stream.read(to_read)
            if not chunk:
                break
            out.extend(chunk)
            if len(out) > raw_cap:
                raise ValueError(f"HTTP response body exceeded {raw_cap} byte cap")
        return bytes(out)

    decomp = (
        zlib.decompressobj(16 + zlib.MAX_WBITS)
        if enc == "gzip"
        else zlib.decompressobj(zlib.MAX_WBITS)
    )
    deflate_fallback_ready = enc == "deflate"
    raw_seen = 0
    out = bytearray()

    while True:
        if deadline is not None and time.monotonic() >= deadline:
            raise TimeoutError("Timed out reading compressed HTTP response body")
        to_read = min(SOCKET_READ_CHUNK_BYTES, max_raw_bytes + 1 - raw_seen)
        raw_chunk = stream.read(to_read)
        if not raw_chunk:
            break
        raw_seen += len(raw_chunk)
        if raw_seen > max_raw_bytes:
            raise ValueError(f"Compressed HTTP response body exceeded {max_raw_bytes} raw byte cap")

        buf = raw_chunk
        while buf:
            remaining_out = max_decompressed_bytes - len(out)
            try:
                piece = decomp.decompress(buf, remaining_out + 1)
                deflate_fallback_ready = False
            except zlib.error:
                if deflate_fallback_ready and len(out) == 0:
                    deflate_fallback_ready = False
                    decomp = zlib.decompressobj(-zlib.MAX_WBITS)
                    piece = decomp.decompress(buf, remaining_out + 1)
                else:
                    raise
            out.extend(piece)
            if len(out) > max_decompressed_bytes:
                raise ValueError(
                    f"Decompressed HTTP response body exceeded {max_decompressed_bytes} byte cap"
                )
            if decomp.unconsumed_tail:
                buf = decomp.unconsumed_tail
            elif enc == "gzip" and decomp.eof and decomp.unused_data:
                unused = decomp.unused_data
                if len(unused) >= len(buf) and not piece:
                    break
                buf = unused
                decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            else:
                break

    tail = decomp.flush()
    if tail:
        out.extend(tail)
        if len(out) > max_decompressed_bytes:
            raise ValueError(
                f"Decompressed HTTP response body exceeded {max_decompressed_bytes} byte cap"
            )

    return bytes(out)


_CGNAT_NET = ipaddress.ip_network("100.64.0.0/10")
_BLOCKED_V4_NETS = (
    ipaddress.ip_network("0.0.0.0/8"),
    ipaddress.ip_network("192.0.0.0/24"),
    ipaddress.ip_network("192.0.2.0/24"),
    ipaddress.ip_network("198.18.0.0/15"),
    ipaddress.ip_network("198.51.100.0/24"),
    ipaddress.ip_network("203.0.113.0/24"),
    ipaddress.ip_network("240.0.0.0/4"),
)
_BLOCKED_V6_NETS = (
    ipaddress.ip_network("fc00::/7"),
    ipaddress.ip_network("fe80::/10"),
    ipaddress.ip_network("fec0::/10"),
    ipaddress.ip_network("ff00::/8"),
    ipaddress.ip_network("2001:db8::/32"),
    ipaddress.ip_network("100::/64"),
    ipaddress.ip_network("64:ff9b:1::/48"),
)


def _is_blocked_ip(ip_obj):
    if isinstance(ip_obj, ipaddress.IPv6Address):
        if ip_obj.ipv4_mapped is not None:
            return True
        if ip_obj.sixtofour is not None and _is_blocked_ip(ip_obj.sixtofour):
            return True
        if ip_obj.teredo is not None:
            return True
    if (
        ip_obj.is_private
        or ip_obj.is_loopback
        or ip_obj.is_link_local
        or ip_obj.is_multicast
        or ip_obj.is_reserved
        or ip_obj.is_unspecified
    ):
        return True
    if isinstance(ip_obj, ipaddress.IPv4Address):
        if ip_obj in _CGNAT_NET or ip_obj == ipaddress.IPv4Address("255.255.255.255"):
            return True
        return any(ip_obj in net for net in _BLOCKED_V4_NETS)
    return any(ip_obj in net for net in _BLOCKED_V6_NETS)


def _url_origin(raw_url):
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception:
        return None
    scheme = (parsed.scheme or "").lower()
    if scheme not in ("http", "https"):
        return None
    if parsed.username is not None or parsed.password is not None:
        return None
    host = (parsed.hostname or "").strip().rstrip(".").lower()
    if not host:
        return None
    try:
        port = parsed.port or (443 if scheme == "https" else 80)
    except ValueError:
        return None
    return (scheme, host, port)


def _check_redirect_url_allowed(raw_url, allowed_private_origin=None):
    """Allow public https:// URLs without userinfo (or an explicitly operator-configured origin)."""
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception as exc:
        return False, f"Invalid redirect URL: {_redact_error_text(exc)}"
    scheme = (parsed.scheme or "").lower()
    if parsed.username is not None or parsed.password is not None:
        return False, "Blocked redirect URL containing userinfo credentials"
    host = (parsed.hostname or "").strip().rstrip(".")
    if not host:
        return False, "Redirect URL missing hostname"
    low_host = host.lower()
    try:
        port = parsed.port or (443 if scheme == "https" else 80)
    except ValueError as exc:
        return False, f"Invalid port in URL: {_redact_error_text(exc)}"
    if (
        allowed_private_origin is not None
        and scheme in ("http", "https")
        and (scheme, low_host, port) == allowed_private_origin
    ):
        return True, None
    if scheme != "https":
        return False, f"Blocked non-https redirect scheme: {scheme!r}"
    if low_host in ("localhost", "metadata.google.internal", "metadata") or low_host.endswith(".localhost"):
        return False, f"Blocked private/local redirect hostname: {host}"
    host_for_ip = host.split("%", 1)[0]
    try:
        ip_obj = ipaddress.ip_address(host_for_ip)
    except ValueError:
        ip_obj = None
    if ip_obj is not None:
        if _is_blocked_ip(ip_obj):
            return False, f"Blocked non-public redirect IP address: {host}"
        return True, None
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        return False, f"DNS resolution failed for redirect host {host}: {_redact_error_text(exc)}"
    if not infos:
        return False, f"DNS returned no addresses for redirect host {host}"
    for info in infos:
        addr = info[4][0].split("%", 1)[0]
        try:
            resolved_ip = ipaddress.ip_address(addr)
        except ValueError:
            return False, f"Unparseable resolved address for redirect host {host}: {addr}"
        if _is_blocked_ip(resolved_ip):
            return False, f"Blocked redirect host {host} resolving to non-public IP {resolved_ip}"
    return True, None


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disable automatic redirects so every redirect hop is SSRF-validated."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None

    def http_error_301(self, req, fp, code, msg, headers):
        return fp

    def http_error_302(self, req, fp, code, msg, headers):
        return fp

    def http_error_303(self, req, fp, code, msg, headers):
        return fp

    def http_error_307(self, req, fp, code, msg, headers):
        return fp

    def http_error_308(self, req, fp, code, msg, headers):
        return fp


def search_ddg_lite(query, max_results, region, timelimit, deadline=None):
    params = {"q": query}
    norm_region = normalize_ddgs_region(region)
    if norm_region:
        params["kl"] = norm_region
    norm_timelimit = normalize_timelimit(timelimit)
    if norm_timelimit:
        params["df"] = norm_timelimit
    data = urllib.parse.urlencode(params).encode("utf-8")
    base_headers = {
        "User-Agent": USER_AGENT,
        "Accept": "text/html,application/xhtml+xml",
        "Accept-Encoding": "gzip, deflate",
        "Accept-Language": "en-US,en;q=0.9",
    }
    opener = urllib.request.build_opener(_NoRedirectHandler())
    current_url = "https://lite.duckduckgo.com/lite/"
    current_method = "POST"
    current_data = data
    visited = {current_url}

    try:
        status = 200
        body = ""
        for hops in range(MAX_HTTP_REDIRECTS + 1):
            timeout = 15.0
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 1.0:
                    return {
                        "success": False,
                        "engine": "duckduckgo_lite",
                        "results": [],
                        "bot_challenge_detected": False,
                        "error": "DuckDuckGo Lite skipped: search time budget exhausted",
                    }
                timeout = max(3.0, min(15.0, rem))

            req_headers = dict(base_headers)
            if current_data is not None:
                req_headers["Content-Type"] = "application/x-www-form-urlencoded"
            req = urllib.request.Request(
                current_url,
                data=current_data,
                headers=req_headers,
                method=current_method,
            )
            with opener.open(req, timeout=timeout) as resp:
                raw_status = getattr(resp, "status", None)
                if raw_status is None and hasattr(resp, "getcode"):
                    raw_status = resp.getcode()
                status = int(raw_status) if raw_status is not None else 200
                resp_headers = getattr(resp, "headers", None)
                location = resp_headers.get("Location") if resp_headers is not None else None
                if status in (301, 302, 303, 307, 308) and location:
                    if hops >= MAX_HTTP_REDIRECTS:
                        return {
                            "success": False,
                            "engine": "duckduckgo_lite",
                            "results": [],
                            "bot_challenge_detected": False,
                            "error": f"DuckDuckGo Lite exceeded maximum of {MAX_HTTP_REDIRECTS} HTTP redirects",
                        }
                    next_url = urllib.parse.urljoin(current_url, location.strip())
                    ok_next, reason = _check_redirect_url_allowed(next_url)
                    if not ok_next:
                        return {
                            "success": False,
                            "engine": "duckduckgo_lite",
                            "results": [],
                            "bot_challenge_detected": False,
                            "error": f"DuckDuckGo Lite redirect blocked: {reason}",
                        }
                    if next_url in visited:
                        return {
                            "success": False,
                            "engine": "duckduckgo_lite",
                            "results": [],
                            "bot_challenge_detected": False,
                            "error": "DuckDuckGo Lite HTTP redirect loop detected",
                        }
                    visited.add(next_url)
                    current_url = next_url
                    if status in (301, 302, 303):
                        current_method = "GET"
                        current_data = None
                    continue

                raw_body = read_bounded_http_body(
                    resp,
                    headers=resp_headers,
                    max_raw_bytes=MAX_RAW_RESPONSE_BYTES,
                    max_decompressed_bytes=MAX_RESPONSE_BYTES,
                    deadline=deadline,
                )
                body = raw_body.decode("utf-8", errors="replace")
                break
    except urllib.error.HTTPError as exc:
        status = getattr(exc, "code", None)
        try:
            err_raw = read_bounded_http_body(
                exc,
                headers=getattr(exc, "headers", None),
                max_raw_bytes=MAX_ERROR_RAW_BYTES,
                max_decompressed_bytes=MAX_ERROR_RESPONSE_BYTES,
                deadline=deadline,
            )
            err_body = err_raw.decode("utf-8", errors="replace")
        except Exception:
            err_body = ""
        finally:
            try:
                exc.close()
            except Exception:
                pass
        err_lower = err_body.lower()
        bot_hit = status in (202, 403, 429) or any(m in err_lower for m in BOT_MARKERS)
        return {
            "success": False,
            "engine": "duckduckgo_lite",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": (
                f"Search engine returned HTTP {status} or anti-bot challenge"
                if bot_hit
                else f"Search engine returned HTTP {status}"
            ),
        }

    lower = body.lower()
    if status in (202, 403, 429) or any(m in lower for m in BOT_MARKERS):
        return {
            "success": False,
            "engine": "duckduckgo_lite",
            "results": [],
            "bot_challenge_detected": True,
            "error": f"Search engine returned HTTP {status} or anti-bot challenge",
        }

    parser = DdgLiteParser()
    parser.feed(body)
    parser.close()

    raw_entries = [
        {
            "title": entry["title"],
            "url": decode_ddg_href(entry["href"]),
            "snippet": entry["snippet"],
        }
        for entry in parser.entries
    ]
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_entries, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region) and not _is_recognized_region(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not norm_timelimit:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "duckduckgo_lite",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def _extract_country_code(region):
    norm = normalize_ddgs_region(region)
    if not norm or norm == "wt-wt":
        return None
    parts = norm.split("-", 1)
    if len(parts) == 2 and len(parts[0]) == 2 and parts[0].isalpha():
        code = parts[0].lower()
        return "gb" if code == "uk" else code
    return None


def _http_json_request(
    url,
    method="GET",
    headers=None,
    json_body=None,
    deadline=None,
    engine_label="search_api",
    allowed_private_origin=None,
):
    """SSRF-safe, bounded HTTP(S) JSON request helper reusing redirect/decompression guards."""
    secret_values = []
    if headers:
        for k, v in headers.items():
            if k.lower() in ("authorization", "x-subscription-token", "x-api-key") and v:
                val = str(v).strip()
                secret_values.append(val)
                parts = val.split(None, 1)
                if len(parts) == 2:
                    secret_values.append(parts[1])

    ok_init, reason = _check_redirect_url_allowed(
        url, allowed_private_origin=allowed_private_origin
    )
    if not ok_init:
        return None, 0, False, f"{engine_label}: blocked URL: {_redact_error_text(reason, secret_values)}"

    opener = urllib.request.build_opener(_NoRedirectHandler())
    current_url = url
    current_method = method
    current_data = (
        json.dumps(json_body, ensure_ascii=False).encode("utf-8")
        if json_body is not None
        else None
    )
    visited = {current_url}
    req_base_headers = {
        "User-Agent": USER_AGENT,
        "Accept": "application/json",
        "Accept-Encoding": "gzip, deflate",
    }
    if headers:
        req_base_headers.update(headers)

    try:
        for hops in range(MAX_HTTP_REDIRECTS + 1):
            timeout = 12.0
            if deadline is not None:
                rem = deadline - time.monotonic()
                if rem <= 1.0:
                    return None, 0, False, f"{engine_label}: search time budget exhausted"
                timeout = max(2.0, min(12.0, rem))

            req_headers = dict(req_base_headers)
            if current_data is not None:
                req_headers.setdefault("Content-Type", "application/json")
            req = urllib.request.Request(
                current_url,
                data=current_data,
                headers=req_headers,
                method=current_method,
            )
            with opener.open(req, timeout=timeout) as resp:
                raw_status = getattr(resp, "status", None)
                if raw_status is None and hasattr(resp, "getcode"):
                    raw_status = resp.getcode()
                status = int(raw_status) if raw_status is not None else 200
                resp_headers = getattr(resp, "headers", None)
                location = resp_headers.get("Location") if resp_headers is not None else None
                if status in (301, 302, 303, 307, 308) and location:
                    if hops >= MAX_HTTP_REDIRECTS:
                        return None, status, False, f"{engine_label}: exceeded max redirects"
                    next_url = urllib.parse.urljoin(current_url, location.strip())
                    ok_next, next_reason = _check_redirect_url_allowed(
                        next_url, allowed_private_origin=allowed_private_origin
                    )
                    if not ok_next:
                        return (
                            None,
                            status,
                            False,
                            f"{engine_label}: redirect blocked: {_redact_error_text(next_reason, secret_values)}",
                        )
                    if next_url in visited:
                        return None, status, False, f"{engine_label}: redirect loop detected"
                    same_origin = _url_origin(next_url) == _url_origin(current_url)
                    if not same_origin:
                        if current_data is not None and status in (307, 308):
                            return None, status, False, f"{engine_label}: refused cross-origin POST redirect"
                        for k in list(req_base_headers.keys()):
                            if k.lower() in ("authorization", "x-subscription-token", "x-api-key"):
                                req_base_headers.pop(k, None)
                    visited.add(next_url)
                    current_url = next_url
                    if status in (301, 302, 303):
                        current_method = "GET"
                        current_data = None
                    continue

                raw_body = read_bounded_http_body(
                    resp,
                    headers=resp_headers,
                    max_raw_bytes=MAX_RAW_RESPONSE_BYTES,
                    max_decompressed_bytes=MAX_RESPONSE_BYTES,
                    deadline=deadline,
                )
                if status < 200 or status >= 300:
                    bot_hit = status in (403, 429)
                    return None, status, bot_hit, f"{engine_label}: HTTP {status}"
                try:
                    data = json.loads(raw_body.decode("utf-8", errors="replace"))
                except Exception as exc:
                    return (
                        None,
                        status,
                        False,
                        f"{engine_label}: invalid JSON response: {_redact_error_text(exc, secret_values)}",
                    )
                return data, status, False, None
    except urllib.error.HTTPError as exc:
        status = int(getattr(exc, "code", 0) or 0)
        try:
            exc.close()
        except Exception:
            pass
        bot_hit = status in (403, 429)
        return None, status, bot_hit, f"{engine_label}: HTTP {status}"
    except Exception as exc:
        return (
            None,
            0,
            is_bot_challenge_error(exc),
            f"{engine_label}: {type(exc).__name__}: {_redact_error_text(exc, secret_values)}",
        )
    return None, 0, False, f"{engine_label}: exceeded max redirects"


def search_searxng(base_url, query, max_results, region, timelimit, deadline=None):
    raw_base = str(base_url or "").strip()
    origin = _url_origin(raw_base)
    if origin is None:
        return {
            "success": False,
            "engine": "searxng",
            "results": [],
            "bot_challenge_detected": False,
            "error": "searxng: invalid SEARXNG_URL (must be http:// or https:// with hostname and no userinfo)",
        }
    parsed = urllib.parse.urlsplit(raw_base)
    path = parsed.path or ""
    if not path.rstrip("/").endswith("/search"):
        path = path.rstrip("/") + "/search"
    params = dict(urllib.parse.parse_qsl(parsed.query, keep_blank_values=True))
    params["q"] = query
    params["format"] = "json"
    params.setdefault("categories", "general")
    tl = normalize_timelimit(timelimit)
    if tl:
        params["time_range"] = {"d": "day", "w": "week", "m": "month", "y": "year"}[tl]
    target = urllib.parse.urlunsplit(
        (parsed.scheme, parsed.netloc, path, urllib.parse.urlencode(params), "")
    )
    data, _status, bot_hit, err = _http_json_request(
        target,
        method="GET",
        deadline=deadline,
        engine_label="searxng",
        allowed_private_origin=origin,
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "searxng",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "searxng: unexpected response shape",
        }
    raw_items = [
        {
            "title": it.get("title") or "",
            "url": it.get("url") or "",
            "snippet": it.get("content") or it.get("snippet") or "",
        }
        for it in (data.get("results") or [])
        if isinstance(it, dict)
    ]
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not tl:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "searxng",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_brave_api(api_key, query, max_results, region, timelimit, deadline=None):
    params = {"q": query, "count": str(min(20, max_results))}
    tl = normalize_timelimit(timelimit)
    if tl:
        params["freshness"] = {"d": "pd", "w": "pw", "m": "pm", "y": "py"}[tl]
    country = _extract_country_code(region)
    if country:
        params["country"] = country.upper()
    target = "https://api.search.brave.com/res/v1/web/search?" + urllib.parse.urlencode(params)
    data, _status, bot_hit, err = _http_json_request(
        target,
        method="GET",
        headers={"X-Subscription-Token": api_key},
        deadline=deadline,
        engine_label="brave_api",
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "brave_api",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "brave_api: unexpected response shape",
        }
    web_obj = data.get("web") if isinstance(data.get("web"), dict) else {}
    raw_items = [
        {
            "title": it.get("title") or "",
            "url": it.get("url") or "",
            "snippet": it.get("description") or it.get("snippet") or "",
        }
        for it in (web_obj.get("results") or [])
        if isinstance(it, dict)
    ]
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region) and not country and not _is_recognized_region(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not tl:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "brave_api",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_tavily(api_key, query, max_results, region, timelimit, deadline=None):
    body = {
        "query": query,
        "max_results": min(20, max_results),
        "search_depth": "basic",
        "include_answer": False,
        "include_raw_content": False,
    }
    tl = normalize_timelimit(timelimit)
    if tl:
        body["time_range"] = {"d": "day", "w": "week", "m": "month", "y": "year"}[tl]
    data, _status, bot_hit, err = _http_json_request(
        "https://api.tavily.com/search",
        method="POST",
        headers={"Authorization": f"Bearer {api_key}"},
        json_body=body,
        deadline=deadline,
        engine_label="tavily",
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "tavily",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "tavily: unexpected response shape",
        }
    raw_items = [
        {
            "title": it.get("title") or "",
            "url": it.get("url") or "",
            "snippet": it.get("content") or it.get("snippet") or "",
        }
        for it in (data.get("results") or [])
        if isinstance(it, dict)
    ]
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not tl:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "tavily",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_serper(api_key, query, max_results, region, timelimit, deadline=None):
    body = {"q": query, "num": min(30, max_results)}
    tl = normalize_timelimit(timelimit)
    if tl:
        body["tbs"] = {"d": "qdr:d", "w": "qdr:w", "m": "qdr:m", "y": "qdr:y"}[tl]
    country = _extract_country_code(region)
    if country:
        body["gl"] = country
    data, _status, bot_hit, err = _http_json_request(
        "https://google.serper.dev/search",
        method="POST",
        headers={"X-API-KEY": api_key},
        json_body=body,
        deadline=deadline,
        engine_label="serper",
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "serper",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "serper: unexpected response shape",
        }
    raw_items = [
        {
            "title": it.get("title") or "",
            "url": it.get("link") or it.get("url") or "",
            "snippet": it.get("snippet") or "",
        }
        for it in (data.get("organic") or [])
        if isinstance(it, dict)
    ]
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region) and not country and not _is_recognized_region(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not tl:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "serper",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_exa(api_key, query, max_results, region, timelimit, deadline=None):
    body = {
        "query": query,
        "numResults": min(30, max_results),
        "contents": {"highlights": {"maxCharacters": EXA_HIGHLIGHT_CHARS}},
    }
    tl = normalize_timelimit(timelimit)
    if tl:
        days = {"d": 1, "w": 7, "m": 30, "y": 365}[tl]
        since = datetime.now(timezone.utc) - timedelta(days=days)
        body["startPublishedDate"] = since.strftime("%Y-%m-%dT%H:%M:%SZ")
    data, _status, bot_hit, err = _http_json_request(
        "https://api.exa.ai/search",
        method="POST",
        headers={"x-api-key": api_key},
        json_body=body,
        deadline=deadline,
        engine_label="exa",
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "exa",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "exa: unexpected response shape",
        }
    raw_items = []
    for it in data.get("results") or []:
        if not isinstance(it, dict):
            continue
        highlights = it.get("highlights")
        if isinstance(highlights, list) and highlights:
            snippet = " ".join(str(h) for h in highlights if h)
        else:
            snippet = it.get("text") or it.get("snippet") or ""
        raw_items.append({
            "title": it.get("title") or "",
            "url": it.get("url") or "",
            "snippet": snippet,
        })
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit) and not tl:
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "exa",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_kagi(api_key, query, max_results, region, timelimit, deadline=None):
    params = {"q": query, "limit": str(min(30, max_results))}
    target = "https://kagi.com/api/v0/search?" + urllib.parse.urlencode(params)
    data, _status, bot_hit, err = _http_json_request(
        target,
        method="GET",
        headers={"Authorization": f"Bot {api_key}"},
        deadline=deadline,
        engine_label="kagi",
    )
    if err or not isinstance(data, dict):
        return {
            "success": False,
            "engine": "kagi",
            "results": [],
            "bot_challenge_detected": bot_hit,
            "error": err or "kagi: unexpected response shape",
        }
    raw_items = []
    for it in data.get("data") or []:
        if not isinstance(it, dict):
            continue
        if it.get("t") not in (None, 0):
            continue
        raw_items.append({
            "title": it.get("title") or "",
            "url": it.get("url") or "",
            "snippet": it.get("snippet") or "",
        })
    stats = {"dropped_overlong_urls": 0}
    results = finalize_results(raw_items, max_results, stats=stats)
    ignored_filters = []
    if _has_requested_filter(region):
        ignored_filters.append("region")
    if _has_requested_filter(timelimit):
        ignored_filters.append("timelimit")
    return {
        "success": True,
        "engine": "kagi",
        "results": results,
        "bot_challenge_detected": False,
        "dropped_overlong_urls": stats["dropped_overlong_urls"],
        "ignored_filters": ignored_filters,
        "error": None,
    }


def search_configured_apis(query, max_results, region, timelimit, deadline=None):
    """Try configured commercial/self-hosted search API adapters ahead of ddgs."""
    adapters = []
    searxng_url = (os.environ.get("SEARXNG_URL") or "").strip()
    if searxng_url:
        adapters.append(("searxng", lambda dl: search_searxng(searxng_url, query, max_results, region, timelimit, deadline=dl)))
    brave_key = (os.environ.get("BRAVE_API_KEY") or os.environ.get("BRAVE_SEARCH_API_KEY") or "").strip()
    if brave_key:
        adapters.append(("brave_api", lambda dl: search_brave_api(brave_key, query, max_results, region, timelimit, deadline=dl)))
    tavily_key = (os.environ.get("TAVILY_API_KEY") or "").strip()
    if tavily_key:
        adapters.append(("tavily", lambda dl: search_tavily(tavily_key, query, max_results, region, timelimit, deadline=dl)))
    serper_key = (os.environ.get("SERPER_API_KEY") or "").strip()
    if serper_key:
        adapters.append(("serper", lambda dl: search_serper(serper_key, query, max_results, region, timelimit, deadline=dl)))
    exa_key = (os.environ.get("EXA_API_KEY") or "").strip()
    if exa_key:
        adapters.append(("exa", lambda dl: search_exa(exa_key, query, max_results, region, timelimit, deadline=dl)))
    kagi_key = (os.environ.get("KAGI_API_KEY") or "").strip()
    if kagi_key:
        adapters.append(("kagi", lambda dl: search_kagi(kagi_key, query, max_results, region, timelimit, deadline=dl)))

    if not adapters:
        return None, [], False, None, None

    errors = []
    bot_hit = False
    last_engine = None
    zero_result_engine = None
    for name, fn in adapters:
        if deadline is not None and (deadline - time.monotonic()) <= 1.5:
            errors.append(f"{name}: time budget exhausted")
            break
        last_engine = name
        try:
            res = fn(deadline)
        except Exception as exc:
            if is_bot_challenge_error(exc):
                bot_hit = True
            errors.append(f"{name}: {type(exc).__name__}: {_redact_error_text(exc)}")
            continue
        if res.get("success") and res.get("results"):
            return res, errors, bot_hit, last_engine, zero_result_engine
        if res.get("success") and not res.get("results"):
            if zero_result_engine is None:
                zero_result_engine = res.get("engine") or name
            continue
        if res.get("bot_challenge_detected"):
            bot_hit = True
        if res.get("error"):
            errors.append(_redact_error_text(res["error"]))
    return None, errors, bot_hit, last_engine, zero_result_engine


def main():
    try:
        req = json.loads(sys.stdin.read(MAX_STDIN_BYTES) or "{}")
        if not isinstance(req, dict):
            raise ValueError("Search input must be a JSON object")
    except Exception as exc:
        print(json.dumps({"success": False, "error": f"Invalid search input: {_redact_error_text(exc)}", "results": []}))
        return 1

    query = str(req.get("query") or "").strip()
    if not query:
        print(json.dumps({"success": False, "error": "Query must be non-empty", "results": []}))
        return 1

    max_results = max(1, min(30, int(req.get("max_results") or 10)))
    region = req.get("region")
    timelimit = req.get("timelimit")

    started = time.monotonic()
    total_deadline = started + TOTAL_TIME_BUDGET_SECS
    ddgs_deadline = started + DDGS_TIME_BUDGET_SECS

    errors = []
    bot_challenge = False
    last_engine = "none"
    zero_result_engine = None

    api_res, api_errors, api_bot, api_engine, api_zero_engine = search_configured_apis(
        query, max_results, region, timelimit, deadline=total_deadline
    )
    if api_engine:
        last_engine = api_engine
    if api_zero_engine:
        zero_result_engine = api_zero_engine
    if api_res is not None:
        print(json.dumps(api_res, ensure_ascii=False))
        return 0
    if api_bot:
        bot_challenge = True
    errors.extend(api_errors)

    partial_results = []
    partial_engine = None
    partial_dropped_urls = 0
    partial_ignored_filters = []
    zero_dropped_urls = 0
    zero_ignored_filters = []
    try:
        res = search_ddgs(query, max_results, region, timelimit, deadline=ddgs_deadline)
        if res is not None:
            last_engine = res.get("engine") or last_engine
            ddgs_results = res.get("results") or []
            if res.get("success") and _has_strong_results(ddgs_results, max_results):
                print(json.dumps(res, ensure_ascii=False))
                return 0
            if ddgs_results:
                partial_results = ddgs_results
                partial_engine = res.get("engine") or "ddgs"
                partial_dropped_urls = int(res.get("dropped_overlong_urls") or 0)
                partial_ignored_filters = list(res.get("ignored_filters") or [])
            elif res.get("success") and zero_result_engine is None:
                zero_result_engine = res.get("engine") or "ddgs"
                zero_dropped_urls = int(res.get("dropped_overlong_urls") or 0)
                zero_ignored_filters = list(res.get("ignored_filters") or [])
            if res.get("bot_challenge_detected"):
                bot_challenge = True
            if res.get("error"):
                errors.append(_redact_error_text(res["error"]))
    except Exception as exc:
        if is_bot_challenge_error(exc):
            bot_challenge = True
        errors.append(f"ddgs: {type(exc).__name__}: {_redact_error_text(exc)}")

    try:
        res = search_ddg_lite(query, max_results, region, timelimit, deadline=total_deadline)
        last_engine = res.get("engine") or last_engine
        lite_results = res.get("results") or []
        if res.get("success") and lite_results:
            if partial_results:
                merged = _rank_and_merge_results([partial_results, lite_results], max_results)
                engine_name = (
                    f"{partial_engine}+duckduckgo_lite"
                    if partial_engine and any(not _is_junk_stub_result(r) for r in partial_results)
                    else "duckduckgo_lite"
                )
                combined_dropped = partial_dropped_urls + int(res.get("dropped_overlong_urls") or 0)
                combined_ignored = sorted(
                    set(partial_ignored_filters) | set(res.get("ignored_filters") or [])
                )
                print(json.dumps({
                    "success": True,
                    "engine": engine_name,
                    "results": merged,
                    "bot_challenge_detected": False,
                    "dropped_overlong_urls": combined_dropped,
                    "ignored_filters": combined_ignored,
                }, ensure_ascii=False))
                return 0
            print(json.dumps(res, ensure_ascii=False))
            return 0
        if res.get("success") and not lite_results and zero_result_engine is None:
            zero_result_engine = res.get("engine") or "duckduckgo_lite"
            zero_dropped_urls = int(res.get("dropped_overlong_urls") or 0)
            zero_ignored_filters = list(res.get("ignored_filters") or [])
        if res.get("error"):
            errors.append(_redact_error_text(res["error"]))
        if res.get("bot_challenge_detected"):
            bot_challenge = True
    except Exception as exc:
        if is_bot_challenge_error(exc):
            bot_challenge = True
        errors.append(f"duckduckgo_lite: {type(exc).__name__}: {_redact_error_text(exc)}")

    if partial_results:
        print(json.dumps({
            "success": True,
            "engine": partial_engine or last_engine,
            "results": partial_results,
            "bot_challenge_detected": bot_challenge,
            "dropped_overlong_urls": partial_dropped_urls,
            "ignored_filters": partial_ignored_filters,
        }, ensure_ascii=False))
        return 0

    if zero_result_engine is not None and not bot_challenge:
        print(json.dumps({
            "success": True,
            "engine": zero_result_engine,
            "results": [],
            "bot_challenge_detected": False,
            "dropped_overlong_urls": zero_dropped_urls,
            "ignored_filters": zero_ignored_filters,
        }, ensure_ascii=False))
        return 0

    if bot_challenge:
        print(json.dumps({
            "success": False,
            "engine": last_engine,
            "results": [],
            "bot_challenge_detected": True,
            "dropped_overlong_urls": 0,
            "ignored_filters": [],
            "error": _redact_error_text("; ".join(errors)) or "Search engine returned an anti-bot or rate-limit challenge",
        }, ensure_ascii=False))
        return 0

    print(json.dumps({
        "success": False,
        "engine": "none",
        "results": [],
        "bot_challenge_detected": False,
        "dropped_overlong_urls": 0,
        "ignored_filters": [],
        "error": (
            _redact_error_text("; ".join(errors))
            + " (Install `ddgs` in the host Python environment outside the workspace, for example `pip install --user ddgs`, or configure a search API key such as `BRAVE_API_KEY`, `TAVILY_API_KEY`, `SERPER_API_KEY`, `EXA_API_KEY`, `KAGI_API_KEY`, or `SEARXNG_URL`.)"
        ),
    }, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
