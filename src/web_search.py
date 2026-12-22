"""General-purpose web search worker for AI Personas (stdin JSON -> stdout JSON)."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
import html as html_mod
from html.parser import HTMLParser
import inspect
import ipaddress
import json
import os
import random
import re
import socket
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

try:
    import fcntl
except ImportError:
    fcntl = None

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
    "bots use duckduckgo",
    "confirm this search was made by a human",
    "anomaly.js",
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
API_TIME_BUDGET_SECS = 18.0
DDGS_TIME_BUDGET_SECS = 22.0
DDG_LITE_RESERVE_SECS = 6.0
RELAX_FALLBACK_MIN_BUDGET_SECS = 6.0
PREFERRED_DDGS_BACKENDS = ["duckduckgo", "yahoo", "brave", "startpage", "mojeek"]
_RELAX_MIN_WORDS = 8
_RELAX_MAX_TOKENS = 7
_RELAX_STOP_WORDS = frozenset({
    "a",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "been",
    "by",
    "for",
    "from",
    "in",
    "is",
    "its",
    "of",
    "on",
    "or",
    "that",
    "the",
    "their",
    "these",
    "this",
    "those",
    "to",
    "was",
    "were",
    "your",
})
_RELAX_NEGATION_WORDS = frozenset({"no", "without", "not"})
_RELAX_ARTICLES = frozenset({"a", "an", "the"})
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
    r"(?i)(?:(authorization\s*[:=]\s*(?:Bearer|Basic|Bot|Token))\s+\S+|"
    r"(?<![A-Za-z0-9_-])(Bearer|Basic|Bot|Token)\s+(?=[A-Za-z0-9._~+/=-]*[0-9_+/=-])[A-Za-z0-9._~+/=-]{16,})"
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
_UNEXPECTED_KWARG_RE = re.compile(
    r"got an unexpected keyword argument ['\"]([a-zA-Z0-9_]+)['\"]"
)
_QUERY_TOKEN_RE = re.compile(r'(?:-?[a-zA-Z]+:)?"[^"]+"|\S+')
_QUOTED_TOKEN_RE = re.compile(r'^(?:-?[a-zA-Z]+:)?"[^"]+"$')
_SITE_OPERATOR_RE = re.compile(r'^-?site:(?:"[^"]+"|[^\s"]+)$', re.IGNORECASE)
_YEAR_TOKEN_RE = re.compile(r"^(?:19|20)\d{2}$")


def _clean_quoted_token(tok: str) -> str | None:
    q_idx = tok.find('"')
    prefix = tok[:q_idx]
    inner = _WHITESPACE_RE.sub(" ", tok[q_idx + 1:-1]).strip()
    if not inner:
        return None
    return f'{prefix}"{inner}"'


def _relax_verbose_query(query: str) -> str | None:
    """Relax an overly verbose (>8 word) query into <=7 focused tokens while preserving operators, quotes, years, and negations."""
    raw = str(query or "").strip()
    if len(raw.split()) <= _RELAX_MIN_WORDS:
        return None

    normalized_original = _WHITESPACE_RE.sub(" ", raw)
    raw_tokens = _QUERY_TOKEN_RE.findall(raw)

    # Items are (original_index, tuple_of_tokens, priority_tier, token_cost).
    # Tiers: 0=site:, 1=quoted phrase, 2=4-digit year, 3=negation pair/-exclusion, 4=content word.
    items = []
    seen_keys = set()
    i = 0
    while i < len(raw_tokens):
        pos = i
        tok = raw_tokens[i]
        i += 1

        if _QUOTED_TOKEN_RE.match(tok):
            rebuilt = _clean_quoted_token(tok)
            if not rebuilt:
                continue
            key = rebuilt.lower()
            if key in seen_keys:
                continue
            seen_keys.add(key)
            tier = 0 if _SITE_OPERATOR_RE.match(rebuilt) else 1
            items.append((pos, (rebuilt,), tier, 1))
            continue

        cleaned_site = tok.rstrip(",;!?")
        if _SITE_OPERATOR_RE.match(cleaned_site):
            key = cleaned_site.lower()
            if key not in seen_keys:
                seen_keys.add(key)
                items.append((pos, (cleaned_site,), 0, 1))
            continue

        cleaned = tok.strip(',;:!?()[]{}"')
        if not cleaned or not any(ch.isalnum() for ch in cleaned):
            continue
        key = cleaned.lower()

        if key in _RELAX_NEGATION_WORDS:
            j = i
            while j < len(raw_tokens):
                probe_raw = raw_tokens[j]
                if _QUOTED_TOKEN_RE.match(probe_raw) or _SITE_OPERATOR_RE.match(probe_raw.rstrip(",;!?")):
                    break
                probe_clean = probe_raw.strip(',;:!?()[]{}"')
                if not probe_clean or probe_clean.lower() in _RELAX_ARTICLES:
                    j += 1
                    continue
                break
            target_tok = None
            if j < len(raw_tokens):
                nxt = raw_tokens[j]
                if _QUOTED_TOKEN_RE.match(nxt) and not _SITE_OPERATOR_RE.match(nxt):
                    target_tok = _clean_quoted_token(nxt)
                elif not _SITE_OPERATOR_RE.match(nxt.rstrip(",;!?")):
                    cand = nxt.strip(',;:!?()[]{}"')
                    if cand and any(ch.isalnum() for ch in cand) and cand.lower() not in _RELAX_STOP_WORDS:
                        target_tok = cand
            if target_tok:
                pair_key = f"{key} {target_tok.lower()}"
                i = j + 1
                if pair_key not in seen_keys:
                    seen_keys.add(pair_key)
                    seen_keys.add(target_tok.lower())
                    items.append((pos, (cleaned, target_tok), 3, 2))
                continue

        if key in _RELAX_STOP_WORDS or key in seen_keys:
            continue
        seen_keys.add(key)
        if _YEAR_TOKEN_RE.match(cleaned):
            items.append((pos, (cleaned,), 2, 1))
        elif cleaned.startswith("-") and len(cleaned) > 1:
            items.append((pos, (cleaned,), 3, 1))
        else:
            items.append((pos, (cleaned,), 4, 1))

    if not items:
        return None

    chosen_indices = set()
    slots_left = _RELAX_MAX_TOKENS
    for tier in (0, 1, 2, 3, 4):
        if slots_left <= 0:
            break
        tier_indices = [idx for idx, it in enumerate(items) if it[2] == tier]
        # Prefer trailing years (e.g. "... 2026") over earlier years when multiple years appear.
        if tier == 2:
            tier_indices.reverse()
        for idx in tier_indices:
            cost = items[idx][3]
            if cost <= slots_left:
                chosen_indices.add(idx)
                slots_left -= cost
                if slots_left <= 0:
                    break

    relaxed_tokens = []
    for idx in sorted(chosen_indices):
        relaxed_tokens.extend(items[idx][1])
    if not relaxed_tokens:
        return None
    relaxed = " ".join(relaxed_tokens)
    if relaxed.lower() == normalized_original.lower():
        return None
    return relaxed


def _redact_error_text(value, extra_secrets=()):
    text = str(value or "")
    if not text:
        return ""
    text = _URL_USERINFO_RE.sub(r"\1[REDACTED]@", text)
    text = _AUTH_HEADER_RE.sub(lambda m: f"{m.group(1) or m.group(2)} [REDACTED]", text)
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
    if is_sponsored_ad_url(url):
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


def _collect_normalized_results(
    result_lists,
    max_results,
    stats=None,
    *,
    prioritize_substantive=False,
    clean_concatenated=False,
):
    """Normalize, deduplicate, and optionally rank/clean search result batches."""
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
            if prioritize_substantive and _is_junk_stub_result(norm):
                stubs.append(norm)
            else:
                primary.append(norm)
                if not prioritize_substantive and len(primary) >= max_results:
                    break
        if not prioritize_substantive and len(primary) >= max_results:
            break
    ordered = (primary + stubs)[:max_results] if prioritize_substantive else primary[:max_results]
    if clean_concatenated:
        ordered = clean_concatenated_results(ordered)
    return ordered


def finalize_results(raw_items, max_results, stats=None, *, clean_concatenated=False):
    return _collect_normalized_results(
        [raw_items],
        max_results,
        stats=stats,
        prioritize_substantive=False,
        clean_concatenated=clean_concatenated,
    )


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
    return _collect_normalized_results(
        result_lists,
        max_results,
        stats=stats,
        prioritize_substantive=True,
        clean_concatenated=False,
    )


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
        filtered = [b for b in PREFERRED_DDGS_BACKENDS if b in available]
        if filtered:
            return filtered
        return ["auto"]
    return list(PREFERRED_DDGS_BACKENDS)


_PACING_GAP_SECS = 0.85
_PACING_COOLDOWN_SECS = 45.0


def _pacing_state_path():
    uid = os.getuid() if hasattr(os, "getuid") else "user"
    return os.path.join(tempfile.gettempdir(), f"ai-personas-web-search-pacing-{uid}.json")


def _pacing_update(mutator):
    """Fail-open, flock-guarded, symlink-safe update of per-backend timestamps (no queries stored)."""
    path = _pacing_state_path()
    flags = os.O_RDWR | os.O_CREAT | getattr(os, "O_NOFOLLOW", 0)
    fd = None
    try:
        fd = os.open(path, flags, 0o600)
        if fcntl is not None:
            fcntl.flock(fd, fcntl.LOCK_EX)
        with os.fdopen(fd, "r+", encoding="utf-8") as fh:
            fd = None
            raw = fh.read(32768)
            try:
                state = json.loads(raw) if raw.strip() else {}
                if not isinstance(state, dict):
                    state = {}
            except Exception:
                state = {}
            now = time.time()
            # Prune stale entries older than 5 minutes.
            state = {
                k: v for k, v in state.items()
                if isinstance(v, dict)
                and max(float(v.get("next_at", 0.0)), float(v.get("cooldown_until", 0.0))) > now - 300.0
            }
            result = mutator(state, now)
            fh.seek(0)
            fh.truncate()
            fh.write(json.dumps(state, separators=(",", ":")))
            fh.flush()
            return result
    except Exception:
        if fd is not None:
            try:
                os.close(fd)
            except Exception:
                pass
        return None


def _pacing_read_state():
    """Fail-open, shared-lock, symlink-safe read of pacing state without mutating the file."""
    path = _pacing_state_path()
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    fd = None
    try:
        fd = os.open(path, flags)
        if fcntl is not None:
            fcntl.flock(fd, fcntl.LOCK_SH)
        with os.fdopen(fd, "r", encoding="utf-8") as fh:
            fd = None
            raw = fh.read(32768)
            state = json.loads(raw) if raw.strip() else {}
            return state if isinstance(state, dict) else {}
    except FileNotFoundError:
        return {}
    except Exception:
        if fd is not None:
            try:
                os.close(fd)
            except Exception:
                pass
        return {}


def _pacing_order_backends(backends):
    """Move recently rate-limited backends to the back without dropping them completely."""
    state = _pacing_read_state()
    if not state:
        return list(backends)
    now = time.time()
    cooled = {
        k for k, v in state.items()
        if isinstance(v, dict) and float(v.get("cooldown_until", 0.0)) > now
    }
    if not cooled:
        return list(backends)
    return [b for b in backends if b not in cooled] + [b for b in backends if b in cooled]


def _pacing_acquire_slot(backend, deadline):
    """Reserve a staggered slot for `backend` across parallel workers; sleep politely within budget."""
    def _reserve(state, now):
        entry = state.get(backend) if isinstance(state.get(backend), dict) else {}
        next_at = float(entry.get("next_at", 0.0))
        wait = max(0.0, next_at - now)
        slot_start = max(now, next_at)
        entry["next_at"] = slot_start + _PACING_GAP_SECS + random.uniform(-0.15, 0.25)
        state[backend] = entry
        return wait
    wait = _pacing_update(_reserve) or 0.0
    if wait > 0.0 and deadline is not None:
        max_sleep = max(0.0, (deadline - time.monotonic()) - 4.0)
        actual = min(wait, 2.5, max_sleep)
        if actual > 0.05:
            time.sleep(actual)


def _pacing_record_cooldown(backend, secs=_PACING_COOLDOWN_SECS):
    def _mark(state, now):
        entry = state.get(backend) if isinstance(state.get(backend), dict) else {}
        entry["cooldown_until"] = max(float(entry.get("cooldown_until", 0.0)), now + secs)
        state[backend] = entry
    _pacing_update(_mark)


_REGION_ALIASES = {
    "global": "wt-wt",
    "world": "wt-wt",
    "worldwide": "wt-wt",
    "any": "wt-wt",
    "all": "wt-wt",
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


def _region_ignored_by_worldwide_engine(region):
    """Return True if a requested region cannot be satisfied by a worldwide-only engine."""
    if not _has_requested_filter(region):
        return False
    return (not _is_recognized_region(region)) or normalize_ddgs_region(region) != "wt-wt"


def _make_ddgs_client(ddgs_cls, timeout):
    try:
        return ddgs_cls(timeout=timeout)
    except TypeError as exc:
        if "timeout" in str(exc) or "unexpected keyword argument" in str(exc) or "positional argument" in str(exc):
            return ddgs_cls()
        raise


def _filter_supported_text_kwargs(text_fn, kwargs):
    """Drop only kwargs not accepted by text_fn's signature (preserving timeout, backend, region, timelimit)."""
    try:
        sig = inspect.signature(text_fn)
    except (ValueError, TypeError):
        return dict(kwargs), []
    params = sig.parameters
    if any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params.values()):
        return dict(kwargs), []
    supported = {}
    dropped = []
    for k, v in kwargs.items():
        param = params.get(k)
        if param is not None and param.kind in (
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
            inspect.Parameter.KEYWORD_ONLY,
        ):
            supported[k] = v
        else:
            dropped.append(k)
    return supported, dropped


def _call_ddgs_text(ddgs_cls, query, kwargs, timeout, region_requested, timelimit_requested, backend_ignored):
    """Invoke DDGS.text while preserving timeout/backend/region/timelimit; strip only truly unsupported kwargs."""
    with _make_ddgs_client(ddgs_cls, timeout) as client:
        call_kwargs, dropped = _filter_supported_text_kwargs(client.text, kwargs)
        for key in dropped:
            if key == "region" and region_requested and "region" not in backend_ignored:
                backend_ignored.append("region")
            elif key == "timelimit" and timelimit_requested and "timelimit" not in backend_ignored:
                backend_ignored.append("timelimit")

        # Progressive retry ONLY when Python reports a specific unexpected keyword argument.
        for _ in range(len(call_kwargs) + 1):
            try:
                return list(client.text(query, **call_kwargs) or [])
            except TypeError as exc:
                m = _UNEXPECTED_KWARG_RE.search(str(exc))
                if not m:
                    # Internal parser/engine TypeError — do NOT strip filters/backend/timeout; propagate as backend error.
                    raise
                bad_key = m.group(1)
                if bad_key not in call_kwargs or bad_key == "max_results":
                    raise
                call_kwargs.pop(bad_key, None)
                if bad_key == "region" and region_requested and "region" not in backend_ignored:
                    backend_ignored.append("region")
                elif bad_key == "timelimit" and timelimit_requested and "timelimit" not in backend_ignored:
                    backend_ignored.append("timelimit")
        raise TypeError("DDGS.text rejected all optional keyword arguments")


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

    real_ddgs_pkg = getattr(ddgs_cls, "__module__", "").startswith(("ddgs", "duckduckgo_search"))
    norm_region = normalize_ddgs_region(region)
    norm_timelimit = normalize_timelimit(timelimit)
    region_requested = _has_requested_filter(region)
    timelimit_requested = _has_requested_filter(timelimit)
    region_unrecognized = region_requested and not _is_recognized_region(region)
    backends = resolve_ddgs_backends(pkg_name)
    if real_ddgs_pkg:
        backends = _pacing_order_backends(backends)
    backend_errors = []
    bot_challenge_detected = False
    last_was_bot = False
    collected_batches = []
    contributing_engines = []
    contributing_ignored = []
    clean_zero_engines: list[str] = []
    clean_zero_ignored_sets: list[set[str]] = []
    budget_exhausted = False
    attempted_backends: set[str] = set()
    seen_urls = set()
    stats = {"dropped_overlong_urls": 0}
    for idx, backend in enumerate(backends):
        remaining = deadline - time.monotonic()
        if remaining <= 1.0:
            budget_exhausted = True
            backend_errors.append("time budget exhausted")
            break
        if idx > 0 and real_ddgs_pkg and remaining >= 4.0:
            delay = random.uniform(0.6, 1.2) if last_was_bot else random.uniform(0.25, 0.65)
            actual_delay = min(delay, max(0.0, remaining - 3.0))
            if actual_delay > 0.05:
                time.sleep(actual_delay)
        if real_ddgs_pkg:
            _pacing_acquire_slot(backend, deadline)
        remaining = deadline - time.monotonic()
        if remaining <= 1.0:
            budget_exhausted = True
            backend_errors.append("time budget exhausted")
            break
        per_backend_timeout = max(2, min(6, int(remaining / max(1, min(2, len(backends) - idx)))))
        attempted_backends.add(backend)
        kwargs = {"max_results": max_results}
        backend_ignored = []
        # Only duckduckgo accepts "wt-wt"; Startpage/Mojeek/Wikipedia/Brave fail on "wt_WT"/"wt.wikipedia.org".
        # A recognized worldwide alias ("wt-wt", "global", "remote", etc.) requests no country bias,
        # so omitting `region` on non-duckduckgo backends must NOT report `region` as an ignored filter.
        if norm_region and (norm_region != "wt-wt" or backend == "duckduckgo"):
            kwargs["region"] = norm_region
        if region_unrecognized:
            backend_ignored.append("region")
        if norm_timelimit:
            kwargs["timelimit"] = norm_timelimit
            # Mojeek ignores `timelimit` in ddgs 9.x.
            if pkg_name == "ddgs" and backend == "mojeek":
                backend_ignored.append("timelimit")
        elif timelimit_requested:
            backend_ignored.append("timelimit")
        if pkg_name == "ddgs":
            kwargs["backend"] = backend
        try:
            raw = _call_ddgs_text(
                ddgs_cls,
                query,
                kwargs,
                per_backend_timeout,
                region_requested,
                timelimit_requested,
                backend_ignored,
            )
            last_was_bot = False
        except Exception as exc:
            exc_msg = str(exc or "").strip().lower()
            if exc_msg in ("no results found.", "no results found"):
                raw = []
                last_was_bot = False
            else:
                backend_errors.append(f"{backend}: {_redact_error_text(exc)}")
                last_was_bot = is_bot_challenge_error(exc)
                if last_was_bot:
                    bot_challenge_detected = True
                    if real_ddgs_pkg:
                        _pacing_record_cooldown(backend)
                continue

        results = finalize_results(
            raw,
            max_results,
            stats=stats,
            clean_concatenated=(pkg_name == "ddgs" and backend == "yahoo"),
        )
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
        else:
            engine_label = f"{pkg_name}:{backend}"
            if engine_label not in clean_zero_engines:
                clean_zero_engines.append(engine_label)
                clean_zero_ignored_sets.append(set(backend_ignored))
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
    min_confirming = min(2, len(backends))
    exhausted_before_second = budget_exhausted and len(attempted_backends) < min_confirming
    if (
        not bot_challenge_detected
        and clean_zero_engines
        and not exhausted_before_second
        and (not backend_errors or len(clean_zero_engines) >= min_confirming)
    ):
        clean_zero_ignored = (
            sorted(set.intersection(*clean_zero_ignored_sets))
            if clean_zero_ignored_sets
            else []
        )
        return {
            "success": True,
            "engine": "+".join(clean_zero_engines),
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


_DDG_AD_ROW_CLASSES = frozenset({
    "result-sponsored",
    "result--ad",
    "result-ad",
    "sponsored",
    "ad_link",
})
_DDG_AD_BADGE_CLASSES = frozenset({"badge--ad", "ad-badge", "result--ad__badge"})


def decode_ddg_href(href):
    href = html_mod.unescape(str(href or "")).strip()
    if href.startswith("//"):
        href = "https:" + href
    elif href.startswith("/"):
        href = "https://duckduckgo.com" + href
    parsed = urllib.parse.urlsplit(href)
    host = (parsed.hostname or "").lower().rstrip(".")
    if (host == "duckduckgo.com" or host.endswith(".duckduckgo.com")) and parsed.path.startswith("/l/"):
        qs = urllib.parse.parse_qs(parsed.query)
        if "uddg" in qs and qs["uddg"]:
            return qs["uddg"][0]
    return href


def is_sponsored_ad_url(raw_href):
    """Detect sponsored ad/click-tracker URLs (DuckDuckGo y.js, Bing aclick, Google aclk)."""
    raw_str = str(raw_href or "").strip()
    if not raw_str:
        return False
    decoded = decode_ddg_href(raw_str)
    for candidate in (raw_str, decoded):
        cand = html_mod.unescape(str(candidate or "")).strip()
        if cand.startswith("//"):
            cand = "https:" + cand
        elif cand.startswith("/"):
            cand = "https://duckduckgo.com" + cand
        try:
            parsed = urllib.parse.urlsplit(cand)
        except Exception:
            continue
        host = (parsed.hostname or "").lower().rstrip(".")
        path = (parsed.path or "").lower()
        if host == "duckduckgo.com" or host.endswith(".duckduckgo.com"):
            if path == "/y.js" or path.startswith("/y.js/"):
                return True
            qs = urllib.parse.parse_qs(parsed.query)
            if "ad_domain" in qs or "ad_provider" in qs:
                return True
        if (host == "bing.com" or host.endswith(".bing.com")) and path.startswith("/aclick"):
            return True
        if host == "googleadservices.com" or host.endswith(".googleadservices.com"):
            return True
        if (host == "google.com" or host.endswith(".google.com")) and path.startswith("/aclk"):
            return True
    return False


class DdgLiteParser(HTMLParser):
    """Parse DuckDuckGo Lite HTML regardless of attribute order, filtering sponsored ads cleanly."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.entries = []
        self._in_link = False
        self._in_ad_link = False
        self._link_href = None
        self._title_parts = []
        self._in_snippet = False
        self._snippet_tag = None
        self._snippet_depth = 0
        self._snippet_parts = []
        self._in_ad_container = False
        self._ad_container_tag = None
        self._ad_container_depth = 0
        self._last_entry_was_ad = False

    def _finish_link(self):
        if self._in_link and self._link_href:
            title = _WHITESPACE_RE.sub(" ", "".join(self._title_parts)).strip()
            self.entries.append({
                "href": self._link_href,
                "title": title,
                "snippet": "",
            })
        self._in_link = False
        self._in_ad_link = False
        self._link_href = None
        self._title_parts = []

    def handle_starttag(self, tag, attrs):
        t = tag.lower()
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        classes = attr_map.get("class", "").split()
        class_set = set(classes)

        if self._in_ad_container:
            if t == self._ad_container_tag:
                self._ad_container_depth += 1
        elif (class_set & _DDG_AD_ROW_CLASSES) or any(c.startswith("result--ad") for c in classes):
            self._in_ad_container = True
            self._ad_container_tag = t
            self._ad_container_depth = 1

        # If a sponsored badge appears on a result row whose link wasn't caught by URL/row class,
        # drop only that entry (never pop an earlier organic entry if an ad was already skipped).
        if class_set & _DDG_AD_BADGE_CLASSES:
            if not self._last_entry_was_ad and self.entries:
                self.entries.pop()
                self._last_entry_was_ad = True

        if t == "a" and "result-link" in class_set:
            if self._in_link:
                self._finish_link()
            href = attr_map.get("href", "").strip()
            if href:
                if self._in_ad_container or is_sponsored_ad_url(href):
                    self._in_ad_link = True
                    self._last_entry_was_ad = True
                else:
                    self._in_link = True
                    self._in_ad_link = False
                    self._last_entry_was_ad = False
                    self._link_href = href
                    self._title_parts = []
            return

        if self._in_ad_link:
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

        if "result-snippet" in class_set:
            if self._last_entry_was_ad:
                # Discard ad snippet so it never attaches to a prior organic entry.
                return
            self._in_snippet = True
            self._snippet_tag = t
            self._snippet_depth = 1
            self._snippet_parts = []

    def handle_endtag(self, tag):
        t = tag.lower()
        if self._in_ad_container and t == self._ad_container_tag:
            self._ad_container_depth -= 1
            if self._ad_container_depth <= 0:
                self._in_ad_container = False
                self._ad_container_tag = None
                self._ad_container_depth = 0

        if self._in_ad_link and t == "a":
            self._in_ad_link = False
            return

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
        if self._in_ad_link:
            return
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



def _env_ssl_context():
    import ssl as _ssl
    for var in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"):
        val = (os.environ.get(var) or "").strip()
        if val and os.path.isfile(val):
            try:
                return _ssl.create_default_context(cafile=val)
            except Exception:
                pass
    return _ssl.create_default_context()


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
        "Referer": "https://lite.duckduckgo.com/",
    }
    opener = urllib.request.build_opener(_NoRedirectHandler(), urllib.request.HTTPSHandler(context=_env_ssl_context()))
    status = 200
    body = ""
    for attempt in range(2):
        current_url = "https://lite.duckduckgo.com/lite/"
        current_method = "POST"
        current_data = data
        visited = {current_url}
        retry_transient = False
        try:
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

                    if status in (502, 503, 504) and attempt == 0:
                        rem_retry = (deadline - time.monotonic()) if deadline is not None else 15.0
                        if rem_retry >= 7.0:
                            retry_transient = True
                            break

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
            if status in (502, 503, 504) and attempt == 0:
                rem_retry = (deadline - time.monotonic()) if deadline is not None else 15.0
                if rem_retry >= 7.0:
                    time.sleep(random.uniform(0.7, 1.3))
                    continue
            err_lower = err_body.lower()
            bot_hit = status in (202, 403, 429) or any(m in err_lower for m in BOT_MARKERS)
            if bot_hit:
                _pacing_record_cooldown("duckduckgo")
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
        if retry_transient:
            time.sleep(random.uniform(0.7, 1.3))
            continue
        break

    lower = body.lower()
    if status in (202, 403, 429) or any(m in lower for m in BOT_MARKERS):
        _pacing_record_cooldown("duckduckgo")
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


def _parse_retry_after_secs(headers):
    if headers is None or not hasattr(headers, "get"):
        return None
    raw = headers.get("Retry-After") or headers.get("retry-after")
    if raw is None:
        return None
    try:
        val = float(str(raw).strip())
        if val >= 0.0:
            return val
    except ValueError:
        return None
    return None


def _compute_api_retry_wait(resp_headers, deadline):
    rem = (deadline - time.monotonic()) if deadline is not None else 12.0
    max_wait = min(4.0, rem - 3.0)
    if max_wait <= 0.0:
        return None
    retry_after = _parse_retry_after_secs(resp_headers)
    if retry_after is not None:
        if retry_after > max_wait:
            return None
        return min(max_wait, retry_after + random.uniform(0.1, 0.4))
    return min(max_wait, random.uniform(0.5, 1.2))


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

    opener = urllib.request.build_opener(_NoRedirectHandler(), urllib.request.HTTPSHandler(context=_env_ssl_context()))
    initial_data = (
        json.dumps(json_body, ensure_ascii=False).encode("utf-8")
        if json_body is not None
        else None
    )
    initial_headers = {
        "User-Agent": USER_AGENT,
        "Accept": "application/json",
        "Accept-Encoding": "gzip, deflate",
    }
    if headers:
        initial_headers.update(headers)

    for attempt in range(2):
        current_url = url
        current_method = method
        current_data = initial_data
        visited = {current_url}
        req_base_headers = dict(initial_headers)
        retry_sleep = None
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

                    if status in (429, 502, 503, 504) and attempt == 0:
                        wait_s = _compute_api_retry_wait(resp_headers, deadline)
                        if wait_s is not None:
                            retry_sleep = wait_s
                            break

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
            else:
                return None, 0, False, f"{engine_label}: exceeded max redirects"
        except urllib.error.HTTPError as exc:
            status = int(getattr(exc, "code", 0) or 0)
            err_headers = getattr(exc, "headers", None)
            try:
                exc.close()
            except Exception:
                pass
            if status in (429, 502, 503, 504) and attempt == 0:
                wait_s = _compute_api_retry_wait(err_headers, deadline)
                if wait_s is not None:
                    time.sleep(wait_s)
                    continue
            bot_hit = status in (403, 429)
            return None, status, bot_hit, f"{engine_label}: HTTP {status}"
        except Exception as exc:
            return (
                None,
                0,
                is_bot_challenge_error(exc),
                f"{engine_label}: {type(exc).__name__}: {_redact_error_text(exc, secret_values)}",
            )
        if retry_sleep is not None:
            time.sleep(retry_sleep)
            continue
        break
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
    if _region_ignored_by_worldwide_engine(region):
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
    if _region_ignored_by_worldwide_engine(region):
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
    if _region_ignored_by_worldwide_engine(region):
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
    if _region_ignored_by_worldwide_engine(region):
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


def _execute_search_pass(
    query,
    max_results,
    region,
    timelimit,
    total_deadline,
    api_budget=API_TIME_BUDGET_SECS,
):
    pass_started = time.monotonic()
    api_deadline = min(total_deadline, pass_started + api_budget)

    errors = []
    bot_challenge = False
    last_engine = "none"
    zero_result_engine = None

    api_res, api_errors, api_bot, api_engine, api_zero_engine = search_configured_apis(
        query, max_results, region, timelimit, deadline=api_deadline
    )
    if api_engine:
        last_engine = api_engine
    if api_zero_engine:
        zero_result_engine = api_zero_engine
    if api_res is not None:
        return api_res
    if api_bot:
        bot_challenge = True
    errors.extend(api_errors)

    # Anchor ddgs_deadline to remaining budget AFTER API adapters, keeping a bounded
    # tail reserve for DuckDuckGo Lite fallback.
    now_after_apis = time.monotonic()
    rem_total = max(0.0, total_deadline - now_after_apis)
    lite_reserve = min(DDG_LITE_RESERVE_SECS, rem_total * 0.30)
    ddgs_budget = min(DDGS_TIME_BUDGET_SECS, max(0.0, rem_total - lite_reserve))
    ddgs_deadline = now_after_apis + ddgs_budget

    partial_results = []
    partial_engine = None
    partial_dropped_urls = 0
    partial_ignored_filters = []
    zero_dropped_urls = 0
    zero_ignored_filters = []
    ddgs_installed = False
    try:
        res = search_ddgs(query, max_results, region, timelimit, deadline=ddgs_deadline)
        if res is not None:
            ddgs_installed = True
            last_engine = res.get("engine") or last_engine
            ddgs_results = res.get("results") or []
            if res.get("success") and _has_strong_results(ddgs_results, max_results):
                return res
            if ddgs_results:
                partial_results = ddgs_results
                partial_engine = res.get("engine") or "ddgs"
                partial_dropped_urls = int(res.get("dropped_overlong_urls") or 0)
                partial_ignored_filters = list(res.get("ignored_filters") or [])
            elif res.get("success") and not res.get("bot_challenge_detected"):
                # Clean zero results across ddgs backends — return cleanly instead of
                # triggering DuckDuckGo Lite HTTP 202 anti-bot challenges.
                return res
            elif res.get("success") and zero_result_engine is None:
                zero_result_engine = res.get("engine") or "ddgs"
                zero_dropped_urls = int(res.get("dropped_overlong_urls") or 0)
                zero_ignored_filters = list(res.get("ignored_filters") or [])
            if res.get("bot_challenge_detected"):
                bot_challenge = True
            if res.get("error"):
                errors.append(_redact_error_text(res["error"]))
    except Exception as exc:
        ddgs_installed = True
        if is_bot_challenge_error(exc):
            bot_challenge = True
        errors.append(f"ddgs: {type(exc).__name__}: {_redact_error_text(exc)}")

    if bot_challenge and (total_deadline - time.monotonic()) >= 5.0:
        time.sleep(random.uniform(0.8, 1.5))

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
                return {
                    "success": True,
                    "engine": engine_name,
                    "results": merged,
                    "bot_challenge_detected": False,
                    "dropped_overlong_urls": combined_dropped,
                    "ignored_filters": combined_ignored,
                }
            return res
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
        return {
            "success": True,
            "engine": partial_engine or last_engine,
            "results": partial_results,
            "bot_challenge_detected": bot_challenge,
            "dropped_overlong_urls": partial_dropped_urls,
            "ignored_filters": partial_ignored_filters,
        }

    if zero_result_engine is not None and not bot_challenge:
        return {
            "success": True,
            "engine": zero_result_engine,
            "results": [],
            "bot_challenge_detected": False,
            "dropped_overlong_urls": zero_dropped_urls,
            "ignored_filters": zero_ignored_filters,
        }

    if bot_challenge:
        return {
            "success": False,
            "engine": last_engine,
            "results": [],
            "bot_challenge_detected": True,
            "dropped_overlong_urls": 0,
            "ignored_filters": [],
            "error": _redact_error_text("; ".join(errors)) or "Search engine returned an anti-bot or rate-limit challenge",
        }

    base_err = _redact_error_text("; ".join(errors)) or "Web search failed without returning results"
    if not ddgs_installed:
        base_err += (
            " (Install `ddgs` in the host Python environment outside the workspace, "
            "for example `pip install --user ddgs`, or configure a search API key such as "
            "`BRAVE_API_KEY`, `TAVILY_API_KEY`, `SERPER_API_KEY`, `EXA_API_KEY`, `KAGI_API_KEY`, or `SEARXNG_URL`.)"
        )
    return {
        "success": False,
        "engine": last_engine if ddgs_installed else "none",
        "results": [],
        "bot_challenge_detected": False,
        "dropped_overlong_urls": 0,
        "ignored_filters": [],
        "error": base_err,
    }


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

    primary_payload = _execute_search_pass(
        query,
        max_results,
        region,
        timelimit,
        total_deadline=total_deadline,
        api_budget=API_TIME_BUDGET_SECS,
    )
    if primary_payload.get("results"):
        print(json.dumps(primary_payload, ensure_ascii=False))
        return 0

    remaining_budget = total_deadline - time.monotonic()
    if (
        primary_payload.get("success") is True
        and not primary_payload.get("bot_challenge_detected")
        and remaining_budget >= RELAX_FALLBACK_MIN_BUDGET_SECS
    ):
        relaxed = _relax_verbose_query(query)
        if relaxed is not None:
            relaxed_api_budget = min(API_TIME_BUDGET_SECS, remaining_budget * 0.5)
            relaxed_payload = _execute_search_pass(
                relaxed,
                max_results,
                region,
                timelimit,
                total_deadline=total_deadline,
                api_budget=relaxed_api_budget,
            )
            relaxed_results = relaxed_payload.get("results") or []
            if relaxed_results:
                response = dict(relaxed_payload)
                response["success"] = True
                response["results"] = relaxed_results
                response["engine"] = relaxed_payload.get("engine") or "none"
                response["relaxed_query"] = relaxed
                response["original_query"] = query
                print(json.dumps(response, ensure_ascii=False))
                return 0
            primary_payload = dict(primary_payload)
            primary_payload["relaxed_query_attempted"] = relaxed

    print(json.dumps(primary_payload, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
