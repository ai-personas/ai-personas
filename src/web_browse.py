"""General-purpose headless browser worker for AI Personas (stdin JSON -> stdout JSON)."""

import asyncio
import base64
import codecs
from collections import OrderedDict
from concurrent.futures import Future as _ConcurrentFuture
import http.client
from html.parser import HTMLParser
import ipaddress
import json
import os
import queue
import re
import select
import shutil
import signal
import socket
import ssl
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

# Prevent cwd or the temp script directory from shadowing installed browser packages.
_SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path = [p for p in sys.path if p not in ("", _SCRIPT_DIR)]


DEFAULT_CHROME_VERSION = "136.0.0.0"
_CHROME_VER_RE = re.compile(r"(\d+\.\d+\.\d+\.\d+)")


def _platform_ua_token():
    if sys.platform == "darwin":
        return "Macintosh; Intel Mac OS X 10_15_7"
    if os.name == "nt" or sys.platform.startswith("win"):
        return "Windows NT 10.0; Win64; x64"
    return "X11; Linux x86_64"


def build_user_agent(browser_version=None):
    ver = DEFAULT_CHROME_VERSION
    if browser_version:
        m = _CHROME_VER_RE.search(str(browser_version))
        if m:
            ver = m.group(1)
    return (
        f"Mozilla/5.0 ({_platform_ua_token()}) AppleWebKit/537.36 "
        f"(KHTML, like Gecko) Chrome/{ver} Safari/537.36"
    )


USER_AGENT = build_user_agent()

ACCEPT_HEADER = (
    "text/html,application/xhtml+xml,application/xml;q=0.9,text/plain;q=0.8,*/*;q=0.7"
)
ACCEPT_ENCODING = "gzip, deflate"

_TITLE_BOT_CHALLENGE_PATTERNS = (
    "just a moment...",
    "attention required! | cloudflare",
    "access denied | cloudflare",
    "checking your browser before accessing",
    "verify you are human",
    "please complete the security check",
)

BOT_CHALLENGE_PATTERNS = (
    "verify you are human",
    "just a moment...",
    "attention required! | cloudflare",
    "checking your browser before accessing",
    "cf-turnstile",
    "g-recaptcha",
    "h-captcha",
    "please complete the security check",
    "are you a robot",
    "access denied | cloudflare",
)

LOGIN_URL_MARKERS = (
    "/login",
    "/signin",
    "/sign-in",
    "/oauth",
    "/oauth2",
    "/sso",
    "/auth",
    "/authwall",
    "/uas/login",
    "/accounts/login",
    "/account/login",
    "/checkpoint",
    "/session/new",
)

LOGIN_URL_SEGMENTS = frozenset({
    "login",
    "signin",
    "sign-in",
    "oauth",
    "oauth2",
    "sso",
    "auth",
    "authwall",
    "checkpoint",
})

_STRONG_LOGIN_GATE_PATTERNS = (
    "enter your password",
    "forgot password",
    "forgot your password",
    "members only",
    "authentication required",
    "please sign in",
    "please log in",
    "sign in to continue",
    "log in to continue",
    "sign in to your account",
    "log in to your account",
    "sign in to view",
    "log in to view",
    "sign in to apply",
    "log in to apply",
    "sign in with",
    "log in with",
    "continue with google",
    "continue with apple",
    "continue with email",
    "continue with microsoft",
    "use your google account",
    "use your microsoft account",
    "send magic link",
    "send login link",
    "send sign-in link",
)

_WEAK_LOGIN_GATE_PATTERNS = (
    "sign in",
    "log in",
    "login",
    "signin",
    "enter your email",
    "email or phone",
    "create an account",
)

LOGIN_GATE_PATTERNS = _WEAK_LOGIN_GATE_PATTERNS + _STRONG_LOGIN_GATE_PATTERNS

_AUTH_403_PATTERNS = (
    "unauthorized",
    "not authorized",
    "not authenticated",
    "login required",
    "sign in required",
    "account required",
    "subscription required",
    "subscriber only",
    "must be logged in",
    "must be signed in",
    "please authenticate",
    "session expired",
)

EMPTY_SHELL_PATTERNS = (
    "enable javascript",
    "you need to enable javascript",
    "javascript is required",
    "javascript must be enabled",
    "requires javascript to run",
    "please enable javascript",
    "please turn on javascript",
    "browser does not support javascript",
)

_AD_IFRAME_HOSTS = frozenset({
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "adservice.google.com",
    "adnxs.com",
    "amazon-adsystem.com",
    "criteo.com",
    "criteo.net",
    "taboola.com",
    "outbrain.com",
    "pubmatic.com",
    "rubiconproject.com",
    "openx.net",
    "casalemedia.com",
    "adsafeprotected.com",
    "moatads.com",
    "scorecardresearch.com",
    "quantserve.com",
    "googletagmanager.com",
    "google-analytics.com",
    "analytics.google.com",
    "hotjar.com",
    "clarity.ms",
    "cookiebot.com",
    "onetrust.com",
    "cookielaw.org",
    "trustarc.com",
    "consensu.org",
    "consentmanager.net",
    "recaptcha.net",
    "hcaptcha.com",
    "challenges.cloudflare.com",
    "bat.bing.com",
    "advertising.com",
    "ads.yahoo.com",
    "ads.linkedin.com",
    "snap.licdn.com",
    "connect.facebook.net",
})

_AD_IFRAME_PATH_MARKERS = (
    "/pagead/",
    "/safeframe/",
    "/google_ads_iframe",
    "/recaptcha/",
    "/hcaptcha/",
    "/aclk?",
    "/beacon",
    "/pixel",
    "/tr?",
)

MAX_TEXT_CHARS = 512_000
MAX_LINKS = 400
MAX_LINK_TEXT_CHARS = 140
MAX_LINK_HREF_CHARS = 2048
MAX_IFRAMES = 12
IFRAME_EXTRACT_TIMEOUT_MS = 1500
MAX_DOWNLOAD_BYTES = 8 * 1024 * 1024
MAX_DECOMPRESSED_BYTES = 16 * 1024 * 1024
DECOMPRESS_CHUNK_BYTES = 64 * 1024
MAX_HTTP_REDIRECTS = 10
MAX_CONTENT_ENCODINGS = 3
DAEMON_MAX_CONTEXTS = 50
DAEMON_IDLE_TIMEOUT_SECS = 300.0
DAEMON_PROCESS_IDLE_EXIT_SECS = 360.0
DAEMON_MAX_LINE_BYTES = 2 * 1024 * 1024

_DNS_CACHE_MAX_ENTRIES = 2048
_DNS_CACHE_OK_TTL_SECS = 60.0
_DNS_CACHE_ERR_TTL_SECS = 5.0
_DNS_CACHE = OrderedDict()
_DNS_CACHE_LOCK = threading.Lock()
_DNS_INFLIGHT = {}
_DNS_POOL_MAX_WORKERS = 8


class _DaemonDnsPool:
    """Bounded daemon-thread pool for non-blocking getaddrinfo() that never hangs process exit."""

    def __init__(self, max_workers=_DNS_POOL_MAX_WORKERS):
        self._max_workers = max_workers
        self._queue = queue.Queue()
        self._lock = threading.Lock()
        self._workers = 0

    def _worker_loop(self):
        while True:
            fut, fn, args = self._queue.get()
            if fut.set_running_or_notify_cancel():
                try:
                    res = fn(*args)
                except BaseException as exc:
                    fut.set_exception(exc)
                else:
                    fut.set_result(res)

    def submit(self, fn, *args):
        fut = _ConcurrentFuture()
        self._queue.put((fut, fn, args))
        with self._lock:
            if self._workers < self._max_workers:
                self._workers += 1
                t = threading.Thread(
                    target=self._worker_loop,
                    name=f"web-browse-dns-{self._workers}",
                    daemon=True,
                )
                t.start()
        return fut


_DNS_POOL = _DaemonDnsPool()

# Precompiled module-level regex patterns.
_HORIZONTAL_SPACE_RE = re.compile(r"[ \t]+")
_WHITESPACE_RE = re.compile(r"\s+")
_CHARSET_HEADER_RE = re.compile(r"charset\s*=\s*['\"]?([A-Za-z0-9._-]+)", re.IGNORECASE)
_META_CHARSET_RE = re.compile(
    rb"<meta\b[^>]*?\bcharset\s*=\s*['\"]?\s*([A-Za-z0-9._-]+)",
    re.IGNORECASE,
)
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
_LOGIN_GATE_RE = re.compile(
    r"\b(?:" + "|".join(re.escape(p) for p in LOGIN_GATE_PATTERNS) + r")\b",
    re.IGNORECASE,
)
_STRONG_LOGIN_GATE_RE = re.compile(
    r"\b(?:" + "|".join(re.escape(p) for p in _STRONG_LOGIN_GATE_PATTERNS) + r")\b",
    re.IGNORECASE,
)
_AUTH_403_RE = re.compile(
    r"\b(?:" + "|".join(re.escape(p) for p in _AUTH_403_PATTERNS) + r")\b",
    re.IGNORECASE,
)
_STYLE_HIDDEN_RE = re.compile(
    r"(?:^|;)\s*(?:display\s*:\s*none|visibility\s*:\s*hidden)\b",
    re.IGNORECASE,
)
_HTML_LOGIN_INPUT_HINT_RE = re.compile(
    r"(?:email|e-mail|username|user_?name|user_?id|login|identifier|account)",
    re.IGNORECASE,
)
_HTML_STRONG_AUTH_AC_RE = re.compile(
    r"\b(?:username|current-password)\b",
    re.IGNORECASE,
)
_HTML_LOGIN_ACTION_RE = re.compile(
    r"(?:^|[^a-z])(log[-_]?in|sign[-_]?in|auth(?:enticate)?|oauth2?|sso|session|accounts?/login)(?:$|[^a-z])",
    re.IGNORECASE,
)
_HTML_LOGIN_CTA_RE = re.compile(
    r"\b(?:sign\s*in|log\s*in|login|signin|authenticate|continue\s+with\s+(?:google|apple|microsoft|email|sso)|"
    r"send\s+(?:magic|login|sign-?in)\s+link|welcome\s+back|verify\s+your\s+(?:email|account))\b",
    re.IGNORECASE,
)
_HTML_NON_LOGIN_FORM_RE = re.compile(
    r"\b(?:newsletter|subscribe|subscription|unsubscribe|job[-_\s]?alerts?|alerts?|mailing[-_\s]?list|"
    r"digest|updates?|waitlist|apply|application|candidate|resume|cover[-_\s]?letter|contact|"
    r"feedback|comment|search|notify\s+me|stay\s+informed|get\s+(?:daily|weekly)\s+jobs)\b",
    re.IGNORECASE,
)


def _strip_url_userinfo(raw_url):
    text = str(raw_url or "").strip()
    if not text:
        return text
    try:
        parts = urllib.parse.urlsplit(text)
    except Exception:
        return _URL_USERINFO_RE.sub(r"\1", text)
    if parts.username is None and parts.password is None:
        return text
    host = parts.hostname or ""
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    try:
        port = parts.port
    except ValueError:
        return _URL_USERINFO_RE.sub(r"\1", text)
    netloc = f"{host}:{port}" if port is not None else host
    return urllib.parse.urlunsplit((parts.scheme, netloc, parts.path, parts.query, parts.fragment))


def _redact_error_text(value):
    text = str(value or "")
    if not text:
        return ""
    text = _URL_USERINFO_RE.sub(r"\1[REDACTED]@", text)
    text = _AUTH_HEADER_RE.sub(lambda m: f"{m.group(1) or m.group(2)} [REDACTED]", text)
    text = _SECRET_TOKEN_RE.sub("[REDACTED]", text)
    text = _SECRET_QUERY_RE.sub(r"\1[REDACTED]", text)
    for k, v in os.environ.items():
        if v and len(v) >= 8 and _SECRET_ENV_KEY_RE.search(k):
            if v in text:
                text = text.replace(v, "[REDACTED]")
    return text


def _error_result(
    error,
    *,
    engine=None,
    final_url=None,
    http_status=None,
    content_type=None,
    title="",
    bot_challenge_detected=False,
    login_wall_detected=False,
    empty_shell_detected=False,
    sandbox_fallback=False,
    warning=None,
):
    """Build a uniform failure response payload for all browse error paths."""
    res = {
        "success": False,
        "http_status": http_status,
        "content_type": content_type,
        "title": title,
        "text": "",
        "links": [],
        "iframe_urls": [],
        "worker_text_truncated": False,
        "raw_text_chars": 0,
        "chrome_excluded": False,
        "body_total_chars": 0,
        "worker_links_truncated": False,
        "raw_link_count": 0,
        "link_labels_truncated": False,
        "links_dropped_over_limit": 0,
        "iframes_omitted": 0,
        "actions_executed": 0,
        "action_error": None,
        "bot_challenge_detected": bot_challenge_detected,
        "login_wall_detected": login_wall_detected,
        "empty_shell_detected": empty_shell_detected,
        "screenshot_base64": None,
        "error": error,
    }
    if engine is not None:
        res["engine"] = engine
    if final_url is not None:
        res["final_url"] = final_url
    if sandbox_fallback:
        res["sandbox_fallback"] = True
    if warning:
        res["warning"] = warning
    return res

_GENERIC_LINK_LABEL_RE = re.compile(
    r"^(?:apply(?:\s+now)?|view(?:\s+(?:job|role|details|more))?|details|"
    r"learn\s+more|read\s+more|see\s+more|more|open|visit|click\s+here|link|→|->|»)$",
    re.IGNORECASE,
)
_SKIP_LINK_TEXT_RE = re.compile(r"^skip\s+to\s+(?:main\s+)?content$", re.IGNORECASE)

PAGE_EXTRACT_JS = r"""(explicitRoot, opts) => {
    const cfg = opts || {};
    const extractLinks = Boolean(cfg.extractLinks);
    const includeSignals = Boolean(cfg.includeSignals);
    const title = document.title || '';
    const body = document.body;
    const rawBodyText = body ? (body.innerText || '') : '';
    const bodyLen = rawBodyText.trim().length;

    const isVisuallyHidden = (cs) => {
        if (!cs) return false;
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return true;
        if (cs.clip === 'rect(0px, 0px, 0px, 0px)' || cs.clipPath === 'inset(50%)') return true;
        if (cs.overflow === 'hidden' && (cs.width === '1px' || cs.height === '1px') && cs.position === 'absolute') return true;
        return false;
    };

    const COOKIE_RE = /(?:^|[\s_-])(cookie|cookies|onetrust|cookiebot|cc-window|cc-banner|gdpr|consent-banner|cookie-notice|cookie-consent)(?:$|[\s_-])/i;
    const SKIP_LINK_RE = /^skip to (main )?content$/i;

    let bestMain = null;
    let bestMainLen = 0;
    if (!explicitRoot && body && bodyLen > 0) {
        const mains = Array.from(document.querySelectorAll('main, [role="main"]'));
        for (const el of mains) {
            if (el.hidden) continue;
            const cs = window.getComputedStyle(el);
            if (isVisuallyHidden(cs)) continue;
            const len = (el.innerText || '').trim().length;
            if (len > bestMainLen) {
                bestMainLen = len;
                bestMain = el;
            }
        }
        if (!bestMain || bestMainLen < 160 || (bestMainLen < bodyLen * 0.20 && bodyLen > 2000)) {
            bestMain = null;
            bestMainLen = 0;
        }
    }

    let textOut = '';
    let chromeExcluded = false;
    if (body && bodyLen > 0) {
        const pickPrimaryRoot = () => {
            if (explicitRoot) return { root: explicitRoot, isMain: true, narrowed: false };
            if (bestMain) return { root: bestMain, isMain: true, narrowed: bestMainLen < bodyLen };
            const articles = Array.from(document.querySelectorAll('article'));
            if (articles.length === 1) {
                const art = articles[0];
                const cs = window.getComputedStyle(art);
                if (!art.hidden && !isVisuallyHidden(cs)) {
                    const artLen = (art.innerText || '').trim().length;
                    if (artLen >= 200 && artLen >= bodyLen * 0.35) {
                        return { root: art, isMain: true, narrowed: artLen < bodyLen };
                    }
                }
            }
            return { root: body, isMain: false, narrowed: false };
        };

        const { root, isMain, narrowed } = pickPrimaryRoot();
        chromeExcluded = Boolean(narrowed);
        const SKIP_TAGS = new Set([
            'SCRIPT', 'STYLE', 'NOSCRIPT', 'TEMPLATE', 'SVG', 'HEAD',
            'IFRAME', 'OBJECT', 'EMBED', 'OPTION', 'OPTGROUP', 'DATALIST',
            'AUDIO', 'VIDEO', 'CANVAS',
        ]);
        const PARA_TAGS = new Set([
            'P', 'H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'SECTION', 'ARTICLE',
            'BLOCKQUOTE', 'PRE', 'HR',
        ]);
        const BLOCK_TAGS = new Set([
            'DIV', 'LI', 'TR', 'HEADER', 'FOOTER', 'NAV', 'ASIDE',
            'DT', 'DD', 'FIGCAPTION', 'TABLE', 'UL', 'OL', 'MAIN', 'FORM',
        ]);
        const BLOCK_DISPLAYS = new Set([
            'block', 'flex', 'grid', 'table', 'table-row', 'table-row-group',
            'list-item', 'flow-root',
        ]);
        const INLINE_SEP_DISPLAYS = new Set(['inline-block', 'inline-flex', 'inline-grid', 'table-cell']);
        const CHROME_TAGS = new Set(['HEADER', 'NAV', 'FOOTER']);
        const CHROME_ROLES = new Set(['banner', 'navigation', 'contentinfo']);

        const isCookieBanner = (el) => {
            const idCls = `${el.id || ''} ${typeof el.className === 'string' ? el.className : ''} ${el.getAttribute('aria-label') || ''}`;
            if (COOKIE_RE.test(idCls)) {
                const len = (el.innerText || '').trim().length;
                if (len > 0 && len < 1200 && len < bodyLen * 0.25) return true;
            }
            return false;
        };

        const parts = [];
        let trailingNL = 2;
        let lastWasSpace = true;

        const emitNewline = (count) => {
            if (parts.length === 0) return;
            while (trailingNL < count) {
                parts.push('\n');
                trailingNL += 1;
                lastWasSpace = true;
            }
        };

        const emitSpace = () => {
            if (parts.length === 0 || lastWasSpace) return;
            parts.push(' ');
            lastWasSpace = true;
        };

        const emitText = (txt) => {
            if (!txt) return;
            const collapsed = txt.replace(/[ \t\r\n]+/g, ' ');
            if (!collapsed.trim()) {
                emitSpace();
                return;
            }
            let s = collapsed;
            if (lastWasSpace && s.startsWith(' ')) s = s.trimStart();
            if (!s) return;
            parts.push(s);
            trailingNL = 0;
            lastWasSpace = s.endsWith(' ');
        };

        const walk = (node) => {
            if (!node) return;
            const ntype = node.nodeType;
            if (ntype === 3) {
                emitText(node.nodeValue);
                return;
            }
            if (ntype !== 1 && ntype !== 11) return;
            if (ntype === 11) {
                for (let c = node.firstChild; c; c = c.nextSibling) walk(c);
                return;
            }
            const tag = node.tagName;
            if (SKIP_TAGS.has(tag) || node.hidden) return;
            if (tag === 'DIALOG' && !node.open) return;
            if (tag === 'BR') {
                emitNewline(1);
                return;
            }
            const cs = window.getComputedStyle(node);
            if (isVisuallyHidden(cs)) return;

            if (node !== root) {
                if (!isMain && (CHROME_TAGS.has(tag) || CHROME_ROLES.has((node.getAttribute('role') || '').toLowerCase()))) {
                    const len = (node.innerText || '').trim().length;
                    if (len < bodyLen * 0.35) {
                        if (len > 0) chromeExcluded = true;
                        return;
                    }
                }
                if (isCookieBanner(node)) {
                    chromeExcluded = true;
                    return;
                }
                if (tag === 'A' && SKIP_LINK_RE.test((node.textContent || '').trim())) return;
            }

            if (tag === 'SELECT') {
                const sel = node.selectedOptions && node.selectedOptions[0];
                if (sel) {
                    const label = (sel.textContent || '').replace(/\s+/g, ' ').trim();
                    if (label) {
                        emitSpace();
                        emitText(label);
                        emitNewline(1);
                    }
                }
                return;
            }

            const disp = cs.display;
            const isPara = PARA_TAGS.has(tag);
            const isBlock = isPara || BLOCK_TAGS.has(tag) || BLOCK_DISPLAYS.has(disp);
            const isInlineSep = !isBlock && (tag === 'TD' || tag === 'TH' || INLINE_SEP_DISPLAYS.has(disp));
            if (isPara) emitNewline(2);
            else if (isBlock) emitNewline(1);
            else if (isInlineSep) emitSpace();

            if (node.shadowRoot) walk(node.shadowRoot);
            for (let c = node.firstChild; c; c = c.nextSibling) walk(c);

            if (isPara) emitNewline(2);
            else if (isBlock) emitNewline(1);
            else if (isInlineSep) emitSpace();
        };

        walk(root);
        textOut = parts.join('');
        if (textOut.trim().length < 80 && bodyLen >= 200) {
            textOut = explicitRoot ? (explicitRoot.innerText || '') : rawBodyText;
            chromeExcluded = false;
        }
    }

    let linksPayload = null;
    if (extractLinks) {
        const linkRoot = explicitRoot || body;
        if (!linkRoot) {
            linksPayload = {
                links: [],
                total_links: 0,
                links_truncated: false,
                labels_truncated: false,
                links_dropped_over_limit: 0,
            };
        } else {
            const CHROME_SEL = 'header, nav, footer, [role="banner"], [role="navigation"], [role="contentinfo"]';
            const GENERIC_LABEL_RE = /^(apply(\s+now)?|view(\s+(job|role|details|more))?|details|learn\s+more|read\s+more|see\s+more|more|open|visit|click\s+here|link|→|->|»)$/i;
            const chromeCache = new WeakMap();
            const isChromeAncestor = (el) => {
                const anc = el.closest(CHROME_SEL);
                if (!anc) return false;
                if (chromeCache.has(anc)) return chromeCache.get(anc);
                const res = (anc.innerText || '').trim().length < bodyLen * 0.35;
                chromeCache.set(anc, res);
                return res;
            };
            const isCookieLink = (el) => {
                let cur = el;
                for (let i = 0; i < 6 && cur && cur !== document.body; i++, cur = cur.parentElement) {
                    const idCls = `${cur.id || ''} ${typeof cur.className === 'string' ? cur.className : ''} ${cur.getAttribute('aria-label') || ''}`;
                    if (COOKIE_RE.test(idCls)) return true;
                }
                return false;
            };
            const shouldUpgradeLabel = (oldLabel, newLabel) => {
                if (!newLabel || newLabel === oldLabel) return false;
                const oldGeneric = GENERIC_LABEL_RE.test(oldLabel);
                const newGeneric = GENERIC_LABEL_RE.test(newLabel);
                if (oldGeneric && !newGeneric) return true;
                if (!oldGeneric && newGeneric) return false;
                return oldLabel.length <= 24 && newLabel.length > oldLabel.length + 4;
            };

            const byHref = new Map();
            const primaryList = [];
            const secondaryList = [];
            let linksDroppedOverLimit = 0;

            const collectFrom = (container, forcePrimary) => {
                const candidates = container.matches && container.matches('a[href]')
                    ? [container, ...container.querySelectorAll('a[href]')]
                    : container.querySelectorAll('a[href]');
                for (const el of candidates) {
                    const rawHref = (el.getAttribute('href') || '').trim();
                    if (!rawHref || rawHref.startsWith('#') || rawHref.toLowerCase().startsWith('javascript:')) continue;
                    const href = (el.href || '').trim();
                    if (!href.startsWith('http://') && !href.startsWith('https://')) continue;
                    if (el.getClientRects().length === 0) continue;
                    const label = (el.innerText || el.getAttribute('aria-label') || el.title || '').replace(/\s+/g, ' ').trim();
                    if (!label || SKIP_LINK_RE.test(label)) continue;
                    let normHref = href;
                    try {
                        const u = new URL(href);
                        u.username = '';
                        u.password = '';
                        normHref = u.href;
                    } catch (_) {}
                    if (!normHref) continue;
                    if (normHref.length > 2048) {
                        linksDroppedOverLimit += 1;
                        continue;
                    }
                    const labelTruncated = label.length > 140;
                    const cappedLabel = label.slice(0, 140);
                    const existing = byHref.get(normHref);
                    if (existing) {
                        if (shouldUpgradeLabel(existing.text, cappedLabel)) {
                            existing.text = cappedLabel;
                            existing.label_truncated = labelTruncated;
                        }
                        continue;
                    }
                    const isPrimary = forcePrimary !== null
                        ? (forcePrimary && !isCookieLink(el))
                        : (!isCookieLink(el) && !isChromeAncestor(el));
                    const entry = { text: cappedLabel, href: normHref, label_truncated: labelTruncated };
                    byHref.set(normHref, entry);
                    if (isPrimary) primaryList.push(entry);
                    else secondaryList.push(entry);
                }
            };

            if (explicitRoot) {
                collectFrom(explicitRoot, true);
            } else if (bestMain) {
                collectFrom(bestMain, true);
                collectFrom(linkRoot, false);
            } else {
                collectFrom(linkRoot, null);
            }

            const allLinks = [...primaryList, ...secondaryList];
            const kept = allLinks.slice(0, 400);
            linksPayload = {
                links: kept,
                total_links: allLinks.length,
                links_truncated: allLinks.length > 400,
                labels_truncated: kept.some((e) => Boolean(e.label_truncated)),
                links_dropped_over_limit: linksDroppedOverLimit,
            };
        }
    }

    let signals = null;
    let domLinkCount = null;
    let bodySample = '';
    if (includeSignals) {
        let hasPassword = false;
        let hasLoginForm = false;
        let hasLoginInput = false;
        let loginModalText = '';
        const LOGIN_HINT_RE = /(?:email|e-mail|username|user_?name|user_?id|login|identifier|account)/i;
        const LOGIN_ACTION_RE = /(?:^|[^a-z])(log[-_]?in|sign[-_]?in|auth(?:enticate)?|oauth2?|sso|session|accounts?\/login)(?:$|[^a-z])/i;
        const LOGIN_CTA_RE = /\b(sign\s*in|log\s*in|login|signin|authenticate|continue\s+with\s+(?:google|apple|microsoft|email|sso)|send\s+(?:magic|login|sign-?in)\s+link|welcome\s+back|verify\s+your\s+(?:email|account))\b/i;
        const NON_LOGIN_RE = /\b(newsletter|subscribe|subscription|unsubscribe|job[-_\s]?alerts?|alerts?|mailing[-_\s]?list|digest|updates?|waitlist|apply|application|candidate|resume|cover[-_\s]?letter|contact|feedback|comment|search|notify\s+me|stay\s+informed|get\s+(?:daily|weekly)\s+jobs)\b/i;
        const SIGNAL_CHROME_SEL = 'header, nav, footer, aside, [role="banner"], [role="navigation"], [role="contentinfo"], [role="complementary"]';
        const MODAL_SEL = 'dialog[open], [role="dialog"], [aria-modal="true"]';
        const MAIN_SEL = 'main, [role="main"]';

        const isVisible = (el) => {
            if (!el || el.hidden || el.disabled) return false;
            if (el.closest('[hidden], [aria-hidden="true"], dialog:not([open])')) return false;
            const cs = window.getComputedStyle(el);
            if (!cs) return false;
            if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return false;
            if (parseFloat(cs.opacity || '1') === 0) return false;
            const rects = el.getClientRects();
            if (!rects || rects.length === 0) return false;
            const r = rects[0];
            if (r.width <= 1 && r.height <= 1 && cs.overflow === 'hidden') return false;
            return true;
        };

        for (const el of document.querySelectorAll('input')) {
            if (!isVisible(el)) continue;
            const t = (el.type || 'text').toLowerCase();
            if (t === 'hidden' || t === 'submit' || t === 'button' || t === 'checkbox' || t === 'radio' || t === 'file') continue;

            const modalEl = el.closest(MODAL_SEL);
            const inModal = Boolean(modalEl && isVisible(modalEl));
            const inChrome = Boolean(el.closest(SIGNAL_CHROME_SEL)) && !inModal;
            const inMain = Boolean(el.closest(MAIN_SEL));

            if (t === 'password') {
                if (!inChrome || bodyLen < 400) {
                    hasPassword = true;
                    hasLoginForm = true;
                    if (inModal && modalEl && !loginModalText) {
                        loginModalText = (modalEl.innerText || '').trim().slice(0, 1000);
                    }
                }
                continue;
            }

            const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
            const inputHint = `${el.name || ''} ${el.id || ''} ${ac} ${el.getAttribute('placeholder') || ''} ${el.getAttribute('aria-label') || ''}`;
            const isEmailOrId = t === 'email' || ((t === 'text' || t === 'tel' || t === '') && LOGIN_HINT_RE.test(inputHint));
            if (!isEmailOrId || inChrome) continue;

            const form = el.closest('form');
            const container = form || modalEl || el.closest('section, [role="main"], main') || el.parentElement;
            if (container && container.querySelector('input[type="file"]')) continue;

            const formMeta = form
                ? `${form.getAttribute('action') || ''} ${form.id || ''} ${form.getAttribute('name') || ''} ${typeof form.className === 'string' ? form.className : ''} ${form.getAttribute('aria-label') || ''} ${form.getAttribute('data-testid') || ''}`
                : '';
            const containerHeadings = container
                ? Array.from(container.querySelectorAll('h1, h2, h3, h4, legend, [role="heading"]'))
                    .filter(isVisible)
                    .map((n) => (n.innerText || '').trim())
                    .join(' ')
                : '';
            const containerButtons = container
                ? Array.from(container.querySelectorAll('button, input[type="submit"], [role="button"]'))
                    .filter(isVisible)
                    .map((n) => (n.innerText || n.value || n.getAttribute('aria-label') || '').trim())
                    .join(' ')
                : '';
            const combinedContext = `${formMeta} ${inputHint} ${containerHeadings} ${containerButtons}`;

            const hasStrongAuthAutocomplete = /\b(username|current-password)\b/.test(ac);
            const hasLoginAction = LOGIN_ACTION_RE.test(formMeta);
            const hasLoginCta = LOGIN_CTA_RE.test(`${containerHeadings} ${containerButtons}`);
            const looksNonLogin = NON_LOGIN_RE.test(combinedContext);

            if (looksNonLogin && !hasLoginAction && !hasStrongAuthAutocomplete) continue;

            if (
                (hasStrongAuthAutocomplete || hasLoginAction || hasLoginCta)
                && (inModal || inMain || Boolean(form) || bodyLen < 1200)
            ) {
                hasLoginForm = true;
                hasLoginInput = true;
                if (inModal && modalEl && !loginModalText) {
                    loginModalText = (modalEl.innerText || '').trim().slice(0, 1000);
                }
            } else if (!looksNonLogin && (inModal || inMain)) {
                hasLoginInput = true;
            }
        }
        signals = { hasPassword, hasLoginForm, hasLoginInput, loginModalText };
        if (!extractLinks) {
            domLinkCount = document.querySelectorAll('a[href]').length;
        }
        bodySample = rawBodyText.slice(0, 4000);
    }

    return {
        title,
        text: textOut,
        chrome_excluded: chromeExcluded,
        body_total_chars: bodyLen,
        links_payload: linksPayload,
        signals,
        dom_link_count: domLinkCount,
        body_sample: bodySample,
    };
}"""

TEXT_EXTRACTOR_JS = f"(explicitRoot) => ({PAGE_EXTRACT_JS})(explicitRoot, {{ extractLinks: false, includeSignals: false }})"
LINK_EXTRACTOR_JS = f"(explicitRoot) => ({PAGE_EXTRACT_JS})(explicitRoot, {{ extractLinks: true, includeSignals: false }}).links_payload"


class BlockedUrlError(RuntimeError):
    """Raised when a URL or redirect is blocked by the SSRF/scheme guard."""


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


def is_blocked_ip(ip_obj):
    if isinstance(ip_obj, ipaddress.IPv6Address):
        if ip_obj.ipv4_mapped is not None:
            return True
        if ip_obj.sixtofour is not None and is_blocked_ip(ip_obj.sixtofour):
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


def _dns_cache_get(cache_key):
    now = time.monotonic()
    with _DNS_CACHE_LOCK:
        entry = _DNS_CACHE.get(cache_key)
        if entry is None:
            return None
        allowed, reason, ips, expires_at = entry
        if now >= expires_at:
            _DNS_CACHE.pop(cache_key, None)
            return None
        _DNS_CACHE.move_to_end(cache_key)
        return allowed, reason, ips


def _dns_cache_put(cache_key, allowed, reason, ips, ttl):
    expires_at = time.monotonic() + ttl
    with _DNS_CACHE_LOCK:
        _DNS_CACHE[cache_key] = (allowed, reason, tuple(ips), expires_at)
        _DNS_CACHE.move_to_end(cache_key)
        if len(_DNS_CACHE) > _DNS_CACHE_MAX_ENTRIES:
            now = time.monotonic()
            expired = [k for k, v in _DNS_CACHE.items() if now >= v[3]]
            for k in expired:
                _DNS_CACHE.pop(k, None)
            while len(_DNS_CACHE) > _DNS_CACHE_MAX_ENTRIES:
                _DNS_CACHE.popitem(last=False)


_CLOUD_METADATA_DOMAINS = (
    "metadata.google.internal",
    "metadata.goog",
)

_DISALLOWED_COLAB_BROWSER_HOSTS = (
    "gemini.google.com",
    "notebooklm.google.com",
    "notebook.google.com",
    "claude.ai",
    "chatgpt.com",
    "accounts.google.com",
    "colab.research.google.com",
)


def _host_matches_domain(low_host, domain):
    return low_host == domain or low_host.endswith("." + domain)


def is_cloud_metadata_host(host):
    low_host = str(host or "").strip().rstrip(".").lower()
    if not low_host:
        return False
    return low_host == "metadata" or any(
        _host_matches_domain(low_host, dom) for dom in _CLOUD_METADATA_DOMAINS
    )


def is_disallowed_colab_browser_host(host):
    low_host = str(host or "").strip().rstrip(".").lower()
    if not low_host:
        return False
    return any(
        _host_matches_domain(low_host, dom) for dom in _DISALLOWED_COLAB_BROWSER_HOSTS
    )


def _colab_browser_guard_enabled():
    val = (os.environ.get("PERSONAS_COLAB_BROWSER_GUARD") or "").strip().lower()
    return val in ("1", "true", "yes", "on")


def _precheck_url_static(raw_url):
    """Validate URL syntax, scheme, userinfo, local hostnames, and literal IPs without DNS."""
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception as exc:
        return "done", (False, f"Invalid URL: {_redact_error_text(exc)}", ())
    scheme = (parsed.scheme or "").lower()
    if scheme not in ("http", "https"):
        return "done", (False, f"Blocked non-http(s) URL scheme: {scheme!r}", ())
    if parsed.username is not None or parsed.password is not None:
        return "done", (False, "Blocked URL containing userinfo credentials", ())
    host = (parsed.hostname or "").strip().rstrip(".")
    if not host:
        return "done", (False, "URL missing hostname", ())
    low_host = host.lower()
    if (
        low_host == "localhost"
        or low_host.endswith(".localhost")
        or is_cloud_metadata_host(low_host)
    ):
        return "done", (False, f"Blocked private/local hostname: {host}", ())
    if _colab_browser_guard_enabled() and is_disallowed_colab_browser_host(low_host):
        return "done", (
            False,
            (
                f"ToS guardrail: '{host}' cannot be browsed via headless Google Colab Playwright. "
                "Consumer AI portals (Gemini, NotebookLM, Claude, ChatGPT), Google Colab, and "
                "Google sign-in pages must NEVER be driven via headless Colab Playwright; use "
                "interactive Browser ACP in the user's signed-in Chrome tab instead."
            ),
            (),
        )
    host_for_ip = host.split("%", 1)[0]
    try:
        ip_obj = ipaddress.ip_address(host_for_ip)
    except ValueError:
        ip_obj = None
    if ip_obj is not None:
        if is_blocked_ip(ip_obj):
            return "done", (False, f"Blocked non-public IP address: {host}", ())
        return "done", (True, None, (str(ip_obj),))
    try:
        port = parsed.port or (443 if scheme == "https" else 80)
    except ValueError as exc:
        return "done", (False, f"Invalid port in URL: {_redact_error_text(exc)}", ())
    return "resolve", (host, low_host, port)


def _resolve_host_dns_blocking(host, low_host, port):
    """Run blocking socket.getaddrinfo, validate all returned IPs, and populate _DNS_CACHE."""
    cache_key = (low_host, port)
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        reason = f"DNS resolution failed for {host}: {_redact_error_text(exc)}"
        _dns_cache_put(cache_key, False, reason, (), _DNS_CACHE_ERR_TTL_SECS)
        return False, reason, ()
    except Exception as exc:
        reason = f"DNS resolution error for {host}: {_redact_error_text(exc)}"
        _dns_cache_put(cache_key, False, reason, (), _DNS_CACHE_ERR_TTL_SECS)
        return False, reason, ()
    if not infos:
        reason = f"DNS returned no addresses for {host}"
        _dns_cache_put(cache_key, False, reason, (), _DNS_CACHE_ERR_TTL_SECS)
        return False, reason, ()
    validated_ips = []
    seen_ips = set()
    for info in infos:
        addr = info[4][0].split("%", 1)[0]
        try:
            resolved_ip = ipaddress.ip_address(addr)
        except ValueError:
            reason = f"Unparseable resolved address for {host}: {addr}"
            _dns_cache_put(cache_key, False, reason, (), _DNS_CACHE_ERR_TTL_SECS)
            return False, reason, ()
        if is_blocked_ip(resolved_ip):
            reason = f"Blocked host {host} resolving to non-public IP {resolved_ip}"
            _dns_cache_put(cache_key, False, reason, (), _DNS_CACHE_ERR_TTL_SECS)
            return False, reason, ()
        ip_str = str(resolved_ip)
        if ip_str not in seen_ips:
            seen_ips.add(ip_str)
            validated_ips.append(ip_str)
    ips_tuple = tuple(validated_ips)
    _dns_cache_put(cache_key, True, None, ips_tuple, _DNS_CACHE_OK_TTL_SECS)
    return True, None, ips_tuple


def _submit_dns_check(host, low_host, port, bypass_cache=False):
    """Submit a non-blocking DNS lookup with single-flight deduplication for cacheable requests."""
    if bypass_cache:
        # Navigation requests always bypass cache & in-flight reuse to defend against DNS rebinding.
        return _DNS_POOL.submit(_resolve_host_dns_blocking, host, low_host, port)
    cache_key = (low_host, port)
    with _DNS_CACHE_LOCK:
        existing = _DNS_INFLIGHT.get(cache_key)
        if existing is not None and not existing.done():
            return existing

        def _run_and_clear():
            try:
                return _resolve_host_dns_blocking(host, low_host, port)
            finally:
                with _DNS_CACHE_LOCK:
                    if _DNS_INFLIGHT.get(cache_key) is fut:
                        _DNS_INFLIGHT.pop(cache_key, None)

        fut = _DNS_POOL.submit(_run_and_clear)
        _DNS_INFLIGHT[cache_key] = fut
        return fut


def resolve_and_check_url(raw_url, bypass_cache=False):
    """Return (True, None, resolved_ips) only for public http(s) URLs without userinfo."""
    state, payload = _precheck_url_static(raw_url)
    if state == "done":
        return payload
    host, low_host, port = payload
    if not bypass_cache:
        cached = _dns_cache_get((low_host, port))
        if cached is not None:
            return cached
    return _resolve_host_dns_blocking(host, low_host, port)


def check_url_allowed(raw_url, bypass_cache=False):
    """Return (True, None) only for public http(s) URLs without userinfo."""
    ok, reason, _ips = resolve_and_check_url(raw_url, bypass_cache=bypass_cache)
    return ok, reason


def check_url_allowed_in_route(route, raw_url, bypass_cache=False, dns_timeout_secs=4.0):
    """Non-blocking SSRF check for Playwright sync route handlers (offloads DNS off event loop)."""
    state, payload = _precheck_url_static(raw_url)
    if state == "done":
        ok, reason, _ips = payload
        return ok, reason, False
    host, low_host, port = payload
    if not bypass_cache:
        cached = _dns_cache_get((low_host, port))
        if cached is not None:
            ok, reason, _ips = cached
            return ok, reason, False
    sync_fn = getattr(route, "_sync", None)
    loop = getattr(route, "_loop", None)
    if callable(sync_fn) and loop is not None and not loop.is_closed():
        fut = _submit_dns_check(host, low_host, port, bypass_cache=bypass_cache)

        async def _await_dns():
            afut = asyncio.wrap_future(fut, loop=loop)
            waitable = asyncio.shield(afut) if not bypass_cache else afut
            return await asyncio.wait_for(waitable, timeout=dns_timeout_secs)

        try:
            ok, reason, _ips = sync_fn(_await_dns())
            return ok, reason, False
        except asyncio.TimeoutError:
            return False, f"DNS resolution timed out for {host}", True
    ok, reason, _ips = _resolve_host_dns_blocking(host, low_host, port)
    return ok, reason, False


CHROME_SANDBOX_ERROR_MARKERS = (
    "failed to move to new namespace",
    "operation not permitted",
    "zygote process exited prematurely",
    "no usable sandbox",
    "suid sandbox helper binary was found",
    "running as root without --no-sandbox",
)


def is_chrome_sandbox_error(text):
    sample = (text or "").lower()
    if not sample:
        return False
    if any(marker in sample for marker in CHROME_SANDBOX_ERROR_MARKERS):
        return True
    return "sandbox" in sample and (
        "eperm" in sample or "namespace" in sample or "unshare" in sample
    )


def with_sandbox_fallback_args(args):
    out = list(args)
    if "--no-sandbox" not in out:
        out.append("--no-sandbox")
    if "--disable-setuid-sandbox" not in out:
        out.append("--disable-setuid-sandbox")
    if "--disable-dev-shm-usage" not in out:
        out.append("--disable-dev-shm-usage")
    return out


def _is_container_or_restricted_sandbox():
    try:
        if hasattr(os, "geteuid") and os.geteuid() == 0:
            return True
    except Exception:
        pass
    if os.path.exists("/.dockerenv") or os.path.exists("/run/.containerenv"):
        return True
    for proc_flag, blocked_val in (
        ("/proc/sys/kernel/unprivileged_userns_clone", "0"),
        ("/proc/sys/kernel/apparmor_restrict_unprivileged_userns", "1"),
    ):
        try:
            with open(proc_flag, "r", encoding="utf-8") as fh:
                if fh.read(16).strip() == blocked_val:
                    return True
        except Exception:
            pass
    try:
        with open("/proc/1/cgroup", "r", encoding="utf-8", errors="ignore") as fh:
            cg = fh.read(4096).lower()
            if any(
                tok in cg
                for tok in (
                    "docker",
                    "kubepods",
                    "containerd",
                    "runc",
                    "crio",
                    "podman",
                    "lxc",
                    "sandbox",
                    "workload.slice",
                )
            ):
                return True
    except Exception:
        pass
    return False


def _env_ca_bundle_file():
    for var in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "NODE_EXTRA_CA_CERTS"):
        val = (os.environ.get(var) or "").strip()
        if val and os.path.isfile(val):
            return val
    return None


def _env_ssl_context():
    cafile = _env_ca_bundle_file()
    if cafile:
        try:
            return ssl.create_default_context(cafile=cafile)
        except Exception:
            pass
    return ssl.create_default_context()


def chrome_sandbox_args():
    explicit = (os.environ.get("PERSONAS_CHROME_NO_SANDBOX") or "").strip()
    if explicit == "0":
        return []
    if explicit == "1" or _is_container_or_restricted_sandbox():
        return ["--no-sandbox", "--disable-setuid-sandbox", "--disable-dev-shm-usage"]
    return []


def _env_playwright_proxy():
    server = ""
    for var in ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"):
        val = (os.environ.get(var) or "").strip()
        if val:
            server = val
            break
    if not server:
        return None
    if "://" not in server:
        server = "http://" + server
    proxy_cfg = {"server": server}
    bypass = (os.environ.get("NO_PROXY") or os.environ.get("no_proxy") or "").strip()
    if bypass:
        proxy_cfg["bypass"] = bypass
    return proxy_cfg


def find_system_browser():
    candidates = [
        os.environ.get("PERSONAS_BROWSER_PATH"),
        shutil.which("google-chrome"),
        shutil.which("google-chrome-stable"),
        shutil.which("chromium"),
        shutil.which("chromium-browser"),
        shutil.which("chrome"),
        shutil.which("msedge"),
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ]
    if os.name == "nt" or sys.platform.startswith("win"):
        pf = os.environ.get("PROGRAMFILES") or r"C:\Program Files"
        pf86 = os.environ.get("PROGRAMFILES(X86)") or r"C:\Program Files (x86)"
        local_app = os.environ.get("LOCALAPPDATA")
        win_rel_paths = (
            r"Google\Chrome\Application\chrome.exe",
            r"Chromium\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
        )
        for base in (pf, pf86, local_app):
            if base:
                for rel in win_rel_paths:
                    candidates.append(os.path.join(base, rel))
    for path in candidates:
        if path and os.path.isfile(path) and (os.name == "nt" or os.access(path, os.X_OK)):
            return path
    return None


def _normalize_text_lines(raw):
    if not raw:
        return ""
    lines = [_HORIZONTAL_SPACE_RE.sub(" ", line).strip() for line in raw.splitlines()]
    out = []
    blank = False
    for line in lines:
        if not line:
            if not blank and out:
                out.append("")
            blank = True
        else:
            out.append(line)
            blank = False
    return "\n".join(out).strip()


def clean_text_with_stats(raw):
    full = _normalize_text_lines(raw)
    raw_chars = len(full)
    truncated = raw_chars > MAX_TEXT_CHARS
    return (full[:MAX_TEXT_CHARS] if truncated else full), raw_chars, truncated


def clean_text(raw):
    text, _raw_chars, _truncated = clean_text_with_stats(raw)
    return text


def detect_bot_challenge(title, text, status):
    title_low = (title or "").lower()
    if any(marker in title_low for marker in _TITLE_BOT_CHALLENGE_PATTERNS):
        return True
    stripped_len = len((text or "").strip())
    sample = f"{title_low}\n{(text or '')[:4000].lower()}"
    if stripped_len < 2500 or status in (202, 403, 429, 503):
        if any(marker in sample for marker in BOT_CHALLENGE_PATTERNS):
            return True
    if status in (403, 429) and stripped_len < 1500 and (
        "cloudflare" in sample or "captcha" in sample or "robot" in sample or "blocked" in sample
    ):
        return True
    return False


def _normalize_full_href_checked(href):
    raw = str(href or "").strip()
    if not raw:
        return None, False
    try:
        parts = urllib.parse.urlsplit(raw)
    except Exception:
        return None, False
    scheme = (parts.scheme or "").lower()
    if scheme not in ("http", "https") or not parts.netloc:
        return None, False
    host = (parts.hostname or "").lower()
    if not host:
        return None, False
    if ":" in host and not host.startswith("["):
        host = f"[{host}]"
    try:
        port = parts.port
    except ValueError:
        return None, False
    if port is not None and not (
        (scheme == "http" and port == 80) or (scheme == "https" and port == 443)
    ):
        netloc = f"{host}:{port}"
    else:
        netloc = host
    normalized = urllib.parse.urlunsplit(
        (scheme, netloc, parts.path or "/", parts.query, parts.fragment)
    )
    if len(normalized) > MAX_LINK_HREF_CHARS:
        return None, True
    return normalized, False


def _normalize_full_href(href):
    normalized, _dropped = _normalize_full_href_checked(href)
    return normalized


def _is_ad_or_tracker_iframe(raw_url):
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception:
        return True
    host = (parsed.hostname or "").lower().rstrip(".")
    if not host:
        return True
    if any(host == dom or host.endswith("." + dom) for dom in _AD_IFRAME_HOSTS):
        return True
    if host.startswith(("ads.", "ad.", "adserver.", "tracking.", "pixel.", "metrics.")):
        return True
    path_q = f"{parsed.path or ''}?{parsed.query or ''}".lower()
    if any(m in path_q for m in _AD_IFRAME_PATH_MARKERS):
        return True
    return False


def is_login_url(raw_url):
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception:
        return False
    path = (parsed.path or "").lower().rstrip("/")
    if not path:
        return False
    segments = [seg for seg in path.split("/") if seg]
    if any(seg in LOGIN_URL_SEGMENTS for seg in segments):
        return True
    wrapped = f"/{'/'.join(segments)}/" if segments else "/"
    for marker in LOGIN_URL_MARKERS:
        if path == marker or path.startswith(marker + "/") or path.endswith(marker) or f"{marker}/" in wrapped:
            return True
    return False


def detect_login_wall(
    requested_url,
    final_url,
    title,
    text,
    has_password_input=False,
    http_status=None,
    has_login_input=False,
    has_login_form=False,
    modal_text="",
):
    if final_url and is_login_url(final_url) and not is_login_url(requested_url):
        return True
    stripped = (text or "").strip()
    modal_stripped = (modal_text or "").strip()
    sample = f"{title or ''}\n{stripped}\n{modal_stripped}" if modal_stripped else f"{title or ''}\n{stripped}"
    if len(stripped) < 1500:
        if has_password_input or has_login_form:
            if _LOGIN_GATE_RE.search(sample):
                return True
        elif has_login_input:
            # Generic email/identifier input without a confirmed login form or password
            # input must be paired with an explicit login-gate phrase (not bare nav "Sign in").
            if _STRONG_LOGIN_GATE_RE.search(sample):
                return True
    if http_status == 401 and len(stripped) < 1500:
        return True
    if http_status == 403 and len(stripped) < 1500:
        if (
            has_password_input
            or has_login_form
            or has_login_input
            or _LOGIN_GATE_RE.search(sample)
            or _AUTH_403_RE.search(sample)
        ):
            return True
    return False


def detect_empty_shell(text, links, content_type, http_status=None, dom_link_count=None):
    if http_status is not None and http_status >= 400:
        return False
    ct_lower = (content_type or "").lower()
    is_html = (not ct_lower) or ("html" in ct_lower)
    if not is_html:
        return False
    stripped = (text or "").strip()
    low = stripped.lower()
    if len(stripped) < 600 and any(p in low for p in EMPTY_SHELL_PATTERNS):
        return True
    link_count = dom_link_count if dom_link_count is not None else len(links or [])
    if link_count >= 3:
        return False
    if len(stripped) < 80:
        return True
    return False


def read_bounded_http_body(resp, max_bytes=None, deadline=None):
    """Read an HTTP response body enforcing a strict byte ceiling and optional deadline."""
    limit = MAX_DOWNLOAD_BYTES if max_bytes is None else int(max_bytes)
    headers = getattr(resp, "headers", None)
    if headers is not None:
        raw_cl = headers.get("Content-Length")
        if raw_cl is not None:
            try:
                declared = int(str(raw_cl).strip())
            except ValueError:
                declared = None
            if declared is not None and declared > limit:
                raise ValueError(
                    f"HTTP response Content-Length ({declared} bytes) exceeds {limit} byte limit"
                )
    max_probe = limit + 1
    chunks = []
    total = 0
    while total < max_probe:
        if deadline is not None and time.monotonic() >= deadline:
            raise TimeoutError("Timed out reading HTTP response body")
        to_read = min(DECOMPRESS_CHUNK_BYTES, max_probe - total)
        piece = resp.read(to_read)
        if not piece:
            break
        chunks.append(piece)
        total += len(piece)
        if total > limit:
            raise ValueError(f"HTTP response body exceeds {limit} byte download limit")
    return b"".join(chunks)


def _stream_zlib_decompress(raw_bytes, wbits, max_output_bytes):
    """Incrementally decompress raw_bytes via zlib.decompressobj with a strict output cap."""
    decomp = zlib.decompressobj(wbits)
    is_gzip = wbits == (16 + zlib.MAX_WBITS)
    chunks = []
    total = 0
    mv = memoryview(raw_bytes)
    pos = 0
    total_in = len(mv)

    def _drain_piece(buf):
        nonlocal total
        rem = max_output_bytes - total
        out = decomp.decompress(buf, rem + 1)
        total += len(out)
        if total > max_output_bytes:
            raise ValueError(
                f"Decompressed HTTP response exceeds {max_output_bytes} byte limit"
            )
        if out:
            chunks.append(out)
        while decomp.unconsumed_tail:
            rem = max_output_bytes - total
            out = decomp.decompress(decomp.unconsumed_tail, rem + 1)
            total += len(out)
            if total > max_output_bytes:
                raise ValueError(
                    f"Decompressed HTTP response exceeds {max_output_bytes} byte limit"
                )
            if out:
                chunks.append(out)

    while pos < total_in:
        piece = mv[pos:pos + DECOMPRESS_CHUNK_BYTES]
        pos += DECOMPRESS_CHUNK_BYTES
        _drain_piece(piece)
        while is_gzip and decomp.eof and decomp.unused_data:
            unused = decomp.unused_data
            decomp = zlib.decompressobj(wbits)
            _drain_piece(unused)

    tail = decomp.flush()
    total += len(tail)
    if total > max_output_bytes:
        raise ValueError(
            f"Decompressed HTTP response exceeds {max_output_bytes} byte limit"
        )
    if tail:
        chunks.append(tail)
    return b"".join(chunks)


def decompress_http_body(raw_bytes, content_encoding=None, max_output_bytes=None):
    """Safely decompress HTTP body bytes encoded with gzip and/or deflate."""
    limit = MAX_DECOMPRESSED_BYTES if max_output_bytes is None else int(max_output_bytes)
    if not content_encoding:
        if len(raw_bytes) > limit:
            raise ValueError(f"HTTP response body exceeds {limit} byte limit")
        return bytes(raw_bytes)

    encodings = [
        token.strip().lower()
        for token in str(content_encoding).split(",")
        if token.strip() and token.strip().lower() != "identity"
    ]
    if not encodings:
        if len(raw_bytes) > limit:
            raise ValueError(f"HTTP response body exceeds {limit} byte limit")
        return bytes(raw_bytes)
    if len(encodings) > MAX_CONTENT_ENCODINGS:
        raise ValueError(f"Too many Content-Encoding layers ({len(encodings)})")

    data = bytes(raw_bytes)
    for enc in reversed(encodings):
        if enc in ("gzip", "x-gzip"):
            data = _stream_zlib_decompress(data, 16 + zlib.MAX_WBITS, limit)
        elif enc == "deflate":
            try:
                data = _stream_zlib_decompress(data, zlib.MAX_WBITS, limit)
            except zlib.error:
                data = _stream_zlib_decompress(data, -zlib.MAX_WBITS, limit)
        else:
            raise ValueError(f"Unsupported Content-Encoding: {enc!r}")
    return data


def decode_http_text(body_bytes, content_type=None):
    """Decode HTTP body bytes into text honoring declared or meta charset."""
    encoding = None
    if content_type:
        m = _CHARSET_HEADER_RE.search(content_type)
        if m:
            encoding = m.group(1)
    if not encoding:
        m_meta = _META_CHARSET_RE.search(body_bytes[:4096])
        if m_meta:
            try:
                encoding = m_meta.group(1).decode("ascii", errors="ignore")
            except Exception:
                encoding = None
    if encoding:
        try:
            codecs.lookup(encoding)
        except LookupError:
            encoding = None
    return body_bytes.decode(encoding or "utf-8", errors="replace")


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Disable automatic redirects so every hop is SSRF-validated explicitly."""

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


def _connect_pinned_ips(pinned_ips, port, timeout, source_address=None):
    last_err = None
    for ip_str in pinned_ips:
        ip_obj = ipaddress.ip_address(ip_str)
        if is_blocked_ip(ip_obj):
            raise BlockedUrlError(f"Blocked non-public IP address: {ip_str}")
        family = socket.AF_INET6 if isinstance(ip_obj, ipaddress.IPv6Address) else socket.AF_INET
        sock = None
        try:
            sock = socket.socket(family, socket.SOCK_STREAM)
            if timeout is not socket._GLOBAL_DEFAULT_TIMEOUT and timeout is not None:
                sock.settimeout(timeout)
            if source_address:
                sock.bind(source_address)
            sock.connect((ip_str, port))
            return sock
        except OSError as exc:
            last_err = exc
            if sock is not None:
                try:
                    sock.close()
                except Exception:
                    pass
    if last_err is not None:
        raise last_err
    raise OSError("No validated public IP addresses available to connect")


def _norm_host_key(host):
    return str(host or "").strip().strip("[]").lower().rstrip(".")


class _PinnedHTTPConnection(http.client.HTTPConnection):
    """HTTPConnection pinned to pre-validated public IP(s) to prevent DNS rebinding."""

    def __init__(self, host, port=None, *, pinned_host=None, pinned_ips=(), **kwargs):
        super().__init__(host, port=port, **kwargs)
        self._pinned_host = _norm_host_key(pinned_host)
        self._pinned_ips = tuple(pinned_ips)

    def connect(self):
        if self._pinned_ips and _norm_host_key(self.host) == self._pinned_host:
            self.sock = _connect_pinned_ips(
                self._pinned_ips, self.port, self.timeout, self.source_address
            )
            if self._tunnel_host:
                self._tunnel()
            return
        super().connect()


class _PinnedHTTPSConnection(http.client.HTTPSConnection):
    """HTTPSConnection pinned to pre-validated public IP(s) while preserving TLS SNI."""

    def __init__(self, host, port=None, *, pinned_host=None, pinned_ips=(), **kwargs):
        super().__init__(host, port=port, **kwargs)
        self._pinned_host = _norm_host_key(pinned_host)
        self._pinned_ips = tuple(pinned_ips)

    def connect(self):
        if self._pinned_ips and _norm_host_key(self.host) == self._pinned_host:
            sock = _connect_pinned_ips(
                self._pinned_ips, self.port, self.timeout, self.source_address
            )
            if self._tunnel_host:
                self.sock = sock
                self._tunnel()
            server_hostname = self._tunnel_host if self._tunnel_host else self.host
            self.sock = self._context.wrap_socket(sock, server_hostname=server_hostname)
            return
        super().connect()


class _PinnedHTTPHandler(urllib.request.HTTPHandler):
    def __init__(self, pinned_host, pinned_ips):
        super().__init__()
        self._pinned_host = pinned_host
        self._pinned_ips = tuple(pinned_ips)

    def http_open(self, req):
        pinned_host = self._pinned_host
        pinned_ips = self._pinned_ips

        def _factory(host, **kwargs):
            return _PinnedHTTPConnection(
                host, pinned_host=pinned_host, pinned_ips=pinned_ips, **kwargs
            )

        return self.do_open(_factory, req)


class _PinnedHTTPSHandler(urllib.request.HTTPSHandler):
    def __init__(self, pinned_host, pinned_ips, context=None):
        super().__init__(context=context or _env_ssl_context())
        self._pinned_host = pinned_host
        self._pinned_ips = tuple(pinned_ips)

    def https_open(self, req):
        pinned_host = self._pinned_host
        pinned_ips = self._pinned_ips

        def _factory(host, **kwargs):
            return _PinnedHTTPSConnection(
                host, pinned_host=pinned_host, pinned_ips=pinned_ips, **kwargs
            )

        return self.do_open(_factory, req, context=self._context)


def _launch_playwright_browser(p, rem_ms_fn=None):
    launch_args = [
        "--disable-dev-shm-usage",
        "--disable-gpu",
        "--disable-blink-features=AutomationControlled",
    ] + chrome_sandbox_args()
    sandbox_fallback = False
    system_chrome = find_system_browser()
    browser = None
    engine = "playwright-chromium"
    launch_errors = []

    def _rem():
        return rem_ms_fn() if rem_ms_fn is not None else 30_000

    def _launch_chromium(executable_path=None):
        nonlocal sandbox_fallback
        kwargs = {"headless": True, "args": list(launch_args)}
        if executable_path:
            kwargs["executable_path"] = executable_path
        try:
            return p.chromium.launch(**kwargs)
        except Exception as exc:
            if (
                "--no-sandbox" not in launch_args
                and is_chrome_sandbox_error(str(exc))
                and _rem() >= 3000
            ):
                fallback_kwargs = dict(kwargs)
                fallback_kwargs["args"] = with_sandbox_fallback_args(launch_args)
                launched = p.chromium.launch(**fallback_kwargs)
                sandbox_fallback = True
                return launched
            raise

    # Check whether the bundled Playwright Chromium executable exists before attempting
    # to launch it, avoiding guaranteed exception overhead when using system Chrome.
    bundled_exec = None
    try:
        bundled_exec = p.chromium.executable_path
    except Exception:
        bundled_exec = None

    if bundled_exec and os.path.exists(bundled_exec):
        try:
            browser = _launch_chromium()
        except Exception as exc:
            launch_errors.append(f"bundled: {exc}")

    if browser is None:
        if system_chrome:
            engine = f"playwright:{os.path.basename(system_chrome)}"
            try:
                browser = _launch_chromium(executable_path=system_chrome)
            except Exception as exc:
                launch_errors.append(f"system: {exc}")
        elif not launch_errors:
            launch_errors.append(
                "Bundled Playwright Chromium is not installed and no system Chrome/Chromium was found"
            )

    if browser is None:
        raise RuntimeError("; ".join(launch_errors))

    return browser, engine, sandbox_fallback


def _unpack_text_extractor_result(raw):
    if isinstance(raw, dict):
        text = str(raw.get("text") or "")
        chrome_excluded = bool(raw.get("chrome_excluded"))
        try:
            body_total_chars = int(raw.get("body_total_chars") or 0)
        except Exception:
            body_total_chars = len(text.strip())
        return text, chrome_excluded, body_total_chars
    text = str(raw or "")
    return text, False, len(text.strip())


def _scaled_step_budget_ms(rem_ms_fn, timeout_secs, fraction, min_cap_ms, max_cap_ms, reserve_ms):
    """Compute a per-step timeout proportional to timeout_secs while keeping a reserve for subsequent steps."""
    rem = rem_ms_fn()
    if rem <= 0:
        return 0
    eff_reserve = min(reserve_ms, max(500, rem // 3))
    avail = max(0, rem - eff_reserve)
    if avail < 500 and rem >= 500:
        avail = max(500, rem - 250)
    scaled_cap = max(min_cap_ms, min(max_cap_ms, int(timeout_secs * 1000 * fraction)))
    return min(avail, scaled_cap)


def _extract_playwright_content(page, selector, extract_links, rem_ms, timeout_secs=45):
    title = ""
    extraction_error = None
    selector_warning = None
    selector_matched = False
    raw_text = ""
    chrome_excluded = False
    body_total_chars = 0
    raw_links = None
    page_signals = {}
    extract_opts = {"extractLinks": bool(extract_links), "includeSignals": True}

    def _consume_bundle(bundle):
        nonlocal title, raw_text, chrome_excluded, body_total_chars, raw_links, page_signals
        if isinstance(bundle, dict):
            title = str(bundle.get("title") or "")
            raw_text, chrome_excluded, body_total_chars = _unpack_text_extractor_result(bundle)
            if extract_links and bundle.get("links_payload") is not None:
                raw_links = bundle.get("links_payload")
            page_signals = {
                "signals": bundle.get("signals") if isinstance(bundle.get("signals"), dict) else None,
                "dom_link_count": bundle.get("dom_link_count"),
                "body_sample": str(bundle.get("body_sample") or ""),
            }
        else:
            raw_text, chrome_excluded, body_total_chars = _unpack_text_extractor_result(bundle)

    if selector:
        sel_timeout = _scaled_step_budget_ms(
            rem_ms,
            timeout_secs,
            fraction=0.35,
            min_cap_ms=10_000,
            max_cap_ms=45_000,
            reserve_ms=3_000,
        )
        if sel_timeout >= 500:
            try:
                loc = page.locator(selector).first
                # Wait ONCE for attachment so a missing selector never pays 2x timeout
                # across loc.evaluate() + fallback loc.inner_text().
                loc.wait_for(state="attached", timeout=sel_timeout)
                eval_timeout = max(500, min(5_000, rem_ms()))
                try:
                    extracted = loc.evaluate(PAGE_EXTRACT_JS, extract_opts, timeout=eval_timeout)
                    _consume_bundle(extracted)
                except Exception:
                    fallback_timeout = max(500, min(3_000, rem_ms()))
                    raw_text = loc.inner_text(timeout=fallback_timeout)
                    body_total_chars = len((raw_text or "").strip())
                    try:
                        title = page.title() or ""
                    except Exception:
                        pass
                selector_matched = True
            except Exception:
                selector_warning = (
                    f"selector {selector!r} did not match within {max(1, round(sel_timeout / 1000))}s; "
                    f"extracted full document body instead."
                )
        else:
            selector_warning = (
                f"selector {selector!r} timed out; extracted full document body instead."
            )
    if not selector_matched:
        try:
            extracted = page.evaluate(f"(opts) => ({PAGE_EXTRACT_JS})(null, opts)", extract_opts)
            _consume_bundle(extracted)
        except Exception:
            try:
                title = page.title() or ""
            except Exception:
                pass
            try:
                raw_text = page.evaluate("() => document.body ? document.body.innerText : ''")
                body_total_chars = len((raw_text or "").strip())
            except Exception as exc:
                extraction_error = f"Text extraction failed: {_redact_error_text(exc)}"
                raw_text = ""
                body_total_chars = 0
    text, raw_text_chars, worker_text_truncated = clean_text_with_stats(raw_text)

    links = []
    seen_links = {}
    seen_all_hrefs = set()
    js_overflow_links = 0
    links_dropped_over_limit = 0
    worker_links_truncated = False
    link_labels_truncated = False

    def _ingest_js_link_payload(payload):
        nonlocal js_overflow_links, links_dropped_over_limit, worker_links_truncated, link_labels_truncated
        if isinstance(payload, dict):
            items = payload.get("links") or []
            js_total = int(payload.get("total_links") or len(items))
            if payload.get("links_truncated") or js_total > len(items):
                worker_links_truncated = True
                js_overflow_links += max(0, js_total - len(items))
            if payload.get("labels_truncated"):
                link_labels_truncated = True
            try:
                links_dropped_over_limit += max(0, int(payload.get("links_dropped_over_limit") or 0))
            except Exception:
                pass
        elif isinstance(payload, list):
            items = payload
        else:
            items = []
        for item in items:
            if not isinstance(item, dict):
                continue
            norm_href, dropped_over_limit = _normalize_full_href_checked(item.get("href"))
            if dropped_over_limit:
                links_dropped_over_limit += 1
                continue
            full_label = _WHITESPACE_RE.sub(" ", str(item.get("text") or "")).strip()
            was_label_truncated = bool(item.get("label_truncated")) or len(full_label) > MAX_LINK_TEXT_CHARS
            label = full_label[:MAX_LINK_TEXT_CHARS]
            if not norm_href or not label or _SKIP_LINK_TEXT_RE.match(label):
                continue
            seen_all_hrefs.add(norm_href)
            existing = seen_links.get(norm_href)
            if existing is not None:
                if _should_upgrade_link_label(existing["text"], label):
                    existing["text"] = label
                    if was_label_truncated:
                        link_labels_truncated = True
            elif len(links) < MAX_LINKS:
                entry = {"text": label, "href": norm_href}
                seen_links[norm_href] = entry
                links.append(entry)
                if was_label_truncated:
                    link_labels_truncated = True
            else:
                worker_links_truncated = True

    if extract_links:
        if raw_links is None:
            if selector and selector_matched:
                link_cap = max(10_000, min(30_000, int(timeout_secs * 1000 * 0.25)))
                link_timeout = max(500, rem_ms(cap=link_cap))
                try:
                    raw_links = page.locator(selector).first.evaluate(
                        LINK_EXTRACTOR_JS,
                        timeout=link_timeout,
                    )
                except Exception:
                    try:
                        raw_links = page.evaluate(f"() => ({LINK_EXTRACTOR_JS})(null)")
                    except Exception:
                        raw_links = []
            else:
                try:
                    raw_links = page.evaluate(f"() => ({LINK_EXTRACTOR_JS})(null)")
                except Exception:
                    raw_links = []
        _ingest_js_link_payload(raw_links)

    iframe_urls = []
    seen_iframe_urls = set()
    frames_processed = 0
    iframes_omitted = 0
    try:
        all_frames = list(page.frames)
    except Exception:
        all_frames = []
    iframe_opts = {"extractLinks": bool(extract_links), "includeSignals": False}
    for frame in all_frames:
        if frame == page.main_frame:
            continue
        try:
            if frame.is_detached():
                continue
            frame_url = (frame.url or "").strip()
        except Exception:
            continue
        if not frame_url:
            continue
        norm_frame_url = _normalize_full_href(frame_url)
        if not norm_frame_url or _is_ad_or_tracker_iframe(norm_frame_url):
            continue
        if norm_frame_url not in seen_iframe_urls:
            seen_iframe_urls.add(norm_frame_url)
            iframe_urls.append(norm_frame_url)
        if selector_matched:
            continue
        if frames_processed >= MAX_IFRAMES:
            iframes_omitted += 1
            continue
        frame_budget = rem_ms(cap=IFRAME_EXTRACT_TIMEOUT_MS)
        if frame_budget < 250:
            iframes_omitted += 1
            continue
        frames_processed += 1
        f_links_payload = None
        try:
            body_loc = frame.locator("body").first
            f_extracted = body_loc.evaluate(
                f"(_el, opts) => ({PAGE_EXTRACT_JS})(null, opts)",
                iframe_opts,
                timeout=frame_budget,
            )
            f_raw_text, f_chrome_excluded, _f_body_chars = _unpack_text_extractor_result(f_extracted)
            if f_chrome_excluded:
                chrome_excluded = True
            if extract_links and isinstance(f_extracted, dict):
                f_links_payload = f_extracted.get("links_payload")
        except Exception:
            f_raw_text = ""
        f_text = _normalize_text_lines(f_raw_text)
        if f_text and f_text not in text:
            prefix = "\n\n" if (text or raw_text_chars > 0) else ""
            header = f"{prefix}[Embedded frame: {norm_frame_url}]\n"
            block = f"{header}{f_text}"
            raw_text_chars += len(block)
            remaining = MAX_TEXT_CHARS - len(text)
            if remaining >= len(block):
                text += block
            elif remaining > len(header):
                # Never slice inside the `[Embedded frame: <url>]\n` header.
                text += header + f_text[: remaining - len(header)]
                worker_text_truncated = True
            else:
                worker_text_truncated = True
            if raw_text_chars > MAX_TEXT_CHARS:
                worker_text_truncated = True
        if extract_links and f_links_payload is not None:
            _ingest_js_link_payload(f_links_payload)

    raw_link_count = len(seen_all_hrefs) + js_overflow_links
    truncation_meta = {
        "worker_text_truncated": worker_text_truncated,
        "raw_text_chars": raw_text_chars,
        "chrome_excluded": chrome_excluded,
        "body_total_chars": body_total_chars,
        "worker_links_truncated": worker_links_truncated,
        "raw_link_count": raw_link_count,
        "link_labels_truncated": link_labels_truncated,
        "links_dropped_over_limit": links_dropped_over_limit,
        "iframes_omitted": iframes_omitted,
    }
    return (
        title,
        text,
        links,
        iframe_urls,
        selector_matched,
        selector_warning,
        extraction_error,
        truncation_meta,
        page_signals,
    )


def _browse_with_playwright_browser(browser, engine, sandbox_fallback, req, deadline):
    url = req["url"]
    wait_selector = req.get("wait_selector")
    explicit_wait_ms = req.get("wait_ms") is not None
    wait_ms = max(0, min(30_000, int(req.get("wait_ms") if explicit_wait_ms else 1500)))
    actions = req.get("actions") or []
    extract_links = bool(req.get("extract_links", True))
    selector = req.get("selector")
    want_screenshot = bool(req.get("screenshot", False))
    full_page = bool(req.get("full_page", False))
    timeout_secs = max(5, min(180, int(req.get("timeout_seconds") or 45)))

    def rem_ms(cap=None):
        rem = int((deadline - time.monotonic()) * 1000)
        if cap is not None:
            rem = min(rem, cap)
        return rem

    dynamic_ua = build_user_agent(getattr(browser, "version", None))
    context_kwargs = {
        "viewport": {"width": 1440, "height": 900},
        "user_agent": dynamic_ua,
        "locale": "en-US",
        "service_workers": "block",  # Per Playwright docs: prevents SW bypassing context.route() SSRF guard
    }
    ignore_https_env = (os.environ.get("PERSONAS_IGNORE_HTTPS_ERRORS") or "").strip()
    if ignore_https_env == "1" or (
        ignore_https_env != "0"
        and _is_container_or_restricted_sandbox()
        and _env_ca_bundle_file() is not None
    ):
        context_kwargs["ignore_https_errors"] = True
    pw_proxy = _env_playwright_proxy()
    if pw_proxy:
        context_kwargs["proxy"] = pw_proxy
    try:
        context = browser.new_context(**context_kwargs)
    except TypeError:
        context_kwargs.pop("service_workers", None)
        context = browser.new_context(**context_kwargs)
    context_closing = False
    try:
        blocked_reason = []
        page = context.new_page()
        page.set_default_timeout(max(1000, rem_ms()))

        def _is_main_frame_request(request, default=False):
            try:
                return request.frame == page.main_frame
            except Exception:
                return default

        def _guard_route(route):
            if context_closing:
                return
            req_url = (route.request.url or "").strip()
            low_url = req_url.lower()
            is_nav = route.request.is_navigation_request()
            if low_url.startswith(("data:", "blob:", "about:")):
                if not (is_nav and _is_main_frame_request(route.request, default=False)) or low_url == "about:blank":
                    try:
                        route.continue_()
                    except Exception:
                        pass
                    return
            if not want_screenshot and not is_nav and route.request.resource_type in ("image", "media", "font"):
                try:
                    route.abort("blockedbyclient")
                except Exception:
                    pass
                return
            rem_secs = max(0.5, rem_ms() / 1000.0)
            dns_timeout = min(10.0, rem_secs) if is_nav else min(4.0, rem_secs)
            try:
                ok, reason, timed_out = check_url_allowed_in_route(
                    route, req_url, bypass_cache=is_nav, dns_timeout_secs=dns_timeout
                )
            except Exception:
                # Context/driver closed while DNS was in flight.
                return
            if context_closing:
                return
            if not ok:
                if is_nav and _is_main_frame_request(route.request, default=True) and not blocked_reason and not timed_out:
                    blocked_reason.append(reason)
                try:
                    route.abort("timedout" if timed_out else "blockedbyclient")
                except Exception:
                    pass
                return
            try:
                route.continue_()
            except Exception:
                pass

        context.route("**/*", _guard_route)

        # Static scheme/IP precheck (zero DNS); domain DNS is validated by _guard_route on navigation.
        pre_state, pre_payload = _precheck_url_static(url)
        if pre_state == "done" and not pre_payload[0]:
            raise BlockedUrlError(pre_payload[1])

        goto_timeout = rem_ms()
        if goto_timeout <= 0:
            raise TimeoutError(f"Overall browse timeout ({timeout_secs}s) exceeded before navigation")
        try:
            response = page.goto(url, wait_until="domcontentloaded", timeout=max(1000, goto_timeout))
        except Exception as exc:
            if blocked_reason:
                raise BlockedUrlError(blocked_reason[0]) from exc
            raise
        if blocked_reason:
            raise BlockedUrlError(blocked_reason[0])
        last_checked_url = page.url
        ok_final, final_reason = check_url_allowed(last_checked_url, bypass_cache=True)
        if not ok_final:
            raise BlockedUrlError(final_reason)
        http_status = response.status if response is not None else None
        content_type = response.headers.get("content-type") if response is not None else None

        wait_selector_warning = None
        wait_selector_elapsed_ms = 0
        if wait_selector:
            post_reserve = 3_000 + (3_000 if actions else 0) + (4_000 if want_screenshot else 0)
            ws_timeout = _scaled_step_budget_ms(
                rem_ms,
                timeout_secs,
                fraction=0.40,
                min_cap_ms=10_000,
                max_cap_ms=75_000,
                reserve_ms=post_reserve,
            )
            ws_started = time.monotonic()
            try:
                if ws_timeout < 500:
                    raise TimeoutError(f"overall timeout ({timeout_secs}s) exceeded")
                page.wait_for_selector(wait_selector, timeout=ws_timeout)
            except Exception:
                final_url = page.url
                title = ""
                try:
                    title = page.title() or ""
                except Exception:
                    pass
                sample_text = ""
                try:
                    sample_text = page.evaluate(
                        "() => document.body ? document.body.innerText.slice(0, 4000) : ''"
                    ) or ""
                except Exception:
                    pass
                bot_challenge = detect_bot_challenge(title, sample_text, http_status)
                if bot_challenge:
                    return _error_result(
                        "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly.",
                        engine=engine,
                        final_url=_strip_url_userinfo(final_url),
                        http_status=http_status,
                        content_type=content_type,
                        title=title,
                        bot_challenge_detected=True,
                        sandbox_fallback=sandbox_fallback,
                    )
                # Page loaded without a bot challenge; guessed CSS selectors should not
                # discard an already-loaded page — fall through and extract body content.
                wait_selector_warning = (
                    f"wait_selector {wait_selector!r} was not found within {max(1, round(ws_timeout / 1000))}s; "
                    f"extracted loaded page content anyway (omit wait_selector unless you know the exact CSS selector)."
                )
            finally:
                wait_selector_elapsed_ms = int((time.monotonic() - ws_started) * 1000)

        remaining_wait_ms = max(0, wait_ms - wait_selector_elapsed_ms)
        if remaining_wait_ms > 0:
            skip_default_wait = False
            if not explicit_wait_ms:
                try:
                    visible_chars = int(
                        page.evaluate(
                            "() => document.body ? (document.body.innerText || '').trim().length : 0"
                        )
                        or 0
                    )
                    if visible_chars >= 300:
                        skip_default_wait = True
                except Exception:
                    pass
            if not skip_default_wait:
                avail = rem_ms() - 1000
                if avail > 0:
                    page.wait_for_timeout(min(remaining_wait_ms, avail))

        actions_executed = 0
        action_error = None
        last_requested_url = url
        for idx, act in enumerate(actions):
            step_timeout = rem_ms()
            if step_timeout <= 500:
                action_error = (
                    f"Action #{idx + 1} ({act.get('kind')}): "
                    f"overall timeout ({timeout_secs}s) exceeded"
                )
                break
            try:
                kind = act.get("kind")
                if kind == "click":
                    page.locator(act["selector"]).first.click(timeout=step_timeout)
                elif kind == "fill":
                    page.locator(act["selector"]).first.fill(act["text"], timeout=step_timeout)
                elif kind == "press":
                    if act.get("selector"):
                        page.locator(act["selector"]).first.press(act["key"], timeout=step_timeout)
                    else:
                        page.keyboard.press(act["key"])
                elif kind == "scroll":
                    page.mouse.wheel(0, int(act.get("delta_y", 800)))
                elif kind == "wait":
                    ms = max(0, min(30_000, int(act.get("ms", 1000))))
                    actual_ms = min(ms, max(0, rem_ms() - 500))
                    if actual_ms > 0:
                        page.wait_for_timeout(actual_ms)
                elif kind == "select_option":
                    page.locator(act["selector"]).first.select_option(act["value"], timeout=step_timeout)
                elif kind == "goto":
                    goto_state, goto_payload = _precheck_url_static(act["url"])
                    if goto_state == "done" and not goto_payload[0]:
                        raise BlockedUrlError(goto_payload[1])
                    last_requested_url = act["url"]
                    resp2 = page.goto(act["url"], wait_until="domcontentloaded", timeout=step_timeout)
                    if blocked_reason:
                        raise BlockedUrlError(blocked_reason[0])
                    if resp2 is not None:
                        http_status = resp2.status
                        content_type = resp2.headers.get("content-type")
                else:
                    raise ValueError(f"Unknown browser action kind: {kind!r}")
                actions_executed += 1
                settle_ms = min(400, max(0, rem_ms() - 500))
                if settle_ms > 0:
                    page.wait_for_timeout(settle_ms)
                if blocked_reason:
                    raise BlockedUrlError(blocked_reason[0])
                cur_url = page.url
                if cur_url != last_checked_url:
                    ok_after, after_reason = check_url_allowed(cur_url, bypass_cache=True)
                    if not ok_after:
                        raise BlockedUrlError(after_reason)
                    last_checked_url = cur_url
            except BlockedUrlError:
                raise
            except Exception as exc:
                action_error = f"Action #{idx + 1} ({act.get('kind')}): {_redact_error_text(exc)}"
                break

        def _inspect_signals(cur_title, cur_text, cur_links, page_signals=None):
            cur_final_url = page.url
            sig_map = (page_signals or {}).get("signals")
            if isinstance(sig_map, dict):
                has_pw = bool(sig_map.get("hasPassword"))
                has_login_form = bool(sig_map.get("hasLoginForm"))
                has_login_input = bool(sig_map.get("hasLoginInput"))
                login_modal_text = str(sig_map.get("loginModalText") or "")
            else:
                has_pw = False
                has_login_form = False
                has_login_input = False
                login_modal_text = ""
            dom_link_count = None
            if not extract_links:
                raw_dlc = (page_signals or {}).get("dom_link_count")
                if raw_dlc is not None:
                    try:
                        dom_link_count = int(raw_dlc)
                    except Exception:
                        dom_link_count = 0
                else:
                    try:
                        dom_link_count = int(
                            page.evaluate("() => document.querySelectorAll('a[href]').length") or 0
                        )
                    except Exception:
                        dom_link_count = 0
            bot_hit = detect_bot_challenge(cur_title, cur_text, http_status)
            if not bot_hit and (
                not cur_text or len(cur_text) < 2000 or (http_status in (403, 429))
            ):
                body_sample = str((page_signals or {}).get("body_sample") or "")
                if not body_sample:
                    try:
                        body_sample = page.evaluate(
                            "() => document.body ? document.body.innerText.slice(0, 4000) : ''"
                        ) or ""
                    except Exception:
                        body_sample = ""
                if body_sample:
                    bot_hit = detect_bot_challenge(cur_title, body_sample, http_status)
            login_hit = detect_login_wall(
                last_requested_url,
                cur_final_url,
                cur_title,
                cur_text,
                has_password_input=has_pw,
                http_status=http_status,
                has_login_input=has_login_input,
                has_login_form=has_login_form,
                modal_text=login_modal_text,
            )
            empty_hit = detect_empty_shell(
                cur_text,
                cur_links,
                content_type,
                http_status=http_status,
                dom_link_count=dom_link_count,
            )
            return cur_final_url, bot_hit, login_hit, empty_hit

        if blocked_reason:
            raise BlockedUrlError(blocked_reason[0])
        cur_url = page.url
        if cur_url != last_checked_url:
            ok_before_extract, before_extract_reason = check_url_allowed(cur_url, bypass_cache=True)
            if not ok_before_extract:
                raise BlockedUrlError(before_extract_reason)
            last_checked_url = cur_url

        (
            title,
            text,
            links,
            iframe_urls,
            selector_matched,
            selector_warning,
            extraction_error,
            truncation_meta,
            page_signals,
        ) = _extract_playwright_content(page, selector, extract_links, rem_ms, timeout_secs=timeout_secs)
        final_url, bot_challenge, login_wall, empty_shell = _inspect_signals(
            title, text, links, page_signals=page_signals
        )

        if (
            empty_shell
            and not bot_challenge
            and not login_wall
            and extraction_error is None
        ):
            growth_wait = min(3000, max(0, rem_ms() - 250))
            if growth_wait >= 250:
                prev_len = len(text)
                try:
                    page.wait_for_function(
                        "(prevLen) => document.body && ((document.body.innerText || '').trim().length > Math.max(prevLen + 40, 80))",
                        arg=prev_len,
                        timeout=growth_wait,
                    )
                except Exception:
                    pass
                if blocked_reason:
                    raise BlockedUrlError(blocked_reason[0])
                cur_url = page.url
                if cur_url != last_checked_url:
                    ok_post_growth, post_growth_reason = check_url_allowed(cur_url, bypass_cache=True)
                    if not ok_post_growth:
                        raise BlockedUrlError(post_growth_reason)
                    last_checked_url = cur_url
                (
                    title,
                    text,
                    links,
                    iframe_urls,
                    selector_matched,
                    selector_warning,
                    extraction_error,
                    truncation_meta,
                    page_signals,
                ) = _extract_playwright_content(page, selector, extract_links, rem_ms, timeout_secs=timeout_secs)
                final_url, bot_challenge, login_wall, empty_shell = _inspect_signals(
                    title, text, links, page_signals=page_signals
                )

        screenshot_b64 = None
        if want_screenshot:
            shot_cap = max(15_000, min(45_000, int(timeout_secs * 1000 * 0.35)))
            shot_timeout = rem_ms(cap=shot_cap)
            if shot_timeout < 500:
                if extraction_error is None:
                    extraction_error = f"Screenshot failed: overall timeout ({timeout_secs}s) exceeded"
            else:
                try:
                    png = page.screenshot(full_page=full_page, type="png", timeout=shot_timeout)
                    screenshot_b64 = base64.b64encode(png).decode("ascii")
                except Exception as exc:
                    if extraction_error is None:
                        extraction_error = f"Screenshot failed: {_redact_error_text(exc)}"

        if bot_challenge:
            error = "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly."
        elif login_wall:
            error = "Page redirected to or presented a login/authentication wall; content is gated behind sign-in."
        elif empty_shell:
            error = "Page rendered as an empty or JavaScript-required shell with no substantive content."
        else:
            error = action_error or extraction_error
            if http_status is not None and http_status >= 400 and error is None:
                error = f"HTTP {http_status}"

        ok = (
            (http_status is None or http_status < 400)
            and action_error is None
            and extraction_error is None
            and not bot_challenge
            and not login_wall
            and not empty_shell
        )
        res = {
            "success": ok,
            "engine": engine,
            "final_url": _strip_url_userinfo(final_url),
            "http_status": http_status,
            "content_type": content_type,
            "title": title,
            "text": text,
            "links": links,
            "iframe_urls": iframe_urls,
            "worker_text_truncated": truncation_meta["worker_text_truncated"],
            "raw_text_chars": truncation_meta["raw_text_chars"],
            "chrome_excluded": truncation_meta["chrome_excluded"],
            "body_total_chars": truncation_meta["body_total_chars"],
            "worker_links_truncated": truncation_meta["worker_links_truncated"],
            "raw_link_count": truncation_meta["raw_link_count"],
            "link_labels_truncated": truncation_meta["link_labels_truncated"],
            "links_dropped_over_limit": truncation_meta["links_dropped_over_limit"],
            "iframes_omitted": truncation_meta["iframes_omitted"],
            "actions_executed": actions_executed,
            "action_error": action_error,
            "bot_challenge_detected": bot_challenge,
            "login_wall_detected": login_wall,
            "empty_shell_detected": empty_shell,
            "screenshot_base64": screenshot_b64,
            "error": _redact_error_text(error) if error else None,
        }
        warnings = [w for w in (wait_selector_warning, selector_warning) if w]
        if warnings:
            res["warning"] = " ".join(warnings)
        if sandbox_fallback:
            res["sandbox_fallback"] = True
        return res
    finally:
        context_closing = True
        try:
            context.unroute_all(behavior="ignoreErrors")
        except Exception:
            pass
        try:
            context.close()
        except Exception:
            pass


def browse_with_playwright(req, deadline=None):
    from playwright.sync_api import sync_playwright

    timeout_secs = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    if deadline is None:
        deadline = time.monotonic() + timeout_secs

    def rem_ms(cap=None):
        rem = int((deadline - time.monotonic()) * 1000)
        if cap is not None:
            rem = min(rem, cap)
        return rem

    with sync_playwright() as p:
        browser, engine, sandbox_fallback = _launch_playwright_browser(p, rem_ms_fn=rem_ms)
        try:
            return _browse_with_playwright_browser(browser, engine, sandbox_fallback, req, deadline)
        finally:
            try:
                browser.close()
            except Exception:
                pass


def _should_upgrade_link_label(old_label, new_label):
    if not new_label or new_label == old_label:
        return False
    old_generic = bool(_GENERIC_LINK_LABEL_RE.match(old_label))
    new_generic = bool(_GENERIC_LINK_LABEL_RE.match(new_label))
    if old_generic and not new_generic:
        return True
    if not old_generic and new_generic:
        return False
    return len(old_label) <= 24 and len(new_label) > len(old_label) + 4


_HTML_SKIP_TAGS = frozenset({
    "script", "style", "noscript", "svg", "template", "option", "optgroup", "datalist",
})
_HTML_PARA_TAGS = frozenset({
    "p", "h1", "h2", "h3", "h4", "h5", "h6", "section", "article", "blockquote", "pre", "hr",
})
_HTML_BLOCK_TAGS = frozenset({
    "div", "br", "li", "tr", "header", "footer", "nav", "aside", "main", "table", "ul", "ol",
    "dt", "dd", "figcaption", "form",
})
_HTML_INLINE_SPACE_TAGS = frozenset({"a", "td", "th", "button", "label"})
_HTML_CHROME_TAGS = frozenset({"header", "nav", "footer", "aside"})
_HTML_CHROME_ROLES = frozenset({"banner", "navigation", "contentinfo", "complementary"})
_HTML_HEADING_TAGS = frozenset({"h1", "h2", "h3", "h4", "legend"})
_HTML_VOID_TAGS = frozenset({
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta",
    "param", "source", "track", "wbr",
})


class SimpleHtmlExtractor(HTMLParser):
    def __init__(self, base_url):
        super().__init__(convert_charrefs=True)
        self.base_url = base_url
        self.skip_stack = []
        self.main_stack = []
        self.chrome_stack = []
        self.modal_stack = []
        self.form_stack = []
        self._heading_stack = []
        self._button_stack = []
        self._in_heading = False
        self._in_button = False
        self.in_title = False
        self.title_parts = []
        self.text_parts = []
        self.main_text_parts = []
        self.non_chrome_text_parts = []
        self.in_a = False
        self.a_href = None
        self.a_parts = []
        self.a_in_main = False
        self.a_in_chrome = False
        self.links = []
        self.iframe_urls = []
        self._iframe_url_set = set()
        self.total_iframe_count = 0
        self.has_password_input = False
        self.has_login_input = False
        self.has_login_form = False
        self.raw_link_count = 0
        self.links_dropped_over_limit = 0
        self._link_records = []
        self._links_by_href = {}

    def _append_text(self, chunk):
        self.text_parts.append(chunk)
        if self.main_stack:
            self.main_text_parts.append(chunk)
        if not self.chrome_stack:
            self.non_chrome_text_parts.append(chunk)

    @staticmethod
    def _track_start(stack, t):
        if stack and stack[-1]["tag"] == t:
            stack[-1]["nested"] += 1

    @staticmethod
    def _track_end(stack, t):
        if stack and stack[-1]["tag"] == t:
            stack[-1]["nested"] -= 1
            if stack[-1]["nested"] <= 0:
                stack.pop()

    def _finalize_form(self, form):
        if form["has_file_input"]:
            return
        if form["in_chrome"] and not form["in_modal"]:
            return
        if form["has_password"]:
            self.has_password_input = True
            self.has_login_form = True
            return
        if not form["has_identifier"]:
            return
        form_meta = form["meta"]
        hints_text = " ".join(form["hints"])
        headings_text = " ".join(form["headings"])
        buttons_text = " ".join(form["buttons"])
        cta_text = f"{headings_text} {buttons_text}"
        combined_context = f"{form_meta} {hints_text} {cta_text}"

        has_strong_ac = bool(form["has_username_ac"])
        has_login_action = bool(_HTML_LOGIN_ACTION_RE.search(form_meta))
        has_login_cta = bool(_HTML_LOGIN_CTA_RE.search(cta_text))
        looks_non_login = bool(_HTML_NON_LOGIN_FORM_RE.search(combined_context))

        if looks_non_login and not has_login_action and not has_strong_ac:
            return

        if has_strong_ac or has_login_action or has_login_cta:
            self.has_login_form = True
            self.has_login_input = True
        elif not looks_non_login:
            self.has_login_input = True

    def close(self):
        super().close()
        while self.form_stack:
            self._finalize_form(self.form_stack.pop())

    def handle_starttag(self, tag, attrs):
        t = tag.lower()
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        is_void = t in _HTML_VOID_TAGS

        if self.skip_stack:
            if not is_void:
                self._track_start(self.skip_stack, t)
            return

        is_hidden = (
            "hidden" in attr_map
            or attr_map.get("aria-hidden", "").strip().lower() == "true"
            or (t == "dialog" and "open" not in attr_map)
            or bool(_STYLE_HIDDEN_RE.search(attr_map.get("style", "")))
        )
        if t in _HTML_SKIP_TAGS or is_hidden:
            if not is_void:
                self.skip_stack.append({"tag": t, "nested": 1})
            return

        role = attr_map.get("role", "").strip().lower()
        aria_modal = attr_map.get("aria-modal", "").strip().lower() == "true"
        if not is_void:
            if (t == "dialog" and "open" in attr_map) or role == "dialog" or aria_modal:
                self.modal_stack.append({"tag": t, "nested": 1})
            else:
                self._track_start(self.modal_stack, t)

            if t == "main" or role == "main":
                self.main_stack.append({"tag": t, "nested": 1})
            else:
                self._track_start(self.main_stack, t)
                if not self.main_stack:
                    if t in _HTML_CHROME_TAGS or role in _HTML_CHROME_ROLES:
                        self.chrome_stack.append({"tag": t, "nested": 1})
                    else:
                        self._track_start(self.chrome_stack, t)

            if t == "form":
                form_meta = " ".join(
                    attr_map.get(k, "")
                    for k in ("action", "id", "name", "class", "aria-label", "data-testid")
                )
                self.form_stack.append({
                    "meta": form_meta,
                    "in_chrome": bool(self.chrome_stack),
                    "in_main": bool(self.main_stack),
                    "in_modal": bool(self.modal_stack),
                    "has_password": False,
                    "has_identifier": False,
                    "has_username_ac": False,
                    "has_file_input": False,
                    "hints": [],
                    "headings": [],
                    "buttons": [],
                })

            if t in _HTML_HEADING_TAGS or role == "heading":
                self._heading_stack.append({"tag": t, "nested": 1})
                if self.form_stack:
                    self.form_stack[-1]["headings"].append(" ")
            else:
                self._track_start(self._heading_stack, t)
            self._in_heading = bool(self._heading_stack)

            if t == "button" or role == "button":
                self._button_stack.append({"tag": t, "nested": 1})
                if self.form_stack:
                    self.form_stack[-1]["buttons"].append(" ")
                    btn_aria = attr_map.get("aria-label", "").strip()
                    if btn_aria:
                        self.form_stack[-1]["buttons"].append(btn_aria)
                        self.form_stack[-1]["buttons"].append(" ")
            else:
                self._track_start(self._button_stack, t)
            self._in_button = bool(self._button_stack)

        if t == "input" and "disabled" not in attr_map:
            input_type = attr_map.get("type", "").strip().lower()
            cur_form = self.form_stack[-1] if self.form_stack else None
            if input_type == "file":
                if cur_form is not None:
                    cur_form["has_file_input"] = True
            elif input_type in ("submit", "button"):
                btn_label = " ".join(
                    p for p in (attr_map.get("value", ""), attr_map.get("aria-label", "")) if p
                ).strip()
                if cur_form is not None and btn_label:
                    cur_form["buttons"].append(btn_label)
            elif input_type not in ("hidden", "checkbox", "radio"):
                in_chrome_only = bool(self.chrome_stack) and not bool(self.modal_stack)
                if input_type == "password":
                    if not in_chrome_only:
                        self.has_password_input = True
                        self.has_login_form = True
                        if cur_form is not None:
                            cur_form["has_password"] = True
                else:
                    ac = attr_map.get("autocomplete", "").strip().lower()
                    hint = " ".join(
                        attr_map.get(k, "")
                        for k in ("name", "id", "autocomplete", "placeholder", "aria-label")
                    )
                    is_email_or_id = (
                        input_type == "email"
                        or (
                            input_type in ("", "text", "tel")
                            and bool(_HTML_LOGIN_INPUT_HINT_RE.search(hint))
                        )
                    )
                    if is_email_or_id and not in_chrome_only:
                        if cur_form is not None:
                            cur_form["has_identifier"] = True
                            if hint.strip():
                                cur_form["hints"].append(hint)
                            if _HTML_STRONG_AUTH_AC_RE.search(ac):
                                cur_form["has_username_ac"] = True
                        elif not _HTML_NON_LOGIN_FORM_RE.search(hint):
                            if _HTML_STRONG_AUTH_AC_RE.search(ac):
                                self.has_login_form = True
                                self.has_login_input = True
                            else:
                                self.has_login_input = True

        if t == "iframe":
            raw_src = attr_map.get("src", "").strip()
            if (
                raw_src
                and not raw_src.startswith("#")
                and not raw_src.lower().startswith(("javascript:", "data:", "blob:", "about:"))
            ):
                resolved_src = urllib.parse.urljoin(self.base_url, raw_src)
                norm_src = _normalize_full_href(resolved_src)
                if (
                    norm_src
                    and not _is_ad_or_tracker_iframe(norm_src)
                    and norm_src not in self._iframe_url_set
                ):
                    self._iframe_url_set.add(norm_src)
                    self.total_iframe_count += 1
                    if len(self.iframe_urls) < MAX_LINKS:
                        self.iframe_urls.append(norm_src)

        if t == "title":
            self.in_title = True
        elif t in _HTML_PARA_TAGS:
            self._append_text("\n\n")
        elif t in _HTML_BLOCK_TAGS:
            self._append_text("\n")
        elif t in _HTML_INLINE_SPACE_TAGS:
            self._append_text(" ")

        if t == "a":
            raw_href = attr_map.get("href", "").strip()
            if (
                raw_href
                and not raw_href.startswith("#")
                and not raw_href.lower().startswith("javascript:")
            ):
                self.raw_link_count += 1
                self.in_a = True
                self.a_href = urllib.parse.urljoin(self.base_url, raw_href)
                self.a_parts = []
                self.a_in_main = bool(self.main_stack)
                self.a_in_chrome = bool(self.chrome_stack)

    def handle_endtag(self, tag):
        t = tag.lower()
        if self.skip_stack:
            self._track_end(self.skip_stack, t)
            return

        if t == "title":
            self.in_title = False
        elif t == "a" and self.in_a:
            href = (self.a_href or "").strip()
            full_label = _WHITESPACE_RE.sub(" ", "".join(self.a_parts)).strip()
            label_truncated = len(full_label) > MAX_LINK_TEXT_CHARS
            label = full_label[:MAX_LINK_TEXT_CHARS]
            if (
                label
                and not _SKIP_LINK_TEXT_RE.match(label)
                and (href.startswith("http://") or href.startswith("https://"))
            ):
                norm_href, dropped_over_limit = _normalize_full_href_checked(href)
                if dropped_over_limit:
                    self.links_dropped_over_limit += 1
                if norm_href:
                    existing = self._links_by_href.get(norm_href)
                    if existing is not None:
                        if self.a_in_main and not existing["in_main"]:
                            existing["in_main"] = True
                        if not self.a_in_chrome and existing["in_chrome"]:
                            existing["in_chrome"] = False
                        if _should_upgrade_link_label(existing["text"], label):
                            existing["text"] = label
                            existing["label_truncated"] = label_truncated
                    else:
                        rec = {
                            "text": label,
                            "href": norm_href,
                            "in_main": self.a_in_main,
                            "in_chrome": self.a_in_chrome,
                            "label_truncated": label_truncated,
                        }
                        self._links_by_href[norm_href] = rec
                        self._link_records.append(rec)
            self.in_a = False
            self.a_href = None
            self.a_parts = []
            self._append_text(" ")
        elif t in _HTML_PARA_TAGS:
            self._append_text("\n\n")
        elif t in _HTML_BLOCK_TAGS:
            self._append_text("\n")
        elif t in _HTML_INLINE_SPACE_TAGS:
            self._append_text(" ")

        self._track_end(self._heading_stack, t)
        self._in_heading = bool(self._heading_stack)
        self._track_end(self._button_stack, t)
        self._in_button = bool(self._button_stack)
        if t == "form" and self.form_stack:
            self._finalize_form(self.form_stack.pop())
        self._track_end(self.modal_stack, t)
        self._track_end(self.main_stack, t)
        self._track_end(self.chrome_stack, t)

    def handle_data(self, data):
        if self.skip_stack:
            return
        if self.in_title:
            self.title_parts.append(data)
        else:
            self._append_text(data)
            if self.in_a:
                self.a_parts.append(data)
            if self.form_stack:
                if self._in_heading:
                    self.form_stack[-1]["headings"].append(data)
                if self._in_button:
                    self.form_stack[-1]["buttons"].append(data)


def _extract_html_document_full(html_text, base_url, extract_links=True):
    parser = SimpleHtmlExtractor(base_url)
    parser.feed(html_text)
    parser.close()
    title = _WHITESPACE_RE.sub(" ", "".join(parser.title_parts)).strip()
    all_text = _normalize_text_lines("".join(parser.text_parts))
    main_text = _normalize_text_lines("".join(parser.main_text_parts))
    non_chrome_text = _normalize_text_lines("".join(parser.non_chrome_text_parts))

    body_total_chars = len(all_text)
    use_main = bool(
        main_text
        and len(main_text) >= 160
        and (len(main_text) >= len(all_text) * 0.20 or len(all_text) <= 2000)
    )
    if use_main:
        chosen_text = main_text
        chrome_excluded = len(main_text) < body_total_chars
    elif (
        non_chrome_text
        and len(non_chrome_text) >= 160
        and len(non_chrome_text) >= len(all_text) * 0.50
    ):
        chosen_text = non_chrome_text
        chrome_excluded = len(non_chrome_text) < body_total_chars
    else:
        chosen_text = all_text
        chrome_excluded = False

    raw_text_chars = len(chosen_text)
    worker_text_truncated = raw_text_chars > MAX_TEXT_CHARS
    text = chosen_text[:MAX_TEXT_CHARS] if worker_text_truncated else chosen_text

    if extract_links:
        recs = parser._link_records
        if use_main:
            ordered = [r for r in recs if r["in_main"]] + [r for r in recs if not r["in_main"]]
        else:
            ordered = [r for r in recs if not r["in_chrome"]] + [r for r in recs if r["in_chrome"]]
        unique_link_count = len(ordered)
        worker_links_truncated = unique_link_count > MAX_LINKS
        kept = ordered[:MAX_LINKS]
        links = [{"text": r["text"], "href": r["href"]} for r in kept]
        link_labels_truncated = any(r.get("label_truncated") for r in kept)
    else:
        unique_link_count = 0
        worker_links_truncated = False
        links = []
        link_labels_truncated = False

    truncation_meta = {
        "worker_text_truncated": worker_text_truncated,
        "raw_text_chars": raw_text_chars,
        "chrome_excluded": chrome_excluded,
        "body_total_chars": body_total_chars,
        "worker_links_truncated": worker_links_truncated,
        "raw_link_count": unique_link_count,
        "link_labels_truncated": link_labels_truncated,
        "links_dropped_over_limit": parser.links_dropped_over_limit if extract_links else 0,
        # Static HTTP retrieval never fetches or renders embedded iframes.
        "iframes_omitted": parser.total_iframe_count,
    }
    return (
        title,
        text,
        links,
        parser.iframe_urls,
        parser.has_password_input,
        parser.has_login_input,
        parser.has_login_form,
        parser.raw_link_count,
        truncation_meta,
    )


def browse_with_http(req, deadline=None, opener=None):
    """SSRF-guarded, IP-pinned, bounded, gzip/deflate-capable HTTP document browse fallback."""
    url = str(req.get("url") or "").strip()
    ok_url, reason, hop_ips = resolve_and_check_url(url, bypass_cache=True)
    if not ok_url:
        return _error_result(
            _redact_error_text(reason),
            engine="guard",
            final_url=_strip_url_userinfo(url),
        )
    if req.get("actions"):
        return _error_result(
            "Interactive browser actions require the Python `playwright` package in the host Python environment outside the workspace (install on the host, for example `pip install --user playwright && playwright install chromium`).",
            engine="urllib-http",
            final_url=_strip_url_userinfo(url),
        )
    if req.get("screenshot"):
        return _error_result(
            "Rendered PNG screenshots require the Python `playwright` package in the host Python environment outside the workspace (install on the host, for example `pip install --user playwright && playwright install chromium`).",
            engine="urllib-http",
            final_url=_strip_url_userinfo(url),
        )

    timeout_s = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    if deadline is None:
        deadline = time.monotonic() + timeout_s
    extract_links = bool(req.get("extract_links", True))

    current_url = url
    current_ips = hop_ips
    visited = {current_url}
    http_status = None
    content_type = None
    content_encoding = None
    raw_body = b""
    decomp_warning = None

    try:
        for hops in range(MAX_HTTP_REDIRECTS + 1):
            rem = deadline - time.monotonic()
            if rem <= 0.5:
                raise TimeoutError(f"Overall browse timeout ({timeout_s}s) exceeded")
            hop_timeout = max(1.0, min(30.0, rem))
            if opener is not None:
                hop_opener = opener
            else:
                hop_host = (urllib.parse.urlsplit(current_url).hostname or "").strip().rstrip(".")
                hop_opener = urllib.request.build_opener(
                    _NoRedirectHandler(),
                    _PinnedHTTPHandler(hop_host, current_ips),
                    _PinnedHTTPSHandler(hop_host, current_ips),
                )
            http_req = urllib.request.Request(
                current_url,
                headers={
                    "User-Agent": USER_AGENT,
                    "Accept": ACCEPT_HEADER,
                    "Accept-Language": "en-US,en;q=0.9",
                    "Accept-Encoding": ACCEPT_ENCODING,
                },
                method="GET",
            )
            try:
                resp = hop_opener.open(http_req, timeout=hop_timeout)
            except urllib.error.HTTPError as exc:
                http_status = getattr(exc, "code", None)
                headers = getattr(exc, "headers", None)
                if headers is not None:
                    content_type = headers.get("Content-Type")
                    content_encoding = headers.get("Content-Encoding")
                try:
                    raw_body = read_bounded_http_body(exc, deadline=deadline)
                except Exception:
                    raw_body = b""
                finally:
                    try:
                        exc.close()
                    except Exception:
                        pass
                break

            try:
                status = getattr(resp, "status", None)
                if status is None and hasattr(resp, "getcode"):
                    status = resp.getcode()
                http_status = int(status) if status is not None else 200
                headers = getattr(resp, "headers", None)
                location = headers.get("Location") if headers is not None else None
                if http_status in (301, 302, 303, 307, 308) and location:
                    if hops >= MAX_HTTP_REDIRECTS:
                        raise RuntimeError(
                            f"Exceeded maximum of {MAX_HTTP_REDIRECTS} HTTP redirects"
                        )
                    next_url = urllib.parse.urljoin(current_url, location.strip())
                    ok_next, next_reason, next_ips = resolve_and_check_url(
                        next_url, bypass_cache=True
                    )
                    if not ok_next:
                        raise BlockedUrlError(next_reason)
                    if next_url in visited:
                        raise RuntimeError("HTTP redirect loop detected")
                    visited.add(next_url)
                    current_url = next_url
                    current_ips = next_ips
                    continue

                if headers is not None:
                    content_type = headers.get("Content-Type")
                    content_encoding = headers.get("Content-Encoding")
                resp_url = getattr(resp, "url", None) or (
                    resp.geturl() if hasattr(resp, "geturl") else None
                )
                if resp_url and resp_url != current_url:
                    ok_resp, resp_reason, _resp_ips = resolve_and_check_url(
                        resp_url, bypass_cache=True
                    )
                    if not ok_resp:
                        raise BlockedUrlError(resp_reason)
                    current_url = resp_url
                raw_body = read_bounded_http_body(resp, deadline=deadline)
                break
            finally:
                try:
                    resp.close()
                except Exception:
                    pass

        try:
            decompressed = decompress_http_body(raw_body, content_encoding) if raw_body else b""
        except Exception as decomp_exc:
            if http_status is not None and http_status >= 400:
                # Preserve HTTP 4xx/5xx status (e.g. 403/404) instead of masking it with a
                # Content-Encoding error when CDNs ignore Accept-Encoding on error pages.
                decompressed = b""
                decomp_warning = (
                    f"HTTP {http_status} body could not be decompressed "
                    f"({_redact_error_text(decomp_exc)})."
                )
            else:
                raise
    except BlockedUrlError as exc:
        return _error_result(
            _redact_error_text(exc),
            engine="guard",
            final_url=_strip_url_userinfo(current_url),
        )
    except Exception as exc:
        return _error_result(
            f"HTTP retrieval failed: {_redact_error_text(exc)}",
            engine="urllib-http",
            final_url=_strip_url_userinfo(current_url),
            http_status=http_status,
            content_type=content_type,
        )

    decoded_text = decode_http_text(decompressed, content_type)
    ct_lower = (content_type or "").lower()
    is_plain = ct_lower.startswith("text/plain") or ct_lower.startswith("application/json")
    has_password_input = False
    has_login_input = False
    has_login_form = False
    raw_dom_link_count = None
    if is_plain:
        title = ""
        text, raw_text_chars, worker_text_truncated = clean_text_with_stats(decoded_text)
        links = []
        iframe_urls = []
        truncation_meta = {
            "worker_text_truncated": worker_text_truncated,
            "raw_text_chars": raw_text_chars,
            "chrome_excluded": False,
            "body_total_chars": raw_text_chars,
            "worker_links_truncated": False,
            "raw_link_count": 0,
            "link_labels_truncated": False,
            "links_dropped_over_limit": 0,
            "iframes_omitted": 0,
        }
    else:
        (
            title,
            text,
            links,
            iframe_urls,
            has_password_input,
            has_login_input,
            has_login_form,
            raw_dom_link_count,
            truncation_meta,
        ) = _extract_html_document_full(
            decoded_text, current_url, extract_links=extract_links
        )

    bot_challenge = detect_bot_challenge(title, text, http_status)
    login_wall = detect_login_wall(
        url,
        current_url,
        title,
        text,
        has_password_input=has_password_input,
        http_status=http_status,
        has_login_input=has_login_input,
        has_login_form=has_login_form,
    )
    empty_shell = detect_empty_shell(
        text,
        links,
        content_type,
        http_status=http_status,
        dom_link_count=None if extract_links else raw_dom_link_count,
    )
    error = None
    if bot_challenge:
        error = "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly."
    elif login_wall:
        error = "Page redirected to or presented a login/authentication wall; content is gated behind sign-in."
    elif empty_shell:
        error = "Page rendered as an empty or JavaScript-required shell with no substantive content."
    elif http_status is not None and http_status >= 400:
        error = f"HTTP {http_status}"

    ok = (
        (http_status is None or http_status < 400)
        and not bot_challenge
        and not login_wall
        and not empty_shell
    )
    res = {
        "success": ok,
        "engine": "urllib-http",
        "final_url": _strip_url_userinfo(current_url),
        "http_status": http_status,
        "content_type": content_type,
        "title": title,
        "text": text,
        "links": links,
        "iframe_urls": iframe_urls,
        "worker_text_truncated": truncation_meta["worker_text_truncated"],
        "raw_text_chars": truncation_meta["raw_text_chars"],
        "chrome_excluded": truncation_meta["chrome_excluded"],
        "body_total_chars": truncation_meta["body_total_chars"],
        "worker_links_truncated": truncation_meta["worker_links_truncated"],
        "raw_link_count": truncation_meta["raw_link_count"],
        "link_labels_truncated": truncation_meta["link_labels_truncated"],
        "links_dropped_over_limit": truncation_meta["links_dropped_over_limit"],
        "iframes_omitted": truncation_meta["iframes_omitted"],
        "actions_executed": 0,
        "action_error": None,
        "bot_challenge_detected": bot_challenge,
        "login_wall_detected": login_wall,
        "empty_shell_detected": empty_shell,
        "screenshot_base64": None,
        "error": error,
    }
    if decomp_warning:
        res["warning"] = decomp_warning
    return res


def _can_use_http_fallback(req):
    return (
        not req.get("actions")
        and not req.get("screenshot")
        and not req.get("wait_selector")
        and not req.get("selector")
    )


def _http_fallback_usable(http_res, *, after_playwright_error=False):
    if http_res.get("engine") == "guard":
        return True
    if http_res.get("success"):
        return True
    if after_playwright_error:
        # Static HTTP cannot execute JS: never mask a real Playwright crash/timeout/launch
        # error with an empty JS shell, a plain 200 failure, or a urllib-only 403/429 block.
        if http_res.get("empty_shell_detected"):
            return False
        if http_res.get("login_wall_detected"):
            return True
        status = http_res.get("http_status")
        return status in (401, 404, 410, 451)
    return bool(
        http_res.get("bot_challenge_detected")
        or http_res.get("login_wall_detected")
        or http_res.get("empty_shell_detected")
        or http_res.get("http_status") is not None
    )


_DEAD_BROWSER_IPC_MARKERS = (
    "target page, context or browser has been closed",
    "browser has been closed",
    "browser closed",
    "target closed",
    "target crashed",
    "page crashed",
    "connection closed",
    "connection reset",
    "broken pipe",
    "epipe",
    "econnreset",
    "pipe closed",
    "driver closed",
    "channel closed",
    "unexpected eof",
    "browser has disconnected",
    "browser disconnected",
    "target disconnected",
    "driver disconnected",
    "connection disconnected",
    "websocket disconnected",
)
_DEAD_BROWSER_EOF_RE = re.compile(r"\beof\b")


def _is_dead_browser_or_ipc_error(exc, browser=None):
    if isinstance(exc, (BrokenPipeError, ConnectionResetError, EOFError)):
        return True
    if browser is not None:
        try:
            if not browser.is_connected():
                return True
        except Exception:
            return True
    msg = str(exc or "").lower()
    if "net::err_" in msg:
        return False
    return (
        any(marker in msg for marker in _DEAD_BROWSER_IPC_MARKERS)
        or bool(_DEAD_BROWSER_EOF_RE.search(msg))
    )


class _PlaywrightDaemonSession:
    """Maintains one live Playwright browser across requests with isolated contexts and bounded recycling."""

    def __init__(self):
        self.pw_cm = None
        self.pw = None
        self.browser = None
        self.engine = "playwright-chromium"
        self.sandbox_fallback = False
        self.contexts_used = 0
        self.last_activity = 0.0

    def close_browser(self):
        if self.browser is not None:
            try:
                self.browser.close()
            except Exception:
                pass
            self.browser = None
        self.contexts_used = 0

    def shutdown(self):
        self.close_browser()
        if self.pw_cm is not None:
            try:
                self.pw_cm.__exit__(None, None, None)
            except Exception:
                pass
            self.pw_cm = None
            self.pw = None

    def maybe_recycle_idle(self):
        if (
            self.browser is not None
            and (time.monotonic() - self.last_activity) >= DAEMON_IDLE_TIMEOUT_SECS
        ):
            self.close_browser()

    def ensure_browser(self, rem_ms_fn):
        reused = False
        if self.browser is not None:
            stale = (
                self.contexts_used >= DAEMON_MAX_CONTEXTS
                or (time.monotonic() - self.last_activity) >= DAEMON_IDLE_TIMEOUT_SECS
            )
            if not stale:
                try:
                    if not self.browser.is_connected():
                        stale = True
                except Exception:
                    stale = True
            if stale:
                self.close_browser()
            else:
                reused = True

        if self.browser is None:
            reused = False
            if self.pw is None:
                from playwright.sync_api import sync_playwright

                self.pw_cm = sync_playwright()
                self.pw = self.pw_cm.__enter__()
            self.browser, self.engine, self.sandbox_fallback = _launch_playwright_browser(
                self.pw, rem_ms_fn=rem_ms_fn
            )
            self.contexts_used = 0
            self.last_activity = time.monotonic()

        return self.browser, self.engine, self.sandbox_fallback, reused

    def browse(self, req, deadline):
        def rem_ms():
            return int((deadline - time.monotonic()) * 1000)

        has_actions = bool(req.get("actions"))
        max_attempts = 1 if has_actions else 2
        for attempt in range(max_attempts):
            browser, engine, sandbox_fallback, reused = self.ensure_browser(rem_ms)
            try:
                res = _browse_with_playwright_browser(
                    browser, engine, sandbox_fallback, req, deadline
                )
                if attempt > 0:
                    res["automatic_retry"] = True
                self.contexts_used += 1
                self.last_activity = time.monotonic()
                if self.contexts_used >= DAEMON_MAX_CONTEXTS:
                    self.close_browser()
                return res
            except BlockedUrlError:
                self.contexts_used += 1
                self.last_activity = time.monotonic()
                if self.contexts_used >= DAEMON_MAX_CONTEXTS:
                    self.close_browser()
                raise
            except Exception as exc:
                is_dead = _is_dead_browser_or_ipc_error(exc, browser)
                if is_dead:
                    self.close_browser()
                    if (
                        not has_actions
                        and reused
                        and attempt == 0
                        and (deadline - time.monotonic()) >= 5.0
                    ):
                        continue
                else:
                    self.contexts_used += 1
                    self.last_activity = time.monotonic()
                    if self.contexts_used >= DAEMON_MAX_CONTEXTS:
                        self.close_browser()
                raise


def _execute_request(req, daemon_session=None):
    url = str(req.get("url") or "").strip()
    ok_url, url_reason = check_url_allowed(url, bypass_cache=True)
    if not ok_url:
        return _error_result(_redact_error_text(url_reason), engine="guard")
    for act in req.get("actions") or []:
        if isinstance(act, dict) and act.get("kind") == "goto":
            ok_goto, goto_reason = check_url_allowed(act.get("url"), bypass_cache=True)
            if not ok_goto:
                return _error_result(_redact_error_text(goto_reason), engine="guard")

    timeout_secs = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    deadline = time.monotonic() + timeout_secs

    try:
        import playwright  # noqa: F401
        has_playwright = True
    except ImportError:
        has_playwright = False

    if has_playwright:
        try:
            if daemon_session is not None:
                return daemon_session.browse(req, deadline=deadline)
            return browse_with_playwright(req, deadline=deadline)
        except BlockedUrlError as exc:
            return _error_result(
                _redact_error_text(exc),
                engine="guard",
                final_url=_strip_url_userinfo(url),
            )
        except Exception as exc:
            redacted_exc = _redact_error_text(exc)
            http_fallback_summary = None
            if (
                _can_use_http_fallback(req)
                and (deadline - time.monotonic()) >= 2.0
            ):
                http_res = browse_with_http(req, deadline=deadline)
                if _http_fallback_usable(http_res, after_playwright_error=True):
                    http_res["playwright_note"] = redacted_exc[:240]
                    return http_res
                if http_res.get("empty_shell_detected"):
                    http_fallback_summary = "static HTTP fallback saw only an unrendered JavaScript shell"
                elif http_res.get("bot_challenge_detected"):
                    http_fallback_summary = f"static HTTP fallback hit HTTP {http_res.get('http_status')} bot challenge"
            err_msg = f"Browser navigation failed: {redacted_exc}"
            if http_fallback_summary:
                err_msg = f"{err_msg} ({http_fallback_summary})"
            return _error_result(err_msg, engine="playwright")

    if _can_use_http_fallback(req):
        http_res = browse_with_http(req, deadline=deadline)
        if _http_fallback_usable(http_res, after_playwright_error=False):
            if http_res.get("empty_shell_detected") and http_res.get("error"):
                http_res["error"] = (
                    f"{http_res['error']} Install `playwright` in the host Python environment "
                    f"(`pip install --user playwright && playwright install chromium`) for live JavaScript rendering."
                )
            return http_res

    return _error_result(
        "Playwright is required for live headless browser rendering (including JavaScript pages, "
        "CSS selectors, interactive actions, and screenshots); unguarded Chrome CLI fallback is "
        "disabled to prevent SSRF redirect bypasses. Install `playwright` in the host Python "
        "environment outside the workspace (for example `pip install --user playwright && "
        "playwright install chromium`).",
        engine="none",
    )


_PROTO_STREAM = None


def _emit_jsonl(obj):
    out = _PROTO_STREAM if _PROTO_STREAM is not None else sys.stdout
    out.write(json.dumps(obj, ensure_ascii=False) + "\n")
    out.flush()


def run_daemon():
    global _PROTO_STREAM
    proto_stream = None
    try:
        sys.stdout.flush()
        proto_fd = os.dup(1)
        os.dup2(2, 1)
        proto_stream = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
        _PROTO_STREAM = proto_stream
    except Exception:
        _PROTO_STREAM = sys.stdout

    stop_requested = False

    def _on_signal(_signum, _frame):
        nonlocal stop_requested
        stop_requested = True

    for sig_name in ("SIGTERM", "SIGINT"):
        sig = getattr(signal, sig_name, None)
        if sig is not None:
            try:
                signal.signal(sig, _on_signal)
            except Exception:
                pass

    session = _PlaywrightDaemonSession()
    use_posix_select = os.name != "nt"
    buf = bytearray()
    stdin_fd = None
    if use_posix_select:
        try:
            stdin_fd = sys.stdin.fileno()
        except Exception:
            use_posix_select = False

    _OVERSIZED_LINE = object()
    _EOF = object()
    last_request_time = time.monotonic()

    def _idle_wait_timeout():
        now_t = time.monotonic()
        rem_exit = (last_request_time + DAEMON_PROCESS_IDLE_EXIT_SECS) - now_t
        if rem_exit <= 0:
            return 0.0
        wait = min(rem_exit, 5.0)
        if session.browser is not None:
            rem_browser = (session.last_activity + DAEMON_IDLE_TIMEOUT_SECS) - now_t
            if rem_browser <= 0:
                session.close_browser()
            else:
                wait = min(wait, rem_browser)
        return max(0.05, wait)

    def _next_line_posix():
        nonlocal buf
        oversized = False
        while not stop_requested:
            nl_idx = buf.find(b"\n")
            if nl_idx != -1:
                if oversized or nl_idx > DAEMON_MAX_LINE_BYTES:
                    del buf[:nl_idx + 1]
                    return _OVERSIZED_LINE
                line = bytes(buf[:nl_idx])
                del buf[:nl_idx + 1]
                return line
            if len(buf) > DAEMON_MAX_LINE_BYTES:
                oversized = True
                buf.clear()
            session.maybe_recycle_idle()
            wait_timeout = _idle_wait_timeout()
            if wait_timeout <= 0.0:
                return None
            try:
                readable, _, _ = select.select([stdin_fd], [], [], wait_timeout)
            except InterruptedError:
                continue
            except (OSError, ValueError):
                return None
            if not readable:
                session.maybe_recycle_idle()
                if (time.monotonic() - last_request_time) >= DAEMON_PROCESS_IDLE_EXIT_SECS:
                    return None
                continue
            try:
                chunk = os.read(stdin_fd, 65536)
            except InterruptedError:
                continue
            except OSError:
                return None
            if not chunk:
                if oversized:
                    return _OVERSIZED_LINE
                if buf:
                    tail = bytes(buf)
                    buf.clear()
                    return tail
                return None
            buf.extend(chunk)
        return None

    win_queue = None
    if not use_posix_select:
        win_queue = queue.Queue(maxsize=4)

        def _stdin_reader():
            try:
                while True:
                    raw = sys.stdin.buffer.readline(DAEMON_MAX_LINE_BYTES + 1)
                    if not raw:
                        win_queue.put(_EOF)
                        return
                    if len(raw) > DAEMON_MAX_LINE_BYTES and not raw.endswith(b"\n"):
                        while True:
                            extra = sys.stdin.buffer.readline(65536)
                            if not extra or extra.endswith(b"\n"):
                                break
                        win_queue.put(_OVERSIZED_LINE)
                    elif len(raw) > DAEMON_MAX_LINE_BYTES:
                        win_queue.put(_OVERSIZED_LINE)
                    else:
                        win_queue.put(raw)
            except Exception:
                win_queue.put(_EOF)

        reader_thread = threading.Thread(target=_stdin_reader, daemon=True)
        reader_thread.start()

    def _next_line_threaded():
        while not stop_requested:
            session.maybe_recycle_idle()
            wait_timeout = _idle_wait_timeout()
            if wait_timeout <= 0.0:
                return None
            try:
                item = win_queue.get(timeout=wait_timeout)
            except queue.Empty:
                session.maybe_recycle_idle()
                if (time.monotonic() - last_request_time) >= DAEMON_PROCESS_IDLE_EXIT_SECS:
                    return None
                continue
            if item is _EOF:
                return None
            return item
        return None

    try:
        while not stop_requested:
            raw_line = _next_line_posix() if use_posix_select else _next_line_threaded()
            if raw_line is None:
                break
            last_request_time = time.monotonic()
            if raw_line is _OVERSIZED_LINE:
                _emit_jsonl(
                    _error_result(
                        f"Browse daemon request exceeded {DAEMON_MAX_LINE_BYTES} byte limit"
                    )
                )
                continue

            stripped = raw_line.strip()
            if not stripped:
                continue
            try:
                req = json.loads(stripped.decode("utf-8", errors="replace"))
                if not isinstance(req, dict):
                    raise ValueError("Browse input must be a JSON object")
            except Exception as exc:
                _emit_jsonl(_error_result(f"Invalid browse input: {_redact_error_text(exc)}"))
                continue

            try:
                res = _execute_request(req, daemon_session=session)
            except Exception as exc:
                res = _error_result(
                    f"Unhandled daemon error: {_redact_error_text(exc)}",
                    engine="daemon",
                )
            _emit_jsonl(res)
    finally:
        session.shutdown()
        _PROTO_STREAM = None
        if proto_stream is not None:
            try:
                proto_stream.flush()
                proto_stream.close()
            except Exception:
                pass
    return 0


def main():
    if "--daemon" in sys.argv[1:]:
        return run_daemon()

    try:
        req = json.loads(sys.stdin.read(2 * 1024 * 1024) or "{}")
        if not isinstance(req, dict):
            raise ValueError("Browse input must be a JSON object")
    except Exception as exc:
        print(json.dumps(_error_result(f"Invalid browse input: {_redact_error_text(exc)}")))
        return 1

    res = _execute_request(req, daemon_session=None)
    print(json.dumps(res, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
