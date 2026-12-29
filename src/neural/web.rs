//! Persona-chosen retrieval of an exact source. HTTP status, the server's
//! declaration and a recognizable file header are independent observations.
use super::{failure, now, Result};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header, redirect, Client,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::Read as _,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Fetch {
    /// HTTP(S) URL to retrieve. No model-provider credentials are attached.
    pub url: String,
    /// Optionally compare the returned bytes' recognizable header with this format
    /// (`pdf|html|zip|png|jpeg|gif|webp` only; omit or null for JSON/text/APIs).
    /// A header match does not verify a document's contents.
    #[serde(default)]
    pub expect: Option<Signature>,
    /// Bypass cached responses and perform a live HTTP fetch (default false).
    #[serde(default, alias = "force_refresh")]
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
        let mut text = bytes
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(bytes)
            .trim_ascii_start();
        loop {
            if text.starts_with(b"<!--") {
                let after = skip_comment(text, 4);
                text = text[after..].trim_ascii_start();
            } else if text.starts_with(b"<?xml")
                && text
                    .get(5)
                    .is_some_and(|b| b.is_ascii_whitespace() || *b == b'?')
            {
                let Some(end_rel) = text[5..].windows(2).position(|w| w == b"?>") else {
                    break;
                };
                text = text[5 + end_rel + 2..].trim_ascii_start();
            } else {
                break;
            }
        }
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
    let normalized_url = super::web_browse::normalize_cache_url(&input.url)?;
    // Keep `expect` in the cache key because cached receipts are returned directly
    // without re-evaluating `expected_signature` / `signature_matches`.
    let canonical = json!({
        "url": normalized_url,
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
const OVERALL_FETCH_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_REDIRECTS: usize = 10;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONTENT_ENCODINGS: usize = 3;
const MAX_GZIP_MEMBERS: usize = 256;
const INLINE_FETCH_EXCERPT_BYTES: usize = 4 * 1024;
const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";
const DEFAULT_FETCH_MAX_CONCURRENT: usize = 8;
const MIN_FETCH_MAX_CONCURRENT: usize = 1;
const MAX_FETCH_MAX_CONCURRENT: usize = 32;
const FETCH_QUEUE_WAIT_TIMEOUT: Duration = Duration::from_secs(90);

static WEB_FETCH_SEMAPHORE: std::sync::OnceLock<tokio::sync::Semaphore> =
    std::sync::OnceLock::new();

fn web_fetch_semaphore() -> &'static tokio::sync::Semaphore {
    WEB_FETCH_SEMAPHORE.get_or_init(|| {
        let max_concurrent = std::env::var("AI_PERSONAS_FETCH_MAX_CONCURRENT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_FETCH_MAX_CONCURRENT)
            .clamp(MIN_FETCH_MAX_CONCURRENT, MAX_FETCH_MAX_CONCURRENT);
        tokio::sync::Semaphore::new(max_concurrent)
    })
}

struct SafePublicDnsResolver;

impl Resolve for SafePublicDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let trimmed = host.trim_end_matches('.');
            let url_str = if trimmed.contains(':') && !trimmed.starts_with('[') {
                format!("https://[{trimmed}]/")
            } else {
                format!("https://{trimmed}/")
            };
            let synthetic_url = crate::http_fetch::parse_url(&url_str).map_err(failure)?;
            let mut addresses = crate::http_fetch::resolve_and_validate(&synthetic_url)
                .await
                .map_err(failure)?;
            for addr in &mut addresses {
                addr.set_port(0);
            }
            let addrs: Addrs = Box::new(addresses.into_iter());
            Ok(addrs)
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EnvProxyConfig {
    http_proxy: Option<String>,
    https_proxy: Option<String>,
    all_proxy: Option<String>,
    no_proxy: Option<String>,
}

fn sanitize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else if !trimmed.contains(['/', '@']) {
        format!("http://{trimmed}")
    } else {
        return None;
    };
    let mut parsed = url::Url::parse(&candidate).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        parsed.set_username("").ok()?;
        parsed.set_password(None).ok()?;
    }
    Some(parsed.into())
}

fn read_first_sanitized_proxy(vars: &[&str]) -> Option<String> {
    for var in vars {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return sanitize_proxy_url(trimmed);
            }
        }
    }
    None
}

fn no_proxy_matches(no_proxy_list: &str, url: &url::Url) -> bool {
    let Some(host_raw) = url.host_str() else {
        return false;
    };
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    let url_port = url.port_or_known_default();
    for raw_entry in no_proxy_list.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (entry_host, entry_port) = if let Some(rest) = entry.strip_prefix('[') {
            match rest.split_once(']') {
                Some((ipv6, tail)) => {
                    let port = tail
                        .strip_prefix(':')
                        .and_then(|p| p.parse::<u16>().ok());
                    (ipv6, port)
                }
                None => continue,
            }
        } else if entry.matches(':').count() == 1 {
            match entry.rsplit_once(':') {
                Some((h, p)) => match p.parse::<u16>() {
                    Ok(port) => (h, Some(port)),
                    Err(_) => (entry, None),
                },
                None => (entry, None),
            }
        } else {
            (entry, None)
        };
        if entry_port.is_some() && entry_port != url_port {
            continue;
        }
        let pattern = entry_host.trim_start_matches('.').trim_end_matches('.');
        if pattern.is_empty() {
            continue;
        }
        if host.eq_ignore_ascii_case(pattern) {
            return true;
        }
        if host.len() > pattern.len() {
            let split = host.len() - pattern.len();
            if host.as_bytes().get(split.saturating_sub(1)) == Some(&b'.')
                && host[split..].eq_ignore_ascii_case(pattern)
            {
                return true;
            }
        }
    }
    false
}

impl EnvProxyConfig {
    fn from_env() -> Self {
        let http_proxy = read_first_sanitized_proxy(&["HTTP_PROXY", "http_proxy"]);
        let https_proxy = read_first_sanitized_proxy(&["HTTPS_PROXY", "https_proxy"]);
        let all_proxy = read_first_sanitized_proxy(&["ALL_PROXY", "all_proxy"]);
        let no_proxy = ["NO_PROXY", "no_proxy"]
            .iter()
            .find_map(|var| std::env::var(var).ok().filter(|v| !v.trim().is_empty()));
        Self {
            http_proxy,
            https_proxy,
            all_proxy,
            no_proxy,
        }
    }

    fn proxy_for_url(&self, url: &url::Url) -> Option<&str> {
        if self
            .no_proxy
            .as_deref()
            .is_some_and(|list| no_proxy_matches(list, url))
        {
            return None;
        }
        match url.scheme() {
            "http" => self.http_proxy.as_deref().or(self.all_proxy.as_deref()),
            "https" => self.https_proxy.as_deref().or(self.all_proxy.as_deref()),
            _ => None,
        }
    }
}

static ENV_PROXY_CONFIG: std::sync::OnceLock<EnvProxyConfig> = std::sync::OnceLock::new();

fn env_proxy_config() -> &'static EnvProxyConfig {
    ENV_PROXY_CONFIG.get_or_init(EnvProxyConfig::from_env)
}

static DIRECT_WEB_CLIENT: std::sync::OnceLock<std::result::Result<Client, String>> =
    std::sync::OnceLock::new();
static PROXY_WEB_CLIENT: std::sync::OnceLock<std::result::Result<Client, String>> =
    std::sync::OnceLock::new();

fn base_web_client_builder() -> reqwest::ClientBuilder {
    crate::http_fetch::client_builder_with_env_tls(Client::builder())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .retry(reqwest::retry::never())
        .redirect(redirect::Policy::none())
        .pool_max_idle_per_host(8)
        .pool_idle_timeout(Some(Duration::from_secs(60)))
        .no_proxy()
}

fn direct_web_client() -> Result<&'static Client> {
    let entry = DIRECT_WEB_CLIENT.get_or_init(|| {
        base_web_client_builder()
            .dns_resolver(Arc::new(SafePublicDnsResolver))
            .build()
            .map_err(|e| format!("Failed to build direct web.fetch HTTP client: {e}"))
    });
    match entry {
        Ok(client) => Ok(client),
        Err(msg) => Err(failure(msg.clone())),
    }
}

fn proxy_web_client() -> Result<&'static Client> {
    let entry = PROXY_WEB_CLIENT.get_or_init(|| {
        let cfg = env_proxy_config();
        let no_proxy = cfg
            .no_proxy
            .as_deref()
            .and_then(reqwest::NoProxy::from_string);
        let mut builder = base_web_client_builder();
        if let Some(ref url) = cfg.http_proxy {
            let proxy = reqwest::Proxy::http(url)
                .map_err(|e| format!("Invalid sanitized HTTP_PROXY URL: {e}"))?
                .no_proxy(no_proxy.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = cfg.https_proxy {
            let proxy = reqwest::Proxy::https(url)
                .map_err(|e| format!("Invalid sanitized HTTPS_PROXY URL: {e}"))?
                .no_proxy(no_proxy.clone());
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = cfg.all_proxy {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|e| format!("Invalid sanitized ALL_PROXY URL: {e}"))?
                .no_proxy(no_proxy);
            builder = builder.proxy(proxy);
        }
        builder
            .build()
            .map_err(|e| format!("Failed to build proxy web.fetch HTTP client: {e}"))
    });
    match entry {
        Ok(client) => Ok(client),
        Err(msg) => Err(failure(msg.clone())),
    }
}

fn parse_content_encodings(encoding: Option<&str>) -> Vec<String> {
    encoding
        .unwrap_or("")
        .split(',')
        .map(|tok| tok.trim().to_ascii_lowercase())
        .filter(|tok| !tok.is_empty() && tok != "identity")
        .collect()
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        let idx = ((crc ^ u32::from(b)) & 0xff) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

fn inflate_raw_deflate(
    deflate_bytes: &[u8],
    expected_crc32: Option<u32>,
    uncompressed_hint: u32,
    remaining_bytes: usize,
    total_cap_bytes: usize,
) -> Result<Vec<u8>> {
    let comp_len = u32::try_from(deflate_bytes.len())
        .map_err(|_| failure("Compressed response body too large to decode"))?;
    let mut header = [0u8; 30];
    header[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
    header[4..6].copy_from_slice(&20u16.to_le_bytes());
    header[8..10].copy_from_slice(&8u16.to_le_bytes());
    header[14..18].copy_from_slice(&expected_crc32.unwrap_or(0).to_le_bytes());
    header[18..22].copy_from_slice(&comp_len.to_le_bytes());
    header[22..26].copy_from_slice(&uncompressed_hint.to_le_bytes());
    let mut chained = std::io::Cursor::new(header).chain(std::io::Cursor::new(deflate_bytes));
    let mut entry = zip::read::read_zipfile_from_stream(&mut chained)
        .map_err(|e| failure(format!("Failed to initialize deflate decoder: {e}")))?
        .ok_or_else(|| failure("Failed to initialize deflate stream"))?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match entry.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > remaining_bytes {
                    return Err(failure(format!(
                        "Decompressed response body exceeds the {} MiB retrieval cap",
                        total_cap_bytes / (1024 * 1024)
                    )));
                }
                out.try_reserve(n)?;
                out.extend_from_slice(&buf[..n]);
            }
            Err(err)
                if expected_crc32.is_none()
                    && err.kind() == std::io::ErrorKind::InvalidData
                    && err.to_string() == "Invalid checksum"
                    && crc32_ieee(&out) != 0 =>
            {
                break;
            }
            Err(err) => {
                return Err(failure(format!("Failed to decompress response body: {err}")));
            }
        }
    }
    Ok(out)
}

fn parse_gzip_member_header(raw: &[u8], pos: usize) -> Result<usize> {
    if pos.saturating_add(18) > raw.len()
        || raw[pos] != 0x1f
        || raw[pos + 1] != 0x8b
        || raw[pos + 2] != 8
    {
        return Err(failure("Invalid gzip header in HTTP response"));
    }
    let flg = raw[pos + 3];
    if (flg & 0xe0) != 0 {
        return Err(failure("Unsupported reserved gzip header flags"));
    }
    let max_trailer_start = raw.len() - 8;
    let mut cursor = pos + 10;
    if (flg & 0x04) != 0 {
        if cursor + 2 > max_trailer_start {
            return Err(failure("Truncated gzip FEXTRA header"));
        }
        let xlen = u16::from_le_bytes([raw[cursor], raw[cursor + 1]]) as usize;
        cursor = cursor.saturating_add(2).saturating_add(xlen);
        if cursor > max_trailer_start {
            return Err(failure("Truncated gzip FEXTRA payload"));
        }
    }
    if (flg & 0x08) != 0 {
        let Some(rel) = raw[cursor..max_trailer_start].iter().position(|&b| b == 0) else {
            return Err(failure("Unterminated gzip FNAME header"));
        };
        cursor += rel + 1;
    }
    if (flg & 0x10) != 0 {
        let Some(rel) = raw[cursor..max_trailer_start].iter().position(|&b| b == 0) else {
            return Err(failure("Unterminated gzip FCOMMENT header"));
        };
        cursor += rel + 1;
    }
    if (flg & 0x02) != 0 {
        if cursor + 2 > max_trailer_start {
            return Err(failure("Truncated gzip FHCRC header"));
        }
        let expected_hcrc = u16::from_le_bytes([raw[cursor], raw[cursor + 1]]);
        let actual_hcrc = (crc32_ieee(&raw[pos..cursor]) & 0xffff) as u16;
        if actual_hcrc != expected_hcrc {
            return Err(failure("Gzip header CRC16 mismatch"));
        }
        cursor += 2;
    }
    Ok(cursor)
}

fn looks_like_gzip_member_start(raw: &[u8], pos: usize) -> bool {
    pos.saturating_add(18) <= raw.len()
        && raw[pos] == 0x1f
        && raw[pos + 1] == 0x8b
        && raw[pos + 2] == 8
        && (raw[pos + 3] & 0xe0) == 0
}

/// Multi-member RFC 1952 gzip decoder (equivalent to `MultiGzDecoder`) with a strict
/// total decompressed byte cap and member-count cap.
fn decompress_gzip(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut members = 0usize;
    while pos < raw.len() {
        members += 1;
        if members > MAX_GZIP_MEMBERS {
            return Err(failure(format!(
                "HTTP gzip response exceeded maximum of {MAX_GZIP_MEMBERS} concatenated members"
            )));
        }
        let deflate_start = parse_gzip_member_header(raw, pos)?;
        let max_trailer_start = raw.len() - 8;
        let remaining_budget = max_bytes.saturating_sub(out.len());
        let member_out = inflate_raw_deflate(
            &raw[deflate_start..max_trailer_start],
            None,
            0,
            remaining_budget,
            max_bytes,
        )?;
        let actual_crc = crc32_ieee(&member_out);
        let actual_isize = member_out.len() as u32;
        let mut expected_trailer = [0u8; 8];
        expected_trailer[0..4].copy_from_slice(&actual_crc.to_le_bytes());
        expected_trailer[4..8].copy_from_slice(&actual_isize.to_le_bytes());

        // Find the earliest valid member boundary matching (CRC32, ISIZE). Checking
        // concatenated-member boundaries before raw.len() handles identical concatenated
        // members (e.g. gzip("x") || gzip("x")) without dropping trailing members.
        let mut next_pos: Option<usize> = None;
        let search_start = deflate_start.saturating_add(2);
        if search_start <= max_trailer_start {
            let mut scan = search_start;
            while scan <= max_trailer_start {
                let Some(rel) = raw[scan..]
                    .windows(8)
                    .position(|w| w == expected_trailer)
                else {
                    break;
                };
                let t = scan + rel;
                let after = t + 8;
                if after < raw.len() && looks_like_gzip_member_start(raw, after) {
                    if inflate_raw_deflate(
                        &raw[deflate_start..t],
                        Some(actual_crc),
                        actual_isize,
                        remaining_budget,
                        max_bytes,
                    )
                    .is_ok_and(|verified| verified.len() == member_out.len())
                    {
                        next_pos = Some(after);
                        break;
                    }
                } else if after == raw.len() {
                    next_pos = Some(raw.len());
                    break;
                }
                scan = t + 1;
            }
        }

        let Some(advance_to) = next_pos else {
            return Err(failure("Gzip checksum or decompressed size mismatch"));
        };
        if out.len().saturating_add(member_out.len()) > max_bytes {
            return Err(failure(format!(
                "Decompressed response body exceeds the {} MiB retrieval cap",
                max_bytes / (1024 * 1024)
            )));
        }
        out.try_reserve(member_out.len())?;
        out.extend_from_slice(&member_out);
        pos = advance_to;
    }
    Ok(out)
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in bytes {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

fn decompress_deflate(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if raw.len() >= 6 {
        let cmf = raw[0];
        let flg = raw[1];
        let cm = cmf & 0x0f;
        let cinfo = cmf >> 4;
        let check = (u16::from(cmf) << 8) | u16::from(flg);
        if cm == 8 && cinfo <= 7 && check % 31 == 0 && (flg & 0x20) == 0 {
            let trailer_start = raw.len() - 4;
            let expected_adler = u32::from_be_bytes([
                raw[trailer_start],
                raw[trailer_start + 1],
                raw[trailer_start + 2],
                raw[trailer_start + 3],
            ]);
            match inflate_raw_deflate(&raw[2..trailer_start], None, 0, max_bytes, max_bytes) {
                Ok(out) if adler32(&out) == expected_adler => return Ok(out),
                Err(err) if err.to_string().contains("retrieval cap") => return Err(err),
                _ => {}
            }
        }
    }
    inflate_raw_deflate(raw, None, 0, max_bytes, max_bytes)
}

fn decompress_zstd(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut decoder = zstd::stream::read::Decoder::with_buffer(std::io::Cursor::new(raw))
        .map_err(|e| failure(format!("Failed to initialize zstd decoder: {e}")))?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match decoder.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(failure(format!(
                        "Decompressed response body exceeds the {} MiB retrieval cap",
                        max_bytes / (1024 * 1024)
                    )));
                }
                out.try_reserve(n)?;
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) => {
                return Err(failure(format!(
                    "Failed to decompress zstd response body: {err}"
                )));
            }
        }
    }
    Ok(out)
}

enum DecodeOutcome {
    Identity(Vec<u8>),
    Decoded(Vec<u8>),
    Unsupported(Vec<u8>),
}

fn decode_content_encodings(
    raw: Vec<u8>,
    encodings: &[String],
    max_bytes: usize,
) -> std::result::Result<DecodeOutcome, (super::Error, Vec<u8>)> {
    if encodings.is_empty() {
        return Ok(DecodeOutcome::Identity(raw));
    }
    if encodings.len() > MAX_CONTENT_ENCODINGS
        || !encodings
            .iter()
            .all(|e| matches!(e.as_str(), "gzip" | "x-gzip" | "deflate" | "zstd"))
    {
        return Ok(DecodeOutcome::Unsupported(raw));
    }
    let mut current: Option<Vec<u8>> = None;
    for enc in encodings.iter().rev() {
        let src: &[u8] = current.as_deref().unwrap_or(&raw);
        let decoded = match enc.as_str() {
            "gzip" | "x-gzip" => decompress_gzip(src, max_bytes),
            "deflate" => decompress_deflate(src, max_bytes),
            "zstd" => decompress_zstd(src, max_bytes),
            _ => unreachable!(),
        };
        match decoded {
            Ok(next) => current = Some(next),
            Err(err) => return Err((err, raw)),
        }
    }
    Ok(DecodeOutcome::Decoded(current.unwrap_or(raw)))
}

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
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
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

pub(super) async fn fetch<F, Fut>(
    input: Fetch,
    mut stopped: F,
) -> Result<(Value, Option<Body>)>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let url = input.validate()?;
    let started_instant = Instant::now();
    let mut receipt = json!({"requested_url":input.url, "expected_signature":input.expect,
        "started":now(), "success":false, "capture_complete":false, "inline_complete":false,
        "body_complete":false, "body_supplied":false, "lead_only_not_full_read":true,
        "received_bytes":Value::Null, "total_bytes":0,
        "request_attempted":false, "automatic_retry":false});
    if stopped().await {
        receipt["finished"] = json!(now());
        receipt["elapsed_ms"] = json!(started_instant.elapsed().as_millis() as u64);
        receipt["failure"] = json!("cancelled");
        return Ok((receipt, None));
    }
    let operation = async {
        let _permit = tokio::time::timeout(
            FETCH_QUEUE_WAIT_TIMEOUT,
            web_fetch_semaphore().acquire(),
        )
        .await
        .map_err(|_| {
            failure(format!(
                "Timed out waiting for a web.fetch concurrency slot after {}s",
                FETCH_QUEUE_WAIT_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|_| failure("web.fetch concurrency limiter closed"))?;
        tokio::time::timeout(OVERALL_FETCH_TIMEOUT, async {
        let proxy_cfg = env_proxy_config();
        let mut current_url = url;
        let mut visited = std::collections::BTreeSet::new();
        visited.insert(current_url.as_str().to_owned());
        let mut final_response = None;
        for hops in 0..=MAX_REDIRECTS {
            crate::http_fetch::validate_url_host(&current_url).map_err(failure)?;
            let routed_via_proxy = proxy_cfg.proxy_for_url(&current_url).is_some();
            if routed_via_proxy {
                // Close proxy-mode SSRF bypass by validating resolved destination IPs
                // before delegating the connection to HTTP_PROXY/HTTPS_PROXY/ALL_PROXY.
                crate::http_fetch::resolve_and_validate(&current_url)
                    .await
                    .map_err(failure)?;
            }
            let client = if routed_via_proxy {
                proxy_web_client()?
            } else {
                direct_web_client()?
            };
            receipt["request_attempted"] = json!(true);
            let resp = client
                .get(current_url.clone())
                .header(
                    header::ACCEPT,
                    "application/pdf,text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                )
                .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
                .header(header::ACCEPT_ENCODING, "gzip, deflate, zstd")
                .header(header::USER_AGENT, DEFAULT_USER_AGENT)
                .send()
                .await?;
            if !routed_via_proxy
                && resp
                    .remote_addr()
                    .is_some_and(|peer| crate::http_fetch::is_non_public_ip(peer.ip()))
            {
                return Err(failure("Blocked connection to non-public IP address"));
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
        let encodings = parse_content_encodings(encoding.as_deref());
        let final_url = crate::secret_hygiene::strip_url_userinfo(response.url().as_str())
            .unwrap_or_else(|| response.url().as_str().to_owned());
        receipt["final_url"] = json!(final_url);
        receipt["http_status"] = json!(status.as_u16());
        receipt["http_success"] = json!(status.is_success());
        receipt["content_type"] = json!(field(header::CONTENT_TYPE));
        receipt["content_encoding"] = json!(encoding);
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
        let wire_len = bytes.len();
        let decoded = if encodings.is_empty() {
            true
        } else {
            let encodings_owned = encodings.clone();
            let decode_outcome = tokio::task::spawn_blocking(move || {
                decode_content_encodings(bytes, &encodings_owned, MAX_BODY_BYTES)
            })
            .await
            .map_err(|e| failure(format!("Decompression worker failed: {e}")))?;
            match decode_outcome {
                Ok(DecodeOutcome::Identity(orig)) => {
                    bytes = orig;
                    true
                }
                Ok(DecodeOutcome::Decoded(decompressed)) => {
                    bytes = decompressed;
                    receipt["wire_bytes"] = json!(wire_len);
                    true
                }
                Ok(DecodeOutcome::Unsupported(orig)) => {
                    bytes = orig;
                    let enc_label = encoding.as_deref().unwrap_or("unknown").trim();
                    receipt["content_encoding_note"] = json!(format!(
                        "Server returned unsupported Content-Encoding: {enc_label} despite Accept-Encoding: gzip, deflate, zstd; retained raw encoded bytes without decompressing, so signature inspection and inline text preview were skipped."
                    ));
                    false
                }
                Err((err, orig)) => {
                    if !status.is_success() && !err.to_string().contains("retrieval cap") {
                        bytes = orig;
                        let enc_label = encoding.as_deref().unwrap_or("unknown").trim();
                        receipt["content_encoding_note"] = json!(format!(
                            "Server returned Content-Encoding: {enc_label} on HTTP {} that could not be decompressed ({err}); retained raw bytes.",
                            status.as_u16()
                        ));
                        false
                    } else {
                        return Err(err);
                    }
                }
            }
        };
        let capture_complete = true;
        receipt["received_bytes"] = json!(bytes.len());
        let signature = if decoded {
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
            if decoded && std::str::from_utf8(&bytes).is_ok() {
                "text/plain; charset=utf-8"
            } else {
                "application/octet-stream"
            }
        });
        let mut inline_complete = decoded && bytes.is_empty();
        if decoded {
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
        })
        .await
        .map_err(|_| {
            failure(format!(
                "web.fetch timed out after overall limit of {}s",
                OVERALL_FETCH_TIMEOUT.as_secs()
            ))
        })?
    };
    let cancellation = async {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if stopped().await {
                break;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_force_refresh_alias_and_cache_key_normalization() {
        let parsed: Fetch = serde_json::from_value(json!({
            "url": "https://example.com/report/?utm_source=x&b=2&a=1#frag",
            "force_refresh": true
        }))
        .expect("force_refresh alias accepted");
        assert!(parsed.fresh);
        assert!(cache_key(&parsed).is_none());

        let a = Fetch {
            url: "https://example.com/report/?b=2&utm_campaign=c&a=1#sec".to_owned(),
            expect: None,
            fresh: false,
        };
        let b = Fetch {
            url: "https://example.com/report?a=1&b=2".to_owned(),
            expect: None,
            fresh: false,
        };
        assert_eq!(cache_key(&a), cache_key(&b));
        assert!(cache_key(&a).unwrap().starts_with("web.fetch:v1:"));
    }

    fn make_stored_gzip_member(payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0xff];
        // Valid RFC 1951 stored deflate blocks (max 65535 bytes per block).
        if payload.is_empty() {
            out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
        } else {
            let chunks: Vec<&[u8]> = payload.chunks(65_535).collect();
            for (idx, chunk) in chunks.iter().enumerate() {
                let is_final = u8::from(idx + 1 == chunks.len());
                let len = chunk.len() as u16;
                let nlen = !len;
                out.push(is_final);
                out.extend_from_slice(&len.to_le_bytes());
                out.extend_from_slice(&nlen.to_le_bytes());
                out.extend_from_slice(chunk);
            }
        }
        let crc = crc32_ieee(payload);
        let isize_val = payload.len() as u32;
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&isize_val.to_le_bytes());
        out
    }

    #[test]
    fn crc32_and_multi_member_gzip_decode_with_size_cap() {
        assert_eq!(crc32_ieee(b""), 0);
        assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);

        // Single member.
        let single = make_stored_gzip_member(b"hello world");
        assert_eq!(
            decompress_gzip(&single, 1024).expect("single member"),
            b"hello world"
        );

        // Concatenated distinct members.
        let mut multi = make_stored_gzip_member(b"first part + ");
        multi.extend_from_slice(&make_stored_gzip_member(b"second part"));
        assert_eq!(
            decompress_gzip(&multi, 1024).expect("multi member"),
            b"first part + second part"
        );

        // Concatenated identical members must not lose the second member.
        let dup_part = make_stored_gzip_member(b"repeat!");
        let mut dup = dup_part.clone();
        dup.extend_from_slice(&dup_part);
        assert_eq!(
            decompress_gzip(&dup, 1024).expect("identical multi member"),
            b"repeat!repeat!"
        );

        // Total decompressed size cap enforced across concatenated members.
        let err = decompress_gzip(&multi, 16)
            .expect_err("multi-member exceeding cap must fail")
            .to_string();
        assert!(err.contains("retrieval cap"), "unexpected error: {err}");

        // Corrupted CRC32 rejected.
        let mut bad = single.clone();
        let last = bad.len() - 5;
        bad[last] ^= 0xff;
        assert!(decompress_gzip(&bad, 1024).is_err());
    }

    #[test]
    fn proxy_sanitization_and_routing_respects_http_https_and_no_proxy() {
        assert_eq!(
            sanitize_proxy_url("http://user:secret@proxy.example.com:8080/"),
            Some("http://proxy.example.com:8080/".to_owned())
        );
        assert_eq!(
            sanitize_proxy_url("proxy.example.com:3128"),
            Some("http://proxy.example.com:3128/".to_owned())
        );
        assert_eq!(sanitize_proxy_url("socks5://proxy.example.com:1080"), None);
        assert_eq!(sanitize_proxy_url("http://proxy.example.com:8080\r\nX: 1"), None);

        let cfg = EnvProxyConfig {
            http_proxy: sanitize_proxy_url("http://http-proxy.internal:8080"),
            https_proxy: sanitize_proxy_url("http://https-proxy.internal:8443"),
            all_proxy: None,
            no_proxy: Some("bypass.example.com, .corp.example.org:443".to_owned()),
        };
        let http_url = url::Url::parse("http://public.example.net/").unwrap();
        let https_url = url::Url::parse("https://public.example.net/").unwrap();
        let bypassed = url::Url::parse("https://bypass.example.com/").unwrap();
        let bypassed_sub = url::Url::parse("https://api.corp.example.org/").unwrap();
        let not_bypassed_port = url::Url::parse("https://api.corp.example.org:8443/").unwrap();

        assert_eq!(
            cfg.proxy_for_url(&http_url),
            Some("http://http-proxy.internal:8080/")
        );
        assert_eq!(
            cfg.proxy_for_url(&https_url),
            Some("http://https-proxy.internal:8443/")
        );
        assert_eq!(cfg.proxy_for_url(&bypassed), None);
        assert_eq!(cfg.proxy_for_url(&bypassed_sub), None);
        assert_eq!(
            cfg.proxy_for_url(&not_bypassed_port),
            Some("http://https-proxy.internal:8443/")
        );
    }
}
