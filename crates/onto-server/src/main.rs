#![allow(clippy::too_many_arguments)]
#![allow(clippy::type_complexity)]
#![allow(clippy::manual_strip)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::new_without_default)]
#![allow(clippy::collapsible_match)]
#![allow(clippy::if_same_then_else)]
#![allow(clippy::manual_checked_ops)]
#![allow(clippy::ptr_arg)]
#![allow(clippy::non_canonical_partial_ord_impl)]
#![allow(clippy::should_implement_trait)]
#![allow(clippy::sliced_string_as_bytes)]
#![allow(clippy::len_without_is_empty)]
#![allow(clippy::lines_filter_map_ok)]
#![allow(clippy::vec_init_then_push)]
#![allow(clippy::unnecessary_find_map)]
#![allow(clippy::unnecessary_unwrap)]
#![allow(clippy::result_large_err)]
#![allow(clippy::doc_lazy_continuation)]
// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! OntoDB Server - Main entry point.
//!
//! Supports three modes:
//! - Standalone REPL (interactive or stdin)
//! - TCP server (accepts multiple CLI connections)
//! - HTTP server (RESTful API with auth, rate limiting, and Prometheus metrics)

pub mod admin;
pub mod alerts;
pub mod audit;
mod auth;
pub mod cdc;
mod http;
mod metrics;
pub mod mysqlwire;
pub mod pgwire;
mod rate_limit;
mod rbac;
pub mod security_audit;
#[cfg_attr(not(feature = "enterprise"), allow(dead_code))]
mod semantic;
mod sttrl_api;
pub mod tls;

use auth::{AuthConfig, AuthState, Permission};
use clap::Parser;
use onto_core::Result;
#[cfg(feature = "enterprise")]
use onto_enterprise::ProductTier;
use onto_ontology::OntologyStore;
use onto_query::{QueryExecutor, QueryParser};
use onto_storage::StorageOptions;
use rate_limit::{RateLimitConfig, RateLimiter};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

// ═══════════════════════════════════════════════════════
//  Allocation sentinel
//
//  Crashes have shown bogus allocation sizes from the compaction path
//  (e.g. a single 610 GiB `vec![0u8; n]` from a corrupted length field).
//  A system-allocator failure only prints "memory allocation of N bytes
//  failed" with no site information. This wrapper refuses clearly-absurd
//  single allocations, logs size + backtrace to stderr (server_err.log),
//  and then lets the normal alloc-error path abort — so the next crash
//  identifies the culprit line.
//
//  Thresholds:
//  - > 8 GiB in one request: log backtrace and refuse (bogus sizes die here)
//  - > 256 MiB: log size only (visibility into legitimate large loads)
// ═══════════════════════════════════════════════════════
struct GuardedAllocator;

/// Anything above this is treated as a corrupt length and refused.
const ALLOC_HARD_CAP: usize = 8 << 30; // 8 GiB
/// Legitimate-but-large allocations get a size log line (no backtrace).
const ALLOC_WARN_SIZE: usize = 256 << 20; // 256 MiB

fn sentinel_check(size: usize, what: &str) -> bool {
    if size > ALLOC_HARD_CAP {
        eprintln!(
            "[alloc-sentinel] REFUSED {what} of {size} bytes (cap {ALLOC_HARD_CAP}) — bogus size, capturing backtrace"
        );
        let bt = std::backtrace::Backtrace::force_capture();
        eprintln!("[alloc-sentinel] backtrace:\n{bt}");
        return false;
    }
    if size > ALLOC_WARN_SIZE {
        eprintln!("[alloc-sentinel] large {what} of {size} bytes");
    }
    true
}

unsafe impl std::alloc::GlobalAlloc for GuardedAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        if !sentinel_check(layout.size(), "alloc") {
            return std::ptr::null_mut();
        }
        std::alloc::System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        if !sentinel_check(layout.size(), "alloc_zeroed") {
            return std::ptr::null_mut();
        }
        std::alloc::System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        if !sentinel_check(new_size, "realloc") {
            return std::ptr::null_mut();
        }
        std::alloc::System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        std::alloc::System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static GLOBAL_ALLOC: GuardedAllocator = GuardedAllocator;

#[derive(Parser, Debug)]
#[command(
    name = "ontodb-server",
    about = "OntoDB - Ontology-driven semantic database"
)]
struct Args {
    /// Data directory path
    #[arg(short, long, default_value = "./ontodb_data", env = "STORAGE_DATA_DIR")]
    data_dir: PathBuf,

    /// MemTable size limit in bytes
    #[arg(
        short,
        long,
        default_value = "268435456",
        env = "STORAGE_MEMTABLE_SIZE"
    )]
    memtable_size: usize,

    /// zstd compression level for SSTable blocks (0 = disabled, 1-21 = enabled)
    #[arg(long, default_value = "1", env = "STORAGE_COMPRESSION_LEVEL")]
    compression_level: i32,

    /// Disable fsync on commit (faster writes, survives process crash but not OS crash)
    #[arg(long, env = "STORAGE_NO_SYNC_WAL")]
    no_sync_wal: bool,

    /// Secondary index storage mode: inmemory | disk | hybrid
    #[arg(
        long,
        default_value = "inmemory",
        env = "STORAGE_INDEX_MODE",
        value_parser = ["inmemory", "disk", "hybrid"]
    )]
    index_storage_mode: String,

    /// Hybrid index mode: migrate an index to disk after this many entries
    #[arg(long, default_value = "100000", env = "STORAGE_INDEX_HYBRID_THRESHOLD")]
    index_hybrid_threshold: usize,

    /// Max in-memory graph vertices
    #[arg(long, default_value = "1000000", env = "GRAPH_MAX_VERTICES")]
    graph_max_vertices: usize,

    /// Max graph cache memory in MB
    #[arg(long, default_value = "2048", env = "GRAPH_MAX_CACHE_MB")]
    graph_max_cache_mb: usize,

    /// Run in interactive mode (REPL)
    #[arg(short, long)]
    interactive: bool,

    /// TCP listen address (enables TCP server mode)
    #[arg(
        short = 'l',
        long,
        default_value = "127.0.0.1:7913",
        env = "SERVER_LISTEN"
    )]
    listen: String,

    /// HTTP listen address (enables HTTP API server mode)
    #[arg(long, env = "SERVER_HTTP")]
    http: Option<String>,

    /// Enable API key authentication
    #[arg(long, env = "AUTH_ENABLED")]
    auth: bool,

    /// API keys file path (JSON format)
    #[arg(long, env = "AUTH_API_KEYS_FILE")]
    api_keys_file: Option<PathBuf>,

    /// Bootstrap admin token (design §11): registered for the 'admin'
    /// principal at every start (operator-managed secret). Without it, a
    /// first start with an empty policy store mints one and prints it to
    /// stdout exactly once.
    #[arg(long, env = "AUTH_BOOTSTRAP_ADMIN_TOKEN")]
    bootstrap_admin_token: Option<String>,

    /// Default rate limit (requests per minute)
    #[arg(long, default_value = "600", env = "RATE_LIMIT_RPM")]
    rate_limit: u32,

    /// Rate limit burst size
    #[arg(long, default_value = "100", env = "RATE_LIMIT_BURST")]
    burst_size: u32,

    /// Disable rate limiting
    #[arg(long, env = "RATE_LIMIT_DISABLED")]
    no_rate_limit: bool,

    /// Enable query audit logging
    #[arg(long, env = "AUDIT_ENABLED")]
    audit: bool,

    /// Audit log directory
    #[arg(long, default_value = "audit_logs", env = "AUDIT_LOG_DIR")]
    audit_dir: PathBuf,

    /// PG wire protocol listen address (enables PostgreSQL compatibility)
    #[arg(long, env = "PGWIRE_LISTEN")]
    pgwire: Option<String>,

    /// MySQL protocol listen address (enables MySQL compatibility)
    #[arg(long, env = "MYSQL_LISTEN")]
    mysql: Option<String>,

    /// Run security audit and exit (does not start server)
    #[arg(long)]
    security_audit: bool,

    /// Enable CDC (Change Data Capture) and publish to Kafka
    #[arg(long, env = "CDC_ENABLED")]
    cdc_enabled: bool,

    /// Kafka bootstrap servers for CDC (comma-separated)
    #[arg(long, default_value = "localhost:9092", env = "CDC_KAFKA_BROKERS")]
    cdc_kafka_brokers: String,

    /// Kafka topic for CDC events
    #[arg(long, default_value = "ontodb-cdc", env = "CDC_TOPIC")]
    cdc_topic: String,

    /// Raft node ID for distributed replication
    #[arg(long, env = "RAFT_NODE_ID")]
    raft_node_id: Option<u64>,

    /// Raft listen address for inter-node communication
    #[arg(long, env = "RAFT_LISTEN")]
    raft_listen: Option<String>,

    /// Raft peer nodes (format: id=addr,id=addr)
    #[arg(long, env = "RAFT_PEERS")]
    raft_peers: Option<String>,

    // === Enterprise Gov/Finance options ===
    /// Enable storage encryption (Gov/Finance edition only)
    #[arg(long, env = "ENCRYPTION_ENABLED")]
    encryption_enabled: bool,

    /// Master key file path for encryption (Gov/Finance edition only)
    #[arg(long, env = "ENCRYPTION_MASTER_KEY_FILE")]
    master_key_file: Option<PathBuf>,

    /// Master key from environment variable (Gov/Finance edition only)
    #[arg(long, env = "ENCRYPTION_MASTER_KEY_ENV")]
    master_key_env: Option<String>,

    /// Audit retention days (Gov/Finance edition only, default 180 per 绛変繚2.0)
    #[arg(long, default_value = "180", env = "AUDIT_RETENTION_DAYS")]
    audit_retention_days: u64,

    /// Disable audit log compression (Gov/Finance edition only)
    #[arg(long, env = "AUDIT_NO_COMPRESS")]
    audit_no_compress: bool,

    /// Enterprise config file path (JSON format)
    #[arg(long, env = "ENTERPRISE_CONFIG_FILE")]
    #[cfg(feature = "enterprise")]
    enterprise_config: Option<PathBuf>,

    /// Allowed CORS origins (comma-separated). Use "*" for all origins (NOT recommended for production).
    #[arg(long, default_value = "", env = "CORS_ORIGINS")]
    cors_origins: String,

    /// TLS certificate file path (PEM format). Enables HTTPS when both cert and key are provided.
    #[arg(long, env = "TLS_CERT_PATH")]
    tls_cert: Option<PathBuf>,

    /// TLS private key file path (PEM format). Enables HTTPS when both cert and key are provided.
    #[arg(long, env = "TLS_KEY_PATH")]
    tls_key: Option<PathBuf>,

    /// Minimum TLS version: "1.2" or "1.3" (default: "1.2")
    #[arg(long, default_value = "1.2", env = "TLS_MIN_VERSION")]
    tls_min_version: String,

    // === Sharding options ===
    /// Enable data sharding
    #[arg(long, env = "SHARDING_ENABLED")]
    sharding_enabled: bool,

    /// Shard configuration file path (JSON format)
    #[arg(long, env = "SHARDING_CONFIG_FILE")]
    sharding_config: Option<PathBuf>,

    /// Default shard ID for unsharded data
    #[arg(long, default_value = "0", env = "SHARDING_DEFAULT_SHARD")]
    default_shard: u32,

    /// Auto-rebalance when adding new shards
    #[arg(long, default_value = "true", env = "SHARDING_AUTO_REBALANCE")]
    sharding_auto_rebalance: bool,

    /// Migration batch size (records per batch)
    #[arg(long, default_value = "1000", env = "SHARDING_MIGRATION_BATCH_SIZE")]
    migration_batch_size: u64,

    /// Maximum concurrent migrations
    #[arg(long, default_value = "2", env = "SHARDING_MAX_CONCURRENT_MIGRATIONS")]
    max_concurrent_migrations: u32,

    // === Basic alerting (community) ===
    /// Memory usage fraction (0.0-1.0) that triggers a warning alert
    #[arg(long, default_value = "0.85", env = "ALERT_MEMORY_WARN")]
    alert_memory_warn: f64,

    /// Memory usage fraction (0.0-1.0) that triggers a critical alert
    #[arg(long, default_value = "0.95", env = "ALERT_MEMORY_CRITICAL")]
    alert_memory_critical: f64,

    /// Disk usage fraction (0.0-1.0) that triggers a warning alert
    #[arg(long, default_value = "0.90", env = "ALERT_DISK_WARN")]
    alert_disk_warn: f64,

    /// Disk usage fraction (0.0-1.0) that triggers a critical alert
    #[arg(long, default_value = "0.95", env = "ALERT_DISK_CRITICAL")]
    alert_disk_critical: f64,

    /// Slow queries per minute that triggers a warning alert
    #[arg(long, default_value = "10", env = "ALERT_SLOW_QUERY_WARN")]
    alert_slow_query_warn: f64,

    /// Slow queries per minute that triggers a critical alert
    #[arg(long, default_value = "50", env = "ALERT_SLOW_QUERY_CRITICAL")]
    alert_slow_query_critical: f64,

    /// Error rate fraction (0.0-1.0) that triggers a warning alert
    #[arg(long, default_value = "0.05", env = "ALERT_ERROR_RATE_WARN")]
    alert_error_rate_warn: f64,

    /// Error rate fraction (0.0-1.0) that triggers a critical alert
    #[arg(long, default_value = "0.20", env = "ALERT_ERROR_RATE_CRITICAL")]
    alert_error_rate_critical: f64,

    /// Active connections that triggers a warning alert
    #[arg(long, default_value = "1000", env = "ALERT_CONNECTIONS_WARN")]
    alert_connections_warn: u64,

    /// Active connections that triggers a critical alert
    #[arg(long, default_value = "5000", env = "ALERT_CONNECTIONS_CRITICAL")]
    alert_connections_critical: u64,

    /// Seconds between alert evaluations
    #[arg(long, default_value = "30", env = "ALERT_CHECK_INTERVAL")]
    alert_check_interval_secs: u64,

    /// Sustained seconds threshold must be exceeded before firing (0 = immediate)
    #[arg(long, default_value = "0", env = "ALERT_FOR_DURATION")]
    alert_for_duration_secs: u64,

    /// Webhook URL for alert delivery (POST JSON)
    #[arg(long, env = "ALERT_WEBHOOK_URL")]
    alert_webhook_url: Option<String>,

    /// File path for JSONL alert log
    #[arg(long, env = "ALERT_FILE")]
    alert_file: Option<String>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args = Args::parse();

    // Run security audit if requested
    if args.security_audit {
        let target = security_audit::AuditTarget {
            auth_enabled: args.auth,
            api_keys_count: 0, // Will be updated after loading config
            tls_enabled: args.tls_cert.is_some() && args.tls_key.is_some(),
            tls_min_version: args.tls_min_version.clone(),
            rate_limiting_enabled: !args.no_rate_limit,
            audit_logging_enabled: args.audit,
            cors_origins: args.cors_origins.clone(),
            has_default_credentials: false, // Would need to check actual config
            pgwire_enabled: args.pgwire.is_some(),
            mysql_enabled: args.mysql.is_some(),
            exposed_ports: vec![],
        };
        let result = security_audit::run_security_audit(&target);
        println!("{}", security_audit::format_report(&result));
        std::process::exit(if result.score >= 80 { 0 } else { 1 });
    }

    #[cfg(feature = "enterprise")]
    let tier = onto_enterprise::current_tier();
    #[cfg(not(feature = "enterprise"))]
    let tier = "Community";
    #[cfg(feature = "enterprise")]
    let features = onto_enterprise::enabled_features();
    #[cfg(not(feature = "enterprise"))]
    let features: Vec<&str> = vec![];

    // Initialize enterprise features first (before args are moved)
    #[cfg(feature = "enterprise")]
    let enterprise_config = build_enterprise_config(&args, tier);
    #[cfg(feature = "enterprise")]
    let enterprise_features = onto_enterprise::EnterpriseFeatures::init(&enterprise_config)
        .map_err(|e| {
            onto_core::CoreError::Custom(format!("Enterprise features init failed: {}", e))
        })?;

    // Validate license for enterprise features
    #[cfg(feature = "enterprise")]
    if tier != onto_enterprise::ProductTier::Community {
        let license = enterprise_features.license.license();
        if !license.is_valid() {
            return Err(onto_core::CoreError::Custom(
                "Enterprise license has expired. Please contact support.".to_string(),
            ));
        }
        println!("License: {} edition", license.edition);
        println!("Features: {}", license.features.join(", "));
    }

    let data_dir = args.data_dir.clone();
    let index_storage_mode = match args.index_storage_mode.as_str() {
        "disk" => onto_storage::IndexStorageMode::DiskBased,
        "hybrid" => onto_storage::IndexStorageMode::Hybrid {
            threshold_entries: args.index_hybrid_threshold,
        },
        _ => onto_storage::IndexStorageMode::InMemory,
    };
    let options = StorageOptions {
        data_dir: args.data_dir,
        memtable_size_limit: args.memtable_size,
        compression_level: args.compression_level,
        sync_wal_on_commit: !args.no_sync_wal,
        index_storage_mode: Some(index_storage_mode),
        // Startup quiet: don't let proactive merges compete with the
        // background index+vector rebuild scan for disk and CPU.
        defer_compaction_until_rebuild_done: true,
        ..Default::default()
    };

    println!("============================================================");
    println!("OntoDB v{}", env!("CARGO_PKG_VERSION"));
    println!("Copyright (c) 2024-2026 Guo Jianzhu (郭建筑). All rights reserved.");
    println!("Licensed under Apache-2.0 | https://ontovalue.com");
    println!("============================================================");
    println!("Edition: {:?}", tier);
    if !features.is_empty() {
        println!("Enterprise features: {}", features.join(", "));
    }
    println!("Data directory: {}", options.data_dir.display());

    // Log enterprise feature status
    #[cfg(feature = "encryption")]
    if enterprise_features.encryption.is_some() {
        println!("Storage encryption: ENABLED (AES-256-GCM)");
    }

    #[cfg(feature = "audit-retention")]
    if let Some(ref audit) = enterprise_features.audit_retention {
        let status = audit.status();
        println!("Audit retention: ENABLED ({} days)", status.retention_days);
    }

    let counts_path = options.data_dir.join("row_counts.json");
    let audit_path = options.data_dir.join("audit.log");
    // One engine per namespace directory (auto-discovered under the data root)
    // plus the default engine at the root. Before namespace data migration no
    // subdirectories exist, so every key routes to the default engine — the
    // historical single-engine layout.
    let engine = Arc::new(onto_storage::EngineSet::open_with_discovery(options)?);
    for ns in engine.namespaces() {
        println!("Namespace engine: {}", ns);
    }

    // Open disk indexes synchronously so has_index() sees existing indexes
    // before background index rebuild (avoids full re-backfill on restart).
    for ns_engine in engine.all_engines() {
        if let Err(e) = ns_engine.open_disk_indexes() {
            tracing::warn!("open_disk_indexes failed: {}", e);
        }
    }

    // Rebuild in-memory index content in background to avoid blocking startup
    let rebuild_set = Arc::clone(&engine);
    std::thread::Builder::new()
        .name("index-rebuild".into())
        .spawn(move || {
            tracing::info!("Background index rebuild started");
            for ns_engine in rebuild_set.all_engines() {
                if let Err(e) = ns_engine.rebuild_indexes() {
                    tracing::warn!("Index rebuild failed: {}", e);
                }
                if let Err(e) = ns_engine.rebuild_vector_indexes() {
                    tracing::warn!("Vector index rebuild failed: {}", e);
                }
                if let Err(e) = ns_engine.rebuild_ngram() {
                    tracing::warn!("Ngram index rebuild failed: {}", e);
                }
                ns_engine.mark_index_rebuild_done();
            }
            tracing::info!("Background index rebuild complete");
        })
        .ok();

    // DDL / catalog keys (`__ontology__`, `__ns__`) and triples live in the
    // default engine; document writes are routed per namespace.
    let ontology_store = OntologyStore::new(engine.default_engine());
    // RBAC policy store (design §9.1): the PDP state lives in a single
    // `__policy__state` row of the default engine, alongside `__ns__`.
    let policy_svc = onto_ontology::policy_store::PolicyService::open(
        onto_ontology::policy_store::PolicyStore::new(engine.default_engine()),
    )?;
    // Wire the LSM engine set into GraphStore: without it `load_relation_from_lsm`
    // fails ("No LSM engine configured") and every GRAPH query sees an empty
    // cache / degrades to JOIN.
    let graph_store = Arc::new(onto_graph::GraphStore::with_engine_and_limits(
        Arc::clone(&engine),
        onto_graph::GraphLimits {
            max_vertices: args.graph_max_vertices,
            max_cache_memory_bytes: args.graph_max_cache_mb.saturating_mul(1024 * 1024),
        },
    ));
    if let Err(e) = graph_store.load_from_engine() {
        tracing::warn!("graph load_from_engine failed: {}", e);
    }
    let triple_store = Arc::new(onto_ontology::TripleStore::new(Arc::clone(&engine)));

    // Initialize sharding if enabled
    #[cfg(feature = "sharding")]
    let executor = if args.sharding_enabled {
        let shard_config =
            load_sharding_config(args.sharding_config.as_deref(), args.default_shard)?;
        println!("Sharding: ENABLED (default shard: {})", args.default_shard);
        println!("  Shards: {}", shard_config.shards.len());
        println!("  Sharded classes: {}", shard_config.class_strategies.len());

        let local_shards: Vec<u32> = shard_config.shards.keys().cloned().collect();
        Arc::new(
            QueryExecutor::new(Arc::clone(&engine), ontology_store)
                .with_graph(graph_store.clone())
                .with_triple_store(triple_store)
                .with_shard_router(shard_config, local_shards)
                .with_audit_log(&audit_path)
                .with_policy_service(policy_svc.clone()),
        )
    } else {
        Arc::new(
            QueryExecutor::new(Arc::clone(&engine), ontology_store)
                .with_graph(graph_store.clone())
                .with_triple_store(triple_store)
                .with_audit_log(&audit_path)
                .with_policy_service(policy_svc.clone()),
        )
    };

    #[cfg(not(feature = "sharding"))]
    let executor = {
        let _ = &args.sharding_enabled; // suppress unused warning
        Arc::new(
            QueryExecutor::new(Arc::clone(&engine), ontology_store)
                .with_graph(graph_store.clone())
                .with_triple_store(triple_store)
                .with_audit_log(&audit_path)
                .with_policy_service(policy_svc.clone()),
        )
    };

    // Restore row counts persisted at clean shutdown; only fall back to the
    // full background warmup scan when there is nothing to restore (first
    // start or the previous run did not exit cleanly).
    let restored_counts = executor.load_row_counts_from(&counts_path);
    if restored_counts > 0 {
        println!(
            "Row counts restored for {} tables (warmup skipped)",
            restored_counts
        );
    } else {
        executor.warmup_row_counts();
    }

    if args.interactive {
        run_repl(&executor)?;
    } else {
        let metrics = Arc::new(metrics::Metrics::new());

        let rt = tokio::runtime::Runtime::new().map_err(|e| {
            onto_core::CoreError::Custom(format!("Failed to create tokio runtime: {}", e))
        })?;

        // Load auth configuration (needed if HTTP is enabled)
        let auth_config = if args.auth {
            let cfg = load_auth_config(args.api_keys_file.as_deref())?;
            // RBAC M1 (design §9.2): map api_keys.json into `__sys__.users` —
            // built-in tier roles + key→user/token. Idempotent; the file stays
            // read-only and is re-mapped at every start. Fails fast: a silent
            // miss would leave RBAC unenforced without telling anyone.
            match rbac::migrate_api_keys(&cfg, &policy_svc) {
                Ok(outcome) if outcome.keys_mapped > 0 => {
                    // 一批=一审计记录 (design §12): the whole batch is one record.
                    executor.audit_system("grant_change", &outcome.audit_detail());
                    println!("RBAC: {}", outcome.audit_detail());
                }
                Ok(_) => {}
                Err(e) => {
                    return Err(onto_core::CoreError::Custom(format!(
                        "RBAC api_keys migration failed: {e}"
                    )));
                }
            }
            // RBAC bootstrap (design §11): a first start with an empty policy
            // store mints the admin token and prints it once; the flag
            // injects an operator-managed secret instead (re-asserted at
            // every start). Neither path echoes the secret into logs/audit.
            match rbac::bootstrap_admin(&policy_svc, args.bootstrap_admin_token.as_deref()) {
                Ok(outcome) => {
                    if !outcome.audit_detail.is_empty() {
                        executor.audit_system("grant_change", &outcome.audit_detail);
                        println!("RBAC: {}", outcome.audit_detail);
                    }
                    if let Some(token) = outcome.minted_token {
                        println!("================================================");
                        println!("Bootstrap admin token (printed once - store it now):");
                        println!("  {token}");
                        println!("================================================");
                    }
                }
                Err(e) => {
                    return Err(onto_core::CoreError::Custom(format!(
                        "RBAC bootstrap admin failed: {e}"
                    )));
                }
            }
            cfg
        } else {
            AuthConfig::default()
        };

        // Create rate limit config
        let rate_limit_config = RateLimitConfig {
            default_rpm: args.rate_limit,
            enabled: !args.no_rate_limit,
            burst_size: args.burst_size,
        };

        // Create audit config
        let audit_config = audit::AuditConfig {
            enabled: args.audit,
            log_dir: args.audit_dir.clone(),
            ..Default::default()
        };

        if args.audit {
            println!("Audit logging enabled: {:?}", args.audit_dir);
        }

        let has_http = args.http.is_some();
        let http_addr = args.http.unwrap_or_default();

        let has_pgwire = args.pgwire.is_some();
        let pgwire_addr = args.pgwire.unwrap_or_default();

        let has_mysql = args.mysql.is_some();
        let mysql_addr = args.mysql.unwrap_or_default();

        #[cfg(feature = "raft")]
        let has_raft = args.raft_node_id.is_some() && args.raft_listen.is_some();

        #[cfg(feature = "raft")]
        if has_raft {
            println!(
                "Raft node {} enabled, listening on {}",
                args.raft_node_id.expect("should be valid"),
                args.raft_listen.as_deref().expect("should be valid")
            );
            if let Some(ref peers) = args.raft_peers {
                println!("  Peers: {}", peers);
            }
        }

        if has_http {
            rt.block_on(async {
                // Build TLS config if cert and key are provided
                let tls_config = match (&args.tls_cert, &args.tls_key) {
                    (Some(cert), Some(key)) => {
                        let min_version = match args.tls_min_version.as_str() {
                            "1.3" => tls::TlsVersion::Tls13,
                            _ => tls::TlsVersion::Tls12,
                        };
                        let config = tls::TlsConfig::new(cert.clone(), key.clone())
                            .with_min_version(min_version);
                        println!(
                            "TLS enabled: cert={:?}, key={:?}, min_version={}",
                            cert, key, args.tls_min_version
                        );
                        Some(config)
                    }
                    (Some(_), None) => {
                        eprintln!("Warning: --tls-cert provided without --tls-key, TLS disabled");
                        None
                    }
                    (None, Some(_)) => {
                        eprintln!("Warning: --tls-key provided without --tls-cert, TLS disabled");
                        None
                    }
                    _ => None,
                };

                let pg_auth = auth_config.clone();
                let mysql_auth = auth_config.clone();
                let mut futs: Vec<
                    std::pin::Pin<
                        Box<
                            dyn std::future::Future<
                                    Output = std::result::Result<(), onto_core::CoreError>,
                                > + Send,
                        >,
                    >,
                > = vec![
                    Box::pin(run_http_server(
                        &http_addr,
                        executor.clone(),
                        auth_config,
                        rate_limit_config,
                        metrics.clone(),
                        audit_config,
                        args.raft_node_id,
                        args.api_keys_file.clone(),
                        args.cors_origins.clone(),
                        tls_config,
                        graph_store.clone(),
                        data_dir.clone(),
                        alerts::AlertConfig {
                            memory_warn: args.alert_memory_warn,
                            memory_critical: args.alert_memory_critical,
                            disk_warn: args.alert_disk_warn,
                            disk_critical: args.alert_disk_critical,
                            slow_query_warn: args.alert_slow_query_warn,
                            slow_query_critical: args.alert_slow_query_critical,
                            error_rate_warn: args.alert_error_rate_warn,
                            error_rate_critical: args.alert_error_rate_critical,
                            connections_warn: args.alert_connections_warn,
                            connections_critical: args.alert_connections_critical,
                            check_interval_secs: args.alert_check_interval_secs,
                            for_duration_secs: args.alert_for_duration_secs,
                            webhook_url: args.alert_webhook_url.clone(),
                            file_path: args.alert_file.clone(),
                        },
                    )),
                    Box::pin(run_tcp_server(
                        &args.listen,
                        executor.clone(),
                        metrics.clone(),
                        args.auth,
                    )),
                ];

                if has_pgwire {
                    let exec = executor.clone();
                    let m = metrics.clone();
                    futs.push(Box::pin(async move {
                        pgwire::run_pgwire_server(&pgwire_addr, exec, m, pg_auth)
                            .await
                            .map_err(|e| onto_core::CoreError::Custom(e.to_string()))
                    }));
                }

                if has_mysql {
                    let exec = executor.clone();
                    let m = metrics.clone();
                    futs.push(Box::pin(async move {
                        mysqlwire::run_mysql_server(&mysql_addr, exec, m, mysql_auth)
                            .await
                            .map_err(|e| onto_core::CoreError::Custom(e.to_string()))
                    }));
                }

                #[cfg(feature = "raft")]
                if has_raft {
                    let raft_addr = args.raft_listen.clone().expect("should be valid");
                    let node_id = args.raft_node_id.expect("should be valid");
                    let peers = args.raft_peers.clone().unwrap_or_default();
                    futs.push(Box::pin(async move {
                        run_raft_node(node_id, &raft_addr, &peers).await
                    }));
                }

                // Graceful-stop sentinel: Ctrl+C or POST /api/shutdown. Exiting
                // through this future lets main flush per-ops state (persisted
                // row counts) before the process goes away.
                futs.push(Box::pin(async {
                    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
                    loop {
                        tokio::select! {
                            r = tokio::signal::ctrl_c() => {
                                if let Err(e) = r {
                                    return Err(onto_core::CoreError::Custom(format!(
                                        "ctrl_c handler: {e}"
                                    )));
                                }
                                tracing::info!("Ctrl+C received; shutting down");
                                return Ok(());
                            }
                            _ = tick.tick() => {
                                if http::shutdown_requested() {
                                    tracing::info!(
                                        "Shutdown endpoint hit; draining servers"
                                    );
                                    return Ok(());
                                }
                            }
                        }
                    }
                }));

                // Run all servers concurrently. If any server fails, log the error
                // and initiate graceful shutdown of all servers. This is intentional:
                // for a database server, it's safer to shut down completely and let
                // the process manager (systemd/Docker) restart the whole service,
                // rather than running in a degraded state.
                let (res, idx, remaining) = futures::future::select_all(futs).await;
                let server_names = ["HTTP", "TCP", "PGWire", "MySQL", "Raft"];
                let failed_name = server_names.get(idx).unwrap_or(&"Unknown");
                match &res {
                    Ok(()) => tracing::info!("Server {} exited gracefully", failed_name),
                    Err(e) => tracing::error!(
                        "Server {} failed: {} — initiating shutdown",
                        failed_name,
                        e
                    ),
                }
                // Give remaining servers a brief window to finish in-flight requests
                let shutdown_timeout = std::time::Duration::from_secs(5);
                let _ = tokio::time::timeout(shutdown_timeout, async {
                    for fut in remaining {
                        let _ = fut.await;
                    }
                })
                .await;
                res
            })?;
        } else {
            rt.block_on(run_tcp_server(
                &args.listen,
                executor.clone(),
                metrics,
                args.auth,
            ))?;
        }
    }

    if let Err(e) = executor.save_row_counts_to(&counts_path) {
        eprintln!("Warning: failed to persist row counts: {e}");
    }
    println!("Goodbye.");
    Ok(())
}

/// Build enterprise configuration from command line arguments.
/// For Open Source edition, returns default config (features disabled).
/// For Gov/Finance edition, configures encryption and audit retention.
#[cfg(feature = "enterprise")]
fn build_enterprise_config(args: &Args, tier: ProductTier) -> onto_enterprise::EnterpriseConfig {
    // Start with default config based on tier
    let mut config = if tier == ProductTier::EnterpriseGov {
        onto_enterprise::default_gov_config()
    } else {
        onto_enterprise::EnterpriseConfig::default()
    };

    // Override with command line arguments for Gov/Finance edition
    #[cfg(feature = "enterprise")]
    if tier == ProductTier::EnterpriseGov {
        // Configure encryption
        #[cfg(feature = "encryption")]
        {
            config.encryption.storage_encryption = args.encryption_enabled;
            if let Some(ref key_file) = args.master_key_file {
                config.encryption.master_key_source = onto_enterprise::encryption::KeySource::File(
                    key_file.to_string_lossy().to_string(),
                );
            } else if let Some(ref env_var) = args.master_key_env {
                config.encryption.master_key_source =
                    onto_enterprise::encryption::KeySource::Env(env_var.clone());
            }
        }

        // Configure audit retention
        #[cfg(feature = "audit-retention")]
        {
            config.audit_retention.enabled = args.audit || tier == ProductTier::EnterpriseGov;
            config.audit_retention.log_dir = args.audit_dir.clone();
            config.audit_retention.retention_days = args.audit_retention_days;
            config.audit_retention.compress_rotated = !args.audit_no_compress;
        }
    }

    // Load from config file if specified
    #[cfg(feature = "enterprise")]
    if let Some(ref config_path) = args.enterprise_config {
        match std::fs::read_to_string(config_path) {
            Ok(content) => {
                match serde_json::from_str::<onto_enterprise::EnterpriseConfig>(&content) {
                    Ok(file_config) => {
                        config = file_config;
                        tracing::info!("Loaded enterprise config from {:?}", config_path);
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to parse enterprise config file {:?}: {}. Using defaults.",
                            config_path,
                            e
                        );
                    }
                }
            }
            Err(e) => {
                tracing::error!(
                    "Failed to read enterprise config file {:?}: {}. Using defaults.",
                    config_path,
                    e
                );
            }
        }
    }

    config
}

/// Loads authentication configuration from file or creates default.
fn load_auth_config(file_path: Option<&std::path::Path>) -> Result<AuthConfig> {
    if let Some(path) = file_path {
        let content = std::fs::read_to_string(path).map_err(onto_core::CoreError::Io)?;
        let config: AuthConfig = serde_json::from_str(&content)
            .map_err(|e| onto_core::CoreError::Custom(format!("Invalid auth config: {}", e)))?;
        Ok(config)
    } else {
        // Create default config with a warning
        eprintln!("WARNING: Authentication enabled without API keys file.");
        eprintln!("Use --api-keys-file to specify keys, or requests will be rejected.");
        Ok(AuthConfig {
            enabled: true,
            keys: Vec::new(),
            default_permission: Permission::ReadOnly,
        })
    }
}

/// Runs the HTTP API server using axum with authentication and rate limiting.
async fn run_http_server(
    addr: &str,
    executor: Arc<QueryExecutor>,
    auth_config: AuthConfig,
    rate_limit_config: RateLimitConfig,
    metrics: Arc<metrics::Metrics>,
    audit_config: audit::AuditConfig,
    raft_node_id: Option<u64>,
    api_keys_file: Option<PathBuf>,
    cors_origins: String,
    tls_config: Option<tls::TlsConfig>,
    graph: Arc<onto_graph::GraphStore>,
    data_dir: PathBuf,
    alert_config: alerts::AlertConfig,
) -> Result<()> {
    let audit = Arc::new(audit::AuditLogger::new(audit_config));
    let alert_manager = alerts::spawn_alert_loop(metrics.clone(), alert_config);
    // RBAC policy service for the admin policy-plane endpoints (T4.4) —
    // captured before `executor` moves into AppState.
    let policy_svc = executor.policy_service();
    let state = http::AppState {
        executor,
        metrics,
        graph,
        audit,
        raft_node_id,
        data_dir,
        alerts: Some(alert_manager),
        sttrl: std::sync::Arc::new(sttrl_api::SttrlService::new()),
    };
    let auth_state = AuthState::new(&auth_config)
        .with_metrics(state.metrics.clone())
        .with_policy(state.executor.policy_service())
        .with_audit(Some(state.audit.clone()));

    // Enable hot-reload for auth config file (check every 10 seconds)
    if let Some(ref api_keys_path) = api_keys_file {
        let auth_state_for_reload = auth_state.clone().with_config_path(api_keys_path.clone());
        auth_state_for_reload.start_reload_watcher(10);
        eprintln!(
            "Auth config hot-reload enabled (checking every 10s): {:?}",
            api_keys_path
        );
    }

    let rate_limiter =
        RateLimiter::new(rate_limit_config.clone()).with_metrics(state.metrics.clone());

    // Spawn background task to clean up stale rate limit buckets every 5 minutes
    let limiter_cleanup = rate_limiter.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            interval.tick().await;
            limiter_cleanup
                .cleanup_stale(std::time::Duration::from_secs(600))
                .await;
        }
    });

    // Shared config store for cross-node config sync (Raft integration)
    #[cfg(feature = "raft")]
    let config_store = {
        let store = onto_raft::SharedConfigStore::new(api_keys_file.clone());
        store.load_from_disk();

        // Register callback: when config changes, reload AuthState in-memory
        let auth_for_callback = auth_state.clone();
        store.on_change(Box::new(move |json_bytes: &[u8]| {
            // Parse the new config
            if let Ok(config) = serde_json::from_slice::<auth::AuthConfig>(json_bytes) {
                // Update AuthState keys in-memory
                let mut keys = std::collections::HashMap::new();
                for k in &config.keys {
                    keys.insert(k.key.clone(), auth::KeyRecord::from(k));
                }
                // AuthState uses parking_lot::RwLock, so we can update it directly
                *auth_for_callback.keys.write() = keys;
                tracing::info!(
                    "AuthState updated from config change ({} keys)",
                    config.keys.len()
                );
            }
        }));
        store
    };

    // Admin API (requires Admin permission via existing auth middleware)
    let admin_state = admin::AdminState {
        auth: auth_state.clone(),
        config_path: api_keys_file.clone(),
        metrics: state.metrics.clone(),
        #[cfg(feature = "raft")]
        config_store: Some(config_store.clone()),
        #[cfg(feature = "raft")]
        cluster_manager: None,
        audit: Some(state.audit.clone()),
        policy: policy_svc,
    };

    let app = http::build_router_with_auth(
        state,
        auth_state.clone(),
        rate_limiter,
        admin_state,
        &cors_origins,
    );

    println!("HTTP API server listening on {}", addr);
    println!();
    println!("API endpoints:");
    println!("  GET  /api/health         - Health check");
    println!("  GET  /api/health/ready   - Readiness probe (Kubernetes)");
    println!("  GET  /api/health/live    - Liveness probe (Kubernetes)");
    println!("  GET  /metrics            - Prometheus metrics");
    println!("  GET  /api/metrics        - JSON metrics");
    println!("  POST /api/query          - Execute SQL query");
    println!("  POST /api/vector/search  - Vector similarity search");
    println!("  POST /api/hybrid/query   - Hybrid SQL + vector search");
    println!("  GET  /api/schema         - Schema introspection");
    println!();

    if auth_config.enabled {
        println!("Authentication: ENABLED");
        println!("  API keys: {}", auth_config.keys.len());
        println!("  Provide key via:");
        println!("    - Authorization: Bearer <key>");
        println!("    - X-API-Key: <key>");
    } else {
        println!("Authentication: DISABLED");
    }

    if rate_limit_config.enabled {
        println!("Rate limiting: ENABLED");
        println!(
            "  Default: {} requests/minute",
            rate_limit_config.default_rpm
        );
        println!("  Burst size: {}", rate_limit_config.burst_size);
    } else {
        println!("Rate limiting: DISABLED");
    }

    if let Some(tls) = tls_config {
        // TLS-enabled HTTPS server
        let server_config = tls
            .build_server_config()
            .map_err(|e| onto_core::CoreError::Custom(format!("TLS config error: {}", e)))?;
        let addr: std::net::SocketAddr = addr.parse().map_err(|e| {
            onto_core::CoreError::Custom(format!("Invalid address '{}': {}", addr, e))
        })?;
        let rustls_config =
            axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(server_config));
        axum_server::bind_rustls(addr, rustls_config)
            .serve(app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .await
            .map_err(|e| onto_core::CoreError::Custom(format!("HTTPS server error: {}", e)))?;
    } else {
        // Plain HTTP server (no TLS)
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(onto_core::CoreError::Io)?;
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .map_err(|e| onto_core::CoreError::Custom(format!("HTTP server error: {}", e)))?;
    }
    Ok(())
}

/// Runs a Raft consensus node for distributed replication.
#[cfg(feature = "raft")]
async fn run_raft_node(node_id: u64, listen_addr: &str, peers_str: &str) -> Result<()> {
    use onto_raft::RaftNodeManager;

    // Parse peer list: "2=127.0.0.1:9001,3=127.0.0.1:9002"
    let mut initial_members = std::collections::BTreeMap::new();
    if !peers_str.is_empty() {
        for pair in peers_str.split(',') {
            let parts: Vec<&str> = pair.trim().split('=').collect();
            if parts.len() == 2 {
                let id: u64 = parts[0].trim().parse().map_err(|_| {
                    onto_core::CoreError::Custom(format!("invalid peer ID: {}", parts[0]))
                })?;
                initial_members.insert(id, parts[1].trim().to_string());
            }
        }
    }

    let config = onto_raft::manager::RaftNodeConfig {
        node_id,
        listen_addr: listen_addr.to_string(),
        initial_members,
    };

    let manager = RaftNodeManager::new(config);
    println!("Raft cluster config:\n{}", manager.export_config());

    // Start Raft TCP server
    let server = onto_raft::network::RaftTcpServer::new(listen_addr);
    server
        .start()
        .await
        .map_err(|e| onto_core::CoreError::Custom(e.to_string()))?;

    Ok(())
}

/// Maximum concurrent TCP connections.
const MAX_TCP_CONNECTIONS: usize = 256;

/// Maximum line size for TCP protocol (1 MB).
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Runs the async TCP server, accepting client connections.
async fn run_tcp_server(
    addr: &str,
    executor: Arc<QueryExecutor>,
    metrics: Arc<metrics::Metrics>,
    auth_enabled: bool,
) -> Result<()> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(onto_core::CoreError::Io)?;
    let conn_semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_TCP_CONNECTIONS));

    println!("Listening on {}", addr);
    println!("Connect with: ontodb-cli {}", addr);

    loop {
        let (stream, _peer_addr) = listener.accept().await.map_err(onto_core::CoreError::Io)?;

        let permit = match conn_semaphore.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };

        let executor = Arc::clone(&executor);
        let metrics = Arc::clone(&metrics);
        metrics.tcp_connections_total.inc();
        metrics.tcp_connections_active.inc();

        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, &executor, &metrics, auth_enabled).await {
                eprintln!("Client error: {}", e);
            }
            metrics.tcp_connections_active.dec();
            drop(permit);
        });
    }
    Ok(())
}

/// Case-insensitive reserved-command match: `CMD <rest>` at line start.
/// `AUTHORIZE ...` does not match `AUTH` (the separator is required).
fn strip_auth_cmd<'a>(input: &'a str, cmd: &str) -> Option<&'a str> {
    let rest = input.get(cmd.len()..)?;
    if input.len() > cmd.len()
        && input[..cmd.len()].eq_ignore_ascii_case(cmd)
        && rest.starts_with(' ')
    {
        let rest = rest.trim_start();
        if !rest.is_empty() {
            return Some(rest);
        }
    }
    None
}

/// `LOGIN <user> PASSWORD '<pw>'` → (user, password). Quotes around the
/// password are optional.
fn parse_login(rest: &str) -> Option<(String, String)> {
    let (user, tail) = rest.trim().split_once(|c: char| c.is_whitespace())?;
    let (kw, pw_raw) = tail.trim_start().split_once(|c: char| c.is_whitespace())?;
    if !kw.eq_ignore_ascii_case("PASSWORD") {
        return None;
    }
    let pw = pw_raw.trim();
    let pw = pw
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| pw.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(pw);
    if user.is_empty() || pw.is_empty() {
        return None;
    }
    Some((user.to_string(), pw.to_string()))
}

/// Resolve a presented bearer token to its live principal (policy store):
/// migrated API keys (design §9.2) and session tokens (design §10) both land
/// in `__sys__.users`. Fails closed on unknown / disabled / epoch-stale.
fn cli_authenticate(executor: &QueryExecutor, token: &str) -> Option<onto_core::policy::Principal> {
    executor.policy_service()?.engine.authenticate_token(token)
}

/// `LOGIN <user> PASSWORD '<pw>'`: password check + mint an epoch-gated
/// session token (design §10: 会话 token，epoch 失效对齐). The token dies
/// when the principal's `token_epoch` moves (password change / rotation).
fn cli_login(executor: &QueryExecutor, user: &str, password: &str) -> Option<String> {
    let svc = executor.policy_service()?;
    let pepper = std::env::var("ONTODB_CRED_PEPPER").ok();
    let p =
        svc.engine
            .authenticate_password(user, password, pepper.as_ref().map(|s| s.as_bytes()))?;
    let mut raw = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut raw);
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    svc.put_token(&token, &p.id, Some(p.token_epoch)).ok()?;
    Some(token)
}

/// Handles a single client connection asynchronously.
///
/// Protocol:
/// - Client sends SQL queries, one per line (terminated by `\n`)
/// - Server executes and sends back formatted results
/// - Result is terminated by a null byte (`\0`) as end-of-message marker
/// - Errors are prefixed with `ERR: `
/// - Client sends `quit` or `exit` to disconnect
///
/// Wire auth (RBAC M1, design §10) when the server runs with `--auth`:
/// - `AUTH <token>` — validate a bearer token (API key or session token) and
///   bind it to the connection; replies `OK` / `ERR: ...`
/// - `LOGIN <user> PASSWORD '<pw>'` — password login; replies `OK <token>`
///   with a fresh epoch-gated session token, also bound to the connection
/// - every query revalidates the bound token and runs as that principal
///   (`execute_as`), so the class/namespace PEP applies. Unauthenticated
///   connections cannot query. Without `--auth` the wire keeps its pre-RBAC
///   anonymous behavior (design: `--auth` 不开 = 现行为).
async fn handle_client(
    stream: tokio::net::TcpStream,
    executor: &QueryExecutor,
    metrics: &metrics::Metrics,
    auth_enabled: bool,
) -> Result<()> {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    println!("Client connected: {}", peer);

    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    // Bearer token bound to this connection (via AUTH or LOGIN).
    let mut session_token: Option<String> = None;
    // Principal bound to the session (audit identity for authn events).
    let mut session_user: Option<String> = None;

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(onto_core::CoreError::Io)?;
        if n == 0 {
            break;
        }

        if line.len() > MAX_LINE_BYTES {
            writer
                .write_all(b"ERR: line too long (max 1MB)\n\0")
                .await?;
            line.clear();
            continue;
        }

        let input = line.trim();

        if input.is_empty() {
            writer.write_all(&[0]).await?;
            continue;
        }

        if input.eq_ignore_ascii_case("quit") || input.eq_ignore_ascii_case("exit") {
            break;
        }

        // ── wire auth commands (reserved words, not SQL) ──
        if let Some(token) = strip_auth_cmd(input, "AUTH") {
            let reply = if auth_enabled {
                match cli_authenticate(executor, token) {
                    Some(p) => {
                        session_token = Some(token.to_string());
                        session_user = Some(p.id.clone());
                        // design §12: session establishment is a `login`
                        // event; the token itself never reaches the trail.
                        executor.audit_event(&p.id, &peer, "login", "AUTH");
                        "OK\n".to_string()
                    }
                    None => {
                        session_token = None;
                        session_user = None;
                        executor.audit_event("anonymous", &peer, "authn_fail", "AUTH");
                        "ERR: invalid credentials\n".to_string()
                    }
                }
            } else {
                // Auth disabled = pre-RBAC behavior; the key is accepted but
                // not bound (queries keep running anonymously).
                "OK\n".to_string()
            };
            writer.write_all(reply.as_bytes()).await?;
            writer.write_all(&[0]).await?;
            writer.flush().await?;
            continue;
        }
        if let Some(rest) = strip_auth_cmd(input, "LOGIN") {
            let reply = if auth_enabled {
                match parse_login(rest) {
                    Some((user, password)) => match cli_login(executor, &user, &password) {
                        Some(token) => {
                            session_token = Some(token.clone());
                            session_user = Some(user.clone());
                            executor.audit_event(&user, &peer, "login", "LOGIN");
                            format!("OK {token}\n")
                        }
                        None => {
                            executor.audit_event(&user, &peer, "authn_fail", "LOGIN");
                            "ERR: invalid credentials\n".to_string()
                        }
                    },
                    None => "ERR: usage: LOGIN <user> PASSWORD '<pw>'\n".to_string(),
                }
            } else {
                "ERR: authentication disabled\n".to_string()
            };
            writer.write_all(reply.as_bytes()).await?;
            writer.write_all(&[0]).await?;
            writer.flush().await?;
            continue;
        }

        // Remove trailing semicolon
        let input = input.trim_end_matches(';').trim();

        // Resolve the connection identity. The token is revalidated on every
        // query, so a password change / rotation kills in-flight sessions
        // (design §9.1 "在途 token 全失效").
        let actor = if auth_enabled {
            let Some(token) = session_token.as_deref() else {
                writer.write_all(b"ERR: not authenticated\n\0").await?;
                continue;
            };
            match cli_authenticate(executor, token) {
                Some(p) => {
                    use onto_core::policy::BUILTIN_ROLE_ADMIN;
                    Some(onto_query::QueryActor {
                        label: p.id.clone(),
                        namespace: None,
                        client_ip: peer.clone(),
                        is_admin: p.roles.contains(BUILTIN_ROLE_ADMIN),
                        principal_id: Some(p.id),
                    })
                }
                None => {
                    // Revoked/expired session token: an authn failure worth
                    // recording (design §9.1 in-flight token revocation).
                    executor.audit_event(
                        session_user.as_deref().unwrap_or("anonymous"),
                        &peer,
                        "authn_fail",
                        "session token rejected (revoked or expired)",
                    );
                    session_token = None;
                    session_user = None;
                    writer.write_all(b"ERR: session expired\n\0").await?;
                    continue;
                }
            }
        } else {
            None
        };

        // Execute query
        let start = std::time::Instant::now();
        let response = match QueryParser::parse(input) {
            Ok(ast) => {
                let query_type = match &ast {
                    onto_query::QueryAst::Select { .. } => "SELECT",
                    onto_query::QueryAst::Insert { .. } => "INSERT",
                    onto_query::QueryAst::Update { .. } => "UPDATE",
                    onto_query::QueryAst::Delete { .. } => "DELETE",
                    onto_query::QueryAst::VectorSearch { .. } => "VECTOR_SEARCH",
                    _ => "OTHER",
                };
                let read_only = onto_query::QueryExecutor::is_read_only_query(&ast);
                let result = match (&actor, read_only) {
                    (Some(a), true) => executor.execute_read_as(&ast, a),
                    (Some(a), false) => executor.execute_as(&ast, a),
                    (None, true) => executor.execute_read(&ast),
                    (None, false) => executor.execute(&ast),
                };
                match result {
                    Ok(result) => {
                        let elapsed = start.elapsed().as_secs_f64();
                        metrics.record_query(query_type, elapsed, true);
                        result.format()
                    }
                    Err(e) => {
                        let elapsed = start.elapsed().as_secs_f64();
                        metrics.record_query(query_type, elapsed, false);
                        format!("ERR: {}", e)
                    }
                }
            }
            Err(e) => {
                metrics.record_parse_error();
                format!("ERR: Parse error: {}", e)
            }
        };

        // Send response + null terminator
        writer.write_all(response.as_bytes()).await?;
        writer.write_all(&[0]).await?;
        writer.flush().await?;
    }

    println!("Client disconnected: {}", peer);
    Ok(())
}

/// Runs the interactive REPL.
fn run_repl(executor: &QueryExecutor) -> Result<()> {
    println!("Interactive mode. Type 'quit' or 'exit' to leave.");
    println!("Type SQL or OntoDB queries. End statements with ';'.");
    println!();

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut buffer = String::new();

    loop {
        print!("ontodb> ");
        stdout.flush()?;

        buffer.clear();
        if stdin.lock().read_line(&mut buffer)? == 0 {
            break;
        }

        let input = buffer.trim();
        if input.is_empty() {
            continue;
        }
        if input.eq_ignore_ascii_case("quit") || input.eq_ignore_ascii_case("exit") {
            break;
        }

        let input = input.trim_end_matches(';').trim();
        execute_and_print(executor, input);
    }

    Ok(())
}

fn execute_and_print(executor: &QueryExecutor, input: &str) {
    match QueryParser::parse(input) {
        Ok(ast) => {
            let result = if onto_query::QueryExecutor::is_read_only_query(&ast) {
                executor.execute_read(&ast)
            } else {
                executor.execute(&ast)
            };
            match result {
                Ok(result) => {
                    println!("{}", result.format());
                    println!();
                }
                Err(e) => {
                    eprintln!("Error: {}", e);
                }
            }
        }
        Err(e) => {
            eprintln!("Parse error: {}", e);
        }
    }
}

/// Loads sharding configuration from file or creates default.
#[cfg(feature = "sharding")]
fn load_sharding_config(
    file_path: Option<&std::path::Path>,
    default_shard: u32,
) -> Result<onto_sharding::ShardMap> {
    if let Some(path) = file_path {
        let content = std::fs::read_to_string(path).map_err(onto_core::CoreError::Io)?;
        let config: onto_sharding::ShardMap = serde_json::from_str(&content)
            .map_err(|e| onto_core::CoreError::Custom(format!("Invalid sharding config: {}", e)))?;
        tracing::info!("Loaded sharding config from {:?}", path);
        Ok(config)
    } else {
        // Create default config with a single shard
        tracing::info!("No sharding config file specified, using default single-shard config");
        Ok(onto_sharding::ShardMap::new(default_shard))
    }
}

#[cfg(test)]
mod tcp_auth_tests {
    use super::*;
    use onto_core::policy::{Action, BUILTIN_ROLE_ADMIN};
    use onto_ontology::policy_store::{PolicyService, PolicyStore};
    use onto_storage::{EngineSet, LsmEngine};
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    fn setup() -> (Arc<QueryExecutor>, Arc<PolicyService>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let options = StorageOptions {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let audit_path = dir.path().join("audit.log");
        let engine = Arc::new(EngineSet::new(Arc::new(LsmEngine::open(options).unwrap())));
        let ontology_store = OntologyStore::new(engine.default_engine());
        let svc = PolicyService::open(PolicyStore::new(engine.default_engine())).unwrap();
        let executor = Arc::new(
            QueryExecutor::new(Arc::clone(&engine), ontology_store)
                .with_policy_service(svc.clone())
                .with_audit_log(&audit_path),
        );
        // Keep the tempdir alive for the whole test (like the e2e fixture).
        std::mem::forget(dir);
        (executor, svc, audit_path)
    }

    fn admin() -> onto_query::QueryActor {
        onto_query::QueryActor {
            label: "test-admin".to_string(),
            namespace: None,
            client_ip: "127.0.0.1".to_string(),
            is_admin: true,
            principal_id: None,
        }
    }

    fn run(executor: &QueryExecutor, sql: &str) {
        let ast = QueryParser::parse(sql).unwrap();
        executor.execute_as(&ast, &admin()).unwrap();
    }

    /// Serve the TCP wire (one accept loop, handler per connection) on a
    /// random port. Returns the port.
    fn spawn_server(executor: Arc<QueryExecutor>, auth_enabled: bool) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let executor = Arc::clone(&executor);
                    tokio::spawn(async move {
                        let metrics = metrics::Metrics::new();
                        let _ = handle_client(stream, &executor, &metrics, auth_enabled).await;
                    });
                }
            });
        });
        port
    }

    fn connect(port: u16) -> TcpStream {
        let addr = format!("127.0.0.1:{port}");
        for _ in 0..50 {
            if let Ok(s) = TcpStream::connect(&addr) {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("could not connect to {addr}");
    }

    fn send(stream: &mut TcpStream, line: &str) -> String {
        stream.write_all(format!("{line}\n").as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            reader.read_exact(&mut byte).unwrap();
            if byte[0] == 0 {
                break;
            }
            response.push(byte[0]);
        }
        String::from_utf8_lossy(&response).to_string()
    }

    #[test]
    fn strip_cmd_matches_reserved_words_only() {
        assert_eq!(strip_auth_cmd("AUTH tok-1", "AUTH"), Some("tok-1"));
        assert_eq!(strip_auth_cmd("auth tok-1", "AUTH"), Some("tok-1"));
        assert_eq!(strip_auth_cmd("AUTHORIZE now", "AUTH"), None);
        assert_eq!(strip_auth_cmd("AUTH", "AUTH"), None);
        assert_eq!(
            strip_auth_cmd("LOGIN bob PASSWORD 'pw'", "LOGIN"),
            Some("bob PASSWORD 'pw'")
        );
    }

    #[test]
    fn parse_login_extracts_user_and_password() {
        assert_eq!(
            parse_login("alice PASSWORD 'pw'").unwrap(),
            ("alice".into(), "pw".into())
        );
        assert_eq!(
            parse_login("alice PASSWORD \"pw\"").unwrap(),
            ("alice".into(), "pw".into())
        );
        assert_eq!(
            parse_login("alice password plain").unwrap(),
            ("alice".into(), "plain".into())
        );
        assert!(parse_login("alice").is_none());
        assert!(parse_login("alice SECRET 'pw'").is_none());
    }

    #[test]
    fn tcp_auth_gates_queries_and_enforces_class_pep() {
        let (executor, svc, _audit) = setup();
        run(&executor, "CREATE ROLE reader");
        run(&executor, "CREATE USER viewer WITH PASSWORD 'pw'");
        run(&executor, "GRANT ROLE reader TO viewer");
        run(&executor, "GRANT READ ON CLASS erp.orders TO reader");
        run(
            &executor,
            "INSERT INTO erp.orders (name, price) VALUES ('o1', 1)",
        );
        // Config-managed key (migrated api_keys style): not epoch-gated.
        svc.engine.put_token("cfg-key-1", "viewer", None);
        let port = spawn_server(executor, true);

        let mut c = connect(port);
        // Fail closed before authentication.
        assert!(send(&mut c, "SELECT name FROM erp.orders").contains("not authenticated"));
        // Bad token is rejected and binds nothing.
        assert!(send(&mut c, "AUTH nope").contains("ERR"));
        assert!(send(&mut c, "SELECT name FROM erp.orders").contains("not authenticated"));
        // Good token binds the principal; PEP then applies per action.
        assert!(send(&mut c, "AUTH cfg-key-1").trim().starts_with("OK"));
        assert!(!send(&mut c, "SELECT name FROM erp.orders").starts_with("ERR"));
        let denied = send(
            &mut c,
            "INSERT INTO erp.orders (name, price) VALUES ('o2', 2)",
        );
        assert!(denied.contains("permission denied"), "{denied}");
    }

    #[test]
    fn tcp_login_mints_session_token_and_password_change_revokes_it() {
        let (executor, _svc, _audit) = setup();
        run(&executor, "CREATE ROLE reader");
        run(&executor, "CREATE USER alice WITH PASSWORD 'pw'");
        run(&executor, "GRANT ROLE reader TO alice");
        run(&executor, "GRANT READ ON CLASS erp.orders TO reader");
        run(
            &executor,
            "INSERT INTO erp.orders (name, price) VALUES ('o1', 1)",
        );
        let port = spawn_server(Arc::clone(&executor), true);

        let mut c = connect(port);
        assert!(send(&mut c, "LOGIN alice PASSWORD 'nope'").contains("ERR"));
        let reply = send(&mut c, "LOGIN alice PASSWORD 'pw'");
        assert!(reply.trim().starts_with("OK "), "{reply}");
        let token = reply.trim().trim_start_matches("OK ").trim().to_string();
        assert!(!token.is_empty());
        // The session runs queries as alice.
        assert!(!send(&mut c, "SELECT name FROM erp.orders").starts_with("ERR"));
        // The session token also works on a fresh connection (design: 会话 token).
        let mut c2 = connect(port);
        assert!(send(&mut c2, &format!("AUTH {token}"))
            .trim()
            .starts_with("OK"));
        // Password change bumps the epoch: in-flight tokens die (§9.1).
        run(&executor, "ALTER USER alice PASSWORD 'newpw'");
        assert!(send(&mut c, "SELECT name FROM erp.orders").contains("session expired"));
        assert!(send(&mut c2, &format!("AUTH {token}")).contains("ERR"));
    }

    /// Wire authn events reach the audit trail (design §12 `login` /
    /// `authn_fail`); the minted session token never does.
    #[test]
    fn tcp_login_and_authn_fail_land_in_audit() {
        let (executor, _svc, audit_path) = setup();
        run(&executor, "CREATE USER alice WITH PASSWORD 'pw'");
        let port = spawn_server(Arc::clone(&executor), true);

        let mut c = connect(port);
        assert!(send(&mut c, "LOGIN alice PASSWORD 'nope'").contains("ERR"));
        let reply = send(&mut c, "LOGIN alice PASSWORD 'pw'");
        assert!(reply.trim().starts_with("OK "), "{reply}");
        let token = reply.trim().trim_start_matches("OK ").trim().to_string();
        assert!(send(&mut c, "AUTH nope").contains("ERR"));

        let audit = std::fs::read_to_string(&audit_path).unwrap();
        assert!(
            audit.contains("\"action\":\"login\"") && audit.contains("\"actor\":\"alice\""),
            "login event missing: {audit}"
        );
        assert!(
            audit.contains("\"action\":\"authn_fail\""),
            "authn_fail events missing: {audit}"
        );
        assert_eq!(
            audit.matches("\"action\":\"login\"").count(),
            1,
            "exactly one login record: {audit}"
        );
        assert_eq!(
            audit.matches("\"action\":\"authn_fail\"").count(),
            2,
            "failed LOGIN + failed AUTH: {audit}"
        );
        assert!(
            !audit.contains(&token),
            "session token must not reach audit: {audit}"
        );
    }

    #[test]
    fn tcp_admin_role_gates_policy_ddl() {
        let (executor, svc, _audit) = setup();
        run(&executor, "CREATE USER bob WITH PASSWORD 'pw'");
        run(&executor, "CREATE USER alice WITH PASSWORD 'pw'");
        svc.engine.grant_role("bob", BUILTIN_ROLE_ADMIN);
        svc.engine.put_token("bob-key", "bob", None);
        svc.engine.put_token("alice-key", "alice", None);
        let port = spawn_server(executor, true);

        let mut bob = connect(port);
        assert!(send(&mut bob, "AUTH bob-key").trim().starts_with("OK"));
        assert!(!send(&mut bob, "CREATE ROLE ops").starts_with("ERR"));

        let mut alice = connect(port);
        assert!(send(&mut alice, "AUTH alice-key").trim().starts_with("OK"));
        let denied = send(&mut alice, "CREATE ROLE sneaky");
        assert!(denied.contains("policy DDL requires"), "{denied}");
    }

    #[test]
    fn tcp_auth_disabled_keeps_anonymous_behavior() {
        let (executor, _svc, _audit) = setup();
        run(
            &executor,
            "INSERT INTO erp.orders (name, price) VALUES ('o1', 1)",
        );
        let port = spawn_server(executor, false);

        let mut c = connect(port);
        // No AUTH needed; queries run anonymously (pre-RBAC behavior).
        assert!(!send(&mut c, "SELECT name FROM erp.orders").starts_with("ERR"));
        assert!(!send(&mut c, "SELECT name FROM erp.orders").starts_with("ERR"));
        // AUTH is accepted but not bound (server stays anonymous).
        assert!(send(&mut c, "AUTH whatever").trim().starts_with("OK"));
        assert!(send(&mut c, "LOGIN alice PASSWORD 'pw'").contains("disabled"));
    }

    #[test]
    fn tcp_admin_role_gates_policy_ddl_and_data_ddl() {
        // Smoke: the PDP decision matrix reaches the wire (READ ≠ WRITE).
        let (executor, svc, _audit) = setup();
        run(&executor, "CREATE USER ops WITH PASSWORD 'pw'");
        run(
            &executor,
            "INSERT INTO erp.orders (name, price) VALUES ('o1', 1)",
        );
        svc.engine.grant_role("ops", BUILTIN_ROLE_ADMIN);
        svc.engine.put_token("ops-key", "ops", None);
        assert!(svc.engine.check_class("ops", Action::Ddl, "erp", "orders"));
        let port = spawn_server(executor, true);
        let mut c = connect(port);
        assert!(send(&mut c, "AUTH ops-key").trim().starts_with("OK"));
        // Data DDL rides on the `_admin` short-circuit (design §8).
        let reply = send(&mut c, "CREATE INDEX ON erp.orders (price)");
        assert!(!reply.starts_with("ERR"), "{reply}");
    }
}
