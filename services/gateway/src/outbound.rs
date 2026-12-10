//! Which URLs a webhook may be sent to, and the HTTP client that sends it.
//!
//! The address policy is the one in `services/operator/src/ssrf.rs`: only
//! `http` and `https`, and no loopback, private, link-local, unspecified,
//! shared (CGNAT), reserved, multicast or cloud-metadata address, also not
//! inside an IPv4-mapped or other IPv4-embedding IPv6 address. A URL is
//! checked when it is registered and again before every delivery attempt; a
//! host name is checked again when it is resolved for the connection, so a
//! name that later resolves to an internal address is refused (DNS
//! rebinding). Redirects are not followed and proxies from the environment
//! are not used, since either would connect to an address that was not
//! checked. The response body is never read.
//!
//! A deployment that posts to local or private receivers (development, a
//! private network) can allow private addresses with an explicit setting;
//! the scheme check, the redirect policy and the timeouts still apply.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

const MAX_URL_LENGTH: usize = 2048;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const BLOCKED_HOSTNAMES: &[&str] = &["localhost", "localhost.localdomain"];
const BLOCKED_HOSTNAME_SUFFIXES: &[&str] = &[
    ".local",
    ".internal",
    ".lan",
    ".localhost",
    ".intranet",
    ".corp",
    ".home",
    ".private",
];

fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0 // 0.0.0.0/8, "this network"
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254.0.0/16, cloud metadata
        || (o[0] == 100 && (64..=127).contains(&o[1])) // shared address space
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || ip.is_documentation()
        || (o[0] == 198 && (18..=19).contains(&o[1])) // benchmarking
        || ip.is_multicast()
        || o[0] >= 240 // reserved and broadcast
}

/// Whether a webhook must not connect to `ip`.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    let v6 = match ip {
        IpAddr::V4(v4) => return is_blocked_ipv4(v4),
        IpAddr::V6(v6) => v6,
    };
    let s = v6.segments();
    let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    // IPv4-compatible (::a.b.c.d) and NAT64 (64:ff9b::a.b.c.d).
    if s[..6] == [0; 6] || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return v6.is_unspecified() || v6.is_loopback() || is_blocked_ipv4(embedded(s[6], s[7]));
    }
    // 6to4 (2002:a.b.c.d::/48).
    if s[0] == 0x2002 && is_blocked_ipv4(embedded(s[1], s[2])) {
        return true;
    }
    v6.is_multicast()
        || (s[0] & 0xffc0) == 0xfe80 // link-local
        || (s[0] & 0xffc0) == 0xfec0 // site-local
        || (s[0] & 0xfe00) == 0xfc00 // unique local
}

fn is_blocked_hostname(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    BLOCKED_HOSTNAMES.contains(&host.as_str())
        || BLOCKED_HOSTNAME_SUFFIXES.iter().any(|s| host.ends_with(s))
}

/// Check a webhook URL. With `allow_private` false, a host that is a blocked
/// address or a local or internal name is refused.
pub fn check_url(url: &str, allow_private: bool) -> Result<reqwest::Url, String> {
    if url.len() > MAX_URL_LENGTH {
        return Err(format!("url is longer than {MAX_URL_LENGTH} characters"));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("url is not valid: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("url must use http or https".to_string());
    }
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "url has no host".to_string())?;
    if allow_private {
        return Ok(parsed);
    }
    let blocked = match host.trim_start_matches('[').trim_end_matches(']').parse() {
        Ok(ip) => is_blocked_ip(ip),
        Err(_) => is_blocked_hostname(host),
    };
    if blocked {
        return Err("url host is a local, private or reserved address".to_string());
    }
    Ok(parsed)
}

/// Resolves a host name and keeps only the addresses a webhook may reach.
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| !is_blocked_ip(a.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(format!("{host} has no address a webhook may reach").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The HTTP client for webhook deliveries.
pub fn client(allow_private: bool) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if !allow_private {
        builder = builder.dns_resolver(Arc::new(PublicOnlyResolver));
    }
    builder
        .build()
        .expect("failed to build webhook HTTP client")
}

/// Whether a setting enables something: `1`, `true` or `yes`.
pub fn flag_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_url_refuses_internal_targets() {
        for url in [
            "http://127.0.0.1/hook",
            "http://2130706433/hook",
            "http://0.0.0.0:80/",
            "http://10.1.2.3/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[::]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[2002:7f00:1::]/",
            "http://localhost:8080/",
            "http://LOCALHOST./",
            "http://metadata.google.internal/",
            "https://user:pw@10.0.0.1/",
        ] {
            assert!(check_url(url, false).is_err(), "{url}");
        }
    }

    #[test]
    fn test_check_url_refuses_other_schemes_and_bad_urls() {
        for url in ["ftp://example.com/", "file:///etc/passwd", "not-a-url", ""] {
            assert!(check_url(url, false).is_err(), "{url}");
            assert!(check_url(url, true).is_err(), "{url}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LENGTH));
        assert!(check_url(&long, true).is_err());
    }

    #[test]
    fn test_check_url_accepts_public_targets() {
        for url in [
            "https://example.com/hook",
            "http://8.8.8.8/x",
            "https://[2001:4860:4860::8888]/x",
            "https://172.32.0.1/",
        ] {
            assert!(check_url(url, false).is_ok(), "{url}");
        }
    }

    #[test]
    fn test_allow_private_accepts_local_targets() {
        assert!(check_url("http://127.0.0.1:9/hook", true).is_ok());
        assert!(check_url("http://localhost:9/hook", true).is_ok());
    }

    /// Whether anything connected to `listener` so far.
    fn was_contacted(listener: &std::net::TcpListener) -> bool {
        listener.set_nonblocking(true).unwrap();
        listener.accept().is_ok()
    }

    #[tokio::test]
    async fn test_client_refuses_a_name_that_resolves_to_loopback() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Sent without check_url, so only the resolver stands in the way.
        let result = client(false)
            .post(format!("http://localhost:{port}/hook"))
            .send()
            .await;
        assert!(result.is_err());
        assert!(!was_contacted(&listener));
    }

    #[tokio::test]
    async fn test_client_does_not_follow_redirects() {
        let target = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_port = target.local_addr().unwrap().port();
        let redirector = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirector_port = redirector.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = redirector.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let reply = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:{target_port}/\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        });

        let resp = client(true)
            .post(format!("http://127.0.0.1:{redirector_port}/hook"))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 307);
        assert!(!was_contacted(&target));
    }

    #[test]
    fn test_flag_enabled() {
        for v in ["1", "true", "TRUE", " yes "] {
            assert!(flag_enabled(Some(v)), "{v}");
        }
        for v in [None, Some(""), Some("0"), Some("false"), Some("no")] {
            assert!(!flag_enabled(v), "{v:?}");
        }
    }
}
