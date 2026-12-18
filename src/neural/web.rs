//! Persona-chosen retrieval of an exact source. HTTP status, the server's
//! declaration and a recognizable file header are independent observations.
use super::{failure, now, Result};
use reqwest::{header, redirect, Client};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Fetch {
    /// HTTP(S) URL to retrieve. No model-provider credentials are attached.
    pub url: String,
    /// Optionally compare the returned bytes' recognizable header with this format.
    /// A header match does not verify a document's contents.
    #[serde(default)]
    pub expect: Option<Signature>,
    /// Bypass cached responses and perform a live HTTP fetch (default false).
    #[serde(default)]
    pub fresh: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Signature {
    Pdf,
    Html,
    Zip,
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl Signature {
    fn identify(bytes: &[u8]) -> Option<Self> {
        // Read bytes, never the URL/filename or a server's Content-Type claim.
        let text = bytes
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(bytes)
            .trim_ascii_start();
        if [b"<!doctype html".as_slice(), b"<html"].iter().any(|tag| {
            text.get(..tag.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(tag))
                && text
                    .get(tag.len())
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        }) {
            return Some(Self::Html);
        }
        if bytes.starts_with(b"%PDF-") {
            return Some(Self::Pdf);
        }
        if [b"PK\x03\x04", b"PK\x05\x06", b"PK\x07\x08"]
            .iter()
            .any(|tag| bytes.starts_with(*tag))
        {
            return Some(Self::Zip);
        }
        match super::context::image_media(bytes)? {
            "image/png" => Some(Self::Png),
            "image/jpeg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    fn media(self) -> &'static str {
        match self {
            Self::Pdf => "application/pdf",
            Self::Html => "text/html",
            Self::Zip => "application/zip",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }
}

impl Fetch {
    pub fn validate(&self) -> Result<url::Url> {
        let url = crate::http_fetch::parse_url(&self.url).map_err(failure)?;
        crate::http_fetch::validate_url_host(&url).map_err(failure)?;
        Ok(url)
    }
}

pub fn cache_key(input: &Fetch) -> Option<String> {
    if input.fresh {
        return None;
    }
    let mut parsed = crate::http_fetch::parse_url(&input.url).ok()?;
    parsed.set_fragment(None);
    let canonical = json!({
        "url": parsed.as_str(),
        "expect": input.expect,
    });
    let bytes = serde_json::to_vec(&canonical).ok()?;
    let digest = crate::store::sha256_bytes(&bytes);
    Some(format!("web.fetch:v1:{digest}"))
}

pub(super) struct Body {
    pub media: &'static str,
    pub bytes: Vec<u8>,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_REDIRECTS: usize = 10;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const INLINE_FETCH_EXCERPT_BYTES: usize = 4 * 1024;
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

fn starts_with_tag(bytes: &[u8], pos: usize, name: &[u8]) -> bool {
    bytes
        .get(pos..pos + name.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(name))
        && bytes
            .get(pos + name.len())
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
}

fn find_tag_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return i + 1,
            None => {}
        }
        i += 1;
    }
    bytes.len()
}

fn skip_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i + 2 < bytes.len() {
        if &bytes[i..i + 3] == b"-->" {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_raw_tag(bytes: &[u8], start: usize, close_name: &[u8]) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            return bytes.len();
        };
        let pos = i + rel;
        if bytes.get(pos + 1) == Some(&b'/') && starts_with_tag(bytes, pos + 2, close_name) {
            return bytes[pos + 2 + close_name.len()..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(bytes.len(), |p| pos + 2 + close_name.len() + p + 1);
        }
        i = pos + 1;
    }
    bytes.len()
}

fn skip_head(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            return bytes.len();
        };
        let pos = i + rel;
        if bytes[pos..].starts_with(b"<!--") {
            i = skip_comment(bytes, pos + 4);
        } else if bytes.get(pos + 1) == Some(&b'/') && starts_with_tag(bytes, pos + 2, b"head") {
            return bytes[pos + 6..]
                .iter()
                .position(|&b| b == b'>')
                .map_or(bytes.len(), |p| pos + 6 + p + 1);
        } else if starts_with_tag(bytes, pos + 1, b"body") {
            return pos;
        } else if starts_with_tag(bytes, pos + 1, b"script") {
            let after = find_tag_end(bytes, pos + 7);
            i = skip_raw_tag(bytes, after, b"script");
        } else if starts_with_tag(bytes, pos + 1, b"style") {
            let after = find_tag_end(bytes, pos + 6);
            i = skip_raw_tag(bytes, after, b"style");
        } else {
            i = pos + 1;
        }
    }
    bytes.len()
}

fn decode_html_entity(entity: &str) -> Option<char> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(dec) = entity.strip_prefix('#') {
        return dec.parse::<u32>().ok().and_then(char::from_u32);
    }
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "ndash" => Some('\u{2013}'),
        "mdash" => Some('\u{2014}'),
        "hellip" => Some('\u{2026}'),
        _ => None,
    }
}

fn push_preview_char(
    out: &mut String,
    pending_space: &mut bool,
    ch: char,
    max_bytes: usize,
) -> bool {
    if ch.is_whitespace() {
        if !out.is_empty() {
            *pending_space = true;
        }
        return true;
    }
    let needed = usize::from(*pending_space) + ch.len_utf8();
    if out.len() + needed > max_bytes {
        return false;
    }
    if *pending_space {
        out.push(' ');
        *pending_space = false;
    }
    out.push(ch);
    true
}

fn push_preview_text(
    out: &mut String,
    pending_space: &mut bool,
    text: &str,
    max_bytes: usize,
) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let search_end = (i + 12).min(bytes.len());
            if let Some(semi) = bytes[i + 1..search_end].iter().position(|&b| b == b';') {
                let entity = &text[i + 1..i + 1 + semi];
                if let Some(decoded) = decode_html_entity(entity) {
                    if !push_preview_char(out, pending_space, decoded, max_bytes) {
                        return false;
                    }
                    i += semi + 2;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        if !push_preview_char(out, pending_space, ch, max_bytes) {
            return false;
        }
        i += ch.len_utf8();
    }
    true
}

fn html_visible_preview(html: &str, max_bytes: usize) -> (String, bool) {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(max_bytes.min(html.len()));
    let mut pending_space = false;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                i = skip_comment(bytes, i + 4);
                if !out.is_empty() {
                    pending_space = true;
                }
                continue;
            }
            if let Some(&next) = bytes.get(i + 1) {
                if next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?') {
                    let is_closing = next == b'/';
                    let name_start = if is_closing { i + 2 } else { i + 1 };
                    let mut name_end = name_start;
                    while name_end < bytes.len()
                        && (bytes[name_end].is_ascii_alphanumeric() || bytes[name_end] == b'-')
                    {
                        name_end += 1;
                    }
                    let tag_name = &bytes[name_start..name_end];
                    let after_tag = find_tag_end(bytes, name_end);
                    let self_closing = after_tag >= 2
                        && bytes.get(after_tag - 1) == Some(&b'>')
                        && bytes.get(after_tag - 2) == Some(&b'/');

                    if !is_closing && !self_closing {
                        if tag_name.eq_ignore_ascii_case(b"head") {
                            i = skip_head(bytes, after_tag);
                        } else if tag_name.eq_ignore_ascii_case(b"script") {
                            i = skip_raw_tag(bytes, after_tag, b"script");
                        } else if tag_name.eq_ignore_ascii_case(b"style") {
                            i = skip_raw_tag(bytes, after_tag, b"style");
                        } else if tag_name.eq_ignore_ascii_case(b"svg") {
                            i = skip_raw_tag(bytes, after_tag, b"svg");
                        } else {
                            i = after_tag;
                        }
                    } else {
                        i = after_tag;
                    }

                    if !out.is_empty() {
                        pending_space = true;
                    }
                    continue;
                }
            }
            if !push_preview_char(&mut out, &mut pending_space, '<', max_bytes) {
                return (out, true);
            }
            i += 1;
            continue;
        }

        let end = bytes[i..]
            .iter()
            .position(|&b| b == b'<')
            .map_or(bytes.len(), |p| i + p);
        if !push_preview_text(&mut out, &mut pending_space, &html[i..end], max_bytes) {
            return (out, true);
        }
        i = end;
    }

    (out, false)
}

pub(super) async fn fetch(
    input: Fetch,
    mut stopped: impl FnMut() -> bool,
) -> Result<(Value, Option<Body>)> {
    let url = input.validate()?;
    let started_instant = Instant::now();
    let mut receipt = json!({"requested_url":input.url, "expected_signature":input.expect,
        "started":now(), "success":false, "capture_complete":false, "inline_complete":false,
        "body_complete":false, "body_supplied":false, "lead_only_not_full_read":true,
        "received_bytes":Value::Null, "total_bytes":0,
        "request_attempted":false, "automatic_retry":false});
    let operation = async {
        let mut current_url = url;
        let mut visited = std::collections::BTreeSet::new();
        visited.insert(current_url.as_str().to_owned());
        let mut final_response = None;
        for hops in 0..=MAX_REDIRECTS {
            let addresses = crate::http_fetch::resolve_and_validate(&current_url)
                .await
                .map_err(failure)?;
            let mut builder = Client::builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
                .retry(reqwest::retry::never())
                .redirect(redirect::Policy::none());
            if let Some(url::Host::Domain(host)) = current_url.host() {
                builder = builder.resolve_to_addrs(host, &addresses);
            }
            let client = builder.build()?;
            receipt["request_attempted"] = json!(true);
            let resp = client
                .get(current_url.clone())
                .header(
                    header::ACCEPT,
                    "application/pdf,text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header(header::ACCEPT_ENCODING, "identity")
                .header(header::USER_AGENT, DEFAULT_USER_AGENT)
                .send()
                .await?;
            if let Some(peer) = resp.remote_addr() {
                if crate::http_fetch::is_non_public_ip(peer.ip()) {
                    return Err(failure("Blocked connection to non-public IP address"));
                }
            }
            if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = resp.headers().get(header::LOCATION) {
                    if hops == MAX_REDIRECTS {
                        return Err(failure(format!(
                            "Exceeded maximum of {MAX_REDIRECTS} HTTP redirects"
                        )));
                    }
                    let loc = location
                        .to_str()
                        .map_err(|_| failure("Redirect Location header is not valid ASCII"))?;
                    let next = current_url
                        .join(loc)
                        .map_err(|e| failure(format!("Invalid redirect URL: {e}")))?;
                    let next = crate::http_fetch::parse_url(next.as_str()).map_err(failure)?;
                    crate::http_fetch::validate_url_host(&next).map_err(failure)?;
                    if !visited.insert(next.as_str().to_owned()) {
                        return Err(failure("HTTP redirect loop detected"));
                    }
                    current_url = next;
                    continue;
                }
            }
            final_response = Some(resp);
            break;
        }
        let mut response = final_response
            .ok_or_else(|| failure(format!("Exceeded maximum of {MAX_REDIRECTS} HTTP redirects")))?;
        let status = response.status();
        let field = |name| {
            response
                .headers()
                .get(name)
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        };
        let encoding = field(header::CONTENT_ENCODING);
        let identity = encoding
            .as_deref()
            .is_none_or(|v| v.trim().eq_ignore_ascii_case("identity"));
        let final_url = crate::secret_hygiene::strip_url_userinfo(response.url().as_str())
            .unwrap_or_else(|| response.url().as_str().to_owned());
        receipt["final_url"] = json!(final_url);
        receipt["http_status"] = json!(status.as_u16());
        receipt["http_success"] = json!(status.is_success());
        receipt["content_type"] = json!(field(header::CONTENT_TYPE));
        receipt["content_encoding"] = json!(encoding);
        if !identity {
            let enc_label = encoding.as_deref().unwrap_or("unknown").trim();
            receipt["content_encoding_note"] = json!(format!(
                "Server returned Content-Encoding: {enc_label} despite Accept-Encoding: identity; retained raw encoded bytes without decompressing, so signature inspection and inline text preview were skipped."
            ));
        }
        if let Some(declared) = response
            .content_length()
            .filter(|&len| len > MAX_BODY_BYTES as u64)
        {
            return Err(failure(format!(
                "Response Content-Length ({declared} bytes) exceeds the {} MiB retrieval cap",
                MAX_BODY_BYTES / (1024 * 1024)
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            let next_len = bytes.len().saturating_add(chunk.len());
            if next_len > MAX_BODY_BYTES {
                return Err(failure(format!(
                    "Response body exceeds the {} MiB retrieval cap (received {} bytes so far)",
                    MAX_BODY_BYTES / (1024 * 1024),
                    next_len
                )));
            }
            bytes.try_reserve(chunk.len())?;
            bytes.extend_from_slice(&chunk);
        }
        let capture_complete = true;
        receipt["received_bytes"] = json!(bytes.len());
        let signature = if identity {
            Signature::identify(&bytes)
        } else {
            None
        };
        let matched = input.expect.map(|expected| signature == Some(expected));
        receipt["capture_complete"] = json!(capture_complete);
        receipt["total_bytes"] = json!(bytes.len());
        receipt["observed_signature"] = json!(signature);
        receipt["signature_matches"] = json!(matched);
        receipt["success"] = json!(status.is_success() && matched != Some(false));
        if !status.is_success() {
            receipt["failure"] = json!("http_status");
        } else if matched == Some(false) {
            receipt["failure"] = json!("expected_header_not_observed");
        }
        let media = signature.map(Signature::media).unwrap_or_else(|| {
            if identity && std::str::from_utf8(&bytes).is_ok() {
                "text/plain; charset=utf-8"
            } else {
                "application/octet-stream"
            }
        });
        let mut inline_complete = identity && bytes.is_empty();
        if identity {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                if signature == Some(Signature::Html) {
                    let (preview, truncated) =
                        html_visible_preview(text, INLINE_FETCH_EXCERPT_BYTES);
                    receipt["text_excerpt"] = json!(preview);
                    receipt["text_truncated"] = json!(truncated);
                    // HTML previews strip markup, scripts, attributes, and link hrefs;
                    // never mark a tag-stripped HTML preview as a full inline read.
                    inline_complete = false;
                } else {
                    let mut end = text.len().min(INLINE_FETCH_EXCERPT_BYTES);
                    while end > 0 && !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    let truncated = end < text.len();
                    receipt["text_excerpt"] = json!(&text[..end]);
                    receipt["text_truncated"] = json!(truncated);
                    inline_complete = !truncated;
                }
            }
        }
        let lead_only_not_full_read = !inline_complete || !capture_complete;
        receipt["inline_complete"] = json!(inline_complete);
        receipt["body_complete"] = json!(inline_complete);
        receipt["body_supplied"] = json!(inline_complete);
        receipt["lead_only_not_full_read"] = json!(lead_only_not_full_read);
        Ok::<_, super::Error>(Body { media, bytes })
    };
    let cancellation = async {
        while !stopped() {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    };
    let result = tokio::select! {
        biased;
        _ = cancellation => None,
        outcome = operation => Some(outcome),
    };
    receipt["finished"] = json!(now());
    receipt["elapsed_ms"] = json!(started_instant.elapsed().as_millis() as u64);
    let body = match result {
        Some(Ok(body)) => Some(body),
        Some(Err(error)) => {
            let live = crate::secret_hygiene::collect_live_secrets(&[]);
            let detail = crate::secret_hygiene::redact_text(&error.to_string(), &live).text;
            receipt["failure"] = json!("retrieval_failed");
            receipt["detail"] = json!(detail);
            None
        }
        None => {
            receipt["failure"] = json!("cancelled");
            None
        }
    };
    Ok((receipt, body))
}
