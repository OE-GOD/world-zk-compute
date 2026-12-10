//! Webhook notifications -- notify external URLs when proof events occur.
//!
//! Banks and other consumers register callback URLs to receive POST
//! notifications for events such as `proof.created`, `proof.verified`, and
//! `proof.failed`. Each delivery attempt includes an HMAC-SHA256 signature in
//! the `X-Webhook-Signature` header when a `secret` is configured, allowing
//! receivers to verify authenticity.
//!
//! Delivery uses fire-and-forget spawned tasks with exponential backoff retry
//! (up to 3 attempts). Which URLs are accepted, and how they are sent to, is
//! set in [`crate::outbound`].
//!
//! # Endpoints
//!
//! | Method   | Path                | Description              |
//! |----------|---------------------|--------------------------|
//! | `POST`   | `/v1/webhooks`      | Register a webhook       |
//! | `GET`    | `/v1/webhooks`      | List registered webhooks |
//! | `DELETE` | `/v1/webhooks/{id}` | Remove a webhook         |

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::RwLock;

type HmacSha256 = Hmac<Sha256>;

/// Maximum number of delivery attempts per webhook event.
const MAX_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A registered webhook configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookRegistration {
    pub id: String,
    pub url: String,
    pub events: Vec<String>,
    /// HMAC-SHA256 signing secret. When present, each delivery includes an
    /// `X-Webhook-Signature` header with `sha256=<hex>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub active: bool,
}

/// Payload delivered to the webhook URL.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookPayload {
    pub event: String,
    pub timestamp: String,
    pub data: serde_json::Value,
}

/// Request body for `POST /v1/webhooks`.
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub url: String,
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
}

/// Response body for `POST /v1/webhooks`.
#[derive(Debug, Serialize, Deserialize)]
pub struct RegisterResponse {
    pub webhook: WebhookRegistration,
}

/// Response body for `GET /v1/webhooks`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ListResponse {
    pub webhooks: Vec<WebhookRegistration>,
}

/// Response body for `DELETE /v1/webhooks/{id}`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteResponse {
    pub deleted: bool,
}

/// Error response body.
#[derive(Debug, Serialize, Deserialize)]
pub struct WebhookError {
    pub error: String,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// In-memory webhook registry.
///
/// Stores all registered webhooks and provides methods for CRUD operations
/// and event delivery. Uses `tokio::sync::RwLock` for async-safe access.
pub struct WebhookStore {
    hooks: RwLock<HashMap<String, WebhookRegistration>>,
    client: reqwest::Client,
    allow_private: bool,
}

impl WebhookStore {
    /// A store that refuses local, private and reserved targets.
    pub fn new() -> Self {
        Self::with_policy(false)
    }

    /// A store that allows local and private targets when `allow_private`.
    pub fn with_policy(allow_private: bool) -> Self {
        Self {
            hooks: RwLock::new(HashMap::new()),
            client: crate::outbound::client(allow_private),
            allow_private,
        }
    }

    /// Check a URL against this store's target policy.
    pub fn check_url(&self, url: &str) -> Result<(), String> {
        crate::outbound::check_url(url, self.allow_private).map(|_| ())
    }

    /// Register a new webhook. Returns the full registration record.
    pub async fn register(
        &self,
        url: &str,
        events: Vec<String>,
        secret: Option<String>,
    ) -> WebhookRegistration {
        let reg = WebhookRegistration {
            id: format!("wh_{}", uuid::Uuid::new_v4()),
            url: url.to_string(),
            events,
            secret,
            active: true,
        };

        let mut hooks = self.hooks.write().await;
        hooks.insert(reg.id.clone(), reg.clone());
        reg
    }

    /// List all registered webhooks.
    ///
    /// Secrets are redacted in the returned list for safety.
    pub async fn list(&self) -> Vec<WebhookRegistration> {
        let hooks = self.hooks.read().await;
        let mut out: Vec<WebhookRegistration> = hooks
            .values()
            .map(|h| {
                let mut redacted = h.clone();
                if redacted.secret.is_some() {
                    redacted.secret = Some("***".to_string());
                }
                redacted
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Delete a webhook by ID. Returns `true` if it existed.
    pub async fn delete(&self, id: &str) -> bool {
        let mut hooks = self.hooks.write().await;
        hooks.remove(id).is_some()
    }

    /// Fire a webhook event. Finds all matching active hooks and spawns
    /// delivery tasks with retry logic.
    pub async fn fire(&self, event: &str, data: serde_json::Value) {
        let hooks = self.hooks.read().await;
        let matching: Vec<WebhookRegistration> = hooks
            .values()
            .filter(|h| h.active && h.events.contains(&event.to_string()))
            .cloned()
            .collect();
        drop(hooks);

        for hook in matching {
            let client = self.client.clone();
            let allow_private = self.allow_private;
            let payload = WebhookPayload {
                event: event.to_string(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                data: data.clone(),
            };

            tokio::spawn(async move {
                deliver_with_retry(&client, &hook, &payload, allow_private).await;
            });
        }
    }
}

impl Default for WebhookStore {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Delivery with retry
// ---------------------------------------------------------------------------

/// Attempt to deliver a webhook payload with up to `MAX_ATTEMPTS` retries
/// using exponential backoff (1s, 2s, 4s, ...).
async fn deliver_with_retry(
    client: &reqwest::Client,
    hook: &WebhookRegistration,
    payload: &WebhookPayload,
    allow_private: bool,
) {
    let body = match serde_json::to_vec(payload) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(webhook_id = %hook.id, error = %e, "failed to serialize webhook payload");
            return;
        }
    };

    // The path and query of a webhook URL often carry a token, so the logs
    // name the receiver by its origin only; webhook_id tells hooks apart.
    let url = url_origin(&hook.url);

    for attempt in 0..MAX_ATTEMPTS {
        if let Err(reason) = crate::outbound::check_url(&hook.url, allow_private) {
            tracing::warn!(
                webhook_id = %hook.id,
                url = %url,
                reason = %reason,
                "webhook not sent: target refused"
            );
            return;
        }
        let mut request = client
            .post(&hook.url)
            .header("Content-Type", "application/json")
            .header("X-Webhook-Event", &payload.event)
            .header("X-Webhook-Id", &hook.id);

        // Add HMAC signature if a secret is configured.
        if let Some(secret) = &hook.secret {
            if let Ok(signature) = compute_signature(secret.as_bytes(), &body) {
                request = request.header("X-Webhook-Signature", format!("sha256={signature}"));
            }
        }

        match request.body(body.clone()).send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!(
                    webhook_id = %hook.id,
                    url = %url,
                    status = resp.status().as_u16(),
                    attempt = attempt + 1,
                    "webhook delivered"
                );
                return;
            }
            Ok(resp) => {
                tracing::warn!(
                    webhook_id = %hook.id,
                    url = %url,
                    status = resp.status().as_u16(),
                    attempt = attempt + 1,
                    "webhook delivery got non-success status"
                );
            }
            Err(e) => {
                tracing::warn!(
                    webhook_id = %hook.id,
                    url = %url,
                    error = %e.without_url(),
                    attempt = attempt + 1,
                    "webhook delivery failed"
                );
            }
        }

        // Exponential backoff before retrying (skip sleep on last attempt).
        if attempt + 1 < MAX_ATTEMPTS {
            let delay = std::time::Duration::from_secs(2u64.pow(attempt));
            tokio::time::sleep(delay).await;
        }
    }

    tracing::error!(
        webhook_id = %hook.id,
        url = %url,
        "webhook delivery failed after {MAX_ATTEMPTS} attempts"
    );
}

/// Scheme, host and port of a URL. The path, the query and any credentials
/// are left out. What is not a complete URL, or has a '@' behind the host, is
/// not shown at all. The same rules as `tee_watcher::redact::url_origin`,
/// which the operator uses; the gateway does not depend on tee-watcher, which
/// pulls in alloy.
fn url_origin(url: &str) -> String {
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

/// Compute HMAC-SHA256 of `body` using `secret`, returning the hex-encoded
/// digest.
fn compute_signature(secret: &[u8], body: &[u8]) -> Result<String, hmac::digest::InvalidLength> {
    let mut mac = HmacSha256::new_from_slice(secret)?;
    mac.update(body);
    let result = mac.finalize();
    Ok(hex::encode(result.into_bytes()))
}

// ---------------------------------------------------------------------------
// Axum handlers
// ---------------------------------------------------------------------------

/// `POST /v1/webhooks` -- register a new webhook.
pub async fn register_handler(
    State(store): State<Arc<WebhookStore>>,
    Json(req): Json<RegisterRequest>,
) -> Result<(StatusCode, Json<RegisterResponse>), (StatusCode, Json<WebhookError>)> {
    // Validate URL.
    if req.url.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(WebhookError {
                error: "url is required".to_string(),
            }),
        ));
    }

    if let Err(error) = store.check_url(&req.url) {
        return Err((StatusCode::BAD_REQUEST, Json(WebhookError { error })));
    }

    // Validate events.
    let valid_events = ["proof.created", "proof.verified", "proof.failed"];
    if req.events.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(WebhookError {
                error: "events must not be empty".to_string(),
            }),
        ));
    }
    for ev in &req.events {
        if !valid_events.contains(&ev.as_str()) {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(WebhookError {
                    error: format!(
                        "invalid event: {ev}. Valid events: {}",
                        valid_events.join(", ")
                    ),
                }),
            ));
        }
    }

    let webhook = store.register(&req.url, req.events, req.secret).await;

    Ok((StatusCode::CREATED, Json(RegisterResponse { webhook })))
}

/// `GET /v1/webhooks` -- list all registered webhooks.
pub async fn list_handler(State(store): State<Arc<WebhookStore>>) -> Json<ListResponse> {
    let webhooks = store.list().await;
    Json(ListResponse { webhooks })
}

/// `DELETE /v1/webhooks/{id}` -- remove a registered webhook.
pub async fn delete_handler(
    State(store): State<Arc<WebhookStore>>,
    Path(id): Path<String>,
) -> Result<Json<DeleteResponse>, (StatusCode, Json<WebhookError>)> {
    let deleted = store.delete(&id).await;
    if deleted {
        Ok(Json(DeleteResponse { deleted: true }))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            Json(WebhookError {
                error: format!("webhook not found: {id}"),
            }),
        ))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::routing::{delete, post};
    use axum::Router;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Build a minimal router with webhook endpoints.
    fn webhook_app(store: Arc<WebhookStore>) -> Router {
        Router::new()
            .route("/v1/webhooks", post(register_handler).get(list_handler))
            .route("/v1/webhooks/:id", delete(delete_handler))
            .with_state(store)
    }

    // -- Registration tests --

    #[tokio::test]
    async fn test_register_webhook() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&serde_json::json!({
                            "url": "https://example.com/hook",
                            "events": ["proof.created", "proof.verified"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: RegisterResponse = serde_json::from_slice(&body).unwrap();
        assert!(json.webhook.id.starts_with("wh_"));
        assert_eq!(json.webhook.url, "https://example.com/hook");
        assert_eq!(json.webhook.events.len(), 2);
        assert!(json.webhook.active);
    }

    #[tokio::test]
    async fn test_register_webhook_with_secret() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&serde_json::json!({
                            "url": "https://example.com/hook",
                            "events": ["proof.failed"],
                            "secret": "my-secret-key"
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: RegisterResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.webhook.secret.as_deref(), Some("my-secret-key"));
    }

    #[tokio::test]
    async fn test_register_webhook_invalid_url() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&serde_json::json!({
                            "url": "not-a-url",
                            "events": ["proof.created"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_register_webhook_empty_events() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&serde_json::json!({
                            "url": "https://example.com/hook",
                            "events": []
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_register_webhook_invalid_event() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/v1/webhooks")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_string(&serde_json::json!({
                            "url": "https://example.com/hook",
                            "events": ["proof.created", "invalid.event"]
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // -- List tests --

    #[tokio::test]
    async fn test_list_webhooks_empty() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/webhooks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: ListResponse = serde_json::from_slice(&body).unwrap();
        assert!(json.webhooks.is_empty());
    }

    #[tokio::test]
    async fn test_list_webhooks_redacts_secrets() {
        let store = Arc::new(WebhookStore::new());
        store
            .register(
                "https://example.com/hook",
                vec!["proof.created".to_string()],
                Some("super-secret".to_string()),
            )
            .await;

        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/webhooks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: ListResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.webhooks.len(), 1);
        // Secret must be redacted.
        assert_eq!(json.webhooks[0].secret.as_deref(), Some("***"));
    }

    // -- Delete tests --

    #[tokio::test]
    async fn test_delete_webhook() {
        let store = Arc::new(WebhookStore::new());
        let reg = store
            .register(
                "https://example.com/hook",
                vec!["proof.created".to_string()],
                None,
            )
            .await;

        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("DELETE")
                    .uri(format!("/v1/webhooks/{}", reg.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: DeleteResponse = serde_json::from_slice(&body).unwrap();
        assert!(json.deleted);
    }

    #[tokio::test]
    async fn test_delete_webhook_not_found() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("DELETE")
                    .uri("/v1/webhooks/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // -- Store unit tests --

    #[tokio::test]
    async fn test_store_register_and_list() {
        let store = WebhookStore::new();
        store
            .register(
                "https://a.com/hook",
                vec!["proof.created".to_string()],
                None,
            )
            .await;
        store
            .register(
                "https://b.com/hook",
                vec!["proof.verified".to_string()],
                None,
            )
            .await;

        let list = store.list().await;
        assert_eq!(list.len(), 2);
    }

    #[tokio::test]
    async fn test_store_delete() {
        let store = WebhookStore::new();
        let reg = store
            .register(
                "https://a.com/hook",
                vec!["proof.created".to_string()],
                None,
            )
            .await;

        assert!(store.delete(&reg.id).await);
        assert!(!store.delete(&reg.id).await); // second delete returns false
        assert!(store.list().await.is_empty());
    }

    // -- Fire + delivery tests --

    #[tokio::test]
    async fn test_fire_delivers_to_matching_hooks() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;

        let store = Arc::new(WebhookStore::with_policy(true));
        store
            .register(
                &format!("{}/hook", mock_server.uri()),
                vec!["proof.created".to_string()],
                None,
            )
            .await;

        store
            .fire("proof.created", serde_json::json!({"proof_id": "p-123"}))
            .await;

        // Allow the spawned task time to deliver.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        // wiremock will panic in drop if expectation was not met.
    }

    #[tokio::test]
    async fn test_fire_skips_non_matching_events() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&mock_server)
            .await;

        let store = Arc::new(WebhookStore::with_policy(true));
        store
            .register(
                &format!("{}/hook", mock_server.uri()),
                vec!["proof.created".to_string()],
                None,
            )
            .await;

        // Fire a different event type.
        store
            .fire("proof.verified", serde_json::json!({"proof_id": "p-456"}))
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    #[tokio::test]
    async fn test_fire_retries_on_failure() {
        let mock_server = MockServer::start().await;
        // First two calls return 500, third returns 200.
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(2)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let store = Arc::new(WebhookStore::with_policy(true));
        store
            .register(
                &format!("{}/hook", mock_server.uri()),
                vec!["proof.failed".to_string()],
                None,
            )
            .await;

        store
            .fire("proof.failed", serde_json::json!({"error": "timeout"}))
            .await;

        // Wait for retries (backoff: 1s, 2s).
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        // Verify 3 requests were made (2 failures + 1 success).
        let received = mock_server.received_requests().await.unwrap();
        assert_eq!(received.len(), 3);
    }

    #[tokio::test]
    async fn test_fire_includes_hmac_signature() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;

        let store = Arc::new(WebhookStore::with_policy(true));
        store
            .register(
                &format!("{}/hook", mock_server.uri()),
                vec!["proof.created".to_string()],
                Some("test-secret".to_string()),
            )
            .await;

        store
            .fire("proof.created", serde_json::json!({"proof_id": "p-789"}))
            .await;

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let requests = mock_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);

        let sig_header = requests[0]
            .headers
            .get("X-Webhook-Signature")
            .expect("X-Webhook-Signature header must be present");

        let sig_str = sig_header.to_str().unwrap();
        assert!(
            sig_str.starts_with("sha256="),
            "signature must start with sha256="
        );

        // Verify the signature matches what we expect.
        let body = &requests[0].body;
        let expected_sig = compute_signature(b"test-secret", body).unwrap();
        assert_eq!(sig_str, format!("sha256={expected_sig}"));
    }

    #[tokio::test]
    async fn test_register_webhook_refuses_internal_urls() {
        let store = Arc::new(WebhookStore::new());
        let app = webhook_app(store.clone());

        for url in [
            "http://127.0.0.1:9/hook",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://localhost:8080/",
            "http://10.0.0.5/",
        ] {
            let body = serde_json::json!({ "url": url, "events": ["proof.created"] });
            let resp = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/v1/webhooks")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_string(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{url}");
        }
        assert!(store.list().await.is_empty());
    }

    #[tokio::test]
    async fn test_fire_rechecks_the_target_before_sending() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&mock_server)
            .await;

        // Stored without the registration check, as a hook whose target
        // became internal would be.
        let store = Arc::new(WebhookStore::new());
        store
            .register(
                &format!("{}/hook", mock_server.uri()),
                vec!["proof.created".to_string()],
                None,
            )
            .await;
        store.fire("proof.created", serde_json::json!({})).await;

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn test_fire_does_not_follow_redirects() {
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;
        let redirector = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", format!("{}/", target.uri())),
            )
            .mount(&redirector)
            .await;

        let store = Arc::new(WebhookStore::with_policy(true));
        store
            .register(
                &format!("{}/hook", redirector.uri()),
                vec!["proof.created".to_string()],
                None,
            )
            .await;
        store.fire("proof.created", serde_json::json!({})).await;

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(redirector.received_requests().await.unwrap().len(), 1);
    }

    /// Log output written while `f` runs on this thread.
    async fn capture_logs<F: std::future::Future<Output = ()>>(f: F) -> String {
        #[derive(Clone)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buf = Capture(Arc::new(std::sync::Mutex::new(Vec::new())));
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        f.await;
        let out = buf.0.lock().unwrap().clone();
        String::from_utf8(out).unwrap()
    }

    fn hook_for(url: String) -> WebhookRegistration {
        WebhookRegistration {
            id: "wh_test".to_string(),
            url,
            events: vec!["proof.created".to_string()],
            secret: None,
            active: true,
        }
    }

    fn test_payload() -> WebhookPayload {
        WebhookPayload {
            event: "proof.created".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            data: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn test_delivered_log_names_the_receiver_by_origin_only() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/internal"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock_server)
            .await;
        let hook = hook_for(format!(
            "{}/internal?token=ALICE-SECRET-TOKEN",
            mock_server.uri()
        ));

        let client = reqwest::Client::new();
        let logs = capture_logs(deliver_with_retry(&client, &hook, &test_payload(), true)).await;

        assert!(logs.contains("webhook delivered"), "{logs}");
        assert!(logs.contains(&mock_server.uri()), "{logs}");
        assert!(!logs.contains("ALICE-SECRET-TOKEN"), "{logs}");
        assert!(!logs.contains("/internal"), "{logs}");
    }

    #[tokio::test]
    async fn test_failed_delivery_logs_leave_the_url_out_of_the_error() {
        // A port nothing listens on: every attempt fails to connect, and the
        // reqwest error would name the full URL.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let hook = hook_for(format!(
            "http://127.0.0.1:{port}/internal?token=ALICE-SECRET-TOKEN"
        ));

        let client = reqwest::Client::new();
        let logs = capture_logs(deliver_with_retry(&client, &hook, &test_payload(), true)).await;

        assert!(logs.contains("webhook delivery failed after"), "{logs}");
        assert!(logs.contains(&format!("http://127.0.0.1:{port}")), "{logs}");
        assert!(!logs.contains("ALICE-SECRET-TOKEN"), "{logs}");
        assert!(!logs.contains("/internal"), "{logs}");
    }

    #[test]
    fn test_url_origin_drops_path_query_and_credentials() {
        assert_eq!(
            url_origin("https://user:pw@hooks.example.com/v2/SECRET?token=SECRET"),
            "https://hooks.example.com"
        );
        assert_eq!(
            url_origin("http://127.0.0.1:9000/hook"),
            "http://127.0.0.1:9000"
        );
        // Credentials with a character that should have been encoded, and
        // texts that the parser reads as a URL although they are not one.
        for url in [
            "SECRET, not a URL",
            "https://user:p@ss#SECRET@host/",
            "https://user:1/SECRET@host/",
            "https://SECRET:1/x@host/..",
            "http:SECRET",
            "http:///SECRET",
            "https://h\nSECRET/x",
        ] {
            assert_eq!(url_origin(url), "<URL not shown>", "{url}");
        }
    }

    // -- HMAC unit test --

    #[test]
    fn test_compute_signature() {
        let sig = compute_signature(b"secret", b"hello").unwrap();
        // Known HMAC-SHA256 of "hello" with key "secret".
        assert_eq!(sig.len(), 64); // 32 bytes = 64 hex chars
        assert!(!sig.is_empty());

        // Same input should give same output.
        let sig2 = compute_signature(b"secret", b"hello").unwrap();
        assert_eq!(sig, sig2);

        // Different secret should give different output.
        let sig3 = compute_signature(b"other-secret", b"hello").unwrap();
        assert_ne!(sig, sig3);
    }

    // -- Property tests --

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        /// IPv4 ranges a webhook must not reach: this network, private,
        /// shared (CGNAT), loopback, link-local, IETF protocol assignments,
        /// documentation, benchmarking, multicast, reserved and broadcast.
        const BLOCKED_V4: &[(u32, u8)] = &[
            (0x0000_0000, 8),  // 0.0.0.0/8
            (0x0a00_0000, 8),  // 10.0.0.0/8
            (0x6440_0000, 10), // 100.64.0.0/10
            (0x7f00_0000, 8),  // 127.0.0.0/8
            (0xa9fe_0000, 16), // 169.254.0.0/16
            (0xac10_0000, 12), // 172.16.0.0/12
            (0xc000_0000, 24), // 192.0.0.0/24
            (0xc000_0200, 24), // 192.0.2.0/24
            (0xc0a8_0000, 16), // 192.168.0.0/16
            (0xc612_0000, 15), // 198.18.0.0/15
            (0xc633_6400, 24), // 198.51.100.0/24
            (0xcb00_7100, 24), // 203.0.113.0/24
            (0xe000_0000, 4),  // 224.0.0.0/4
            (0xf000_0000, 4),  // 240.0.0.0/4
        ];

        /// IPv6 ranges blocked outright: multicast, link-local, site-local,
        /// unique local.
        const BLOCKED_V6: &[(u128, u8)] = &[
            (0xff00 << 112, 8),
            (0xfe80 << 112, 10),
            (0xfec0 << 112, 10),
            (0xfc00 << 112, 7),
        ];

        fn in_v4(ip: u32, (net, len): (u32, u8)) -> bool {
            let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            ip & mask == net
        }

        fn in_v6(ip: u128, (net, len): (u128, u8)) -> bool {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len)
            };
            ip & mask == net
        }

        fn v4_blocked(ip: u32) -> bool {
            BLOCKED_V4.iter().any(|&r| in_v4(ip, r))
        }

        /// Reference: an IPv6 address that carries an IPv4 address (mapped,
        /// compatible, NAT64, 6to4) is blocked when that address is.
        fn blocked(ip: IpAddr) -> bool {
            let v6 = match ip {
                IpAddr::V4(v4) => return v4_blocked(u32::from(v4)),
                IpAddr::V6(v6) => u128::from(v6),
            };
            let low32 = v6 as u32;
            if in_v6(v6, (0xffff << 32, 96)) || in_v6(v6, (0, 96)) {
                return v4_blocked(low32);
            }
            if in_v6(v6, (0x0064_ff9b << 96, 96)) {
                return v4_blocked(low32);
            }
            if in_v6(v6, (0x2002 << 112, 16)) && v4_blocked((v6 >> 80) as u32) {
                return true;
            }
            BLOCKED_V6.iter().any(|&r| in_v6(v6, r))
        }

        fn v4_strategy() -> impl Strategy<Value = u32> {
            prop_oneof![
                any::<u32>(),
                (prop::sample::select(BLOCKED_V4.to_vec()), any::<u32>())
                    .prop_map(|((net, len), host)| net | (host & (u32::MAX >> len))),
                // Just outside a blocked range.
                (prop::sample::select(BLOCKED_V4.to_vec()), any::<bool>()).prop_map(
                    |((net, len), above)| if above {
                        net.wrapping_add(1u32.checked_shl(32 - u32::from(len)).unwrap_or(0))
                    } else {
                        net.wrapping_sub(1)
                    }
                ),
            ]
        }

        fn ip_strategy() -> impl Strategy<Value = IpAddr> {
            prop_oneof![
                v4_strategy().prop_map(|v| IpAddr::V4(Ipv4Addr::from(v))),
                any::<u128>().prop_map(|v| IpAddr::V6(Ipv6Addr::from(v))),
                (prop::sample::select(BLOCKED_V6.to_vec()), any::<u128>()).prop_map(
                    |((net, len), host)| IpAddr::V6(Ipv6Addr::from(
                        net | (host & (u128::MAX >> len))
                    ))
                ),
                (0u8..4, v4_strategy(), any::<u16>()).prop_map(|(form, v4, extra)| {
                    let v4 = u128::from(v4);
                    let v6 = match form {
                        0 => (0xffff << 32) | v4,
                        1 => v4,
                        2 => (0x0064_ff9b << 96) | v4,
                        _ => (0x2002 << 112) | (v4 << 80) | u128::from(extra),
                    };
                    IpAddr::V6(Ipv6Addr::from(v6))
                }),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            /// Registration refuses a webhook URL exactly when its host is a
            /// blocked address (loopback, private, link-local, ..., also
            /// inside an IPv6 form), and stores nothing then.
            #[test]
            fn prop_register_refuses_exactly_the_blocked_addresses(ip in ip_strategy()) {
                let url = match ip {
                    IpAddr::V4(v4) => format!("http://{v4}:8080/hook"),
                    IpAddr::V6(v6) => format!("http://[{v6}]:8080/hook"),
                };
                let store = Arc::new(WebhookStore::new());
                let status = runtime().block_on(async {
                    let body = serde_json::json!({ "url": url, "events": ["proof.created"] });
                    webhook_app(store.clone())
                        .oneshot(
                            HttpRequest::builder()
                                .method("POST")
                                .uri("/v1/webhooks")
                                .header("content-type", "application/json")
                                .body(Body::from(body.to_string()))
                                .unwrap(),
                        )
                        .await
                        .unwrap()
                        .status()
                });
                let stored = runtime().block_on(store.list()).len();
                if blocked(ip) {
                    prop_assert_eq!(status, StatusCode::BAD_REQUEST, "{}", url);
                    prop_assert_eq!(stored, 0);
                } else {
                    prop_assert_eq!(status, StatusCode::CREATED, "{}", url);
                    prop_assert_eq!(stored, 1);
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// The log lines of a delivery name the receiver by its origin:
            /// no part of the path or query (where tokens live) appears.
            #[test]
            fn prop_delivery_logs_show_only_the_origin(
                path_part in "[A-Za-z0-9]{12,24}",
                token in "[A-Za-z0-9]{16,32}",
            ) {
                let logs = runtime().block_on(async {
                    let server = MockServer::start().await;
                    Mock::given(method("POST"))
                        .respond_with(ResponseTemplate::new(200))
                        .mount(&server)
                        .await;
                    let hook = hook_for(format!("{}/p{path_part}?token={token}", server.uri()));
                    let client = reqwest::Client::new();
                    let logs =
                        capture_logs(deliver_with_retry(&client, &hook, &test_payload(), true)).await;
                    assert!(logs.contains(&server.uri()), "{logs}");
                    logs
                });
                prop_assert!(logs.contains("webhook delivered"), "{}", logs);
                prop_assert!(!logs.contains(&token), "{}", logs);
                prop_assert!(!logs.contains(&path_part), "{}", logs);
            }
        }
    }
}
