//! Health check aggregator for World ZK Compute services.
//!
//! Polls health endpoints of all configured services and provides
//! a unified status page at GET /status.
//!
//! Usage:
//!   health-aggregator
//!
//! Environment:
//!   SERVICES: comma-separated list of "name=url" pairs
//!   PORT: listen port (default 8090)
//!   POLL_INTERVAL_SECS: check interval (default 30)

use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServiceStatus {
    // Only the configured name is shown: /status is unauthenticated, and the
    // URL or the client's error text may name internal hosts or credentials.
    name: String,
    healthy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    last_checked: String,
}

#[derive(Debug, Clone, Serialize)]
struct AggregatedStatus {
    overall: String,
    services: Vec<ServiceStatus>,
    healthy_count: usize,
    total_count: usize,
}

type StatusStore = Arc<RwLock<HashMap<String, ServiceStatus>>>;

async fn check_service(client: &reqwest::Client, name: &str, url: &str) -> ServiceStatus {
    let start = std::time::Instant::now();
    let health_url = format!("{}/health", url.trim_end_matches('/'));

    let result = client.get(&health_url).send().await;

    let now = chrono_now();
    match result {
        Ok(resp) if resp.status().is_success() => ServiceStatus {
            name: name.to_string(),
            healthy: true,
            response_ms: Some(start.elapsed().as_millis() as u64),
            error: None,
            last_checked: now,
        },
        Ok(resp) => ServiceStatus {
            name: name.to_string(),
            healthy: false,
            response_ms: Some(start.elapsed().as_millis() as u64),
            error: Some(format!("HTTP {}", resp.status())),
            last_checked: now,
        },
        Err(e) => ServiceStatus {
            name: name.to_string(),
            healthy: false,
            response_ms: None,
            error: Some(error_kind(&e).to_string()),
            last_checked: now,
        },
    }
}

/// A short description of a failed check that carries no URL or address.
fn error_kind(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_connect() {
        "connection failed"
    } else {
        "request failed"
    }
}

fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    rfc3339_utc(secs)
}

/// Format seconds since the Unix epoch as an RFC 3339 UTC timestamp
/// (`YYYY-MM-DDTHH:MM:SSZ`), using the days-to-civil-date conversion from
/// Howard Hinnant's date algorithms.
fn rfc3339_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

async fn status_handler(State(store): State<StatusStore>) -> Json<AggregatedStatus> {
    let statuses = store.read().await;
    let services: Vec<ServiceStatus> = statuses.values().cloned().collect();
    let healthy_count = services.iter().filter(|s| s.healthy).count();
    let total_count = services.len();
    let overall = if total_count == 0 {
        // Nothing has been checked yet.
        "unknown"
    } else if healthy_count == total_count {
        "healthy"
    } else if healthy_count > 0 {
        "degraded"
    } else {
        "unhealthy"
    };

    Json(AggregatedStatus {
        overall: overall.to_string(),
        services,
        healthy_count,
        total_count,
    })
}

/// 200 only when every service has been checked and is healthy; 503 when
/// any is not, or before the first check has finished.
async fn health_handler(State(store): State<StatusStore>) -> (StatusCode, Json<serde_json::Value>) {
    let statuses = store.read().await;
    let all_healthy = !statuses.is_empty() && statuses.values().all(|s| s.healthy);
    let code = if all_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(serde_json::json!({
            "status": if all_healthy { "ok" } else { "degraded" },
            "services": statuses.len(),
        })),
    )
}

fn parse_services(env_val: &str) -> Vec<(String, String)> {
    env_val
        .split(',')
        .filter_map(|s| {
            let s = s.trim();
            let (name, url) = s.split_once('=')?;
            Some((name.trim().to_string(), url.trim().to_string()))
        })
        .collect()
}

#[tokio::main]
async fn main() {
    let log_format = std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".into());
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    match log_format.as_str() {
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

    let port = std::env::var("PORT").unwrap_or_else(|_| "8090".to_string());
    let poll_interval: u64 = std::env::var("POLL_INTERVAL_SECS")
        .unwrap_or_else(|_| "30".to_string())
        .parse()
        .unwrap_or(30);

    let services_env = std::env::var("SERVICES").unwrap_or_else(|_| {
        "verifier=http://localhost:3000,enclave=http://localhost:8080,operator=http://localhost:9090".to_string()
    });
    let services = parse_services(&services_env);

    let store: StatusStore = Arc::new(RwLock::new(HashMap::new()));

    // Spawn polling task
    let poll_store = store.clone();
    let poll_services = services.clone();
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        loop {
            for (name, url) in &poll_services {
                let status = check_service(&client, name, url).await;
                poll_store.write().await.insert(name.clone(), status);
            }
            tokio::time::sleep(Duration::from_secs(poll_interval)).await;
        }
    });

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/status", get(status_handler))
        .with_state(store);

    let addr = format!("0.0.0.0:{port}");
    tracing::info!(
        "Health aggregator on {addr}, polling {} services every {poll_interval}s",
        services.len()
    );

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_services() {
        let services = parse_services("api=http://localhost:3000, enclave=http://localhost:8080");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].0, "api");
        assert_eq!(services[0].1, "http://localhost:3000");
        assert_eq!(services[1].0, "enclave");
    }

    #[test]
    fn test_parse_empty() {
        let services = parse_services("");
        assert!(services.is_empty());
    }

    fn store_with(healthy: &[bool]) -> StatusStore {
        let map = healthy
            .iter()
            .enumerate()
            .map(|(i, &h)| {
                let name = format!("svc{i}");
                let status = ServiceStatus {
                    name: name.clone(),
                    healthy: h,
                    response_ms: None,
                    error: None,
                    last_checked: chrono_now(),
                };
                (name, status)
            })
            .collect();
        Arc::new(RwLock::new(map))
    }

    #[tokio::test]
    async fn test_health_is_503_unless_every_service_is_healthy() {
        // /health used to answer 200 whatever the services said.
        let (code, body) = health_handler(State(store_with(&[true, true]))).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body.0["status"], "ok");

        let (code, body) = health_handler(State(store_with(&[true, false]))).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["status"], "degraded");

        // Nothing checked yet is not healthy either.
        let (code, _) = health_handler(State(store_with(&[]))).await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        let Json(status) = status_handler(State(store_with(&[]))).await;
        assert_eq!(status.overall, "unknown");
    }

    /// A local address nothing listens on: a port the OS gave out, closed
    /// again before it is returned.
    fn closed_local_port() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        addr.to_string()
    }

    #[tokio::test]
    async fn test_failed_check_does_not_leak_url_or_error_text() {
        // /status is unauthenticated; it must not show the
        // configured URL (host, credentials, query) or the client's error.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let url = format!(
            "http://admin:s3cret@{}/internal?key=k3y",
            closed_local_port()
        );
        let status = check_service(&client, "operator", &url).await;
        assert!(!status.healthy);
        let json = serde_json::to_string(&status).unwrap();
        for leak in ["s3cret", "k3y", "127.0.0.1", "internal", "http"] {
            assert!(!json.contains(leak), "{leak} in {json}");
        }
        assert_eq!(status.name, "operator");
        assert_eq!(status.error.as_deref(), Some("connection failed"));
    }

    #[test]
    fn test_last_checked_is_rfc3339() {
        // Was "<epoch seconds>Z".
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(rfc3339_utc(1_764_460_800), "2025-11-30T00:00:00Z");
        assert_eq!(rfc3339_utc(4_102_444_800), "2100-01-01T00:00:00Z");
        let now = chrono_now();
        assert_eq!(now.len(), 20, "{now}");
        assert!(now.starts_with("20") && now.ends_with('Z'), "{now}");
        assert_eq!(&now[10..11], "T", "{now}");
    }

    #[test]
    fn test_parse_single() {
        let services = parse_services("verifier=http://localhost:3000");
        assert_eq!(services.len(), 1);
    }

    // -- Property tests --

    mod properties {
        use super::*;
        use axum::response::IntoResponse;
        use proptest::prelude::*;

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        /// Reference: the civil date of a day count since 1970-01-01, by
        /// walking years and months.
        fn civil_from_days(mut days: u64) -> (u64, u64, u64) {
            let leap =
                |y: u64| (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400);
            let mut year = 1970;
            loop {
                let len = if leap(year) { 366 } else { 365 };
                if days < len {
                    break;
                }
                days -= len;
                year += 1;
            }
            let month_lengths = [
                31,
                if leap(year) { 29 } else { 28 },
                31,
                30,
                31,
                30,
                31,
                31,
                30,
                31,
                30,
                31,
            ];
            let mut month = 1;
            for len in month_lengths {
                if days < len {
                    break;
                }
                days -= len;
                month += 1;
            }
            (year, month, days + 1)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// /health answers 200 exactly when at least one service has been
            /// checked and every one is healthy, and /status names the same
            /// state: unknown, healthy, degraded or unhealthy.
            #[test]
            fn prop_health_is_200_iff_every_checked_service_is_healthy(
                flags in prop::collection::vec(any::<bool>(), 0..8),
            ) {
                let (code, status) = runtime().block_on(async {
                    let resp = health_handler(State(store_with(&flags))).await.into_response();
                    let Json(status) = status_handler(State(store_with(&flags))).await;
                    (resp.status(), status)
                });
                let healthy = flags.iter().filter(|h| **h).count();
                let all = !flags.is_empty() && healthy == flags.len();
                prop_assert_eq!(code == StatusCode::OK, all, "{:?}", flags);
                prop_assert_eq!(code == StatusCode::SERVICE_UNAVAILABLE, !all, "{:?}", flags);
                let expected = if flags.is_empty() {
                    "unknown"
                } else if all {
                    "healthy"
                } else if healthy > 0 {
                    "degraded"
                } else {
                    "unhealthy"
                };
                prop_assert_eq!(status.overall.as_str(), expected, "{:?}", flags);
                prop_assert_eq!(status.healthy_count, healthy);
                prop_assert_eq!(status.total_count, flags.len());
            }

            /// Every time up to the end of the year 9999 is written as the
            /// RFC 3339 UTC timestamp of the same instant.
            #[test]
            fn prop_rfc3339_utc_names_the_same_instant(secs in 0u64..253_402_300_800) {
                let text = rfc3339_utc(secs);
                let (y, mo, d) = civil_from_days(secs / 86_400);
                let rem = secs % 86_400;
                let expected = format!(
                    "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z",
                    rem / 3600,
                    rem % 3600 / 60,
                    rem % 60
                );
                prop_assert_eq!(text, expected, "secs={}", secs);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// A failed check shows the service name and a short reason only:
            /// no credential, host, path or query of the configured URL.
            #[test]
            fn prop_failed_check_shows_no_part_of_the_url(
                user in "[a-z]{6,12}",
                password in "[A-Za-z0-9]{12,20}",
                path_part in "[a-z]{8,16}",
                key in "[A-Za-z0-9]{12,20}",
            ) {
                let authority = closed_local_port();
                let url = format!("http://{user}:{password}@{authority}/{path_part}?key={key}");
                let json = runtime().block_on(async {
                    let client = reqwest::Client::builder()
                        .timeout(Duration::from_secs(5))
                        .build()
                        .unwrap();
                    let status = check_service(&client, "operator", &url).await;
                    assert!(!status.healthy);
                    serde_json::to_string(&status).unwrap()
                });
                for part in [&user, &password, &path_part, &key] {
                    prop_assert!(!json.contains(part.as_str()), "{} in {}", part, json);
                }
                prop_assert!(!json.contains("127.0.0.1"), "{}", json);
            }
        }
    }
}
