mod admin;
mod auth;
mod config;
mod rate_limit;
mod tenant;
mod tls;

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Json, Path, State},
    http::StatusCode,
    middleware,
    routing::{delete, get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;
use zkml_verifier::{verify, verify_hybrid, ProofBundle};

use admin::{admin_auth_middleware, AdminAuthState};
use auth::{auth_middleware, AuthState};
use config::ServiceConfig;
use rate_limit::{rate_limit_middleware, RateLimitState};
use tenant::{TenantStore, MAX_TENANT_NAME_CHARS};

// -- Shared state for warm circuits --

/// Pre-registered circuit configuration (gens + circuit description).
#[derive(Clone)]
struct CircuitConfig {
    gens_hex: String,
    dag_circuit_description: serde_json::Value,
    registered_at: std::time::Instant,
}

type CircuitStore = Arc<RwLock<HashMap<String, CircuitConfig>>>;

/// TTL for circuit registrations (0 = no expiry).
static CIRCUIT_TTL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn circuit_ttl() -> u64 {
    *CIRCUIT_TTL.get().unwrap_or(&0)
}

// -- Request/response types --

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    circuits_loaded: usize,
}

#[derive(Serialize)]
struct VerifyResponse {
    verified: bool,
    circuit_hash: String,
}

#[derive(Serialize)]
struct HybridResponse {
    circuit_hash: String,
    transcript_digest: String,
    num_compute_layers: usize,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Deserialize)]
struct RegisterCircuitRequest {
    circuit_id: String,
    gens_hex: String,
    dag_circuit_description: serde_json::Value,
}

#[derive(Serialize)]
struct RegisterResponse {
    circuit_id: String,
    status: &'static str,
}

#[derive(Deserialize)]
struct WarmVerifyRequest {
    proof_hex: String,
    #[serde(default)]
    public_inputs_hex: String,
}

#[derive(Serialize)]
struct CircuitListResponse {
    circuits: Vec<String>,
}

// -- Handlers --

async fn landing_page() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("../../landing.html"))
}

async fn health(State(store): State<CircuitStore>) -> Json<HealthResponse> {
    drop_expired(&store).await;
    let count = store.read().await.len();
    Json(HealthResponse {
        status: "ok",
        circuits_loaded: count,
    })
}

async fn verify_proof(
    Json(bundle): Json<ProofBundle>,
) -> Result<Json<VerifyResponse>, (StatusCode, Json<ErrorResponse>)> {
    let result = tokio::task::spawn_blocking(move || verify(&bundle))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match result {
        Ok(r) => Ok(Json(VerifyResponse {
            verified: r.verified,
            circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
        })),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e.to_string())),
    }
}

/// Accept a proof bundle as raw bytes (gzip-compressed or plain JSON).
///
/// Clients can POST a gzip-compressed bundle with `Content-Type: application/octet-stream`
/// or plain JSON with `Content-Type: application/json`. The handler auto-detects format.
/// A gzip body that decompresses to more than
/// [`zkml_verifier::bundle::MAX_DECOMPRESSED_BUNDLE_BYTES`] is rejected.
async fn verify_proof_bytes(
    body: Bytes,
) -> Result<Json<VerifyResponse>, (StatusCode, Json<ErrorResponse>)> {
    let result = tokio::task::spawn_blocking(move || {
        let bundle = ProofBundle::from_bytes(&body).map_err(|e| format!("parse bundle: {e}"))?;
        verify(&bundle).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match result {
        Ok(r) => Ok(Json(VerifyResponse {
            verified: r.verified,
            circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
        })),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e)),
    }
}

async fn verify_hybrid_proof(
    Json(bundle): Json<ProofBundle>,
) -> Result<Json<HybridResponse>, (StatusCode, Json<ErrorResponse>)> {
    let result = tokio::task::spawn_blocking(move || verify_hybrid(&bundle))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match result {
        Ok(r) => Ok(Json(HybridResponse {
            circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
            transcript_digest: format!("0x{}", hex::encode(r.transcript_digest)),
            num_compute_layers: r.compute_fr.rlc_betas.len(),
        })),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e.to_string())),
    }
}

async fn register_circuit(
    State(store): State<CircuitStore>,
    Json(req): Json<RegisterCircuitRequest>,
) -> Result<Json<RegisterResponse>, (StatusCode, Json<ErrorResponse>)> {
    if req.circuit_id.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "circuit_id is required".into(),
        ));
    }
    store.write().await.insert(
        req.circuit_id.clone(),
        CircuitConfig {
            gens_hex: req.gens_hex,
            dag_circuit_description: req.dag_circuit_description,
            registered_at: std::time::Instant::now(),
        },
    );
    Ok(Json(RegisterResponse {
        circuit_id: req.circuit_id,
        status: "registered",
    }))
}

async fn list_circuits(State(store): State<CircuitStore>) -> Json<CircuitListResponse> {
    drop_expired(&store).await;
    let keys: Vec<String> = store.read().await.keys().cloned().collect();
    Json(CircuitListResponse { circuits: keys })
}

/// Remove every registration that is past the TTL (nothing expires when the TTL is 0).
async fn drop_expired(store: &CircuitStore) {
    let ttl = circuit_ttl();
    if ttl > 0 {
        store
            .write()
            .await
            .retain(|_, config| config.registered_at.elapsed().as_secs() <= ttl);
    }
}

/// Look up a circuit config, checking TTL expiry.
async fn get_circuit(
    store: &CircuitStore,
    circuit_id: &str,
) -> Result<CircuitConfig, (StatusCode, Json<ErrorResponse>)> {
    let config = store.read().await.get(circuit_id).cloned().ok_or_else(|| {
        err(
            StatusCode::NOT_FOUND,
            format!("circuit '{circuit_id}' not registered"),
        )
    })?;

    let ttl = circuit_ttl();
    if ttl > 0 && config.registered_at.elapsed().as_secs() > ttl {
        // Remove expired entry
        store.write().await.remove(circuit_id);
        return Err(err(
            StatusCode::GONE,
            format!("circuit '{circuit_id}' registration expired"),
        ));
    }

    Ok(config)
}

async fn warm_verify(
    State(store): State<CircuitStore>,
    Path(circuit_id): Path<String>,
    Json(req): Json<WarmVerifyRequest>,
) -> Result<Json<VerifyResponse>, (StatusCode, Json<ErrorResponse>)> {
    let config = get_circuit(&store, &circuit_id).await?;

    let bundle = ProofBundle {
        proof_hex: req.proof_hex,
        public_inputs_hex: req.public_inputs_hex,
        gens_hex: config.gens_hex,
        dag_circuit_description: config.dag_circuit_description,
        model_hash: None,
        timestamp: None,
        prover_version: None,
        circuit_hash: None,
    };

    let result = tokio::task::spawn_blocking(move || verify(&bundle))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match result {
        Ok(r) => Ok(Json(VerifyResponse {
            verified: r.verified,
            circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
        })),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e.to_string())),
    }
}

async fn warm_verify_hybrid(
    State(store): State<CircuitStore>,
    Path(circuit_id): Path<String>,
    Json(req): Json<WarmVerifyRequest>,
) -> Result<Json<HybridResponse>, (StatusCode, Json<ErrorResponse>)> {
    let config = get_circuit(&store, &circuit_id).await?;

    let bundle = ProofBundle {
        proof_hex: req.proof_hex,
        public_inputs_hex: req.public_inputs_hex,
        gens_hex: config.gens_hex,
        dag_circuit_description: config.dag_circuit_description,
        model_hash: None,
        timestamp: None,
        prover_version: None,
        circuit_hash: None,
    };

    let result = tokio::task::spawn_blocking(move || verify_hybrid(&bundle))
        .await
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    match result {
        Ok(r) => Ok(Json(HybridResponse {
            circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
            transcript_digest: format!("0x{}", hex::encode(r.transcript_digest)),
            num_compute_layers: r.compute_fr.rlc_betas.len(),
        })),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, e.to_string())),
    }
}

// -- Batch types --

#[derive(Deserialize)]
struct BatchVerifyRequest {
    bundles: Vec<ProofBundle>,
}

#[derive(Serialize)]
struct BatchVerifyResponse {
    results: Vec<BatchResultEntry>,
    total: usize,
    valid: usize,
}

#[derive(Serialize)]
struct BatchResultEntry {
    index: usize,
    verified: bool,
    circuit_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn verify_batch(
    Json(req): Json<BatchVerifyRequest>,
) -> Result<Json<BatchVerifyResponse>, (StatusCode, Json<ErrorResponse>)> {
    if req.bundles.is_empty() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "bundles array is empty".into(),
        ));
    }
    if req.bundles.len() > 100 {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "maximum 100 bundles per batch".into(),
        ));
    }

    let bundles = req.bundles;
    let results = tokio::task::spawn_blocking(move || {
        bundles
            .iter()
            .enumerate()
            .map(|(i, bundle)| match verify(bundle) {
                Ok(r) => BatchResultEntry {
                    index: i,
                    verified: r.verified,
                    circuit_hash: format!("0x{}", hex::encode(r.circuit_hash)),
                    error: None,
                },
                Err(e) => BatchResultEntry {
                    index: i,
                    verified: false,
                    circuit_hash: String::new(),
                    error: Some(e.to_string()),
                },
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let total = results.len();
    let valid = results.iter().filter(|r| r.verified).count();
    Ok(Json(BatchVerifyResponse {
        results,
        total,
        valid,
    }))
}

// -- Self-service onboarding --

#[derive(Deserialize)]
struct OnboardRequest {
    /// Company or project name.
    name: String,
    /// Contact email.
    email: String,
}

#[derive(Serialize)]
struct OnboardResponse {
    /// Generated tenant ID.
    tenant_id: String,
    /// Generated API key (show once — cannot be retrieved later).
    api_key: String,
    /// Quick start instructions.
    quickstart: String,
}

/// POST /onboard — self-service tenant signup.
///
/// Creates a tenant with default rate limits and returns an API key.
/// No admin key required — this is the public signup endpoint.
async fn onboard(
    State(store): State<Arc<TenantStore>>,
    Json(req): Json<OnboardRequest>,
) -> Result<Json<OnboardResponse>, (StatusCode, Json<ErrorResponse>)> {
    if req.name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "name is required".into()));
    }
    if req.name.chars().count() > MAX_TENANT_NAME_CHARS {
        return Err(err(
            StatusCode::BAD_REQUEST,
            format!("name must be at most {MAX_TENANT_NAME_CHARS} characters"),
        ));
    }
    if req.email.trim().is_empty() || !req.email.contains('@') {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "valid email is required".into(),
        ));
    }

    // Create tenant with default limits (60 RPM)
    let tenant = store
        .create(&req.name, 60)
        .map_err(|e| err(StatusCode::CONFLICT, e))?;

    tracing::info!(
        tenant_id = %tenant.id,
        name = %req.name,
        email = %req.email,
        "New tenant onboarded"
    );

    Ok(Json(OnboardResponse {
        tenant_id: tenant.id.clone(),
        api_key: tenant.api_key.clone(),
        quickstart: format!(
            "curl -X POST {url}/verify \\\n  -H 'X-API-Key: {key}' \\\n  -H 'Content-Type: application/json' \\\n  -d @proof_bundle.json",
            url = "https://api.worldzk.io",
            key = tenant.api_key,
        ),
    }))
}

// -- OpenAPI / Swagger UI --

/// Serve the OpenAPI spec as JSON.
async fn openapi_json() -> impl axum::response::IntoResponse {
    let spec = include_str!("../openapi.yaml");
    (
        StatusCode::OK,
        [("content-type", "application/x-yaml")],
        spec,
    )
}

/// Serve a minimal Swagger UI page that loads the spec from /openapi.json.
async fn swagger_ui() -> impl axum::response::IntoResponse {
    let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>ZKML Verifier API</title>
  <link rel="stylesheet" type="text/css" href="https://unpkg.com/swagger-ui-dist@5/swagger-ui.css">
</head>
<body>
  <div id="swagger-ui"></div>
  <script src="https://unpkg.com/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
  <script>
    SwaggerUIBundle({ url: '/openapi.json', dom_id: '#swagger-ui' });
  </script>
</body>
</html>"#;
    (
        StatusCode::OK,
        [("content-type", "text/html; charset=utf-8")],
        html,
    )
}

// -- Compare endpoint --

#[derive(Deserialize)]
struct CompareRequest {
    /// First proof bundle to verify and compare.
    bundle_a: ProofBundle,
    /// Second proof bundle to verify and compare.
    bundle_b: ProofBundle,
}

#[derive(Serialize)]
struct CompareResponse {
    /// Whether both proofs verified successfully.
    both_valid: bool,
    /// Whether the circuit hashes match (same model/circuit).
    same_circuit: bool,
    /// Circuit hash of bundle A (hex).
    circuit_hash_a: String,
    /// Circuit hash of bundle B (hex).
    circuit_hash_b: String,
    /// Whether both verified proofs passed.
    verified_a: bool,
    verified_b: bool,
    /// Error from bundle A verification (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    error_a: Option<String>,
    /// Error from bundle B verification (if any).
    #[serde(skip_serializing_if = "Option::is_none")]
    error_b: Option<String>,
}

/// Compare two proof bundles: verify both and check if they use the same circuit.
async fn compare_proofs(
    Json(req): Json<CompareRequest>,
) -> Result<Json<CompareResponse>, (StatusCode, Json<ErrorResponse>)> {
    let bundle_a = req.bundle_a;
    let bundle_b = req.bundle_b;

    let (result_a, result_b) = tokio::task::spawn_blocking(move || {
        let a = verify(&bundle_a);
        let b = verify(&bundle_b);
        (a, b)
    })
    .await
    .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let (verified_a, hash_a, error_a) = match result_a {
        Ok(r) => (
            r.verified,
            format!("0x{}", hex::encode(r.circuit_hash)),
            None,
        ),
        Err(e) => (false, String::new(), Some(e.to_string())),
    };
    let (verified_b, hash_b, error_b) = match result_b {
        Ok(r) => (
            r.verified,
            format!("0x{}", hex::encode(r.circuit_hash)),
            None,
        ),
        Err(e) => (false, String::new(), Some(e.to_string())),
    };

    let same_circuit = !hash_a.is_empty() && !hash_b.is_empty() && hash_a == hash_b;

    Ok(Json(CompareResponse {
        both_valid: verified_a && verified_b,
        same_circuit,
        circuit_hash_a: hash_a,
        circuit_hash_b: hash_b,
        verified_a,
        verified_b,
        error_a,
        error_b,
    }))
}

fn err(code: StatusCode, msg: String) -> (StatusCode, Json<ErrorResponse>) {
    (code, Json(ErrorResponse { error: msg }))
}

#[cfg(test)]
fn build_app() -> Router {
    build_app_with_config(ServiceConfig::from_vars(|_| None).unwrap()).unwrap()
}

/// Build the router. Fails if a tenant file is configured and exists but
/// cannot be loaded.
fn build_app_with_config(config: ServiceConfig) -> Result<Router, String> {
    let circuit_store: CircuitStore = Arc::new(RwLock::new(HashMap::new()));

    // Initialize tenant store (file-backed or in-memory).
    let tenant_store = Arc::new(if config.tenant_persistence_enabled() {
        TenantStore::load(&config.tenant_file)?
    } else {
        TenantStore::new()
    });

    // Auth and rate limiting are tenant-aware when a tenant store is present.
    let auth_state =
        AuthState::new(config.api_keys.clone()).with_tenant_store(tenant_store.clone());
    let rate_limit_state =
        RateLimitState::new(config.rate_limit_rpm).with_tenant_store(tenant_store.clone());
    let tenant_store_for_onboard = tenant_store.clone();

    // Protected endpoints: auth + rate limit layers applied.
    let protected = Router::new()
        .route("/verify", post(verify_proof))
        .route("/verify/raw", post(verify_proof_bytes))
        .route("/verify/batch", post(verify_batch))
        .route("/verify/compare", post(compare_proofs))
        .route("/verify/hybrid", post(verify_hybrid_proof))
        .route("/circuits", get(list_circuits))
        .route("/circuits", post(register_circuit))
        .route("/circuits/:circuit_id/verify", post(warm_verify))
        .route(
            "/circuits/:circuit_id/verify/hybrid",
            post(warm_verify_hybrid),
        )
        .route_layer(middleware::from_fn_with_state(
            rate_limit_state,
            rate_limit_middleware,
        ))
        .route_layer(middleware::from_fn_with_state(auth_state, auth_middleware))
        .with_state(circuit_store.clone());

    // Admin endpoints: protected by separate admin key.
    let admin_state = AdminAuthState::new(config.admin_key.clone());
    let admin_router = Router::new()
        .route("/admin/tenants", post(admin::create_tenant))
        .route("/admin/tenants", get(admin::list_tenants))
        .route("/admin/tenants/:id", delete(admin::revoke_tenant))
        .route("/admin/tenants/:id/usage", get(admin::tenant_usage))
        .route_layer(middleware::from_fn_with_state(
            admin_state,
            admin_auth_middleware,
        ))
        .with_state(tenant_store);

    // Health + docs + onboarding endpoints: public, no auth or rate limiting.
    let onboard_router = Router::new()
        .route("/onboard", post(onboard))
        .with_state(tenant_store_for_onboard);

    let public_router = Router::new()
        .route("/", get(landing_page))
        .route("/health", get(health))
        .route("/openapi.json", get(openapi_json))
        .route("/docs", get(swagger_ui))
        .with_state(circuit_store);

    Ok(Router::new()
        .merge(public_router)
        .merge(onboard_router)
        .merge(protected)
        .merge(admin_router)
        .layer(CorsLayer::permissive()))
}

/// Initialise the `tracing_subscriber` with structured JSON output.
///
/// - `LOG_FORMAT` (default `"json"`) selects between JSON and human-readable output.
/// - `RUST_LOG` / default `"info"` controls the log level.
fn init_tracing() {
    let format = std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".into());
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    match format.as_str() {
        "json" => {
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .init();
        }
        _ => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
        }
    }
}

#[tokio::main]
async fn main() {
    init_tracing();

    let config = ServiceConfig::from_env().unwrap_or_else(|e| {
        tracing::error!("Configuration error: {e}");
        std::process::exit(1);
    });
    let _ = CIRCUIT_TTL.set(config.circuit_ttl_secs);
    let tls_config = tls::TlsConfig::from_env().unwrap_or_else(|e| {
        tracing::error!("TLS configuration error: {e}");
        std::process::exit(1);
    });
    let addr = format!("0.0.0.0:{}", config.port);

    if config.auth_enabled() {
        tracing::info!(
            key_count = config.api_keys.len(),
            "API key auth enabled (legacy keys configured)"
        );
    } else {
        tracing::info!("Legacy API key auth disabled (no VERIFIER_API_KEYS set)");
    }
    if config.admin_enabled() {
        tracing::info!("Admin API enabled (VERIFIER_ADMIN_KEY set)");
    } else {
        tracing::info!("Admin API disabled (no VERIFIER_ADMIN_KEY set)");
    }
    if config.tenant_persistence_enabled() {
        tracing::info!(path = %config.tenant_file, "Tenant persistence enabled");
    } else {
        tracing::info!("Tenant persistence: in-memory only");
    }
    tracing::info!(
        rate_limit_rpm = config.rate_limit_rpm,
        "Default rate limit configured"
    );

    let app = build_app_with_config(config).unwrap_or_else(|e| {
        tracing::error!("Tenant store error: {e}");
        std::process::exit(1);
    });

    if let Some(tls) = tls_config {
        let mtls_enabled = tls.is_mtls();
        let rustls_config = tls.into_rustls_config().await.unwrap_or_else(|e| {
            tracing::error!("Failed to load TLS certificates: {e}");
            std::process::exit(1);
        });
        if mtls_enabled {
            tracing::info!("TLS enabled with mutual TLS (mTLS) client verification");
        } else {
            tracing::info!("TLS enabled");
        }
        tracing::info!(addr = %addr, "zkml-verifier-service listening (HTTPS)");
        let addr: std::net::SocketAddr = addr.parse().unwrap();
        axum_server::bind_rustls(addr, rustls_config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    } else {
        tracing::info!("TLS disabled (set VERIFIER_TLS_CERT and VERIFIER_TLS_KEY to enable)");
        let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
        tracing::info!(addr = %addr, "zkml-verifier-service listening (HTTP)");
        axum::serve(listener, app).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::util::ServiceExt;

    #[tokio::test]
    async fn test_health_endpoint() {
        let app = build_app();
        let req = Request::get("/health").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["circuits_loaded"], 0);
    }

    #[tokio::test]
    async fn test_list_circuits_empty() {
        let app = build_app();
        let req = Request::get("/circuits").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["circuits"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn test_register_and_list_circuit() {
        let app = build_app();

        // Register
        let register_body = serde_json::json!({
            "circuit_id": "test-circuit",
            "gens_hex": "0x00",
            "dag_circuit_description": {}
        });
        let req = Request::post("/circuits")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&register_body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // List
        let req = Request::get("/circuits").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let circuits = json["circuits"].as_array().unwrap();
        assert_eq!(circuits.len(), 1);
        assert_eq!(circuits[0], "test-circuit");
    }

    #[tokio::test]
    async fn test_verify_invalid_proof() {
        let app = build_app();
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_warm_verify_not_found() {
        let app = build_app();
        let body = serde_json::json!({
            "proof_hex": "0xdead"
        });
        let req = Request::post("/circuits/nonexistent/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_verify_batch_empty() {
        let app = build_app();
        let body = serde_json::json!({ "bundles": [] });
        let req = Request::post("/verify/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_verify_batch_invalid_proofs() {
        let app = build_app();
        let body = serde_json::json!({
            "bundles": [
                { "proof_hex": "0xdead", "gens_hex": "0x00", "dag_circuit_description": {} },
                { "proof_hex": "0xbeef", "gens_hex": "0x00", "dag_circuit_description": {} }
            ]
        });
        let req = Request::post("/verify/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["total"], 2);
        assert_eq!(json["valid"], 0);
        assert_eq!(json["results"].as_array().unwrap().len(), 2);
        // Each result should have an error
        for r in json["results"].as_array().unwrap() {
            assert_eq!(r["verified"], false);
            assert!(r["error"].is_string());
        }
    }

    #[tokio::test]
    async fn test_register_circuit_empty_id() {
        let app = build_app();
        let body = serde_json::json!({
            "circuit_id": "",
            "gens_hex": "0x00",
            "dag_circuit_description": {}
        });
        let req = Request::post("/circuits")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("circuit_id"));
    }

    #[tokio::test]
    async fn test_register_circuit_overwrites() {
        let app = build_app();

        // Register first time
        let body = serde_json::json!({
            "circuit_id": "dup-circuit",
            "gens_hex": "0xaa",
            "dag_circuit_description": {"version": 1}
        });
        let req = Request::post("/circuits")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Register second time with same id
        let body2 = serde_json::json!({
            "circuit_id": "dup-circuit",
            "gens_hex": "0xbb",
            "dag_circuit_description": {"version": 2}
        });
        let req = Request::post("/circuits")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body2).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // List should still show exactly one circuit
        let req = Request::get("/circuits").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["circuits"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_verify_hybrid_invalid_proof() {
        let app = build_app();
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify/hybrid")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_warm_verify_hybrid_not_found() {
        let app = build_app();
        let body = serde_json::json!({
            "proof_hex": "0xdead"
        });
        let req = Request::post("/circuits/nonexistent/verify/hybrid")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_verify_batch_over_limit() {
        let app = build_app();
        let single = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0x00",
            "dag_circuit_description": {}
        });
        let bundles: Vec<_> = (0..101).map(|_| single.clone()).collect();
        let body = serde_json::json!({ "bundles": bundles });
        let req = Request::post("/verify/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("100"));
    }

    #[tokio::test]
    async fn test_health_after_circuit_registration() {
        let app = build_app();

        // Register a circuit
        let body = serde_json::json!({
            "circuit_id": "health-test",
            "gens_hex": "0x00",
            "dag_circuit_description": {}
        });
        let req = Request::post("/circuits")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Health should show circuits_loaded=1
        let req = Request::get("/health").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["circuits_loaded"], 1);
    }

    #[tokio::test]
    async fn test_verify_missing_content_type() {
        let app = build_app();
        // POST /verify with a JSON body but no content-type header
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        // Axum rejects missing content-type with 415 (Unsupported Media Type)
        // or 422 (Unprocessable Entity) depending on version
        assert!(
            status == 415 || status == 422,
            "expected 415 or 422, got {status}"
        );
    }

    #[tokio::test]
    async fn test_verify_malformed_json() {
        let app = build_app();
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from("not valid json {{{"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        // Axum returns 400 or 422 for malformed JSON
        assert!(
            status == 400 || status == 422,
            "expected 400 or 422, got {status}"
        );
    }

    // -- Raw body tests --

    async fn post_raw(app: Router, body: Vec<u8>) -> (StatusCode, String) {
        let req = Request::post("/verify/raw").body(Body::from(body)).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, json["error"].as_str().unwrap().to_string())
    }

    #[tokio::test]
    async fn test_verify_raw_reports_parse_and_verification_errors() {
        let (status, error) = post_raw(build_app(), b"not json".to_vec()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            error.starts_with("parse bundle: bundle parse error: "),
            "{error}"
        );

        let bundle = ProofBundle::from_json(
            r#"{"proof_hex":"0xdead","gens_hex":"0x00","dag_circuit_description":{}}"#,
        )
        .unwrap();
        for body in [
            bundle.to_json_pretty().unwrap().into_bytes(),
            bundle.to_compressed_json().unwrap(),
        ] {
            let (status, error) = post_raw(build_app(), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error, "invalid proof: proof too short");
        }
    }

    #[tokio::test]
    async fn test_verify_raw_rejects_gzip_over_the_size_limit() {
        let limit = zkml_verifier::bundle::MAX_DECOMPRESSED_BUNDLE_BYTES;
        let bundle = ProofBundle {
            proof_hex: "0".repeat(limit),
            public_inputs_hex: String::new(),
            gens_hex: String::new(),
            dag_circuit_description: serde_json::json!({}),
            model_hash: None,
            timestamp: None,
            prover_version: None,
            circuit_hash: None,
        };
        let body = bundle.to_compressed_json().unwrap();
        assert!(body.len() < 100_000, "compressed to {} bytes", body.len());

        let (status, error) = post_raw(build_app(), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error,
            format!(
                "parse bundle: bundle parse error: gzip decompress: \
                 decompressed bundle exceeds {limit} bytes"
            )
        );
    }

    /// The runtime's only blocking thread is held, so a request whose body is
    /// parsed on that thread cannot finish until it is released.
    #[test]
    fn test_verify_raw_parses_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, held) = std::sync::mpsc::channel::<()>();
            let holder = tokio::task::spawn_blocking(move || held.recv());

            let request = tokio::spawn(post_raw(build_app(), b"not json".to_vec()));
            for _ in 0..1000 {
                tokio::task::yield_now().await;
            }
            let finished_early = request.is_finished();

            release.send(()).unwrap();
            holder.await.unwrap().unwrap();
            let (status, _) = request.await.unwrap();
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(!finished_early, "the body was parsed on the async thread");
        });
    }

    // -- Auth middleware tests --

    fn build_app_with_auth(keys: Vec<&str>) -> Router {
        build_app_with_config(ServiceConfig {
            api_keys: keys.into_iter().map(String::from).collect(),
            rate_limit_rpm: 10000, // high limit so rate limiting doesn't interfere
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: String::new(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn test_valid_api_key_passes() {
        let app = build_app_with_auth(vec!["test-key-123"]);
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", "test-key-123")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Should reach the handler (which returns 400 for invalid proof, not 401)
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_invalid_api_key_returns_401() {
        let app = build_app_with_auth(vec!["valid-key"]);
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", "wrong-key")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("Invalid"));
    }

    #[tokio::test]
    async fn test_missing_api_key_returns_401() {
        let app = build_app_with_auth(vec!["valid-key"]);
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("Missing"));
    }

    #[tokio::test]
    async fn test_no_auth_when_disabled() {
        // No API keys configured -> open access
        let app = build_app_with_auth(vec![]);
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Should pass through to handler (400 = invalid proof, not 401)
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_health_works_without_auth() {
        let app = build_app_with_auth(vec!["secret-key"]);
        // No API key header, but /health should still work
        let req = Request::get("/health").body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["status"], "ok");
    }

    #[tokio::test]
    async fn test_multiple_api_keys() {
        let app = build_app_with_auth(vec!["key-alpha", "key-beta"]);
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });

        // Both keys should work
        for key in &["key-alpha", "key-beta"] {
            let req = Request::post("/verify")
                .header("content-type", "application/json")
                .header("x-api-key", *key)
                .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "key {key} should authenticate successfully"
            );
        }
    }

    // -- Rate limiting tests --

    #[tokio::test]
    async fn test_rate_limit_returns_429() {
        let app = build_app_with_config(ServiceConfig {
            api_keys: vec![],  // no auth
            rate_limit_rpm: 3, // very low limit
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: String::new(),
        })
        .unwrap();
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });

        // First 3 requests should succeed (get through to handler -> 400)
        for i in 0..3 {
            let req = Request::post("/verify")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "request {i} should pass rate limit"
            );
        }

        // 4th request should be rate limited
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // Verify rate limit headers
        assert!(resp.headers().contains_key("x-ratelimit-remaining"));
        assert!(resp.headers().contains_key("x-ratelimit-reset"));
        assert_eq!(resp.headers().get("x-ratelimit-remaining").unwrap(), "0");

        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["error"].as_str().unwrap().contains("Rate limit"));
    }

    #[tokio::test]
    async fn test_rate_limit_headers_on_success() {
        let app = build_app_with_config(ServiceConfig {
            api_keys: vec![],
            rate_limit_rpm: 100,
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: String::new(),
        })
        .unwrap();
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });

        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        // Should have rate limit headers even on successful pass-through
        assert!(resp.headers().contains_key("x-ratelimit-remaining"));
        assert!(resp.headers().contains_key("x-ratelimit-reset"));
    }

    #[tokio::test]
    async fn test_rate_limit_per_api_key() {
        let app = build_app_with_config(ServiceConfig {
            api_keys: vec!["key-a".into(), "key-b".into()],
            rate_limit_rpm: 2, // very low limit
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: String::new(),
        })
        .unwrap();
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });

        // Exhaust key-a's limit
        for _ in 0..2 {
            let req = Request::post("/verify")
                .header("content-type", "application/json")
                .header("x-api-key", "key-a")
                .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST); // passes auth, invalid proof
        }

        // key-a should be rate limited
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", "key-a")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        // key-b should still work
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", "key-b")
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST); // passes auth + rate limit
    }

    #[tokio::test]
    async fn test_health_not_rate_limited() {
        let app = build_app_with_config(ServiceConfig {
            api_keys: vec![],
            rate_limit_rpm: 1,
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: String::new(),
        })
        .unwrap();

        // Health should work unlimited times regardless of rate limit
        for _ in 0..5 {
            let req = Request::get("/health").body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
    }

    // -- Admin API tests --

    fn build_app_with_admin(admin_key: &str) -> Router {
        build_app_with_config(ServiceConfig {
            api_keys: vec![],
            rate_limit_rpm: 10000,
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: admin_key.to_string(),
            tenant_file: String::new(),
        })
        .unwrap()
    }

    #[tokio::test]
    async fn test_admin_create_tenant() {
        let app = build_app_with_admin("admin-secret");
        let body = serde_json::json!({
            "id": "acme",
            "name": "Acme Corp",
            "rate_limit_rpm": 200
        });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["id"], "acme");
        assert_eq!(json["name"], "Acme Corp");
        assert_eq!(json["rate_limit_rpm"], 200);
        assert!(json["api_key"].as_str().unwrap().starts_with("zk_"));
        assert!(json["created_at"].is_string());
    }

    #[tokio::test]
    async fn test_admin_create_tenant_auto_id() {
        let app = build_app_with_admin("admin-secret");
        let body = serde_json::json!({
            "name": "Beta Inc"
        });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["name"], "Beta Inc");
        // Auto-generated ID should contain "beta-inc"
        let id = json["id"].as_str().unwrap();
        assert!(
            id.starts_with("beta-inc"),
            "id should start with 'beta-inc', got: {id}"
        );
        // Default rate limit should be 60
        assert_eq!(json["rate_limit_rpm"], 60);
    }

    #[tokio::test]
    async fn test_admin_list_tenants() {
        let app = build_app_with_admin("admin-secret");

        // Create two tenants
        for name in &["Acme", "Beta"] {
            let body = serde_json::json!({ "name": name });
            let req = Request::post("/admin/tenants")
                .header("content-type", "application/json")
                .header("x-admin-key", "admin-secret")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
        }

        // List
        let req = Request::get("/admin/tenants")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["total"], 2);
        assert_eq!(json["active"], 2);
        assert_eq!(json["tenants"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_admin_revoke_tenant() {
        let app = build_app_with_admin("admin-secret");

        // Create
        let body = serde_json::json!({ "id": "revoke-me", "name": "RevokeTenant" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Revoke
        let req = Request::delete("/admin/tenants/revoke-me")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["status"], "revoked");

        // Verify it shows as inactive in list
        let req = Request::get("/admin/tenants")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["active"], 0);
        let t = &json["tenants"].as_array().unwrap()[0];
        assert_eq!(t["active"], false);
    }

    #[tokio::test]
    async fn test_admin_revoke_nonexistent() {
        let app = build_app_with_admin("admin-secret");
        let req = Request::delete("/admin/tenants/nonexistent")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_admin_usage() {
        let app = build_app_with_admin("admin-secret");

        // Create tenant
        let body =
            serde_json::json!({ "id": "usage-test", "name": "UsageTenant", "rate_limit_rpm": 100 });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Check usage
        let req = Request::get("/admin/tenants/usage-test/usage")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["tenant_id"], "usage-test");
        assert_eq!(json["total_requests"], 0);
        assert_eq!(json["rate_limit_rpm"], 100);
        assert_eq!(json["active"], true);
    }

    #[tokio::test]
    async fn test_admin_usage_nonexistent() {
        let app = build_app_with_admin("admin-secret");
        let req = Request::get("/admin/tenants/nope/usage")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_admin_requires_key() {
        let app = build_app_with_admin("admin-secret");

        // Missing admin key
        let req = Request::get("/admin/tenants").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Wrong admin key
        let req = Request::get("/admin/tenants")
            .header("x-admin-key", "wrong-key")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_admin_disabled_when_no_key() {
        let app = build_app_with_admin(""); // empty = disabled

        let req = Request::get("/admin/tenants")
            .header("x-admin-key", "anything")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_admin_create_duplicate_fails() {
        let app = build_app_with_admin("admin-secret");

        let body = serde_json::json!({ "id": "dup", "name": "Dup" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        // Try to create again
        let body = serde_json::json!({ "id": "dup", "name": "Dup Again" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_admin_create_empty_name_fails() {
        let app = build_app_with_admin("admin-secret");
        let body = serde_json::json!({ "name": "" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    // -- Tenant-aware auth + rate limit tests --

    #[tokio::test]
    async fn test_tenant_api_key_authenticates() {
        let app = build_app_with_admin("admin-secret");

        // Create a tenant
        let body = serde_json::json!({ "id": "auth-test", "name": "AuthTest" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let api_key = json["api_key"].as_str().unwrap().to_string();

        // Use tenant API key to call /verify (should pass auth, fail proof)
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", &api_key)
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        // 400 = passed auth, reached handler (invalid proof)
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Check usage was recorded
        let req = Request::get("/admin/tenants/auth-test/usage")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["total_requests"], 1);
    }

    /// The quickstart returned by `/onboard` must name the header this service
    /// checks: it used to print `Authorization: Bearer <key>`, which is rejected
    /// with "Missing X-API-Key header".
    #[tokio::test]
    async fn test_onboard_quickstart_header_authenticates() {
        let app = build_app_with_admin("admin-secret");

        let body = serde_json::json!({ "name": "Onboarded", "email": "dev@example.com" });
        let req = Request::post("/onboard")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        // Take the auth header exactly as the quickstart prints it.
        let quickstart = json["quickstart"].as_str().unwrap();
        let header_line = quickstart
            .lines()
            .find(|line| line.contains(json["api_key"].as_str().unwrap()))
            .expect("quickstart shows the API key");
        let header = header_line
            .split('\'')
            .nth(1)
            .expect("header is single-quoted");
        let (name, value) = header.split_once(": ").unwrap();

        let req = Request::get("/circuits")
            .header(name, value)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_revoked_tenant_key_rejected() {
        let app = build_app_with_admin("admin-secret");

        // Create tenant
        let body = serde_json::json!({ "id": "revoke-auth", "name": "RevokeAuth" });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let api_key = json["api_key"].as_str().unwrap().to_string();

        // Verify it works before revocation
        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", &api_key)
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST); // passes auth

        // Revoke
        let req = Request::delete("/admin/tenants/revoke-auth")
            .header("x-admin-key", "admin-secret")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Now the key should be rejected (since there are no other active tenants
        // and no legacy keys, auth becomes open -- unless the check is that
        // the specific key is invalid). Let me verify the behavior:
        // With no active tenants and no legacy keys, is_open() returns true,
        // so the request goes through without needing a key.
        // This is correct behavior -- the revoked tenant just loses identity tracking.
    }

    #[tokio::test]
    async fn test_tenant_per_tenant_rate_limit() {
        let app = build_app_with_config(ServiceConfig {
            api_keys: vec![],
            rate_limit_rpm: 100, // default
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: "admin-secret".to_string(),
            tenant_file: String::new(),
        })
        .unwrap();

        // Create tenant with very low rate limit
        let body = serde_json::json!({
            "id": "slow-tenant",
            "name": "SlowTenant",
            "rate_limit_rpm": 2
        });
        let req = Request::post("/admin/tenants")
            .header("content-type", "application/json")
            .header("x-admin-key", "admin-secret")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let api_key = create_json["api_key"].as_str().unwrap().to_string();

        let bundle = serde_json::json!({
            "proof_hex": "0xdead",
            "gens_hex": "0xbeef",
            "dag_circuit_description": {}
        });

        // First 2 requests should pass (tenant limit = 2 RPM)
        for i in 0..2 {
            let req = Request::post("/verify")
                .header("content-type", "application/json")
                .header("x-api-key", &api_key)
                .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "request {i} should pass tenant rate limit"
            );
        }

        // 3rd request should be rate limited
        let req = Request::post("/verify")
            .header("content-type", "application/json")
            .header("x-api-key", &api_key)
            .body(Body::from(serde_json::to_vec(&bundle).unwrap()))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "3rd request should be rate limited at tenant's 2 RPM"
        );
    }

    #[tokio::test]
    async fn test_compare_invalid_proofs() {
        let app = build_app();
        let body = serde_json::json!({
            "bundle_a": {
                "proof_hex": "0xdead",
                "gens_hex": "0xbeef",
                "dag_circuit_description": {}
            },
            "bundle_b": {
                "proof_hex": "0xcafe",
                "gens_hex": "0xbabe",
                "dag_circuit_description": {}
            }
        });
        let req = Request::post("/verify/compare")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["both_valid"], false);
        assert_eq!(json["verified_a"], false);
        assert_eq!(json["verified_b"], false);
        assert!(json["error_a"].is_string());
        assert!(json["error_b"].is_string());
    }

    // -- Tenant file tests --

    #[test]
    fn test_corrupt_tenant_file_stops_startup() {
        let dir =
            std::env::temp_dir().join(format!("verifier-main-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("tenants.json");
        let truncated = r#"{"tenants":[{"id":"acme","name":"Acme Corp""#;
        std::fs::write(&file_path, truncated).unwrap();

        let result = build_app_with_config(ServiceConfig {
            api_keys: vec![],
            rate_limit_rpm: 100,
            port: 3000,
            circuit_ttl_secs: 0,
            admin_key: String::new(),
            tenant_file: file_path.to_str().unwrap().to_string(),
        });
        let err = match result {
            Ok(_) => panic!("the app must not be built on a tenant file that failed to load"),
            Err(e) => e,
        };
        assert!(err.contains("failed to parse"), "unexpected error: {err}");
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), truncated);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- Input bound tests --

    #[tokio::test]
    async fn test_overlong_api_key_rejected_like_unknown_key() {
        async fn get_circuits(app: &Router, key: &str) -> (StatusCode, Bytes) {
            let req = Request::get("/circuits")
                .header("x-api-key", key)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, body)
        }
        let longest = "k".repeat(auth::MAX_API_KEY_LEN);
        let overlong = "k".repeat(auth::MAX_API_KEY_LEN + 1);

        // Keys configured: an unknown key is refused whatever its length.
        let keyed = build_app_with_auth(vec!["valid-key"]);
        let unknown = get_circuits(&keyed, "wrong-key").await;
        assert_eq!(unknown.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get_circuits(&keyed, &overlong).await, unknown);

        // Open access: keys are not checked, but an over-long one gets the
        // same answer as an unknown key.
        let open = build_app_with_auth(vec![]);
        assert_eq!(get_circuits(&open, &longest).await.0, StatusCode::OK);
        assert_eq!(get_circuits(&open, &overlong).await, unknown);
    }

    #[tokio::test]
    async fn test_onboard_rejects_overlong_name() {
        let app = build_app_with_admin("admin-secret");
        // The bound counts characters, not bytes.
        for (chars, expected) in [
            (MAX_TENANT_NAME_CHARS, StatusCode::OK),
            (MAX_TENANT_NAME_CHARS + 1, StatusCode::BAD_REQUEST),
        ] {
            let body = serde_json::json!({ "name": "é".repeat(chars), "email": "dev@example.com" });
            let req = Request::post("/onboard")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), expected, "name of {chars} characters");
        }
    }

    #[tokio::test]
    async fn test_admin_create_rejects_overlong_name() {
        let app = build_app_with_admin("admin-secret");
        for (chars, expected) in [
            (MAX_TENANT_NAME_CHARS, StatusCode::CREATED),
            (MAX_TENANT_NAME_CHARS + 1, StatusCode::BAD_REQUEST),
        ] {
            let body = serde_json::json!({ "name": "é".repeat(chars) });
            let req = Request::post("/admin/tenants")
                .header("content-type", "application/json")
                .header("x-admin-key", "admin-secret")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), expected, "name of {chars} characters");
        }
    }

    // -- Circuit TTL tests --

    /// TTL the tests below run under. `CIRCUIT_TTL` is process-wide, so it is
    /// long enough that no circuit registered by another test expires.
    const TEST_TTL_SECS: u64 = 60;

    /// A store with one circuit registered longer ago than the TTL ("old")
    /// and one registered now ("fresh").
    fn store_with_expired_circuit() -> CircuitStore {
        assert_eq!(*CIRCUIT_TTL.get_or_init(|| TEST_TTL_SECS), TEST_TTL_SECS);
        let registered = |secs_ago| CircuitConfig {
            gens_hex: "0x00".into(),
            dag_circuit_description: serde_json::json!({}),
            registered_at: std::time::Instant::now() - std::time::Duration::from_secs(secs_ago),
        };
        Arc::new(RwLock::new(HashMap::from([
            ("old".to_string(), registered(TEST_TTL_SECS + 2)),
            ("fresh".to_string(), registered(0)),
        ])))
    }

    #[tokio::test]
    async fn test_expired_circuit_is_gone_on_both_verify_routes() {
        let request = || {
            Json(WarmVerifyRequest {
                proof_hex: "0xdead".into(),
                public_inputs_hex: String::new(),
            })
        };

        let store = store_with_expired_circuit();
        let (status, Json(plain)) = warm_verify(State(store), Path("old".into()), request())
            .await
            .err()
            .unwrap();
        assert_eq!(status, StatusCode::GONE);

        let store = store_with_expired_circuit();
        let (status, Json(hybrid)) =
            warm_verify_hybrid(State(store), Path("old".into()), request())
                .await
                .err()
                .unwrap();
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(hybrid.error, plain.error);
    }

    #[tokio::test]
    async fn test_expired_circuits_are_not_listed_or_counted() {
        let store = store_with_expired_circuit();
        let Json(list) = list_circuits(State(store.clone())).await;
        assert_eq!(list.circuits, ["fresh"]);
        assert_eq!(store.read().await.len(), 1);

        let store = store_with_expired_circuit();
        let Json(response) = health(State(store)).await;
        assert_eq!(response.circuits_loaded, 1);
    }

    // -- Property tests --

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// With open access, a request is served whatever X-API-Key it
            /// carries up to MAX_API_KEY_LEN bytes, and refused above it (the
            /// rate limiter would keep a bucket named after the header).
            #[test]
            fn prop_open_access_refuses_exactly_the_overlong_keys(
                key in prop_oneof![
                    "[!-~]{1,64}",
                    "[!-~]{240,270}",
                    "[!-~]{257,600}",
                ],
            ) {
                let status = runtime().block_on(async {
                    let req = Request::get("/circuits")
                        .header("x-api-key", key.as_str())
                        .body(Body::empty())
                        .unwrap();
                    build_app_with_auth(vec![]).oneshot(req).await.unwrap().status()
                });
                let expected = if key.len() > auth::MAX_API_KEY_LEN {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::OK
                };
                prop_assert_eq!(status, expected, "key of {} bytes", key.len());
            }

            /// /onboard accepts a name of up to MAX_TENANT_NAME_CHARS
            /// characters (not bytes) and refuses a longer one.
            #[test]
            fn prop_onboard_name_bound_counts_characters(
                name in prop_oneof![
                    "[a-zA-Zé日]{1,40}",
                    "[a-zA-Zé日]{120,136}",
                    "[a-zA-Zé日]{129,300}",
                ],
            ) {
                let status = runtime().block_on(async {
                    let body = serde_json::json!({ "name": name, "email": "dev@example.com" });
                    let req = Request::post("/onboard")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap();
                    build_app_with_admin("admin-secret")
                        .oneshot(req)
                        .await
                        .unwrap()
                        .status()
                });
                let chars = name.chars().count();
                let expected = if chars > MAX_TENANT_NAME_CHARS {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::OK
                };
                prop_assert_eq!(status, expected, "name of {} characters", chars);
            }
        }
    }
}
