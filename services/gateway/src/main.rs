//! Unified API gateway for World ZK Compute services.
//!
//! Provides a single entry point that reverse-proxies requests to the
//! appropriate backend service. Deployers expose one URL instead of three+.
//!
//! # Routes
//!
//! All API routes are available under the `/v1/` prefix (canonical) and at
//! the root level (backward-compatible alias).
//!
//! | Prefix           | Backend            | Default URL                  |
//! |------------------|--------------------|------------------------------|
//! | `/v1/prove`      | proof-generator    | `http://localhost:3002`      |
//! | `/v1/models`     | proof-generator    | `http://localhost:3002`      |
//! | `/v1/jobs`       | proof-generator    | `http://localhost:3002`      |
//! | `/v1/proofs`     | proof-registry     | `http://localhost:3001`      |
//! | `/v1/stats`      | proof-registry     | `http://localhost:3001`      |
//! | `/v1/transparency` | proof-registry   | `http://localhost:3001`      |
//! | `/v1/verify`     | verifier-api       | `http://localhost:3000`      |
//! | `/v1/circuits`   | verifier-api       | `http://localhost:3000`      |
//! | `/health`        | aggregated health  | (built-in)                   |
//! | `/health/{svc}`  | specific svc       | (built-in)                   |
//!
//! Root-level routes (`/prove`, `/proofs`, etc.) also work as backward-
//! compatible aliases that proxy identically to their `/v1/` counterparts.
//!
//! # Environment Variables
//!
//! | Variable           | Description                              | Default                  |
//! |--------------------|------------------------------------------|--------------------------|
//! | `VERIFIER_URL`     | Base URL of the verifier service         | `http://localhost:3000`  |
//! | `REGISTRY_URL`     | Base URL of the proof registry           | `http://localhost:3001`  |
//! | `GENERATOR_URL`    | Base URL of the proof generator          | `http://localhost:3002`  |
//! | `GATEWAY_PORT`     | Port the gateway listens on              | `8080`                   |
//! | `GATEWAY_API_KEYS` | Comma-separated API keys (optional)      | (none = no auth)         |
//! | `GATEWAY_WEBHOOK_ALLOW_PRIVATE` | `1`, `true` or `yes` lets webhooks target loopback, private and link-local addresses and local names (development, private networks) | (refused) |

mod docs;
mod logging;
mod metering;
mod outbound;
mod webhooks;

use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Backend service descriptor.
#[derive(Debug, Clone)]
struct BackendService {
    name: String,
    base_url: String,
}

/// Gateway configuration parsed from environment variables.
#[derive(Debug, Clone)]
struct GatewayConfig {
    backends: HashMap<String, BackendService>,
    api_keys: Vec<String>,
}

impl GatewayConfig {
    fn from_env() -> Self {
        let verifier_url =
            env::var("VERIFIER_URL").unwrap_or_else(|_| "http://localhost:3000".to_string());
        let registry_url =
            env::var("REGISTRY_URL").unwrap_or_else(|_| "http://localhost:3001".to_string());
        let generator_url =
            env::var("GENERATOR_URL").unwrap_or_else(|_| "http://localhost:3002".to_string());

        let api_keys: Vec<String> = env::var("GATEWAY_API_KEYS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let mut backends = HashMap::new();
        backends.insert(
            "verifier".to_string(),
            BackendService {
                name: "verifier".to_string(),
                base_url: verifier_url,
            },
        );
        backends.insert(
            "registry".to_string(),
            BackendService {
                name: "registry".to_string(),
                base_url: registry_url,
            },
        );
        backends.insert(
            "generator".to_string(),
            BackendService {
                name: "generator".to_string(),
                base_url: generator_url,
            },
        );

        GatewayConfig { backends, api_keys }
    }
}

/// Shared gateway state accessible from handlers.
#[derive(Clone)]
struct GatewayState {
    config: Arc<GatewayConfig>,
    client: reqwest::Client,
    metering: Arc<metering::MeteringStore>,
    webhooks: Arc<webhooks::WebhookStore>,
}

// ---------------------------------------------------------------------------
// Route prefix -> backend mapping
// ---------------------------------------------------------------------------

/// Determines which backend a request path should be routed to.
///
/// Accepts both `/v1/<route>` and `/<route>` forms. The `/v1/` prefix is
/// stripped transparently so that the same matching logic applies.
fn route_to_backend(path: &str) -> Option<&'static str> {
    let trimmed = path.trim_start_matches('/');

    // Strip optional "v1/" version prefix.
    let trimmed = trimmed
        .strip_prefix("v1/")
        .or_else(|| {
            // Also match bare "/v1" (no trailing slash).
            if trimmed == "v1" {
                Some("")
            } else {
                Some(trimmed)
            }
        })
        .unwrap_or(trimmed);

    let segment = trimmed.split('/').next().unwrap_or("");

    match segment {
        "prove" => Some("generator"),
        "models" => Some("generator"),
        "jobs" => Some("generator"),
        "proofs" => Some("registry"),
        "stats" => Some("registry"),
        "transparency" => Some("registry"),
        "verify" => Some("verifier"),
        "circuits" => Some("verifier"),
        _ => None,
    }
}

/// Strips the `/v1` prefix from a path if present, returning the backend-
/// facing path. For example `/v1/proofs/123` becomes `/proofs/123`.
#[cfg(test)]
fn strip_version_prefix(path: &str) -> &str {
    if path == "/v1" {
        "/"
    } else if path.starts_with("/v1/") {
        // Skip the first 3 chars ("/v1"), keeping the trailing "/<route>...".
        &path[3..]
    } else {
        path
    }
}

// ---------------------------------------------------------------------------
// Proxy logic
// ---------------------------------------------------------------------------

/// Forward a request to the appropriate backend, preserving method, headers,
/// path, query string, and body. Returns the backend response as-is.
async fn proxy_request(
    state: &GatewayState,
    backend_name: &str,
    original_req: Request,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let backend = state
        .config
        .backends
        .get(backend_name)
        .ok_or_else(|| err_response(StatusCode::BAD_GATEWAY, "unknown backend"))?;

    let method = original_req.method().clone();
    let uri = original_req.uri().clone();
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());

    // Strip the /v1 version prefix before forwarding to the backend service.
    // The backend services don't know about the version prefix — they see only
    // the bare path (e.g. /proofs/123, not /v1/proofs/123).
    let forwarded_path = if path_and_query.starts_with("/v1/") {
        &path_and_query[3..]
    } else if path_and_query == "/v1" {
        "/"
    } else {
        path_and_query
    };

    let target_url = format!(
        "{}{}",
        backend.base_url.trim_end_matches('/'),
        forwarded_path
    );

    // Copy headers, excluding hop-by-hop and Host.
    let mut forwarded_headers = HeaderMap::new();
    for (key, value) in original_req.headers() {
        let name = key.as_str().to_lowercase();
        if name == "host" || name == "transfer-encoding" || name == "connection" {
            continue;
        }
        forwarded_headers.insert(key.clone(), value.clone());
    }

    let body_bytes = match axum::body::to_bytes(original_req.into_body(), 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return Err(err_response(
                StatusCode::BAD_REQUEST,
                &format!("failed to read request body: {e}"),
            ));
        }
    };

    let upstream_resp = state
        .client
        .request(method, &target_url)
        .headers(forwarded_headers)
        .body(body_bytes)
        .send()
        .await
        .map_err(|e| {
            tracing::error!("proxy error to {target_url}: {e}");
            err_response(StatusCode::BAD_GATEWAY, &format!("upstream error: {e}"))
        })?;

    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

    let resp_headers = upstream_resp.headers().clone();
    let resp_body = upstream_resp.bytes().await.map_err(|e| {
        err_response(
            StatusCode::BAD_GATEWAY,
            &format!("failed to read upstream response: {e}"),
        )
    })?;

    let mut response = Response::builder().status(status);
    for (key, value) in &resp_headers {
        let name = key.as_str().to_lowercase();
        if name == "transfer-encoding" || name == "connection" {
            continue;
        }
        response = response.header(key, value);
    }

    response.body(Body::from(resp_body)).map_err(|e| {
        err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("response build error: {e}"),
        )
    })
}

// ---------------------------------------------------------------------------
// Catch-all proxy handler
// ---------------------------------------------------------------------------

async fn proxy_handler(
    State(state): State<GatewayState>,
    req: Request,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    let path = req.uri().path().to_string();
    let backend = route_to_backend(&path).ok_or_else(|| {
        err_response(
            StatusCode::NOT_FOUND,
            &format!("no backend route for path: {path}"),
        )
    })?;

    let response = proxy_request(&state, backend, req).await?;

    // Fire webhook events based on the proxied operation and response status.
    let status = response.status();
    if let Some(event) = webhook_event_for_path(&path, status) {
        let webhooks = state.webhooks.clone();
        let data = serde_json::json!({
            "path": path,
            "status": status.as_u16(),
        });
        // Fire-and-forget -- do not block the response on delivery.
        tokio::spawn(async move {
            webhooks.fire(&event, data).await;
        });
    }

    Ok(response)
}

/// Map a proxied path + response status to a webhook event name.
///
/// Returns `None` if the request does not correspond to a webhook-worthy event.
fn webhook_event_for_path(path: &str, status: StatusCode) -> Option<String> {
    let op = metering::classify_path(path);
    match op {
        metering::Operation::ProofGenerated => {
            if status.is_success() {
                Some("proof.created".to_string())
            } else if status.is_server_error() {
                Some("proof.failed".to_string())
            } else {
                None
            }
        }
        metering::Operation::ProofVerified => {
            if status.is_success() {
                Some("proof.verified".to_string())
            } else if status.is_server_error() {
                Some("proof.failed".to_string())
            } else {
                None
            }
        }
        metering::Operation::Other => None,
    }
}

// ---------------------------------------------------------------------------
// Health endpoints
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
struct ServiceHealth {
    name: String,
    healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct AggregateHealthResponse {
    status: String,
    services: Vec<ServiceHealth>,
    healthy_count: usize,
    total_count: usize,
}

#[derive(Serialize, Deserialize)]
struct SingleServiceHealthResponse {
    name: String,
    healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Check health of a single backend by GETting its /health endpoint.
async fn check_backend_health(client: &reqwest::Client, svc: &BackendService) -> ServiceHealth {
    let url = format!("{}/health", svc.base_url.trim_end_matches('/'));
    let start = std::time::Instant::now();

    match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => ServiceHealth {
            name: svc.name.clone(),
            healthy: true,
            response_ms: Some(start.elapsed().as_millis() as u64),
            error: None,
        },
        Ok(resp) => ServiceHealth {
            name: svc.name.clone(),
            healthy: false,
            response_ms: Some(start.elapsed().as_millis() as u64),
            error: Some(format!("HTTP {}", resp.status())),
        },
        Err(e) => ServiceHealth {
            name: svc.name.clone(),
            healthy: false,
            response_ms: None,
            error: Some(e.to_string()),
        },
    }
}

/// `GET /health` -- aggregate health of all backends.
async fn health_aggregate(State(state): State<GatewayState>) -> Json<AggregateHealthResponse> {
    let mut services = Vec::new();

    for svc in state.config.backends.values() {
        let status = check_backend_health(&state.client, svc).await;
        services.push(status);
    }

    // Sort by name for deterministic output.
    services.sort_by(|a, b| a.name.cmp(&b.name));

    let healthy_count = services.iter().filter(|s| s.healthy).count();
    let total_count = services.len();

    let status = if healthy_count == total_count {
        "healthy"
    } else if healthy_count > 0 {
        "degraded"
    } else {
        "unhealthy"
    };

    Json(AggregateHealthResponse {
        status: status.to_string(),
        services,
        healthy_count,
        total_count,
    })
}

/// `GET /health/:service` -- health of a specific backend.
async fn health_single(
    State(state): State<GatewayState>,
    Path(service): Path<String>,
) -> Result<Json<SingleServiceHealthResponse>, (StatusCode, Json<ErrorResponse>)> {
    let svc = state.config.backends.get(&service).ok_or_else(|| {
        err_response(
            StatusCode::NOT_FOUND,
            &format!("unknown service: {service}. Valid: verifier, registry, generator"),
        )
    })?;

    let status = check_backend_health(&state.client, svc).await;

    Ok(Json(SingleServiceHealthResponse {
        name: status.name,
        healthy: status.healthy,
        response_ms: status.response_ms,
        error: status.error,
    }))
}

// ---------------------------------------------------------------------------
// Auth middleware
// ---------------------------------------------------------------------------

/// Optional API-key authentication middleware.
///
/// If `GATEWAY_API_KEYS` is set, every request must include a valid key in
/// the `Authorization: Bearer <key>` header. Health and docs endpoints are exempt.
async fn auth_middleware(
    State(state): State<GatewayState>,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    // No keys configured = auth disabled.
    if state.config.api_keys.is_empty() {
        return Ok(next.run(req).await);
    }

    // Health and docs endpoints are always public.
    let path = req.uri().path();
    if path == "/health"
        || path.starts_with("/health/")
        || path == "/docs"
        || path.starts_with("/docs/")
    {
        return Ok(next.run(req).await);
    }

    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let token = auth_header.strip_prefix("Bearer ").unwrap_or("");

    if state.config.api_keys.iter().any(|k| k == token) {
        Ok(next.run(req).await)
    } else {
        Err(err_response(
            StatusCode::UNAUTHORIZED,
            "invalid or missing API key",
        ))
    }
}

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

fn err_response(status: StatusCode, msg: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        status,
        Json(ErrorResponse {
            error: msg.to_string(),
        }),
    )
}

// ---------------------------------------------------------------------------
// App construction
// ---------------------------------------------------------------------------

fn build_app(state: GatewayState) -> Router {
    // Health routes take priority over the fallback proxy.
    // Auth middleware is applied as a layer (not route_layer) so it covers
    // the fallback handler too. The middleware itself exempts /health paths.
    //
    // API versioning: The fallback proxy_handler accepts requests at both
    // `/v1/<route>` and `/<route>` (backward compat). The /v1/ prefix is
    // stripped before forwarding to backend services.
    //
    // Layer ordering (bottom-up — last `.layer()` call runs first):
    //   1. request_logger     — outermost: captures total latency including auth
    //   2. TraceLayer         — tower-http span tracing
    //   3. CorsLayer          — CORS headers
    //   4. auth_middleware     — API-key gating
    //   5. metering_middleware — usage counting (after auth, so only authed reqs counted)
    Router::new()
        .route("/health", get(health_aggregate))
        .route("/health/:service", get(health_single))
        .route("/docs", get(docs::swagger_ui))
        .route("/docs/openapi.yaml", get(docs::openapi_spec))
        .route(
            "/admin/usage",
            get(metering::usage_handler).with_state(state.metering.clone()),
        )
        .route(
            "/v1/webhooks",
            post(webhooks::register_handler)
                .get(webhooks::list_handler)
                .with_state(state.webhooks.clone()),
        )
        .route(
            "/v1/webhooks/:id",
            delete(webhooks::delete_handler).with_state(state.webhooks.clone()),
        )
        .fallback(proxy_handler)
        .layer(middleware::from_fn_with_state(
            state.metering.clone(),
            metering::metering_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn(logging::request_logger))
        .with_state(state)
}

fn build_state(config: GatewayConfig) -> GatewayState {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("failed to build HTTP client");

    GatewayState {
        config: Arc::new(config),
        client,
        metering: Arc::new(metering::MeteringStore::new()),
        webhooks: Arc::new(webhooks::WebhookStore::with_policy(outbound::flag_enabled(
            env::var("GATEWAY_WEBHOOK_ALLOW_PRIVATE").ok().as_deref(),
        ))),
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    logging::init_tracing();

    let port: u16 = env::var("GATEWAY_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);

    let config = GatewayConfig::from_env();

    if config.api_keys.is_empty() {
        tracing::info!("API key auth disabled (no GATEWAY_API_KEYS set)");
    } else {
        tracing::info!(
            "API key auth enabled ({} key(s) configured)",
            config.api_keys.len()
        );
    }

    for (name, svc) in &config.backends {
        tracing::info!("Backend '{name}' -> {}", svc.base_url);
    }

    let state = build_state(config);
    let app = build_app(state);

    let addr = format!("0.0.0.0:{port}");
    tracing::info!("Gateway listening on {addr}");

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::{self, Request as HttpRequest};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Helper: create a gateway state pointing backends at the given mock URLs.
    fn test_state(
        verifier_url: &str,
        registry_url: &str,
        generator_url: &str,
        api_keys: Vec<String>,
    ) -> GatewayState {
        let mut backends = HashMap::new();
        backends.insert(
            "verifier".to_string(),
            BackendService {
                name: "verifier".to_string(),
                base_url: verifier_url.to_string(),
            },
        );
        backends.insert(
            "registry".to_string(),
            BackendService {
                name: "registry".to_string(),
                base_url: registry_url.to_string(),
            },
        );
        backends.insert(
            "generator".to_string(),
            BackendService {
                name: "generator".to_string(),
                base_url: generator_url.to_string(),
            },
        );

        let config = GatewayConfig { backends, api_keys };
        build_state(config)
    }

    // -- Route matching tests (root paths — backward compat) --

    #[test]
    fn test_route_to_backend_prove() {
        assert_eq!(route_to_backend("/prove"), Some("generator"));
        assert_eq!(route_to_backend("/prove/some-model"), Some("generator"));
    }

    #[test]
    fn test_route_to_backend_models() {
        assert_eq!(route_to_backend("/models"), Some("generator"));
        assert_eq!(route_to_backend("/models/abc123"), Some("generator"));
        assert_eq!(
            route_to_backend("/models/abc123/versions"),
            Some("generator")
        );
    }

    #[test]
    fn test_route_to_backend_proofs() {
        assert_eq!(route_to_backend("/proofs"), Some("registry"));
        assert_eq!(route_to_backend("/proofs/xyz"), Some("registry"));
        assert_eq!(route_to_backend("/proofs/xyz/verify"), Some("registry"));
    }

    #[test]
    fn test_route_to_backend_stats() {
        assert_eq!(route_to_backend("/stats"), Some("registry"));
    }

    #[test]
    fn test_route_to_backend_verify() {
        assert_eq!(route_to_backend("/verify"), Some("verifier"));
        assert_eq!(route_to_backend("/verify/hybrid"), Some("verifier"));
    }

    #[test]
    fn test_route_to_backend_circuits() {
        assert_eq!(route_to_backend("/circuits"), Some("verifier"));
        assert_eq!(route_to_backend("/circuits/abc"), Some("verifier"));
    }

    #[test]
    fn test_route_to_backend_jobs_and_transparency() {
        assert_eq!(route_to_backend("/jobs"), Some("generator"));
        assert_eq!(route_to_backend("/v1/jobs/abc"), Some("generator"));
        assert_eq!(route_to_backend("/transparency/root"), Some("registry"));
        assert_eq!(
            route_to_backend("/v1/transparency/proof/0"),
            Some("registry")
        );
    }

    #[test]
    fn test_route_to_backend_unknown() {
        assert_eq!(route_to_backend("/unknown"), None);
        assert_eq!(route_to_backend("/"), None);
        assert_eq!(route_to_backend("/admin"), None);
    }

    // -- Route matching tests (v1/ prefix) --

    #[test]
    fn test_route_to_backend_v1_prove() {
        assert_eq!(route_to_backend("/v1/prove"), Some("generator"));
        assert_eq!(route_to_backend("/v1/prove/some-model"), Some("generator"));
    }

    #[test]
    fn test_route_to_backend_v1_models() {
        assert_eq!(route_to_backend("/v1/models"), Some("generator"));
        assert_eq!(route_to_backend("/v1/models/abc123"), Some("generator"));
    }

    #[test]
    fn test_route_to_backend_v1_proofs() {
        assert_eq!(route_to_backend("/v1/proofs"), Some("registry"));
        assert_eq!(route_to_backend("/v1/proofs/xyz"), Some("registry"));
        assert_eq!(route_to_backend("/v1/proofs/xyz/verify"), Some("registry"));
    }

    #[test]
    fn test_route_to_backend_v1_stats() {
        assert_eq!(route_to_backend("/v1/stats"), Some("registry"));
    }

    #[test]
    fn test_route_to_backend_v1_verify() {
        assert_eq!(route_to_backend("/v1/verify"), Some("verifier"));
        assert_eq!(route_to_backend("/v1/verify/hybrid"), Some("verifier"));
    }

    #[test]
    fn test_route_to_backend_v1_circuits() {
        assert_eq!(route_to_backend("/v1/circuits"), Some("verifier"));
        assert_eq!(route_to_backend("/v1/circuits/abc"), Some("verifier"));
    }

    #[test]
    fn test_route_to_backend_v1_unknown() {
        // /v1 with no known sub-route should return None.
        assert_eq!(route_to_backend("/v1/unknown"), None);
        assert_eq!(route_to_backend("/v1/admin"), None);
    }

    // -- strip_version_prefix tests --

    #[test]
    fn test_strip_version_prefix() {
        assert_eq!(strip_version_prefix("/v1/proofs"), "/proofs");
        assert_eq!(strip_version_prefix("/v1/proofs/123"), "/proofs/123");
        assert_eq!(
            strip_version_prefix("/v1/proofs/123/verify"),
            "/proofs/123/verify"
        );
        assert_eq!(strip_version_prefix("/v1/prove"), "/prove");
        // Root paths are returned as-is.
        assert_eq!(strip_version_prefix("/proofs"), "/proofs");
        assert_eq!(strip_version_prefix("/prove"), "/prove");
        // Bare /v1 maps to /.
        assert_eq!(strip_version_prefix("/v1"), "/");
    }

    // -- Health aggregation tests --

    #[tokio::test]
    async fn test_health_all_down() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: AggregateHealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.status, "unhealthy");
        assert_eq!(json.healthy_count, 0);
        assert_eq!(json.total_count, 3);
    }

    #[tokio::test]
    async fn test_health_with_live_backend() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "ok"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            &mock_server.uri(),
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: AggregateHealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.status, "degraded");
        assert_eq!(json.healthy_count, 1);
    }

    #[tokio::test]
    async fn test_health_single_known_service() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "status": "ok"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            &mock_server.uri(),
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health/verifier")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: SingleServiceHealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.name, "verifier");
        assert!(json.healthy);
    }

    #[tokio::test]
    async fn test_health_single_unknown_service() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health/nonexistent")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // -- Proxy routing tests --

    #[tokio::test]
    async fn test_proxy_prove_routes_to_generator() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/prove"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "proof_id": "test-123"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            &mock_server.uri(),
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/prove")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"model_id":"m1","features":[1.0]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["proof_id"], "test-123");
    }

    #[tokio::test]
    async fn test_proxy_proofs_routes_to_registry() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "proofs": []
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/proofs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["proofs"].is_array());
    }

    #[tokio::test]
    async fn test_proxy_verify_routes_to_verifier() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/verify"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "verified": true,
                "circuit_hash": "0xabc"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            &mock_server.uri(),
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/verify")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_proxy_models_routes_to_generator() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": []
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            &mock_server.uri(),
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    // -- Proxy routing tests (/v1/ prefix) --

    #[tokio::test]
    async fn test_proxy_v1_prove_routes_to_generator() {
        let mock_server = MockServer::start().await;
        // Backend should see /prove (without /v1 prefix).
        Mock::given(method("POST"))
            .and(path("/prove"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "proof_id": "v1-test-456"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            &mock_server.uri(),
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/v1/prove")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"model_id":"m1","features":[1.0]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["proof_id"], "v1-test-456");
    }

    #[tokio::test]
    async fn test_proxy_v1_batch_and_jobs_route_to_generator() {
        let mock_server = MockServer::start().await;
        // Backend sees the paths without the /v1 prefix.
        Mock::given(method("POST"))
            .and(path("/prove/batch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "batch_id": "b1"
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jobs/j1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "job_id": "j1"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            &mock_server.uri(),
            vec![],
        );

        let resp = build_app(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/v1/prove/batch")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"model_id":"m1","inputs":[[1.0]]}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = build_app(state)
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/jobs/j1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_proxy_transparency_routes_to_registry() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/transparency/root"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "root": "00", "tree_size": 0
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec![],
        );

        for uri in ["/transparency/root", "/v1/transparency/root"] {
            let resp = build_app(state.clone())
                .oneshot(HttpRequest::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
        }
    }

    #[tokio::test]
    async fn test_proxy_v1_proofs_routes_to_registry() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "proofs": [{"id": "p1"}]
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/proofs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["proofs"].is_array());
    }

    #[tokio::test]
    async fn test_proxy_v1_proofs_subpath_routes_to_registry() {
        let mock_server = MockServer::start().await;
        // Backend sees /proofs/abc/verify — the /v1 is stripped.
        Mock::given(method("POST"))
            .and(path("/proofs/abc/verify"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "verified": true
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/v1/proofs/abc/verify")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_proxy_v1_verify_routes_to_verifier() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/verify"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "verified": true
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            &mock_server.uri(),
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/v1/verify")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_proxy_v1_models_routes_to_generator() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "models": []
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            &mock_server.uri(),
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_proxy_v1_unknown_returns_404() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/unknown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // -- Auth tests with /v1/ prefix --

    #[tokio::test]
    async fn test_auth_required_on_v1_routes() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );
        let app = build_app(state);

        // /v1/proofs without auth -> 401
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/proofs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_passes_on_v1_routes_with_valid_key() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/v1/proofs")
                    .header("Authorization", "Bearer secret-key-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    // -- Auth tests (root paths — backward compat) --

    #[tokio::test]
    async fn test_auth_required_on_admin_routes() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );

        // No auth header -> 401 (per-tenant usage must not be public)
        let resp = build_app(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .uri("/admin/usage")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Valid key -> 200
        let resp = build_app(state)
            .oneshot(
                HttpRequest::builder()
                    .uri("/admin/usage")
                    .header("Authorization", "Bearer secret-key-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// A request that authentication rejects must leave no usage record: it is
    /// not a tenant's usage, and the caller chooses the tenant id it is filed under.
    #[tokio::test]
    async fn test_rejected_requests_are_not_metered() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );

        for auth in [None, Some("Bearer made-up-key")] {
            let mut req = HttpRequest::builder()
                .method(http::Method::POST)
                .uri("/v1/prove");
            if let Some(value) = auth {
                req = req.header("Authorization", value);
            }
            let resp = build_app(state.clone())
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        let records = state.metering.query(None, None, None).await;
        assert!(records.is_empty(), "unexpected records: {records:?}");
    }

    /// `/admin/usage` files requests under fingerprints: one per key, together
    /// across requests, and never the key itself.
    #[tokio::test]
    async fn test_usage_shows_key_fingerprints_and_never_the_keys() {
        // First 16 hex digits of SHA-256("alice-key") and SHA-256("bob-key").
        const ALICE: &str = "72ee9d4355ccb9d3";
        const BOB: &str = "9b94dc1a51a38769";

        let generator = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/prove"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&generator)
            .await;
        let state = test_state(
            &generator.uri(),
            &generator.uri(),
            &generator.uri(),
            vec!["alice-key".to_string(), "bob-key".to_string()],
        );

        let call = |verb: http::Method, uri: &str, key: &str| {
            let req = HttpRequest::builder()
                .method(verb)
                .uri(uri)
                .header("Authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap();
            build_app(state.clone()).oneshot(req)
        };
        for key in ["alice-key", "alice-key", "bob-key"] {
            let resp = call(http::Method::POST, "/v1/prove", key).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let usage = |uri: &'static str| {
            let resp = call(http::Method::GET, uri, "bob-key");
            async move {
                let resp = resp.await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                String::from_utf8(body.to_vec()).unwrap()
            }
        };

        let body = usage("/admin/usage").await;
        assert!(!body.contains("-key"), "usage shows a key: {body}");
        assert!(!body.contains("Bearer"), "usage shows a header: {body}");
        let usage_json: metering::UsageResponse = serde_json::from_str(&body).unwrap();
        // Summed over the days, so the test may run across midnight.
        let mut generated: HashMap<&str, u64> = HashMap::new();
        for r in &usage_json.records {
            *generated.entry(r.tenant_id.as_str()).or_default() += r.proofs_generated;
        }
        assert_eq!(generated, HashMap::from([(ALICE, 2), (BOB, 1)]));

        // `?tenant=` takes the fingerprint.
        let body = usage("/admin/usage?tenant=72ee9d4355ccb9d3").await;
        let usage_json: metering::UsageResponse = serde_json::from_str(&body).unwrap();
        assert_eq!(usage_json.totals.proofs_generated, 2);
        assert!(usage_json.records.iter().all(|r| r.tenant_id == ALICE));
    }

    #[tokio::test]
    async fn test_auth_required_when_keys_configured() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );
        let app = build_app(state);

        // No auth header -> 401
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/proofs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_passes_with_valid_key() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/proofs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
            .mount(&mock_server)
            .await;

        let state = test_state(
            "http://127.0.0.1:19990",
            &mock_server.uri(),
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/proofs")
                    .header("Authorization", "Bearer secret-key-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_auth_health_bypasses_auth() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec!["secret-key-1".to_string()],
        );
        let app = build_app(state);

        // Health endpoints should work without auth even when keys are configured.
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
    }

    // -- 404 test --

    #[tokio::test]
    async fn test_unknown_route_returns_404() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/unknown/path")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // -- Upstream error pass-through test --

    #[tokio::test]
    async fn test_upstream_error_status_passed_through() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/verify"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "bad proof data"
            })))
            .mount(&mock_server)
            .await;

        let state = test_state(
            &mock_server.uri(),
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/verify")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "bad proof data");
    }

    // -- Backend unreachable returns 502 --

    #[tokio::test]
    async fn test_unreachable_backend_returns_502() {
        let state = test_state(
            "http://127.0.0.1:19990",
            "http://127.0.0.1:19991",
            "http://127.0.0.1:19992",
            vec![],
        );
        let app = build_app(state);

        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method(http::Method::POST)
                    .uri("/prove")
                    .header("content-type", "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    // -- Property tests --

    /// The route table of the module documentation (`//! # Routes`), with
    /// the service names it uses.
    const DOCUMENTED_ROUTES: [(&str, &str); 8] = [
        ("/v1/prove", "proof-generator"),
        ("/v1/models", "proof-generator"),
        ("/v1/jobs", "proof-generator"),
        ("/v1/proofs", "proof-registry"),
        ("/v1/stats", "proof-registry"),
        ("/v1/transparency", "proof-registry"),
        ("/v1/verify", "verifier-api"),
        ("/v1/circuits", "verifier-api"),
    ];

    /// The backend key `route_to_backend` returns for a documented service.
    fn backend_of(service: &str) -> &'static str {
        match service {
            "proof-generator" => "generator",
            "proof-registry" => "registry",
            "verifier-api" => "verifier",
            other => panic!("no backend for {other}"),
        }
    }

    #[test]
    fn test_route_to_backend_known_paths() {
        for (path, expected) in [
            ("/v1/prove", Some("generator")),
            ("/v1/prove/batch", Some("generator")),
            ("/prove/async", Some("generator")),
            ("/v1/models/abc", Some("generator")),
            ("/v1/jobs", Some("generator")),
            ("/jobs/42", Some("generator")),
            ("/v1/proofs/0xabc", Some("registry")),
            ("/proofs", Some("registry")),
            ("/v1/stats", Some("registry")),
            ("/v1/transparency/root", Some("registry")),
            ("/transparency", Some("registry")),
            ("/v1/verify", Some("verifier")),
            ("/v1/circuits/xgboost", Some("verifier")),
            ("/circuits", Some("verifier")),
            ("/", None),
            ("/v1", None),
            ("/v1/", None),
            ("/health", None),
            ("/health/verifier", None),
            ("/v2/prove", None),
            ("/prover", None),
            ("/proof", None),
            ("/Proofs", None),
            ("/v1/unknown/prove", None),
            ("/status", None),
            ("/metrics", None),
            ("/docs", None),
            ("/admin/usage", None),
            ("/v1/webhooks", None),
            ("/v1/usage", None),
            ("/v1/proof", None),
            ("/v1/job", None),
        ] {
            assert_eq!(route_to_backend(path), expected, "{path}");
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use sha2::{Digest, Sha256};

        const KEY: &str = "secret-key-1";

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        /// Paths that are not health or docs endpoints.
        fn protected_path() -> impl Strategy<Value = String> {
            let prefix = prop::sample::select(vec![
                "/admin/",
                "/admin/usage",
                "/v1/prove",
                "/v1/proofs/",
                "/v1/verify",
                "/v1/webhooks",
                "/v1/jobs/",
                "/transparency/",
                "/",
            ]);
            (prefix, "[a-z0-9_-]{0,12}")
                .prop_map(|(p, rest)| format!("{p}{rest}"))
                .prop_filter("health and docs are public", |p| {
                    p != "/health" && p != "/docs"
                })
        }

        /// Authorization values that do not carry the configured key.
        fn bad_authorization() -> impl Strategy<Value = Option<String>> {
            prop_oneof![
                Just(None),
                "[ -~]{0,40}".prop_map(Some),
                "[A-Za-z0-9-]{1,20}".prop_map(|k| Some(format!("Bearer {k}x"))),
                Just(Some(KEY.to_string())),
                Just(Some(format!("bearer {KEY}"))),
            ]
            .prop_filter("must not be the valid header", |v| {
                v.as_deref() != Some(&format!("Bearer {KEY}"))
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// With API keys configured, a request to any path other than the
            /// health and docs endpoints that does not carry a valid key is
            /// refused, and leaves no usage record.
            #[test]
            fn prop_requests_without_a_valid_key_are_refused_and_not_metered(
                path in protected_path(),
                method in prop::sample::select(vec![http::Method::GET, http::Method::POST, http::Method::DELETE]),
                auth in bad_authorization(),
            ) {
                let state = test_state(
                    "http://127.0.0.1:19990",
                    "http://127.0.0.1:19991",
                    "http://127.0.0.1:19992",
                    vec![KEY.to_string()],
                );
                let (status, records) = runtime().block_on(async {
                    let mut req = HttpRequest::builder().method(method).uri(&path);
                    if let Some(value) = &auth {
                        req = req.header("Authorization", value);
                    }
                    let resp = build_app(state.clone())
                        .oneshot(req.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    (resp.status(), state.metering.query(None, None, None).await)
                });
                prop_assert_eq!(status, StatusCode::UNAUTHORIZED, "{} {:?}", path, auth);
                prop_assert!(records.is_empty(), "{} {:?}: {:?}", path, auth, records);
            }

            /// `/admin/usage` names each tenant by the fingerprint of its key
            /// and never shows a key; every request of a key is counted under
            /// that one fingerprint.
            #[test]
            fn prop_usage_names_tenants_by_fingerprint_only(
                keys in prop::collection::btree_set("[A-Za-z0-9_-]{8,32}", 1..4),
                counts in prop::collection::vec(1u64..4, 3),
            ) {
                let keys: Vec<String> = keys.into_iter().collect();
                let state = test_state(
                    "http://127.0.0.1:19990",
                    "http://127.0.0.1:19991",
                    "http://127.0.0.1:19992",
                    keys.clone(),
                );
                let call = |key: &str| {
                    let req = HttpRequest::builder()
                        .uri("/admin/usage")
                        .header("Authorization", format!("Bearer {key}"))
                        .body(Body::empty())
                        .unwrap();
                    build_app(state.clone()).oneshot(req)
                };
                let body = runtime().block_on(async {
                    for (key, n) in keys.iter().zip(&counts) {
                        for _ in 0..*n {
                            assert_eq!(call(key).await.unwrap().status(), StatusCode::OK);
                        }
                    }
                    let resp = call(&keys[0]).await.unwrap();
                    let body = resp.into_body().collect().await.unwrap().to_bytes();
                    String::from_utf8(body.to_vec()).unwrap()
                });

                for key in &keys {
                    prop_assert!(!body.contains(key.as_str()), "key {} in {}", key, body);
                }
                let usage: metering::UsageResponse = serde_json::from_str(&body).unwrap();
                let mut seen: HashMap<String, u64> = HashMap::new();
                for r in &usage.records {
                    *seen.entry(r.tenant_id.clone()).or_default() += r.total_requests;
                }
                let expected: HashMap<String, u64> = keys
                    .iter()
                    .zip(&counts)
                    .map(|(k, n)| (hex::encode(&Sha256::digest(k.as_bytes())[..8]), *n))
                    .collect();
                prop_assert_eq!(seen, expected);
            }

            /// Every prefix in the route table of the module documentation
            /// goes to the backend that table names, with or without `/v1`
            /// and whatever follows the prefix.
            #[test]
            fn prop_documented_routes_go_to_their_backend(
                route in prop::sample::select(DOCUMENTED_ROUTES.to_vec()),
                rest in prop::collection::vec("[A-Za-z0-9._-]{1,10}", 0..4),
                v1 in any::<bool>(),
            ) {
                let (prefix, service) = route;
                let mut path = if v1 { prefix.to_string() } else { prefix["/v1".len()..].to_string() };
                for part in &rest {
                    path.push('/');
                    path.push_str(part);
                }
                prop_assert_eq!(route_to_backend(&path), Some(backend_of(service)), "{}", path);
            }

            /// A path whose first segment (after an optional `/v1`) is not a
            /// documented prefix has no backend: random segments, and near
            /// misses of documented ones (a letter added, dropped or upper
            /// cased).
            #[test]
            fn prop_undocumented_first_segments_have_no_backend(
                segment in prop_oneof![
                    "[a-z]{1,12}",
                    (prop::sample::select(DOCUMENTED_ROUTES.to_vec()), "[a-z]", 0usize..3).prop_map(
                        |((prefix, _), letter, how)| {
                            let seg = &prefix["/v1/".len()..];
                            match how {
                                0 => format!("{seg}{letter}"),
                                1 => seg[..seg.len() - 1].to_string(),
                                _ => seg.to_uppercase(),
                            }
                        }
                    ),
                ],
                rest in prop::collection::vec("[A-Za-z0-9._-]{1,10}", 0..3),
                v1 in any::<bool>(),
            ) {
                let documented: Vec<&str> =
                    DOCUMENTED_ROUTES.iter().map(|(p, _)| &p["/v1/".len()..]).collect();
                // "/v1" is the version prefix, not a first segment.
                prop_assume!(!documented.contains(&segment.as_str()) && segment != "v1");
                let mut path = if v1 { format!("/v1/{segment}") } else { format!("/{segment}") };
                for part in &rest {
                    path.push('/');
                    path.push_str(part);
                }
                prop_assert_eq!(route_to_backend(&path), None, "{}", path);
            }
        }
    }
}
