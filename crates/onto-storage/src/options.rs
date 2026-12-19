// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Storage engine configuration options.

use crate::index::IndexStorageMode;
use std::path::PathBuf;

/// Configuration for the LSM-Tree storage engine.
#[derive(Debug, Clone)]
pub struct StorageOptions {
    /// Root directory for all data files.
    pub data_dir: PathBuf,

    /// Maximum size of the MemTable before flushing to SSTable (bytes).
    pub memtable_size_limit: usize,

    /// Size of each SSTable data block (bytes).
    pub block_size: usize,

    /// Number of levels in the LSM-Tree.
    pub num_levels: usize,

    /// Size ratio between levels (level N is `size_ratio` times larger than level N-1).
    pub size_ratio: usize,

    /// Whether to use bloom filters for point lookups.
    pub use_bloom_filter: bool,

    /// False positive rate for bloom filters.
    pub bloom_filter_fp_rate: f64,

    /// Whether to fsync WAL after each transaction commit.
    /// When true, committed data survives OS crashes (strongest durability).
    /// When false, only process crashes are survived (better performance).
    pub sync_wal_on_commit: bool,

    /// zstd compression level for SSTable data blocks.
    /// 0 = disabled, 1-21 = enabled (higher = better ratio, slower).
    pub compression_level: i32,

    /// Storage mode for secondary indexes.
    /// InMemory (default): all indexes in RAM, fast but limited by memory.
    /// DiskBased: indexes on disk with buffer pool caching, handles large datasets.
    /// Hybrid: small indexes in memory, large ones migrated to disk.
    /// None = InMemory (for backward compatibility with existing code).
    pub index_storage_mode: Option<IndexStorageMode>,

    /// WAL archiving: when enabled, WAL files are copied to this directory
    /// before being reset (after flush to SSTable). Enables incremental backup.
    pub wal_archive_dir: Option<PathBuf>,

    /// Maximum number of archived WAL files to keep. Oldest are deleted first.
    /// 0 = unlimited.
    pub wal_archive_max_files: usize,

    /// Default decay rate (λ) for live data value scores, in per-second units.
    /// Use `LAMBDA_7H`, `LAMBDA_70D`, `LAMBDA_2Y` from `value_meta` module.
    /// Default: `LAMBDA_2Y` (2-year half-life, data stays "warm" for a long time).
    pub default_lambda: f64,

    /// Whether to automatically assess value scores on INSERT.
    /// When true, each INSERT writes a `__val_meta__` key with a score.
    /// When false (default), no meta keys are written — zero overhead.
    pub value_scorer_enabled: bool,

    /// Defer proactive compaction (small-file merge, file-count trigger,
    /// score-driven self-merge / last-level rewrite) until the background
    /// index+vector rebuild has completed. Flush-driven L0 emergency
    /// compaction still runs so write bursts cannot stall. The server opts
    /// in at startup: rebuild scans the whole keyspace for tens of minutes
    /// and must not compete with merge churn for disk and CPU.
    pub defer_compaction_until_rebuild_done: bool,

    /// Interval in seconds between time-series migration ticks
    /// (flush hot buffer to warm TSM files, then archive old warm files to
    /// the cold tier). 0 disables the background scheduler.
    pub ts_migration_interval_secs: u64,

    /// Time-series retention window: files whose points all predate
    /// `now - retention` are deleted by the background tick. None keeps
    /// time-series data forever.
    pub ts_retention_secs: Option<u64>,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./ontodb_data"),
            memtable_size_limit: 64 * 1024 * 1024, // 64MB
            block_size: 4096,                      // 4KB
            num_levels: 7,
            size_ratio: 3,
            use_bloom_filter: true,
            bloom_filter_fp_rate: 0.01,
            sync_wal_on_commit: true, // Strong durability by default
            compression_level: 2,     // zstd level 2 (optimized for compaction speed)
            index_storage_mode: None,
            wal_archive_dir: None,                        // Disabled by default
            wal_archive_max_files: 100,                   // Keep last 100 archives
            default_lambda: crate::value_meta::LAMBDA_2Y, // 2-year half-life by default
            value_scorer_enabled: false,                  // Disabled by default, must opt-in
            defer_compaction_until_rebuild_done: false, // Server opts in; tests keep immediate compaction
            ts_migration_interval_secs: 300,            // 5-minute migration tick
            ts_retention_secs: None,                    // Keep time-series forever
        }
    }
}
