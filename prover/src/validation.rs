//! Input Validation
//!
//! Format checks behind the `validate` subcommand:
//! - Ethereum address format
//! - Image ID format
//! - URL scheme, length and host (private/reserved IP addresses, however
//!   they are spelled, and a list of internal hostnames are rejected)
//!
//! It also has the size-capped body read that the fetch paths share
//! ([`read_body_capped`]) and the checked fetch of a URL taken from a request
//! or the program registry ([`fetch_checked_url`]). The private-input fetch,
//! the public-input fetches and the program ELF download check their URL
//! here; the IPFS gateway requests, whose URLs come from the configuration,
//! do not.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;
use thiserror::Error;
use url::{Host, Url};

/// Compile-time constant: allowed URL schemes for external requests.
/// Only HTTPS and IPFS are permitted. HTTP is intentionally excluded
/// to prevent cleartext data exfiltration. Data URIs are allowed for
/// inline payloads.
const ALLOWED_SCHEMES: &[&str] = &["https", "ipfs", "data"];

/// Maximum URL length (compile-time constant).
const MAX_URL_LENGTH: usize = 2048;

/// Maximum image ID length (compile-time constant).
const MAX_IMAGE_ID_LENGTH: usize = 128;

/// Maximum input size in bytes (compile-time constant).
const MAX_INPUT_SIZE: usize = 100 * 1024 * 1024; // 100 MB

/// Private/reserved hostnames that must always be blocked (compile-time constant).
const BLOCKED_HOSTNAMES: &[&str] = &["localhost", "localhost.localdomain"];

/// Domain suffixes that indicate private/internal hosts (compile-time constant).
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

/// Validation errors
#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum ValidationError {
    #[error("Invalid image ID format: {0}")]
    InvalidImageId(String),

    #[error("Invalid address format: {0}")]
    InvalidAddress(String),

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("SSRF blocked: {0}")]
    SsrfBlocked(String),

    #[error("Input too large: {size} bytes (max: {max} bytes)")]
    InputTooLarge { size: usize, max: usize },

    #[error("Response body is larger than {max} bytes (stopped reading after {read} bytes)")]
    BodyTooLarge { max: usize, read: usize },

    #[error("Input too small: {size} bytes (min: {min} bytes)")]
    InputTooSmall { size: usize, min: usize },

    #[error("Invalid hex string: {0}")]
    InvalidHex(String),

    #[error("Invalid hash format: expected {expected} bytes, got {actual}")]
    InvalidHashLength { expected: usize, actual: usize },

    #[error("Empty input not allowed")]
    EmptyInput,

    #[error("Invalid character in input: {0}")]
    InvalidCharacter(char),

    #[error("Invalid CID format: {0}")]
    InvalidCid(String),
}

/// Validation configuration
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ValidationConfig {
    /// Maximum input size in bytes
    pub max_input_size: usize,
    /// Maximum URL length
    pub max_url_length: usize,
    /// Maximum image ID length
    pub max_image_id_length: usize,
}

impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            max_input_size: MAX_INPUT_SIZE,
            max_url_length: MAX_URL_LENGTH,
            max_image_id_length: MAX_IMAGE_ID_LENGTH,
        }
    }
}

/// Check whether an IPv4 address falls within private/reserved ranges.
///
/// Blocked ranges:
/// - `0.0.0.0/8` ("this network"; `0.0.0.0` reaches the local host)
/// - `127.0.0.0/8` (loopback)
/// - `10.0.0.0/8` (private, RFC 1918)
/// - `172.16.0.0/12` (private, RFC 1918)
/// - `192.168.0.0/16` (private, RFC 1918)
/// - `169.254.0.0/16` (link-local, RFC 3927 -- includes AWS metadata)
/// - `100.64.0.0/10` (shared address space, RFC 6598 / CGNAT)
/// - `192.0.0.0/24` (IETF protocol assignments)
/// - `192.0.2.0/24` (TEST-NET-1)
/// - `198.51.100.0/24` (TEST-NET-2)
/// - `203.0.113.0/24` (TEST-NET-3)
/// - `198.18.0.0/15` (benchmarking)
/// - `224.0.0.0/4` (multicast)
/// - `240.0.0.0/4` (reserved, includes broadcast 255.255.255.255)
fn is_private_ipv4(ip: &Ipv4Addr) -> bool {
    let octets = ip.octets();

    // 0.0.0.0/8
    if octets[0] == 0 {
        return true;
    }
    if ip.is_loopback() {
        return true;
    }
    // 10.0.0.0/8
    if octets[0] == 10 {
        return true;
    }
    // 172.16.0.0/12
    if octets[0] == 172 && (16..=31).contains(&octets[1]) {
        return true;
    }
    // 192.168.0.0/16
    if octets[0] == 192 && octets[1] == 168 {
        return true;
    }
    // 169.254.0.0/16 (link-local)
    if ip.is_link_local() {
        return true;
    }
    // 100.64.0.0/10 (CGNAT)
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return true;
    }
    // 192.0.0.0/24
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
        return true;
    }
    // 192.0.2.0/24 (TEST-NET-1)
    if octets[0] == 192 && octets[1] == 0 && octets[2] == 2 {
        return true;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if octets[0] == 198 && octets[1] == 51 && octets[2] == 100 {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if octets[0] == 203 && octets[1] == 0 && octets[2] == 113 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking)
    if octets[0] == 198 && (18..=19).contains(&octets[1]) {
        return true;
    }
    // 224.0.0.0/4 (multicast)
    if (224..=239).contains(&octets[0]) {
        return true;
    }
    // 240.0.0.0/4 (reserved, includes broadcast)
    if octets[0] >= 240 {
        return true;
    }

    false
}

/// Check whether an IPv6 address falls within private/reserved ranges.
///
/// Blocked ranges:
/// - `::` (unspecified)
/// - `::1` (loopback)
/// - `fc00::/7` (unique local address, RFC 4193)
/// - `fe80::/10` (link-local)
/// - `ff00::/8` (multicast)
/// - `fec0::/10` (site-local, deprecated)
/// - `100::/64` (discard-only)
/// - `2001:db8::/32` and `3fff::/20` (documentation)
/// - `64:ff9b:1::/48` (local-use NAT64)
/// - `2001::/32` (Teredo)
/// - an IPv4 address embedded in `::ffff:0:0/96` (IPv4-mapped),
///   `::ffff:0:0:0/96` (IPv4-translated), `::/96` (IPv4-compatible),
///   `64:ff9b::/96` (NAT64) or `2002::/16` (6to4), when the IPv4 address is
///   blocked: the connection goes to that IPv4 address
fn is_private_ipv6(ip: &Ipv6Addr) -> bool {
    if ip.is_unspecified() {
        return true;
    }
    if ip.is_loopback() {
        return true;
    }

    let segments = ip.segments();

    // fc00::/7
    if segments[0] & 0xfe00 == 0xfc00 {
        return true;
    }
    // fe80::/10
    if segments[0] & 0xffc0 == 0xfe80 {
        return true;
    }
    // ff00::/8
    if segments[0] & 0xff00 == 0xff00 {
        return true;
    }
    // Documentation: 2001:db8::/32 and 3fff::/20
    if (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || (segments[0] == 0x3fff && segments[1] & 0xf000 == 0)
    {
        return true;
    }
    // Site-local fec0::/10 (deprecated, still routed inside sites)
    if segments[0] & 0xffc0 == 0xfec0 {
        return true;
    }
    // Discard-only 100::/64
    if segments[..4] == [0x0100, 0, 0, 0] {
        return true;
    }
    // Local-use NAT64 64:ff9b:1::/48: its translator is on the local network,
    // and where it puts the IPv4 address depends on its prefix length
    if segments[..3] == [0x64, 0xff9b, 1] {
        return true;
    }
    // Teredo 2001::/32 carries its client's IPv4 address obscured, so it is
    // refused as a whole
    if segments[0] == 0x2001 && segments[1] == 0 {
        return true;
    }
    if let Some(embedded) = embedded_ipv4(ip) {
        return is_private_ipv4(&embedded);
    }

    false
}

/// The IPv4 address that an IPv6 address carries: in the last 32 bits of an
/// IPv4-mapped (`::ffff:0:0/96`), IPv4-translated (`::ffff:0:0:0/96`),
/// IPv4-compatible (`::/96`) or NAT64 (`64:ff9b::/96`) address, and in bits 16
/// to 48 of a 6to4 address (`2002::/16`)
fn embedded_ipv4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = ip.segments();
    let octets = ip.octets();
    if segments[0] == 0x2002 {
        return Some(Ipv4Addr::new(octets[2], octets[3], octets[4], octets[5]));
    }
    match segments[..6] {
        [0, 0, 0, 0, 0, 0xffff]
        | [0, 0, 0, 0, 0xffff, 0]
        | [0, 0, 0, 0, 0, 0]
        | [0x64, 0xff9b, 0, 0, 0, 0] => Some(Ipv4Addr::new(
            octets[12], octets[13], octets[14], octets[15],
        )),
        _ => None,
    }
}

/// Check whether an IP address (v4 or v6) is private/reserved.
pub fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

/// Check whether a hostname is a known private/internal name.
fn is_private_hostname(host: &str) -> bool {
    // "localhost." is the same name as "localhost" to the resolver
    let lower = host.to_lowercase();
    let name = lower.trim_end_matches('.');

    for blocked in BLOCKED_HOSTNAMES {
        if name == *blocked {
            return true;
        }
    }

    for suffix in BLOCKED_HOSTNAME_SUFFIXES {
        if name.ends_with(suffix) {
            return true;
        }
    }

    false
}

/// Refuse a host that is, or names, a private/internal address. The host is
/// the one the `url` crate parsed, the parser reqwest connects with, so an
/// IP address is checked however it was spelled (decimal, octal, hex,
/// shortened, full-width digits).
fn check_host(host: &Host<&str>) -> Result<(), ValidationError> {
    let ip = match host {
        Host::Ipv4(ip) => IpAddr::V4(*ip),
        Host::Ipv6(ip) => IpAddr::V6(*ip),
        Host::Domain(name) => {
            if name.trim_end_matches('.').is_empty() {
                return Err(ValidationError::InvalidUrl("host is empty".to_string()));
            }
            if is_private_hostname(name) {
                return Err(ValidationError::SsrfBlocked(format!(
                    "host '{}' is a private/internal hostname",
                    name
                )));
            }
            return Ok(());
        }
    };

    if is_private_ip(&ip) {
        return Err(ValidationError::SsrfBlocked(format!(
            "host '{}' is a private/reserved IP address",
            ip
        )));
    }

    Ok(())
}

/// Read the body of `response`, refusing it as soon as more than `max` bytes
/// have arrived.
///
/// reqwest decompresses gzip and brotli bodies as they are read, so the bytes
/// are counted after decompression: what is counted is what is held in
/// memory. A Content-Length over `max` refuses an uncompressed body before it
/// is read. A decompressed body has no length (reqwest drops the header), so
/// it is counted while it is read; the chunk that goes over `max` is read
/// before the body is refused.
pub async fn read_body_capped(
    mut response: reqwest::Response,
    max: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(len) = response.content_length() {
        if len > max as u64 {
            return Err(ValidationError::BodyTooLarge { max, read: 0 }.into());
        }
    }

    let mut body = Vec::new();
    // The error of a failed read names the URL, whose path can hold a key
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        let read = body.len() + chunk.len();
        if read > max {
            return Err(ValidationError::BodyTooLarge { max, read }.into());
        }
        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

/// Largest body taken by [`fetch_checked_url`] callers that have no limit of
/// their own: the validator's input size limit
pub fn max_fetch_size() -> usize {
    ValidationConfig::default().max_input_size
}

/// HTTP client for URLs checked with [`Validator::validate_url`]: requests
/// time out after `timeout`, and a redirect is not followed, since it would
/// send the request to a host that was never checked
pub fn checked_url_client(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

/// GET `url` with `client` and read at most `max` bytes of the answer
/// ([`read_body_capped`]). An answer that is not a success, a redirect
/// included, is an error.
pub async fn get_capped(
    client: &reqwest::Client,
    url: &str,
    max: usize,
) -> anyhow::Result<Vec<u8>> {
    // The error of a failed request names the URL, whose path can hold a key
    let response = client
        .get(url)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        anyhow::bail!("HTTP error: {}", response.status());
    }
    read_body_capped(response, max).await
}

/// Fetch an https URL that a request or the program registry gave: the URL
/// is checked with [`Validator::validate_url`] before any request is made,
/// then fetched with [`checked_url_client`] and [`get_capped`]
pub async fn fetch_checked_url(
    url: &str,
    timeout: Duration,
    max: usize,
) -> anyhow::Result<Vec<u8>> {
    Validator::new().validate_url(url)?;
    let client = checked_url_client(timeout)?;
    get_capped(&client, url, max).await
}

/// Input validator
pub struct Validator {
    config: ValidationConfig,
}

impl Validator {
    /// Create a new validator with default config
    pub fn new() -> Self {
        Self {
            config: ValidationConfig::default(),
        }
    }

    /// Validate an Ethereum address (0x-prefixed, 40 hex chars)
    pub fn validate_address(&self, address: &str) -> Result<String, ValidationError> {
        let address = address.trim();

        if address.is_empty() {
            return Err(ValidationError::EmptyInput);
        }

        // Must start with 0x
        if !address.starts_with("0x") && !address.starts_with("0X") {
            return Err(ValidationError::InvalidAddress(
                "must start with 0x".to_string(),
            ));
        }

        // Must be 42 characters total (0x + 40 hex)
        if address.len() != 42 {
            return Err(ValidationError::InvalidAddress(format!(
                "expected 42 characters, got {}",
                address.len()
            )));
        }

        // Validate hex characters
        let hex_part = &address[2..];
        if !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ValidationError::InvalidAddress(
                "contains non-hex characters".to_string(),
            ));
        }

        // Return lowercase normalized address
        Ok(address.to_lowercase())
    }

    /// Validate an image ID (RISC Zero image ID format)
    pub fn validate_image_id(&self, image_id: &str) -> Result<String, ValidationError> {
        let image_id = image_id.trim();

        if image_id.is_empty() {
            return Err(ValidationError::EmptyInput);
        }

        if image_id.len() > self.config.max_image_id_length {
            return Err(ValidationError::InvalidImageId(format!(
                "too long: {} chars (max: {})",
                image_id.len(),
                self.config.max_image_id_length
            )));
        }

        // Image ID should be hex (with or without 0x prefix)
        let hex_part = if image_id.starts_with("0x") || image_id.starts_with("0X") {
            &image_id[2..]
        } else {
            image_id
        };

        if !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ValidationError::InvalidImageId(
                "contains non-hex characters".to_string(),
            ));
        }

        // Should be 64 hex chars (32 bytes)
        if hex_part.len() != 64 {
            return Err(ValidationError::InvalidImageId(format!(
                "expected 64 hex chars, got {}",
                hex_part.len()
            )));
        }

        Ok(image_id.to_lowercase())
    }

    /// Validate a URL with SSRF protection.
    ///
    /// Checks:
    /// 1. URL is non-empty and within length limits
    /// 2. URL does not contain control characters
    /// 3. URL parses (with the `url` crate, as reqwest parses it) and its
    ///    scheme is in the compile-time allow list (https, ipfs, data)
    /// 4. Except for data URLs, which have no network host, the URL has a
    ///    host and it is not a private/reserved IP address (see
    ///    [`is_private_ip`]), localhost, or a known internal hostname
    ///    (*.localhost, *.local, *.internal, etc.)
    ///
    /// Host names are not resolved: a public name whose DNS answer is an
    /// internal address passes, and nothing makes the connection go to a
    /// checked address. Resolving the name and pinning the connection to the
    /// checked address is a decision for the owner. A redirect is not seen
    /// here either: a client that fetches a checked URL has to refuse
    /// redirects or check each hop.
    pub fn validate_url(&self, url: &str) -> Result<String, ValidationError> {
        let url = url.trim();

        if url.is_empty() {
            return Err(ValidationError::EmptyInput);
        }

        if url.len() > self.config.max_url_length {
            return Err(ValidationError::InvalidUrl(format!(
                "too long: {} chars (max: {})",
                url.len(),
                self.config.max_url_length
            )));
        }

        // The parser drops tabs and line breaks; refusing them keeps what is
        // checked the same as what was written
        if url.chars().any(|c| c.is_control()) {
            return Err(ValidationError::InvalidUrl(
                "contains control characters".to_string(),
            ));
        }

        // The parse error does not quote the URL
        let parsed = Url::parse(url)
            .map_err(|e| ValidationError::InvalidUrl(format!("does not parse: {}", e)))?;

        // Check for valid scheme (compile-time constant list); the parser
        // lower-cases it
        let scheme = parsed.scheme();
        if !ALLOWED_SCHEMES.contains(&scheme) {
            return Err(ValidationError::InvalidUrl(format!(
                "scheme '{}' not allowed. Allowed: {:?}",
                scheme, ALLOWED_SCHEMES
            )));
        }

        // Data URIs carry their payload inline and have no host to connect to
        if scheme != "data" {
            let host = parsed
                .host()
                .ok_or_else(|| ValidationError::InvalidUrl("has no host".to_string()))?;
            check_host(&host)?;
        }

        Ok(url.to_string())
    }
}

impl Default for Validator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{serve_http_responses, HttpResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // ===== Checked fetch =====

    #[tokio::test]
    async fn test_get_capped_refuses_body_over_limit() {
        let addr = serve_http_responses(|_| HttpResponse::new(200, vec![0; 1000])).await;
        let client = checked_url_client(Duration::from_secs(5)).unwrap();

        let err = get_capped(&client, &format!("http://{addr}/input"), 100)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ValidationError>(),
                Some(ValidationError::BodyTooLarge { max: 100, .. })
            ),
            "expected BodyTooLarge, got {err}"
        );
    }

    #[tokio::test]
    async fn test_checked_url_client_does_not_follow_redirect() {
        let target_requests = Arc::new(AtomicUsize::new(0));
        let counted = target_requests.clone();
        let addr = serve_http_responses(move |request| {
            if request.path == "/target" {
                counted.fetch_add(1, Ordering::SeqCst);
                HttpResponse::new(200, b"internal".to_vec())
            } else {
                HttpResponse::new(302, Vec::new()).header("Location", "/target")
            }
        })
        .await;
        let client = checked_url_client(Duration::from_secs(5)).unwrap();

        let err = get_capped(&client, &format!("http://{addr}/start"), 1024)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("302"), "{err}");
        assert_eq!(target_requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_checked_url_client_times_out() {
        let addr = serve_http_responses(|_| {
            HttpResponse::new(200, b"late".to_vec()).delayed(Duration::from_secs(3))
        })
        .await;
        let client = checked_url_client(Duration::from_millis(200)).unwrap();

        let start = std::time::Instant::now();
        let result = get_capped(&client, &format!("http://{addr}/input"), 1024).await;
        assert!(result.is_err(), "a late answer was taken");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    // ===== Existing tests (updated for new behavior) =====

    #[test]
    fn test_validate_address() {
        let v = Validator::new();

        // Valid addresses
        assert!(v
            .validate_address("0x1234567890abcdef1234567890abcdef12345678")
            .is_ok());
        assert!(v
            .validate_address("0xABCDEF1234567890ABCDEF1234567890ABCDEF12")
            .is_ok());

        // Invalid addresses
        assert!(v.validate_address("").is_err());
        assert!(v
            .validate_address("1234567890abcdef1234567890abcdef12345678")
            .is_err());
        assert!(v.validate_address("0x123").is_err());
        assert!(v
            .validate_address("0xGGGG567890abcdef1234567890abcdef12345678")
            .is_err());
    }

    #[test]
    fn test_validate_image_id() {
        let v = Validator::new();

        // Valid image ID (64 hex chars)
        let valid = "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef";
        assert!(v.validate_image_id(valid).is_ok());
        assert!(v.validate_image_id(&format!("0x{}", valid)).is_ok());

        // Invalid
        assert!(v.validate_image_id("").is_err());
        assert!(v.validate_image_id("1234").is_err());
        assert!(v
            .validate_image_id("zzzz567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef")
            .is_err());
    }

    #[test]
    fn test_validate_url_allowed() {
        let v = Validator::new();

        // Valid URLs
        assert!(v.validate_url("https://example.com/data").is_ok());
        assert!(v.validate_url("ipfs://QmTest").is_ok());
        assert!(v
            .validate_url("data:application/octet-stream;base64,dGVzdA==")
            .is_ok());
    }

    #[test]
    fn test_validate_url_scheme_blocked() {
        let v = Validator::new();

        // http is not in allowed schemes (only https)
        assert!(v.validate_url("http://example.com").is_err());
        assert!(v.validate_url("ftp://example.com").is_err());
        assert!(v.validate_url("gopher://evil.com/1").is_err());
    }

    #[test]
    fn test_validate_url_empty() {
        let v = Validator::new();
        assert!(v.validate_url("").is_err());
    }

    // ===== SSRF: IPv4 private ranges =====

    #[test]
    fn test_ssrf_blocks_loopback_127_0_0_1() {
        let v = Validator::new();
        let err = v.validate_url("https://127.0.0.1/path").unwrap_err();
        assert!(
            matches!(err, ValidationError::SsrfBlocked(_)),
            "Expected SsrfBlocked, got: {:?}",
            err
        );
    }

    #[test]
    fn test_ssrf_blocks_loopback_127_x() {
        let v = Validator::new();
        assert!(v.validate_url("https://127.255.0.1/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_10_x() {
        let v = Validator::new();
        let err = v.validate_url("https://10.0.0.1/api").unwrap_err();
        assert!(matches!(err, ValidationError::SsrfBlocked(_)));
    }

    #[test]
    fn test_ssrf_blocks_10_255_x() {
        let v = Validator::new();
        assert!(v.validate_url("https://10.255.255.255/api").is_err());
    }

    #[test]
    fn test_ssrf_blocks_172_16_x() {
        let v = Validator::new();
        assert!(v.validate_url("https://172.16.0.1/api").is_err());
    }

    #[test]
    fn test_ssrf_blocks_172_31_x() {
        let v = Validator::new();
        assert!(v.validate_url("https://172.31.255.255/api").is_err());
    }

    #[test]
    fn test_ssrf_allows_172_32_x() {
        let v = Validator::new();
        // 172.32.x.x is public
        assert!(v.validate_url("https://172.32.0.1/api").is_ok());
    }

    #[test]
    fn test_ssrf_blocks_192_168_x() {
        let v = Validator::new();
        assert!(v.validate_url("https://192.168.1.1/admin").is_err());
    }

    #[test]
    fn test_ssrf_blocks_link_local_169_254() {
        let v = Validator::new();
        // AWS metadata endpoint
        let err = v
            .validate_url("https://169.254.169.254/latest/meta-data/")
            .unwrap_err();
        assert!(matches!(err, ValidationError::SsrfBlocked(_)));
    }

    #[test]
    fn test_ssrf_blocks_broadcast() {
        let v = Validator::new();
        assert!(v.validate_url("https://255.255.255.255/x").is_err());
    }

    #[test]
    fn test_ssrf_blocks_unspecified_0_0_0_0() {
        let v = Validator::new();
        assert!(v.validate_url("https://0.0.0.0/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_cgnat_100_64() {
        let v = Validator::new();
        assert!(v.validate_url("https://100.64.0.1/api").is_err());
    }

    #[test]
    fn test_ssrf_blocks_reserved_240() {
        let v = Validator::new();
        assert!(v.validate_url("https://240.0.0.1/api").is_err());
    }

    // ===== SSRF: IPv6 private ranges =====

    #[test]
    fn test_ssrf_blocks_ipv6_loopback() {
        let v = Validator::new();
        let err = v.validate_url("https://[::1]/path").unwrap_err();
        assert!(matches!(err, ValidationError::SsrfBlocked(_)));
    }

    #[test]
    fn test_ssrf_blocks_ipv6_unspecified() {
        let v = Validator::new();
        assert!(v.validate_url("https://[::]/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_ipv6_link_local() {
        let v = Validator::new();
        assert!(v.validate_url("https://[fe80::1]/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_ipv6_unique_local() {
        let v = Validator::new();
        assert!(v.validate_url("https://[fd00::1]/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_ipv4_mapped_ipv6() {
        let v = Validator::new();
        assert!(v.validate_url("https://[::ffff:127.0.0.1]/path").is_err());
    }

    #[test]
    fn test_ssrf_allows_public_ipv6() {
        let v = Validator::new();
        // Google Public DNS IPv6
        assert!(v
            .validate_url("https://[2001:4860:4860::8888]/path")
            .is_ok());
    }

    // ===== SSRF: Private hostnames =====

    #[test]
    fn test_ssrf_blocks_localhost() {
        let v = Validator::new();
        let err = v.validate_url("https://localhost/path").unwrap_err();
        assert!(matches!(err, ValidationError::SsrfBlocked(_)));
    }

    #[test]
    fn test_ssrf_blocks_localhost_with_port() {
        let v = Validator::new();
        assert!(v.validate_url("https://localhost:8080/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_localhost_case_insensitive() {
        let v = Validator::new();
        assert!(v.validate_url("https://LOCALHOST/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_dot_local() {
        let v = Validator::new();
        assert!(v.validate_url("https://myhost.local/api").is_err());
    }

    #[test]
    fn test_ssrf_blocks_dot_internal() {
        let v = Validator::new();
        assert!(v.validate_url("https://metadata.internal/path").is_err());
    }

    #[test]
    fn test_ssrf_blocks_dot_lan() {
        let v = Validator::new();
        assert!(v.validate_url("https://printer.lan/status").is_err());
    }

    // ===== SSRF: Public IPs allowed =====

    #[test]
    fn test_ssrf_allows_public_ipv4() {
        let v = Validator::new();
        assert!(v.validate_url("https://8.8.8.8/dns-query").is_ok());
    }

    #[test]
    fn test_ssrf_allows_public_ipv4_with_port() {
        let v = Validator::new();
        assert!(v.validate_url("https://93.184.216.34:443/page").is_ok());
    }

    #[test]
    fn test_ssrf_allows_public_hostname() {
        let v = Validator::new();
        assert!(v.validate_url("https://api.example.com/v1/data").is_ok());
    }

    // ===== SSRF: Bypass attempt =====

    #[test]
    fn test_ssrf_blocks_userinfo_bypass() {
        let v = Validator::new();
        // Attempt to hide internal IP behind userinfo
        let err = v
            .validate_url("https://evil.com@10.0.0.1/path")
            .unwrap_err();
        assert!(matches!(err, ValidationError::SsrfBlocked(_)));
    }

    #[test]
    fn test_ssrf_blocks_aws_metadata_variant() {
        let v = Validator::new();
        assert!(v
            .validate_url("https://169.254.169.254/latest/meta-data/iam/")
            .is_err());
    }

    #[test]
    fn test_ssrf_blocks_docker_host() {
        let v = Validator::new();
        assert!(v
            .validate_url("https://172.17.0.1:2375/containers/json")
            .is_err());
    }

    // ===== Scheme validation uses compile-time constant =====

    #[test]
    fn test_scheme_is_compile_time_constant() {
        // Verify the allowed schemes list is what we expect
        assert_eq!(ALLOWED_SCHEMES, &["https", "ipfs", "data"]);
    }

    #[test]
    fn test_blocks_file_scheme() {
        let v = Validator::new();
        assert!(v.validate_url("file:///etc/passwd").is_err());
    }

    // ===== Helper function direct tests =====

    #[test]
    fn test_is_private_ip_direct() {
        assert!(is_private_ip(&"127.0.0.1".parse().unwrap()));
        assert!(is_private_ip(&"10.0.0.1".parse().unwrap()));
        assert!(is_private_ip(&"192.168.1.1".parse().unwrap()));
        assert!(is_private_ip(&"169.254.169.254".parse().unwrap()));
        assert!(is_private_ip(&"::1".parse().unwrap()));

        assert!(!is_private_ip(&"8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip(&"2001:4860:4860::8888".parse().unwrap()));
    }

    #[test]
    fn test_is_private_hostname_direct() {
        assert!(is_private_hostname("localhost"));
        assert!(is_private_hostname("LOCALHOST"));
        assert!(is_private_hostname("db.internal"));
        assert!(is_private_hostname("server.local"));

        assert!(!is_private_hostname("example.com"));
        assert!(!is_private_hostname("api.worldcoin.org"));
    }

    // ===== SSRF: other spellings of an internal address =====

    /// Each URL is one that reqwest connects to an internal host with: the
    /// `url` crate reads all of these as 127.0.0.1, 169.254.169.254 or
    /// localhost.
    #[test]
    fn test_ssrf_blocks_every_spelling_the_url_parser_reads_as_internal() {
        let v = Validator::new();
        for url in [
            "https://2130706433/",
            "https://127.1/",
            "https://0x7f.0.0.1/",
            "https://localhost./",
            "https:/127.0.0.1/x",
            "https://169.254.169.254\\@example.com/",
            "https://①②⑦.⓪.⓪.①/",
            "https://0177.0.0.1/",
            "https:\\\\127.0.0.1\\x",
            "https://LocalHost../",
            "https://app.localhost/",
        ] {
            let err = v.validate_url(url).unwrap_err();
            assert!(
                matches!(err, ValidationError::SsrfBlocked(_)),
                "{url}: {err:?}"
            );
        }
    }

    #[test]
    fn test_ssrf_blocks_this_network_multicast_and_documentation_ipv4() {
        let v = Validator::new();
        for url in [
            "https://0.1.2.3/",
            "https://224.0.0.1/",
            "https://239.255.255.250/",
            "https://192.0.2.1/",
            "https://198.51.100.1/",
            "https://203.0.113.1/",
            "https://100.127.255.255/",
        ] {
            let err = v.validate_url(url).unwrap_err();
            assert!(
                matches!(err, ValidationError::SsrfBlocked(_)),
                "{url}: {err:?}"
            );
        }
    }

    #[test]
    fn test_ssrf_blocks_ipv6_multicast_documentation_and_embedded_ipv4() {
        let v = Validator::new();
        for url in [
            "https://[ff02::1]/",
            "https://[2001:db8::1]/",
            "https://[::ffff:169.254.169.254]/",
            "https://[::ffff:7f00:1]/",
            "https://[::127.0.0.1]/",
            "https://[::10.0.0.1]/",
            "https://[64:ff9b::127.0.0.1]/",
            "https://[64:ff9b::a9fe:a9fe]/",
            "https://[fc00::1]/",
            "https://[febf::1]/",
            // Documentation 3fff::/20, site-local, discard-only
            "https://[3fff::1]/",
            "https://[3fff:fff::1]/",
            "https://[fec0::1]/",
            "https://[100::1]/",
            // IPv4-translated, local-use NAT64, 6to4 and Teredo
            "https://[::ffff:0:7f00:1]/",
            "https://[64:ff9b:1::a9fe:a9fe]/",
            "https://[64:ff9b:1::8.8.8.8]/",
            "https://[2002:7f00:1::]/",
            "https://[2002:a9fe:a9fe::1]/",
            "https://[2001::1]/",
        ] {
            let err = v.validate_url(url).unwrap_err();
            assert!(
                matches!(err, ValidationError::SsrfBlocked(_)),
                "{url}: {err:?}"
            );
        }
    }

    #[test]
    fn test_ssrf_allows_public_addresses_embedded_in_ipv6() {
        let v = Validator::new();
        assert!(v.validate_url("https://[::ffff:8.8.8.8]/").is_ok());
        assert!(v.validate_url("https://[64:ff9b::8.8.8.8]/").is_ok());
        assert!(v.validate_url("https://[::ffff:0:808:808]/").is_ok());
        assert!(v.validate_url("https://[2002:808:808::1]/").is_ok());
        // Outside 3fff::/20 and 2001::/32
        assert!(v.validate_url("https://[3fff:1000::1]/").is_ok());
        assert!(v.validate_url("https://[2001:4860::8888]/").is_ok());
        assert!(v.validate_url("https://172.32.0.1/").is_ok());
        assert!(v.validate_url("https://100.128.0.1/").is_ok());
    }

    #[test]
    fn test_url_that_does_not_parse_or_has_no_host_is_refused() {
        let v = Validator::new();
        for url in [
            "https://",
            "https://exa mple.com/",
            "https://[::1/",
            "https://999.0.0.1/",
            "https://./",
            "ipfs:QmTest",
            "not a url",
        ] {
            let err = v.validate_url(url).unwrap_err();
            assert!(
                matches!(err, ValidationError::InvalidUrl(_)),
                "{url}: {err:?}"
            );
        }
    }

    #[test]
    fn test_url_with_tab_or_line_break_is_refused() {
        let v = Validator::new();
        assert!(v.validate_url("https://exam\tple.com/").is_err());
        assert!(v.validate_url("https://127.0.\n0.1/").is_err());
    }

    #[test]
    fn test_scheme_is_checked_case_insensitively() {
        let v = Validator::new();
        assert!(v.validate_url("HTTPS://example.com/").is_ok());
        assert!(v.validate_url("HTTP://example.com/").is_err());
    }

    // ===== Data URIs and IPFS are allowed (no host to SSRF-check) =====

    #[test]
    fn test_data_uri_allowed() {
        let v = Validator::new();
        assert!(v
            .validate_url("data:application/octet-stream;base64,dGVzdA==")
            .is_ok());
    }

    #[test]
    fn test_ipfs_allowed() {
        let v = Validator::new();
        assert!(v.validate_url("ipfs://QmTestHash123").is_ok());
    }

    // ===== Properties =====

    use proptest::prelude::*;

    /// A private or reserved IPv4 address: a random address inside one of
    /// the blocked ranges.
    fn private_ipv4() -> impl Strategy<Value = Ipv4Addr> {
        let ranges: Vec<(u32, u32)> = vec![
            (0x0000_0000, 8),  // 0.0.0.0/8
            (0x7f00_0000, 8),  // 127.0.0.0/8
            (0x0a00_0000, 8),  // 10.0.0.0/8
            (0xac10_0000, 12), // 172.16.0.0/12
            (0xc0a8_0000, 16), // 192.168.0.0/16
            (0xa9fe_0000, 16), // 169.254.0.0/16
            (0x6440_0000, 10), // 100.64.0.0/10
            (0xe000_0000, 4),  // 224.0.0.0/4
            (0xf000_0000, 4),  // 240.0.0.0/4
        ];
        (prop::sample::select(ranges), any::<u32>()).prop_map(|((base, len), r)| {
            let host_mask = u32::MAX >> len;
            Ipv4Addr::from(base | (r & host_mask))
        })
    }

    /// The ways a URL can spell an IPv4 address that the URL parser (and so
    /// the HTTP client) reads as that address.
    fn spell_ipv4(ip: Ipv4Addr, form: u8) -> String {
        let n = u32::from(ip);
        let [a, b, c, d] = ip.octets();
        match form % 9 {
            0 => format!("{a}.{b}.{c}.{d}"),
            1 => format!("{n}"),
            2 => format!("0x{n:x}"),
            3 => format!("0{a:o}.0{b:o}.0{c:o}.0{d:o}"),
            4 => format!("0x{a:x}.0x{b:x}.0x{c:x}.0x{d:x}"),
            5 => format!("{a}.{}", n & 0x00ff_ffff),
            6 => format!("{a}.{b}.{}", n & 0xffff),
            7 => format!("{a}.{b}.{c}.{d}."),
            _ => format!("[::ffff:{a}.{b}.{c}.{d}]"),
        }
    }

    proptest! {
        /// A URL whose host is a private or reserved IPv4 address is refused,
        /// whichever spelling the URL uses for the address, with or without
        /// a port, credentials, path or query.
        #[test]
        fn prop_private_ipv4_is_refused_in_every_spelling(
            ip in private_ipv4(),
            form in any::<u8>(),
            port in prop::option::of(1u16..),
            userinfo in prop::option::of("[a-z]{1,8}(:[a-z0-9]{1,8})?"),
            path in "(/[a-zA-Z0-9._-]{0,12}){0,3}",
            query in prop::option::of("[a-z]{1,6}=[a-z0-9]{0,6}"),
        ) {
            let host = spell_ipv4(ip, form);
            let mut url = String::from("https://");
            if let Some(userinfo) = &userinfo {
                url.push_str(userinfo);
                url.push('@');
            }
            url.push_str(&host);
            if let Some(port) = port {
                url.push_str(&format!(":{port}"));
            }
            url.push_str(&path);
            if let Some(query) = &query {
                url.push('?');
                url.push_str(query);
            }
            let result = Validator::new().validate_url(&url);
            prop_assert!(
                matches!(result, Err(ValidationError::SsrfBlocked(_))),
                "{} ({}) was not refused: {:?}", url, ip, result
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// The client for checked URLs never follows a redirect, whatever the
        /// 3xx status and wherever the Location points: the target is never
        /// requested and the fetch is an error.
        #[test]
        fn prop_checked_url_client_never_follows_a_redirect(
            status in prop::sample::select(vec![301u16, 302, 303, 307, 308]),
            target in "/[a-z]{1,10}",
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (target_requests, result) = runtime.block_on(async {
                let target_requests = Arc::new(AtomicUsize::new(0));
                let counted = target_requests.clone();
                let target_path = format!("/target{target}");
                let location_path = target_path.clone();
                let addr = serve_http_responses(move |request| {
                    if request.path == target_path {
                        counted.fetch_add(1, Ordering::SeqCst);
                        HttpResponse::new(200, b"internal".to_vec())
                    } else {
                        HttpResponse::new(status, Vec::new())
                            .header("Location", &location_path)
                    }
                })
                .await;
                let client = checked_url_client(Duration::from_secs(5)).unwrap();
                let result = get_capped(&client, &format!("http://{addr}/start"), 1024).await;
                (target_requests.load(Ordering::SeqCst), result)
            });
            prop_assert_eq!(target_requests, 0);
            prop_assert!(result.is_err());
        }
    }
}
