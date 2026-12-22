//! HTTP(S) URL validation, SSRF IP checks, and DNS resolution validation.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use url::{Host, Url};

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

/// Candidate CA certificate bundle paths from environment variables and standard
/// OS locations so HTTPS clients work behind corporate/sandbox TLS-intercepting proxies.
pub fn env_ca_bundle_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for var in [
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "CURL_CA_BUNDLE",
        "NODE_EXTRA_CA_CERTS",
    ] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let path = std::path::PathBuf::from(trimmed);
                if path.is_file() && !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
    }
    #[cfg(unix)]
    {
        for fallback in [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
            "/etc/ssl/ca-bundle.pem",
        ] {
            let path = std::path::PathBuf::from(fallback);
            if path.is_file() && !paths.contains(&path) {
                paths.push(path);
                break;
            }
        }
    }
    paths
}

fn load_env_root_certificates() -> Vec<reqwest::Certificate> {
    let mut certs = Vec::new();
    for path in env_ca_bundle_paths() {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if let Ok(bundle) = reqwest::Certificate::from_pem_bundle(&bytes) {
            certs.extend(bundle);
        } else if let Ok(single) = reqwest::Certificate::from_pem(&bytes) {
            certs.push(single);
        }
    }
    certs
}

/// Cached extra root certificates loaded once from environment/system CA bundles.
pub fn env_extra_root_certificates() -> &'static [reqwest::Certificate] {
    static CERTS: std::sync::OnceLock<Vec<reqwest::Certificate>> = std::sync::OnceLock::new();
    CERTS.get_or_init(load_env_root_certificates).as_slice()
}

/// Attach environment and system root CA certificates to a `reqwest::ClientBuilder`.
pub fn client_builder_with_env_tls(mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    for cert in env_extra_root_certificates() {
        builder = builder.add_root_certificate(cert.clone());
    }
    builder
}

/// Returns true when an outbound HTTPS proxy is explicitly configured in the environment.
pub fn has_env_https_proxy() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|var| std::env::var(var).ok().is_some_and(|v| !v.trim().is_empty()))
}

/// Configure a remote HTTPS `reqwest::ClientBuilder` to trust environment/system CAs
/// and respect `HTTPS_PROXY`/`ALL_PROXY` when explicitly configured (falling back to
/// `.no_proxy()` when no proxy env var is set).
pub fn client_builder_for_remote_https(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    let builder = client_builder_with_env_tls(builder);
    if has_env_https_proxy() {
        builder
    } else {
        builder.no_proxy()
    }
}

#[cfg(test)]
mod env_tls_tests {
    use super::*;

    #[test]
    fn client_builder_with_env_tls_builds_cleanly() {
        let client = client_builder_with_env_tls(reqwest::Client::builder())
            .https_only(true)
            .build();
        assert!(client.is_ok());
    }
}
