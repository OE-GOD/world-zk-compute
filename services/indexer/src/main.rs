pub mod metrics;
pub mod migrations;
#[cfg(feature = "postgres")]
pub mod pg_storage;
pub mod rate_limit;
pub mod routes;
pub mod websocket;

use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder};
use alloy::rpc::types::Filter;
use axum::Router;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tee_watcher::redact::{redact_urls, url_origin};
use tee_watcher::{parse_log, TEEEvent};
use tracing::{error, info, warn};

use self::websocket::{EventBroadcaster, WsEvent};

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Config {
    pub rpc_url: String,
    pub contract_address: Address,
    pub db_path: String,
    pub db_type: String,
    pub database_url: Option<String>,
    pub port: u16,
    pub poll_interval_secs: u64,
    /// Maximum requests per IP per minute (default: 100).
    pub rate_limit_per_ip: u32,
    /// Trusted reverse proxy CIDR ranges for X-Forwarded-For header trust.
    pub trusted_proxies: rate_limit::TrustedProxyConfig,
}

/// Parse `RATE_LIMIT_PER_IP` (default 100). Zero is refused: it would make
/// the limiter reject every request.
fn parse_rate_limit_per_ip(raw: Option<&str>) -> anyhow::Result<u32> {
    let value: u32 = raw
        .unwrap_or("100")
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid RATE_LIMIT_PER_IP"))?;
    if value == 0 {
        anyhow::bail!("RATE_LIMIT_PER_IP must be at least 1 (0 would reject every request)");
    }
    Ok(value)
}

impl Config {
    /// Validate the loaded configuration. Warns if critical env vars are using
    /// defaults (which are unsuitable for production). Returns an error if any
    /// required variable is missing or invalid.
    pub fn validate(&self) -> Result<(), Vec<String>> {
        let errors: Vec<String> = Vec::new();

        // RPC_URL has no sensible default for production
        if std::env::var("RPC_URL").is_err() {
            tracing::warn!(
                "RPC_URL is not set -- using default '{}'. \
                 This is unsuitable for production.",
                self.rpc_url
            );
        }

        // CONTRACT_ADDRESS zero-address default is almost certainly wrong in production
        if std::env::var("CONTRACT_ADDRESS").is_err() {
            tracing::warn!(
                "CONTRACT_ADDRESS is not set -- using zero address. \
                 This is unsuitable for production."
            );
        }

        // Admin endpoints require ADMIN_API_KEY to be set
        if std::env::var("ADMIN_API_KEY").map_or(true, |k| k.is_empty()) {
            tracing::warn!(
                "ADMIN_API_KEY is not set -- admin endpoints (/admin/reset) \
                 will not be registered."
            );
        } else {
            tracing::info!("Admin endpoints enabled (ADMIN_API_KEY is configured).");
        }

        if !errors.is_empty() {
            for msg in &errors {
                tracing::error!("{}", msg);
            }
            return Err(errors);
        }

        Ok(())
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let rpc_url =
            std::env::var("RPC_URL").unwrap_or_else(|_| "http://localhost:8545".to_string());
        let contract_address: Address = std::env::var("CONTRACT_ADDRESS")
            .unwrap_or_else(|_| "0x0000000000000000000000000000000000000000".to_string())
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid CONTRACT_ADDRESS"))?;
        let db_path = std::env::var("DB_PATH").unwrap_or_else(|_| "./indexer.db".to_string());
        let db_type = std::env::var("DB_TYPE").unwrap_or_else(|_| "sqlite".to_string());
        let database_url = std::env::var("DATABASE_URL").ok();
        let port: u16 = std::env::var("PORT")
            .unwrap_or_else(|_| "8081".to_string())
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid PORT"))?;
        let poll_interval_secs: u64 = std::env::var("POLL_INTERVAL_SECS")
            .unwrap_or_else(|_| "12".to_string())
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid POLL_INTERVAL_SECS"))?;
        let rate_limit_per_ip =
            parse_rate_limit_per_ip(std::env::var("RATE_LIMIT_PER_IP").ok().as_deref())?;
        let trusted_proxies = std::env::var("TRUSTED_PROXIES")
            .ok()
            .map(|s| rate_limit::TrustedProxyConfig::from_env_str(&s))
            .unwrap_or_default();
        Ok(Self {
            rpc_url,
            contract_address,
            db_path,
            db_type,
            database_url,
            port,
            poll_interval_secs,
            rate_limit_per_ip,
            trusted_proxies,
        })
    }
}

// ---------------------------------------------------------------------------
// Storage trait
// ---------------------------------------------------------------------------

/// Trait abstracting the persistence layer so backends are swappable
/// (SQLite now, Postgres later).
pub trait Storage: Send + Sync {
    fn insert_result(
        &self,
        id: &str,
        model_hash: &str,
        input_hash: &str,
        submitter: &str,
        block_number: u64,
    ) -> anyhow::Result<usize>;

    fn update_result_status(
        &self,
        id: &str,
        status: &str,
        challenger: Option<&str>,
    ) -> anyhow::Result<usize>;

    fn get_result(&self, id: &str) -> anyhow::Result<Option<ResultRow>>;

    fn list_results(&self, filter: &ResultFilter) -> anyhow::Result<Vec<ResultRow>>;

    /// Count results matching the given filter (ignoring limit/offset).
    fn count_results(&self, filter: &ResultFilter) -> anyhow::Result<u64>;

    fn get_stats(&self) -> anyhow::Result<StatsResponse>;

    fn get_last_indexed_block(&self) -> u64;

    fn set_last_indexed_block(&self, block: u64) -> anyhow::Result<()>;

    fn get_total_results(&self) -> u64;

    fn apply_event(&self, event: &TEEEvent) -> anyhow::Result<()>;

    /// Returns `true` if the storage backend is healthy.
    /// Implementations should return `false` after unrecoverable errors
    /// such as mutex lock poisoning.
    fn is_healthy(&self) -> bool {
        true
    }

    /// Run a lightweight connectivity check against the database.
    ///
    /// Returns `Ok(())` if the database is reachable and can execute a
    /// trivial query, or an error describing the failure.
    fn check_connectivity(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Attempt to reset the lock-poisoned state so the service can recover.
    /// Returns `true` if the reset was performed, `false` if not supported.
    fn reset_lock_state(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// SQLite storage implementation
// ---------------------------------------------------------------------------

pub struct SqliteStorage {
    conn: Mutex<Connection>,
    /// Set to `true` when a mutex lock-poisoning event is detected.
    /// Once set, the `/health` endpoint will report degraded status.
    lock_poisoned: AtomicBool,
}

impl SqliteStorage {
    pub fn open(path: &str) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        let storage = Self {
            conn: Mutex::new(conn),
            lock_poisoned: AtomicBool::new(false),
        };
        storage.init_tables()?;
        Ok(storage)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        let conn = Connection::open_in_memory()?;
        let storage = Self {
            conn: Mutex::new(conn),
            lock_poisoned: AtomicBool::new(false),
        };
        storage.init_tables()?;
        Ok(storage)
    }

    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Connection>> {
        match self.conn.lock() {
            Ok(guard) => Ok(guard),
            Err(poisoned) => {
                // Recover from a poisoned mutex: another thread panicked while
                // holding the lock. The SQLite connection itself is likely still
                // usable (the panic may have been caused by application logic,
                // not a corrupt connection). Log the event and flag it for
                // the /health endpoint, but keep serving.
                tracing::error!(
                    "Storage mutex was poisoned (a thread panicked while holding the lock). \
                     Recovering inner connection."
                );
                self.lock_poisoned.store(true, Ordering::SeqCst);
                Ok(poisoned.into_inner())
            }
        }
    }

    /// Run pending database migrations.
    pub fn run_migrations(&self) -> anyhow::Result<()> {
        let conn = self.lock()?;
        migrations::run_migrations_sqlite(&conn)
    }

    fn init_tables(&self) -> anyhow::Result<()> {
        let conn = self.lock()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS results (
                id              TEXT PRIMARY KEY,
                model_hash      TEXT NOT NULL,
                input_hash      TEXT NOT NULL,
                output          TEXT NOT NULL DEFAULT '',
                submitter       TEXT NOT NULL,
                status          TEXT NOT NULL DEFAULT 'submitted',
                block_number    INTEGER NOT NULL DEFAULT 0,
                timestamp       INTEGER NOT NULL DEFAULT 0,
                challenger      TEXT
            );
            CREATE TABLE IF NOT EXISTS indexer_state (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )?;
        Ok(())
    }
}

fn row_to_result(row: &rusqlite::Row) -> rusqlite::Result<ResultRow> {
    Ok(ResultRow {
        id: row.get(0)?,
        model_hash: row.get(1)?,
        input_hash: row.get(2)?,
        output: row.get(3)?,
        submitter: row.get(4)?,
        status: row.get(5)?,
        block_number: row.get(6)?,
        timestamp: row.get(7)?,
        challenger: row.get(8)?,
    })
}

impl Storage for SqliteStorage {
    fn insert_result(
        &self,
        id: &str,
        model_hash: &str,
        input_hash: &str,
        submitter: &str,
        block_number: u64,
    ) -> anyhow::Result<usize> {
        let conn = self.lock()?;
        Ok(conn.execute(
            "INSERT OR IGNORE INTO results (id, model_hash, input_hash, submitter, status, block_number)
             VALUES (?1, ?2, ?3, ?4, 'submitted', ?5)",
            params![id, model_hash, input_hash, submitter, block_number],
        )?)
    }

    fn update_result_status(
        &self,
        id: &str,
        status: &str,
        challenger: Option<&str>,
    ) -> anyhow::Result<usize> {
        let conn = self.lock()?;
        Ok(if let Some(c) = challenger {
            conn.execute(
                "UPDATE results SET status = ?1, challenger = ?2 WHERE id = ?3",
                params![status, c, id],
            )?
        } else {
            conn.execute(
                "UPDATE results SET status = ?1 WHERE id = ?2",
                params![status, id],
            )?
        })
    }

    fn get_result(&self, id: &str) -> anyhow::Result<Option<ResultRow>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT id, model_hash, input_hash, output, submitter, status, block_number, timestamp, challenger
             FROM results WHERE id = ?1",
        )?;
        let mut rows = stmt.query_map(params![id], row_to_result)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    fn list_results(&self, filter: &ResultFilter) -> anyhow::Result<Vec<ResultRow>> {
        let conn = self.lock()?;
        let mut sql = String::from(
            "SELECT id, model_hash, input_hash, output, submitter, status, block_number, timestamp, challenger
             FROM results WHERE 1=1",
        );
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(ref status) = filter.status {
            param_values.push(Box::new(status.clone()));
            sql.push_str(&format!(" AND status = ?{}", param_values.len()));
        }
        if let Some(ref submitter) = filter.submitter {
            param_values.push(Box::new(submitter.clone()));
            sql.push_str(&format!(" AND submitter = ?{}", param_values.len()));
        }
        if let Some(ref model_hash) = filter.model_hash {
            param_values.push(Box::new(model_hash.clone()));
            sql.push_str(&format!(" AND model_hash = ?{}", param_values.len()));
        }

        // Cursor-based pagination: skip rows up to and including the cursor ID.
        // Works with the default sort order (block_number DESC, id ASC).
        if let Some(ref after_id) = filter.after_id {
            param_values.push(Box::new(after_id.clone()));
            let p = param_values.len();
            sql.push_str(&format!(
                " AND (block_number < (SELECT block_number FROM results WHERE id = ?{p}) \
                 OR (block_number = (SELECT block_number FROM results WHERE id = ?{p}) \
                 AND id > ?{p}))"
            ));
        }

        // Sorting: whitelist allowed columns to prevent SQL injection.
        // Only pre-approved column names are emitted; user input is never
        // interpolated into the query string.
        let order_col = match filter.sort_by.as_deref() {
            Some("block_number") => "block_number",
            Some("submitted_at") => "timestamp",
            Some("status") => "status",
            Some("submitter") => "submitter",
            _ => "block_number",
        };
        let order_dir = match filter.sort_order.as_deref() {
            Some("asc") => "ASC",
            Some("desc") => "DESC",
            _ => "DESC",
        };
        sql.push_str(&format!(" ORDER BY {order_col} {order_dir}, id ASC"));

        // Clamp limit to [1, 1000] with default 100 to prevent abuse.
        let limit = filter.limit.unwrap_or(100).clamp(1, 1000);
        param_values.push(Box::new(limit as i64));
        sql.push_str(&format!(" LIMIT ?{}", param_values.len()));

        // Offset-based pagination (mutually exclusive with after_id).
        // Offset is u32 so always >= 0; no overflow risk from user input.
        if filter.after_id.is_none() {
            if let Some(offset) = filter.offset {
                if offset > 0 {
                    param_values.push(Box::new(offset as i64));
                    sql.push_str(&format!(" OFFSET ?{}", param_values.len()));
                }
            }
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let rows = stmt.query_map(params_ref.as_slice(), row_to_result)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn count_results(&self, filter: &ResultFilter) -> anyhow::Result<u64> {
        let conn = self.lock()?;
        let mut sql = String::from("SELECT COUNT(*) FROM results WHERE 1=1");
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

        if let Some(ref status) = filter.status {
            param_values.push(Box::new(status.clone()));
            sql.push_str(&format!(" AND status = ?{}", param_values.len()));
        }
        if let Some(ref submitter) = filter.submitter {
            param_values.push(Box::new(submitter.clone()));
            sql.push_str(&format!(" AND submitter = ?{}", param_values.len()));
        }
        if let Some(ref model_hash) = filter.model_hash {
            param_values.push(Box::new(model_hash.clone()));
            sql.push_str(&format!(" AND model_hash = ?{}", param_values.len()));
        }

        let mut stmt = conn.prepare(&sql)?;
        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|p| p.as_ref()).collect();
        let count: i64 = stmt.query_row(params_ref.as_slice(), |r| r.get(0))?;
        Ok(count as u64)
    }

    fn get_stats(&self) -> anyhow::Result<StatsResponse> {
        let conn = self.lock()?;
        let total_submitted: i64 = conn.query_row(
            "SELECT COUNT(*) FROM results WHERE status = 'submitted'",
            [],
            |r| r.get(0),
        )?;
        let total_challenged: i64 = conn.query_row(
            "SELECT COUNT(*) FROM results WHERE status = 'challenged'",
            [],
            |r| r.get(0),
        )?;
        let total_finalized: i64 = conn.query_row(
            "SELECT COUNT(*) FROM results WHERE status = 'finalized'",
            [],
            |r| r.get(0),
        )?;
        let total_resolved: i64 = conn.query_row(
            "SELECT COUNT(*) FROM results WHERE status = 'resolved'",
            [],
            |r| r.get(0),
        )?;
        Ok(StatsResponse {
            total_submitted: total_submitted as u64,
            total_challenged: total_challenged as u64,
            total_finalized: total_finalized as u64,
            total_resolved: total_resolved as u64,
        })
    }

    fn get_last_indexed_block(&self) -> u64 {
        let conn = match self.lock() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(
                    "Lock poisoned in get_last_indexed_block - returning 0: {}",
                    e
                );
                self.lock_poisoned.store(true, Ordering::SeqCst);
                return 0;
            }
        };
        conn.query_row(
            "SELECT value FROM indexer_state WHERE key = 'last_indexed_block'",
            [],
            |r| {
                let v: String = r.get(0)?;
                Ok(v.parse::<u64>().unwrap_or(0))
            },
        )
        .unwrap_or(0)
    }

    fn set_last_indexed_block(&self, block: u64) -> anyhow::Result<()> {
        let conn = self.lock()?;
        conn.execute(
            "INSERT OR REPLACE INTO indexer_state (key, value) VALUES ('last_indexed_block', ?1)",
            params![block.to_string()],
        )?;
        Ok(())
    }

    fn get_total_results(&self) -> u64 {
        let conn = match self.lock() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("Lock poisoned in get_total_results - returning 0: {}", e);
                self.lock_poisoned.store(true, Ordering::SeqCst);
                return 0;
            }
        };
        conn.query_row("SELECT COUNT(*) FROM results", [], |r| {
            let v: i64 = r.get(0)?;
            Ok(v as u64)
        })
        .unwrap_or(0)
    }

    fn apply_event(&self, event: &TEEEvent) -> anyhow::Result<()> {
        match event {
            TEEEvent::ResultSubmitted {
                result_id,
                model_hash,
                input_hash,
                submitter,
                block_number,
            } => {
                self.insert_result(
                    &format!("{result_id:#x}"),
                    &format!("{model_hash:#x}"),
                    &format!("{input_hash:#x}"),
                    &format!("{submitter:#x}"),
                    *block_number,
                )?;
            }
            TEEEvent::ResultChallenged {
                result_id,
                challenger,
            } => {
                self.update_result_status(
                    &format!("{result_id:#x}"),
                    "challenged",
                    Some(&format!("{challenger:#x}")),
                )?;
            }
            TEEEvent::ResultFinalized { result_id } => {
                self.update_result_status(&format!("{result_id:#x}"), "finalized", None)?;
            }
            TEEEvent::ResultExpired { result_id } => {
                self.update_result_status(&format!("{result_id:#x}"), "finalized", None)?;
            }
            TEEEvent::DisputeResolved {
                result_id,
                prover_won: _,
            } => {
                self.update_result_status(&format!("{result_id:#x}"), "resolved", None)?;
            }
        }
        Ok(())
    }

    fn is_healthy(&self) -> bool {
        !self.lock_poisoned.load(Ordering::SeqCst)
    }

    fn check_connectivity(&self) -> anyhow::Result<()> {
        let conn = self.lock()?;
        let _: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
        Ok(())
    }

    fn reset_lock_state(&self) -> bool {
        self.lock_poisoned.store(false, Ordering::SeqCst);
        tracing::info!("Lock-poisoned flag has been reset via admin endpoint");
        true
    }
}

// ---------------------------------------------------------------------------
// Event watcher
// ---------------------------------------------------------------------------

/// Convert a [`TEEEvent`] into a [`WsEvent`] for WebSocket broadcasting.
fn tee_event_to_ws_event(event: &TEEEvent) -> WsEvent {
    match event {
        TEEEvent::ResultSubmitted {
            result_id,
            model_hash,
            input_hash,
            submitter,
            block_number,
        } => WsEvent {
            event_type: "ResultSubmitted".to_string(),
            data: serde_json::json!({
                "result_id": format!("{result_id:#x}"),
                "model_hash": format!("{model_hash:#x}"),
                "input_hash": format!("{input_hash:#x}"),
                "submitter": format!("{submitter:#x}"),
                "block_number": block_number,
            }),
        },
        TEEEvent::ResultChallenged {
            result_id,
            challenger,
        } => WsEvent {
            event_type: "ResultChallenged".to_string(),
            data: serde_json::json!({
                "result_id": format!("{result_id:#x}"),
                "challenger": format!("{challenger:#x}"),
            }),
        },
        TEEEvent::ResultFinalized { result_id } => WsEvent {
            event_type: "ResultFinalized".to_string(),
            data: serde_json::json!({
                "result_id": format!("{result_id:#x}"),
            }),
        },
        TEEEvent::ResultExpired { result_id } => WsEvent {
            event_type: "ResultExpired".to_string(),
            data: serde_json::json!({
                "result_id": format!("{result_id:#x}"),
            }),
        },
        TEEEvent::DisputeResolved {
            result_id,
            prover_won,
        } => WsEvent {
            event_type: "DisputeResolved".to_string(),
            data: serde_json::json!({
                "result_id": format!("{result_id:#x}"),
                "prover_won": prover_won,
            }),
        },
    }
}

async fn poll_and_index(
    rpc_url: &str,
    contract_address: Address,
    storage: &dyn Storage,
    broadcaster: &EventBroadcaster,
) -> anyhow::Result<()> {
    let from_block = storage.get_last_indexed_block();

    let provider = ProviderBuilder::new().connect_http(rpc_url.parse()?);
    let latest = provider.get_block_number().await?;

    if from_block > latest {
        return Ok(());
    }

    let filter = Filter::new()
        .address(contract_address)
        .from_block(from_block)
        .to_block(latest);

    let logs = provider.get_logs(&filter).await?;
    let events: Vec<(Option<u64>, TEEEvent)> = logs
        .iter()
        .filter_map(|log| parse_log(log).map(|event| (log.block_number, event)))
        .collect();

    for (block, event) in &events {
        if let Err(e) = storage.apply_event(event) {
            return Err(stop_at_failed_event(storage, *block, e));
        }
        // Broadcast to WebSocket clients
        let ws_event = tee_event_to_ws_event(event);
        broadcaster.broadcast(ws_event);
    }
    storage.set_last_indexed_block(latest + 1)?;

    if !events.is_empty() {
        info!(
            "indexed {} events in blocks {}..{}",
            events.len(),
            from_block,
            latest
        );
    }

    Ok(())
}

/// Move the cursor to the block of an event that could not be written, so the
/// next poll starts there. Without a block number the cursor stays where it is.
/// Returns the error for the poll loop.
fn stop_at_failed_event(
    storage: &dyn Storage,
    block: Option<u64>,
    error: anyhow::Error,
) -> anyhow::Error {
    let Some(block) = block else {
        return anyhow::anyhow!("failed to apply event (no block number): {error}");
    };
    if let Err(e) = storage.set_last_indexed_block(block) {
        error!("failed to move the cursor to block {}: {}", block, e);
    }
    anyhow::anyhow!("failed to apply event in block {block}: {error}")
}

// ---------------------------------------------------------------------------
// API types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultRow {
    pub id: String,
    pub model_hash: String,
    pub input_hash: String,
    pub output: String,
    pub submitter: String,
    pub status: String,
    pub block_number: i64,
    pub timestamp: i64,
    pub challenger: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ResultFilter {
    pub status: Option<String>,
    pub submitter: Option<String>,
    pub model_hash: Option<String>,
    pub limit: Option<u32>,
    /// Numeric offset for pagination.
    pub offset: Option<u32>,
    /// Cursor-based pagination: return results after this ID.
    /// Mutually exclusive with `offset`.
    pub after_id: Option<String>,
    /// Column to sort by. Allowed: `block_number`, `submitted_at`, `status`, `submitter`.
    pub sort_by: Option<String>,
    /// Sort direction. Allowed: `asc`, `desc` (default `desc`).
    pub sort_order: Option<String>,
}

/// Paginated response wrapper returned by the list results endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaginatedResponse<T> {
    pub data: Vec<T>,
    pub total: u64,
    pub limit: u32,
    pub offset: u32,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsResponse {
    pub total_submitted: u64,
    pub total_challenged: u64,
    pub total_finalized: u64,
    pub total_resolved: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub last_indexed_block: u64,
    pub total_results: u64,
}

/// Response body for the `/ready` readiness probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadinessResponse {
    pub ready: bool,
    pub last_indexed_block: u64,
    /// Human-readable reason when `ready` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) storage: Arc<dyn Storage>,
    #[allow(dead_code)] // stored for lifetime management; websocket routes receive it separately
    pub(crate) broadcaster: Arc<EventBroadcaster>,
    /// The rate limiter's trusted proxies, so that handlers that log a client
    /// address name it the way the rate limiter counts it.
    pub(crate) trusted_proxies: rate_limit::TrustedProxyConfig,
}

// ---------------------------------------------------------------------------
// App builder (delegates to routes module)
// ---------------------------------------------------------------------------

/// Router with the default rate limit and no background cleanup, for tests.
#[cfg(test)]
pub fn build_app(storage: Arc<dyn Storage>, broadcaster: Arc<EventBroadcaster>) -> Router {
    routes::build_app(
        storage,
        broadcaster,
        rate_limit::RateLimitLayer::new_without_cleanup(
            rate_limit::RateLimitConfig::default(),
            rate_limit::TrustedProxyConfig::default(),
        ),
    )
}

/// The production router. Its rate limiter drops idle clients' buckets in
/// the background, so it must be built inside the tokio runtime.
pub fn build_app_with_rate_limit(
    storage: Arc<dyn Storage>,
    broadcaster: Arc<EventBroadcaster>,
    rate_limit_config: rate_limit::RateLimitConfig,
    trusted_proxies: rate_limit::TrustedProxyConfig,
) -> Router {
    routes::build_app(
        storage,
        broadcaster,
        rate_limit::RateLimitLayer::new(rate_limit_config, trusted_proxies),
    )
}

// ---------------------------------------------------------------------------
// Graceful shutdown
// ---------------------------------------------------------------------------

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            tracing::warn!("failed to install SIGTERM handler, using ctrl-c only");
            ctrl_c.await.ok();
            info!("shutting down gracefully");
            return;
        };
        tokio::select! {
            _ = ctrl_c => { info!("received SIGINT"); }
            _ = sigterm.recv() => { info!("received SIGTERM"); }
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await.ok();
    }

    info!("shutting down gracefully");
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

const USAGE: &str = "\
Usage: tee-indexer [--help | --version]

Indexes TEEMLVerifier events into a database and serves them over HTTP and
WebSocket. Without arguments the server starts; it is configured by environment
variables:

  RPC_URL                    JSON-RPC endpoint (default http://localhost:8545)
  CONTRACT_ADDRESS           TEEMLVerifier contract (default: the zero address)
  POLL_INTERVAL_SECS         Seconds between polls (default 12)
  PORT                       Port to listen on (default 8081)
  DB_TYPE                    sqlite or postgres (default sqlite)
  DB_PATH                    SQLite database file (default ./indexer.db)
  DATABASE_URL               Postgres URL, required when DB_TYPE=postgres;
                             add ?sslmode=require (or verify-full) for TLS
  DB_MAX_CONNECTIONS, DB_MIN_CONNECTIONS, DB_ACQUIRE_TIMEOUT_SECS,
  DB_MAX_LIFETIME_SECS, DB_IDLE_TIMEOUT_SECS
                             Postgres connection pool
  API_KEY                    Key that API requests must carry (default: none needed)
  ADMIN_API_KEY              Key for the admin endpoints (default: none, no such
                             endpoints)
  RATE_LIMIT_PER_IP          Requests per IP per minute (default 100)
  TRUSTED_PROXIES            CIDR ranges of the proxies in front; behind them a
                             client is the right-most X-Forwarded-For address
                             outside these ranges (HTTP and WebSocket limits)
  MAX_WS_CONNECTIONS         WebSocket connections in total (default 100)
  MAX_WS_CONNECTIONS_PER_IP  WebSocket connections per IP (default 5)
  LOG_FORMAT                 json, or anything else for text (default json)
  RUST_LOG                   Log filter (default info)
";

/// What the command line asks for.
enum Command {
    Serve,
    Help,
    Version,
}

/// Parse the command line (without the program name). An argument that is not
/// known is returned as the error.
fn parse_args(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Command, String> {
    let mut command = Command::Serve;
    for arg in args {
        let requested = match arg.to_str() {
            Some("--help" | "-h") => Command::Help,
            Some("--version" | "-V") => Command::Version,
            _ => return Err(arg.to_string_lossy().into_owned()),
        };
        // The first one counts.
        if matches!(command, Command::Serve) {
            command = requested;
        }
    }
    Ok(command)
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match parse_args(std::env::args_os().skip(1)) {
        Ok(Command::Serve) => {}
        Ok(Command::Help) => {
            print!("{USAGE}");
            return Ok(());
        }
        Ok(Command::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Err(arg) => {
            eprintln!("error: unexpected argument {arg:?} (try --help)");
            std::process::exit(2);
        }
    }

    let log_format = std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".into());
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());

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

    let config = Config::from_env()?;

    // Pre-flight validation: warn about defaults unsuitable for production.
    if let Err(missing) = config.validate() {
        for msg in &missing {
            error!("Config validation: {}", msg);
        }
        std::process::exit(1);
    }

    let start_time = std::time::Instant::now();

    info!("tee-indexer starting");
    info!("  rpc_url:          {}", url_origin(&config.rpc_url));
    info!("  contract_address: {:#x}", config.contract_address);
    info!("  db_type:          {}", config.db_type);
    info!("  db_path:          {}", config.db_path);
    info!("  port:             {}", config.port);

    let storage: Arc<dyn Storage> = match config.db_type.to_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => {
            let url = config
                .database_url
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required when DB_TYPE=postgres"))?;
            info!("  database_url:     {}", url_origin(url));
            #[cfg(feature = "postgres")]
            {
                let pool_config = pg_storage::PgStorageConfig::from_env();
                let pg = pg_storage::PgStorage::connect_with_config(url, pool_config).await?;
                migrations::run_migrations_pg(pg.pool()).await?;
                Arc::new(pg) as Arc<dyn Storage>
            }
            #[cfg(not(feature = "postgres"))]
            {
                anyhow::bail!(
                    "Postgres backend requires the 'postgres' feature. \
                     Rebuild with: cargo build --features postgres"
                );
            }
        }
        _ => {
            info!("  storage backend:  sqlite ({})", config.db_path);
            let sqlite = SqliteStorage::open(&config.db_path)?;
            sqlite.run_migrations()?;
            Arc::new(sqlite)
        }
    };
    let broadcaster = Arc::new(EventBroadcaster::new(256));

    info!("  max_ws_connections: {}", broadcaster.max_connections());
    info!("  max_ws_per_ip:    {}", broadcaster.max_per_ip());
    info!("  rate_limit_per_ip: {} req/min", config.rate_limit_per_ip);
    info!(
        "  trusted_proxies: {}",
        std::env::var("TRUSTED_PROXIES")
            .unwrap_or_else(|_| "(none -- XFF headers ignored)".to_string())
    );
    if std::env::var("API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
        .is_some()
    {
        info!("  api_key_auth:   enabled");
    } else {
        info!("  api_key_auth:   disabled (set API_KEY to enable)");
    }

    let rl_config = rate_limit::RateLimitConfig {
        max_requests: config.rate_limit_per_ip,
        window: std::time::Duration::from_secs(60),
    };
    let app = build_app_with_rate_limit(
        storage.clone(),
        broadcaster.clone(),
        rl_config,
        config.trusted_proxies.clone(),
    );

    // Spawn the event polling loop with shutdown support and circuit breaker.
    //
    // On consecutive RPC failures the loop backs off exponentially:
    //   sleep = base_interval * min(2^consecutive_failures, MAX_BACKOFF_MULTIPLIER)
    // This caps the sleep at 60x the base interval (e.g. 12s * 60 = 720s = 12 min).
    // On success the backoff resets immediately.
    //
    // Logging is throttled: failures 1 and 2 log at WARN, the third at ERROR
    // when the circuit breaker opens, then every fifth at ERROR. This prevents
    // log flooding during extended outages.
    const MAX_BACKOFF_MULTIPLIER: u64 = 60;
    const CIRCUIT_BREAKER_THRESHOLD: u32 = 3;

    let poll_storage = storage.clone();
    let poll_broadcaster = broadcaster.clone();
    let poll_rpc = config.rpc_url.clone();
    let poll_addr = config.contract_address;
    let poll_interval = config.poll_interval_secs;
    let (poll_shutdown_tx, mut poll_shutdown_rx) = tokio::sync::watch::channel(false);
    let poll_handle = tokio::spawn(async move {
        let base = std::time::Duration::from_secs(poll_interval);
        let mut consecutive_failures: u32 = 0;
        loop {
            // Compute the sleep duration with exponential backoff on failures.
            let multiplier = if consecutive_failures == 0 {
                1u64
            } else {
                2u64.saturating_pow(consecutive_failures)
                    .min(MAX_BACKOFF_MULTIPLIER)
            };
            let sleep_dur = base.saturating_mul(multiplier as u32);

            tokio::select! {
                _ = tokio::time::sleep(sleep_dur) => {
                    match poll_and_index(
                        &poll_rpc,
                        poll_addr,
                        poll_storage.as_ref(),
                        &poll_broadcaster,
                    )
                    .await
                    {
                        Ok(()) => {
                            if consecutive_failures >= CIRCUIT_BREAKER_THRESHOLD {
                                info!(
                                    "poll RECOVERED after {} consecutive failure(s) — \
                                     circuit breaker closed, restoring base interval ({}s)",
                                    consecutive_failures, poll_interval
                                );
                            } else if consecutive_failures > 0 {
                                info!(
                                    "poll recovered after {} failure(s); \
                                     restoring base interval ({}s)",
                                    consecutive_failures, poll_interval
                                );
                            }
                            consecutive_failures = 0;
                        }
                        Err(e) => {
                            // The error names the RPC URL, which can hold an API key.
                            let e = redact_urls(&e.to_string());
                            let prev_failures = consecutive_failures;
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            let next_multiplier =
                                2u64.saturating_pow(consecutive_failures)
                                    .min(MAX_BACKOFF_MULTIPLIER);
                            let next_sleep = base.saturating_mul(next_multiplier as u32);

                            if consecutive_failures == CIRCUIT_BREAKER_THRESHOLD {
                                // Announce circuit breaker opening
                                error!(
                                    consecutive_failures = consecutive_failures,
                                    "poll circuit breaker OPEN — {} consecutive failures; \
                                     suppressing per-failure logging. Next retry in {:?}. \
                                     Error: {}",
                                    consecutive_failures, next_sleep, e
                                );
                            } else if consecutive_failures < CIRCUIT_BREAKER_THRESHOLD {
                                // Still within threshold — log every failure
                                warn!(
                                    consecutive_failures = consecutive_failures,
                                    "poll error (failures: {}): {}; next retry in {:?}",
                                    consecutive_failures, e, next_sleep
                                );
                            } else if consecutive_failures.is_multiple_of(5) {
                                // Circuit open — log every 5th failure to reduce noise
                                error!(
                                    consecutive_failures = consecutive_failures,
                                    "poll still failing ({} consecutive); \
                                     next retry in {:?}. Latest: {}",
                                    consecutive_failures, next_sleep, e
                                );
                            }
                            let _ = prev_failures; // suppress unused warning
                        }
                    }
                }
                _ = poll_shutdown_rx.changed() => {
                    info!("poll loop received shutdown signal");
                    break;
                }
            }
        }
    });

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{}", config.port)).await?;
    info!("listening on 0.0.0.0:{}", config.port);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    // Signal the poll loop to stop and wait for it
    let _ = poll_shutdown_tx.send(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), poll_handle).await;

    // Log shutdown metrics: uptime, final indexed block, total results
    let uptime_secs = start_time.elapsed().as_secs();
    let final_block = storage.get_last_indexed_block();
    let total_results = storage.get_total_results();
    info!(
        uptime_secs = uptime_secs,
        last_indexed_block = final_block,
        total_results = total_results,
        "tee-indexer stopped (uptime: {}s, final indexed block: {}, total results: {})",
        uptime_secs,
        final_block,
        total_results
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::B256;
    use axum::body::Body;
    use axum::http::StatusCode;
    use http_body_util::BodyExt;
    use tee_watcher::{
        topic_dispute_resolved, topic_result_challenged, topic_result_expired,
        topic_result_finalized, topic_result_submitted,
    };
    use tower::ServiceExt;

    #[test]
    fn test_parse_rate_limit_per_ip_rejects_zero() {
        assert_eq!(parse_rate_limit_per_ip(None).unwrap(), 100);
        assert_eq!(parse_rate_limit_per_ip(Some("1")).unwrap(), 1);
        assert!(parse_rate_limit_per_ip(Some("abc")).is_err());
        let err = parse_rate_limit_per_ip(Some("0")).unwrap_err();
        assert!(err.to_string().contains("at least 1"), "{err}");
    }

    fn test_storage() -> Arc<dyn Storage> {
        Arc::new(SqliteStorage::open_in_memory().unwrap())
    }

    fn test_broadcaster() -> Arc<EventBroadcaster> {
        Arc::new(EventBroadcaster::with_max_connections(64, 100))
    }

    // -- Event to WebSocket conversion --

    /// `0x` followed by `byte` in hex, `n` times.
    fn hex_of(byte: u8, n: usize) -> String {
        format!("0x{}", format!("{byte:02x}").repeat(n))
    }

    #[test]
    fn test_tee_event_to_ws_event_each_kind() {
        let cases = [
            (
                TEEEvent::ResultSubmitted {
                    result_id: B256::from([0x11; 32]),
                    model_hash: B256::from([0x22; 32]),
                    input_hash: B256::from([0x33; 32]),
                    submitter: Address::from([0xab; 20]),
                    block_number: 77,
                },
                "ResultSubmitted",
                serde_json::json!({
                    "result_id": hex_of(0x11, 32),
                    "model_hash": hex_of(0x22, 32),
                    "input_hash": hex_of(0x33, 32),
                    "submitter": hex_of(0xab, 20),
                    "block_number": 77,
                }),
            ),
            (
                TEEEvent::ResultChallenged {
                    result_id: B256::from([0x55; 32]),
                    challenger: Address::from([0xcd; 20]),
                },
                "ResultChallenged",
                serde_json::json!({
                    "result_id": hex_of(0x55, 32),
                    "challenger": hex_of(0xcd, 20),
                }),
            ),
            (
                TEEEvent::ResultFinalized {
                    result_id: B256::from([0x77; 32]),
                },
                "ResultFinalized",
                serde_json::json!({ "result_id": hex_of(0x77, 32) }),
            ),
            (
                TEEEvent::ResultExpired {
                    result_id: B256::from([0x88; 32]),
                },
                "ResultExpired",
                serde_json::json!({ "result_id": hex_of(0x88, 32) }),
            ),
            (
                TEEEvent::DisputeResolved {
                    result_id: B256::from([0x99; 32]),
                    prover_won: true,
                },
                "DisputeResolved",
                serde_json::json!({ "result_id": hex_of(0x99, 32), "prover_won": true }),
            ),
            (
                TEEEvent::DisputeResolved {
                    result_id: B256::from([0xaa; 32]),
                    prover_won: false,
                },
                "DisputeResolved",
                serde_json::json!({ "result_id": hex_of(0xaa, 32), "prover_won": false }),
            ),
        ];

        // Convert and broadcast each event, as poll_and_index does.
        let broadcaster = EventBroadcaster::new(64);
        let mut rx = broadcaster.subscribe();
        for (event, event_type, data) in &cases {
            let ws_event = tee_event_to_ws_event(event);
            assert_eq!(ws_event.event_type, *event_type);
            assert_eq!(ws_event.data, *data, "data of {event_type}");
            broadcaster.broadcast(ws_event);
        }
        for (_, event_type, data) in &cases {
            let received = rx.try_recv().unwrap();
            assert_eq!(received.event_type, *event_type);
            assert_eq!(received.data, *data);
        }
    }

    // -- Database CRUD tests --

    #[test]
    fn test_sqlite_insert_and_get_result() {
        let s = test_storage();
        s.insert_result("0xabc", "0xmodel", "0xinput", "0xsubmitter", 100)
            .unwrap();

        let row = s.get_result("0xabc").unwrap().unwrap();
        assert_eq!(row.id, "0xabc");
        assert_eq!(row.model_hash, "0xmodel");
        assert_eq!(row.input_hash, "0xinput");
        assert_eq!(row.submitter, "0xsubmitter");
        assert_eq!(row.status, "submitted");
        assert_eq!(row.block_number, 100);
        assert!(row.challenger.is_none());
    }

    #[test]
    fn test_get_result_not_found() {
        let s = test_storage();
        let row = s.get_result("0xnonexistent").unwrap();
        assert!(row.is_none());
    }

    #[test]
    fn test_update_result_status() {
        let s = test_storage();
        s.insert_result("0xabc", "0xmodel", "0xinput", "0xsubmitter", 100)
            .unwrap();

        s.update_result_status("0xabc", "challenged", Some("0xchallenger"))
            .unwrap();
        let row = s.get_result("0xabc").unwrap().unwrap();
        assert_eq!(row.status, "challenged");
        assert_eq!(row.challenger.as_deref(), Some("0xchallenger"));

        s.update_result_status("0xabc", "resolved", None).unwrap();
        let row = s.get_result("0xabc").unwrap().unwrap();
        assert_eq!(row.status, "resolved");
        assert_eq!(row.challenger.as_deref(), Some("0xchallenger"));
    }

    #[test]
    fn test_insert_duplicate_ignored() {
        let s = test_storage();
        let n1 = s
            .insert_result("0xabc", "0xmodel", "0xinput", "0xsubmitter", 100)
            .unwrap();
        assert_eq!(n1, 1);
        let n2 = s
            .insert_result("0xabc", "0xmodel2", "0xinput2", "0xsubmitter2", 200)
            .unwrap();
        assert_eq!(n2, 0);
        let row = s.get_result("0xabc").unwrap().unwrap();
        assert_eq!(row.model_hash, "0xmodel");
    }

    #[test]
    fn test_list_results_with_filters() {
        let s = test_storage();
        s.insert_result("0x01", "0xm1", "0xi1", "0xalice", 10)
            .unwrap();
        s.insert_result("0x02", "0xm2", "0xi2", "0xbob", 20)
            .unwrap();
        s.insert_result("0x03", "0xm1", "0xi3", "0xalice", 30)
            .unwrap();
        s.update_result_status("0x02", "finalized", None).unwrap();

        let all = s
            .list_results(&ResultFilter {
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.len(), 3);

        let finalized = s
            .list_results(&ResultFilter {
                status: Some("finalized".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].id, "0x02");

        let alice = s
            .list_results(&ResultFilter {
                submitter: Some("0xalice".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(alice.len(), 2);

        let m1 = s
            .list_results(&ResultFilter {
                model_hash: Some("0xm1".to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(m1.len(), 2);

        let limited = s
            .list_results(&ResultFilter {
                limit: Some(2),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(limited.len(), 2);
    }

    // -- Stats tests --

    #[test]
    fn test_stats_computation() {
        let s = test_storage();
        s.insert_result("0x01", "0xm", "0xi", "0xa", 1).unwrap();
        s.insert_result("0x02", "0xm", "0xi", "0xa", 2).unwrap();
        s.insert_result("0x03", "0xm", "0xi", "0xa", 3).unwrap();
        s.insert_result("0x04", "0xm", "0xi", "0xa", 4).unwrap();

        s.update_result_status("0x02", "challenged", Some("0xc"))
            .unwrap();
        s.update_result_status("0x03", "finalized", None).unwrap();
        s.update_result_status("0x04", "resolved", None).unwrap();

        let stats = s.get_stats().unwrap();
        assert_eq!(stats.total_submitted, 1);
        assert_eq!(stats.total_challenged, 1);
        assert_eq!(stats.total_finalized, 1);
        assert_eq!(stats.total_resolved, 1);
    }

    // -- Indexer state tests --

    #[test]
    fn test_last_indexed_block() {
        let s = test_storage();
        assert_eq!(s.get_last_indexed_block(), 0);
        s.set_last_indexed_block(42).unwrap();
        assert_eq!(s.get_last_indexed_block(), 42);
        s.set_last_indexed_block(100).unwrap();
        assert_eq!(s.get_last_indexed_block(), 100);
    }

    #[test]
    fn test_total_results() {
        let s = test_storage();
        assert_eq!(s.get_total_results(), 0);
        s.insert_result("0x01", "0xm", "0xi", "0xa", 1).unwrap();
        s.insert_result("0x02", "0xm", "0xi", "0xa", 2).unwrap();
        assert_eq!(s.get_total_results(), 2);
    }

    // -- Event topic tests --

    #[test]
    fn test_topic_hashes_unique() {
        let t1 = topic_result_submitted();
        let t2 = topic_result_challenged();
        let t3 = topic_result_finalized();
        let t4 = topic_result_expired();
        let t5 = topic_dispute_resolved();
        let all = [t1, t2, t3, t4, t5];
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(all[i], all[j], "topics {} and {} collide", i, j);
            }
        }
    }

    // -- Apply event tests --

    #[test]
    fn test_apply_event_lifecycle() {
        let s = test_storage();

        let rid = B256::from([0x01; 32]);
        let mh = B256::from([0x02; 32]);
        let ih = B256::from([0x03; 32]);
        let sub = Address::from([0x04; 20]);
        let chal = Address::from([0x05; 20]);

        s.apply_event(&TEEEvent::ResultSubmitted {
            result_id: rid,
            model_hash: mh,
            input_hash: ih,
            submitter: sub,
            block_number: 10,
        })
        .unwrap();
        let row = s.get_result(&format!("{rid:#x}")).unwrap().unwrap();
        assert_eq!(row.status, "submitted");

        s.apply_event(&TEEEvent::ResultChallenged {
            result_id: rid,
            challenger: chal,
        })
        .unwrap();
        let row = s.get_result(&format!("{rid:#x}")).unwrap().unwrap();
        assert_eq!(row.status, "challenged");
        assert!(row.challenger.is_some());

        s.apply_event(&TEEEvent::DisputeResolved {
            result_id: rid,
            prover_won: true,
        })
        .unwrap();
        let row = s.get_result(&format!("{rid:#x}")).unwrap().unwrap();
        assert_eq!(row.status, "resolved");
    }

    #[test]
    fn test_apply_event_finalize() {
        let s = test_storage();

        let rid = B256::from([0x10; 32]);
        s.apply_event(&TEEEvent::ResultSubmitted {
            result_id: rid,
            model_hash: B256::ZERO,
            input_hash: B256::ZERO,
            submitter: Address::ZERO,
            block_number: 5,
        })
        .unwrap();

        s.apply_event(&TEEEvent::ResultFinalized { result_id: rid })
            .unwrap();
        let row = s.get_result(&format!("{rid:#x}")).unwrap().unwrap();
        assert_eq!(row.status, "finalized");
    }

    // -- Polling tests --

    /// SQLite storage whose `apply_event` fails for one result while `failing`
    /// is set, and records the results it was called for. While
    /// `cursor_failing` is set, every write of the cursor fails too.
    struct FailingStorage {
        inner: SqliteStorage,
        fail_for: B256,
        failing: AtomicBool,
        cursor_failing: AtomicBool,
        applied: Mutex<Vec<B256>>,
    }

    impl FailingStorage {
        fn new(fail_for: B256) -> Self {
            Self {
                inner: SqliteStorage::open_in_memory().unwrap(),
                fail_for,
                failing: AtomicBool::new(true),
                cursor_failing: AtomicBool::new(false),
                applied: Mutex::new(Vec::new()),
            }
        }

        /// The results written since the last call.
        fn take_applied(&self) -> Vec<B256> {
            std::mem::take(&mut *self.applied.lock().unwrap())
        }
    }

    impl Storage for FailingStorage {
        fn insert_result(
            &self,
            id: &str,
            model_hash: &str,
            input_hash: &str,
            submitter: &str,
            block_number: u64,
        ) -> anyhow::Result<usize> {
            self.inner
                .insert_result(id, model_hash, input_hash, submitter, block_number)
        }

        fn update_result_status(
            &self,
            id: &str,
            status: &str,
            challenger: Option<&str>,
        ) -> anyhow::Result<usize> {
            self.inner.update_result_status(id, status, challenger)
        }

        fn get_result(&self, id: &str) -> anyhow::Result<Option<ResultRow>> {
            self.inner.get_result(id)
        }

        fn list_results(&self, filter: &ResultFilter) -> anyhow::Result<Vec<ResultRow>> {
            self.inner.list_results(filter)
        }

        fn count_results(&self, filter: &ResultFilter) -> anyhow::Result<u64> {
            self.inner.count_results(filter)
        }

        fn get_stats(&self) -> anyhow::Result<StatsResponse> {
            self.inner.get_stats()
        }

        fn get_last_indexed_block(&self) -> u64 {
            self.inner.get_last_indexed_block()
        }

        fn set_last_indexed_block(&self, block: u64) -> anyhow::Result<()> {
            if self.cursor_failing.load(Ordering::SeqCst) {
                anyhow::bail!("database is locked");
            }
            self.inner.set_last_indexed_block(block)
        }

        fn get_total_results(&self) -> u64 {
            self.inner.get_total_results()
        }

        fn apply_event(&self, event: &TEEEvent) -> anyhow::Result<()> {
            let TEEEvent::ResultSubmitted { result_id, .. } = event else {
                anyhow::bail!("unexpected event {event:?}");
            };
            if *result_id == self.fail_for && self.failing.load(Ordering::SeqCst) {
                anyhow::bail!("disk full");
            }
            self.inner.apply_event(event)?;
            self.applied.lock().unwrap().push(*result_id);
            Ok(())
        }
    }

    fn rid(n: u8) -> B256 {
        B256::from([n; 32])
    }

    /// A `ResultSubmitted` log of result `rid(n)`.
    fn submitted_log(n: u8, block: Option<u64>) -> serde_json::Value {
        serde_json::json!({
            "address": Address::ZERO,
            "topics": [topic_result_submitted(), rid(n), B256::ZERO, B256::ZERO],
            "data": B256::ZERO,
            "blockNumber": block.map(|b| format!("{b:#x}")),
            "blockHash": null,
            "transactionHash": null,
            "transactionIndex": null,
            "logIndex": null,
            "removed": false,
        })
    }

    /// Serve `eth_blockNumber` (always `latest`) and `eth_getLogs` (the `logs`
    /// from `fromBlock` on, and those without a block number) on a free port.
    async fn spawn_rpc(latest: u64, logs: Vec<serde_json::Value>) -> String {
        let parse = |v: &serde_json::Value| {
            v.as_str()
                .map(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap())
        };
        let handler = move |axum::Json(req): axum::Json<serde_json::Value>| async move {
            let result = match req["method"].as_str().unwrap() {
                "eth_blockNumber" => serde_json::json!(format!("{latest:#x}")),
                "eth_getLogs" => {
                    let from = parse(&req["params"][0]["fromBlock"]).unwrap();
                    logs.into_iter()
                        .filter(|log| parse(&log["blockNumber"]).is_none_or(|b| b >= from))
                        .collect()
                }
                other => panic!("unexpected RPC method {other}"),
            };
            axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
        };
        let app = Router::new().route("/", axum::routing::post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// The result ids of the events broadcast after sequence id `since`.
    fn broadcast_since(broadcaster: &EventBroadcaster, since: u64) -> Vec<String> {
        broadcaster
            .events_since(since)
            .iter()
            .map(|e| e.data["result_id"].as_str().unwrap().to_string())
            .collect()
    }

    fn ids(ns: &[u8]) -> Vec<String> {
        ns.iter().map(|n| format!("{:#x}", rid(*n))).collect()
    }

    #[tokio::test]
    async fn test_poll_stops_at_the_first_failed_write() {
        let storage = FailingStorage::new(rid(3));
        let broadcaster = test_broadcaster();
        let url = spawn_rpc(
            50,
            vec![
                submitted_log(1, Some(10)),
                submitted_log(2, Some(20)),
                submitted_log(3, Some(20)),
                submitted_log(4, Some(30)),
            ],
        )
        .await;

        let err = poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to apply event in block 20: disk full"
        );
        // Block 10 is done; block 20 is polled again.
        assert_eq!(storage.get_last_indexed_block(), 20);
        assert_eq!(storage.take_applied(), [rid(1), rid(2)]);
        assert_eq!(broadcast_since(&broadcaster, 0), ids(&[1, 2]));

        // As long as the write fails, the cursor stays, and every retry writes
        // and broadcasts again the events of block 20 before the failed one.
        let before = broadcaster.current_sequence_id() - 1;
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        assert_eq!(storage.get_last_indexed_block(), 20);
        assert_eq!(storage.take_applied(), [rid(2)]);
        assert_eq!(broadcast_since(&broadcaster, before), ids(&[2]));

        // With a working storage the next poll completes, without block 10.
        storage.failing.store(false, Ordering::SeqCst);
        let before = broadcaster.current_sequence_id() - 1;
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap();
        assert_eq!(storage.get_last_indexed_block(), 51);
        assert_eq!(storage.take_applied(), [rid(2), rid(3), rid(4)]);
        assert_eq!(broadcast_since(&broadcaster, before), ids(&[2, 3, 4]));
        assert_eq!(storage.get_total_results(), 4);
    }

    #[tokio::test]
    async fn test_poll_keeps_the_cursor_when_the_failed_log_has_no_block() {
        let storage = FailingStorage::new(rid(2));
        storage.set_last_indexed_block(7).unwrap();
        let broadcaster = test_broadcaster();
        let url = spawn_rpc(
            50,
            vec![
                submitted_log(1, Some(10)),
                submitted_log(2, None),
                submitted_log(3, Some(30)),
            ],
        )
        .await;

        let err = poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to apply event (no block number): disk full"
        );
        assert_eq!(storage.get_last_indexed_block(), 7);
        assert_eq!(storage.take_applied(), [rid(1)]);
        assert_eq!(broadcast_since(&broadcaster, 0), ids(&[1]));

        // The retry starts at the cursor again, so the event of block 10 is
        // written and broadcast once more.
        let before = broadcaster.current_sequence_id() - 1;
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        assert_eq!(storage.get_last_indexed_block(), 7);
        assert_eq!(storage.take_applied(), [rid(1)]);
        assert_eq!(broadcast_since(&broadcaster, before), ids(&[1]));

        storage.failing.store(false, Ordering::SeqCst);
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap();
        assert_eq!(storage.get_last_indexed_block(), 51);
        assert_eq!(storage.get_total_results(), 3);
    }

    #[tokio::test]
    async fn test_poll_retries_a_failed_write_in_the_latest_block() {
        let storage = FailingStorage::new(rid(2));
        let broadcaster = test_broadcaster();
        let url = spawn_rpc(
            50,
            vec![submitted_log(1, Some(40)), submitted_log(2, Some(50))],
        )
        .await;

        let err = poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "failed to apply event in block 50: disk full"
        );
        // The cursor is at the latest block, not past it.
        assert_eq!(storage.get_last_indexed_block(), 50);
        assert_eq!(storage.take_applied(), [rid(1)]);

        // The next poll is not skipped although no new block has come.
        storage.failing.store(false, Ordering::SeqCst);
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap();
        assert_eq!(storage.get_last_indexed_block(), 51);
        assert_eq!(storage.take_applied(), [rid(2)]);
        assert_eq!(storage.get_total_results(), 2);
    }

    #[tokio::test]
    async fn test_poll_returns_the_write_error_when_the_cursor_cannot_move() {
        let storage = FailingStorage::new(rid(2));
        storage.set_last_indexed_block(7).unwrap();
        storage.cursor_failing.store(true, Ordering::SeqCst);
        let broadcaster = test_broadcaster();
        let url = spawn_rpc(
            50,
            vec![
                submitted_log(1, Some(10)),
                submitted_log(2, Some(20)),
                submitted_log(3, Some(30)),
            ],
        )
        .await;

        let err = poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap_err();
        // The poll reports the event it could not write, not the cursor.
        assert_eq!(
            err.to_string(),
            "failed to apply event in block 20: disk full"
        );
        assert_eq!(storage.get_last_indexed_block(), 7);
        assert_eq!(storage.take_applied(), [rid(1)]);

        // Once both work again, the poll starts from the old cursor.
        storage.cursor_failing.store(false, Ordering::SeqCst);
        storage.failing.store(false, Ordering::SeqCst);
        poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
            .await
            .unwrap();
        assert_eq!(storage.get_last_indexed_block(), 51);
        assert_eq!(storage.take_applied(), [rid(1), rid(2), rid(3)]);
        assert_eq!(storage.get_total_results(), 3);
    }

    // -- HTTP endpoint tests --

    #[tokio::test]
    async fn test_production_router_spawns_rate_limit_cleanup() {
        // The cleanup task is the only task building the router spawns; without
        // it the rate limiter keeps a bucket for every client address for ever.
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();
        let _app = build_app_with_rate_limit(
            test_storage(),
            test_broadcaster(),
            rate_limit::RateLimitConfig::default(),
            rate_limit::TrustedProxyConfig::none(),
        );
        assert_eq!(metrics.num_alive_tasks(), before + 1);
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let s = test_storage();
        s.set_last_indexed_block(999).unwrap();
        s.insert_result("0x01", "0xm", "0xi", "0xa", 1).unwrap();
        let app = build_app(s, test_broadcaster());

        let req = axum::http::Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let health: HealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.last_indexed_block, 999);
        assert_eq!(health.total_results, 1);
    }

    #[tokio::test]
    async fn test_stats_endpoint() {
        let s = test_storage();
        s.insert_result("0x01", "0xm", "0xi", "0xa", 1).unwrap();
        s.insert_result("0x02", "0xm", "0xi", "0xa", 2).unwrap();
        s.update_result_status("0x02", "finalized", None).unwrap();
        let app = build_app(s, test_broadcaster());

        let req = axum::http::Request::builder()
            .uri("/stats")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let stats: StatsResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(stats.total_submitted, 1);
        assert_eq!(stats.total_finalized, 1);
    }

    #[tokio::test]
    async fn test_get_result_endpoint() {
        let s = test_storage();
        s.insert_result("0xabc123", "0xm", "0xi", "0xa", 42)
            .unwrap();
        let app = build_app(s, test_broadcaster());

        let req = axum::http::Request::builder()
            .uri("/results/0xabc123")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let row: ResultRow = serde_json::from_slice(&body).unwrap();
        assert_eq!(row.id, "0xabc123");
        assert_eq!(row.block_number, 42);
    }

    #[tokio::test]
    async fn test_get_result_not_found_endpoint() {
        let s = test_storage();
        let app = build_app(s, test_broadcaster());

        let req = axum::http::Request::builder()
            .uri("/results/0xnonexistent")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_list_results_endpoint() {
        let s = test_storage();
        s.insert_result("0x01", "0xm", "0xi", "0xaa11", 1).unwrap();
        s.insert_result("0x02", "0xm", "0xi", "0xbb22", 2).unwrap();
        s.update_result_status("0x02", "finalized", None).unwrap();
        let app = build_app(s, test_broadcaster());

        let req = axum::http::Request::builder()
            .uri("/results")
            .body(Body::empty())
            .unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let page: PaginatedResponse<ResultRow> = serde_json::from_slice(&body).unwrap();
        assert_eq!(page.data.len(), 2);

        let req = axum::http::Request::builder()
            .uri("/results?status=finalized")
            .body(Body::empty())
            .unwrap();

        let resp = app.clone().oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let page: PaginatedResponse<ResultRow> = serde_json::from_slice(&body).unwrap();
        assert_eq!(page.data.len(), 1);
        assert_eq!(page.data[0].id, "0x02");

        let req = axum::http::Request::builder()
            .uri("/results?submitter=0xaa11")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let page: PaginatedResponse<ResultRow> = serde_json::from_slice(&body).unwrap();
        assert_eq!(page.data.len(), 1);
        assert_eq!(page.data[0].id, "0x01");
    }

    // -- Circuit breaker / exponential backoff tests --

    /// Compute the backoff multiplier for a given number of consecutive
    /// failures, matching the logic used in the poll loop.
    fn backoff_multiplier(consecutive_failures: u32) -> u64 {
        const MAX_BACKOFF_MULTIPLIER: u64 = 60;
        if consecutive_failures == 0 {
            1u64
        } else {
            2u64.saturating_pow(consecutive_failures)
                .min(MAX_BACKOFF_MULTIPLIER)
        }
    }

    #[test]
    fn test_backoff_multiplier_escalation() {
        // No failures: normal interval (1x)
        assert_eq!(backoff_multiplier(0), 1);
        // 1 failure: 2x
        assert_eq!(backoff_multiplier(1), 2);
        // 2 failures: 4x
        assert_eq!(backoff_multiplier(2), 4);
        // 3 failures: 8x
        assert_eq!(backoff_multiplier(3), 8);
        // 4 failures: 16x
        assert_eq!(backoff_multiplier(4), 16);
        // 5 failures: 32x
        assert_eq!(backoff_multiplier(5), 32);
        // 6 failures: would be 64, capped at 60
        assert_eq!(backoff_multiplier(6), 60);
        // Very high failure count: still capped at 60
        assert_eq!(backoff_multiplier(100), 60);
    }

    #[test]
    fn test_backoff_duration_with_base_interval() {
        let base = std::time::Duration::from_secs(12);
        // Normal operation: 12s
        assert_eq!(
            base * backoff_multiplier(0) as u32,
            std::time::Duration::from_secs(12)
        );
        // 3 failures: 8 * 12 = 96s
        assert_eq!(
            base * backoff_multiplier(3) as u32,
            std::time::Duration::from_secs(96)
        );
        // Capped: 60 * 12 = 720s = 12 min
        assert_eq!(
            base * backoff_multiplier(6) as u32,
            std::time::Duration::from_secs(720)
        );
    }

    #[test]
    fn test_backoff_resets_on_success() {
        // Simulate: 5 failures then success
        let mut consecutive_failures: u32 = 0;
        for _ in 0..5 {
            consecutive_failures = consecutive_failures.saturating_add(1);
        }
        assert_eq!(consecutive_failures, 5);
        assert_eq!(backoff_multiplier(consecutive_failures), 32);

        // Simulate success: reset
        consecutive_failures = 0;
        assert_eq!(backoff_multiplier(consecutive_failures), 1);
    }

    #[test]
    fn test_backoff_saturating_add() {
        // Verify saturating_add does not overflow
        let mut failures: u32 = u32::MAX - 1;
        failures = failures.saturating_add(1);
        assert_eq!(failures, u32::MAX);
        failures = failures.saturating_add(1);
        assert_eq!(failures, u32::MAX); // saturates, does not wrap
                                        // Even at u32::MAX, multiplier is capped at 60
        assert_eq!(backoff_multiplier(failures), 60);
    }

    #[test]
    fn test_rate_limit_per_ip_known_answers() {
        for (raw, expected) in [
            (None, Some(100)),
            (Some("1"), Some(1)),
            (Some("100"), Some(100)),
            (Some("007"), Some(7)),
            (Some("+5"), Some(5)),
            (Some("4294967295"), Some(u32::MAX)),
            (Some("0"), None),
            (Some("000"), None),
            (Some("-1"), None),
            (Some("4294967296"), None),
            (Some(""), None),
            (Some(" 5"), None),
            (Some("5 "), None),
            (Some("5.0"), None),
            (Some("1e3"), None),
            (Some("0x10"), None),
            (Some("ten"), None),
        ] {
            assert_eq!(parse_rate_limit_per_ip(raw).ok(), expected, "{raw:?}");
        }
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
            #![proptest_config(ProptestConfig::with_cases(256))]

            /// RATE_LIMIT_PER_IP is accepted exactly when it is a whole
            /// number from 1 to 4294967295 (u32::MAX), written as decimal
            /// digits (leading zeros allowed) with at most a leading '+'.
            /// The value is built from parts (sign, digits, stray text
            /// before or after) and the answer is known from the parts: the
            /// digits are summed up in u128, not parsed.
            #[test]
            fn prop_rate_limit_per_ip_is_a_positive_u32(
                sign in prop_oneof![8 => Just(""), 1 => Just("+"), 1 => Just("-")],
                digits in prop_oneof![
                    2 => "[0-9]{1,12}",
                    4 => "0{0,3}[1-9][0-9]{0,9}",
                    2 => "0{1,4}",
                    1 => Just("4294967295".to_string()),
                    1 => Just("4294967296".to_string()),
                    1 => Just(String::new()),
                ],
                before in prop_oneof![9 => Just(""), 1 => prop::sample::select(vec![" ", "x", "\t"])],
                after in prop_oneof![9 => Just(""), 1 => prop::sample::select(vec![" ", ".0", "k", "\n"])],
            ) {
                let raw = format!("{before}{sign}{digits}{after}");
                let value = digits
                    .bytes()
                    .fold(0u128, |v, d| v * 10 + u128::from(d - b'0'));
                let well_formed = before.is_empty()
                    && after.is_empty()
                    && sign != "-"
                    && !digits.is_empty();
                let expected = (well_formed && (1..=4_294_967_295).contains(&value))
                    .then_some(value as u32);
                prop_assert_eq!(parse_rate_limit_per_ip(Some(&raw)).ok(), expected, "{:?}", raw);
            }

            /// The command line is accepted only when every argument is
            /// --help, -h, --version or -V; then the first one decides.
            #[test]
            fn prop_only_known_arguments_are_accepted(
                args in prop::collection::vec(
                    prop_oneof![
                        prop::sample::select(vec!["--help", "-h", "--version", "-V"])
                            .prop_map(str::to_string),
                        "[ -~]{0,10}",
                    ],
                    0..4,
                ),
            ) {
                let known = |a: &str| matches!(a, "--help" | "-h" | "--version" | "-V");
                let parsed = parse_args(args.iter().map(std::ffi::OsString::from));
                match args.iter().find(|a| !known(a)) {
                    Some(unknown) => {
                        let err = parsed.err();
                        prop_assert_eq!(err.as_deref(), Some(unknown.as_str()));
                    }
                    None => {
                        let got = match parsed {
                            Ok(Command::Serve) => "serve",
                            Ok(Command::Help) => "help",
                            Ok(Command::Version) => "version",
                            Err(e) => panic!("{args:?} refused: {e}"),
                        };
                        let expected = match args.first().map(String::as_str) {
                            None => "serve",
                            Some("--help" | "-h") => "help",
                            Some(_) => "version",
                        };
                        prop_assert_eq!(got, expected, "{:?}", args);
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            /// Whatever event fails to be written, and in whichever block,
            /// polling until a poll succeeds writes every event: an event
            /// that failed once is not skipped, and the cursor ends past the
            /// latest block.
            #[test]
            fn prop_polling_until_success_writes_every_event(
                blocks in prop::collection::vec(prop::option::weighted(0.9, 0u64..12), 1..10),
                fail_at in any::<prop::sample::Index>(),
                start in 0u64..3,
            ) {
                let mut blocks = blocks;
                // Logs come back in block order; those without a block last.
                blocks.sort_by_key(|b| b.unwrap_or(u64::MAX));
                let latest = 12;
                let n = blocks.len();
                let failing = fail_at.index(n);
                let storage = FailingStorage::new(rid(failing as u8 + 1));
                storage.set_last_indexed_block(start).unwrap();
                let broadcaster = test_broadcaster();

                let (first, polls) = runtime().block_on(async {
                    let logs = blocks
                        .iter()
                        .enumerate()
                        .map(|(i, b)| submitted_log(i as u8 + 1, *b))
                        .collect();
                    let url = spawn_rpc(latest, logs).await;
                    let first = poll_and_index(&url, Address::ZERO, &storage, &broadcaster).await;
                    storage.failing.store(false, Ordering::SeqCst);
                    let mut polls = 0;
                    while poll_and_index(&url, Address::ZERO, &storage, &broadcaster)
                        .await
                        .is_err()
                    {
                        polls += 1;
                        assert!(polls < 5, "polls keep failing");
                    }
                    (first, polls)
                });

                // The failing event is at or after the cursor, so the first
                // poll saw it and failed.
                let fails_first = blocks[failing].is_none_or(|b| b >= start);
                prop_assert_eq!(first.is_err(), fails_first);
                prop_assert_eq!(polls, 0);
                let expected = blocks.iter().filter(|b| b.is_none_or(|b| b >= start)).count();
                prop_assert_eq!(storage.get_total_results() as usize, expected, "{:?}", blocks);
                prop_assert_eq!(storage.get_last_indexed_block(), latest + 1);
            }
        }
    }
}
