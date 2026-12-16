"""General-purpose headless browser worker for AI Personas (stdin JSON -> stdout JSON)."""

import base64
import codecs
from html.parser import HTMLParser
import ipaddress
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

# Prevent cwd or the temp script directory from shadowing installed browser packages.
_SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path = [p for p in sys.path if p not in ("", _SCRIPT_DIR)]


USER_AGENT = (
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
)

ACCEPT_HEADER = (
    "text/html,application/xhtml+xml,application/xml;q=0.9,text/plain;q=0.8,*/*;q=0.7"
)
ACCEPT_ENCODING = "gzip, deflate"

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

MAX_TEXT_CHARS = 512_000
MAX_LINKS = 400
MAX_LINK_TEXT_CHARS = 140
MAX_LINK_HREF_CHARS = 300
MAX_DOWNLOAD_BYTES = 8 * 1024 * 1024
MAX_DECOMPRESSED_BYTES = 16 * 1024 * 1024
DECOMPRESS_CHUNK_BYTES = 64 * 1024
MAX_HTTP_REDIRECTS = 10
MAX_CONTENT_ENCODINGS = 3

# Precompiled module-level regex patterns.
_HORIZONTAL_SPACE_RE = re.compile(r"[ \t]+")
_WHITESPACE_RE = re.compile(r"\s+")
_TRAILING_PCT_RE = re.compile(r"%[0-9a-fA-F]?$")
_CHARSET_HEADER_RE = re.compile(r"charset\s*=\s*['\"]?([A-Za-z0-9._-]+)", re.IGNORECASE)
_META_CHARSET_RE = re.compile(
    rb"<meta\b[^>]*?\bcharset\s*=\s*['\"]?\s*([A-Za-z0-9._-]+)",
    re.IGNORECASE,
)

_GENERIC_LINK_LABEL_RE = re.compile(
    r"^(?:apply(?:\s+now)?|view(?:\s+(?:job|role|details|more))?|details|"
    r"learn\s+more|read\s+more|see\s+more|more|open|visit|click\s+here|link|→|->|»)$",
    re.IGNORECASE,
)
_SKIP_LINK_TEXT_RE = re.compile(r"^skip\s+to\s+(?:main\s+)?content$", re.IGNORECASE)

TEXT_EXTRACTOR_JS = r"""(explicitRoot) => {
    const body = document.body;
    if (!body) return '';
    const bodyLen = (body.innerText || '').trim().length;
    if (!bodyLen) return '';

    const isVisuallyHidden = (cs) => {
        if (!cs) return false;
        if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return true;
        if (cs.clip === 'rect(0px, 0px, 0px, 0px)' || cs.clipPath === 'inset(50%)') return true;
        if (cs.overflow === 'hidden' && (cs.width === '1px' || cs.height === '1px') && cs.position === 'absolute') return true;
        return false;
    };

    const pickPrimaryRoot = () => {
        if (explicitRoot) return { root: explicitRoot, isMain: true };
        const mains = Array.from(document.querySelectorAll('main, [role="main"]'));
        let bestMain = null;
        let bestLen = 0;
        for (const el of mains) {
            if (el.hidden) continue;
            const cs = window.getComputedStyle(el);
            if (isVisuallyHidden(cs)) continue;
            const len = (el.innerText || '').trim().length;
            if (len > bestLen) {
                bestLen = len;
                bestMain = el;
            }
        }
        if (bestMain && bestLen >= 160 && (bestLen >= bodyLen * 0.20 || bodyLen <= 2000)) {
            return { root: bestMain, isMain: true };
        }
        const articles = Array.from(document.querySelectorAll('article'));
        if (articles.length === 1) {
            const art = articles[0];
            const cs = window.getComputedStyle(art);
            if (!art.hidden && !isVisuallyHidden(cs)) {
                const artLen = (art.innerText || '').trim().length;
                if (artLen >= 200 && artLen >= bodyLen * 0.35) {
                    return { root: art, isMain: true };
                }
            }
        }
        return { root: body, isMain: false };
    };

    const { root, isMain } = pickPrimaryRoot();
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
    const COOKIE_RE = /(?:^|[\s_-])(cookie|cookies|onetrust|cookiebot|cc-window|cc-banner|gdpr|consent-banner|cookie-notice|cookie-consent)(?:$|[\s_-])/i;
    const SKIP_LINK_RE = /^skip to (main )?content$/i;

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
                if (len < bodyLen * 0.35) return;
            }
            if (isCookieBanner(node)) return;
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
    const out = parts.join('');
    if (out.trim().length < 80 && bodyLen >= 200) {
        return explicitRoot ? (explicitRoot.innerText || '') : (body.innerText || '');
    }
    return out;
}"""

LINK_EXTRACTOR_JS = r"""(explicitRoot) => {
    const root = explicitRoot || document.body;
    if (!root) return [];
    const bodyLen = document.body ? (document.body.innerText || '').trim().length : 0;

    let primaryRoot = null;
    if (!explicitRoot) {
        const mains = Array.from(document.querySelectorAll('main, [role="main"]'));
        let bestLen = 0;
        for (const el of mains) {
            if (el.hidden) continue;
            const cs = window.getComputedStyle(el);
            if (cs.display === 'none' || cs.visibility === 'hidden') continue;
            const len = (el.innerText || '').trim().length;
            if (len > bestLen) {
                bestLen = len;
                primaryRoot = el;
            }
        }
        if (!primaryRoot || bestLen < 160 || (bestLen < bodyLen * 0.20 && bodyLen > 2000)) {
            primaryRoot = null;
        }
    }

    const CHROME_SEL = 'header, nav, footer, [role="banner"], [role="navigation"], [role="contentinfo"]';
    const COOKIE_RE = /(?:^|[\s_-])(cookie|cookies|onetrust|cookiebot|cc-window|cc-banner|gdpr|consent-banner|cookie-notice|cookie-consent)(?:$|[\s_-])/i;
    const GENERIC_LABEL_RE = /^(apply(\s+now)?|view(\s+(job|role|details|more))?|details|learn\s+more|read\s+more|see\s+more|more|open|visit|click\s+here|link|→|->|»)$/i;
    const SKIP_LINK_RE = /^skip to (main )?content$/i;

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
        if (oldLabel.length <= 24 && newLabel.length > oldLabel.length + 4) return true;
        return false;
    };

    const byHref = new Map();
    const primaryList = [];
    const secondaryList = [];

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
            const cappedHref = href.slice(0, 300).replace(/%[0-9a-fA-F]?$/, '');
            if (!cappedHref) continue;
            const cappedLabel = label.slice(0, 140);

            const existing = byHref.get(cappedHref);
            if (existing) {
                if (shouldUpgradeLabel(existing.text, cappedLabel)) existing.text = cappedLabel;
                continue;
            }
            const isPrimary = forcePrimary !== null
                ? (forcePrimary && !isCookieLink(el))
                : (!isCookieLink(el) && !isChromeAncestor(el));
            const entry = { text: cappedLabel, href: cappedHref };
            byHref.set(cappedHref, entry);
            if (isPrimary) primaryList.push(entry);
            else secondaryList.push(entry);
        }
    };

    if (explicitRoot) {
        collectFrom(explicitRoot, true);
    } else if (primaryRoot) {
        collectFrom(primaryRoot, true);
        collectFrom(root, false);
    } else {
        collectFrom(root, null);
    }

    return [...primaryList, ...secondaryList].slice(0, 400);
}"""


class SelectorFailure(RuntimeError):
    """Raised when an explicit selector or wait_selector check fails."""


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


def check_url_allowed(raw_url):
    """Return (True, None) only for public http(s) URLs without userinfo."""
    try:
        parsed = urllib.parse.urlsplit(str(raw_url or "").strip())
    except Exception as exc:
        return False, f"Invalid URL: {exc}"
    scheme = (parsed.scheme or "").lower()
    if scheme not in ("http", "https"):
        return False, f"Blocked non-http(s) URL scheme: {scheme!r}"
    if parsed.username is not None or parsed.password is not None:
        return False, "Blocked URL containing userinfo credentials"
    host = (parsed.hostname or "").strip().rstrip(".")
    if not host:
        return False, "URL missing hostname"
    low_host = host.lower()
    if low_host in ("localhost", "metadata.google.internal", "metadata") or low_host.endswith(".localhost"):
        return False, f"Blocked private/local hostname: {host}"
    host_for_ip = host.split("%", 1)[0]
    try:
        ip_obj = ipaddress.ip_address(host_for_ip)
    except ValueError:
        ip_obj = None
    if ip_obj is not None:
        if is_blocked_ip(ip_obj):
            return False, f"Blocked non-public IP address: {host}"
        return True, None
    port = parsed.port or (443 if scheme == "https" else 80)
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        return False, f"DNS resolution failed for {host}: {exc}"
    if not infos:
        return False, f"DNS returned no addresses for {host}"
    for info in infos:
        addr = info[4][0].split("%", 1)[0]
        try:
            resolved_ip = ipaddress.ip_address(addr)
        except ValueError:
            return False, f"Unparseable resolved address for {host}: {addr}"
        if is_blocked_ip(resolved_ip):
            return False, f"Blocked host {host} resolving to non-public IP {resolved_ip}"
    return True, None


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
    if "--disable-dev-shm-usage" not in out:
        out.append("--disable-dev-shm-usage")
    return out


def chrome_sandbox_args():
    if os.environ.get("PERSONAS_CHROME_NO_SANDBOX") == "1":
        return ["--no-sandbox"]
    return []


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


def clean_text(raw):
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
    text = "\n".join(out).strip()
    if len(text) > MAX_TEXT_CHARS:
        text = text[:MAX_TEXT_CHARS]
    return text


def detect_bot_challenge(title, text, status):
    sample = f"{title or ''}\n{(text or '')[:4000]}".lower()
    if any(marker in sample for marker in BOT_CHALLENGE_PATTERNS):
        return True
    if status in (403, 429) and len((text or "").strip()) < 1500 and (
        "cloudflare" in sample or "captcha" in sample or "robot" in sample or "blocked" in sample
    ):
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


def browse_with_playwright(req, deadline=None):
    from playwright.sync_api import sync_playwright

    url = req["url"]
    wait_selector = req.get("wait_selector")
    wait_ms = max(0, min(30_000, int(req.get("wait_ms") if req.get("wait_ms") is not None else 1500)))
    actions = req.get("actions") or []
    extract_links = bool(req.get("extract_links", True))
    selector = req.get("selector")
    want_screenshot = bool(req.get("screenshot", False))
    full_page = bool(req.get("full_page", False))
    timeout_secs = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    if deadline is None:
        deadline = time.monotonic() + timeout_secs

    def rem_ms(cap=None):
        rem = int((deadline - time.monotonic()) * 1000)
        if cap is not None:
            rem = min(rem, cap)
        return rem

    launch_args = ["--disable-dev-shm-usage", "--disable-gpu"] + chrome_sandbox_args()
    sandbox_fallback = False
    system_chrome = find_system_browser()

    with sync_playwright() as p:
        browser = None
        engine = "playwright-chromium"
        launch_errors = []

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
                    and rem_ms() >= 3000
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

        try:
            context = browser.new_context(
                viewport={"width": 1440, "height": 900},
                user_agent=USER_AGENT,
                locale="en-US",
            )
            blocked_reason = []

            def _guard_route(route):
                ok, reason = check_url_allowed(route.request.url)
                if not ok:
                    if route.request.is_navigation_request() and not blocked_reason:
                        blocked_reason.append(reason)
                    route.abort("blockedbyclient")
                    return
                route.continue_()

            context.route("**/*", _guard_route)
            page = context.new_page()
            page.set_default_timeout(max(1000, rem_ms()))

            ok_url, reason = check_url_allowed(url)
            if not ok_url:
                raise BlockedUrlError(reason)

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
            ok_final, final_reason = check_url_allowed(page.url)
            if not ok_final:
                raise BlockedUrlError(final_reason)
            http_status = response.status if response is not None else None
            content_type = response.headers.get("content-type") if response is not None else None

            wait_selector_warning = None
            wait_selector_elapsed_ms = 0
            if wait_selector:
                ws_timeout = rem_ms(cap=6_000)
                ws_started = time.monotonic()
                try:
                    if ws_timeout <= 0:
                        raise TimeoutError(f"overall timeout ({timeout_secs}s) exceeded")
                    page.wait_for_selector(wait_selector, timeout=max(500, ws_timeout))
                except Exception as exc:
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
                        res = {
                            "success": False,
                            "engine": engine,
                            "final_url": final_url,
                            "http_status": http_status,
                            "content_type": content_type,
                            "title": title,
                            "text": "",
                            "links": [],
                            "actions_executed": 0,
                            "action_error": None,
                            "bot_challenge_detected": True,
                            "screenshot_base64": None,
                            "error": "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly.",
                        }
                        if sandbox_fallback:
                            res["sandbox_fallback"] = True
                        return res
                    # Page loaded without a bot challenge; guessed CSS selectors should not
                    # discard an already-loaded page — fall through and extract body content.
                    wait_selector_warning = (
                        f"wait_selector {wait_selector!r} was not found within {max(1, ws_timeout // 1000)}s; "
                        f"extracted loaded page content anyway (omit wait_selector unless you know the exact CSS selector)."
                    )
                finally:
                    wait_selector_elapsed_ms = int((time.monotonic() - ws_started) * 1000)

            remaining_wait_ms = max(0, wait_ms - wait_selector_elapsed_ms)
            if remaining_wait_ms > 0:
                avail = rem_ms() - 1000
                if avail > 0:
                    page.wait_for_timeout(min(remaining_wait_ms, avail))

            actions_executed = 0
            action_error = None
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
                        ok_goto, goto_reason = check_url_allowed(act["url"])
                        if not ok_goto:
                            raise BlockedUrlError(goto_reason)
                        resp2 = page.goto(act["url"], wait_until="domcontentloaded", timeout=step_timeout)
                        if blocked_reason:
                            raise BlockedUrlError(blocked_reason[0])
                        ok_after, after_reason = check_url_allowed(page.url)
                        if not ok_after:
                            raise BlockedUrlError(after_reason)
                        if resp2 is not None:
                            http_status = resp2.status
                            content_type = resp2.headers.get("content-type")
                    else:
                        raise ValueError(f"Unknown browser action kind: {kind!r}")
                    actions_executed += 1
                    settle_ms = min(400, max(0, rem_ms() - 500))
                    if settle_ms > 0:
                        page.wait_for_timeout(settle_ms)
                except Exception as exc:
                    action_error = f"Action #{idx + 1} ({act.get('kind')}): {exc}"
                    break

            final_url = page.url
            title = ""
            try:
                title = page.title() or ""
            except Exception:
                pass

            extraction_error = None
            selector_warning = None
            selector_matched = False
            if selector:
                sel_timeout = rem_ms(cap=6_000)
                if sel_timeout > 0:
                    try:
                        loc = page.locator(selector).first
                        try:
                            raw_text = loc.evaluate(TEXT_EXTRACTOR_JS, timeout=max(500, sel_timeout))
                        except Exception:
                            raw_text = loc.inner_text(timeout=max(500, sel_timeout))
                        selector_matched = True
                    except Exception:
                        selector_warning = (
                            f"selector {selector!r} did not match; extracted full document body instead."
                        )
                else:
                    selector_warning = (
                        f"selector {selector!r} timed out; extracted full document body instead."
                    )
            if not selector_matched:
                try:
                    raw_text = page.evaluate(f"() => ({TEXT_EXTRACTOR_JS})(null)")
                except Exception:
                    try:
                        raw_text = page.evaluate("() => document.body ? document.body.innerText : ''")
                    except Exception as exc:
                        extraction_error = f"Text extraction failed: {exc}"
                        raw_text = ""
            text = clean_text(raw_text)

            links = []
            if extract_links:
                if selector and selector_matched:
                    link_timeout = max(500, rem_ms(cap=10_000))
                    try:
                        raw_links = page.locator(selector).first.evaluate(
                            LINK_EXTRACTOR_JS,
                            timeout=link_timeout,
                        )
                    except Exception:
                        try:
                            raw_links = page.evaluate(
                                f"() => ({LINK_EXTRACTOR_JS})(null)"
                            )
                        except Exception:
                            raw_links = []
                else:
                    try:
                        raw_links = page.evaluate(
                            f"() => ({LINK_EXTRACTOR_JS})(null)"
                        )
                    except Exception:
                        raw_links = []
                links = raw_links or []

            screenshot_b64 = None
            if want_screenshot:
                shot_timeout = max(2000, rem_ms(cap=15_000))
                try:
                    png = page.screenshot(full_page=full_page, type="png", timeout=shot_timeout)
                    screenshot_b64 = base64.b64encode(png).decode("ascii")
                except Exception as exc:
                    if extraction_error is None:
                        extraction_error = f"Screenshot failed: {exc}"

            bot_challenge = detect_bot_challenge(title, text, http_status)
            if not bot_challenge and (
                not text or len(text) < 2000 or (http_status in (403, 429))
            ):
                try:
                    body_sample = page.evaluate(
                        "() => document.body ? document.body.innerText.slice(0, 4000) : ''"
                    ) or ""
                except Exception:
                    body_sample = ""
                if body_sample:
                    bot_challenge = detect_bot_challenge(title, body_sample, http_status)
            error = (
                "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly."
                if bot_challenge
                else (action_error or extraction_error)
            )
            if http_status is not None and http_status >= 400 and error is None:
                error = f"HTTP {http_status}"
            ok = (
                (http_status is None or http_status < 400)
                and action_error is None
                and extraction_error is None
                and not bot_challenge
            )
            res = {
                "success": ok,
                "engine": engine,
                "final_url": final_url,
                "http_status": http_status,
                "content_type": content_type,
                "title": title,
                "text": text,
                "links": links,
                "actions_executed": actions_executed,
                "action_error": action_error,
                "bot_challenge_detected": bot_challenge,
                "screenshot_base64": screenshot_b64,
                "error": error,
            }
            warnings = [w for w in (wait_selector_warning, selector_warning) if w]
            if warnings:
                res["warning"] = " ".join(warnings)
            if sandbox_fallback:
                res["sandbox_fallback"] = True
            return res
        finally:
            browser.close()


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
_HTML_CHROME_TAGS = frozenset({"header", "nav", "footer"})
_HTML_CHROME_ROLES = frozenset({"banner", "navigation", "contentinfo"})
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

    def handle_starttag(self, tag, attrs):
        t = tag.lower()
        attr_map = {k.lower(): (v or "") for k, v in attrs}
        is_void = t in _HTML_VOID_TAGS

        if self.skip_stack:
            if not is_void:
                self._track_start(self.skip_stack, t)
            return

        is_hidden = "hidden" in attr_map
        if t in _HTML_SKIP_TAGS or (is_hidden and not is_void):
            if not is_void:
                self.skip_stack.append({"tag": t, "nested": 1})
            return

        role = attr_map.get("role", "").strip().lower()
        if not is_void:
            if t == "main" or role == "main":
                self.main_stack.append({"tag": t, "nested": 1})
            else:
                self._track_start(self.main_stack, t)
                if not self.main_stack:
                    if t in _HTML_CHROME_TAGS or role in _HTML_CHROME_ROLES:
                        self.chrome_stack.append({"tag": t, "nested": 1})
                    else:
                        self._track_start(self.chrome_stack, t)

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
            label = _WHITESPACE_RE.sub(" ", "".join(self.a_parts)).strip()[:MAX_LINK_TEXT_CHARS]
            if (
                label
                and not _SKIP_LINK_TEXT_RE.match(label)
                and (href.startswith("http://") or href.startswith("https://"))
            ):
                capped_href = _TRAILING_PCT_RE.sub("", href[:MAX_LINK_HREF_CHARS])
                if capped_href:
                    existing = self._links_by_href.get(capped_href)
                    if existing is not None:
                        if self.a_in_main and not existing["in_main"]:
                            existing["in_main"] = True
                        if not self.a_in_chrome and existing["in_chrome"]:
                            existing["in_chrome"] = False
                        if _should_upgrade_link_label(existing["text"], label):
                            existing["text"] = label
                    else:
                        rec = {
                            "text": label,
                            "href": capped_href,
                            "in_main": self.a_in_main,
                            "in_chrome": self.a_in_chrome,
                        }
                        self._links_by_href[capped_href] = rec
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


def extract_html_document(html_text, base_url, extract_links=True):
    parser = SimpleHtmlExtractor(base_url)
    parser.feed(html_text)
    parser.close()
    title = _WHITESPACE_RE.sub(" ", "".join(parser.title_parts)).strip()
    all_text = clean_text("".join(parser.text_parts))
    main_text = clean_text("".join(parser.main_text_parts))
    non_chrome_text = clean_text("".join(parser.non_chrome_text_parts))

    use_main = bool(
        main_text
        and len(main_text) >= 160
        and (len(main_text) >= len(all_text) * 0.20 or len(all_text) <= 2000)
    )
    if use_main:
        text = main_text
    elif (
        non_chrome_text
        and len(non_chrome_text) >= 160
        and len(non_chrome_text) >= len(all_text) * 0.50
    ):
        text = non_chrome_text
    else:
        text = all_text

    if extract_links:
        recs = parser._link_records
        if use_main:
            ordered = [r for r in recs if r["in_main"]] + [r for r in recs if not r["in_main"]]
        else:
            ordered = [r for r in recs if not r["in_chrome"]] + [r for r in recs if r["in_chrome"]]
        links = [{"text": r["text"], "href": r["href"]} for r in ordered[:MAX_LINKS]]
    else:
        links = []
    return title, text, links


def browse_with_http(req, deadline=None, opener=None):
    """SSRF-guarded, bounded, gzip/deflate-capable HTTP document browse fallback."""
    url = str(req.get("url") or "").strip()
    ok_url, reason = check_url_allowed(url)
    if not ok_url:
        return {
            "success": False,
            "engine": "guard",
            "final_url": url,
            "http_status": None,
            "content_type": None,
            "title": "",
            "text": "",
            "links": [],
            "actions_executed": 0,
            "action_error": None,
            "bot_challenge_detected": False,
            "screenshot_base64": None,
            "error": reason,
        }
    if req.get("actions"):
        return {
            "success": False,
            "engine": "urllib-http",
            "final_url": url,
            "http_status": None,
            "content_type": None,
            "title": "",
            "text": "",
            "links": [],
            "actions_executed": 0,
            "action_error": None,
            "bot_challenge_detected": False,
            "screenshot_base64": None,
            "error": "Interactive browser actions require the Python `playwright` package (installable via command.local).",
        }
    if req.get("screenshot"):
        return {
            "success": False,
            "engine": "urllib-http",
            "final_url": url,
            "http_status": None,
            "content_type": None,
            "title": "",
            "text": "",
            "links": [],
            "actions_executed": 0,
            "action_error": None,
            "bot_challenge_detected": False,
            "screenshot_base64": None,
            "error": "Rendered PNG screenshots require Playwright or headless Chrome/Chromium.",
        }

    timeout_s = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    if deadline is None:
        deadline = time.monotonic() + timeout_s
    extract_links = bool(req.get("extract_links", True))
    if opener is None:
        opener = urllib.request.build_opener(_NoRedirectHandler())

    current_url = url
    visited = {current_url}
    http_status = None
    content_type = None
    content_encoding = None
    raw_body = b""

    try:
        for hops in range(MAX_HTTP_REDIRECTS + 1):
            rem = deadline - time.monotonic()
            if rem <= 0.5:
                raise TimeoutError(f"Overall browse timeout ({timeout_s}s) exceeded")
            hop_timeout = max(1.0, min(30.0, rem))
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
                resp = opener.open(http_req, timeout=hop_timeout)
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
                    ok_next, next_reason = check_url_allowed(next_url)
                    if not ok_next:
                        raise BlockedUrlError(next_reason)
                    if next_url in visited:
                        raise RuntimeError("HTTP redirect loop detected")
                    visited.add(next_url)
                    current_url = next_url
                    continue

                if headers is not None:
                    content_type = headers.get("Content-Type")
                    content_encoding = headers.get("Content-Encoding")
                resp_url = getattr(resp, "url", None) or (
                    resp.geturl() if hasattr(resp, "geturl") else None
                )
                if resp_url and resp_url != current_url:
                    ok_resp, resp_reason = check_url_allowed(resp_url)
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

        decompressed = decompress_http_body(raw_body, content_encoding)
    except BlockedUrlError as exc:
        return {
            "success": False,
            "engine": "guard",
            "final_url": current_url,
            "http_status": None,
            "content_type": None,
            "title": "",
            "text": "",
            "links": [],
            "actions_executed": 0,
            "action_error": None,
            "bot_challenge_detected": False,
            "screenshot_base64": None,
            "error": str(exc),
        }
    except Exception as exc:
        return {
            "success": False,
            "engine": "urllib-http",
            "final_url": current_url,
            "http_status": http_status,
            "content_type": content_type,
            "title": "",
            "text": "",
            "links": [],
            "actions_executed": 0,
            "action_error": None,
            "bot_challenge_detected": False,
            "screenshot_base64": None,
            "error": f"HTTP retrieval failed: {exc}",
        }

    decoded_text = decode_http_text(decompressed, content_type)
    ct_lower = (content_type or "").lower()
    is_plain = ct_lower.startswith("text/plain") or ct_lower.startswith("application/json")
    if is_plain:
        title = ""
        text = clean_text(decoded_text)
        links = []
    else:
        title, text, links = extract_html_document(
            decoded_text, current_url, extract_links=extract_links
        )

    bot_challenge = detect_bot_challenge(title, text, http_status)
    error = None
    if bot_challenge:
        error = "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly."
    elif http_status is not None and http_status >= 400:
        error = f"HTTP {http_status}"

    ok = (
        (http_status is None or http_status < 400)
        and not bot_challenge
    )
    return {
        "success": ok,
        "engine": "urllib-http",
        "final_url": current_url,
        "http_status": http_status,
        "content_type": content_type,
        "title": title,
        "text": text,
        "links": links,
        "actions_executed": 0,
        "action_error": None,
        "bot_challenge_detected": bot_challenge,
        "screenshot_base64": None,
        "error": error,
    }


def browse_with_chrome_cli(req, chrome_path, deadline=None):
    url = req["url"]
    ok_url, reason = check_url_allowed(url)
    if not ok_url:
        return {
            "success": False,
            "engine": os.path.basename(chrome_path),
            "error": reason,
            "text": "",
            "links": [],
            "bot_challenge_detected": False,
        }
    if req.get("actions"):
        return {
            "success": False,
            "engine": os.path.basename(chrome_path),
            "error": "Interactive browser actions require the Python `playwright` package (installable via command.local).",
            "text": "",
            "links": [],
        }
    timeout_s = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    if deadline is None:
        deadline = time.monotonic() + timeout_s
    wait_ms = max(1000, min(30_000, int(req.get("wait_ms") if req.get("wait_ms") is not None else 2500)))

    sandbox_args = chrome_sandbox_args()
    sandbox_fallback = False

    def _build_chrome_cmd(extra_args, use_sandbox_fallback=False):
        args = [
            chrome_path,
            "--headless=new",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            *sandbox_args,
        ]
        if use_sandbox_fallback:
            args = with_sandbox_fallback_args(args)
        args.extend(extra_args)
        return args

    dom_extra = [
        f"--virtual-time-budget={wait_ms}",
        "--window-size=1440,900",
        "--dump-dom",
        url,
    ]
    dom_timeout = max(3.0, deadline - time.monotonic())
    cmd = _build_chrome_cmd(dom_extra, use_sandbox_fallback=False)
    proc = subprocess.run(cmd, capture_output=True, text=True, errors="replace", timeout=dom_timeout)
    if (
        proc.returncode != 0
        and not (proc.stdout or "").strip()
        and "--no-sandbox" not in cmd
        and is_chrome_sandbox_error(proc.stderr)
    ):
        retry_timeout = deadline - time.monotonic()
        if retry_timeout >= 3.0:
            sandbox_fallback = True
            cmd = _build_chrome_cmd(dom_extra, use_sandbox_fallback=True)
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                errors="replace",
                timeout=retry_timeout,
            )
    dom = proc.stdout or ""
    title, text, links = extract_html_document(
        dom, url, extract_links=bool(req.get("extract_links", True))
    )

    screenshot_b64 = None
    if req.get("screenshot"):
        shot_timeout = deadline - time.monotonic()
        if shot_timeout >= 2.0:
            with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tf:
                shot_path = tf.name
            try:
                shot_extra = [
                    "--window-size=1440,900",
                    f"--screenshot={shot_path}",
                    url,
                ]
                shot_cmd = _build_chrome_cmd(shot_extra, use_sandbox_fallback=sandbox_fallback)
                shot_proc = subprocess.run(
                    shot_cmd,
                    capture_output=True,
                    text=True,
                    errors="replace",
                    timeout=shot_timeout,
                )
                if (
                    shot_proc.returncode != 0
                    and not (os.path.isfile(shot_path) and os.path.getsize(shot_path) > 0)
                    and "--no-sandbox" not in shot_cmd
                    and is_chrome_sandbox_error(shot_proc.stderr)
                ):
                    retry_shot_timeout = deadline - time.monotonic()
                    if retry_shot_timeout >= 2.0:
                        sandbox_fallback = True
                        shot_cmd = _build_chrome_cmd(shot_extra, use_sandbox_fallback=True)
                        subprocess.run(
                            shot_cmd,
                            capture_output=True,
                            text=True,
                            errors="replace",
                            timeout=retry_shot_timeout,
                        )
                if os.path.isfile(shot_path) and os.path.getsize(shot_path) > 0:
                    with open(shot_path, "rb") as f:
                        raw_shot = f.read(MAX_DOWNLOAD_BYTES + 1)
                    if len(raw_shot) <= MAX_DOWNLOAD_BYTES:
                        screenshot_b64 = base64.b64encode(raw_shot).decode("ascii")
            finally:
                try:
                    os.unlink(shot_path)
                except OSError:
                    pass

    bot_challenge = detect_bot_challenge(title, text, None)
    res = {
        "success": proc.returncode == 0 and bool(text) and not bot_challenge,
        "engine": f"chrome-cli:{os.path.basename(chrome_path)}",
        "final_url": url,
        "http_status": None,
        "content_type": "text/html",
        "title": title,
        "text": text,
        "links": links,
        "actions_executed": 0,
        "action_error": None,
        "bot_challenge_detected": bot_challenge,
        "screenshot_base64": screenshot_b64,
        "error": (
            "Page presented an anti-bot or CAPTCHA challenge; automated browsing stopped honestly."
            if bot_challenge
            else (None if proc.returncode == 0 else (proc.stderr.strip()[:400] or f"Chrome exited with code {proc.returncode}"))
        ),
    }
    if sandbox_fallback:
        res["sandbox_fallback"] = True
    return res


def _can_use_http_fallback(req):
    return (
        not req.get("actions")
        and not req.get("screenshot")
        and not req.get("wait_selector")
        and not req.get("selector")
    )


def main():
    try:
        req = json.loads(sys.stdin.read(2 * 1024 * 1024) or "{}")
    except Exception as exc:
        print(json.dumps({"success": False, "error": f"Invalid browse input: {exc}"}))
        return 1

    url = str(req.get("url") or "").strip()
    ok_url, url_reason = check_url_allowed(url)
    if not ok_url:
        print(json.dumps({
            "success": False,
            "engine": "guard",
            "error": url_reason,
            "text": "",
            "links": [],
            "bot_challenge_detected": False,
        }, ensure_ascii=False))
        return 0
    for act in req.get("actions") or []:
        if isinstance(act, dict) and act.get("kind") == "goto":
            ok_goto, goto_reason = check_url_allowed(act.get("url"))
            if not ok_goto:
                print(json.dumps({
                    "success": False,
                    "engine": "guard",
                    "error": goto_reason,
                    "text": "",
                    "links": [],
                    "bot_challenge_detected": False,
                }, ensure_ascii=False))
                return 0

    timeout_secs = max(5, min(180, int(req.get("timeout_seconds") or 45)))
    deadline = time.monotonic() + timeout_secs

    try:
        import playwright  # noqa: F401
        has_playwright = True
    except ImportError:
        has_playwright = False

    if has_playwright:
        try:
            res = browse_with_playwright(req, deadline=deadline)
            print(json.dumps(res, ensure_ascii=False))
            return 0
        except Exception as exc:
            chrome_path = find_system_browser()
            can_fallback = (
                chrome_path
                and not req.get("actions")
                and not isinstance(exc, (SelectorFailure, BlockedUrlError))
                and (deadline - time.monotonic()) >= 5.0
            )
            if can_fallback:
                try:
                    res = browse_with_chrome_cli(req, chrome_path, deadline=deadline)
                    res["playwright_note"] = str(exc)[:240]
                    print(json.dumps(res, ensure_ascii=False))
                    return 0
                except Exception:
                    pass
            if (
                _can_use_http_fallback(req)
                and not isinstance(exc, (SelectorFailure, BlockedUrlError))
                and (deadline - time.monotonic()) >= 2.0
            ):
                http_res = browse_with_http(req, deadline=deadline)
                if (
                    http_res.get("success")
                    or http_res.get("bot_challenge_detected")
                    or http_res.get("http_status") is not None
                    or http_res.get("engine") == "guard"
                ):
                    http_res["playwright_note"] = str(exc)[:240]
                    print(json.dumps(http_res, ensure_ascii=False))
                    return 0
            print(json.dumps({
                "success": False,
                "engine": "playwright",
                "error": f"Browser navigation failed: {exc}",
                "text": "",
                "links": [],
                "bot_challenge_detected": False,
            }, ensure_ascii=False))
            return 0

    chrome_path = find_system_browser()
    if chrome_path:
        try:
            res = browse_with_chrome_cli(req, chrome_path, deadline=deadline)
            print(json.dumps(res, ensure_ascii=False))
            return 0
        except Exception as exc:
            if _can_use_http_fallback(req) and (deadline - time.monotonic()) >= 2.0:
                http_res = browse_with_http(req, deadline=deadline)
                if (
                    http_res.get("success")
                    or http_res.get("bot_challenge_detected")
                    or http_res.get("http_status") is not None
                    or http_res.get("engine") == "guard"
                ):
                    print(json.dumps(http_res, ensure_ascii=False))
                    return 0
            print(json.dumps({
                "success": False,
                "engine": os.path.basename(chrome_path),
                "error": f"Headless Chrome failed: {exc}",
                "text": "",
                "links": [],
                "bot_challenge_detected": False,
            }, ensure_ascii=False))
            return 0

    if _can_use_http_fallback(req):
        http_res = browse_with_http(req, deadline=deadline)
        if (
            http_res.get("success")
            or http_res.get("bot_challenge_detected")
            or http_res.get("http_status") is not None
            or http_res.get("engine") == "guard"
        ):
            print(json.dumps(http_res, ensure_ascii=False))
            return 0

    print(json.dumps({
        "success": False,
        "engine": "none",
        "error": (
            "No headless browser (Playwright or Chrome/Chromium) is currently available on the host. "
            "You can install Playwright/Chromium or any browser tool autonomously via command.local."
        ),
        "text": "",
        "links": [],
        "bot_challenge_detected": False,
    }, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
