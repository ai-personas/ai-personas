"""General-purpose web search worker for AI Personas (stdin JSON -> stdout JSON)."""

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
    "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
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
MAX_TITLE_CHARS = 200
MAX_SNIPPET_CHARS = 300
MAX_URL_CHARS = 360
MAX_RESPONSE_BYTES = 4 * 1024 * 1024
MAX_RAW_RESPONSE_BYTES = 2 * 1024 * 1024
MAX_ERROR_RAW_BYTES = 64 * 1024
MAX_ERROR_RESPONSE_BYTES = 256 * 1024
SOCKET_READ_CHUNK_BYTES = 16 * 1024
MAX_STDIN_BYTES = 1024 * 1024
MAX_HTTP_REDIRECTS = 5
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


def cap_url(url, limit=MAX_URL_CHARS):
    if len(url) <= limit:
        return url
    parsed = urllib.parse.urlsplit(url)
    if not parsed.scheme or not parsed.netloc:
        return url[:limit]
    no_frag = urllib.parse.urlunsplit(
        (parsed.scheme, parsed.netloc, parsed.path, parsed.query, "")
    )
    if len(no_frag) <= limit:
        return no_frag
    base = urllib.parse.urlunsplit((parsed.scheme, parsed.netloc, parsed.path, "", ""))
    if parsed.query and len(base) <= limit:
        kept = []
        for part in parsed.query.split("&"):
            candidate = f"{base}?{'&'.join(kept + [part])}"
            if len(candidate) <= limit:
                kept.append(part)
            else:
                break
        if kept:
            return f"{base}?{'&'.join(kept)}"
        return base
    trimmed = base[:limit]
    if trimmed.endswith("%"):
        trimmed = trimmed[:-1]
    elif len(trimmed) >= 2 and trimmed[-2] == "%":
        trimmed = trimmed[:-2]
    return trimmed


def _normalize_uncapped_result(item):
    title = _WHITESPACE_RE.sub(" ", str(item.get("title") or "")).strip()
    url = str(item.get("href") or item.get("url") or item.get("link") or "").strip()
    snippet = _WHITESPACE_RE.sub(
        " ",
        str(item.get("body") or item.get("snippet") or item.get("description") or ""),
    ).strip()
    if not url or not (url.startswith("http://") or url.startswith("https://")):
        return None
    url = cap_url(url, MAX_URL_CHARS)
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


def normalize_result(item):
    norm = _normalize_uncapped_result(item)
    if norm is None:
        return None
    return {
        "title": norm["title"][:MAX_TITLE_CHARS],
        "url": norm["url"],
        "snippet": norm["snippet"][:MAX_SNIPPET_CHARS],
    }


def finalize_results(raw_items, max_results):
    deduped = []
    seen = set()
    for item in raw_items:
        if not isinstance(item, dict):
            continue
        norm = _normalize_uncapped_result(item)
        if norm and norm["url"] not in seen:
            seen.add(norm["url"])
            deduped.append(norm)
            if len(deduped) >= max_results:
                break
    cleaned = clean_concatenated_results(deduped)
    return [
        {
            "title": it["title"][:MAX_TITLE_CHARS],
            "url": it["url"],
            "snippet": it["snippet"][:MAX_SNIPPET_CHARS],
        }
        for it in cleaned
    ]


def _is_encyclopedia_only(results):
    if not results:
        return False
    for r in results:
        host = (urllib.parse.urlsplit(r.get("url") or "").hostname or "").lower()
        if not any(host == dom or host.endswith("." + dom) for dom in _ENCYCLOPEDIA_HOSTS):
            return False
    return True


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
    backends = resolve_ddgs_backends(pkg_name)
    backend_errors = []
    bot_challenge_detected = False
    fallback_res = None
    for backend in backends:
        remaining = deadline - time.monotonic()
        if remaining <= 1.0:
            backend_errors.append("time budget exhausted")
            break
        per_backend_timeout = max(2, min(8, int(remaining)))
        kwargs = {"max_results": max_results}
        # Only duckduckgo accepts "wt-wt"; Startpage/Mojeek/Wikipedia fail on "wt_WT"/"wt.wikipedia.org".
        if norm_region and (norm_region != "wt-wt" or backend == "duckduckgo"):
            kwargs["region"] = norm_region
        if norm_timelimit:
            kwargs["timelimit"] = norm_timelimit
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
            try:
                with ddgs_cls() as client:
                    raw = list(client.text(query, max_results=max_results) or [])
            except Exception as exc:
                backend_errors.append(f"{backend}: {exc}")
                if is_bot_challenge_error(exc):
                    bot_challenge_detected = True
                continue
        except Exception as exc:
            backend_errors.append(f"{backend}: {exc}")
            if is_bot_challenge_error(exc):
                bot_challenge_detected = True
            continue

        results = finalize_results(raw, max_results)
        if results:
            candidate = {
                "success": True,
                "engine": f"{pkg_name}:{backend}",
                "results": results,
                "bot_challenge_detected": False,
            }
            # In ddgs `auto` mode, Wikipedia/Grokipedia run at priority 2 and can return a
            # lone encyclopedia stub when web backends fail; keep probing real web engines.
            if backend == "auto" and (
                _is_encyclopedia_only(results) or (len(results) < 2 and max_results >= 3)
            ):
                if fallback_res is None or len(results) > len(fallback_res["results"]):
                    fallback_res = candidate
                continue
            return candidate
    if fallback_res is not None:
        return fallback_res
    return {
        "success": False,
        "engine": pkg_name,
        "results": [],
        "bot_challenge_detected": bot_challenge_detected,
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

    Supports identity, gzip/x-gzip (including multi-member gzip streams), and
    RFC 1950 / raw RFC 1951 deflate while strictly bounding both raw wire bytes
    and decompressed output bytes against decompression bombs.
    """
    enc = _extract_content_encoding(headers)
    if enc == "identity":
        raw_cap = min(max_raw_bytes, max_decompressed_bytes)
        out = bytearray()
        while len(out) < raw_cap:
            if deadline is not None and time.monotonic() >= deadline:
                raise TimeoutError("Timed out reading HTTP response body")
            to_read = min(SOCKET_READ_CHUNK_BYTES, raw_cap - len(out))
            chunk = stream.read(to_read)
            if not chunk:
                break
            out.extend(chunk)
        return bytes(out)

    decomp = (
        zlib.decompressobj(16 + zlib.MAX_WBITS)
        if enc == "gzip"
        else zlib.decompressobj(zlib.MAX_WBITS)
    )
    deflate_fallback_ready = enc == "deflate"
    raw_seen = 0
    out = bytearray()

    while len(out) < max_decompressed_bytes and raw_seen < max_raw_bytes:
        if deadline is not None and time.monotonic() >= deadline:
            raise TimeoutError("Timed out reading compressed HTTP response body")
        to_read = min(SOCKET_READ_CHUNK_BYTES, max_raw_bytes - raw_seen)
        raw_chunk = stream.read(to_read)
        if not raw_chunk:
            break
        raw_seen += len(raw_chunk)

        buf = raw_chunk
        while buf and len(out) < max_decompressed_bytes:
            remaining_out = max_decompressed_bytes - len(out)
            try:
                piece = decomp.decompress(buf, remaining_out)
                deflate_fallback_ready = False
            except zlib.error:
                if deflate_fallback_ready and len(out) == 0:
                    deflate_fallback_ready = False
                    decomp = zlib.decompressobj(-zlib.MAX_WBITS)
                    piece = decomp.decompress(buf, remaining_out)
                else:
                    raise
            out.extend(piece)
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

    if len(out) < max_decompressed_bytes:
        tail = decomp.flush()
        if tail:
            remaining_out = max_decompressed_bytes - len(out)
            out.extend(tail[:remaining_out])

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


def _check_redirect_url_allowed(raw_url):
    """Allow only public https:// URLs without userinfo for search redirects."""
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception as exc:
        return False, f"Invalid redirect URL: {exc}"
    scheme = (parsed.scheme or "").lower()
    if scheme != "https":
        return False, f"Blocked non-https redirect scheme: {scheme!r}"
    if parsed.username is not None or parsed.password is not None:
        return False, "Blocked redirect URL containing userinfo credentials"
    host = (parsed.hostname or "").strip().rstrip(".")
    if not host:
        return False, "Redirect URL missing hostname"
    low_host = host.lower()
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
    port = parsed.port or 443
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        return False, f"DNS resolution failed for redirect host {host}: {exc}"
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
    results = finalize_results(raw_entries, max_results)
    return {
        "success": len(results) > 0,
        "engine": "duckduckgo_lite",
        "results": results,
        "bot_challenge_detected": False,
        "error": None if results else "No search results parsed from DuckDuckGo Lite",
    }


def main():
    try:
        req = json.loads(sys.stdin.read(MAX_STDIN_BYTES) or "{}")
        if not isinstance(req, dict):
            raise ValueError("Search input must be a JSON object")
    except Exception as exc:
        print(json.dumps({"success": False, "error": f"Invalid search input: {exc}", "results": []}))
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
    try:
        res = search_ddgs(query, max_results, region, timelimit, deadline=ddgs_deadline)
        if res is not None:
            last_engine = res.get("engine") or last_engine
            if res.get("success") and res.get("results"):
                print(json.dumps(res, ensure_ascii=False))
                return 0
            if res.get("bot_challenge_detected"):
                bot_challenge = True
            if res.get("error"):
                errors.append(res["error"])
    except Exception as exc:
        if is_bot_challenge_error(exc):
            bot_challenge = True
        errors.append(f"ddgs: {type(exc).__name__}: {exc}")

    try:
        res = search_ddg_lite(query, max_results, region, timelimit, deadline=total_deadline)
        last_engine = res.get("engine") or last_engine
        if res.get("success") and res.get("results"):
            print(json.dumps(res, ensure_ascii=False))
            return 0
        if res.get("error"):
            errors.append(res["error"])
        if res.get("bot_challenge_detected"):
            bot_challenge = True
    except Exception as exc:
        if is_bot_challenge_error(exc):
            bot_challenge = True
        errors.append(f"duckduckgo_lite: {type(exc).__name__}: {exc}")

    if bot_challenge:
        print(json.dumps({
            "success": False,
            "engine": last_engine,
            "results": [],
            "bot_challenge_detected": True,
            "error": "; ".join(errors) or "Search engine returned an anti-bot or rate-limit challenge",
        }, ensure_ascii=False))
        return 0

    print(json.dumps({
        "success": False,
        "engine": "none",
        "results": [],
        "bot_challenge_detected": False,
        "error": (
            "; ".join(errors)
            + " (You can also install `ddgs` or another search CLI in the workspace via command.local.)"
        ),
    }, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
