//! HTTP(S) text retrieval with SSRF protection, redirect re-validation, timeouts, and body caps.
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::{Host, Url};

pub const PROFILE: &str = "https.get.v1";
pub const BODY_ESTIMATE_BYTES: usize = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 10;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INITIAL_BODY_RESERVE: usize = 64 * 1024;

pub fn client_revision() -> String {
    static REVISION: OnceLock<String> = OnceLock::new();
    REVISION
        .get_or_init(|| {
            let src = include_bytes!("http_fetch.rs");
            let cargo_toml = include_bytes!("../Cargo.toml");
            let cargo_lock = crate::computation::CARGO_LOCK.as_bytes();
            let mut bytes = Vec::with_capacity(src.len() + cargo_toml.len() + cargo_lock.len());
            bytes.extend_from_slice(src);
            bytes.extend_from_slice(cargo_toml);
            bytes.extend_from_slice(cargo_lock);
            crate::store::sha256_bytes(&bytes)
        })
        .clone()
}

pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0 // 0.0.0.0/8 unspecified / "this network"
                || v4.is_private() // 10/8, 172.16/12, 192.168/16
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // 100.64/10 CGNAT
                || v4.is_loopback() // 127/8
                || v4.is_link_local() // 169.254/16 link-local / cloud metadata
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0/24 IETF protocol
                || v4.is_documentation() // 192.0.2/24, 198.51.100/24, 203.0.113/24
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18/15 benchmarking
                || v4.is_multicast() // 224/4
                || o[0] >= 240 // 240/4 reserved & 255.255.255.255 broadcast
        }
        IpAddr::V6(v6) => {
            if v6.to_ipv4_mapped().is_some() {
                return true;
            }
            let s = v6.segments();
            if v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (s[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (s[0] & 0xffc0) == 0xfec0 // fec0::/10 deprecated site-local
                || (s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
                || (s[0] == 0x2001 && s[1] == 0x0000) // 2001::/32 Teredo
                || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0) // 100::/64 discard
                || s[0..6] == [0, 0, 0, 0, 0, 0] // ::/96 deprecated IPv4-compatible
                || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0xffff && s[5] == 0) // ::ffff:0:0:0/96
                || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001) // 64:ff9b:1::/48 local NAT64
            {
                return true;
            }
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
                let embedded = Ipv4Addr::from(((s[6] as u32) << 16) | (s[7] as u32));
                return is_non_public_ip(IpAddr::V4(embedded));
            }
            if s[0] == 0x2002 {
                let embedded = Ipv4Addr::from(((s[1] as u32) << 16) | (s[2] as u32));
                return is_non_public_ip(IpAddr::V4(embedded));
            }
            false
        }
    }
}

pub fn parse_url(input: &str) -> Result<Url, &'static str> {
    let url = Url::parse(input).map_err(|_| "invalid_url")?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err("http_url_required");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("userinfo_not_allowed");
    }
    Ok(url)
}

pub fn validate_url_host(url: &Url) -> Result<(), &'static str> {
    match url.host().ok_or("host_absent")? {
        Host::Ipv4(ip) => {
            if is_non_public_ip(IpAddr::V4(ip)) {
                return Err("private_address_blocked");
            }
        }
        Host::Ipv6(ip) => {
            if is_non_public_ip(IpAddr::V6(ip)) {
                return Err("private_address_blocked");
            }
        }
        Host::Domain(host) => {
            let trimmed = host.trim_end_matches('.');
            let dot_localhost = b".localhost";
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("localhost")
                || (trimmed.len() >= dot_localhost.len()
                    && trimmed.as_bytes()[trimmed.len() - dot_localhost.len()..]
                        .eq_ignore_ascii_case(dot_localhost))
                || trimmed.eq_ignore_ascii_case("metadata.google.internal")
                || trimmed.eq_ignore_ascii_case("metadata")
            {
                return Err("private_address_blocked");
            }
            if let Ok(ip) = trimmed.parse::<IpAddr>() {
                if is_non_public_ip(ip) {
                    return Err("private_address_blocked");
                }
            }
        }
    }
    Ok(())
}

pub(crate) async fn resolve_and_validate(url: &Url) -> Result<Vec<SocketAddr>, &'static str> {
    validate_url_host(url)?;
    let port = url.port_or_known_default().ok_or("port_absent")?;
    let mut addresses: Vec<SocketAddr> = match url.host().ok_or("host_absent")? {
        Host::Domain(host) => tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| "dns_failed")?
            .collect(),
        Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
    };
    addresses.sort();
    addresses.dedup();
    if addresses.is_empty() {
        return Err("dns_no_addresses");
    }
    if addresses.iter().any(|addr| is_non_public_ip(addr.ip())) {
        return Err("private_address_blocked");
    }
    Ok(addresses)
}

/// Validate the stored spelling of a historical origin declaration.
pub fn valid_origin(origin: &str) -> bool {
    parse_url(&format!("{origin}/")).is_ok_and(|url| url.origin().ascii_serialization() == origin)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub succeeded: bool,
    pub failure: Option<String>,
    pub request_may_have_started: bool,
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    pub content_type: Option<String>,
    pub resolved_addresses: Vec<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub started_at_unix: Option<u64>,
    pub finished_at_unix: Option<u64>,
    pub body: Option<String>,
    pub body_sha256: Option<String>,
}

fn clock() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|t| t.as_secs())
}

impl Outcome {
    fn initial() -> Self {
        Self {
            succeeded: false,
            failure: None,
            request_may_have_started: false,
            status: None,
            final_url: None,
            content_type: None,
            resolved_addresses: Vec::new(),
            peer: None,
            started_at_unix: clock(),
            finished_at_unix: None,
            body: None,
            body_sha256: None,
        }
    }
}

async fn retrieve(url: &str, outcome: &mut Outcome) -> Result<(), &'static str> {
    let mut current_url = parse_url(url)?;
    let mut visited = BTreeSet::new();
    visited.insert(current_url.as_str().to_owned());

    let mut response = None;
    for hops in 0..=MAX_REDIRECTS {
        outcome.resolved_addresses = resolve_and_validate(&current_url).await?;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if let Some(Host::Domain(host)) = current_url.host() {
            builder = builder.resolve_to_addrs(host, &outcome.resolved_addresses);
        }
        let client = builder.build().map_err(|_| "client_unavailable")?;
        outcome.request_may_have_started = true;
        let resp = client
            .get(current_url.clone())
            .header(
                reqwest::header::ACCEPT,
                "text/*, application/json, application/xml",
            )
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::USER_AGENT, "ai-personas/https.get.v1")
            .send()
            .await
            .map_err(|_| "request_failed")?;
        if let Some(peer) = resp.remote_addr() {
            if is_non_public_ip(peer.ip()) {
                return Err("private_address_blocked");
            }
        }
        if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if let Some(location) = resp.headers().get(reqwest::header::LOCATION) {
                if hops == MAX_REDIRECTS {
                    return Err("too_many_redirects");
                }
                let loc = location.to_str().map_err(|_| "invalid_redirect")?;
                let next = current_url.join(loc).map_err(|_| "invalid_redirect")?;
                let next = parse_url(next.as_str())?;
                validate_url_host(&next)?;
                if !visited.insert(next.as_str().to_owned()) {
                    return Err("redirect_loop");
                }
                current_url = next;
                continue;
            }
        }
        response = Some(resp);
        break;
    }
    let mut response = response.ok_or("too_many_redirects")?;
    outcome.status = Some(response.status().as_u16());
    outcome.final_url = Some(response.url().to_string());
    outcome.peer = response.remote_addr();
    if let Some(header) = response.headers().get(reqwest::header::CONTENT_TYPE) {
        let value = header.to_str().map_err(|_| "invalid_content_type")?;
        outcome.content_type = Some(value.to_owned());
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes() != b"identity")
    {
        return Err("encoded_body_not_supported");
    }
    let initial_capacity = match response.content_length() {
        Some(len) if len > MAX_BODY_BYTES as u64 => return Err("body_too_large"),
        Some(len) => (len as usize).min(MAX_INITIAL_BODY_RESERVE),
        None => 0,
    };
    let mut body = Vec::new();
    if initial_capacity > 0 {
        body.try_reserve(initial_capacity)
            .map_err(|_| "body_allocation_failed")?;
    }
    while let Some(chunk) = response.chunk().await.map_err(|_| "body_read_failed")? {
        let next_len = body.len().saturating_add(chunk.len());
        if next_len > MAX_BODY_BYTES {
            return Err("body_too_large");
        }
        body.try_reserve(chunk.len())
            .map_err(|_| "body_allocation_failed")?;
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8(body).map_err(|_| "body_not_utf8")?;
    outcome.body_sha256 = Some(crate::store::sha256_bytes(body.as_bytes()));
    outcome.body = Some(body);
    if !response.status().is_success() {
        return Err("http_status_not_success");
    }
    Ok(())
}

/// Called only after durable dispatch. A separate runtime permits synchronous
/// Store adoption inside an existing Tokio session. Panic means unknown, not a
/// fabricated failure. No local duration timer interrupts the request.
pub fn execute(url: &str) -> Option<Outcome> {
    let url = url.to_owned();
    let worker = std::thread::Builder::new()
        .name("personas-https".into())
        .spawn(move || {
            let mut outcome = Outcome::initial();
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    match runtime.block_on(retrieve(&url, &mut outcome)) {
                        Ok(()) => outcome.succeeded = true,
                        Err(code) => outcome.failure = Some(code.into()),
                    }
                    runtime.shutdown_background();
                }
                Err(_) => outcome.failure = Some("executor_unavailable".into()),
            }
            outcome.finished_at_unix = clock();
            outcome
        });
    match worker {
        Ok(worker) => worker.join().ok(),
        Err(_) => {
            let mut outcome = Outcome::initial();
            outcome.failure = Some("executor_unavailable".into());
            outcome.finished_at_unix = clock();
            Some(outcome)
        }
    }
}
