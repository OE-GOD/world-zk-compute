//! Private Input Server library
//!
//! Exposes the application router builder and core types so that
//! integration tests (and other binaries) can construct a testable
//! server without starting a real listener.

pub mod auth;
pub mod store;

use alloy::primitives::Address;
use auth::AuthRequest;
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::info;

/// Application state shared across all handlers.
pub struct AppState {
    /// Input storage
    pub store: store::InputStore,
    /// RPC URL for on-chain checks
    pub rpc_url: String,
    /// Engine contract address
    pub engine_address: Address,
    /// Skip on-chain verification (testing only)
    pub skip_chain_verification: bool,
}

// === Response Types ===

#[derive(Serialize, Deserialize, Debug)]
pub struct UploadResponse {
    pub request_id: u64,
    pub digest: String,
    pub size: usize,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct ErrorResponse {
    pub error: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct HealthResponse {
    pub status: String,
    pub inputs_stored: usize,
}

/// Build the application router with the given shared state.
///
/// This is the canonical way to construct the server for both
/// production use (in `main`) and integration tests.
pub fn build_app(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/inputs/:request_id", post(fetch_input))
        .route("/inputs/:request_id/upload", post(upload_input))
        .route("/health", get(health_check))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024)) // 10 MB limit
        .with_state(state)
}

// === Handlers ===

/// Upload input data for a request ID (admin endpoint)
/// POST /inputs/:request_id/upload
///
/// Body: raw bytes (application/octet-stream)
async fn upload_input(
    State(state): State<Arc<AppState>>,
    Path(request_id): Path<u64>,
    body: axum::body::Bytes,
) -> Result<Json<UploadResponse>, (StatusCode, Json<ErrorResponse>)> {
    if body.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Empty body".to_string(),
            }),
        ));
    }

    let size = body.len();
    // A failed write must not be answered with a digest: the uploader would
    // take the input as stored, and it would be gone after a restart. A put
    // waits for any other put and writes files, so it runs on the blocking
    // pool, not on a runtime worker.
    let put_state = state.clone();
    let stored =
        tokio::task::spawn_blocking(move || put_state.store.put(request_id, body.to_vec()))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    let digest = stored.map_err(|e| {
        if e.kind() == std::io::ErrorKind::StorageFull {
            (
                StatusCode::INSUFFICIENT_STORAGE,
                Json(ErrorResponse {
                    error: "Input store is full".to_string(),
                }),
            )
        } else {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse {
                    error: "Failed to store input".to_string(),
                }),
            )
        }
    })?;

    info!(
        "Input uploaded: request_id={}, size={}, digest={}",
        request_id,
        size,
        hex::encode(digest)
    );

    Ok(Json(UploadResponse {
        request_id,
        digest: format!("0x{}", hex::encode(digest)),
        size,
    }))
}

/// Fetch private input (authenticated prover endpoint)
/// POST /inputs/:request_id
///
/// Body: JSON AuthRequest { request_id, prover_address, timestamp, signature }
async fn fetch_input(
    State(state): State<Arc<AppState>>,
    Path(request_id): Path<u64>,
    Json(auth): Json<AuthRequest>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorResponse>)> {
    // Validate request_id matches path
    if auth.request_id != request_id {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: format!(
                    "Path request_id ({}) doesn't match body ({})",
                    request_id, auth.request_id
                ),
            }),
        ));
    }

    // Step 1: Verify signature and timestamp
    let prover_address = auth::verify_auth_request(&auth).map_err(|e| {
        (
            e.status_code(),
            Json(ErrorResponse {
                error: e.to_string(),
            }),
        )
    })?;

    // Step 2: Verify on-chain claim (unless disabled for testing)
    if !state.skip_chain_verification {
        auth::verify_on_chain_claim(
            &state.rpc_url,
            &state.engine_address,
            request_id,
            &prover_address,
        )
        .await
        .map_err(|e| {
            (
                e.status_code(),
                Json(ErrorResponse {
                    error: e.to_string(),
                }),
            )
        })?;
    }

    // Step 3: Retrieve input data (a file read in file-backed mode)
    let get_state = state.clone();
    let stored = tokio::task::spawn_blocking(move || get_state.store.get(request_id))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorResponse {
                    error: format!("No input stored for request {}", request_id),
                }),
            )
        })?;

    info!(
        "Input served: request_id={}, prover={}, size={}",
        request_id,
        prover_address,
        stored.data.len()
    );

    // Return raw bytes (same format the prover expects)
    Ok((
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
        stored.data,
    ))
}

/// Health check
/// GET /health
async fn health_check(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    // In file-backed mode this lists the storage directory.
    let inputs_stored = tokio::task::spawn_blocking(move || state.store.len())
        .await
        .unwrap_or(0);
    Json(HealthResponse {
        status: "healthy".to_string(),
        inputs_stored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::time::{Duration, Instant};
    use tower::util::ServiceExt;

    fn state_with(store: store::InputStore) -> Arc<AppState> {
        Arc::new(AppState {
            store,
            rpc_url: "http://localhost:8545".to_string(),
            engine_address: Address::ZERO,
            skip_chain_verification: true,
        })
    }

    fn upload(request_id: u64, data: &[u8]) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(format!("/inputs/{}/upload", request_id))
            .header("content-type", "application/octet-stream")
            .body(Body::from(data.to_vec()))
            .unwrap()
    }

    #[tokio::test]
    async fn test_upload_past_the_memory_limit_answers_507() {
        let app = build_app(state_with(store::InputStore::new().with_memory_limit(1000)));
        let resp = app.clone().oneshot(upload(1, &[1; 500])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let resp = app.oneshot(upload(2, &[2; 500])).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INSUFFICIENT_STORAGE);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let err: ErrorResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(err.error, "Input store is full");
    }

    /// An upload waiting for another put waits on the blocking pool: on this
    /// single-threaded runtime other requests are still answered meanwhile.
    #[tokio::test]
    async fn test_upload_waiting_for_a_put_does_not_block_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let state =
            state_with(store::InputStore::with_storage_dir(dir.path().to_path_buf()).unwrap());
        let app = build_app(state.clone());

        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let holder = {
            let state = state.clone();
            std::thread::spawn(move || {
                let _held = state.store.hold_puts();
                locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(1500));
            })
        };
        locked_rx.recv().unwrap();

        let start = Instant::now();
        let waiting = tokio::spawn(app.clone().oneshot(upload(9, b"input")));
        // Let the upload start and wait for the put lock.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let health = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert!(
            start.elapsed() < Duration::from_millis(1000),
            "the waiting upload held the runtime for {:?}",
            start.elapsed()
        );

        assert_eq!(waiting.await.unwrap().unwrap().status(), StatusCode::OK);
        holder.join().unwrap();
        assert_eq!(state.store.get(9).unwrap().data, b"input");
    }
}
