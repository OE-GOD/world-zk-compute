//! TEE Enclave Application for ML Inference (XGBoost / LightGBM).
//!
//! Runs inside a TEE enclave (AWS Nitro / Intel TDX). Accepts inference requests
//! via HTTP, runs tree ensemble prediction (XGBoost or LightGBM), and returns an
//! ECDSA-signed attestation compatible with TEEMLVerifier.sol.

mod admin_auth;
mod attestation;
mod config;
mod metrics;
mod model;
mod model_registry;
mod nitro;
mod tracing_setup;
mod validation;
mod watchdog;

use std::sync::Arc;

use alloy_primitives::keccak256;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use secrecy::ExposeSecret;

use admin_auth::AdminKey;
use attestation::Attestor;
use config::Config;
use metrics::{Metrics, MetricsSnapshot};
use model::XgboostModel;
use model_registry::ModelRegistry;
use nitro::{AttestationDocument, NitroAttestor};
use tracing_setup::{span_attestation, span_inference, span_model_load};
use watchdog::{DetailedHealth, ReplayProtection, Watchdog};

// ---------------------------------------------------------------------------
// Shared application state
// ---------------------------------------------------------------------------

/// Mutable model-related data that can be swapped via hot-reload.
/// Protected by `std::sync::RwLock` for concurrent read access on the hot path
/// and exclusive write access during model reload.
struct ModelState {
    model: XgboostModel,
    model_hash: alloy_primitives::B256,
    #[allow(dead_code)]
    // Retained for hot-reload (written in reload_model, not read elsewhere yet)
    model_bytes: Vec<u8>,
    /// Human-readable model name (derived from the model file path).
    model_name: String,
    /// SHA-256 hex digest of the raw model bytes (for integrity verification).
    model_sha256: String,
}

/// Simple sliding-window rate limiter.
/// Tracks request timestamps in a VecDeque; on each check, removes entries
/// older than 1 minute and compares count against the configured max.
struct RateLimiter {
    window: std::sync::Mutex<std::collections::VecDeque<std::time::Instant>>,
    max_requests_per_minute: u64,
}

impl RateLimiter {
    fn new(max_requests_per_minute: u64) -> Self {
        Self {
            window: std::sync::Mutex::new(std::collections::VecDeque::new()),
            max_requests_per_minute,
        }
    }

    /// Check if a request is allowed. Returns Ok(()) if allowed,
    /// Err(retry_after_secs) if rate limited.
    ///
    /// If the internal mutex is poisoned (a previous holder panicked), the rate
    /// limiter fails open -- allowing the request rather than crashing the server.
    fn check(&self) -> Result<(), u64> {
        let mut window = match self.window.lock() {
            Ok(guard) => guard,
            Err(_poisoned) => {
                // Fail-open: if the mutex is poisoned, allow the request rather
                // than panicking the entire server.
                tracing::warn!("RateLimiter mutex poisoned -- failing open");
                return Ok(());
            }
        };
        let now = std::time::Instant::now();
        let one_minute_ago = now - std::time::Duration::from_secs(60);

        // Remove expired entries
        while window.front().is_some_and(|&t| t < one_minute_ago) {
            window.pop_front();
        }

        if window.len() as u64 >= self.max_requests_per_minute {
            // Calculate retry-after from the oldest entry in the window.
            // front() is guaranteed Some because len >= max_requests_per_minute > 0.
            if let Some(oldest) = window.front() {
                let retry_after = 60u64.saturating_sub(oldest.elapsed().as_secs());
                return Err(retry_after.max(1));
            }
            return Err(1);
        }

        window.push_back(now);
        Ok(())
    }
}

struct AppState {
    /// Model data protected by a RwLock for hot-reload support.
    /// Read locks are acquired on the inference hot path (fast, non-blocking
    /// for concurrent readers). Write lock is only acquired during model reload.
    model_state: std::sync::RwLock<ModelState>,
    attestor: Attestor,
    nitro_attestor: std::sync::Mutex<NitroAttestor>,
    enclave_address: alloy_primitives::Address,
    /// TEEMLVerifier contract this enclave signs for, if configured.
    tee_verifier_address: Option<alloy_primitives::Address>,
    /// Metrics counters (lock-free atomics). Wrapped in `Arc` so the
    /// watchdog background task can hold a reference independently.
    metrics: Arc<Metrics>,
    /// Optional admin API key. If `None`, admin endpoints return 403.
    admin_api_key: Option<AdminKey>,
    /// Rate limiter for POST /infer endpoint.
    rate_limiter: RateLimiter,
    /// Optional watchdog for background health monitoring.
    /// `None` when WATCHDOG_ENABLED=false.
    watchdog: Option<Arc<Watchdog>>,
    /// Optional expected SHA-256 hash for model validation (from EXPECTED_MODEL_HASH env var).
    expected_model_hash: Option<String>,
    /// Multi-model registry for loading/unloading models at runtime.
    model_registry: ModelRegistry,
    /// Replay protection for /infer requests (nonce dedup + timestamp freshness).
    replay_protection: std::sync::Mutex<ReplayProtection>,
}

// ---------------------------------------------------------------------------
// Request / Response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct InferRequest {
    features: Vec<f64>,
    /// Optional per-request chain_id override. If not provided, uses the
    /// enclave-wide CHAIN_ID env var (default: 1 for Ethereum mainnet).
    #[serde(default)]
    chain_id: Option<u64>,
    /// Address of the TEEMLVerifier contract the result will be submitted to.
    /// When given (or configured via TEE_VERIFIER_ADDRESS) the attestation is the
    /// EIP-712 signature that `TEEMLVerifier.submitResult` recovers. If both are
    /// set they must agree.
    #[serde(default)]
    verifier_address: Option<String>,
    /// Client-provided nonce for replay protection.
    /// When both nonce and timestamp are provided, the server validates
    /// uniqueness and freshness before processing.
    #[serde(default)]
    nonce: Option<String>,
    /// Client-provided Unix timestamp (seconds) for replay protection.
    #[serde(default)]
    timestamp: Option<u64>,
}

#[derive(Serialize)]
struct InferResponse {
    /// Hex-encoded result bytes (the JSON-serialized prediction scores).
    result: String,
    /// 0x-prefixed hex keccak256 of the model file.
    model_hash: String,
    /// 0x-prefixed hex keccak256 of the JSON-serialized input features.
    input_hash: String,
    /// 0x-prefixed hex keccak256 of the result bytes.
    result_hash: String,
    /// 0x-prefixed hex 65-byte ECDSA signature.
    attestation: String,
    /// 0x-prefixed hex Ethereum address of the enclave signer.
    enclave_address: String,
    /// Chain ID used in the attestation signature (for replay protection).
    chain_id: u64,
    /// Monotonic nonce used in the attestation signature (for replay protection).
    nonce: u64,
    /// Unix timestamp (seconds) used in the attestation signature.
    timestamp: u64,
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    model_loaded: bool,
    /// SHA-256 hex digest of the loaded model bytes.
    model_hash: String,
}

#[derive(Serialize)]
struct InfoResponse {
    enclave_address: String,
    model_hash: String,
}

#[derive(Deserialize)]
struct AttestationQuery {
    /// Optional hex-encoded nonce (with or without 0x prefix).
    nonce: Option<String>,
}

#[derive(Deserialize)]
struct ReloadModelRequest {
    /// Path to the new model file on disk.
    model_path: String,
    /// Optional model format override. Defaults to "auto".
    #[serde(default = "default_model_format_str")]
    model_format: String,
}

fn default_model_format_str() -> String {
    "auto".to_string()
}

#[derive(Serialize, Deserialize)]
struct ReloadModelResponse {
    success: bool,
    num_trees: usize,
    num_features: usize,
    model_hash: String,
    /// SHA-256 hex digest of the new model bytes.
    model_sha256: String,
}

#[derive(Deserialize)]
struct LoadModelRequest {
    /// Caller-chosen unique identifier for the model (e.g. "xgboost-iris-v2").
    model_id: String,
    /// Filesystem path to the model file.
    model_path: String,
    /// Optional expected SHA-256 hash for integrity verification.
    #[serde(default)]
    expected_hash: Option<String>,
}

#[derive(Serialize)]
struct LoadModelResponse {
    success: bool,
    model_id: String,
    model_hash: String,
    size_bytes: usize,
}

#[derive(Serialize)]
struct UnloadModelResponse {
    success: bool,
    model_id: String,
}

#[derive(Serialize)]
struct ModelInfoResponse {
    model_id: String,
    model_hash: String,
    size_bytes: usize,
}

#[derive(Serialize)]
struct ListModelsResponse {
    models: Vec<ModelInfoResponse>,
    count: usize,
    max_models: usize,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build a `(500, message)` error tuple for poisoned Mutex / RwLock.
///
/// This is used throughout the axum handlers so that a poisoned lock returns
/// an HTTP 500 instead of panicking the server process.
fn lock_error(name: &str) -> (StatusCode, String) {
    tracing::error!("{} lock poisoned", name);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("internal lock error: {} poisoned", name),
    )
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health(
    State(state): State<Arc<AppState>>,
) -> Result<Json<HealthResponse>, (StatusCode, String)> {
    let ms = state
        .model_state
        .read()
        .map_err(|_| lock_error("model_state"))?;
    Ok(Json(HealthResponse {
        status: "ok".to_string(),
        model_loaded: true,
        model_hash: ms.model_sha256.clone(),
    }))
}

async fn health_detailed(State(state): State<Arc<AppState>>) -> Json<DetailedHealth> {
    match &state.watchdog {
        Some(wd) => Json(wd.detailed_health()),
        None => {
            // Watchdog disabled -- compute a one-shot health evaluation.
            Json(Watchdog::evaluate_health(&state.metrics))
        }
    }
}

async fn info(
    State(state): State<Arc<AppState>>,
) -> Result<Json<InfoResponse>, (StatusCode, String)> {
    let ms = state
        .model_state
        .read()
        .map_err(|_| lock_error("model_state"))?;
    Ok(Json(InfoResponse {
        enclave_address: format!("{}", state.attestor.address()),
        model_hash: format!("0x{}", hex::encode(ms.model_hash)),
    }))
}

async fn attestation(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<AttestationQuery>,
) -> Result<Json<AttestationDocument>, (StatusCode, String)> {
    let attestation_type = if state
        .nitro_attestor
        .lock()
        .map(|a| a.is_nitro())
        .unwrap_or(false)
    {
        "nitro"
    } else {
        "mock"
    };
    let _attestation_span = span_attestation(attestation_type, state.attestor.chain_id()).entered();

    let model_hash = {
        let ms = state
            .model_state
            .read()
            .map_err(|_| lock_error("model_state"))?;
        ms.model_hash
    };

    if let Some(nonce_hex) = &query.nonce {
        // If nonce provided, generate a fresh attestation with this nonce
        let nonce_bytes = hex::decode(nonce_hex.strip_prefix("0x").unwrap_or(nonce_hex))
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid nonce hex: {}", e)))?;

        let mut attestor = state
            .nitro_attestor
            .lock()
            .map_err(|_| lock_error("nitro_attestor"))?;
        attestor
            .refresh(state.enclave_address, model_hash, Some(&nonce_bytes))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        state.metrics.record_attestation_refresh();

        match attestor.attestation_document() {
            Some(doc) => Ok(Json(doc.clone())),
            None => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "No attestation document available".to_string(),
            )),
        }
    } else {
        let attestor = state
            .nitro_attestor
            .lock()
            .map_err(|_| lock_error("nitro_attestor"))?;
        match attestor.attestation_document() {
            Some(doc) => Ok(Json(doc.clone())),
            None => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "No attestation document available".to_string(),
            )),
        }
    }
}

async fn infer(
    State(state): State<Arc<AppState>>,
    Json(req): Json<InferRequest>,
) -> Result<Json<InferResponse>, (StatusCode, String)> {
    // Rate limiting check (applies only to /infer)
    if let Err(retry_after) = state.rate_limiter.check() {
        state.metrics.record_rate_limited();
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({
                "error": "rate limit exceeded",
                "retry_after_secs": retry_after
            })
            .to_string(),
        ));
    }

    // Replay protection: validate nonce uniqueness and timestamp freshness
    if let (Some(ref nonce), Some(timestamp)) = (&req.nonce, req.timestamp) {
        let mut guard = state
            .replay_protection
            .lock()
            .map_err(|_| lock_error("replay_protection"))?;
        let chain_id = req.chain_id.unwrap_or(state.attestor.chain_id());
        if let Err(e) = guard.validate_request(nonce, timestamp, chain_id) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Replay protection failed: {}", e),
            ));
        }
    }

    let start = std::time::Instant::now();

    // Acquire read lock on model state for the duration of inference.
    // This is a std::sync::RwLock read lock -- fast, non-contending for readers.
    let ms = state
        .model_state
        .read()
        .map_err(|_| lock_error("model_state"))?;

    // Create a structured tracing span for this inference request.
    let _inference_span = span_inference(&ms.model_name, req.features.len()).entered();

    // Validate feature count
    if req.features.len() != ms.model.num_features {
        let elapsed = start.elapsed();
        state.metrics.record_error(elapsed);
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Expected {} features, got {}",
                ms.model.num_features,
                req.features.len()
            ),
        ));
    }

    // Run inference
    let scores = model::predict(&ms.model, &req.features);
    let model_hash = ms.model_hash;

    // Drop the read lock before doing I/O-bound work (signing, serialization)
    drop(ms);

    // Encode result as JSON bytes (e.g. "[0.85]" for binary, "[0.1,0.8,0.1]" for multi-class)
    let result_bytes = serde_json::to_vec(&scores).map_err(|e| {
        let elapsed = start.elapsed();
        state.metrics.record_error(elapsed);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize result: {}", e),
        )
    })?;

    // Compute input hash from JSON-serialized features
    let input_json = serde_json::to_vec(&req.features).map_err(|e| {
        let elapsed = start.elapsed();
        state.metrics.record_error(elapsed);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize input: {}", e),
        )
    })?;
    let input_hash = keccak256(&input_json);

    // Validate per-request chain_id override (if provided, must match configured chain_id)
    if let Some(override_chain_id) = req.chain_id {
        if override_chain_id != state.attestor.chain_id() {
            let elapsed = start.elapsed();
            state.metrics.record_error(elapsed);
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Requested chain_id {} does not match enclave's configured chain_id {}. \
                     Set CHAIN_ID={} env var to use this chain.",
                    override_chain_id,
                    state.attestor.chain_id(),
                    override_chain_id,
                ),
            ));
        }
    }

    // Verifier contract the signature is bound to: configured (TEE_VERIFIER_ADDRESS)
    // or supplied with the request. If both are present they must agree.
    let verifier_address = match req.verifier_address.as_deref() {
        None => state.tee_verifier_address,
        Some(raw) => {
            let requested: alloy_primitives::Address = raw.parse().map_err(|e| {
                let elapsed = start.elapsed();
                state.metrics.record_error(elapsed);
                (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid verifier_address '{}': {}", raw, e),
                )
            })?;
            if let Some(configured) = state.tee_verifier_address {
                if configured != requested {
                    let elapsed = start.elapsed();
                    state.metrics.record_error(elapsed);
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!(
                            "Requested verifier_address {} does not match enclave's configured \
                             TEE_VERIFIER_ADDRESS {}",
                            requested, configured,
                        ),
                    ));
                }
            }
            Some(requested)
        }
    };

    // Sign the attestation. With a verifier address this is the EIP-712 signature that
    // TEEMLVerifier.submitResult recovers. Without one it is the legacy EIP-191
    // attestation over (hashes, chain_id, nonce, timestamp), which the contract does
    // not accept.
    let attestation = match verifier_address {
        Some(verifier) => {
            state
                .attestor
                .sign_eip712_attestation(model_hash, input_hash, &result_bytes, verifier)
        }
        None => state
            .attestor
            .sign_attestation(model_hash, input_hash, &result_bytes),
    }
    .map_err(|e| {
        let elapsed = start.elapsed();
        state.metrics.record_error(elapsed);
        (StatusCode::INTERNAL_SERVER_ERROR, e)
    })?;

    let elapsed = start.elapsed();
    state.metrics.record_inference(elapsed);

    // Best-effort: refresh the Nitro attestation document to bind it to
    // this inference result. The user_data will become
    // keccak256(result_bytes || model_hash || nonce_bytes). This is
    // non-blocking for the response -- if it fails we log and continue.
    if let Ok(mut nitro) = state.nitro_attestor.lock() {
        let nonce_bytes = attestation.nonce.to_be_bytes();
        if let Err(e) = nitro.refresh_with_inference(
            state.enclave_address,
            model_hash,
            &result_bytes,
            Some(&nonce_bytes),
        ) {
            tracing::debug!("Post-inference attestation refresh skipped: {}", e);
        }
    }

    tracing::info!(
        target: "audit",
        event = "attestation_signed",
        model_hash = %format!("0x{}", hex::encode(model_hash)),
        input_hash = %format!("0x{}", hex::encode(input_hash)),
        result_hash = %format!("0x{}", hex::encode(attestation.result_hash)),
        chain_id = attestation.chain_id,
        inference_ms = elapsed.as_millis() as u64,
        "Inference attestation signed"
    );

    Ok(Json(InferResponse {
        result: format!("0x{}", hex::encode(&result_bytes)),
        model_hash: format!("0x{}", hex::encode(model_hash)),
        input_hash: format!("0x{}", hex::encode(input_hash)),
        result_hash: format!("0x{}", hex::encode(attestation.result_hash)),
        attestation: format!("0x{}", hex::encode(&attestation.signature)),
        enclave_address: format!("{}", state.attestor.address()),
        chain_id: attestation.chain_id,
        nonce: attestation.nonce,
        timestamp: attestation.timestamp,
    }))
}

async fn metrics_handler(
    State(state): State<Arc<AppState>>,
) -> Result<Json<MetricsSnapshot>, (StatusCode, String)> {
    let ms = state
        .model_state
        .read()
        .map_err(|_| lock_error("model_state"))?;
    let snap = state.metrics.snapshot(
        &ms.model_name,
        &format!("0x{}", hex::encode(ms.model_hash)),
        ms.model.trees.len(),
        ms.model.num_features,
        ms.model.num_classes,
    );
    drop(ms);
    Ok(Json(snap))
}

/// Admin endpoint: hot-reload the model without restarting the enclave.
///
/// Protected by `ADMIN_API_KEY`. If not set, returns 403.
/// Expects `Authorization: Bearer <key>` header.
async fn reload_model(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ReloadModelRequest>,
) -> Result<Json<ReloadModelResponse>, (StatusCode, String)> {
    // Create a structured tracing span for this model reload operation.
    let _model_load_span = span_model_load(&req.model_path, &req.model_format).entered();

    // Check admin API key
    let expected_key = match &state.admin_api_key {
        Some(key) => key,
        None => {
            return Err((
                StatusCode::FORBIDDEN,
                "Admin endpoint disabled: ADMIN_API_KEY not configured".to_string(),
            ));
        }
    };

    // Extract Bearer token from Authorization header
    let provided_key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");

    if !expected_key.matches(provided_key) {
        tracing::warn!(
            target: "audit",
            event = "model_reload_auth_failed",
            model_path = %req.model_path,
            "Model hot-reload authentication failed"
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            "Invalid or missing admin API key".to_string(),
        ));
    }

    // Parse model format
    let format =
        model::ModelFormat::from_str(&req.model_format).unwrap_or(model::ModelFormat::Auto);

    // Load and validate the new model in a temporary variable
    let new_model_bytes = std::fs::read(&req.model_path).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to read model file '{}': {}", req.model_path, e),
        )
    })?;

    // Validate model integrity (SHA-256 check against EXPECTED_MODEL_HASH if set)
    let new_model_sha256 =
        validation::validate_model(&new_model_bytes, state.expected_model_hash.as_deref())
            .map_err(|e| {
                tracing::error!("Model validation failed during hot-reload: {}", e);
                (
                    StatusCode::BAD_REQUEST,
                    format!("Model validation failed: {}", e),
                )
            })?;

    let new_model_hash = keccak256(&new_model_bytes);

    // Parse the bytes that were just hashed, not a second read of the file: the
    // attested hash must describe the model that is actually loaded.
    let new_model = std::str::from_utf8(&new_model_bytes)
        .map_err(|e| e.to_string())
        .and_then(|text| model::parse_model_with_format(text, format))
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("Failed to parse model '{}': {}", req.model_path, e),
            )
        })?;

    let num_trees = new_model.trees.len();
    let num_features = new_model.num_features;

    // Derive model name from path
    let new_model_name = std::path::Path::new(&req.model_path)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("unknown")
        .to_string();

    let old_model_name = state
        .model_state
        .read()
        .map(|ms| ms.model_name.clone())
        .unwrap_or_else(|_| "<locked>".to_string());

    tracing::info!(
        "Hot-reloading model: {} -> {} ({} trees, {} features)",
        old_model_name,
        new_model_name,
        num_trees,
        num_features,
    );

    // Swap the model under write lock
    {
        let mut ms = state
            .model_state
            .write()
            .map_err(|_| lock_error("model_state"))?;
        ms.model = new_model;
        ms.model_hash = new_model_hash;
        ms.model_bytes = new_model_bytes;
        ms.model_name = new_model_name;
        ms.model_sha256 = new_model_sha256.clone();
    }

    tracing::info!(
        "Model hot-reload complete. New hash: 0x{}, SHA-256: {}",
        hex::encode(new_model_hash),
        new_model_sha256,
    );
    tracing::info!(
        target: "audit",
        event = "model_reloaded",
        model_path = %req.model_path,
        model_hash = %format!("0x{}", hex::encode(new_model_hash)),
        num_trees = num_trees,
        num_features = num_features,
        "Model hot-reload completed successfully"
    );

    Ok(Json(ReloadModelResponse {
        success: true,
        num_trees,
        num_features,
        model_hash: format!("0x{}", hex::encode(new_model_hash)),
        model_sha256: new_model_sha256,
    }))
}

// ---------------------------------------------------------------------------
// Model registry handlers
// ---------------------------------------------------------------------------

/// List all models loaded in the registry.
async fn list_models(State(state): State<Arc<AppState>>) -> Json<ListModelsResponse> {
    let models: Vec<ModelInfoResponse> = state
        .model_registry
        .list_models()
        .into_iter()
        .map(|m| ModelInfoResponse {
            model_id: m.model_id,
            model_hash: m.model_hash,
            size_bytes: m.size_bytes,
        })
        .collect();
    let count = models.len();
    Json(ListModelsResponse {
        models,
        count,
        max_models: state.model_registry.max_models(),
    })
}

/// Admin endpoint: load a new model into the registry.
async fn load_model_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<LoadModelRequest>,
) -> Result<Json<LoadModelResponse>, (StatusCode, String)> {
    // Check admin API key
    let expected_key = match &state.admin_api_key {
        Some(key) => key,
        None => {
            return Err((
                StatusCode::FORBIDDEN,
                "Admin endpoint disabled: ADMIN_API_KEY not configured".to_string(),
            ));
        }
    };

    let provided_key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");

    if !expected_key.matches(provided_key) {
        tracing::warn!(
            target: "audit",
            event = "model_load_auth_failed",
            model_id = %req.model_id,
            "Model registry load authentication failed"
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            "Invalid or missing admin API key".to_string(),
        ));
    }

    state
        .model_registry
        .load_model(&req.model_id, &req.model_path, req.expected_hash.as_deref())
        .map_err(|e| {
            let status = match &e {
                model_registry::RegistryError::CapacityExceeded { .. } => StatusCode::CONFLICT,
                model_registry::RegistryError::DuplicateId(_) => StatusCode::CONFLICT,
                model_registry::RegistryError::NotFound(_) => StatusCode::NOT_FOUND,
                model_registry::RegistryError::IoError(_) => StatusCode::BAD_REQUEST,
                model_registry::RegistryError::HashMismatch { .. } => StatusCode::BAD_REQUEST,
            };
            (status, e.to_string())
        })?;

    let loaded = state
        .model_registry
        .get_model(&req.model_id)
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Model {} not found after successful load", req.model_id),
            )
        })?;
    tracing::info!(
        "Model loaded into registry: id={}, hash={}, size={}",
        loaded.model_id,
        loaded.model_hash,
        loaded.size_bytes,
    );
    tracing::info!(
        target: "audit",
        event = "model_loaded",
        model_id = %loaded.model_id,
        model_hash = %loaded.model_hash,
        size_bytes = loaded.size_bytes,
        "Model loaded into registry"
    );

    Ok(Json(LoadModelResponse {
        success: true,
        model_id: loaded.model_id,
        model_hash: loaded.model_hash,
        size_bytes: loaded.size_bytes,
    }))
}

/// Admin endpoint: unload a model from the registry by ID.
async fn unload_model_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Path(model_id): Path<String>,
) -> Result<Json<UnloadModelResponse>, (StatusCode, String)> {
    // Check admin API key
    let expected_key = match &state.admin_api_key {
        Some(key) => key,
        None => {
            return Err((
                StatusCode::FORBIDDEN,
                "Admin endpoint disabled: ADMIN_API_KEY not configured".to_string(),
            ));
        }
    };

    let provided_key = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");

    if !expected_key.matches(provided_key) {
        tracing::warn!(
            target: "audit",
            event = "model_unload_auth_failed",
            model_id = %model_id,
            "Model registry unload authentication failed"
        );
        return Err((
            StatusCode::UNAUTHORIZED,
            "Invalid or missing admin API key".to_string(),
        ));
    }

    state
        .model_registry
        .unload_model(&model_id)
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?;

    tracing::info!("Model unloaded from registry: id={}", model_id);
    tracing::info!(
        target: "audit",
        event = "model_unloaded",
        model_id = %model_id,
        "Model unloaded from registry"
    );

    Ok(Json(UnloadModelResponse {
        success: true,
        model_id,
    }))
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

/// Build the HTTP router (used by `main` and by the tests).
fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/health/detailed", get(health_detailed))
        .route("/info", get(info))
        .route("/attestation", get(attestation))
        .route("/infer", post(infer))
        .route("/metrics", get(metrics_handler))
        .route("/admin/reload-model", post(reload_model))
        .route("/models", get(list_models))
        .route("/models/load", post(load_model_handler))
        .route("/models/:model_id", delete(unload_model_handler))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024)) // 10 MB limit
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_setup::init_tracing("worldzk-enclave", None);

    let config = Config::from_env();

    // Pre-flight validation: check that required resources exist.
    if let Err(msgs) = config.validate() {
        for msg in &msgs {
            tracing::error!("Config validation: {}", msg);
        }
        std::process::exit(1);
    }

    // Load model (auto-detects XGBoost vs LightGBM unless MODEL_FORMAT is set)
    let model_bytes = match std::fs::read(&config.model_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::error!(
                model_path = %config.model_path,
                error = %e,
                "Failed to read model file. Check that MODEL_PATH is set correctly \
                 and the file exists."
            );
            std::process::exit(1);
        }
    };

    // Validate model integrity (SHA-256 check against EXPECTED_MODEL_HASH if set)
    let model_sha256 =
        match validation::validate_model(&model_bytes, config.expected_model_hash.as_deref()) {
            Ok(hash) => hash,
            Err(e) => {
                tracing::error!(
                    model_path = %config.model_path,
                    error = %e,
                    "Model validation failed. The model file may be corrupted or \
                     EXPECTED_MODEL_HASH does not match."
                );
                std::process::exit(1);
            }
        };
    tracing::info!("Model SHA-256: {}", model_sha256);

    let model_hash = keccak256(&model_bytes);
    // Parse the bytes that were just hashed, not a second read of the file.
    let parsed = std::str::from_utf8(&model_bytes)
        .map_err(|e| e.to_string())
        .and_then(|text| model::parse_model_with_format(text, config.model_format));
    let model = match parsed {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(
                model_path = %config.model_path,
                model_format = ?config.model_format,
                error = %e,
                "Failed to parse model. Ensure the file is valid XGBoost/LightGBM JSON \
                 and MODEL_FORMAT is correct."
            );
            std::process::exit(1);
        }
    };
    tracing::info!("Model format: {:?}", config.model_format);

    // Create attestor.
    // When NITRO_ENABLED=true and no private key is set, generate a random key.
    // The Nitro attestation will bind this key to the enclave image.
    let mut attestor = match &config.private_key {
        Some(key) => Attestor::from_private_key(key.expose_secret())
            .map_err(|e| format!("Invalid ENCLAVE_PRIVATE_KEY: {}", e))?,
        None => {
            if config.nitro_enabled {
                tracing::info!("Nitro mode: generating random enclave key (bound via attestation)");
            }
            let a = Attestor::random();
            tracing::info!("Generated enclave key: {}", a.address());
            a
        }
    };

    // Set chain ID from configuration for replay protection
    attestor.set_chain_id(config.chain_id);
    tracing::info!("Chain ID: {}", config.chain_id);
    match config.tee_verifier_address {
        Some(addr) => tracing::info!("TEEMLVerifier address: {} (EIP-712 attestations)", addr),
        None => tracing::warn!(
            "TEE_VERIFIER_ADDRESS not set: /infer signs for the contract only when the \
             request carries verifier_address"
        ),
    }

    let enclave_address = attestor.address();

    // Create Nitro attestor (produces mock attestation in dev mode)
    let nitro_attestor = NitroAttestor::new(config.nitro_enabled, enclave_address, model_hash)
        .unwrap_or_else(|e| {
            tracing::warn!("Nitro attestation unavailable: {}", e);
            // Fall back to mock attestation so the server can still start.
            // mock_fallback constructs a dev-mode attestor without any
            // fallible operations, so it cannot panic.
            NitroAttestor::mock_fallback(enclave_address, model_hash)
        });

    tracing::info!(
        "Model loaded: {} features, {} classes, {} trees",
        model.num_features,
        model.num_classes,
        model.trees.len()
    );
    tracing::info!("Model hash: 0x{}", hex::encode(model_hash));
    tracing::info!("Enclave address: {}", enclave_address);
    tracing::info!(
        "Attestation mode: {}",
        if nitro_attestor.is_nitro() {
            "AWS Nitro"
        } else {
            "dev-mock"
        }
    );

    if config.admin_api_key.is_some() {
        tracing::info!("Admin API key configured: POST /admin/reload-model enabled");
    } else {
        tracing::info!("No ADMIN_API_KEY set: admin endpoints disabled");
    }

    // Derive a human-readable model name from the file path (e.g. "model.json")
    let model_name = std::path::Path::new(&config.model_path)
        .file_name()
        .and_then(|f| f.to_str())
        .unwrap_or("unknown")
        .to_string();

    let metrics = Arc::new(Metrics::new());

    // Optionally spawn the background watchdog.
    let watchdog = if config.watchdog_enabled {
        tracing::info!(
            "Watchdog enabled (interval: {}s)",
            watchdog::DEFAULT_CHECK_INTERVAL_SECS
        );
        Some(watchdog::spawn_watchdog(
            metrics.clone(),
            watchdog::DEFAULT_CHECK_INTERVAL_SECS,
        ))
    } else {
        tracing::info!("Watchdog disabled (WATCHDOG_ENABLED=false)");
        None
    };

    // Initialize multi-model registry and register the initial model.
    let model_registry = ModelRegistry::from_env();
    if let Err(e) =
        model_registry.load_model_from_bytes("default", &config.model_path, &model_bytes, None)
    {
        tracing::warn!("Failed to register initial model in registry: {}", e);
    }
    tracing::info!(
        "Model registry initialized (max_models={})",
        model_registry.max_models(),
    );

    let state = Arc::new(AppState {
        model_state: std::sync::RwLock::new(ModelState {
            model,
            model_hash,
            model_bytes,
            model_name,
            model_sha256,
        }),
        attestor,
        nitro_attestor: std::sync::Mutex::new(nitro_attestor),
        enclave_address,
        tee_verifier_address: config.tee_verifier_address,
        metrics,
        admin_api_key: config.admin_api_key.as_deref().map(AdminKey::new),
        rate_limiter: RateLimiter::new(config.max_requests_per_minute),
        watchdog,
        expected_model_hash: config.expected_model_hash,
        model_registry,
        replay_protection: std::sync::Mutex::new(ReplayProtection::new(
            watchdog::DEFAULT_MAX_REQUEST_AGE_SECS,
            config.chain_id,
        )),
    });

    // Background attestation refresh (every 5 minutes)
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            interval.tick().await; // First tick is immediate, skip it
            loop {
                interval.tick().await;
                let model_hash = match state_clone.model_state.read() {
                    Ok(ms) => ms.model_hash,
                    Err(_) => {
                        tracing::warn!(
                            "model_state RwLock poisoned in background refresh -- skipping"
                        );
                        continue;
                    }
                };
                let mut attestor = match state_clone.nitro_attestor.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        tracing::warn!(
                            "nitro_attestor Mutex poisoned in background refresh -- skipping"
                        );
                        continue;
                    }
                };
                if let Err(e) = attestor.refresh(state_clone.enclave_address, model_hash, None) {
                    tracing::warn!("Failed to refresh attestation: {}", e);
                } else {
                    state_clone.metrics.record_attestation_refresh();
                    tracing::debug!(
                        last_refresh = attestor.last_refresh_timestamp(),
                        "Attestation document refreshed"
                    );
                }
            }
        });
    }

    let app = build_router(state);

    let addr = format!("0.0.0.0:{}", config.port);
    tracing::info!("Listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("Failed to bind to {}: {}", addr, e))?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("Server error: {}", e))?;
    tracing::info!("Server shut down gracefully");

    // Flush any pending OpenTelemetry spans before exit.
    tracing_setup::shutdown_tracer_provider();

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            tracing::warn!("failed to install SIGTERM handler, using ctrl-c only");
            ctrl_c.await.ok();
            return;
        };
        tokio::select! {
            _ = ctrl_c => { tracing::info!("Received SIGINT, shutting down gracefully"); }
            _ = sigterm.recv() => { tracing::info!("Received SIGTERM, shutting down gracefully"); }
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await.ok();
        tracing::info!("Received SIGINT, shutting down gracefully");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use serial_test::serial;
    use tower::ServiceExt; // for `oneshot`

    /// Build a test AppState backed by the test model at `tee/test-model/model.json`.
    fn test_app_state() -> Arc<AppState> {
        test_app_state_with_admin_key(None)
    }

    /// Build a test AppState with an optional admin API key.
    fn test_app_state_with_admin_key(admin_api_key: Option<String>) -> Arc<AppState> {
        test_app_state_with(admin_api_key, None)
    }

    /// Build a test AppState with an optional admin API key and configured verifier address.
    fn test_app_state_with(
        admin_api_key: Option<String>,
        tee_verifier_address: Option<alloy_primitives::Address>,
    ) -> Arc<AppState> {
        let model_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-model/model.json");
        let model_path_str = model_path.to_str().unwrap();
        let model_bytes = std::fs::read(model_path_str).unwrap();
        let model_sha256 = validation::compute_model_hash(&model_bytes);
        let model_hash = keccak256(&model_bytes);
        let model = model::load_model(model_path_str).unwrap();
        let attestor = Attestor::random();
        let enclave_address = attestor.address();
        let nitro_attestor = NitroAttestor::new(false, enclave_address, model_hash).unwrap();

        let metrics = Arc::new(Metrics::new());
        let watchdog = Some(Arc::new(Watchdog::new(metrics.clone())));

        let model_registry = ModelRegistry::new(5);

        Arc::new(AppState {
            model_state: std::sync::RwLock::new(ModelState {
                model,
                model_hash,
                model_bytes,
                model_name: "model.json".to_string(),
                model_sha256,
            }),
            attestor,
            nitro_attestor: std::sync::Mutex::new(nitro_attestor),
            enclave_address,
            tee_verifier_address,
            metrics,
            admin_api_key: admin_api_key.as_deref().map(AdminKey::new),
            rate_limiter: RateLimiter::new(120), // generous limit for tests
            watchdog,
            expected_model_hash: None,
            model_registry,
            replay_protection: std::sync::Mutex::new(ReplayProtection::new(
                watchdog::DEFAULT_MAX_REQUEST_AGE_SECS,
                1, // mainnet chain_id for tests
            )),
        })
    }

    /// Build the production Router wired to the test AppState.
    fn test_app(state: Arc<AppState>) -> Router {
        build_router(state)
    }

    /// `DELETE /models/:model_id` must reach the unload handler. The route was
    /// written with `{model_id}`, which axum 0.7 treats as a literal segment, so
    /// every unload request got 404.
    #[tokio::test]
    async fn test_unload_model_route_matches_model_id() {
        let state = test_app_state_with_admin_key(Some("admin-key".to_string()));
        let model_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-model/model.json");
        state
            .model_registry
            .load_model("extra", model_path.to_str().unwrap(), None)
            .unwrap();

        let delete_extra = |key: Option<&str>| {
            let mut req = Request::builder().method("DELETE").uri("/models/extra");
            if let Some(key) = key {
                req = req.header("authorization", format!("Bearer {key}"));
            }
            req.body(Body::empty()).unwrap()
        };

        // Without the admin key the handler answers 401 (not the router's 404).
        let resp = test_app(state.clone())
            .oneshot(delete_extra(None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(state.model_registry.get_model("extra").is_some());

        let resp = test_app(state.clone())
            .oneshot(delete_extra(Some("admin-key")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.model_registry.get_model("extra").is_none());
    }

    /// Every admin handler takes the exact key only.
    #[tokio::test]
    async fn test_admin_handlers_reject_keys_close_to_the_admin_key() {
        let state = test_app_state_with_admin_key(Some("admin-key".to_string()));

        let request = |verb: &str, uri: &str, key: &str| {
            let body = serde_json::json!({
                "model_id": "none",
                "model_path": "/nonexistent/model.json",
            });
            Request::builder()
                .method(verb)
                .uri(uri)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        for (verb, uri) in [
            ("POST", "/admin/reload-model"),
            ("POST", "/models/load"),
            ("DELETE", "/models/none"),
        ] {
            for key in ["", "admin-ke", "admin-key2", "admin-kez", "Admin-key"] {
                let resp = test_app(state.clone())
                    .oneshot(request(verb, uri, key))
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri} {key:?}");
            }

            // The right key gets past the check, to a model that does not exist.
            let resp = test_app(state.clone())
                .oneshot(request(verb, uri, "admin-key"))
                .await
                .unwrap();
            assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
            assert!(resp.status().is_client_error(), "{uri}: {}", resp.status());
        }
    }

    #[tokio::test]
    async fn test_metrics_endpoint_initial_state() {
        let state = test_app_state();
        let app = test_app(state);

        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        assert_eq!(snap.total_inferences, 0);
        assert_eq!(snap.total_errors, 0);
        assert_eq!(snap.avg_inference_ms, 0.0);
        assert_eq!(snap.attestation_refreshes, 0);
        assert_eq!(snap.model_name, "model.json");
        assert!(snap.model_hash.starts_with("0x"));
        assert_eq!(snap.num_features, 4);
        assert_eq!(snap.num_classes, 2);
        assert_eq!(snap.num_trees, 3);
        // uptime should be very small (just created)
        assert!(snap.uptime_secs <= 2);
    }

    #[tokio::test]
    async fn test_metrics_after_successful_inference() {
        let state = test_app_state();
        let app = test_app(state.clone());

        // POST /infer with valid features (4 features for the test model)
        let infer_req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[5.0,3.5,1.5,0.3]}"#))
            .unwrap();

        let infer_resp = app.oneshot(infer_req).await.unwrap();
        assert_eq!(infer_resp.status(), StatusCode::OK);

        // Now check metrics
        let app2 = test_app(state);
        let metrics_req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let metrics_resp = app2.oneshot(metrics_req).await.unwrap();
        let body = axum::body::to_bytes(metrics_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        assert_eq!(snap.total_inferences, 1);
        assert_eq!(snap.total_errors, 0);
        assert!(snap.avg_inference_ms >= 0.0);
    }

    #[tokio::test]
    async fn test_metrics_after_failed_inference() {
        let state = test_app_state();
        let app = test_app(state.clone());

        // POST /infer with wrong number of features (model expects 4)
        let infer_req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[1.0,2.0]}"#))
            .unwrap();

        let infer_resp = app.oneshot(infer_req).await.unwrap();
        assert_eq!(infer_resp.status(), StatusCode::BAD_REQUEST);

        // Now check metrics
        let app2 = test_app(state);
        let metrics_req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let metrics_resp = app2.oneshot(metrics_req).await.unwrap();
        let body = axum::body::to_bytes(metrics_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        assert_eq!(snap.total_inferences, 0);
        assert_eq!(snap.total_errors, 1);
    }

    #[tokio::test]
    async fn test_metrics_after_multiple_requests() {
        let state = test_app_state();

        // Successful inference
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[5.0,3.5,1.5,0.3]}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Another successful inference
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[6.0,2.5,4.5,1.3]}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Failed inference (wrong feature count)
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[1.0]}"#))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Check cumulative metrics
        let app = test_app(state);
        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        assert_eq!(snap.total_inferences, 2);
        assert_eq!(snap.total_errors, 1);
        assert!(snap.avg_inference_ms >= 0.0);
    }

    #[tokio::test]
    async fn test_metrics_does_not_expose_secrets() {
        let state = test_app_state();
        let app = test_app(state);

        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body_str = String::from_utf8(body_bytes.to_vec()).unwrap();

        // Verify no private key or sensitive data is leaked
        assert!(!body_str.contains("private_key"));
        assert!(!body_str.contains("secret"));
        assert!(!body_str.contains("signer"));
        // Should only contain expected fields
        assert!(body_str.contains("total_inferences"));
        assert!(body_str.contains("model_name"));
        assert!(body_str.contains("model_hash"));
        assert!(body_str.contains("num_trees"));
    }

    #[tokio::test]
    async fn test_metrics_attestation_refresh_counter() {
        let state = test_app_state();

        // Request attestation with a nonce (triggers refresh)
        let app = test_app(state.clone());
        let req = Request::builder()
            .uri("/attestation?nonce=deadbeef")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Check metrics
        let app = test_app(state);
        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        assert_eq!(snap.attestation_refreshes, 1);
    }

    #[tokio::test]
    async fn test_metrics_model_metadata() {
        let state = test_app_state();
        let app = test_app(state);

        let req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&body).unwrap();

        // The test model has 4 features, 2 classes (binary), 3 trees
        assert_eq!(snap.num_features, 4);
        assert_eq!(snap.num_classes, 2);
        assert_eq!(snap.num_trees, 3);
        assert_eq!(snap.model_name, "model.json");
        // model_hash should be a 0x-prefixed 64 hex chars (32 bytes)
        assert!(snap.model_hash.starts_with("0x"));
        assert_eq!(snap.model_hash.len(), 66); // "0x" + 64 hex chars
    }

    // -----------------------------------------------------------------------
    // Watchdog / health/detailed tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_health_detailed_endpoint_initial() {
        let state = test_app_state();
        let app = test_app(state);

        let req = Request::builder()
            .uri("/health/detailed")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let health: DetailedHealth = serde_json::from_slice(&body).unwrap();

        assert_eq!(health.status, watchdog::HealthStatus::Healthy);
        assert_eq!(health.error_rate, 0.0);
        assert_eq!(health.avg_latency_ms, 0.0);
        assert_eq!(health.checks.error_rate, watchdog::CheckResult::Ok);
        assert_eq!(health.checks.latency, watchdog::CheckResult::Ok);
    }

    #[tokio::test]
    async fn test_health_detailed_reflects_errors() {
        let state = test_app_state();

        // Trigger some failed inferences to raise error rate
        for _ in 0..5 {
            let app = test_app(state.clone());
            let req = Request::builder()
                .method("POST")
                .uri("/infer")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"features":[1.0]}"#)) // wrong count
                .unwrap();
            let _ = app.oneshot(req).await.unwrap();
        }

        // Trigger one successful inference
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[5.0,3.5,1.5,0.3]}"#))
            .unwrap();
        let _ = app.oneshot(req).await.unwrap();

        // Manually trigger a watchdog check so the snapshot updates
        if let Some(wd) = &state.watchdog {
            wd.check();
        }

        // Query /health/detailed
        let app = test_app(state);
        let req = Request::builder()
            .uri("/health/detailed")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let health: DetailedHealth = serde_json::from_slice(&body).unwrap();

        // 5 errors, 1 success = 83% error rate => unhealthy
        assert_eq!(health.status, watchdog::HealthStatus::Unhealthy);
        assert_eq!(health.checks.error_rate, watchdog::CheckResult::Critical);
        assert!(health.error_rate > 0.5);
    }

    #[tokio::test]
    async fn test_health_detailed_json_has_expected_fields() {
        let state = test_app_state();
        let app = test_app(state);

        let req = Request::builder()
            .uri("/health/detailed")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();

        assert!(body_str.contains("\"status\""));
        assert!(body_str.contains("\"error_rate\""));
        assert!(body_str.contains("\"avg_latency_ms\""));
        assert!(body_str.contains("\"uptime_secs\""));
        assert!(body_str.contains("\"total_rate_limited\""));
        assert!(body_str.contains("\"checks\""));
    }

    // -----------------------------------------------------------------------
    // Hot-reload tests
    // -----------------------------------------------------------------------

    /// Helper: get a path to a valid alternate model for reload testing.
    /// We write a minimal XGBoost model JSON to a temp file.
    fn write_alternate_model() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("tee_reload_test_alt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("alternate_model.json");
        // Minimal XGBoost model with 2 features, 1 tree
        let json = r#"{
            "learner": {
                "learner_model_param": {
                    "num_feature": "2",
                    "num_class": "0",
                    "base_score": "5E-1"
                },
                "gradient_booster": {
                    "model": {
                        "trees": [
                            {
                                "left_children": [1, -1, -1],
                                "right_children": [2, -1, -1],
                                "split_indices": [0, 0, 0],
                                "split_conditions": [0.5, 0.0, 0.0],
                                "base_weights": [0.0, -0.1, 0.1]
                            }
                        ]
                    }
                }
            }
        }"#;
        std::fs::write(&path, json).unwrap();
        path
    }

    /// Helper: write an invalid model file for testing reload failure.
    fn write_invalid_model() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("tee_reload_test_invalid");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("invalid_model.json");
        std::fs::write(&path, r#"{"not": "a valid model"}"#).unwrap();
        path
    }

    #[tokio::test]
    #[serial]
    async fn test_reload_model_success() {
        let admin_key = "test-admin-key-12345".to_string();
        let state = test_app_state_with_admin_key(Some(admin_key.clone()));

        // Verify initial model has 4 features, 3 trees
        {
            let ms = state.model_state.read().unwrap();
            assert_eq!(ms.model.num_features, 4);
            assert_eq!(ms.model.trees.len(), 3);
        }

        let alt_model_path = write_alternate_model();

        // Reload with the alternate model
        let app = test_app(state.clone());
        let body = serde_json::json!({
            "model_path": alt_model_path.to_str().unwrap(),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/admin/reload-model")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", admin_key))
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp_body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let reload_resp: ReloadModelResponse = serde_json::from_slice(&resp_body).unwrap();
        assert!(reload_resp.success);
        assert_eq!(reload_resp.num_trees, 1);
        assert_eq!(reload_resp.num_features, 2);
        assert!(reload_resp.model_hash.starts_with("0x"));

        // Verify the model was actually swapped
        {
            let ms = state.model_state.read().unwrap();
            assert_eq!(ms.model.num_features, 2);
            assert_eq!(ms.model.trees.len(), 1);
            assert_eq!(ms.model_name, "alternate_model.json");
        }

        // Verify inference works with the new model (2 features)
        let app2 = test_app(state.clone());
        let infer_req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[0.3, 0.7]}"#))
            .unwrap();
        let infer_resp = app2.oneshot(infer_req).await.unwrap();
        assert_eq!(infer_resp.status(), StatusCode::OK);

        // Verify metrics endpoint reflects new model
        let app3 = test_app(state);
        let metrics_req = Request::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let metrics_resp = app3.oneshot(metrics_req).await.unwrap();
        let metrics_body = axum::body::to_bytes(metrics_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let snap: MetricsSnapshot = serde_json::from_slice(&metrics_body).unwrap();
        assert_eq!(snap.num_features, 2);
        assert_eq!(snap.num_trees, 1);
        assert_eq!(snap.model_name, "alternate_model.json");

        // Cleanup
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_alt"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_invalid"));
    }

    #[tokio::test]
    #[serial]
    async fn test_reload_model_invalid_preserves_old() {
        let admin_key = "test-admin-key-12345".to_string();
        let state = test_app_state_with_admin_key(Some(admin_key.clone()));

        // Record the original model hash
        let original_hash = {
            let ms = state.model_state.read().unwrap();
            format!("0x{}", hex::encode(ms.model_hash))
        };

        let invalid_path = write_invalid_model();

        // Try to reload with an invalid model
        let app = test_app(state.clone());
        let body = serde_json::json!({
            "model_path": invalid_path.to_str().unwrap(),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/admin/reload-model")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", admin_key))
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Verify old model is preserved
        {
            let ms = state.model_state.read().unwrap();
            assert_eq!(ms.model.num_features, 4);
            assert_eq!(ms.model.trees.len(), 3);
            assert_eq!(format!("0x{}", hex::encode(ms.model_hash)), original_hash);
        }

        // Verify inference still works with old model
        let app2 = test_app(state);
        let infer_req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"features":[5.0,3.5,1.5,0.3]}"#))
            .unwrap();
        let infer_resp = app2.oneshot(infer_req).await.unwrap();
        assert_eq!(infer_resp.status(), StatusCode::OK);

        // Cleanup
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_alt"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_invalid"));
    }

    #[tokio::test]
    #[serial]
    async fn test_reload_model_wrong_api_key() {
        let admin_key = "correct-key".to_string();
        let state = test_app_state_with_admin_key(Some(admin_key));

        let alt_model_path = write_alternate_model();

        // Try with wrong key
        let app = test_app(state.clone());
        let body = serde_json::json!({
            "model_path": alt_model_path.to_str().unwrap(),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/admin/reload-model")
            .header("content-type", "application/json")
            .header("authorization", "Bearer wrong-key")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Try with no key at all
        let app2 = test_app(state.clone());
        let req2 = Request::builder()
            .method("POST")
            .uri("/admin/reload-model")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp2 = app2.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::UNAUTHORIZED);

        // Verify model was not changed
        {
            let ms = state.model_state.read().unwrap();
            assert_eq!(ms.model.num_features, 4);
            assert_eq!(ms.model.trees.len(), 3);
        }

        // Cleanup
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_alt"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_invalid"));
    }

    #[tokio::test]
    #[serial]
    async fn test_reload_model_disabled_without_admin_key() {
        // No admin key configured
        let state = test_app_state_with_admin_key(None);

        let alt_model_path = write_alternate_model();

        let app = test_app(state.clone());
        let body = serde_json::json!({
            "model_path": alt_model_path.to_str().unwrap(),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/admin/reload-model")
            .header("content-type", "application/json")
            .header("authorization", "Bearer some-key")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Verify model was not changed
        {
            let ms = state.model_state.read().unwrap();
            assert_eq!(ms.model.num_features, 4);
            assert_eq!(ms.model.trees.len(), 3);
        }

        // Cleanup
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_alt"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("tee_reload_test_invalid"));
    }

    // -----------------------------------------------------------------------
    // Replay protection integration tests (HTTP handler level)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_infer_replay_protection_rejects_duplicate_nonce() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let state = test_app_state();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let body = serde_json::json!({
            "features": [5.0, 3.5, 1.5, 0.3],
            "nonce": "duplicate-nonce-test-001",
            "timestamp": now
        });
        let body_str = serde_json::to_string(&body).unwrap();

        // First request should succeed.
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(body_str.clone()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Second request with the same nonce should be rejected.
        let app2 = test_app(state);
        let req2 = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(body_str))
            .unwrap();
        let resp2 = app2.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::BAD_REQUEST);

        let resp_body = axum::body::to_bytes(resp2.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let resp_str = String::from_utf8(resp_body.to_vec()).unwrap();
        assert!(
            resp_str.contains("Replay protection failed"),
            "Expected 'Replay protection failed' in response body, got: {}",
            resp_str
        );
    }

    #[tokio::test]
    async fn test_infer_replay_protection_allows_different_nonces() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let state = test_app_state();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // First request with nonce A.
        let body1 = serde_json::json!({
            "features": [5.0, 3.5, 1.5, 0.3],
            "nonce": "unique-nonce-aaa",
            "timestamp": now
        });
        let app = test_app(state.clone());
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body1).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Second request with nonce B (different nonce, same timestamp).
        let body2 = serde_json::json!({
            "features": [5.0, 3.5, 1.5, 0.3],
            "nonce": "unique-nonce-bbb",
            "timestamp": now
        });
        let app2 = test_app(state);
        let req2 = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body2).unwrap()))
            .unwrap();
        let resp2 = app2.oneshot(req2).await.unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_infer_without_nonce_skips_replay_check() {
        let state = test_app_state();

        // Request without nonce or timestamp fields -- backwards compatible.
        let body = serde_json::json!({
            "features": [5.0, 3.5, 1.5, 0.3]
        });
        let app = test_app(state);
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_infer_replay_protection_rejects_expired_timestamp() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let state = test_app_state();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // Timestamp 5 minutes (300 seconds) in the past; default max_request_age is 60s.
        let expired_ts = now.saturating_sub(300);

        let body = serde_json::json!({
            "features": [5.0, 3.5, 1.5, 0.3],
            "nonce": "expired-ts-nonce-001",
            "timestamp": expired_ts
        });
        let app = test_app(state);
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp_body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let resp_str = String::from_utf8(resp_body.to_vec()).unwrap();
        assert!(
            resp_str.contains("Replay protection failed"),
            "Expected 'Replay protection failed' in response body, got: {}",
            resp_str
        );
    }

    /// POST /infer and return (status, body).
    async fn post_infer(state: Arc<AppState>, body: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method("POST")
            .uri("/infer")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = test_app(state).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, bytes.to_vec())
    }

    fn hex_b256(v: &serde_json::Value) -> alloy_primitives::B256 {
        v.as_str().unwrap().parse().unwrap()
    }

    /// With a verifier address the attestation must be the EIP-712 signature that
    /// TEEMLVerifier.submitResult recovers: digest = keccak256("\x19\x01" || domain || struct).
    #[tokio::test]
    async fn test_infer_with_verifier_address_signs_eip712() {
        let state = test_app_state();
        let verifier: alloy_primitives::Address = "0x5FbDB2315678afecb367f032d93F642f64180aa3"
            .parse()
            .unwrap();
        let body = format!(
            r#"{{"features":[5.0,3.5,1.5,0.3],"verifier_address":"{}"}}"#,
            verifier
        );
        let (status, bytes) = post_infer(state.clone(), &body).await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        let struct_hash = keccak256(Attestor::abi_encode_struct(
            keccak256(b"TEEMLResult(bytes32 modelHash,bytes32 inputHash,bytes32 resultHash)"),
            hex_b256(&json["model_hash"]),
            hex_b256(&json["input_hash"]),
            hex_b256(&json["result_hash"]),
        ));
        let domain = Attestor::compute_domain_separator(state.attestor.chain_id(), verifier);
        let mut digest_input = Vec::new();
        digest_input.extend_from_slice(b"\x19\x01");
        digest_input.extend_from_slice(domain.as_slice());
        digest_input.extend_from_slice(struct_hash.as_slice());
        let digest = keccak256(&digest_input);

        let sig_hex = json["attestation"].as_str().unwrap();
        let sig_bytes = hex::decode(sig_hex.strip_prefix("0x").unwrap_or(sig_hex)).unwrap();
        let sig = alloy_primitives::Signature::try_from(sig_bytes.as_slice()).unwrap();
        let recovered = sig.recover_address_from_prehash(&digest).unwrap();
        assert_eq!(recovered, state.enclave_address);
    }

    /// A configured TEE_VERIFIER_ADDRESS is used when the request does not name one.
    #[tokio::test]
    async fn test_infer_uses_configured_verifier_address() {
        let verifier: alloy_primitives::Address = "0x5FbDB2315678afecb367f032d93F642f64180aa3"
            .parse()
            .unwrap();
        let configured = test_app_state_with(None, Some(verifier));
        let per_request = test_app_state();

        // Same enclave key is not shared between the two states, so compare each
        // signature against its own signer instead of against each other.
        for (state, body) in [
            (configured, r#"{"features":[5.0,3.5,1.5,0.3]}"#.to_string()),
            (
                per_request,
                format!(
                    r#"{{"features":[5.0,3.5,1.5,0.3],"verifier_address":"{}"}}"#,
                    verifier
                ),
            ),
        ] {
            let (status, bytes) = post_infer(state.clone(), &body).await;
            assert_eq!(status, StatusCode::OK);
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let struct_hash = keccak256(Attestor::abi_encode_struct(
                keccak256(b"TEEMLResult(bytes32 modelHash,bytes32 inputHash,bytes32 resultHash)"),
                hex_b256(&json["model_hash"]),
                hex_b256(&json["input_hash"]),
                hex_b256(&json["result_hash"]),
            ));
            let domain = Attestor::compute_domain_separator(state.attestor.chain_id(), verifier);
            let mut digest_input = Vec::new();
            digest_input.extend_from_slice(b"\x19\x01");
            digest_input.extend_from_slice(domain.as_slice());
            digest_input.extend_from_slice(struct_hash.as_slice());
            let sig_hex = json["attestation"].as_str().unwrap();
            let sig_bytes = hex::decode(sig_hex.strip_prefix("0x").unwrap_or(sig_hex)).unwrap();
            let sig = alloy_primitives::Signature::try_from(sig_bytes.as_slice()).unwrap();
            let recovered = sig
                .recover_address_from_prehash(&keccak256(&digest_input))
                .unwrap();
            assert_eq!(recovered, state.enclave_address);
        }
    }

    #[tokio::test]
    async fn test_infer_rejects_verifier_address_mismatch() {
        let configured: alloy_primitives::Address = "0x5FbDB2315678afecb367f032d93F642f64180aa3"
            .parse()
            .unwrap();
        let state = test_app_state_with(None, Some(configured));
        let (status, bytes) = post_infer(
            state,
            r#"{"features":[5.0,3.5,1.5,0.3],"verifier_address":"0x70997970C51812dc3A010C7d01b50e0d17dc79C8"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&bytes).contains("does not match"));
    }

    #[tokio::test]
    async fn test_infer_rejects_invalid_verifier_address() {
        let (status, bytes) = post_infer(
            test_app_state(),
            r#"{"features":[5.0,3.5,1.5,0.3],"verifier_address":"not-an-address"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&bytes).contains("Invalid verifier_address"));
    }

    mod properties {
        use super::*;
        use alloy_primitives::{Address, B256, U256};
        use proptest::prelude::*;

        /// The digest TEEMLVerifier.submitResult recovers the enclave from,
        /// built here from the contract's definitions:
        /// keccak256("\x19\x01" || domainSeparator || structHash)
        fn contract_digest(
            chain_id: u64,
            verifier: Address,
            model_hash: B256,
            input_hash: B256,
            result_hash: B256,
        ) -> B256 {
            let word = |b: &[u8]| {
                let mut w = [0u8; 32];
                w[32 - b.len()..].copy_from_slice(b);
                w
            };
            let mut domain = Vec::new();
            domain.extend_from_slice(
                keccak256(
                    b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
                )
                .as_slice(),
            );
            domain.extend_from_slice(keccak256(b"TEEMLVerifier").as_slice());
            domain.extend_from_slice(keccak256(b"1").as_slice());
            domain.extend_from_slice(&U256::from(chain_id).to_be_bytes::<32>());
            domain.extend_from_slice(&word(verifier.as_slice()));

            let mut structure = Vec::new();
            structure.extend_from_slice(
                keccak256(b"TEEMLResult(bytes32 modelHash,bytes32 inputHash,bytes32 resultHash)")
                    .as_slice(),
            );
            structure.extend_from_slice(model_hash.as_slice());
            structure.extend_from_slice(input_hash.as_slice());
            structure.extend_from_slice(result_hash.as_slice());

            let mut digest = Vec::new();
            digest.extend_from_slice(b"\x19\x01");
            digest.extend_from_slice(keccak256(&domain).as_slice());
            digest.extend_from_slice(keccak256(&structure).as_slice());
            keccak256(&digest)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            /// For any features and any verifier contract, named in the request
            /// (checksummed or lower case) or configured, the attestation /infer
            /// returns recovers to the enclave's address under the EIP-712
            /// digest the contract computes.
            #[test]
            fn prop_infer_attestation_is_the_eip712_signature_the_contract_recovers(
                features in prop::collection::vec(-100.0f64..100.0, 4),
                verifier in any::<[u8; 20]>(),
                configured in any::<bool>(),
                lower_case in any::<bool>(),
            ) {
                let verifier = Address::from(verifier);
                let state = if configured {
                    test_app_state_with(None, Some(verifier))
                } else {
                    test_app_state()
                };
                let mut body = serde_json::json!({ "features": features });
                if !configured {
                    let named = if lower_case {
                        format!("0x{}", hex::encode(verifier.as_slice()))
                    } else {
                        verifier.to_checksum(None)
                    };
                    body["verifier_address"] = named.into();
                }
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let (status, bytes) =
                    runtime.block_on(post_infer(state.clone(), &body.to_string()));
                prop_assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

                let digest = contract_digest(
                    state.attestor.chain_id(),
                    verifier,
                    hex_b256(&json["model_hash"]),
                    hex_b256(&json["input_hash"]),
                    hex_b256(&json["result_hash"]),
                );
                let sig_hex = json["attestation"].as_str().unwrap();
                let sig_bytes =
                    hex::decode(sig_hex.strip_prefix("0x").unwrap_or(sig_hex)).unwrap();
                let sig = alloy_primitives::Signature::try_from(sig_bytes.as_slice()).unwrap();
                let recovered = sig.recover_address_from_prehash(&digest).unwrap();
                prop_assert_eq!(recovered, state.enclave_address);
            }
        }
    }
}
