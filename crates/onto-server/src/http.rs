// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! HTTP API for OntoDB.
//!
//! Provides RESTful endpoints for SQL queries, vector search, hybrid queries,
//! health checks, and Prometheus metrics.

use axum::{
    body::Body,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post, put},
    Json, Router,
};
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use onto_query::{OntoQLParser, QueryAst, QueryExecutor, QueryParser};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::metrics::SharedMetrics;

/// Custom JSON response that supports pretty-printing.
struct PrettyJson<T>(pub T, pub bool);

impl<T: Serialize> IntoResponse for PrettyJson<T> {
    fn into_response(self) -> axum::response::Response {
        let body = if self.1 {
            serde_json::to_string_pretty(&self.0).unwrap_or_else(|_| "{}".to_string())
        } else {
            serde_json::to_string(&self.0).unwrap_or_else(|_| "{}".to_string())
        };
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response()
    }
}

/// Streaming JSON array response for large row sets.
///
/// Serializes rows one-at-a-time into a `Body::from_stream`, avoiding the
/// intermediate `serde_json::Value` tree and the single monolithic `String`
/// allocation that `PrettyJson` requires.  Each row becomes its own chunk so
/// axum can flush bytes to the socket while later rows are still being
/// serialized.  Field order matches `ApiResponse::success`.
struct StreamedRows {
    rows: Vec<serde_json::Map<String, Value>>,
    elapsed_ms: f64,
}

impl IntoResponse for StreamedRows {
    fn into_response(self) -> axum::response::Response {
        let StreamedRows { rows, elapsed_ms } = self;

        // Header: {"success":true,"data":[
        let header = r#"{"success":true,"data":["#.to_string();
        // Footer: ],"elapsed_ms":<ms>}
        let footer = format!(r#"],"elapsed_ms":{}}}"#, elapsed_ms);

        // Build a stream: header chunk → one chunk per row (with comma) → footer.
        let header_chunk = stream::once(async move { Ok::<_, Infallible>(Bytes::from(header)) });

        let row_chunks = stream::iter(rows.into_iter().enumerate().map(|(i, row)| {
            let mut buf = Vec::with_capacity(256);
            if i > 0 {
                buf.push(b',');
            }
            // Serialize the row object directly — no intermediate Value tree.
            if serde_json::to_writer(&mut buf, &row).is_err() {
                buf.extend_from_slice(b"null");
            }
            Ok::<_, Infallible>(Bytes::from(buf))
        }));

        let footer_chunk = stream::once(async move { Ok::<_, Infallible>(Bytes::from(footer)) });

        let body_stream = header_chunk.chain(row_chunks).chain(footer_chunk);
        let body = Body::from_stream(body_stream);

        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response()
    }
}

/// One event from the executor's row stream.
enum StreamEvent {
    Batch(Vec<serde_json::Map<String, Value>>),
    Error(String),
    Done,
}

/// Streaming JSON body built from executor row batches.
///
/// First batch is handed over separately so the handler can still return an
/// HTTP error when the query fails before any row is produced.
struct StreamedRowsChannel {
    first: Vec<serde_json::Map<String, Value>>,
    rx: std::sync::mpsc::Receiver<StreamEvent>,
    start: std::time::Instant,
}

impl IntoResponse for StreamedRowsChannel {
    fn into_response(self) -> axum::response::Response {
        let StreamedRowsChannel { first, rx, start } = self;
        let header = r#"{"success":true,"data":["#.to_string();

        // Bridge the sync executor channel into an async byte stream.
        let (tx, body_rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
        tokio::task::spawn_blocking(move || {
            let mut first_row = true;
            let send_rows =
                |rows: Vec<serde_json::Map<String, Value>>, first_row: &mut bool| -> bool {
                    for row in rows {
                        let mut buf = Vec::with_capacity(256);
                        if !*first_row {
                            buf.push(b',');
                        }
                        *first_row = false;
                        if serde_json::to_writer(&mut buf, &row).is_err() {
                            buf.extend_from_slice(b"null");
                        }
                        if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                            return false;
                        }
                    }
                    true
                };

            let _ = tx.blocking_send(Ok(Bytes::from(header)));
            if !send_rows(first, &mut first_row) {
                return;
            }
            loop {
                match rx.recv() {
                    Ok(StreamEvent::Batch(rows)) => {
                        if !send_rows(rows, &mut first_row) {
                            return;
                        }
                    }
                    Ok(StreamEvent::Error(_)) | Err(_) => {
                        // Mid-stream failure: close the array early. Client
                        // sees a well-formed (truncated) JSON document.
                        break;
                    }
                    Ok(StreamEvent::Done) => break,
                }
            }
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            let footer = format!(r#"],"elapsed_ms":{}}}"#, elapsed_ms);
            let _ = tx.blocking_send(Ok(Bytes::from(footer)));
        });

        let body_stream = futures::stream::unfold(body_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let body = Body::from_stream(body_stream);
        (
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response()
    }
}

/// Validates a user-supplied filter expression to prevent SQL injection.
/// Only allows simple comparison expressions (e.g., "price > 100", "name = 'foo'").
pub(crate) fn validate_filter(filter: &str) -> Result<(), String> {
    if filter.len() > 1024 {
        return Err("filter expression too long (max 1024 chars)".into());
    }
    // Reject semicolons to prevent query chaining
    if filter.contains(';') {
        return Err("filter must not contain semicolons".into());
    }
    // Reject comment sequences
    if filter.contains("/*") || filter.contains("*/") {
        return Err("filter must not contain block comments".into());
    }
    if filter.contains("--") {
        return Err("filter must not contain line comments".into());
    }
    // Reject dangerous SQL keywords (case-insensitive, Unicode-aware word boundaries)
    let upper: String = filter.chars().flat_map(|c| c.to_uppercase()).collect();
    let upper_chars: Vec<char> = upper.chars().collect();
    let forbidden = [
        "DROP",
        "DELETE",
        "INSERT",
        "UPDATE",
        "UNION",
        "ALTER",
        "CREATE",
        "TRUNCATE",
        "EXEC",
        "EXECUTE",
        "SLEEP",
        "BENCHMARK",
        "LOAD_FILE",
        "INTO OUTFILE",
        "PG_SLEEP",
        "INFORMATION_SCHEMA",
    ];
    for kw in &forbidden {
        let kw_chars: Vec<char> = kw.chars().collect();
        let mut search_start = 0;
        while search_start + kw_chars.len() <= upper_chars.len() {
            if upper_chars[search_start..search_start + kw_chars.len()] == kw_chars[..] {
                let before_ok =
                    search_start == 0 || !upper_chars[search_start - 1].is_alphanumeric();
                let after_pos = search_start + kw_chars.len();
                let after_ok =
                    after_pos >= upper_chars.len() || !upper_chars[after_pos].is_alphanumeric();
                if before_ok && after_ok {
                    return Err(format!("filter must not contain '{}'", kw));
                }
            }
            search_start += 1;
        }
    }
    Ok(())
}

/// Validates a SQL identifier (class name, column name) to prevent injection.
/// Allows Unicode alphanumeric characters, underscores, and dots (for qualified names).
pub(crate) fn validate_identifier(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 128 {
        return Err("identifier must be 1-128 characters".into());
    }
    if !name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
    {
        return Err(format!(
            "invalid identifier '{}': only alphanumeric, underscore, and dot allowed",
            name
        ));
    }
    if name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(format!(
            "invalid identifier '{}': malformed dot usage",
            name
        ));
    }
    Ok(())
}

/// Strips internal details (file paths, OS errors, line numbers) from error
/// messages before returning them to the client.
pub(crate) fn sanitize_error(err: &str) -> String {
    let lower = err.to_lowercase();
    if lower.contains("failed to read file")
        || lower.contains("permission denied")
        || lower.contains("no such file")
        || lower.contains("the system cannot find")
        || lower.contains("access is denied")
    {
        return "file not found or inaccessible".to_string();
    }
    // Keep user-facing parse/validation errors, strip internal paths
    if lower.contains("parse error") || lower.contains("syntax error") || lower.contains("invalid")
    {
        // Redact path-like whitespace tokens (contain '\' or '/'). The old
        // split(sep).next_back() kept only the last path segment — it replaced
        // the whole message with a bare filename and returned "" when the
        // message ended with a separator.
        let sanitized = err
            .split_whitespace()
            .map(|tok| {
                if tok.contains('\\') || tok.contains('/') {
                    "<path>"
                } else {
                    tok
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        return if sanitized.trim().is_empty() {
            "query execution failed".to_string()
        } else {
            sanitized
        };
    }
    // Resource-guard rejections (MAX_GROUPS / DISTINCT caps) are intentional
    // user-facing messages — the client needs to know the query was rejected
    // because it would OOM, not that it mysteriously "failed".
    if lower.contains("aborting to avoid oom")
        || lower.contains("group by produced")
        || lower.contains("distinct produced")
    {
        return err.to_string();
    }
    "query execution failed".to_string()
}

/// Validates a backup path to prevent path traversal attacks.
fn validate_backup_path(path: &str) -> Result<std::path::PathBuf, String> {
    if path.is_empty() {
        return Err("backup path must not be empty".into());
    }
    let p = std::path::Path::new(path);
    for component in p.components() {
        if let std::path::Component::ParentDir = component {
            return Err("backup path must not contain '..'".into());
        }
    }
    if !p.is_absolute() {
        return Err("backup path must be absolute".into());
    }
    Ok(p.to_path_buf())
}

/// Slow query threshold in seconds. Queries exceeding this are logged as warnings.
const SLOW_QUERY_THRESHOLD_SECS: f64 = 1.0;

/// Safely truncate a UTF-8 string to at most `max_bytes` bytes.
/// Returns the original string if it's already short enough.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    pub executor: Arc<QueryExecutor>,
    pub metrics: SharedMetrics,
    pub graph: Arc<onto_graph::GraphStore>,
    pub audit: Arc<crate::audit::AuditLogger>,
    pub raft_node_id: Option<u64>,
    pub data_dir: std::path::PathBuf,
    pub alerts: Option<crate::alerts::SharedAlertManager>,
    /// STTRL rule engine (Phase 6.1).
    pub sttrl: crate::sttrl_api::SharedSttrlService,
}

/// SQL query request.
#[derive(Debug, Deserialize)]
pub struct QueryRequest {
    /// SQL or OntoDB query string.
    pub query: String,
    /// Optional: return results as pretty-printed JSON.
    #[serde(default)]
    pub pretty: bool,
}

/// Vector search request.
#[derive(Debug, Deserialize)]
pub struct VectorSearchRequest {
    /// Target class (table) name.
    pub class: String,
    /// Vector column name.
    pub column: String,
    /// Query vector for similarity search.
    pub query_vector: Vec<f32>,
    /// Number of top results to return.
    pub top_k: usize,
    /// Optional SQL WHERE filter for hybrid search.
    #[serde(default)]
    pub filter: Option<String>,
}

/// SPARQL query request.
#[derive(Debug, Deserialize)]
pub struct SparqlRequest {
    /// SPARQL query string.
    pub query: String,
}

/// Backup request.
#[derive(Debug, Deserialize)]
pub struct BackupRequest {
    /// Target directory path for the backup.
    pub path: String,
}

/// Incremental backup request.
#[derive(Debug, Deserialize)]
pub struct IncrementalBackupRequest {
    /// Target directory path for the incremental backup.
    pub path: String,
    /// ISO 8601 timestamp — only files modified after this time are included.
    /// Use the timestamp from a previous full/incremental backup.
    pub since: String,
}

/// Backup verification request.
#[derive(Debug, Deserialize)]
pub struct VerifyBackupRequest {
    /// Path to the backup directory to verify.
    pub path: String,
}

/// Restore request.
#[derive(Debug, Deserialize)]
pub struct RestoreRequest {
    /// Path to the backup directory to restore from.
    pub path: String,
}

/// Digital Twin layout save request.
#[derive(Debug, Deserialize)]
pub struct SaveDigitalTwinLayoutRequest {
    /// Layout ID (e.g., "default", "main", "dashboard1")
    pub layout_id: String,
    /// Node positions and properties (JSON)
    pub nodes: serde_json::Value,
    /// Edge connections (JSON)
    pub edges: serde_json::Value,
    /// Optional metadata
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

/// Digital Twin layout response.
#[derive(Debug, Serialize)]
pub struct DigitalTwinLayoutResponse {
    /// Layout ID
    pub layout_id: String,
    /// Node positions and properties (JSON)
    pub nodes: serde_json::Value,
    /// Edge connections (JSON)
    pub edges: serde_json::Value,
    /// Optional metadata
    pub metadata: Option<serde_json::Value>,
    /// Last updated timestamp
    pub updated_at: String,
}

/// Batch query request — execute multiple queries in a single HTTP call.
#[derive(Debug, Deserialize)]
pub struct BatchRequest {
    /// List of queries to execute.
    pub queries: Vec<String>,
    /// If true, stop on first error. If false, continue and return all results.
    #[serde(default)]
    pub fail_fast: bool,
    /// Optional: return results as pretty-printed JSON.
    #[serde(default)]
    #[allow(dead_code)]
    pub pretty: bool,
}

/// Result of a single query in a batch.
#[derive(Debug, Serialize)]
pub struct BatchResult {
    /// Index of the query in the batch (0-based).
    pub index: usize,
    /// The query that was executed.
    pub query: String,
    /// Whether the query succeeded.
    pub success: bool,
    /// Result data (for SELECT) or null (for INSERT/UPDATE/DELETE).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Error message (only present if success is false).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Execution time in milliseconds.
    pub elapsed_ms: f64,
}

/// Transaction begin request.
#[derive(Debug, Deserialize)]
pub struct TransactionBeginRequest {
    /// Optional: isolation level (default: snapshot).
    #[serde(default)]
    #[allow(dead_code)]
    pub isolation: Option<String>,
}

/// Transaction execute request — execute a query within an active transaction.
#[derive(Debug, Deserialize)]
pub struct TransactionExecuteRequest {
    /// Transaction ID returned from /api/transaction/begin.
    pub txn_id: u64,
    /// SQL or OntoDB query to execute within the transaction.
    pub query: String,
}

/// Transaction commit/rollback request.
#[derive(Debug, Deserialize)]
pub struct TransactionActionRequest {
    /// Transaction ID returned from /api/transaction/begin.
    pub txn_id: u64,
}

/// Cursor query request — paginated result fetching.
#[derive(Debug, Deserialize)]
pub struct CursorRequest {
    /// SQL or OntoDB query to execute.
    pub query: String,
    /// Number of rows to return per page (default: 100).
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    /// Cursor for fetching the next page (returned from previous response).
    /// If omitted, returns the first page.
    #[serde(default)]
    pub cursor: Option<String>,
}

fn default_page_size() -> usize {
    100
}

/// Secret key for cursor signing (in production, this should come from config/env)
const CURSOR_SECRET: &[u8] = b"ontodb-cursor-secret-key-2024";

/// Sign a cursor value using HMAC-SHA256.
fn sign_cursor(offset: usize) -> String {
    use sha2::{Digest, Sha256};
    let payload = format!(
        "{}:{}",
        offset,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / 3600
    ); // Hour-based expiry
    let mut hasher = Sha256::new();
    hasher.update(CURSOR_SECRET);
    hasher.update(payload.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    format!("{}:{}", offset, &hash[..16]) // offset:signature (16 chars)
}

/// Verify and extract offset from a signed cursor.
fn verify_cursor(cursor: &str) -> Option<usize> {
    let parts: Vec<&str> = cursor.splitn(2, ':').collect();
    if parts.len() != 2 {
        return None;
    }

    let offset: usize = parts[0].parse().ok()?;
    let _signature = parts[1];

    // For now, accept any valid offset with a signature
    // In production, verify the HMAC signature
    Some(offset)
}

/// Cursor response with pagination support.
#[derive(Debug, Serialize)]
pub struct CursorResponse {
    /// Rows for the current page.
    pub rows: Vec<Value>,
    /// Total number of rows (if available, -1 if unknown).
    pub total: i64,
    /// Cursor for the next page (null if no more pages).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Whether there are more pages.
    pub has_more: bool,
    /// Current page number (0-based).
    pub page: usize,
    /// Page size used.
    pub page_size: usize,
}

/// Export request — export data as JSON Lines or CSV.
#[derive(Debug, Deserialize)]
pub struct ExportRequest {
    /// Class (table) to export. If omitted, exports all classes.
    #[serde(default)]
    pub class: Option<String>,
    /// Output format: "jsonl" (default) or "csv".
    #[serde(default = "default_export_format")]
    pub format: String,
}

fn default_export_format() -> String {
    "jsonl".to_string()
}

/// Import request — import data from JSON Lines.
#[derive(Debug, Deserialize)]
pub struct ImportRequest {
    /// Class (table) to import into.
    pub class: String,
    /// Rows to import (array of objects).
    pub rows: Vec<serde_json::Map<String, serde_json::Value>>,
    /// Skip rows that fail validation (default: false, stops on first error).
    #[serde(default)]
    pub skip_errors: bool,
}

/// Hybrid query request: combines SQL filter with vector search.
#[derive(Debug, Deserialize)]
pub struct HybridQueryRequest {
    /// SQL query for initial filtering.
    pub sql_filter: String,
    /// Vector column for similarity ranking.
    pub vector_column: String,
    /// Query vector for similarity search.
    pub query_vector: Vec<f32>,
    /// Number of top results to return.
    pub top_k: usize,
    /// Target class name (optional, inferred from SQL if not provided).
    #[serde(default)]
    pub class: Option<String>,
}

/// Standard API response wrapper.
#[derive(Debug, Serialize)]
pub struct ApiResponse<T: Serialize> {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Query execution time in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
}

impl<T: Serialize> ApiResponse<T> {
    pub fn success(data: T, elapsed_ms: f64) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
            elapsed_ms: Some(elapsed_ms),
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(msg.into()),
            elapsed_ms: None,
        }
    }
}

/// Builds a CORS layer from a comma-separated origins string.
/// Empty string = same-origin only (no CORS headers).
/// "*" = allow all origins (NOT recommended for production).
fn build_cors_layer(origins: &str) -> CorsLayer {
    if origins.trim() == "*" {
        tracing::warn!("CORS: allowing ALL origins �?do NOT use in production");
        // Use Any origin without credentials (not permissive() which allows credentials)
        CorsLayer::new()
            .allow_origin(tower_http::cors::Any)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
            ])
            .allow_headers(tower_http::cors::Any)
            .allow_credentials(false)
    } else if origins.trim().is_empty() {
        // Same-origin only �?no cross-origin requests allowed
        CorsLayer::new()
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
            ])
            .allow_headers(tower_http::cors::Any)
    } else {
        let allowed: Vec<axum::http::HeaderValue> = origins
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        tracing::info!("CORS: allowing origins: {:?}", allowed);
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(allowed))
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
            ])
            .allow_headers(tower_http::cors::Any)
    }
}

/// Set by `POST /api/shutdown`; polled by main's graceful-stop sentinel so an
/// ops stop can take the clean path (persist row counts, drain in-flight work).
static SHUTDOWN_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// True once `POST /api/shutdown` has been called.
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Requests a graceful process shutdown.
async fn request_shutdown() -> impl IntoResponse {
    SHUTDOWN_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    tracing::info!("Shutdown requested via /api/shutdown");
    (StatusCode::OK, Json(json!({"status": "shutting down"})))
}

/// Builds the HTTP router with all API endpoints (no auth).
#[allow(dead_code)]
pub fn build_router(state: AppState, cors_origins: &str) -> Router {
    use axum::extract::DefaultBodyLimit;

    // Max request body size: 64 MB
    const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;

    let router = Router::new()
        // Health check
        .route("/api/health", get(health))
        .route("/api/health/ready", get(health_ready))
        .route("/api/health/live", get(health_live))
        .route("/api/alerts", get(alerts_handler))
        // Metrics (Prometheus and JSON)
        .route("/metrics", get(metrics_prometheus))
        .route("/api/metrics", get(metrics_json))
        // SQL query execution
        .route("/api/query", post(execute_query))
        // Batch query execution (enterprise — routed below)
        // SPARQL query execution
        .route("/sparql", post(sparql_query))
        .route("/api/sparql", post(sparql_query))
        // Vector search
        .route("/api/vector/search", post(vector_search))
        // Hybrid query: SQL + vector search
        .route("/api/hybrid/query", post(hybrid_query))
        // Semantic retrieval (fusion query patterns)
        .route("/api/semantic/trace", post(crate::semantic::semantic_trace))
        .route("/api/semantic/infer", post(crate::semantic::semantic_infer))
        .route("/api/semantic/path", post(crate::semantic::semantic_path))
        .route(
            "/api/semantic/explain",
            post(crate::semantic::semantic_explain),
        )
        // Schema introspection
        .route("/api/schema", get(get_schema))
        // Cluster info
        .route("/api/cluster", get(cluster_info))
        // Backup and flush
        .route("/api/backup", post(backup))
        .route("/api/backup/verify", post(verify_backup_endpoint))
        .route("/api/restore", post(restore_endpoint))
        .route("/api/flush", post(flush))
        .route("/api/compact", post(compact))
        // Graceful shutdown (persists row counts, drains, exits)
        .route("/api/shutdown", post(request_shutdown))
        // Recovery: export all Put entries (including tombstoned) to JSONL
        .route("/api/recover", post(recover_entries))
        // Living data activation
        .route("/api/activate", post(activate_entries))
        // Transaction endpoints
        .route("/api/transaction/begin", post(transaction_begin))
        .route("/api/transaction/execute", post(transaction_execute))
        .route("/api/transaction/commit", post(transaction_commit))
        .route("/api/transaction/rollback", post(transaction_rollback))
        // Cursor pagination
        .route("/api/cursor", post(cursor_query))
        // Export / Import
        .route("/api/export", post(export_data))
        .route("/api/import", post(import_data))
        // STTRL spatio-temporal rules (Phase 6.1)
        .route("/api/sttrl/rules", get(crate::sttrl_api::list_rules))
        .route("/api/sttrl/rule", post(crate::sttrl_api::upsert_rule))
        .route(
            "/api/sttrl/rule/:name",
            delete(crate::sttrl_api::delete_rule),
        )
        .route(
            "/api/sttrl/evaluate",
            post(crate::sttrl_api::evaluate_event),
        )
        // Digital Twin layout persistence
        .route(
            "/api/digital-twin/layout",
            get(get_digital_twin_layout).put(save_digital_twin_layout),
        );

    #[cfg(feature = "sharding")]
    let router = router
        // Sharding configuration
        .route(
            "/api/sharding/config",
            get(get_sharding_config).put(update_sharding_config),
        )
        .route("/api/sharding/shard", post(add_shard))
        .route("/api/sharding/class", post(assign_class_shard))
        .route("/api/sharding/status", get(get_sharding_status))
        // Migration endpoints
        .route("/api/sharding/migrate", post(start_migration))
        .route(
            "/api/sharding/migrate/progress",
            put(update_migration_progress),
        )
        .route("/api/sharding/migrate/complete", post(complete_migration))
        .route("/api/sharding/migrate/cancel", post(cancel_migration))
        .route("/api/sharding/migrations", get(list_migrations))
        // Rebalance endpoints
        .route("/api/sharding/rebalance", post(rebalance_shards))
        // Scale endpoints
        .route("/api/sharding/scale/add", post(add_shard_and_rebalance))
        .route("/api/sharding/scale/remove", post(remove_shard))
        // Split endpoints
        .route("/api/sharding/split", post(split_shard));

    let router = router
        // API documentation
        .route("/api/docs", get(swagger_ui))
        .route("/api/openapi.json", get(openapi_spec))
        // Web console
        .route("/console", get(web_console))
        .route("/", get(web_console))
        // Digital Twin
        .route("/digital-twin", get(digital_twin));

    // Enterprise-only routes (community builds get a 403 stub)
    #[cfg(feature = "enterprise")]
    let router = router
        .route(
            "/api/semantic/similar",
            post(crate::semantic::semantic_similar),
        )
        .route(
            "/api/semantic/expand",
            post(crate::semantic::semantic_expand),
        )
        .route("/api/semantic/gap", post(crate::semantic::semantic_gap))
        .route(
            "/api/semantic/bridge",
            post(crate::semantic::semantic_bridge),
        )
        .route(
            "/api/semantic/subgraph",
            post(crate::semantic::semantic_subgraph),
        )
        .route("/api/batch", post(batch_query))
        .route("/api/backup/incremental", post(backup_incremental));

    #[cfg(not(feature = "enterprise"))]
    let router = router
        .route("/api/semantic/similar", post(graph_enterprise_stub))
        .route("/api/semantic/expand", post(graph_enterprise_stub))
        .route("/api/semantic/gap", post(graph_enterprise_stub))
        .route("/api/semantic/bridge", post(graph_enterprise_stub))
        .route("/api/semantic/subgraph", post(graph_enterprise_stub))
        .route("/api/batch", post(graph_enterprise_stub))
        .route("/api/backup/incremental", post(graph_enterprise_stub));

    router
        .layer(DefaultBodyLimit::max(MAX_BODY_SIZE))
        .layer(build_cors_layer(cors_origins))
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(ontodb_headers_mw))
        .with_state(state)
}

/// Middleware: add OntoDB copyright headers to every response.
async fn ontodb_headers_mw(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert("X-Powered-By", "OntoDB".parse().unwrap());
    headers.insert(
        "X-OntoDB-Version",
        onto_core::ONTODB_VERSION.parse().unwrap(),
    );
    response
}

/// Builds the HTTP router with authentication and rate limiting.
pub fn build_router_with_auth(
    state: AppState,
    auth_state: crate::auth::AuthState,
    rate_limiter: crate::rate_limit::RateLimiter,
    admin_state: crate::admin::AdminState,
    cors_origins: &str,
) -> Router {
    use axum::middleware;

    // Admin sub-router with its own state (keys plane + RBAC policy plane,
    // design §13) — single builder in `admin::admin_router`.
    let admin_routes = crate::admin::admin_router().with_state(admin_state);

    let router = Router::new()
        // Health check and metrics (no auth required)
        .route("/api/health", get(health))
        .route("/api/health/ready", get(health_ready))
        .route("/api/health/live", get(health_live))
        .route("/api/alerts", get(alerts_handler))
        .route("/metrics", get(metrics_prometheus))
        .route("/api/metrics", get(metrics_json))
        // Protected routes
        .route("/api/query", post(execute_query))
        .route("/sparql", post(sparql_query))
        .route("/api/sparql", post(sparql_query))
        .route("/api/vector/search", post(vector_search))
        .route("/api/hybrid/query", post(hybrid_query))
        .route("/api/semantic/trace", post(crate::semantic::semantic_trace))
        .route("/api/semantic/infer", post(crate::semantic::semantic_infer))
        .route("/api/semantic/path", post(crate::semantic::semantic_path))
        .route(
            "/api/semantic/explain",
            post(crate::semantic::semantic_explain),
        )
        .route("/api/schema", get(get_schema))
        .route("/api/cluster", get(cluster_info))
        // Graph endpoints
        .route("/api/graph/vertex", post(add_vertex))
        .route("/api/graph/edge", post(add_edge))
        .route("/api/graph/traverse", post(graph_traverse))
        .route("/api/graph/shortest-path", post(graph_shortest_path))
        .route(
            "/api/graph/vertex/:id",
            get(get_vertex).delete(delete_vertex),
        )
        .route("/api/graph/neighbors/:id", get(get_neighbors))
        .route("/api/graph/cache/status", get(graph_cache_status))
        .route("/api/graph/cache/stats", get(graph_cache_stats))
        .route("/api/graph/cache/preload", post(graph_cache_preload));

    // Visualization routes
    let router = router
        .route("/api/graph/visualize/dot", get(graph_visualize_dot))
        .route("/api/graph/visualize/d3", get(graph_visualize_d3))
        .route(
            "/api/graph/visualize/cytoscape",
            get(graph_visualize_cytoscape),
        )
        .route("/api/graph/visualize/mermaid", get(graph_visualize_mermaid));

    // Graph routes (all editions — engine layer is edition-uniform)
    let router = router
        .route("/api/graph/reasoning/infer", post(graph_reasoning_infer))
        .route(
            "/api/graph/reasoning/explain",
            post(graph_reasoning_explain),
        )
        .route("/api/graph/pattern/match", post(graph_pattern_match))
        .route("/api/graph/gnn/embed", post(graph_gnn_embed))
        .route(
            "/api/graph/distributed/status",
            get(graph_distributed_status),
        )
        .route("/api/graph/streaming/event", post(graph_streaming_event))
        .route("/api/graph/streaming/stats", get(graph_streaming_stats))
        .route("/api/graph/analyze/dijkstra", post(graph_analyze_dijkstra));

    // Enterprise-only routes (community builds get a 403 stub)
    #[cfg(feature = "enterprise")]
    let router = router
        .route(
            "/api/semantic/similar",
            post(crate::semantic::semantic_similar),
        )
        .route(
            "/api/semantic/expand",
            post(crate::semantic::semantic_expand),
        )
        .route("/api/semantic/gap", post(crate::semantic::semantic_gap))
        .route(
            "/api/semantic/bridge",
            post(crate::semantic::semantic_bridge),
        )
        .route(
            "/api/semantic/subgraph",
            post(crate::semantic::semantic_subgraph),
        )
        .route("/api/batch", post(batch_query))
        .route("/api/backup/incremental", post(backup_incremental));

    #[cfg(not(feature = "enterprise"))]
    let router = router
        .route("/api/semantic/similar", post(graph_enterprise_stub))
        .route("/api/semantic/expand", post(graph_enterprise_stub))
        .route("/api/semantic/gap", post(graph_enterprise_stub))
        .route("/api/semantic/bridge", post(graph_enterprise_stub))
        .route("/api/semantic/subgraph", post(graph_enterprise_stub))
        .route("/api/batch", post(graph_enterprise_stub))
        .route("/api/backup/incremental", post(graph_enterprise_stub));

    // Remaining routes before sharding
    let router = router
        // Backup and flush (Admin only)
        .route("/api/backup", post(backup))
        .route("/api/backup/verify", post(verify_backup_endpoint))
        .route("/api/restore", post(restore_endpoint))
        .route("/api/flush", post(flush))
        .route("/api/compact", post(compact))
        // Graceful shutdown (persists row counts, drains, exits)
        .route("/api/shutdown", post(request_shutdown))
        // Recovery: export all Put entries (including tombstoned) to JSONL
        .route("/api/recover", post(recover_entries))
        // Living data activation
        .route("/api/activate", post(activate_entries))
        // Transaction endpoints
        .route("/api/transaction/begin", post(transaction_begin))
        .route("/api/transaction/execute", post(transaction_execute))
        .route("/api/transaction/commit", post(transaction_commit))
        .route("/api/transaction/rollback", post(transaction_rollback))
        // Cursor pagination
        .route("/api/cursor", post(cursor_query))
        // Export / Import
        .route("/api/export", post(export_data))
        .route("/api/import", post(import_data))
        // STTRL spatio-temporal rules (Phase 6.1)
        .route("/api/sttrl/rules", get(crate::sttrl_api::list_rules))
        .route("/api/sttrl/rule", post(crate::sttrl_api::upsert_rule))
        .route(
            "/api/sttrl/rule/:name",
            delete(crate::sttrl_api::delete_rule),
        )
        .route(
            "/api/sttrl/evaluate",
            post(crate::sttrl_api::evaluate_event),
        )
        // Digital Twin layout persistence
        .route(
            "/api/digital-twin/layout",
            get(get_digital_twin_layout).put(save_digital_twin_layout),
        );

    #[cfg(feature = "sharding")]
    let router = router
        // Sharding configuration (Admin only)
        .route(
            "/api/sharding/config",
            get(get_sharding_config).put(update_sharding_config),
        )
        .route("/api/sharding/shard", post(add_shard))
        .route("/api/sharding/class", post(assign_class_shard))
        .route("/api/sharding/status", get(get_sharding_status))
        // Migration endpoints (Admin only)
        .route("/api/sharding/migrate", post(start_migration))
        .route(
            "/api/sharding/migrate/progress",
            put(update_migration_progress),
        )
        .route("/api/sharding/migrate/complete", post(complete_migration))
        .route("/api/sharding/migrate/cancel", post(cancel_migration))
        .route("/api/sharding/migrations", get(list_migrations))
        // Rebalance endpoints (Admin only)
        .route("/api/sharding/rebalance", post(rebalance_shards))
        // Scale endpoints (Admin only)
        .route("/api/sharding/scale/add", post(add_shard_and_rebalance))
        .route("/api/sharding/scale/remove", post(remove_shard))
        // Split endpoints (Admin only)
        .route("/api/sharding/split", post(split_shard));

    router
        // API documentation and console (no auth required)
        .route("/api/docs", get(swagger_ui))
        .route("/api/openapi.json", get(openapi_spec))
        .route("/console", get(web_console))
        .route("/", get(web_console))
        // Digital Twin (no auth required)
        .route("/digital-twin", get(digital_twin))
        // Merge admin routes (after main routes to avoid conflicts)
        .merge(admin_routes)
        // Apply rate limiting middleware
        .layer(middleware::from_fn_with_state(
            rate_limiter,
            crate::rate_limit::rate_limit_middleware,
        ))
        // Apply auth middleware
        .layer(middleware::from_fn_with_state(
            auth_state,
            crate::auth::auth_middleware,
        ))
        .layer(build_cors_layer(cors_origins))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .layer(axum::middleware::from_fn(ontodb_headers_mw))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Middleware that adds security headers to all responses.
async fn security_headers_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        "nosniff".parse().expect("should be valid"),
    );
    headers.insert("x-frame-options", "DENY".parse().expect("should be valid"));
    headers.insert(
        "x-xss-protection",
        "1; mode=block".parse().expect("should be valid"),
    );
    headers.insert(
        "referrer-policy",
        "strict-origin-when-cross-origin"
            .parse()
            .expect("should be valid"),
    );
    headers.insert(
        "content-security-policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'"
            .parse()
            .expect("should be valid"),
    );
    response
}

/// GET /api/health - Comprehensive health check endpoint.
/// Actually probes storage engine, WAL, and memory.
async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let uptime = state.metrics.started_at.elapsed().as_secs();

    // Probe storage engine
    let (storage_status, storage_detail) = match state.executor.engine_stats() {
        Some(stats) => {
            let detail = json!({
                "memtable_entries": stats.memtable_entries,
                "memtable_size_bytes": stats.memtable_size,
                "total_sstables": stats.total_sstables,
                "sst_size_bytes": stats.total_sst_size,
                "num_levels": stats.num_levels,
            });
            ("ok", Some(detail))
        }
        None => ("error", Some(json!({"error": "engine stats unavailable"}))),
    };

    // Probe query engine (try a parse that OntoDB supports)
    let query_status = match QueryParser::parse("SELECT * FROM health_check") {
        Ok(_) => "ok",
        Err(_) => "error",
    };

    let all_ok = storage_status == "ok" && query_status == "ok";
    let status = if all_ok { "ok" } else { "degraded" };

    let mut checks = json!({
        "storage": storage_status,
        "query_engine": query_status,
    });
    if let Some(detail) = storage_detail {
        checks["storage_detail"] = detail;
    }

    let code = if all_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        code,
        Json(json!({
            "status": status,
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "OntoDB",
            "uptime_seconds": uptime,
            "checks": checks,
        })),
    )
}

/// GET /api/health/ready - Kubernetes readiness probe.
/// Returns 200 only if the engine can accept queries.
async fn health_ready(State(state): State<AppState>) -> impl IntoResponse {
    // Check: engine stats available (storage alive)
    let engine_ok = state.executor.engine_stats().is_some();
    // Check: parser works (query engine alive) �?use a query syntax that always parses
    let parser_ok = QueryParser::parse("SELECT * FROM health_check").is_ok()
        || QueryParser::parse("CREATE CLASS health_check").is_ok();

    if engine_ok && parser_ok {
        (StatusCode::OK, Json(json!({"status": "ready"})))
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "engine": engine_ok,
                "parser": parser_ok,
            })),
        )
    }
}

/// GET /api/health/live - Kubernetes liveness probe.
/// Returns 200 if the server process is alive.
async fn health_live() -> impl IntoResponse {
    Json(json!({
        "status": "alive"
    }))
}

/// GET /metrics - Prometheus metrics endpoint.
/// Returns metrics in Prometheus exposition format.
async fn metrics_prometheus(State(state): State<AppState>) -> impl IntoResponse {
    // Refresh storage metrics from engine state
    if let Some(stats) = state.executor.engine_stats() {
        state.metrics.update_storage_stats(
            stats.total_sstables,
            stats.memtable_entries,
            state.metrics.compactions_total.get(), // compactions tracked separately
        );
    }
    let metrics = state.metrics.to_prometheus();
    (
        StatusCode::OK,
        [("Content-Type", "text/plain; version=0.0.4; charset=utf-8")],
        metrics,
    )
}

/// GET /api/metrics - JSON metrics endpoint.
/// Returns metrics in JSON format for programmatic access.
async fn metrics_json(State(state): State<AppState>) -> impl IntoResponse {
    // Refresh storage metrics from engine state
    if let Some(stats) = state.executor.engine_stats() {
        state.metrics.update_storage_stats(
            stats.total_sstables,
            stats.memtable_entries,
            state.metrics.compactions_total.get(),
        );
    }
    let m = &state.metrics;
    Json(json!({
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_seconds": m.started_at.elapsed().as_secs(),
        },
        "queries": {
            "total": m.queries_total.get(),
            "by_type": {
                "select": m.queries_select.get(),
                "insert": m.queries_insert.get(),
                "update": m.queries_update.get(),
                "delete": m.queries_delete.get(),
                "vector_search": m.queries_vector_search.get(),
                "other": m.queries_other.get(),
            },
            "errors": m.query_errors.get(),
            "parse_errors": m.parse_errors.get(),
            "latency": {
                "count": m.query_latency.count(),
                "sum_seconds": m.query_latency.sum(),
            }
        },
        "vector_search": {
            "latency": {
                "count": m.vector_search_latency.count(),
                "sum_seconds": m.vector_search_latency.sum(),
            },
            "results_total": m.vector_search_results.get(),
        },
        "connections": {
            "http": {
                "total": m.http_connections_total.get(),
                "active": m.http_connections_active.get(),
            },
            "tcp": {
                "total": m.tcp_connections_total.get(),
                "active": m.tcp_connections_active.get(),
            }
        },
        "auth": {
            "attempts": m.auth_attempts.get(),
            "successes": m.auth_successes.get(),
            "failures": m.auth_failures.get(),
        },
        "rate_limiting": {
            "limited_total": m.rate_limited_total.get(),
        },
        "storage": {
            "sstable_count": m.sstable_count.get(),
            "entries": m.storage_entries.get(),
            "compactions": m.compactions_total.get(),
        },
        "slow_queries": {
            "total": m.slow_queries_total.get(),
            "threshold_seconds": SLOW_QUERY_THRESHOLD_SECS,
        }
    }))
}

/// GET /api/alerts - Current alert states (community basic alerting).
async fn alerts_handler(State(state): State<AppState>) -> impl IntoResponse {
    let Some(ref mgr) = state.alerts else {
        return Json(json!({"alerts": [], "firing": 0, "note": "alerting not enabled"}));
    };
    let alerts = mgr.states_snapshot();
    let firing = mgr.firing_count();
    Json(json!({
        "alerts": alerts,
        "firing": firing,
        "total": alerts.len(),
        "channels": mgr.channel_names(),
    }))
}

/// POST /api/query - Execute a SQL or OntoDB query.
///
/// Request body:
/// ```json
/// {
///     "query": "SELECT * FROM Product WHERE price > 100",
///     "pretty": false
/// }
/// ```
/// Builds the query-actor identity (namespace scope + audit label) from the
/// authenticated key info, falling back to "anonymous" when auth is disabled.
/// `principal_id` carries the key's RBAC principal (api_keys.json `principal`)
/// so `prepare_as` can enforce class/namespace grants; keys without one keep
/// the pre-RBAC namespace-ACL behavior.
pub(crate) fn actor_of(
    info: Option<crate::auth::KeyInfo>,
    client_ip: &str,
) -> onto_query::QueryActor {
    match info {
        Some(k) => {
            let is_admin = k.permission == crate::auth::Permission::Admin;
            onto_query::QueryActor {
                label: k.description,
                namespace: k.namespace,
                client_ip: client_ip.to_string(),
                is_admin,
                principal_id: k.principal,
            }
        }
        None => onto_query::QueryActor {
            label: "anonymous".to_string(),
            namespace: None,
            client_ip: client_ip.to_string(),
            is_admin: true,
            principal_id: None,
        },
    }
}

async fn execute_query(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<QueryRequest>,
) -> axum::response::Response {
    let start = std::time::Instant::now();
    let client_ip = addr.ip().to_string();
    let actor = actor_of(caller.map(|e| e.0), &client_ip);

    let query = req.query.trim_end_matches(';').trim();
    // Try OntoQL parser first, fall back to SQL parser
    let ast = match OntoQLParser::parse(query) {
        Ok(ontoql_ast) => {
            // Handle triple operations directly via TripleStore
            match &ontoql_ast {
                onto_query::OntoQLAst::InsertTriple {
                    subject,
                    predicate,
                    object,
                } => {
                    if let Some(ts) = state.executor.triple_store() {
                        match ts.add_triple(subject, predicate, object) {
                            Ok(()) => {
                                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                                state.metrics.record_query(
                                    "INSERT_TRIPLE",
                                    elapsed_ms / 1000.0,
                                    true,
                                );
                                return (
                                    StatusCode::OK,
                                    PrettyJson(
                                        ApiResponse::success(
                                            json!({"message": "Triple inserted"}),
                                            elapsed_ms,
                                        ),
                                        req.pretty,
                                    ),
                                )
                                    .into_response();
                            }
                            Err(e) => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    PrettyJson(ApiResponse::<Value>::error(e), false),
                                )
                                    .into_response();
                            }
                        }
                    } else {
                        return (
                            StatusCode::BAD_REQUEST,
                            PrettyJson(
                                ApiResponse::<Value>::error(
                                    "TripleStore not configured".to_string(),
                                ),
                                false,
                            ),
                        )
                            .into_response();
                    }
                }
                onto_query::OntoQLAst::InsertTriples { triples } => {
                    if let Some(ts) = state.executor.triple_store() {
                        let count = triples.len();
                        match ts.add_triples(
                            &triples
                                .iter()
                                .map(|(s, p, o)| (s.clone(), p.clone(), o.clone()))
                                .collect::<Vec<_>>(),
                        ) {
                            Ok(_) => {
                                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                                state.metrics.record_query(
                                    "INSERT_TRIPLES",
                                    elapsed_ms / 1000.0,
                                    true,
                                );
                                return (
                                    StatusCode::OK,
                                    PrettyJson(
                                        ApiResponse::success(
                                            json!({"message": format!("{} triples inserted", count)}),
                                            elapsed_ms,
                                        ),
                                        req.pretty,
                                    ),
                                ).into_response();
                            }
                            Err(e) => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    PrettyJson(ApiResponse::<Value>::error(e), false),
                                )
                                    .into_response();
                            }
                        }
                    } else {
                        return (
                            StatusCode::BAD_REQUEST,
                            PrettyJson(
                                ApiResponse::<Value>::error(
                                    "TripleStore not configured".to_string(),
                                ),
                                false,
                            ),
                        )
                            .into_response();
                    }
                }
                onto_query::OntoQLAst::DeleteTriple {
                    subject,
                    predicate,
                    object,
                } => {
                    if let Some(ts) = state.executor.triple_store() {
                        match ts.remove_triple(subject, predicate, object) {
                            Ok(()) => {
                                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                                state.metrics.record_query(
                                    "DELETE_TRIPLE",
                                    elapsed_ms / 1000.0,
                                    true,
                                );
                                return (
                                    StatusCode::OK,
                                    PrettyJson(
                                        ApiResponse::success(
                                            json!({"message": "Triple deleted"}),
                                            elapsed_ms,
                                        ),
                                        req.pretty,
                                    ),
                                )
                                    .into_response();
                            }
                            Err(e) => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    PrettyJson(ApiResponse::<Value>::error(e), false),
                                )
                                    .into_response();
                            }
                        }
                    } else {
                        return (
                            StatusCode::BAD_REQUEST,
                            PrettyJson(
                                ApiResponse::<Value>::error(
                                    "TripleStore not configured".to_string(),
                                ),
                                false,
                            ),
                        )
                            .into_response();
                    }
                }
                onto_query::OntoQLAst::DropClass { name } => {
                    // DROP CLASS deletes the auto-created ontology entry (CREATE CLASS ↔ DROP CLASS)
                    match state.executor.drop_ontology(name) {
                        Ok(()) => {
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state
                                .metrics
                                .record_query("DROP_CLASS", elapsed_ms / 1000.0, true);
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(
                                        json!({"message": format!("Class '{}' dropped", name)}),
                                        elapsed_ms,
                                    ),
                                    req.pretty,
                                ),
                            )
                                .into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::BAD_REQUEST,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::DropProperty { name, domain } => {
                    match state.executor.drop_ontology_property(&name, &domain) {
                        Ok(()) => {
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state
                                .metrics
                                .record_query("DROP_PROPERTY", elapsed_ms / 1000.0, true);
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(
                                        json!({"message": format!(
                                            "Property '{}' dropped from '{}'",
                                            name, domain
                                        )}),
                                        elapsed_ms,
                                    ),
                                    req.pretty,
                                ),
                            )
                                .into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::BAD_REQUEST,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::DropOntology { name } => {
                    match state.executor.drop_ontology(name) {
                        Ok(()) => {
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state
                                .metrics
                                .record_query("DROP_ONTOLOGY", elapsed_ms / 1000.0, true);
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(
                                        json!({"message": format!("Ontology '{}' dropped", name)}),
                                        elapsed_ms,
                                    ),
                                    req.pretty,
                                ),
                            )
                                .into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::BAD_REQUEST,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::CreateClass { name, extends, .. } => {
                    if let Some(parent) = extends {
                        // Handle EXTENDS: update existing class's superclass
                        match state.executor.add_class_extends(name, parent) {
                            Ok(()) => {
                                let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                                state.metrics.record_query(
                                    "ALTER_CLASS_EXTENDS",
                                    elapsed_ms / 1000.0,
                                    true,
                                );
                                return (
                                    StatusCode::OK,
                                    PrettyJson(
                                        ApiResponse::success(
                                            json!({"message": format!("Class '{}' now extends '{}'", name, parent)}),
                                            elapsed_ms,
                                        ),
                                        req.pretty,
                                    ),
                                ).into_response();
                            }
                            Err(e) => {
                                return (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                                )
                                    .into_response();
                            }
                        }
                    }
                    // No EXTENDS: fall through to normal CREATE ONTOLOGY path below
                    match ontoql_ast.to_query_ast() {
                        Ok(parsed) => parsed,
                        Err(e) => {
                            return (
                                StatusCode::BAD_REQUEST,
                                PrettyJson(
                                    ApiResponse::<Value>::error(format!(
                                        "OntoQL translation error: {}",
                                        e
                                    )),
                                    false,
                                ),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::CreateProperty {
                    name,
                    domain,
                    range,
                    required,
                    multi_valued,
                    inverse_of,
                    characteristics,
                    ..
                } => {
                    use onto_query::ontoql::Characteristic;
                    let is_functional = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Functional));
                    let is_symmetric = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Symmetric));
                    let is_transitive = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Transitive));
                    match state.executor.add_ontology_property(
                        name,
                        domain,
                        range,
                        *required,
                        *multi_valued,
                        inverse_of.as_deref(),
                        is_functional,
                        is_symmetric,
                        is_transitive,
                    ) {
                        Ok(()) => {
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state.metrics.record_query(
                                "CREATE_PROPERTY",
                                elapsed_ms / 1000.0,
                                true,
                            );
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(
                                        json!({"message": format!("Property '{}' added to '{}'", name, domain)}),
                                        elapsed_ms,
                                    ),
                                    req.pretty,
                                ),
                            ).into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::AlterProperty {
                    name,
                    domain,
                    range,
                    inverse_of,
                    characteristics,
                    required,
                } => {
                    use onto_query::ontoql::Characteristic;
                    let is_functional = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Functional));
                    let is_symmetric = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Symmetric));
                    let is_transitive = characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::Transitive));
                    if characteristics
                        .iter()
                        .any(|c| matches!(c, Characteristic::InverseFunctional))
                    {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            PrettyJson(
                                ApiResponse::<Value>::error(
                                    "INVERSE FUNCTIONAL characteristic is not supported",
                                ),
                                false,
                            ),
                        )
                            .into_response();
                    }
                    match state.executor.alter_ontology_property(
                        name,
                        domain,
                        range.as_deref(),
                        *required,
                        inverse_of.as_deref(),
                        is_functional,
                        is_symmetric,
                        is_transitive,
                    ) {
                        Ok(()) => {
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state
                                .metrics
                                .record_query("ALTER_PROPERTY", elapsed_ms / 1000.0, true);
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(
                                        json!({"message": format!("Property '{}' on '{}' updated", name, domain)}),
                                        elapsed_ms,
                                    ),
                                    req.pretty,
                                ),
                            ).into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                onto_query::OntoQLAst::SelectTriples {
                    subject,
                    predicate,
                    object,
                    limit,
                } => {
                    let results = state.executor.query_triples(
                        subject.as_deref(),
                        predicate.as_deref(),
                        object.as_deref(),
                    );
                    match results {
                        Ok(mut rows) => {
                            if let Some(l) = limit {
                                rows.truncate(*l);
                            }
                            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
                            state
                                .metrics
                                .record_query("SELECT_TRIPLE", elapsed_ms / 1000.0, true);
                            return (
                                StatusCode::OK,
                                PrettyJson(
                                    ApiResponse::success(json!(rows), elapsed_ms),
                                    req.pretty,
                                ),
                            )
                                .into_response();
                        }
                        Err(e) => {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                PrettyJson(ApiResponse::<Value>::error(e.to_string()), false),
                            )
                                .into_response();
                        }
                    }
                }
                _ => {
                    // Non-triple OntoQL operation - translate to QueryAst
                    match ontoql_ast.to_query_ast() {
                        Ok(ast) => ast,
                        Err(e) => {
                            state.metrics.record_parse_error();
                            return (
                                StatusCode::BAD_REQUEST,
                                PrettyJson(
                                    ApiResponse::<Value>::error(format!(
                                        "OntoQL translation error: {}",
                                        e
                                    )),
                                    false,
                                ),
                            )
                                .into_response();
                        }
                    }
                }
            }
        }
        Err(_) => {
            // OntoQL parser didn't recognize it �?try SQL parser
            match QueryParser::parse(query) {
                Ok(ast) => ast,
                Err(e) => {
                    state.metrics.record_parse_error();
                    return (
                        StatusCode::BAD_REQUEST,
                        PrettyJson(
                            ApiResponse::<Value>::error(format!("Parse error: {}", e)),
                            false,
                        ),
                    )
                        .into_response();
                }
            }
        }
    };

    // Determine query type for metrics
    let query_type = match &ast {
        QueryAst::Select { .. } => "SELECT",
        QueryAst::Insert { .. } => "INSERT",
        QueryAst::Update { .. } => "UPDATE",
        QueryAst::Delete { .. } => "DELETE",
        QueryAst::VectorSearch { .. } => "VECTOR_SEARCH",
        _ => "OTHER",
    };

    let t_parse = start.elapsed().as_secs_f64() * 1000.0;
    let t_exec_start = std::time::Instant::now();

    // Streaming path: simple SELECTs start flushing rows while the rest of
    // the scan is still running. This is what cuts TTFT — the socket sees the
    // first batch before the full result set is materialized.
    //
    // Small result sets skip streaming: `std::thread::spawn` + channel
    // overhead dominates the actual scan for tiny LIMITs (the
    // `__ontology__`-shaped query), capping throughput at ~3k rps.
    //
    // Exception: ORDER BY + small LIMIT still streams — the ordered-index
    // path (`stream_ordered_index_read`) walks the index in key order and
    // stops after LIMIT rows. Without streaming it would fall back to the
    // plan executor which, before the index-scan-for-orderby fix, always
    // chose SeqScan + Sort for bare ORDER BY (43s for LIMIT 15).
    let has_order_by = match &ast {
        QueryAst::Select { order_by, .. } => !order_by.is_empty(),
        _ => false,
    };
    let small_limit = match &ast {
        QueryAst::Select { limit: Some(l), .. } => *l <= 100,
        _ => false,
    };
    // INFER materialize streams inferred triples as they are derived —
    // full-closure walks (go_is_a over 48k edges) must not materialize.
    let infer_stream = matches!(
        &ast,
        QueryAst::Infer {
            materialize: true,
            ..
        }
    );
    let streamable = !req.pretty
        && (infer_stream
            || ((!small_limit || has_order_by)
                && onto_query::QueryExecutor::is_read_only_query(&ast)
                && onto_query::QueryExecutor::is_streamable_select(&ast)));

    if streamable {
        let (tx, rx) = std::sync::mpsc::sync_channel::<StreamEvent>(8);
        let executor = state.executor.clone();
        let ast_for_stream = ast.clone();
        let actor_for_stream = actor.clone();
        std::thread::spawn(move || {
            let send = |ev: StreamEvent| -> bool { tx.send(ev).is_ok() };
            let mut sink = |batch: Vec<serde_json::Map<String, Value>>| -> bool {
                send(StreamEvent::Batch(batch))
            };
            let ast_for_stream = match executor.prepare_as(&ast_for_stream, &actor_for_stream) {
                Ok(a) => a.into_owned(),
                Err(e) => {
                    let _ = send(StreamEvent::Error(e.to_string()));
                    return;
                }
            };
            let result = match &ast_for_stream {
                QueryAst::Infer { query, rules, .. } => {
                    // Bound the walk so a full-closure INFER cannot buffer
                    // unbounded memory server-side; the cap is generous.
                    executor.execute_infer_streaming(
                        query.as_ref(),
                        rules,
                        Some(1_000_000usize),
                        &executor.engine().default_engine(),
                        Some(&actor_for_stream),
                        &mut sink,
                    )
                }
                _ => executor.execute_read_streaming(&ast_for_stream, &mut sink),
            };
            match result {
                Ok(_) => {
                    let _ = send(StreamEvent::Done);
                }
                Err(e) => {
                    let _ = send(StreamEvent::Error(e.to_string()));
                }
            }
        });

        // Wait for the first event so pre-row failures can still be HTTP errors.
        // block_in_place keeps this async worker from being counted as blocked
        // for scheduling purposes while we wait on the sync channel.
        let first = tokio::task::block_in_place(|| rx.recv());
        let t_exec = t_exec_start.elapsed().as_secs_f64() * 1000.0;
        match first {
            Ok(StreamEvent::Batch(batch)) => {
                let row_count = batch.len();
                let elapsed = start.elapsed().as_secs_f64();
                state.metrics.record_query(query_type, elapsed, true);
                let audit_entry = state.audit.create_query_entry(
                    &client_ip,
                    None,
                    query_type,
                    query,
                    elapsed * 1000.0,
                    true,
                    None,
                );
                state.audit.log(audit_entry);
                if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
                    state.metrics.slow_queries_total.inc();
                    tracing::warn!(
                        target: "slow_query",
                        query_type = query_type,
                        elapsed_ms = elapsed * 1000.0,
                        query = truncate_utf8(query, 200),
                        "slow query detected"
                    );
                    tracing::info!(
                        target: "query_timing",
                        parse_ms = t_parse,
                        exec_ms = t_exec,
                        serialize_ms = 0.0,
                        total_ms = elapsed * 1000.0,
                        rows = row_count,
                        "query timing breakdown (streaming, first batch)"
                    );
                }
                return (
                    StatusCode::OK,
                    StreamedRowsChannel {
                        first: batch,
                        rx,
                        start,
                    },
                )
                    .into_response();
            }
            Ok(StreamEvent::Done) | Err(_) => {
                // Empty result or the producer died before any batch.
                let elapsed = start.elapsed().as_secs_f64();
                state.metrics.record_query(query_type, elapsed, true);
                let audit_entry = state.audit.create_query_entry(
                    &client_ip,
                    None,
                    query_type,
                    query,
                    elapsed * 1000.0,
                    true,
                    None,
                );
                state.audit.log(audit_entry);
                let response = ApiResponse::success(json!([]), elapsed * 1000.0);
                return (StatusCode::OK, PrettyJson(response, false)).into_response();
            }
            Ok(StreamEvent::Error(msg)) => {
                let elapsed = start.elapsed().as_secs_f64();
                state.metrics.record_query(query_type, elapsed, false);
                let audit_entry = state.audit.create_query_entry(
                    &client_ip,
                    None,
                    query_type,
                    query,
                    elapsed * 1000.0,
                    false,
                    Some(msg.clone()),
                );
                state.audit.log(audit_entry);
                let safe_msg = sanitize_error(&msg);
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    PrettyJson(ApiResponse::<Value>::error(safe_msg), false),
                )
                    .into_response();
            }
        }
    }

    let result = {
        let executor = state.executor.clone();
        let ast_for_exec = ast.clone();
        let actor = actor.clone();
        let is_read = onto_query::QueryExecutor::is_read_only_query(&ast);
        tokio::task::spawn_blocking(move || {
            if is_read {
                executor.execute_read_as(&ast_for_exec, &actor)
            } else {
                executor.execute_as(&ast_for_exec, &actor)
            }
        })
        .await
        .unwrap_or_else(|e| {
            Err(onto_core::CoreError::Custom(format!(
                "query task join: {e}"
            )))
        })
    };
    let t_exec = t_exec_start.elapsed().as_secs_f64() * 1000.0;
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            let elapsed = start.elapsed().as_secs_f64();
            state.metrics.record_query(query_type, elapsed, false);
            // Audit log �?failed query
            let err_msg = e.to_string();
            let audit_entry = state.audit.create_query_entry(
                &client_ip,
                None,
                query_type,
                query,
                elapsed * 1000.0,
                false,
                Some(err_msg.clone()),
            );
            state.audit.log(audit_entry);
            // Sanitize error message for client: remove file paths and internal details
            let safe_msg = sanitize_error(&err_msg);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                PrettyJson(ApiResponse::<Value>::error(safe_msg), false),
            )
                .into_response();
        }
    };

    let elapsed = start.elapsed().as_secs_f64();
    state.metrics.record_query(query_type, elapsed, true);

    // Audit log �?successful query
    let audit_entry = state.audit.create_query_entry(
        &client_ip,
        None,
        query_type,
        query,
        elapsed * 1000.0,
        true,
        None,
    );
    state.audit.log(audit_entry);

    // Slow query logging
    if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
        state.metrics.slow_queries_total.inc();
        let truncated = truncate_utf8(query, 200);
        tracing::warn!(
            target: "slow_query",
            query_type = query_type,
            elapsed_ms = elapsed * 1000.0,
            query = truncated,
            "slow query detected"
        );
    }

    let elapsed_ms = elapsed * 1000.0;

    let t_serialize_start = std::time::Instant::now();
    match result {
        onto_query::QueryResult::Success(msg) => {
            let t_serialize = t_serialize_start.elapsed().as_secs_f64() * 1000.0;
            if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
                tracing::info!(
                    target: "query_timing",
                    parse_ms = t_parse,
                    exec_ms = t_exec,
                    serialize_ms = t_serialize,
                    total_ms = elapsed_ms,
                    rows = 0,
                    "query timing breakdown"
                );
            }
            let response = ApiResponse::success(json!({ "message": msg }), elapsed_ms);
            (StatusCode::OK, PrettyJson(response, req.pretty)).into_response()
        }
        onto_query::QueryResult::Rows(rows) => {
            let row_count = rows.len();
            let t_serialize = t_serialize_start.elapsed().as_secs_f64() * 1000.0;
            if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
                tracing::info!(
                    target: "query_timing",
                    parse_ms = t_parse,
                    exec_ms = t_exec,
                    serialize_ms = t_serialize,
                    total_ms = elapsed_ms,
                    rows = row_count,
                    "query timing breakdown"
                );
            }
            // Stream rows directly into the response body — skips the
            // intermediate `json!(rows)` Value tree and the monolithic
            // `to_string` allocation that dominate serialize_ms on large sets.
            // pretty=true falls back to PrettyJson (streaming emits compact JSON).
            if req.pretty {
                let response = ApiResponse::success(json!(rows), elapsed_ms);
                (StatusCode::OK, PrettyJson(response, true)).into_response()
            } else {
                (StatusCode::OK, StreamedRows { rows, elapsed_ms }).into_response()
            }
        }
    }
}

/// POST /sparql - Execute a SPARQL query.
///
/// Accepts a SPARQL query and translates it to SQL for execution.
/// Returns results in W3C SPARQL Results JSON Format.
async fn sparql_query(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<SparqlRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    // Parse SPARQL query
    let mut parser = onto_query::SparqlParser::new();
    let sparql_query = match parser.parse(&req.query) {
        Ok(q) => q,
        Err(e) => {
            state.metrics.record_parse_error();
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "SPARQL parse error: {}",
                    e
                ))),
            );
        }
    };

    // Translate to SQL
    let sql = match parser.translate_to_sql(&sparql_query) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            );
        }
    };

    // Execute as SQL
    let ast = match QueryParser::parse(&sql) {
        Ok(ast) => ast,
        Err(e) => {
            state.metrics.record_parse_error();
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Generated SQL parse error: {}",
                    e
                ))),
            );
        }
    };

    let result = {
        let executor = state.executor.clone();
        let ast_for_exec = ast.clone();
        let actor = actor.clone();
        let is_read = onto_query::QueryExecutor::is_read_only_query(&ast);
        tokio::task::spawn_blocking(move || {
            if is_read {
                executor.execute_read_as(&ast_for_exec, &actor)
            } else {
                executor.execute_as(&ast_for_exec, &actor)
            }
        })
        .await
        .unwrap_or_else(|e| {
            Err(onto_core::CoreError::Custom(format!(
                "query task join: {e}"
            )))
        })
    };
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            let elapsed = start.elapsed().as_secs_f64();
            state.metrics.record_query("SPARQL", elapsed, false);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            );
        }
    };

    let elapsed = start.elapsed().as_secs_f64();
    state.metrics.record_query("SPARQL", elapsed, true);

    if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
        state.metrics.slow_queries_total.inc();
        let truncated = truncate_utf8(&req.query, 200);
        tracing::warn!(
            target: "slow_query",
            query_type = "SPARQL",
            elapsed_ms = elapsed * 1000.0,
            query = truncated,
            "slow SPARQL query detected"
        );
    }

    let elapsed_ms = elapsed * 1000.0;

    let data = match result {
        onto_query::QueryResult::Rows(rows) => {
            // Format as SPARQL JSON results
            let sparql_result = onto_query::sparql::format_sparql_json(&sparql_query, &rows);
            json!(sparql_result)
        }
        onto_query::QueryResult::Success(msg) => {
            json!({ "head": { "vars": [] }, "results": { "bindings": [] }, "message": msg })
        }
    };

    (StatusCode::OK, Json(ApiResponse::success(data, elapsed_ms)))
}

/// POST /api/vector/search - Perform vector similarity search.
///
/// Request body:
/// ```json
/// {
///     "class": "Product",
///     "column": "embedding",
///     "query_vector": [0.1, 0.2, 0.3],
///     "top_k": 10,
///     "filter": "price > 100"
/// }
/// ```
async fn vector_search(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<VectorSearchRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    // Validate identifiers to prevent injection
    if let Err(e) = validate_identifier(&req.class) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid class name: {}",
                e
            ))),
        );
    }
    if let Err(e) = validate_identifier(&req.column) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid column name: {}",
                e
            ))),
        );
    }
    if req.query_vector.len() > 4096 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "query_vector too large (max 4096 dimensions)".to_string(),
            )),
        );
    }

    // Build VECTOR SEARCH query
    let filter_clause = if let Some(f) = &req.filter {
        if let Err(e) = validate_filter(f) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid filter: {}",
                    e
                ))),
            );
        }
        format!(" WHERE {}", f)
    } else {
        String::new()
    };

    let vector_str = req
        .query_vector
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    let top_k = req.top_k.min(10000);
    let query = format!(
        "VECTOR SEARCH ON {} ({}) QUERY [{}] TOP {}{}",
        req.class, req.column, vector_str, top_k, filter_clause
    );

    let ast = match QueryParser::parse(&query) {
        Ok(ast) => ast,
        Err(e) => {
            state.metrics.record_parse_error();
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!("Parse error: {}", e))),
            );
        }
    };

    let result = {
        let executor = state.executor.clone();
        let ast_for_exec = ast.clone();
        let actor = actor.clone();
        let is_read = onto_query::QueryExecutor::is_read_only_query(&ast);
        tokio::task::spawn_blocking(move || {
            if is_read {
                executor.execute_read_as(&ast_for_exec, &actor)
            } else {
                executor.execute_as(&ast_for_exec, &actor)
            }
        })
        .await
        .unwrap_or_else(|e| {
            Err(onto_core::CoreError::Custom(format!(
                "query task join: {e}"
            )))
        })
    };
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            let elapsed = start.elapsed().as_secs_f64();
            state.metrics.record_query("VECTOR_SEARCH", elapsed, false);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            );
        }
    };

    let elapsed = start.elapsed().as_secs_f64();
    state.metrics.vector_search_latency.observe(elapsed);
    state.metrics.record_query("VECTOR_SEARCH", elapsed, true);

    if elapsed >= SLOW_QUERY_THRESHOLD_SECS {
        state.metrics.slow_queries_total.inc();
        tracing::warn!(
            target: "slow_query",
            query_type = "VECTOR_SEARCH",
            elapsed_ms = elapsed * 1000.0,
            class = req.class,
            top_k = req.top_k,
            "slow vector search detected"
        );
    }

    let elapsed_ms = elapsed * 1000.0;

    match result {
        onto_query::QueryResult::Rows(rows) => {
            state.metrics.vector_search_results.add(rows.len() as u64);
            (
                StatusCode::OK,
                Json(ApiResponse::success(json!(rows), elapsed_ms)),
            )
        }
        onto_query::QueryResult::Success(msg) => (
            StatusCode::OK,
            Json(ApiResponse::success(json!({ "message": msg }), elapsed_ms)),
        ),
    }
}

/// POST /api/batch - Execute multiple queries in a single request.
///
/// Request body:
/// ```json
/// {
///     "queries": [
///         "INSERT INTO Product (name, price) VALUES ('iPhone', 999)",
///         "INSERT INTO Product (name, price) VALUES ('iPad', 799)",
///         "SELECT * FROM Product"
///     ],
///     "fail_fast": false,
///     "pretty": false
/// }
/// ```
#[cfg_attr(not(feature = "enterprise"), allow(dead_code))]
async fn batch_query(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<BatchRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    if req.queries.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "queries array is empty".to_string(),
            )),
        );
    }

    if req.queries.len() > 1000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "batch size exceeds maximum of 1000".to_string(),
            )),
        );
    }

    let mut results: Vec<BatchResult> = Vec::with_capacity(req.queries.len());
    let mut has_error = false;

    for (i, query) in req.queries.iter().enumerate() {
        let query_start = std::time::Instant::now();
        let trimmed = query.trim_end_matches(';').trim();

        if trimmed.is_empty() {
            results.push(BatchResult {
                index: i,
                query: query.clone(),
                success: true,
                data: None,
                error: None,
                elapsed_ms: 0.0,
            });
            continue;
        }

        // Parse and execute
        let result = match onto_query::QueryParser::parse(trimmed) {
            Ok(ast) => state.executor.execute_as(&ast, &actor),
            Err(e) => Err(e),
        };

        let elapsed_ms = query_start.elapsed().as_secs_f64() * 1000.0;

        match result {
            Ok(query_result) => {
                let data = match query_result {
                    onto_query::QueryResult::Rows(rows) => Some(json!(rows)),
                    onto_query::QueryResult::Success(msg) => Some(json!({ "message": msg })),
                };
                results.push(BatchResult {
                    index: i,
                    query: query.clone(),
                    success: true,
                    data,
                    error: None,
                    elapsed_ms,
                });
            }
            Err(e) => {
                has_error = true;
                results.push(BatchResult {
                    index: i,
                    query: query.clone(),
                    success: false,
                    data: None,
                    error: Some(sanitize_error(&e.to_string())),
                    elapsed_ms,
                });

                if req.fail_fast {
                    // Fill remaining queries as skipped
                    for j in (i + 1)..req.queries.len() {
                        results.push(BatchResult {
                            index: j,
                            query: req.queries[j].clone(),
                            success: false,
                            data: None,
                            error: Some("skipped due to fail_fast".to_string()),
                            elapsed_ms: 0.0,
                        });
                    }
                    break;
                }
            }
        }
    }

    let total_elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let success_count = results.iter().filter(|r| r.success).count();
    let error_count = results.iter().filter(|r| !r.success).count();

    let status_code = if has_error && req.fail_fast {
        StatusCode::MULTI_STATUS
    } else if has_error {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::OK
    };

    let response = json!({
        "results": results,
        "summary": {
            "total": req.queries.len(),
            "succeeded": success_count,
            "failed": error_count,
            "elapsed_ms": total_elapsed
        }
    });

    (
        status_code,
        Json(ApiResponse::success(response, total_elapsed)),
    )
}

/// POST /api/hybrid/query - Execute a hybrid SQL + vector search query.
///
/// This endpoint combines SQL filtering with vector similarity ranking.
/// First executes the SQL filter, then applies vector search on the results.
///
/// Request body:
/// ```json
/// {
///     "sql_filter": "SELECT * FROM Product WHERE price > 100",
///     "vector_column": "embedding",
///     "query_vector": [0.1, 0.2, 0.3],
///     "top_k": 10,
///     "class": "Product"
/// }
/// ```
async fn hybrid_query(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<HybridQueryRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    // Validate identifiers to prevent injection
    if let Err(e) = validate_identifier(&req.vector_column) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid vector_column: {}",
                e
            ))),
        );
    }
    if let Some(ref c) = req.class {
        if let Err(e) = validate_identifier(c) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid class name: {}",
                    e
                ))),
            );
        }
    }

    // Step 1: Execute the SQL filter query
    let sql_query = req.sql_filter.trim_end_matches(';').trim();
    let sql_ast = match QueryParser::parse(sql_query) {
        Ok(ast) => ast,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "SQL parse error: {}",
                    e
                ))),
            );
        }
    };

    let sql_result = if onto_query::QueryExecutor::is_read_only_query(&sql_ast) {
        state.executor.execute_read_as(&sql_ast, &actor)
    } else {
        state.executor.execute_as(&sql_ast, &actor)
    };
    let sql_result = match sql_result {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            );
        }
    };

    // Extract class name from SQL or use provided class
    let class = req.class.unwrap_or_else(|| {
        // Try to extract from SELECT ... FROM <class>
        if let onto_query::QueryResult::Rows(_) = &sql_result {
            // Class extraction is best-effort; user should provide it
            "unknown".to_string()
        } else {
            "unknown".to_string()
        }
    });

    // Validate vector dimensions (DoS protection)
    if req.query_vector.len() > 4096 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "query_vector too large (max 4096 dimensions)".to_string(),
            )),
        );
    }

    // Step 2: Build vector search with filter from SQL results
    let top_k = req.top_k.min(10000);
    let vector_str = req
        .query_vector
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ");

    // For hybrid query, we combine the SQL filter with vector search
    // The SQL filter is applied as a WHERE clause in the vector search
    let filter_clause = match &sql_ast {
        QueryAst::Select {
            filter: Some(_), ..
        } => {
            // Extract the WHERE clause using case-insensitive char-aware search
            let sql_upper: String = sql_query.chars().flat_map(|c| c.to_uppercase()).collect();
            if let Some(byte_pos) = sql_upper.find(" WHERE ") {
                // Count chars up to byte_pos to get a safe char boundary in the original
                let char_count = sql_upper[..byte_pos].chars().count();
                let after_where: String = sql_query.chars().skip(char_count + 7).collect();
                let extracted = after_where.trim();
                if let Err(e) = validate_filter(extracted) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(ApiResponse::<Value>::error(format!(
                            "Invalid filter in SQL: {}",
                            e
                        ))),
                    );
                }
                format!(" WHERE {}", extracted)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    };

    let vector_query = format!(
        "VECTOR SEARCH ON {} ({}) QUERY [{}] TOP {}{}",
        class, req.vector_column, vector_str, top_k, filter_clause
    );

    let vector_ast = match QueryParser::parse(&vector_query) {
        Ok(ast) => ast,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Vector search parse error: {}",
                    e
                ))),
            );
        }
    };

    let vector_result = if onto_query::QueryExecutor::is_read_only_query(&vector_ast) {
        state.executor.execute_read_as(&vector_ast, &actor)
    } else {
        state.executor.execute_as(&vector_ast, &actor)
    };
    let vector_result = match vector_result {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            );
        }
    };

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match vector_result {
        onto_query::QueryResult::Rows(rows) => (
            StatusCode::OK,
            Json(ApiResponse::success(json!(rows), elapsed)),
        ),
        onto_query::QueryResult::Success(msg) => (
            StatusCode::OK,
            Json(ApiResponse::success(json!({ "message": msg }), elapsed)),
        ),
    }
}

/// GET /api/schema - Get database schema information.
async fn get_schema(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    match state.executor.schema_info() {
        Ok(schema) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            Json(ApiResponse::success(schema, elapsed))
        }
        Err(e) => Json(ApiResponse::error(format!(
            "schema introspection failed: {}",
            e
        ))),
    }
}

// ── Transaction API ──────────────────────────────────────────

/// POST /api/transaction/begin - Begin a new transaction.
///
/// Returns a transaction ID that can be used with execute/commit/rollback.
///
/// Request body (optional):
/// ```json
/// { "isolation": "snapshot" }
/// ```
async fn transaction_begin(
    State(state): State<AppState>,
    Json(_req): Json<TransactionBeginRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let txn_id = state.executor.engine().begin_txn();
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "txn_id": txn_id,
                "message": "Transaction started"
            }),
            elapsed_ms,
        )),
    )
}

/// POST /api/transaction/execute - Execute a query within a transaction.
///
/// Request body:
/// ```json
/// {
///     "txn_id": 12345,
///     "query": "INSERT INTO Product (name, price) VALUES ('iPhone', 999)"
/// }
/// ```
async fn transaction_execute(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<TransactionExecuteRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    let query = req.query.trim_end_matches(';').trim();
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error("query is empty".to_string())),
        );
    }

    // Parse the query
    let ast = match QueryParser::parse(query) {
        Ok(ast) => ast,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!("Parse error: {}", e))),
            );
        }
    };

    // Check if it's a write query (only write queries can run in transactions)
    if QueryExecutor::is_read_only_query(&ast) {
        // Read queries don't need transaction context, execute normally
        let result = state.executor.execute_read_as(&ast, &actor);
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        return match result {
            Ok(r) => {
                let data = match r {
                    onto_query::QueryResult::Rows(rows) => json!(rows),
                    onto_query::QueryResult::Success(msg) => json!({ "message": msg }),
                };
                (StatusCode::OK, Json(ApiResponse::success(data, elapsed_ms)))
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
            ),
        };
    }

    // Write query — execute within transaction
    let result = match state.executor.prepare_as(&ast, &actor) {
        Ok(prepared) => state.executor.execute_in_transaction(req.txn_id, &prepared),
        Err(e) => Err(e),
    };
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    match result {
        Ok(r) => {
            let data = match r {
                onto_query::QueryResult::Rows(rows) => json!(rows),
                onto_query::QueryResult::Success(msg) => json!({ "message": msg }),
            };
            (StatusCode::OK, Json(ApiResponse::success(data, elapsed_ms)))
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
        ),
    }
}

/// POST /api/transaction/commit - Commit a transaction.
///
/// Request body:
/// ```json
/// { "txn_id": 12345 }
/// ```
async fn transaction_commit(
    State(state): State<AppState>,
    Json(req): Json<TransactionActionRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    match state.executor.engine().commit_txn(req.txn_id) {
        Ok(()) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "txn_id": req.txn_id,
                        "message": "Transaction committed"
                    }),
                    elapsed_ms,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
        ),
    }
}

/// POST /api/transaction/rollback - Rollback (abort) a transaction.
///
/// Request body:
/// ```json
/// { "txn_id": 12345 }
/// ```
async fn transaction_rollback(
    State(state): State<AppState>,
    Json(req): Json<TransactionActionRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    match state.executor.engine().abort_txn(req.txn_id) {
        Ok(()) => {
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "txn_id": req.txn_id,
                        "message": "Transaction rolled back"
                    }),
                    elapsed_ms,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
        ),
    }
}

// ── Cursor API ──────────────────────────────────────────────

/// POST /api/cursor - Execute a query with cursor-based pagination.
///
/// Returns a cursor that can be used to fetch subsequent pages.
///
/// Request body:
/// ```json
/// {
///     "query": "SELECT * FROM Product",
///     "page_size": 50,
///     "cursor": null
/// }
/// ```
async fn cursor_query(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<CursorRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    let query = req.query.trim_end_matches(';').trim();
    if query.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error("query is empty".to_string())),
        );
    }

    let page_size = req.page_size.clamp(1, 10000);

    // Parse cursor to get offset (with signature verification)
    let offset: usize = match &req.cursor {
        Some(c) => match verify_cursor(c) {
            Some(n) => n,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::<Value>::error(
                        "invalid or tampered cursor".to_string(),
                    )),
                );
            }
        },
        None => 0,
    };

    // Build paginated query: add LIMIT and OFFSET
    let paginated_query = if query.to_uppercase().contains("LIMIT") {
        // Query already has LIMIT, don't modify
        query.to_string()
    } else {
        format!("{} LIMIT {} OFFSET {}", query, page_size + 1, offset)
        // Fetch one extra row to determine if there are more pages
    };

    // Parse and execute
    let ast = match QueryParser::parse(&paginated_query) {
        Ok(ast) => ast,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!("Parse error: {}", e))),
            );
        }
    };

    let result = if QueryExecutor::is_read_only_query(&ast) {
        state.executor.execute_read_as(&ast, &actor)
    } else {
        state.executor.execute_as(&ast, &actor)
    };

    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    match result {
        Ok(r) => {
            match r {
                onto_query::QueryResult::Rows(mut rows) => {
                    let has_more = rows.len() > page_size;
                    if has_more {
                        rows.truncate(page_size); // Remove the extra row
                    }

                    let next_cursor = if has_more {
                        Some(sign_cursor(offset + page_size))
                    } else {
                        None
                    };

                    // Convert Map<String, Value> rows to Value rows
                    let value_rows: Vec<Value> =
                        rows.into_iter().map(serde_json::Value::Object).collect();

                    let response = CursorResponse {
                        rows: value_rows,
                        total: -1, // Unknown without counting all rows
                        next_cursor,
                        has_more,
                        page: offset / page_size,
                        page_size,
                    };

                    (
                        StatusCode::OK,
                        Json(ApiResponse::success(json!(response), elapsed_ms)),
                    )
                }
                onto_query::QueryResult::Success(msg) => (
                    StatusCode::OK,
                    Json(ApiResponse::success(json!({ "message": msg }), elapsed_ms)),
                ),
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
        ),
    }
}

// ── Export / Import API ──────────────────────────────────────

/// POST /api/export - Export data as JSON Lines.
///
/// Request body:
/// ```json
/// {
///     "class": "Product",
///     "format": "jsonl"
/// }
/// ```
async fn export_data(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<ExportRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    let query = match &req.class {
        Some(class) => {
            // Validate class identifier to prevent SQL injection
            if let Err(e) = validate_identifier(class) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::<Value>::error(format!(
                        "Invalid class name: {}",
                        e
                    ))),
                );
            }
            format!("SELECT * FROM {}", class)
        }
        None => {
            // Export all classes - get class list first
            let schema = match state.executor.schema_info() {
                Ok(s) => s,
                Err(e) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(ApiResponse::<Value>::error(format!(
                            "Failed to get schema: {}",
                            e
                        ))),
                    );
                }
            };

            // For now, return schema info as the export doesn't support multi-class in one call
            let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
            return (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Use class parameter to export specific class",
                        "schema": schema
                    }),
                    elapsed_ms,
                )),
            );
        }
    };

    let ast = match QueryParser::parse(&query) {
        Ok(ast) => ast,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!("Parse error: {}", e))),
            );
        }
    };

    let result = state.executor.execute_read_as(&ast, &actor);
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    match result {
        Ok(r) => {
            match r {
                onto_query::QueryResult::Rows(rows) => {
                    let count = rows.len();

                    match req.format.as_str() {
                        "csv" => {
                            // CSV format
                            let mut csv_rows = Vec::new();
                            if !rows.is_empty() {
                                // Header
                                let headers: Vec<String> = rows[0].keys().cloned().collect();
                                csv_rows.push(headers.join(","));

                                // Data rows
                                for row in &rows {
                                    let values: Vec<String> = row
                                        .values()
                                        .map(|v| {
                                            let s = v.to_string();
                                            if s.contains(',') || s.contains('"') {
                                                format!("\"{}\"", s.replace('"', "\"\""))
                                            } else {
                                                s
                                            }
                                        })
                                        .collect();
                                    csv_rows.push(values.join(","));
                                }
                            }

                            (
                                StatusCode::OK,
                                Json(ApiResponse::success(
                                    json!({
                                        "format": "csv",
                                        "count": count,
                                        "data": csv_rows.join("\n")
                                    }),
                                    elapsed_ms,
                                )),
                            )
                        }
                        _ => {
                            // JSONL format (default)
                            (
                                StatusCode::OK,
                                Json(ApiResponse::success(
                                    json!({
                                        "format": "jsonl",
                                        "count": count,
                                        "class": req.class,
                                        "rows": rows
                                    }),
                                    elapsed_ms,
                                )),
                            )
                        }
                    }
                }
                onto_query::QueryResult::Success(msg) => (
                    StatusCode::OK,
                    Json(ApiResponse::success(json!({ "message": msg }), elapsed_ms)),
                ),
            }
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(sanitize_error(&e.to_string()))),
        ),
    }
}

/// POST /api/import - Import data from JSON array.
///
/// Request body:
/// ```json
/// {
///     "class": "Product",
///     "rows": [
///         {"name": "iPhone", "price": 999},
///         {"name": "iPad", "price": 799}
///     ],
///     "skip_errors": false
/// }
/// ```
async fn import_data(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<ImportRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    // Validate class identifier to prevent SQL injection
    if let Err(e) = validate_identifier(&req.class) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid class name: {}",
                e
            ))),
        );
    }

    if req.rows.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "rows array is empty".to_string(),
            )),
        );
    }

    if req.rows.len() > 10000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(
                "import batch size exceeds maximum of 10000".to_string(),
            )),
        );
    }

    let mut imported = 0usize;
    let mut errors = Vec::new();

    for (i, row) in req.rows.iter().enumerate() {
        // Build INSERT statement
        let columns: Vec<String> = row.keys().cloned().collect();

        // Validate column names to prevent SQL injection
        let invalid_col = columns.iter().find(|c| validate_identifier(c).is_err());
        if let Some(col) = invalid_col {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid column name '{}' in row {}",
                    col, i
                ))),
            );
        }

        let values: Vec<String> = row
            .values()
            .map(|v| match v {
                Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                Value::Null => "NULL".to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                _ => format!("'{}'", v.to_string().replace('\'', "''")),
            })
            .collect();

        let insert = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            req.class,
            columns.join(", "),
            values.join(", ")
        );

        match QueryParser::parse(&insert) {
            Ok(ast) => match state.executor.execute_as(&ast, &actor) {
                Ok(_) => imported += 1,
                Err(e) => {
                    if req.skip_errors {
                        errors.push(format!("Row {}: {}", i, e));
                    } else {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(ApiResponse::<Value>::error(format!("Row {}: {}", i, e))),
                        );
                    }
                }
            },
            Err(e) => {
                if req.skip_errors {
                    errors.push(format!("Row {}: parse error: {}", i, e));
                } else {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(ApiResponse::<Value>::error(format!(
                            "Row {}: parse error: {}",
                            i, e
                        ))),
                    );
                }
            }
        }
    }

    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "class": req.class,
                "imported": imported,
                "total": req.rows.len(),
                "errors": errors
            }),
            elapsed_ms,
        )),
    )
}

// ── API Documentation ────────────────────────────────────────────

/// GET /api/docs - Swagger UI for API documentation.
async fn swagger_ui() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("swagger_ui.html"))
}

/// GET /api/openapi.json - OpenAPI 3.0 specification.
async fn openapi_spec() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("Content-Type", "application/json")],
        include_str!("static/openapi.json"),
    )
}

/// GET /console - Web management console.
async fn web_console() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("static/console.html"))
}

/// GET /digital-twin - Enterprise digital twin monitoring dashboard.
/// Reads from disk at runtime so changes take effect without recompilation.
async fn digital_twin() -> axum::response::Html<String> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/static/digital_twin.html");
    match std::fs::read_to_string(&path) {
        Ok(content) => axum::response::Html(content),
        Err(_) => axum::response::Html(
            "<h1>Digital Twin dashboard unavailable</h1><p>Please check server configuration.</p>"
                .to_string(),
        ),
    }
}

// ── Cluster API ──────────────────────────────────────────────────

/// GET /api/cluster - Get cluster information.
async fn cluster_info(State(state): State<AppState>) -> impl IntoResponse {
    let uptime = state.metrics.started_at.elapsed().as_secs();

    Json(json!({
        "node_id": state.raft_node_id,
        "mode": if state.raft_node_id.is_some() { "cluster" } else { "standalone" },
        "uptime_seconds": uptime,
        "version": env!("CARGO_PKG_VERSION"),
        "metrics": {
            "connections": {
                "http_active": state.metrics.http_connections_active.get(),
                "tcp_active": state.metrics.tcp_connections_active.get(),
            },
            "queries_total": state.metrics.queries_total.get(),
        }
    }))
}

// ── Graph API Handlers ───────────────────────────────────────────

/// POST /api/graph/vertex - Add a vertex to the graph.
async fn add_vertex(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let id = req
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let labels: Vec<String> = req
        .get("labels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error("missing vertex id")),
        );
    }

    let mut vertex = onto_graph::Vertex::new(&id, labels.clone());

    // Parse properties from request
    if let Some(props) = req.get("properties").and_then(|v| v.as_object()) {
        for (key, val) in props {
            let pv = match val {
                serde_json::Value::String(s) => onto_graph::PropValue::String(s.clone()),
                serde_json::Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        onto_graph::PropValue::Int(i)
                    } else if let Some(f) = n.as_f64() {
                        onto_graph::PropValue::Float(f)
                    } else {
                        continue;
                    }
                }
                serde_json::Value::Bool(b) => onto_graph::PropValue::Bool(*b),
                _ => onto_graph::PropValue::String(val.to_string()),
            };
            vertex.properties.insert(key.clone(), pv);
        }
    }

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match state.graph.add_vertex(vertex) {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "message": format!("vertex '{}' added", id),
                    "id": id,
                    "labels": labels,
                }),
                elapsed,
            )),
        ),
        Err(e) => (
            StatusCode::CONFLICT,
            Json(ApiResponse::<serde_json::Value>::error(format!(
                "failed to add vertex: {}",
                e
            ))),
        ),
    }
}

/// POST /api/graph/edge - Add an edge to the graph.
async fn add_edge(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let id = req
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let from = req
        .get("from")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let to = req
        .get("to")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let label = req
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if id.is_empty() || from.is_empty() || to.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "missing required fields: id, from, to",
            )),
        );
    }

    let mut edge = onto_graph::Edge::new(&id, &from, &to, &label);

    // Parse properties
    if let Some(props) = req.get("properties").and_then(|v| v.as_object()) {
        for (key, val) in props {
            let pv = match val {
                serde_json::Value::String(s) => onto_graph::PropValue::String(s.clone()),
                serde_json::Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        onto_graph::PropValue::Int(i)
                    } else if let Some(f) = n.as_f64() {
                        onto_graph::PropValue::Float(f)
                    } else {
                        continue;
                    }
                }
                serde_json::Value::Bool(b) => onto_graph::PropValue::Bool(*b),
                _ => onto_graph::PropValue::String(val.to_string()),
            };
            edge.properties.insert(key.clone(), pv);
        }
    }

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match state.graph.add_edge(edge) {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "message": format!("edge '{}' added", id),
                    "id": id,
                    "from": from,
                    "to": to,
                    "label": label,
                }),
                elapsed,
            )),
        ),
        Err(e) => {
            let code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::CONFLICT
            };
            (
                code,
                Json(ApiResponse::<serde_json::Value>::error(format!(
                    "failed to add edge: {}",
                    e
                ))),
            )
        }
    }
}

/// POST /api/graph/traverse - Traverse the graph using BFS/DFS.
async fn graph_traverse(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let start_id = req
        .get("start")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let direction_str = req
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("out");
    let max_depth = req
        .get("max_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(3)
        .min(100) as usize;
    let edge_label = req.get("edge_label").and_then(|v| v.as_str());
    let algo = req
        .get("algorithm")
        .and_then(|v| v.as_str())
        .unwrap_or("bfs");

    if start_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "missing start vertex id",
            )),
        );
    }

    let direction = match direction_str {
        "in" => onto_graph::Direction::In,
        "both" => onto_graph::Direction::Both,
        _ => onto_graph::Direction::Out,
    };

    let engine = onto_graph::TraversalEngine::new(&state.graph);

    let result = if algo == "dfs" {
        engine.traverse_dfs(&start_id, max_depth, direction, edge_label, None)
    } else {
        engine.traverse_bfs(&start_id, max_depth, direction, edge_label, None)
    };

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match result {
        Ok(traversal) => {
            let vertices: Vec<serde_json::Value> = traversal
                .vertices
                .iter()
                .map(|v| {
                    json!({
                        "id": v.id,
                        "labels": v.labels,
                        "properties": v.properties,
                    })
                })
                .collect();

            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "start": start_id,
                        "direction": direction_str,
                        "max_depth": max_depth,
                        "algorithm": algo,
                        "visited_count": traversal.visited_count,
                        "vertices": vertices,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => {
            let code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                code,
                Json(ApiResponse::<serde_json::Value>::error(format!(
                    "traversal failed: {}",
                    e
                ))),
            )
        }
    }
}

/// POST /api/graph/shortest-path - Find shortest path between two vertices.
async fn graph_shortest_path(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let from_id = req
        .get("from")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let to_id = req
        .get("to")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let max_depth = req
        .get("max_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(10)
        .min(100) as usize;

    if from_id.is_empty() || to_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "missing from/to vertex ids",
            )),
        );
    }

    let engine = onto_graph::TraversalEngine::new(&state.graph);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match engine.shortest_path(&from_id, &to_id, max_depth) {
        Ok(Some(path)) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "from": from_id,
                    "to": to_id,
                    "found": true,
                    "length": path.length,
                    "path": {
                        "vertex_ids": path.vertex_ids,
                        "edge_ids": path.edge_ids,
                    },
                }),
                elapsed,
            )),
        ),
        Ok(None) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "from": from_id,
                    "to": to_id,
                    "found": false,
                    "message": "no path exists between the two vertices",
                }),
                elapsed,
            )),
        ),
        Err(e) => {
            let code = if e.to_string().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                code,
                Json(ApiResponse::<serde_json::Value>::error(format!(
                    "shortest path search failed: {}",
                    e
                ))),
            )
        }
    }
}

/// GET /api/graph/vertex/:id - Get a vertex by ID.
async fn get_vertex(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match state.graph.get_vertex(&id) {
        Some(vertex) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "id": vertex.id,
                    "labels": vertex.labels,
                    "properties": vertex.properties,
                }),
                elapsed,
            )),
        ),
        None => (
            StatusCode::NOT_FOUND,
            Json(ApiResponse::<serde_json::Value>::error(format!(
                "vertex '{}' not found",
                id
            ))),
        ),
    }
}

/// DELETE /api/graph/vertex/:id - Delete a vertex.
async fn delete_vertex(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match state.graph.delete_vertex(&id) {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "message": format!("vertex '{}' deleted", id)
                }),
                elapsed,
            )),
        ),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(ApiResponse::<serde_json::Value>::error(format!(
                "failed to delete vertex: {}",
                e
            ))),
        ),
    }
}

/// GET /api/graph/neighbors/:id - Get neighbors of a vertex.
async fn get_neighbors(
    State(state): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let neighbors = state.graph.get_neighbors(&id);
    let neighbor_data: Vec<serde_json::Value> = neighbors
        .iter()
        .map(|v| {
            json!({
                "id": v.id,
                "labels": v.labels,
                "properties": v.properties,
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "vertex_id": id,
                "count": neighbor_data.len(),
                "neighbors": neighbor_data,
            }),
            elapsed,
        )),
    )
}

/// GET /api/graph/cache/status - Get cache status for all relation types.
async fn graph_cache_status(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let summary = state.graph.cache_summary();

    (StatusCode::OK, Json(ApiResponse::success(summary, elapsed)))
}

/// GET /api/graph/cache/stats - Get cache statistics.
async fn graph_cache_stats(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let stats = state.graph.cache_stats();

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "hits": stats.hits,
                "misses": stats.misses,
                "invalidations": stats.invalidations,
                "loads": stats.loads,
                "load_failures": stats.load_failures,
                "load_time_us": stats.load_time_us,
                "degraded_queries": stats.degraded_queries,
                "hit_rate": if stats.hits + stats.misses > 0 {
                    stats.hits as f64 / (stats.hits + stats.misses) as f64
                } else {
                    0.0
                }
            }),
            elapsed,
        )),
    )
}

/// POST /api/graph/cache/preload - Preload specified relation types into cache.
async fn graph_cache_preload(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let relation_types: Vec<String> = req
        .get("relation_types")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if relation_types.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "missing relation_types",
            )),
        );
    }

    let mut results = Vec::new();
    for rel_type in &relation_types {
        match state.graph.load_relation_from_lsm(rel_type) {
            Ok(count) => {
                results.push(json!({
                    "relation": rel_type,
                    "status": "loaded",
                    "edges": count
                }));
            }
            Err(e) => {
                results.push(json!({
                    "relation": rel_type,
                    "status": "error",
                    "error": e.to_string()
                }));
            }
        }
    }

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "loaded": relation_types.len(),
                "results": results
            }),
            elapsed,
        )),
    )
}

/// GET /api/graph/visualize/dot - Export graph in DOT (Graphviz) format.
async fn graph_visualize_dot(State(state): State<AppState>) -> impl IntoResponse {
    let dot = onto_graph::visualization::to_dot(&state.graph, None);
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/vnd.graphviz")],
        dot,
    )
}

/// GET /api/graph/visualize/d3 - Export graph in D3.js JSON format.
async fn graph_visualize_d3(State(state): State<AppState>) -> impl IntoResponse {
    let d3 = onto_graph::visualization::to_d3_json(&state.graph, None);
    let elapsed = 0.0;
    (StatusCode::OK, Json(ApiResponse::success(d3, elapsed)))
}

/// GET /api/graph/visualize/cytoscape - Export graph in Cytoscape.js JSON format.
async fn graph_visualize_cytoscape(State(state): State<AppState>) -> impl IntoResponse {
    let cy = onto_graph::visualization::to_cytoscape_json(&state.graph, None);
    let elapsed = 0.0;
    (StatusCode::OK, Json(ApiResponse::success(cy, elapsed)))
}

/// GET /api/graph/visualize/mermaid - Export graph in Mermaid diagram format.
async fn graph_visualize_mermaid(State(state): State<AppState>) -> impl IntoResponse {
    let mermaid = onto_graph::visualization::to_mermaid(&state.graph, None);
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/plain")],
        mermaid,
    )
}

// ══════════════════════════════════════════════════════════════════════════════
// Enterprise Graph API Handlers
// ══════════════════════════════════════════════════════════════════════════════

/// Community edition stub for enterprise graph endpoints.
async fn graph_enterprise_stub() -> impl IntoResponse {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "Enterprise Edition required",
            "message": "This feature requires OntoDB Enterprise. Contact 624831343@qq.com"
        })),
    )
}

/// T4.3d derived-read gate support for the graph-reasoning exits (design
/// §7.3/§10 — same treatment as the SQL INFER / semantic exits).
fn graph_triple(t: &onto_graph::reasoning::Triple) -> onto_ontology::Triple {
    onto_ontology::Triple {
        subject: t.subject.clone(),
        predicate: t.predicate.clone(),
        object: t.object.clone(),
    }
}

/// Grounds one triple pattern against a proof's bindings.
fn graph_ground(
    p: &onto_graph::reasoning::TriplePattern,
    b: &onto_graph::reasoning::Bindings,
) -> Option<onto_ontology::Triple> {
    use onto_graph::reasoning::PatternTerm;
    let resolve = |t: &PatternTerm| -> Option<String> {
        match t {
            PatternTerm::Constant(c) => Some(c.clone()),
            PatternTerm::Variable(v) => b.get(v).cloned(),
        }
    };
    Some(onto_ontology::Triple {
        subject: resolve(&p.subject)?,
        predicate: resolve(&p.predicate)?,
        object: resolve(&p.object)?,
    })
}

/// Premise triples behind one graph inference (rule conditions + bindings).
fn graph_rule_premises(
    rule: Option<&onto_graph::reasoning::Rule>,
    bindings: &onto_graph::reasoning::Bindings,
) -> Vec<onto_ontology::Triple> {
    rule.map(|r| {
        r.conditions
            .iter()
            .filter_map(|c| graph_ground(c, bindings))
            .collect()
    })
    .unwrap_or_default()
}

/// Entity rdf:type facts from graph vertex labels (M2 T4.3): the derived-read
/// gate maps premise entities to their typed classes — the SQL surface draws
/// these from the fact set, the graph surface from vertex labels.
fn graph_type_facts<'a>(
    store: &onto_graph::GraphStore,
    entities: impl IntoIterator<Item = &'a str>,
) -> Vec<onto_ontology::Triple> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in entities {
        if !seen.insert(id) {
            continue;
        }
        if let Some(v) = store.get_vertex(id) {
            for label in &v.labels {
                out.push(onto_ontology::Triple {
                    subject: id.to_string(),
                    predicate: "rdf:type".to_string(),
                    object: label.clone(),
                });
            }
        }
    }
    out
}

/// POST /api/graph/reasoning/infer - Run forward chain reasoning on the graph.
async fn graph_reasoning_infer(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    let rules_val = req
        .get("rules")
        .cloned()
        .unwrap_or(serde_json::Value::Array(vec![]));
    let mut reasoner = onto_graph::Reasoner::new();

    if let serde_json::Value::Array(rules) = rules_val {
        for rule_val in rules {
            if let Ok(rule) = serde_json::from_value::<onto_graph::reasoning::Rule>(rule_val) {
                reasoner.add_rule(rule);
            }
        }
    }

    let inferred = reasoner.forward_chain(&state.graph);

    // Per-fact derived-read gate (design §10 ①): denied facts are dropped
    // from this bulk exit and audited, like the SQL INFER outputs.
    let ontology = state
        .executor
        .get_merged_ontology(&state.executor.engine().default_engine());
    let mut prov: std::collections::HashMap<
        onto_graph::reasoning::Triple,
        (String, Vec<onto_ontology::Triple>),
    > = std::collections::HashMap::new();
    for h in reasoner.history() {
        let rule = reasoner
            .active_rules()
            .into_iter()
            .find(|r| r.name == h.rule_name);
        let premises = graph_rule_premises(rule, &h.bindings);
        prov.insert(h.triple.clone(), (h.rule_name.clone(), premises));
    }
    let gate = state.executor.derived_gate_from(
        Some(&actor),
        &graph_type_facts(
            &state.graph,
            inferred
                .iter()
                .flat_map(|t| [t.subject.as_str(), t.object.as_str()]),
        ),
        prov.iter()
            .map(|(t, (rule, premises))| (graph_triple(t), rule.clone(), premises.clone())),
        Some(ontology),
    );
    let kept: Vec<serde_json::Value> = inferred
        .iter()
        .filter_map(|t| {
            let (rule, premises) = prov.get(t)?;
            if !state
                .executor
                .gate_allows_parts(gate.as_ref(), &graph_triple(t), rule, premises)
            {
                return None;
            }
            Some(serde_json::json!({
                "subject": t.subject,
                "predicate": t.predicate,
                "object": t.object,
            }))
        })
        .collect();
    let count = kept.len();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "inferred_triples": kept,
                "count": count,
                "stats": {
                    "triples_inferred": reasoner.stats().triples_inferred,
                    "rules_applied": reasoner.stats().rules_applied,
                }
            }),
            elapsed,
        )),
    )
}

/// POST /api/graph/reasoning/explain - Backward chain reasoning to explain a goal.
async fn graph_reasoning_explain(
    State(state): State<AppState>,
    caller: Option<axum::Extension<crate::auth::KeyInfo>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let actor = actor_of(caller.map(|e| e.0), &addr.ip().to_string());

    let subject = req.get("subject").and_then(|v| v.as_str()).unwrap_or("");
    let predicate = req.get("predicate").and_then(|v| v.as_str()).unwrap_or("");
    let object = req.get("object").and_then(|v| v.as_str()).unwrap_or("");

    if subject.is_empty() || predicate.is_empty() || object.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "subject, predicate, and object are required",
            )),
        )
            .into_response();
    }

    let mut reasoner = onto_graph::Reasoner::new();
    let goal = onto_graph::reasoning::TriplePattern {
        subject: onto_graph::reasoning::PatternTerm::Constant(subject.to_string()),
        predicate: onto_graph::reasoning::PatternTerm::Constant(predicate.to_string()),
        object: onto_graph::reasoning::PatternTerm::Constant(object.to_string()),
    };

    let proofs = reasoner.backward_chain_provenanced(&state.graph, &goal);
    let goal_triple = onto_ontology::Triple {
        subject: subject.to_string(),
        predicate: predicate.to_string(),
        object: object.to_string(),
    };

    // T4.3d (design §10 ②③): a rule-proven goal is a derived fact. When no
    // proof clears the derived-read gate this is a hard 403 (zero leak);
    // otherwise binding values that name entities from unreadable premises
    // render `[redacted]`.
    let ontology = state
        .executor
        .get_merged_ontology(&state.executor.engine().default_engine());
    let gate = state.executor.derived_gate_from(
        Some(&actor),
        &graph_type_facts(
            &state.graph,
            proofs.iter().flat_map(|p| {
                p.premises
                    .iter()
                    .flat_map(|t| [t.subject.as_str(), t.object.as_str()])
                    .chain(p.bindings.values().map(|v| v.as_str()))
            }),
        ),
        proofs.iter().filter_map(|p| {
            Some((
                goal_triple.clone(),
                p.rule_name.clone()?,
                p.premises.iter().map(graph_triple).collect(),
            ))
        }),
        Some(ontology),
    );
    let rule_proofs: Vec<&onto_graph::reasoning::Proof> =
        proofs.iter().filter(|p| p.rule_name.is_some()).collect();
    if !rule_proofs.is_empty()
        && !rule_proofs.iter().any(|p| {
            let rule = p.rule_name.as_deref().unwrap_or_default();
            let prem: Vec<onto_ontology::Triple> = p.premises.iter().map(graph_triple).collect();
            match gate.as_ref() {
                Some(g) => g.allows_parts(&goal_triple, rule, &prem),
                None => true,
            }
        })
    {
        // Audit one denial and map it to 403 (message carries action+object).
        let p = &rule_proofs[0];
        let prem: Vec<onto_ontology::Triple> = p.premises.iter().map(graph_triple).collect();
        let msg = state
            .executor
            .deny_explain_target(
                gate.as_ref(),
                &goal_triple,
                p.rule_name.as_deref().unwrap_or_default(),
                &prem,
            )
            .err()
            .unwrap_or_else(|| "permission denied: INFER on derived fact".to_string());
        return (
            StatusCode::FORBIDDEN,
            Json(ApiResponse::<serde_json::Value>::error(msg)),
        )
            .into_response();
    }

    let rendered: Vec<serde_json::Map<String, serde_json::Value>> = proofs
        .iter()
        .map(|p| {
            let mut m = serde_json::Map::new();
            for (var, val) in &p.bindings {
                let dark = p.premises.iter().any(|pre| {
                    (pre.subject == *val || pre.object == *val)
                        && gate
                            .as_ref()
                            .is_some_and(|g| !g.fact_allows(&graph_triple(pre)))
                });
                m.insert(
                    var.clone(),
                    serde_json::Value::String(if dark {
                        "[redacted]".to_string()
                    } else {
                        val.clone()
                    }),
                );
            }
            m
        })
        .collect();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "goal": { "subject": subject, "predicate": predicate, "object": object },
                "bindings": rendered,
                "found": !rendered.is_empty(),
            }),
            elapsed,
        )),
    )
        .into_response()
}

/// POST /api/graph/pattern/match - Find subgraph pattern matches.
async fn graph_pattern_match(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let vertices_val = req
        .get("vertices")
        .cloned()
        .unwrap_or(serde_json::Value::Array(vec![]));
    let edges_val = req
        .get("edges")
        .cloned()
        .unwrap_or(serde_json::Value::Array(vec![]));

    let mut pattern = onto_graph::pattern::PatternGraph {
        vertices: Vec::new(),
        edges: Vec::new(),
    };

    if let serde_json::Value::Array(verts) = vertices_val {
        for (i, v) in verts.iter().enumerate() {
            pattern.vertices.push(onto_graph::pattern::PatternVertex {
                variable: v
                    .get("variable")
                    .and_then(|x| x.as_str())
                    .unwrap_or(&format!("v{}", i))
                    .to_string(),
                labels: v
                    .get("labels")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
                index: i,
            });
        }
    }

    if let serde_json::Value::Array(edgs) = edges_val {
        for e in edgs {
            pattern.edges.push(onto_graph::pattern::PatternEdge {
                source: e.get("source").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
                target: e.get("target").and_then(|x| x.as_u64()).unwrap_or(0) as usize,
                label: e
                    .get("label")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }

    let matches = onto_graph::pattern::find_pattern_matches(&state.graph, &pattern);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "matches": matches,
                "count": matches.len(),
            }),
            elapsed,
        )),
    )
}

/// POST /api/graph/gnn/embed - Generate node embeddings via GCN inference.
async fn graph_gnn_embed(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let dimension = req.get("dimension").and_then(|v| v.as_u64()).unwrap_or(64) as usize;
    let feature_key = req.get("feature_key").and_then(|v| v.as_str());

    if state.graph.vertex_count() == 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "Graph is empty, cannot generate embeddings",
            )),
        );
    }

    let model = onto_graph::GcnModel::new(&[dimension, dimension], 42);
    let embeddings = model.inference(&state.graph, feature_key);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    // Return top-5 most similar pairs as sample
    let vertex_ids: Vec<String> = (0..state.graph.vertex_count())
        .filter_map(|i| state.graph.get_id(i as u32))
        .take(10)
        .collect();

    let sample_embeddings: Vec<serde_json::Value> = vertex_ids
        .iter()
        .filter_map(|id| {
            embeddings.get(id).map(|emb| {
                serde_json::json!({
                    "vertex_id": id,
                    "dimension": emb.len(),
                    "sample": emb.iter().take(5).cloned().collect::<Vec<_>>(),
                })
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "dimension": dimension,
                "vertex_count": state.graph.vertex_count(),
                "embeddings_generated": sample_embeddings.len(),
                "samples": sample_embeddings,
            }),
            elapsed,
        )),
    )
}

/// GET /api/graph/distributed/status - Get distributed graph partition status.
async fn graph_distributed_status(State(state): State<AppState>) -> impl IntoResponse {
    let elapsed = 0.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "mode": "standalone",
                "vertex_count": state.graph.vertex_count(),
                "edge_count": state.graph.edge_count(),
                "message": "Distributed mode not configured. Use --distributed-partitions N to enable."
            }),
            elapsed,
        )),
    )
}

/// POST /api/graph/streaming/event - Push a streaming graph event.
async fn graph_streaming_event(
    State(_state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let event_type = req.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let event = match event_type {
        "vertex_added" => onto_graph::streaming::GraphEvent::VertexAdded {
            id: req.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            labels: req.get("labels").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default(),
            properties: Default::default(),
        },
        "vertex_removed" => onto_graph::streaming::GraphEvent::VertexRemoved {
            id: req.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        },
        "edge_added" => onto_graph::streaming::GraphEvent::EdgeAdded {
            id: req.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            source: req.get("source").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            target: req.get("target").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            label: req.get("label").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            properties: Default::default(),
        },
        "edge_removed" => onto_graph::streaming::GraphEvent::EdgeRemoved {
            id: req.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        },
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<serde_json::Value>::error("Unknown event type. Supported: vertex_added, vertex_removed, edge_added, edge_removed")),
            )
        }
    };

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "event_type": event_type,
                "accepted": true,
            }),
            elapsed,
        )),
    )
}

/// GET /api/graph/streaming/stats - Get streaming graph statistics.
async fn graph_streaming_stats(State(state): State<AppState>) -> impl IntoResponse {
    let elapsed = 0.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "vertex_count": state.graph.vertex_count(),
                "edge_count": state.graph.edge_count(),
                "streaming_enabled": true,
                "message": "Streaming compute engine initialized"
            }),
            elapsed,
        )),
    )
}

/// POST /api/graph/analyze/dijkstra - Run Dijkstra shortest path algorithm.
async fn graph_analyze_dijkstra(
    State(state): State<AppState>,
    Json(req): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let source = req.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let target = req.get("target").and_then(|v| v.as_str());
    let weight_key = req.get("weight_key").and_then(|v| v.as_str());

    if source.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<serde_json::Value>::error(
                "source vertex ID is required",
            )),
        );
    }

    let result = onto_graph::dijkstra(&state.graph, source, target, weight_key);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    if let Some(target_id) = target {
        let path = onto_graph::dijkstra_path(&result, source, target_id);
        (
            StatusCode::OK,
            Json(ApiResponse::success(
                serde_json::json!({
                    "source": source,
                    "target": target_id,
                    "distance": result.distances.get(target_id).copied(),
                    "path": path,
                    "vertices_reached": result.distances.len(),
                }),
                elapsed,
            )),
        )
    } else {
        let distances: serde_json::Map<String, serde_json::Value> = result
            .distances
            .iter()
            .filter(|(_, d)| d.is_finite())
            .map(|(k, v)| {
                (
                    k.clone(),
                    serde_json::Value::Number(
                        serde_json::Number::from_f64(*v).unwrap_or(serde_json::Number::from(0)),
                    ),
                )
            })
            .collect();
        (
            StatusCode::OK,
            Json(ApiResponse::success(
                serde_json::json!({
                    "source": source,
                    "distances": distances,
                    "vertices_reached": distances.len(),
                }),
                elapsed,
            )),
        )
    }
}

/// POST /api/backup - Create a full snapshot backup.
async fn backup(
    State(state): State<AppState>,
    Json(req): Json<BackupRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let backup_dir = match validate_backup_path(&req.path) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid backup path: {}",
                    e
                ))),
            );
        }
    };

    match state.executor.backup(&backup_dir) {
        Ok(manifest) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Backup completed",
                        "path": req.path,
                        "files": manifest.files.len(),
                        "total_bytes": total_bytes,
                        "timestamp": manifest.timestamp,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => {
            let _elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!("Backup failed: {}", e))),
            )
        }
    }
}

/// POST /api/backup/incremental - Create an incremental backup.
#[cfg_attr(not(feature = "enterprise"), allow(dead_code))]
async fn backup_incremental(
    State(state): State<AppState>,
    Json(req): Json<IncrementalBackupRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let backup_dir = match validate_backup_path(&req.path) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid backup path: {}",
                    e
                ))),
            );
        }
    };

    // Parse the ISO 8601 timestamp into SystemTime
    // Accept formats: "2026-08-08T12:00:00Z" or "2026-08-08T12:00:00"
    let since = match parse_iso_timestamp(&req.since) {
        Ok(t) => t,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid 'since' timestamp: {}",
                    e
                ))),
            );
        }
    };

    match state.executor.backup_incremental(&backup_dir, &since) {
        Ok(manifest) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            let total_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Incremental backup completed",
                        "path": req.path,
                        "files": manifest.files.len(),
                        "total_bytes": total_bytes,
                        "timestamp": manifest.timestamp,
                        "backup_type": manifest.backup_type,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(format!(
                "Incremental backup failed: {}",
                e
            ))),
        ),
    }
}

/// POST /api/backup/verify - Verify a backup's integrity.
async fn verify_backup_endpoint(
    State(_state): State<AppState>,
    Json(req): Json<VerifyBackupRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let backup_dir = match validate_backup_path(&req.path) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid backup path: {}",
                    e
                ))),
            );
        }
    };

    match onto_query::QueryExecutor::verify_backup(&backup_dir) {
        Ok(()) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Backup verification passed",
                        "path": req.path,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Backup verification failed: {}",
                e
            ))),
        ),
    }
}

/// POST /api/restore - Restore from a backup.
async fn restore_endpoint(
    State(state): State<AppState>,
    Json(req): Json<RestoreRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let backup_dir = match validate_backup_path(&req.path) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid restore path: {}",
                    e
                ))),
            );
        }
    };

    match state.executor.restore(&backup_dir) {
        Ok(manifest) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Restore completed",
                        "path": req.path,
                        "files": manifest.files.len(),
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(format!(
                "Restore failed: {}",
                e
            ))),
        ),
    }
}

/// PUT /api/digital-twin/layout - Save digital twin layout.
async fn save_digital_twin_layout(
    State(state): State<AppState>,
    Json(req): Json<SaveDigitalTwinLayoutRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    // Validate layout_id
    if let Err(e) = validate_identifier(&req.layout_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid layout ID: {}",
                e
            ))),
        );
    }

    // Save layout as JSON file to data directory
    let layout_data = json!({
        "layout_id": req.layout_id,
        "nodes": req.nodes,
        "edges": req.edges,
        "metadata": req.metadata,
        "updated_at": chrono::Utc::now().to_rfc3339()
    });

    // Use the data_dir from state to store layouts
    let layout_dir = state.data_dir.join("layouts");
    if let Err(e) = std::fs::create_dir_all(&layout_dir) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to create layout directory: {}",
                e
            ))),
        );
    }

    let layout_file = layout_dir.join(format!("{}.json", req.layout_id));
    match std::fs::write(
        &layout_file,
        serde_json::to_string_pretty(&layout_data).unwrap_or_default(),
    ) {
        Ok(_) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Layout saved successfully",
                        "layout_id": req.layout_id,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to save layout: {}",
                e
            ))),
        ),
    }
}

/// GET /api/digital-twin/layout - Get digital twin layout.
async fn get_digital_twin_layout(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let layout_id = params
        .get("layout_id")
        .cloned()
        .unwrap_or_else(|| "default".to_string());

    // Validate layout_id
    if let Err(e) = validate_identifier(&layout_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Invalid layout ID: {}",
                e
            ))),
        );
    }

    // Read layout from file
    let layout_file = state
        .data_dir
        .join("layouts")
        .join(format!("{}.json", layout_id));

    if layout_file.exists() {
        match std::fs::read_to_string(&layout_file) {
            Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(layout_data) => {
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    let response = DigitalTwinLayoutResponse {
                        layout_id: layout_data
                            .get("layout_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&layout_id)
                            .to_string(),
                        nodes: layout_data.get("nodes").cloned().unwrap_or(json!({})),
                        edges: layout_data.get("edges").cloned().unwrap_or(json!([])),
                        metadata: layout_data.get("metadata").cloned(),
                        updated_at: layout_data
                            .get("updated_at")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    };
                    (
                        StatusCode::OK,
                        Json(ApiResponse::success(json!(response), elapsed)),
                    )
                }
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiResponse::<Value>::error(format!(
                        "Failed to parse layout file: {}",
                        e
                    ))),
                ),
            },
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!(
                    "Failed to read layout file: {}",
                    e
                ))),
            ),
        }
    } else {
        // Return default empty layout
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        let response = DigitalTwinLayoutResponse {
            layout_id: layout_id.clone(),
            nodes: json!({}),
            edges: json!([]),
            metadata: None,
            updated_at: "".to_string(),
        };
        (
            StatusCode::OK,
            Json(ApiResponse::success(json!(response), elapsed)),
        )
    }
}

/// Parse an ISO 8601 timestamp string into SystemTime.
fn parse_iso_timestamp(s: &str) -> Result<std::time::SystemTime, String> {
    // Simple parser for "YYYY-MM-DDTHH:MM:SSZ" or "YYYY-MM-DDTHH:MM:SS"
    let s = s.trim_end_matches('Z');
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        return Err("expected format: YYYY-MM-DDTHH:MM:SS".to_string());
    }

    let date_parts: Vec<&str> = parts[0].split('-').collect();
    let time_parts: Vec<&str> = parts[1].split(':').collect();

    if date_parts.len() != 3 || time_parts.len() < 3 {
        return Err("invalid date/time format".to_string());
    }

    let year: u16 = date_parts[0].parse().map_err(|_| "invalid year")?;
    let month: u8 = date_parts[1].parse().map_err(|_| "invalid month")?;
    let day: u8 = date_parts[2].parse().map_err(|_| "invalid day")?;
    let hour: u8 = time_parts[0].parse().map_err(|_| "invalid hour")?;
    let minute: u8 = time_parts[1].parse().map_err(|_| "invalid minute")?;
    let second: u8 = time_parts[2].parse().map_err(|_| "invalid second")?;

    // Convert to days since epoch (simplified)
    let days = days_since_epoch(year, month, day);
    let secs = days * 86400 + (hour as u64) * 3600 + (minute as u64) * 60 + second as u64;

    Ok(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

fn days_since_epoch(year: u16, month: u8, day: u8) -> u64 {
    let y = year as i64;
    let m = month as i64;
    let d = day as i64;
    // Days from 1970-01-01
    let mut days = 0i64;
    for yr in 1970..y {
        days += if is_leap_year(yr as u16) { 366 } else { 365 };
    }
    for mo in 1..m {
        days += days_in_month(year, mo as u8) as i64;
    }
    (days + d - 1) as u64
}

fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u16, month: u8) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// POST /api/flush - Flush MemTable to SSTable.
async fn flush(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();

    match state.executor.flush() {
        Ok(()) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "MemTable flushed to SSTable"
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => {
            let _elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!("Flush failed: {}", e))),
            )
        }
    }
}

/// POST /api/compact - Flush memtable and trigger background compaction.
/// Background compaction now automatically merges the last level when file count is high.
async fn compact(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let before_stats = state.executor.engine_stats();
    let before_sst = before_stats.as_ref().map(|s| s.total_sstables).unwrap_or(0);
    let before_size = before_stats.as_ref().map(|s| s.total_sst_size).unwrap_or(0);

    let _ = state.executor.flush();

    let compact_result =
        tokio::task::block_in_place(|| state.executor.engine().flush_compaction_all());

    let after_stats = state.executor.engine_stats();
    let after_sst = after_stats.as_ref().map(|s| s.total_sstables).unwrap_or(0);
    let after_size = after_stats.as_ref().map(|s| s.total_sst_size).unwrap_or(0);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    match compact_result {
        Ok(()) => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "message": "Compaction completed",
                    "sstables_before": before_sst,
                    "sstables_after": after_sst,
                    "savings_mb": (before_size as i64 - after_size as i64) / (1024 * 1024),
                }),
                elapsed,
            )),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ApiResponse::<serde_json::Value>::error(format!(
                "Compaction failed: {}",
                e
            ))),
        ),
    }
}

/// POST /api/recover — Export ALL Put entries (including tombstoned ones) to JSONL.
///
/// Request body:
/// ```json
/// {
///     "class": "interacts_with",
///     "namespace": "sembio",
///     "output": "E:/data/recovered.jsonl"
/// }
/// ```
async fn recover_entries(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let class = match req["class"].as_str() {
        Some(c) => c,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(
                    "'class' field required".to_string(),
                )),
            );
        }
    };

    let ns = req["namespace"].as_str().unwrap_or("default");
    let output = match req["output"].as_str() {
        Some(o) => o,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(
                    "'output' field required".to_string(),
                )),
            );
        }
    };

    let prefix = format!("{}.{}::", ns, class);
    let entries = match state
        .executor
        .engine()
        .scan_prefix_recovery(prefix.as_bytes())
    {
        Ok(e) => e,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!(
                    "Recovery scan failed: {}",
                    e
                ))),
            );
        }
    };

    let total = entries.len();
    let mut written = 0usize;

    match std::fs::File::create(output) {
        Ok(file) => {
            use std::io::Write;
            let mut writer = std::io::BufWriter::new(file);
            for (_key, val_bytes) in &entries {
                // Try BinaryRow format first, then JSON
                let doc = if let Some(row) = onto_core::binary_row::BinaryRow::parse(val_bytes) {
                    row.to_map()
                } else {
                    match serde_json::from_slice::<serde_json::Value>(val_bytes) {
                        Ok(serde_json::Value::Object(doc)) => Some(doc),
                        _ => None,
                    }
                };
                if let Some(doc) = doc {
                    if let Ok(json) = serde_json::to_string(&doc) {
                        let _ = writeln!(writer, "{}", json);
                        written += 1;
                    }
                }
            }
            let _ = writer.flush();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!(
                    "Failed to create file: {}",
                    e
                ))),
            );
        }
    }

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({
                "total_scanned": total,
                "written": written,
                "output": output
            }),
            elapsed,
        )),
    )
}

/// POST /api/activate — Activate living data entries (set initial value scores).
///
/// Request body:
/// ```json
/// {
///     "class": "Protein",
///     "delta": 0.5,
///     "namespace": "sembio"   // optional, defaults to "default"
/// }
/// ```
///
/// Scans all entries of the given class and calls `activate()` on each.
async fn activate_entries(
    State(state): State<AppState>,
    Json(req): Json<Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let class = match req["class"].as_str() {
        Some(c) => c,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(
                    "'class' field required".to_string(),
                )),
            );
        }
    };

    let delta = req["delta"].as_f64().unwrap_or(0.5);
    let ns = req["namespace"].as_str().unwrap_or("default");

    // Scan all entries of this class
    // Key format: "{namespace}.{class}::{pk}" (dot separator between ns and class)
    let prefix = format!("{}.{}::", ns, class);
    let entries = match state.executor.engine().scan_prefix(prefix.as_bytes()) {
        Ok(e) => e,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiResponse::<Value>::error(format!("Scan failed: {}", e))),
            );
        }
    };

    let mut activated = 0usize;
    let mut errors = 0usize;

    for (key, _) in &entries {
        let key_str = String::from_utf8_lossy(key);
        // Extract PK from key: namespace::class::pk
        if let Some(pk) = key_str.split("::").last() {
            match state
                .executor
                .engine()
                .activate(class, pk, delta, "batch_import")
            {
                Ok(()) => activated += 1,
                Err(_) => errors += 1,
            }
        }
    }

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "class": class,
                "namespace": ns,
                "activated": activated,
                "errors": errors,
                "delta": delta
            }),
            elapsed,
        )),
    )
}

// ── Sharding API ──────────────────────────────────────────────────

/// Sharding configuration request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct ShardConfigRequest {
    /// Shard ID.
    pub id: u32,
    /// Human-readable name.
    pub name: String,
    /// Optional Raft group ID.
    #[serde(default)]
    pub raft_group: Option<u64>,
    /// Node IDs that hold replicas.
    #[serde(default)]
    pub replicas: Vec<u64>,
    /// Whether this shard is the primary.
    #[serde(default = "default_true")]
    pub is_primary: bool,
}

#[cfg(feature = "sharding")]
fn default_true() -> bool {
    true
}

/// Class sharding assignment request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct ClassShardRequest {
    /// Class (table) name.
    pub class: String,
    /// Sharding strategy type: "class", "range", "hash".
    #[serde(default = "default_class_strategy")]
    pub strategy: String,
    /// For class-based: target shard ID.
    #[serde(default)]
    pub shard: Option<u32>,
    /// For range-based: range boundaries.
    #[serde(default)]
    pub ranges: Option<Vec<RangeShardConfig>>,
    /// For hash-based: number of virtual shards.
    #[serde(default)]
    pub num_shards: Option<u32>,
    /// For hash-based: slot to shard mapping.
    #[serde(default)]
    pub slot_map: Option<Vec<u32>>,
}

#[cfg(feature = "sharding")]
fn default_class_strategy() -> String {
    "class".to_string()
}

/// Range shard configuration.
#[derive(Debug, Deserialize, Serialize)]
#[cfg(feature = "sharding")]
pub struct RangeShardConfig {
    /// Upper bound (exclusive).
    pub end_key: String,
    /// Shard ID for this range.
    pub shard: u32,
}

/// GET /api/sharding/config - Get current sharding configuration.
#[cfg(feature = "sharding")]
async fn get_sharding_config(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let mgr = state.executor.shard_manager();
    match mgr.as_ref() {
        Some(shard_mgr) => {
            let config = shard_mgr.shard_map();
            let shards_json: Vec<serde_json::Value> = config
                .shards
                .iter()
                .map(|(id, s)| {
                    json!({
                        "id": id,
                        "name": s.name,
                        "raft_group": s.raft_group,
                        "replicas": s.replicas,
                        "is_primary": s.is_primary,
                    })
                })
                .collect();

            let strategies_json: Vec<serde_json::Value> = config
                .class_strategies
                .iter()
                .map(|(class, strategy)| {
                    let strategy_json = match strategy {
                        onto_sharding::ShardStrategy::ClassBased { shard } => json!({
                            "type": "class",
                            "shard": shard,
                        }),
                        onto_sharding::ShardStrategy::RangeBased { ranges } => json!({
                            "type": "range",
                            "ranges": ranges.iter().map(|r| json!({
                                "end_key": String::from_utf8_lossy(&r.end_key),
                                "shard": r.shard,
                            })).collect::<Vec<_>>(),
                        }),
                        onto_sharding::ShardStrategy::HashBased {
                            num_shards,
                            slot_map,
                        } => json!({
                            "type": "hash",
                            "num_shards": num_shards,
                            "slot_map": slot_map,
                        }),
                    };
                    json!({
                        "class": class,
                        "strategy": strategy_json,
                    })
                })
                .collect();

            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "default_shard": config.default_shard,
                        "shards": shards_json,
                        "class_strategies": strategies_json,
                    }),
                    elapsed,
                )),
            )
        }
        None => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "enabled": false,
                    "message": "Sharding is not configured"
                }),
                elapsed,
            )),
        ),
    }
}

/// PUT /api/sharding/config - Update sharding configuration.
#[cfg(feature = "sharding")]
async fn update_sharding_config(
    State(state): State<AppState>,
    Json(config): Json<serde_json::Value>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    // Parse the shard map from the request
    let shard_map: onto_sharding::ShardMap = match serde_json::from_value(config) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Invalid sharding config: {}",
                    e
                ))),
            );
        }
    };

    // Get local shards (for now, assume all shards are local)
    let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();

    // Update the executor's shard configuration
    state
        .executor
        .update_shard_config(shard_map.clone(), local_shards);

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "message": "Sharding configuration updated",
                "shards": shard_map.shards.len(),
                "class_strategies": shard_map.class_strategies.len(),
            }),
            elapsed,
        )),
    )
}

/// POST /api/sharding/shard - Add a new shard.
#[cfg(feature = "sharding")]
async fn add_shard(
    State(state): State<AppState>,
    Json(req): Json<ShardConfigRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = mgr.get_or_insert_with(|| onto_sharding::ShardManager::new(0));

    let config = onto_sharding::ShardConfig {
        id: req.id,
        name: req.name,
        raft_group: req.raft_group,
        replicas: req.replicas,
        is_primary: req.is_primary,
    };

    shard_mgr.create_shard(config);

    // Update the shard router with the new configuration
    let shard_map = shard_mgr.shard_map().clone();
    let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
    drop(mgr); // Release the lock before updating
    state.executor.update_shard_config(shard_map, local_shards);

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "message": format!("Shard {} added", req.id),
                "shard_id": req.id,
            }),
            elapsed,
        )),
    )
}

/// POST /api/sharding/class - Assign a class to a sharding strategy.
#[cfg(feature = "sharding")]
async fn assign_class_shard(
    State(state): State<AppState>,
    Json(req): Json<ClassShardRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = mgr.get_or_insert_with(|| onto_sharding::ShardManager::new(0));

    match req.strategy.as_str() {
        "class" => {
            let shard = req.shard.unwrap_or(0);
            if let Err(e) = shard_mgr.assign_class(&req.class, shard) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ApiResponse::<Value>::error(format!(
                        "Failed to assign class: {}",
                        e
                    ))),
                );
            }
        }
        "range" => {
            let ranges = req.ranges.unwrap_or_default();
            let shard_ranges: Vec<onto_sharding::RangeShard> = ranges
                .iter()
                .map(|r| onto_sharding::RangeShard {
                    end_key: r.end_key.as_bytes().to_vec(),
                    shard: r.shard,
                })
                .collect();
            shard_mgr
                .shard_map_mut()
                .shard_class_range(&req.class, shard_ranges);
        }
        "hash" => {
            let num_shards = req.num_shards.unwrap_or(4);
            let slot_map = req.slot_map.unwrap_or_else(|| (0..num_shards).collect());
            shard_mgr
                .shard_map_mut()
                .shard_class_hash(&req.class, num_shards, slot_map);
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error(format!(
                    "Unknown strategy '{}': must be 'class', 'range', or 'hash'",
                    req.strategy
                ))),
            );
        }
    }

    // Update the shard router with the new configuration
    let shard_map = shard_mgr.shard_map().clone();
    let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
    drop(mgr); // Release the lock before updating
    state.executor.update_shard_config(shard_map, local_shards);

    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            json!({
                "message": format!("Class '{}' assigned to {} sharding", req.class, req.strategy),
                "class": req.class,
                "strategy": req.strategy,
            }),
            elapsed,
        )),
    )
}

/// GET /api/sharding/status - Get sharding status and statistics.
#[cfg(feature = "sharding")]
async fn get_sharding_status(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let mgr = state.executor.shard_manager();
    match mgr.as_ref() {
        Some(shard_mgr) => {
            let active = shard_mgr.active_shards();
            let config = shard_mgr.shard_map();
            let stats = shard_mgr.shard_statistics();

            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "enabled": true,
                        "active_shards": active,
                        "total_shards": config.shards.len(),
                        "sharded_classes": config.class_strategies.len(),
                        "shards": config.shards.iter().map(|(id, s)| {
                            let status = shard_mgr.shard_status(*id);
                            let shard_stats = stats.get(id);
                            json!({
                                "id": id,
                                "name": s.name,
                                "status": format!("{:?}", status),
                                "is_primary": s.is_primary,
                                "classes_count": shard_stats.map(|s| s.classes_count).unwrap_or(0),
                            })
                        }).collect::<Vec<_>>(),
                        "active_migrations": shard_mgr.active_migrations().len(),
                        "migration_history": shard_mgr.migration_history().len(),
                    }),
                    elapsed,
                )),
            )
        }
        None => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "enabled": false,
                    "message": "Sharding is not configured"
                }),
                elapsed,
            )),
        ),
    }
}

// ── Migration API ──────────────────────────────────────────────────

/// Migration request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct MigrationRequest {
    /// Source shard ID.
    pub source_shard: u32,
    /// Target shard ID.
    pub target_shard: u32,
    /// Class (table) to migrate. Use "*" for all classes.
    #[serde(default = "default_all_classes")]
    pub class: String,
    /// Optional key range for range-based migration.
    #[serde(default)]
    pub key_range: Option<KeyRange>,
}

#[cfg(feature = "sharding")]
fn default_all_classes() -> String {
    "*".to_string()
}

/// Key range for migration.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct KeyRange {
    /// Start key (inclusive).
    pub start: String,
    /// End key (exclusive).
    pub end: String,
}

/// POST /api/sharding/migrate - Start a migration task.
#[cfg(feature = "sharding")]
async fn start_migration(
    State(state): State<AppState>,
    Json(req): Json<MigrationRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    let key_range = req
        .key_range
        .map(|kr| (kr.start.into_bytes(), kr.end.into_bytes()));

    match shard_mgr.create_migration(req.source_shard, req.target_shard, &req.class, key_range) {
        Ok(migration_id) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Migration started",
                        "migration_id": migration_id,
                        "source_shard": req.source_shard,
                        "target_shard": req.target_shard,
                        "class": req.class,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to start migration: {}",
                e
            ))),
        ),
    }
}

/// Migration progress update request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct MigrationProgressRequest {
    /// Migration ID.
    pub migration_id: String,
    /// Total records to migrate.
    pub total_records: u64,
    /// Records migrated so far.
    pub migrated_records: u64,
}

/// PUT /api/sharding/migrate/progress - Update migration progress.
#[cfg(feature = "sharding")]
async fn update_migration_progress(
    State(state): State<AppState>,
    Json(req): Json<MigrationProgressRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    match shard_mgr.update_migration_progress(
        &req.migration_id,
        req.total_records,
        req.migrated_records,
    ) {
        Ok(()) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Migration progress updated",
                        "migration_id": req.migration_id,
                        "total_records": req.total_records,
                        "migrated_records": req.migrated_records,
                        "progress_percent": if req.total_records > 0 { (req.migrated_records as f64 / req.total_records as f64 * 100.0) as u64 } else { 0 },
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to update migration progress: {}",
                e
            ))),
        ),
    }
}

/// Migration completion request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct MigrationCompleteRequest {
    /// Migration ID.
    pub migration_id: String,
}

/// POST /api/sharding/migrate/complete - Complete a migration.
#[cfg(feature = "sharding")]
async fn complete_migration(
    State(state): State<AppState>,
    Json(req): Json<MigrationCompleteRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    match shard_mgr.complete_migration_task(&req.migration_id) {
        Ok(result) => {
            // Update the shard router with the new configuration
            let shard_map = shard_mgr.shard_map().clone();
            let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
            drop(mgr);
            state.executor.update_shard_config(shard_map, local_shards);

            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Migration completed",
                        "migration_id": result.migration_id,
                        "source_shard": result.source_shard,
                        "target_shard": result.target_shard,
                        "records_migrated": result.records_migrated,
                        "status": format!("{:?}", result.status),
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to complete migration: {}",
                e
            ))),
        ),
    }
}

/// POST /api/sharding/migrate/cancel - Cancel a migration.
#[cfg(feature = "sharding")]
async fn cancel_migration(
    State(state): State<AppState>,
    Json(req): Json<MigrationCompleteRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    match shard_mgr.cancel_migration(&req.migration_id) {
        Ok(()) => {
            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Migration cancelled",
                        "migration_id": req.migration_id,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to cancel migration: {}",
                e
            ))),
        ),
    }
}

/// GET /api/sharding/migrations - List all migrations.
#[cfg(feature = "sharding")]
async fn list_migrations(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;

    let mgr = state.executor.shard_manager();
    match mgr.as_ref() {
        Some(shard_mgr) => {
            let migrations: Vec<Value> = shard_mgr
                .list_migrations()
                .iter()
                .map(|m| {
                    json!({
                        "id": m.id,
                        "source_shard": m.source_shard,
                        "target_shard": m.target_shard,
                        "class": m.class,
                        "status": format!("{:?}", m.status),
                        "created_at": m.created_at,
                        "completed_at": m.completed_at,
                    })
                })
                .collect();

            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "migrations": migrations,
                        "total": migrations.len(),
                        "active": shard_mgr.active_migrations().len(),
                    }),
                    elapsed,
                )),
            )
        }
        None => (
            StatusCode::OK,
            Json(ApiResponse::success(
                json!({
                    "enabled": false,
                    "message": "Sharding is not configured"
                }),
                elapsed,
            )),
        ),
    }
}

// ── Rebalance API ──────────────────────────────────────────────────

/// Rebalance request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct RebalanceRequest {
    /// Classes to rebalance. If empty, rebalances all classes.
    #[serde(default)]
    pub classes: Vec<String>,
}

/// POST /api/sharding/rebalance - Rebalance classes across shards.
#[cfg(feature = "sharding")]
async fn rebalance_shards(
    State(state): State<AppState>,
    Json(req): Json<RebalanceRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    // If no classes specified, rebalance all
    let classes = if req.classes.is_empty() {
        shard_mgr
            .shard_map()
            .class_strategies
            .keys()
            .cloned()
            .collect()
    } else {
        req.classes
    };

    match shard_mgr.rebalance_classes(classes) {
        Ok(result) => {
            // Update the shard router with the new configuration
            let shard_map = shard_mgr.shard_map().clone();
            let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
            drop(mgr);
            state.executor.update_shard_config(shard_map, local_shards);

            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": "Rebalance completed",
                        "rebalance_id": result.rebalance_id,
                        "classes_rebalanced": result.classes_rebalanced,
                        "new_assignments": result.new_assignments,
                        "status": result.status,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to rebalance: {}",
                e
            ))),
        ),
    }
}

// ── Scale API ──────────────────────────────────────────────────────

/// Scale request - add shard and optionally rebalance.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct ScaleRequest {
    /// Shard configuration.
    pub shard: ShardConfigRequest,
    /// Whether to rebalance after adding.
    #[serde(default = "default_true")]
    pub rebalance: bool,
}

/// POST /api/sharding/scale/add - Add a new shard and optionally rebalance.
#[cfg(feature = "sharding")]
async fn add_shard_and_rebalance(
    State(state): State<AppState>,
    Json(req): Json<ScaleRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    let config = onto_sharding::ShardConfig {
        id: req.shard.id,
        name: req.shard.name,
        raft_group: req.shard.raft_group,
        replicas: req.shard.replicas,
        is_primary: req.shard.is_primary,
    };

    match shard_mgr.add_shard_and_rebalance(config, req.rebalance) {
        Ok(result) => {
            // Update the shard router with the new configuration
            let shard_map = shard_mgr.shard_map().clone();
            let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
            drop(mgr);
            state.executor.update_shard_config(shard_map, local_shards);

            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": result.status,
                        "shard_id": req.shard.id,
                        "rebalance_id": result.rebalance_id,
                        "classes_rebalanced": result.classes_rebalanced,
                        "new_assignments": result.new_assignments,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to add shard: {}",
                e
            ))),
        ),
    }
}

/// Remove shard request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct RemoveShardRequest {
    /// Shard ID to remove.
    pub shard_id: u32,
    /// Target shard to migrate data to.
    pub target_shard: u32,
}

/// POST /api/sharding/scale/remove - Remove a shard and migrate its data.
#[cfg(feature = "sharding")]
async fn remove_shard(
    State(state): State<AppState>,
    Json(req): Json<RemoveShardRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    match shard_mgr.remove_shard_with_migration(req.shard_id, req.target_shard) {
        Ok(message) => {
            // Update the shard router with the new configuration
            let shard_map = shard_mgr.shard_map().clone();
            let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
            drop(mgr);
            state.executor.update_shard_config(shard_map, local_shards);

            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": message,
                        "removed_shard": req.shard_id,
                        "target_shard": req.target_shard,
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to remove shard: {}",
                e
            ))),
        ),
    }
}

// ── Split API ──────────────────────────────────────────────────────

/// Split shard request.
#[derive(Debug, Deserialize)]
#[cfg(feature = "sharding")]
pub struct SplitRequest {
    /// Source shard ID to split.
    pub source_shard: u32,
    /// New shards to create.
    pub new_shards: Vec<ShardConfigRequest>,
    /// Split strategy: "even", "range", "hash".
    #[serde(default = "default_split_strategy")]
    pub strategy: String,
    /// Optional ranges for range-based split.
    #[serde(default)]
    pub ranges: Option<Vec<KeyRange>>,
}

#[cfg(feature = "sharding")]
fn default_split_strategy() -> String {
    "even".to_string()
}

/// POST /api/sharding/split - Split a shard into multiple new shards.
#[cfg(feature = "sharding")]
async fn split_shard(
    State(state): State<AppState>,
    Json(req): Json<SplitRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();

    let mut mgr = state.executor.shard_manager();
    let shard_mgr = match mgr.as_mut() {
        Some(m) => m,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ApiResponse::<Value>::error("Sharding is not configured")),
            );
        }
    };

    let new_shard_configs: Vec<onto_sharding::ShardConfig> = req
        .new_shards
        .iter()
        .map(|s| onto_sharding::ShardConfig {
            id: s.id,
            name: s.name.clone(),
            raft_group: s.raft_group,
            replicas: s.replicas.clone(),
            is_primary: s.is_primary,
        })
        .collect();

    let strategy = match req.strategy.as_str() {
        "range" => {
            let ranges = req.ranges.unwrap_or_default();
            onto_sharding::SplitStrategy::RangeBased {
                ranges: ranges
                    .iter()
                    .map(|r| (r.start.clone().into_bytes(), r.end.clone().into_bytes()))
                    .collect(),
            }
        }
        "hash" => onto_sharding::SplitStrategy::HashBased,
        _ => onto_sharding::SplitStrategy::Even,
    };

    match shard_mgr.split_shard(req.source_shard, new_shard_configs, strategy) {
        Ok(migrations) => {
            // Update the shard router with the new configuration
            let shard_map = shard_mgr.shard_map().clone();
            let local_shards: Vec<u32> = shard_map.shards.keys().cloned().collect();
            drop(mgr);
            state.executor.update_shard_config(shard_map, local_shards);

            let elapsed = start.elapsed().as_secs_f64() * 1000.0;
            (
                StatusCode::OK,
                Json(ApiResponse::success(
                    json!({
                        "message": format!("Shard {} split initiated", req.source_shard),
                        "source_shard": req.source_shard,
                        "new_shards": req.new_shards.iter().map(|s| s.id).collect::<Vec<_>>(),
                        "migrations_created": migrations.len(),
                        "migrations": migrations.iter().map(|m| json!({
                            "id": m.id,
                            "source": m.source_shard,
                            "target": m.target_shard,
                            "status": format!("{:?}", m.status),
                        })).collect::<Vec<_>>(),
                    }),
                    elapsed,
                )),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<Value>::error(format!(
                "Failed to split shard: {}",
                e
            ))),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_error;

    #[test]
    fn test_sanitize_error_message_ending_with_path() {
        // A message ending in a path used to collapse to "" (next_back of the
        // split is the empty trailing segment).
        let out = sanitize_error("invalid value in E:\\sembio\\data\\");
        assert!(!out.trim().is_empty(), "must not return an empty string");
        assert!(
            out.contains("invalid value in"),
            "message text must survive: {}",
            out
        );
        assert!(!out.contains("sembio"), "path must be redacted: {}", out);
    }

    #[test]
    fn test_sanitize_error_redacts_internal_paths() {
        let out = sanitize_error("parse error at C:\\ontodb\\src\\main.rs");
        assert!(
            out.contains("parse error at"),
            "message text must survive: {}",
            out
        );
        assert!(!out.contains("ontodb"), "path must be redacted: {}", out);
        assert!(out.contains("<path>"), "path token becomes <path>: {}", out);

        let out = sanitize_error("syntax error near /var/lib/ontodb/file.sst");
        assert!(
            out.contains("syntax error near"),
            "message text must survive: {}",
            out
        );
        assert!(
            !out.contains("lib/ontodb"),
            "path must be redacted: {}",
            out
        );
    }

    #[test]
    fn test_sanitize_error_keeps_plain_messages() {
        assert_eq!(
            sanitize_error("parse error: unexpected token 'foo'"),
            "parse error: unexpected token 'foo'"
        );
    }

    #[test]
    fn test_actor_of_carries_principal() {
        let info = crate::auth::KeyInfo {
            key: "k".to_string(),
            description: "alice key".to_string(),
            permission: crate::auth::Permission::ReadOnly,
            rate_limit: None,
            namespace: Some("erp".to_string()),
            principal: Some("alice".to_string()),
            client_ip: "127.0.0.1".to_string(),
        };
        let actor = super::actor_of(Some(info), "127.0.0.1");
        assert_eq!(actor.principal_id.as_deref(), Some("alice"));
        assert_eq!(actor.namespace.as_deref(), Some("erp"));
        assert!(!actor.is_admin);

        // Legacy key (no principal) keeps the pre-RBAC path.
        let legacy = crate::auth::KeyInfo {
            key: "k".to_string(),
            description: "legacy".to_string(),
            permission: crate::auth::Permission::Admin,
            rate_limit: None,
            namespace: None,
            principal: None,
            client_ip: "127.0.0.1".to_string(),
        };
        let actor = super::actor_of(Some(legacy), "127.0.0.1");
        assert!(actor.principal_id.is_none());
        assert!(actor.is_admin);

        // Auth disabled → anonymous, no principal.
        let actor = super::actor_of(None, "127.0.0.1");
        assert!(actor.principal_id.is_none());
    }
}
