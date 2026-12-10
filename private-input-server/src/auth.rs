//! Authentication & Authorization
//!
//! Verifies prover identity via EIP-191 signatures and checks on-chain
//! that the prover has claimed the job before releasing data.

use alloy::primitives::Address;
use alloy::signers::Signature;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

/// Authentication request from the prover (sent as JSON body)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthRequest {
    /// The on-chain request ID
    pub request_id: u64,
    /// The prover's Ethereum address (checksummed)
    pub prover_address: String,
    /// Unix timestamp of the request
    pub timestamp: u64,
    /// EIP-191 signature hex string (0x-prefixed)
    pub signature: String,
}

/// Maximum age of a signed request (5 minutes)
const MAX_TIMESTAMP_AGE_SECS: u64 = 300;

/// Verify the AuthRequest signature and timestamp
///
/// 1. Check timestamp freshness (max 5 min old)
/// 2. Reconstruct expected message string
/// 3. Recover signer from EIP-191 signature
/// 4. Verify recovered address == claimed prover_address
pub fn verify_auth_request(auth: &AuthRequest) -> Result<Address, AuthError> {
    // Step 1: Check timestamp freshness
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    if now.saturating_sub(auth.timestamp) > MAX_TIMESTAMP_AGE_SECS {
        return Err(AuthError::TimestampExpired);
    }

    // Also reject timestamps too far in the future (clock skew protection)
    if auth.timestamp > now + 60 {
        return Err(AuthError::TimestampFuture);
    }

    // Step 2: Parse the claimed prover address
    let claimed_address: Address = auth
        .prover_address
        .parse()
        .map_err(|_| AuthError::InvalidAddress)?;

    // Step 3: Reconstruct the expected message
    let message = format!(
        "world-zk-compute:fetch-input:{}:{}:{}",
        auth.request_id, auth.prover_address, auth.timestamp,
    );

    debug!("Verifying auth message: {}", message);

    // Step 4: Recover signer from EIP-191 signature
    let sig_bytes = hex::decode(auth.signature.trim_start_matches("0x"))
        .map_err(|_| AuthError::InvalidSignature("bad hex".into()))?;

    if sig_bytes.len() != 65 {
        return Err(AuthError::InvalidSignature(format!(
            "expected 65 bytes, got {}",
            sig_bytes.len()
        )));
    }

    let signature = Signature::try_from(sig_bytes.as_slice())
        .map_err(|e| AuthError::InvalidSignature(format!("parse failed: {}", e)))?;

    let recovered = signature
        .recover_address_from_msg(message.as_bytes())
        .map_err(|e| AuthError::InvalidSignature(format!("recovery failed: {}", e)))?;

    // Step 5: Verify recovered address matches claimed address
    if recovered != claimed_address {
        warn!(
            "Address mismatch: recovered={}, claimed={}",
            recovered, claimed_address
        );
        return Err(AuthError::AddressMismatch {
            recovered: recovered.to_string(),
            claimed: claimed_address.to_string(),
        });
    }

    Ok(claimed_address)
}

/// Scheme, host and port of a URL, for the log: the path or query of an RPC
/// URL often holds the provider's API key. What is not a complete URL, or has a
/// '@' behind the host, is not shown at all.
pub fn url_origin(url: &str) -> String {
    origin(url).unwrap_or_else(|| "<URL not shown>".to_string())
}

fn origin(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, after_scheme) = url.split_once("://")?;
    // The parser is lenient: it takes "http:host" for a URL, skips slashes in
    // front of the host, and drops tabs and line breaks. What it then takes
    // for the host can be a part of the credentials or the path.
    let is_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    if !scheme.chars().all(is_scheme)
        || after_scheme.starts_with(['/', '\\'])
        || url.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    // A '@' behind the host can mean that a '/', '?' or '#' in the credentials
    // was not encoded, and that what the parser takes for the host is a part
    // of them. (Looked for in the text as written: the parser takes '..' out
    // of a path.)
    let host_end = after_scheme.find(['/', '\\', '?', '#']);
    if host_end.is_some_and(|end| after_scheme[end..].contains('@')) {
        return None;
    }
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
        None => format!("{}://{}", parsed.scheme(), host),
    })
}

/// Verify on-chain that the prover has claimed this job
///
/// Makes an RPC call to `ExecutionEngine.getRequest(requestId)` and checks:
/// - Status is Claimed (1)
/// - claimedBy matches the prover address
pub async fn verify_on_chain_claim(
    rpc_url: &str,
    engine_address: &Address,
    request_id: u64,
    prover: &Address,
) -> Result<(), AuthError> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| AuthError::RpcError(format!("HTTP client error: {}", e)))?;

    // Encode getRequest(uint256) call
    // Function selector: keccak256("getRequest(uint256)")[:4]
    let selector = &alloy::primitives::keccak256(b"getRequest(uint256)")[..4];
    let mut call_data = selector.to_vec();
    let mut id_bytes = [0u8; 32];
    id_bytes[24..].copy_from_slice(&request_id.to_be_bytes());
    call_data.extend_from_slice(&id_bytes);

    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_call",
        "params": [{
            "to": format!("{}", engine_address),
            "data": format!("0x{}", hex::encode(&call_data))
        }, "latest"],
        "id": 1
    });

    let response = client
        .post(rpc_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| AuthError::RpcError(format!("RPC request failed: {}", e.without_url())))?;

    let result: serde_json::Value = response.json().await.map_err(|e| {
        AuthError::RpcError(format!("RPC response parse error: {}", e.without_url()))
    })?;

    if let Some(error) = result.get("error") {
        return Err(AuthError::RpcError(format!("RPC error: {}", error)));
    }

    let data_hex = result
        .get("result")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AuthError::RpcError("Invalid RPC response".into()))?;

    let bytes = hex::decode(data_hex.trim_start_matches("0x"))
        .map_err(|e| AuthError::RpcError(format!("Bad hex response: {}", e)))?;

    let (status, claimer) = decode_claim(&bytes)?;

    // Status 1 = Claimed
    if status != 1 {
        return Err(AuthError::NotClaimed { status });
    }

    if claimer != *prover {
        return Err(AuthError::WrongClaimer {
            expected: prover.to_string(),
            actual: claimer.to_string(),
        });
    }

    debug!(
        "On-chain claim verified: request={}, prover={}",
        request_id, prover
    );
    Ok(())
}

/// Extract `(status, claimedBy)` from the ABI-encoded return of
/// `ExecutionEngine.getRequest(uint256)`.
///
/// `ExecutionRequest` has only static fields, so the struct is returned
/// inline (13 words, no leading offset word):
/// 0: id, 1: imageId, 2: inputDigest, 3: requester, 4: createdAt, 5: expiresAt,
/// 6: callbackContract, 7: status, 8: claimedBy, 9: claimedAt, 10: claimDeadline,
/// 11: tip, 12: maxTip
fn decode_claim(bytes: &[u8]) -> Result<(u8, Address), AuthError> {
    if bytes.len() < 13 * 32 {
        return Err(AuthError::RpcError(format!(
            "Response too short: {} bytes",
            bytes.len()
        )));
    }

    // Status is field 7 - uint8, ABI-encoded as a full word
    let status_offset = 7 * 32;
    let status = bytes[status_offset + 31]; // Last byte of the 32-byte word

    // ClaimedBy is field 8 - address (last 20 bytes of the word)
    let claimer_offset = 8 * 32;
    let claimer = Address::from_slice(&bytes[claimer_offset + 12..claimer_offset + 32]);

    Ok((status, claimer))
}

/// Authentication errors
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("Timestamp expired (max {} seconds)", MAX_TIMESTAMP_AGE_SECS)]
    TimestampExpired,

    #[error("Timestamp is too far in the future")]
    TimestampFuture,

    #[error("Invalid prover address format")]
    InvalidAddress,

    #[error("Invalid signature: {0}")]
    InvalidSignature(String),

    #[error("Address mismatch: recovered={recovered}, claimed={claimed}")]
    AddressMismatch { recovered: String, claimed: String },

    #[error("Job is not in Claimed status (status={status})")]
    NotClaimed { status: u8 },

    #[error("Wrong claimer: expected={expected}, actual={actual}")]
    WrongClaimer { expected: String, actual: String },

    #[error("RPC error: {0}")]
    RpcError(String),
}

impl AuthError {
    /// HTTP status code for this error
    pub fn status_code(&self) -> axum::http::StatusCode {
        use axum::http::StatusCode;
        match self {
            AuthError::TimestampExpired | AuthError::TimestampFuture => StatusCode::UNAUTHORIZED,
            AuthError::InvalidAddress => StatusCode::BAD_REQUEST,
            AuthError::InvalidSignature(_) => StatusCode::UNAUTHORIZED,
            AuthError::AddressMismatch { .. } => StatusCode::UNAUTHORIZED,
            AuthError::NotClaimed { .. } => StatusCode::FORBIDDEN,
            AuthError::WrongClaimer { .. } => StatusCode::FORBIDDEN,
            AuthError::RpcError(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::signers::local::PrivateKeySigner;
    use alloy::signers::Signer;

    #[tokio::test]
    async fn test_verify_valid_auth_request() {
        let signer = PrivateKeySigner::random();
        let address = signer.address();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let message = format!(
            "world-zk-compute:fetch-input:{}:{}:{}",
            42,
            address.to_checksum(None),
            now,
        );
        let sig = signer.sign_message(message.as_bytes()).await.unwrap();

        let auth = AuthRequest {
            request_id: 42,
            prover_address: address.to_checksum(None),
            timestamp: now,
            signature: format!("0x{}", hex::encode(sig.as_bytes())),
        };

        let result = verify_auth_request(&auth);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), address);
    }

    #[test]
    fn test_verify_expired_timestamp() {
        let auth = AuthRequest {
            request_id: 42,
            prover_address: "0x0000000000000000000000000000000000000001".to_string(),
            timestamp: 1000, // Very old
            signature: "0x".to_string() + &"00".repeat(65),
        };

        let result = verify_auth_request(&auth);
        assert!(matches!(result, Err(AuthError::TimestampExpired)));
    }

    #[tokio::test]
    async fn test_verify_wrong_signer() {
        let signer1 = PrivateKeySigner::random();
        let signer2 = PrivateKeySigner::random();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Sign with signer1 but claim to be signer2
        let message = format!(
            "world-zk-compute:fetch-input:{}:{}:{}",
            42,
            signer2.address().to_checksum(None),
            now,
        );
        let sig = signer1.sign_message(message.as_bytes()).await.unwrap();

        let auth = AuthRequest {
            request_id: 42,
            prover_address: signer2.address().to_checksum(None),
            timestamp: now,
            signature: format!("0x{}", hex::encode(sig.as_bytes())),
        };

        let result = verify_auth_request(&auth);
        assert!(matches!(result, Err(AuthError::AddressMismatch { .. })));
    }

    /// Return data of `getRequest(1)` captured from a real ExecutionEngine on
    /// anvil after `claimExecution(1)` by 0xf39F...2266: 13 words, no offset word.
    const CLAIMED_REQUEST_HEX: &str = concat!(
        "0000000000000000000000000000000000000000000000000000000000000001",
        "1111111111111111111111111111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222222222222222222222222222",
        "000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266",
        "000000000000000000000000000000000000000000000000000000006b02d9f3",
        "000000000000000000000000000000000000000000000000000000006b02e803",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000001",
        "000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266",
        "000000000000000000000000000000000000000000000000000000006b02d9f4",
        "000000000000000000000000000000000000000000000000000000006b02dc4c",
        "00000000000000000000000000000000000000000000000000038d7ea4c68000",
        "00000000000000000000000000000000000000000000000000038d7ea4c68000",
    );

    #[test]
    fn test_decode_claim_from_real_get_request_return() {
        let bytes = hex::decode(CLAIMED_REQUEST_HEX).unwrap();
        assert_eq!(bytes.len(), 13 * 32);

        let (status, claimer) = decode_claim(&bytes).unwrap();
        assert_eq!(status, 1, "status must be Claimed");
        let expected: Address = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
            .parse()
            .unwrap();
        assert_eq!(claimer, expected);
    }

    #[test]
    fn test_decode_claim_rejects_short_response() {
        let err = decode_claim(&[0u8; 12 * 32]).unwrap_err();
        assert!(matches!(err, AuthError::RpcError(_)));
    }

    /// A local address nothing listens on: a port the OS gave out, closed
    /// again before it is returned.
    async fn closed_local_port() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        addr.to_string()
    }

    /// The error is answered to the HTTP client, so it must not name the RPC
    /// URL: its path often holds the provider's API key.
    #[tokio::test]
    async fn test_rpc_failure_does_not_reveal_the_rpc_url() {
        // An endpoint whose answer is not JSON, and one that refuses the
        // connection. (reqwest names the URL only in the error of the second
        // today; the first guards against a change there.)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let not_json = format!("http://{}/v2/SECRETKEY", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(|| async { "not JSON" });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let refused = format!("http://{}/v2/SECRETKEY", closed_local_port().await);

        for (rpc_url, failure) in [
            (not_json.as_str(), "RPC response parse error"),
            (refused.as_str(), "RPC request failed"),
        ] {
            let err = verify_on_chain_claim(rpc_url, &Address::ZERO, 1, &Address::ZERO)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(failure), "{err}");
            assert!(!err.contains("SECRETKEY"), "{err}");
        }
    }

    #[test]
    fn test_url_origin_drops_path_query_and_credentials() {
        for (url, origin) in [
            (
                "https://user:pw@rpc.example.com/v2/SECRETKEY?x=1",
                "https://rpc.example.com",
            ),
            ("http://localhost:8545", "http://localhost:8545"),
            ("SECRETKEY, not a URL", "<URL not shown>"),
            ("http:///SECRETKEY", "<URL not shown>"),
            ("https://user:1/SECRET@host/", "<URL not shown>"),
            ("https://SECRET:1/x@host/..", "<URL not shown>"),
            ("http:SECRET:1/x@h/?u=http://z", "<URL not shown>"),
            ("https://\t/SECRET/x", "<URL not shown>"),
        ] {
            assert_eq!(url_origin(url), origin);
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// `ExecutionEngine.getRequest` returns its request as a static
            /// tuple of 13 words, with no offset word in front. For any
            /// request, the status and claimer read back are the ones in
            /// words 7 and 8, whatever the other words hold and whatever
            /// bytes (any number, not only whole words) follow the 13 words.
            /// Every length shorter than 13 words is refused as too short.
            #[test]
            fn prop_decode_claim_reads_status_and_claimer_of_any_request(
                other_words in prop::collection::vec(any::<[u8; 32]>(), 11),
                status in any::<u8>(),
                claimer in any::<[u8; 20]>(),
                trailing in prop::collection::vec(any::<u8>(), 0..100),
            ) {
                let mut bytes = Vec::with_capacity(13 * 32);
                let mut others = other_words.iter();
                for word in 0..13 {
                    match word {
                        7 => {
                            let mut w = [0u8; 32];
                            w[31] = status;
                            bytes.extend_from_slice(&w);
                        }
                        8 => {
                            let mut w = [0u8; 32];
                            w[12..].copy_from_slice(&claimer);
                            bytes.extend_from_slice(&w);
                        }
                        _ => bytes.extend_from_slice(others.next().unwrap()),
                    }
                }

                let (got_status, got_claimer) = decode_claim(&bytes)
                    .map_err(|e| TestCaseError::fail(format!("{e}")))?;
                prop_assert_eq!(got_status, status);
                prop_assert_eq!(got_claimer, Address::from(claimer));

                // Every prefix shorter than the 13 words is refused
                for len in 0..13 * 32 {
                    match decode_claim(&bytes[..len]) {
                        Err(AuthError::RpcError(msg)) => prop_assert_eq!(
                            msg,
                            format!("Response too short: {len} bytes")
                        ),
                        other => prop_assert!(false, "{} bytes gave {:?}", len, other),
                    }
                }

                // Bytes after the 13 words do not move words 7 and 8
                let mut longer = bytes.clone();
                longer.extend_from_slice(&trailing);
                let (long_status, long_claimer) = decode_claim(&longer)
                    .map_err(|e| TestCaseError::fail(format!("{e}")))?;
                prop_assert_eq!(long_status, status);
                prop_assert_eq!(long_claimer, Address::from(claimer));
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// The error of a failed RPC call is answered to the HTTP client,
            /// so it never holds the RPC URL's path or query, where providers
            /// put the API key: not for a refused connection, and not for an
            /// answer that is not JSON.
            #[test]
            fn prop_rpc_failure_never_reveals_the_rpc_url(
                secret in "K[A-Z0-9]{12}",
                in_query in any::<bool>(),
                refused in any::<bool>(),
            ) {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let err = runtime.block_on(async {
                    let authority = if refused {
                        closed_local_port().await
                    } else {
                        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let addr = listener.local_addr().unwrap();
                        let app = axum::Router::new().fallback(|| async { "not JSON" });
                        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
                        addr.to_string()
                    };
                    let rpc_url = if in_query {
                        format!("http://{authority}/rpc?apikey={secret}")
                    } else {
                        format!("http://{authority}/v2/{secret}")
                    };
                    verify_on_chain_claim(&rpc_url, &Address::ZERO, 1, &Address::ZERO)
                        .await
                        .unwrap_err()
                        .to_string()
                });
                prop_assert!(!err.contains(&secret), "{}", err);
            }
        }
    }
}
