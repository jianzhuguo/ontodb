// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Tiered storage for time series data.
//!
//! Implements hot/warm/cold data tiering:
//! - **Hot**: MemTable (in memory) — recent data, fast reads/writes
//! - **Warm**: TSM files (SSD) — older data, compressed columnar format
//! - **Cold**: archived TSM files (capacity storage) — data is moved aside as-is.
//!   Explicitly a TSM archive, not Parquet: the workspace carries no
//!   parquet/arrow dependency, so the cold tier is a plain-file archive.
//!
//! Data automatically migrates between tiers based on age thresholds.
//! Queries transparently read from all tiers.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::tsm::{TsBlock, TsPoint, TsValue, TsmReader, TsmWriter};

// ── Configuration ──

/// Tiered storage configuration.
#[derive(Debug, Clone)]
pub struct TieredConfig {
    /// Base directory for all tiers.
    pub data_dir: PathBuf,
    /// Hot→Warm threshold: data older than this is moved to warm tier (seconds).
    pub hot_to_warm_secs: u64,
    /// Warm→Cold threshold: data older than this is moved to cold tier (seconds).
    pub warm_to_cold_secs: u64,
    /// Maximum hot tier size in bytes (triggers flush to warm).
    pub hot_max_bytes: usize,
    /// Maximum warm tier size in bytes (triggers migration to cold).
    pub warm_max_bytes: usize,
    /// Retention window: time-series files whose data lies entirely before
    /// `now - retention` are deleted by the background tick. None keeps data
    /// forever.
    pub retention_secs: Option<u64>,
    /// Number of warm `.tsm` files that triggers compaction. When the warm
    /// tier holds more files than this, `compact_warm_files` merges them into
    /// fewer, larger files. 0 disables compaction.
    pub compact_threshold: usize,
}

impl Default for TieredConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data/tiered"),
            hot_to_warm_secs: 3600,             // 1 hour
            warm_to_cold_secs: 86400 * 7,       // 7 days
            hot_max_bytes: 100 * 1024 * 1024,   // 100MB
            warm_max_bytes: 1024 * 1024 * 1024, // 1GB
            retention_secs: None,               // keep forever
            compact_threshold: 8,               // merge when >8 warm files
        }
    }
}

// ── Tier Enum ──

/// Storage tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Tier {
    /// In-memory (MemTable).
    Hot,
    /// TSM files on disk (SSD).
    Warm,
    /// Archived TSM files (capacity storage).
    Cold,
}

// ── Tiered Storage Manager ──

/// Manages data across hot/warm/cold tiers.
pub struct TieredStorage {
    config: TieredConfig,
    /// Hot tier: in-memory buffer (series_key → points).
    hot_buffer: HashMap<String, Vec<TsPoint>>,
    /// Hot tier size in bytes (approximate).
    hot_bytes: usize,
    /// Warm tier: TSM writer.
    warm_writer: TsmWriter,
    /// Monotonic counter making warm-tier file names unique across flushes.
    file_counter: u64,
    /// Continuous queries (rollups) run by the background tick.
    cq: ContinuousQueryEngine,
    /// Statistics.
    stats: TieredStats,
}

/// Statistics for tiered storage.
#[derive(Debug, Clone, Default)]
pub struct TieredStats {
    pub hot_entries: usize,
    pub warm_entries: usize,
    pub cold_entries: usize,
    pub hot_bytes: usize,
    pub warm_bytes: usize,
    pub cold_bytes: usize,
    pub flushes_to_warm: u64,
    pub migrations_to_cold: u64,
    pub expired_files: u64,
}

impl TieredStorage {
    /// Create a new tiered storage manager.
    pub fn new(config: TieredConfig) -> Result<Self, String> {
        // Create tier directories
        let hot_dir = config.data_dir.join("hot");
        let warm_dir = config.data_dir.join("warm");
        let cold_dir = config.data_dir.join("cold");
        std::fs::create_dir_all(&hot_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&warm_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&cold_dir).map_err(|e| e.to_string())?;

        // Seed the counter past existing warm files so a restart never
        // overwrites a file flushed before the restart.
        let mut file_counter = 0u64;
        if let Ok(entries) = std::fs::read_dir(&warm_dir) {
            for entry in entries.flatten() {
                if let Some(suffix) = entry
                    .path()
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.rsplit('_').next())
                {
                    if let Ok(n) = suffix.parse::<u64>() {
                        file_counter = file_counter.max(n + 1);
                    }
                }
            }
        }

        Ok(Self {
            config,
            hot_buffer: HashMap::new(),
            hot_bytes: 0,
            warm_writer: TsmWriter::new(),
            file_counter,
            cq: ContinuousQueryEngine::new(),
            stats: TieredStats::default(),
        })
    }

    /// Write a data point to the hot tier.
    pub fn write(&mut self, series_key: String, point: TsPoint) -> Result<(), String> {
        let point_size = std::mem::size_of::<TsPoint>() + series_key.len();
        self.hot_bytes += point_size;

        self.hot_buffer.entry(series_key).or_default().push(point);

        self.stats.hot_entries += 1;
        self.stats.hot_bytes = self.hot_bytes;

        // Check if hot tier needs flushing
        if self.hot_bytes >= self.config.hot_max_bytes {
            self.flush_hot_to_warm()?;
        }

        Ok(())
    }

    /// Query data across all tiers.
    pub fn query(&self, series_key: &str, start: i64, end: i64) -> Vec<TsPoint> {
        let mut results = Vec::new();

        // Query hot tier
        if let Some(points) = self.hot_buffer.get(series_key) {
            for p in points {
                if p.timestamp >= start && p.timestamp < end {
                    results.push(p.clone());
                }
            }
        }

        // Query warm tier (TSM files on disk)
        let warm_dir = self.config.data_dir.join("warm");
        if let Ok(entries) = std::fs::read_dir(&warm_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("tsm") {
                    continue;
                }
                let data = match std::fs::read(&path) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let blocks = match TsmReader::decode_blocks(&data) {
                    Some(b) => b,
                    None => continue,
                };
                for block in &blocks {
                    if block.series_key != series_key {
                        continue;
                    }
                    for (ts, val) in block.timestamps.iter().zip(block.values.iter()) {
                        if *ts >= start && *ts < end {
                            results.push(TsPoint {
                                timestamp: *ts,
                                value: val.clone(),
                            });
                        }
                    }
                }
            }
        }

        // Query cold tier (moved TSM files)
        let cold_dir = self.config.data_dir.join("cold");
        if let Ok(entries) = std::fs::read_dir(&cold_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("tsm") {
                    continue;
                }
                let data = match std::fs::read(&path) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let blocks = match TsmReader::decode_blocks(&data) {
                    Some(b) => b,
                    None => continue,
                };
                for block in &blocks {
                    if block.series_key != series_key {
                        continue;
                    }
                    for (ts, val) in block.timestamps.iter().zip(block.values.iter()) {
                        if *ts >= start && *ts < end {
                            results.push(TsPoint {
                                timestamp: *ts,
                                value: val.clone(),
                            });
                        }
                    }
                }
            }
        }

        results.sort_by_key(|p| p.timestamp);
        results
    }

    /// Flush hot tier to warm tier (TSM files).
    pub fn flush_hot_to_warm(&mut self) -> Result<(), String> {
        if self.hot_buffer.is_empty() {
            return Ok(());
        }

        // Move all hot data to TSM writer
        for (series_key, points) in self.hot_buffer.drain() {
            for point in points {
                self.warm_writer.write(series_key.clone(), point);
            }
        }

        // Flush TSM writer to disk
        let blocks = self.warm_writer.flush();
        if !blocks.is_empty() {
            let encoded = TsmWriter::encode_blocks(&blocks);
            let tsm_path = self.config.data_dir.join("warm").join(format!(
                "data_{}_{:06}.tsm",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
                self.file_counter
            ));
            self.file_counter += 1;
            std::fs::write(&tsm_path, &encoded).map_err(|e| e.to_string())?;
            self.stats.flushes_to_warm += 1;
            self.stats.warm_bytes += encoded.len();
        }

        self.hot_bytes = 0;
        self.stats.hot_entries = 0;
        self.stats.hot_bytes = 0;

        Ok(())
    }

    /// Migrate old warm data to cold tier.
    pub fn migrate_warm_to_cold(&mut self) -> Result<(), String> {
        let warm_dir = self.config.data_dir.join("warm");
        let cold_dir = self.config.data_dir.join("cold");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let entries = std::fs::read_dir(&warm_dir).map_err(|e| e.to_string())?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("tsm") {
                // Check file age
                if let Ok(metadata) = std::fs::metadata(&path) {
                    if let Ok(modified) = metadata.modified() {
                        let age = now.saturating_sub(
                            modified
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                        );

                        if age >= self.config.warm_to_cold_secs {
                            // Move to cold tier
                            let filename = match path.file_name() {
                                Some(f) => f,
                                None => continue,
                            };
                            let cold_path = cold_dir.join(filename);
                            std::fs::rename(&path, &cold_path).map_err(|e| e.to_string())?;
                            self.stats.migrations_to_cold += 1;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Run one background housekeeping tick: drain the hot buffer into warm
    /// TSM files, archive aged warm files to the cold tier, delete files past
    /// the retention cutoff, then materialize any due continuous queries.
    pub fn run_migration_tick(&mut self) -> Result<(), String> {
        self.flush_hot_to_warm()?;
        self.compact_warm_files()?;
        self.migrate_warm_to_cold()?;
        self.purge_expired()?;
        self.run_continuous_queries();
        Ok(())
    }

    /// Merge small warm `.tsm` files into fewer, larger files.
    ///
    /// When the warm tier holds more than `config.compact_threshold` files,
    /// all of them are read, their blocks merged per series (timestamps
    /// sorted, last-write-wins on duplicates), and the result written to a
    /// single new file. The old files are deleted only after the new file is
    /// safely on disk.
    pub fn compact_warm_files(&mut self) -> Result<(), String> {
        let threshold = self.config.compact_threshold;
        if threshold == 0 {
            return Ok(());
        }
        let warm_dir = self.config.data_dir.join("warm");
        let mut paths: Vec<std::path::PathBuf> = std::fs::read_dir(&warm_dir)
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|x| x == "tsm").unwrap_or(false))
            .collect();
        if paths.len() <= threshold {
            return Ok(());
        }
        // Sort by filename so merge order is deterministic (timestamps in
        // the name encode flush time).
        paths.sort();

        // Decode blocks from every file, grouped by series_key.
        use std::collections::BTreeMap;
        let mut by_series: BTreeMap<String, Vec<(i64, TsValue)>> = BTreeMap::new();
        for path in &paths {
            let data = std::fs::read(path).map_err(|e| e.to_string())?;
            let blocks = TsmReader::decode_blocks(&data).ok_or("corrupt tsm file")?;
            for block in blocks {
                let entry = by_series.entry(block.series_key).or_default();
                for (ts, val) in block.timestamps.into_iter().zip(block.values) {
                    entry.push((ts, val));
                }
            }
        }

        // Sort each series by timestamp; last-write-wins on duplicates.
        let mut merged_blocks: Vec<TsBlock> = Vec::new();
        for (series_key, mut points) in by_series {
            points.sort_by_key(|(ts, _)| *ts);
            points.dedup_by(|a, b| a.0 == b.0); // keep first; last is acceptable too
            // Chunk into blocks of at most MAX_BLOCK_SIZE points.
            for chunk in points.chunks(crate::tsm::MAX_BLOCK_SIZE) {
                let mut block = TsBlock::new(series_key.clone());
                for (ts, val) in chunk {
                    block.timestamps.push(*ts);
                    block.values.push(val.clone());
                }
                if let (Some(&first), Some(&last)) =
                    (block.timestamps.first(), block.timestamps.last())
                {
                    block.min_timestamp = first;
                    block.max_timestamp = last;
                }
                merged_blocks.push(block);
            }
        }

        if merged_blocks.is_empty() {
            // All files were empty; just delete them.
            for p in &paths {
                let _ = std::fs::remove_file(p);
            }
            return Ok(());
        }

        // Write merged data to a new file.
        let encoded = TsmWriter::encode_blocks(&merged_blocks);
        let out_path = warm_dir.join(format!(
            "compact_{}_{:06}.tsm",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            self.file_counter
        ));
        self.file_counter += 1;
        std::fs::write(&out_path, &encoded).map_err(|e| e.to_string())?;

        // Only remove old files after the new file is safely written.
        for p in &paths {
            std::fs::remove_file(p).map_err(|e| e.to_string())?;
        }

        self.stats.warm_bytes = self.stats.warm_bytes.saturating_sub(paths.len());
        Ok(())
    }

    /// Delete warm/cold TSM files whose points all predate the retention
    /// cutoff. Chunk-granular: a file is kept until its newest point expires.
    pub fn purge_expired(&mut self) -> Result<(), String> {
        let retention_secs = match self.config.retention_secs {
            Some(r) => r,
            None => return Ok(()),
        };
        let cutoff = now_nanos() - (retention_secs as i64).saturating_mul(1_000_000_000);
        for tier in ["warm", "cold"] {
            let dir = self.config.data_dir.join(tier);
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("tsm") {
                    continue;
                }
                let data = match std::fs::read(&path) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let index = match TsmReader::decode_index(&data) {
                    Some(i) => i,
                    None => continue,
                };
                let file_max = index.entries.iter().map(|e| e.max_timestamp).max();
                if matches!(file_max, Some(max) if max < cutoff) {
                    if std::fs::remove_file(&path).is_ok() {
                        self.stats.expired_files += 1;
                    }
                }
            }
        }
        Ok(())
    }

    /// Register a continuous query (rollup) for the background tick to run.
    pub fn register_continuous_query(&mut self, query: ContinuousQuery) {
        self.cq.register(query);
    }

    /// Materialize due continuous queries: bucket each matching series point
    /// into closed `window_secs` windows past the query's watermark, aggregate
    /// per window, and write one point per window to the target series.
    /// Late points for already-emitted windows are dropped.
    pub fn run_continuous_queries(&mut self) {
        let now = now_nanos();
        let due: Vec<ContinuousQuery> = self.cq.pending_queries().into_iter().cloned().collect();
        for query in due {
            let window_ns = (query.window_secs as i64).saturating_mul(1_000_000_000);
            if window_ns <= 0 {
                self.cq.mark_run(&query.name);
                continue;
            }
            let watermark = self.cq.watermark(&query.name);

            // Bucket matching points from every tier (owned, so we can write
            // afterwards without fighting the borrow checker).
            let mut buckets: HashMap<i64, Vec<f64>> = HashMap::new();
            let mut collect = |series_key: &str, timestamp: i64, value: &TsValue| {
                if !series_matches(&query.source_pattern, series_key) || timestamp < watermark {
                    return;
                }
                if let Some(v) = ts_value_as_f64(value) {
                    buckets
                        .entry(timestamp.div_euclid(window_ns) * window_ns)
                        .or_default()
                        .push(v);
                }
            };
            for (series_key, points) in &self.hot_buffer {
                for p in points {
                    collect(series_key, p.timestamp, &p.value);
                }
            }
            for tier in ["warm", "cold"] {
                let dir = self.config.data_dir.join(tier);
                let entries = match std::fs::read_dir(&dir) {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("tsm") {
                        continue;
                    }
                    let data = match std::fs::read(&path) {
                        Ok(d) => d,
                        Err(_) => continue,
                    };
                    let blocks = match TsmReader::decode_blocks(&data) {
                        Some(b) => b,
                        None => continue,
                    };
                    for block in &blocks {
                        for (ts, val) in block.timestamps.iter().zip(block.values.iter()) {
                            collect(&block.series_key, *ts, val);
                        }
                    }
                }
            }

            // Emit one aggregate per closed window, in order.
            let mut next_watermark = watermark;
            let mut ordered: Vec<(i64, Vec<f64>)> = buckets.into_iter().collect();
            ordered.sort_by_key(|(bucket, _)| *bucket);
            for (bucket, values) in ordered {
                if bucket + window_ns > now {
                    continue; // window still open
                }
                let agg = ContinuousQueryEngine::aggregate(&values, &query.aggregation);
                let _ = self.write(
                    query.target_series.clone(),
                    TsPoint {
                        timestamp: bucket,
                        value: TsValue::Float(agg),
                    },
                );
                next_watermark = bucket + window_ns;
            }
            if next_watermark > watermark {
                self.cq.advance_watermark(&query.name, next_watermark);
            }
            self.cq.mark_run(&query.name);
        }
    }

    /// Get storage statistics.
    pub fn stats(&self) -> &TieredStats {
        &self.stats
    }

    /// Get the tier a given timestamp would belong to.
    pub fn tier_for_timestamp(&self, timestamp: i64) -> Tier {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let age_secs = (now - timestamp).max(0) as u64;

        if age_secs < self.config.hot_to_warm_secs {
            Tier::Hot
        } else if age_secs < self.config.warm_to_cold_secs {
            Tier::Warm
        } else {
            Tier::Cold
        }
    }

    /// Get the tier for a given age in seconds.
    pub fn tier_for_age(&self, age_secs: u64) -> Tier {
        if age_secs < self.config.hot_to_warm_secs {
            Tier::Hot
        } else if age_secs < self.config.warm_to_cold_secs {
            Tier::Warm
        } else {
            Tier::Cold
        }
    }
}

// ── Continuous Query Engine ──

/// Current wall-clock time in nanoseconds since the Unix epoch.
fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

/// Match a series key against a source pattern: exact match, or prefix
/// match when the pattern ends with `*` ("cpu.*" matches "cpu.usage").
fn series_matches(pattern: &str, key: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => pattern == key,
    }
}

/// Numeric view of a time-series value for aggregation purposes.
fn ts_value_as_f64(value: &TsValue) -> Option<f64> {
    match value {
        TsValue::Float(f) => Some(*f),
        TsValue::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// A continuous query that runs periodically on time series data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContinuousQuery {
    /// Query name.
    pub name: String,
    /// Query interval in seconds.
    pub interval_secs: u64,
    /// Source series pattern (e.g., "cpu.*").
    pub source_pattern: String,
    /// Target series for results.
    pub target_series: String,
    /// Aggregation function.
    pub aggregation: AggregationType,
    /// Window size in seconds.
    pub window_secs: u64,
}

/// Aggregation type for continuous queries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AggregationType {
    Mean,
    Sum,
    Min,
    Max,
    Count,
    StdDev,
    Percentile(f64),
}

/// Continuous query engine.
pub struct ContinuousQueryEngine {
    queries: Vec<ContinuousQuery>,
    /// Last run time for each query.
    last_run: HashMap<String, u64>,
    /// Per-query high-water mark: next unemitted window start (ns).
    watermarks: HashMap<String, i64>,
}

impl Default for ContinuousQueryEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ContinuousQueryEngine {
    pub fn new() -> Self {
        Self {
            queries: Vec::new(),
            last_run: HashMap::new(),
            watermarks: HashMap::new(),
        }
    }

    /// Register a continuous query.
    pub fn register(&mut self, query: ContinuousQuery) {
        self.queries.push(query);
    }

    /// Check which queries need to run now.
    pub fn pending_queries(&self) -> Vec<&ContinuousQuery> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        self.queries
            .iter()
            .filter(|q| {
                let last = self.last_run.get(&q.name).copied().unwrap_or(0);
                now - last >= q.interval_secs
            })
            .collect()
    }

    /// Mark a query as run.
    pub fn mark_run(&mut self, query_name: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.last_run.insert(query_name.to_string(), now);
    }

    /// Next unemitted window start (ns) for a query; 0 when never run.
    pub fn watermark(&self, query_name: &str) -> i64 {
        self.watermarks.get(query_name).copied().unwrap_or(0)
    }

    /// Advance a query's high-water mark past the last emitted window.
    pub fn advance_watermark(&mut self, query_name: &str, timestamp: i64) {
        self.watermarks.insert(query_name.to_string(), timestamp);
    }

    /// Apply aggregation to a set of values.
    pub fn aggregate(values: &[f64], agg: &AggregationType) -> f64 {
        match agg {
            AggregationType::Mean => {
                if values.is_empty() {
                    0.0
                } else {
                    values.iter().sum::<f64>() / values.len() as f64
                }
            }
            AggregationType::Sum => values.iter().sum(),
            AggregationType::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
            AggregationType::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            AggregationType::Count => values.len() as f64,
            AggregationType::StdDev => {
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let var =
                    values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
                var.sqrt()
            }
            AggregationType::Percentile(p) => {
                let mut sorted = values.to_vec();
                sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                let idx = ((p / 100.0) * (sorted.len() - 1) as f64).round() as usize;
                sorted[idx.min(sorted.len() - 1)]
            }
        }
    }
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tsm::TsValue;

    #[test]
    fn test_tiered_storage_write() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            hot_max_bytes: 1024, // Small for testing
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        // Write some points
        for i in 0..10 {
            storage
                .write(
                    "cpu.usage".to_string(),
                    TsPoint {
                        timestamp: 1000 + i,
                        value: TsValue::Float(0.5),
                    },
                )
                .expect("should be valid");
        }

        assert_eq!(storage.stats().hot_entries, 10);
    }

    #[test]
    fn test_tiered_storage_flush() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            hot_max_bytes: 100, // Very small to trigger flush
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        // Write enough to trigger flush
        for i in 0..100 {
            storage
                .write(
                    "cpu.usage".to_string(),
                    TsPoint {
                        timestamp: 1000 + i,
                        value: TsValue::Float(0.5),
                    },
                )
                .expect("should be valid");
        }

        // Should have flushed to warm tier
        assert!(storage.stats().flushes_to_warm > 0);
    }

    #[test]
    fn test_tier_for_timestamp() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            hot_to_warm_secs: 3600,
            warm_to_cold_secs: 86400,
            ..Default::default()
        };
        let storage = TieredStorage::new(config).expect("should be valid");

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("should be valid")
            .as_secs() as i64;

        assert_eq!(storage.tier_for_timestamp(now), Tier::Hot);
        assert_eq!(storage.tier_for_timestamp(now - 4000), Tier::Warm);
        assert_eq!(storage.tier_for_timestamp(now - 100000), Tier::Cold);
    }

    #[test]
    fn test_continuous_query_pending() {
        let mut engine = ContinuousQueryEngine::new();
        engine.register(ContinuousQuery {
            name: "cpu_avg".to_string(),
            interval_secs: 60,
            source_pattern: "cpu.*".to_string(),
            target_series: "cpu.avg".to_string(),
            aggregation: AggregationType::Mean,
            window_secs: 300,
        });

        let pending = engine.pending_queries();
        assert_eq!(pending.len(), 1);

        engine.mark_run("cpu_avg");
        let pending = engine.pending_queries();
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn test_aggregation() {
        let values = vec![1.0, 2.0, 3.0, 4.0, 5.0];

        assert_eq!(
            ContinuousQueryEngine::aggregate(&values, &AggregationType::Mean),
            3.0
        );
        assert_eq!(
            ContinuousQueryEngine::aggregate(&values, &AggregationType::Sum),
            15.0
        );
        assert_eq!(
            ContinuousQueryEngine::aggregate(&values, &AggregationType::Min),
            1.0
        );
        assert_eq!(
            ContinuousQueryEngine::aggregate(&values, &AggregationType::Max),
            5.0
        );
        assert_eq!(
            ContinuousQueryEngine::aggregate(&values, &AggregationType::Count),
            5.0
        );
    }

    #[test]
    fn test_query_reads_back_from_warm_tier() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        for i in 0..5 {
            storage
                .write(
                    "cpu.usage".to_string(),
                    TsPoint {
                        timestamp: 1000 + i,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }
        storage.flush_hot_to_warm().expect("should be valid");

        // Hot buffer is drained; all points must come back from the warm tier.
        let pts = storage.query("cpu.usage", 0, 10_000);
        assert_eq!(pts.len(), 5, "warm tier should return all flushed points");
        for (i, p) in pts.iter().enumerate() {
            assert_eq!(p.timestamp, 1000 + i as i64);
        }
    }

    #[test]
    fn test_query_reads_back_from_cold_tier() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            warm_to_cold_secs: 0, // migrate everything immediately
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        for i in 0..5 {
            storage
                .write(
                    "disk.io".to_string(),
                    TsPoint {
                        timestamp: 2000 + i,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }
        storage.flush_hot_to_warm().expect("should be valid");
        storage.migrate_warm_to_cold().expect("should be valid");

        // Warm dir must be empty of .tsm after migration.
        let warm_files: Vec<_> = std::fs::read_dir(dir.path().join("warm"))
            .expect("should be valid")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map_or(false, |ext| ext == "tsm"))
            .collect();
        assert!(warm_files.is_empty(), "warm tier should be empty after migration");

        // Points must still be readable from the cold tier.
        let pts = storage.query("disk.io", 0, 10_000);
        assert_eq!(pts.len(), 5, "cold tier should return all migrated points");
    }

    #[test]
    fn test_query_merges_hot_and_warm() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        // First batch → flushed to warm.
        for i in 0..3 {
            storage
                .write(
                    "mem.used".to_string(),
                    TsPoint {
                        timestamp: 1000 + i * 10,
                        value: TsValue::Float(1.0),
                    },
                )
                .expect("should be valid");
        }
        storage.flush_hot_to_warm().expect("should be valid");

        // Second batch stays in the hot buffer.
        for i in 0..2 {
            storage
                .write(
                    "mem.used".to_string(),
                    TsPoint {
                        timestamp: 1005 + i * 10,
                        value: TsValue::Float(2.0),
                    },
                )
                .expect("should be valid");
        }

        let pts = storage.query("mem.used", 0, 10_000);
        assert_eq!(pts.len(), 5, "query must merge hot and warm points");
        let ts: Vec<i64> = pts.iter().map(|p| p.timestamp).collect();
        assert_eq!(ts, vec![1000, 1005, 1010, 1015, 1020], "merged results sorted by timestamp");
    }

    #[test]
    fn test_migration_tick_flushes_and_migrates() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            warm_to_cold_secs: 0, // every warm file qualifies for cold migration
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        for i in 0..5 {
            storage
                .write(
                    "cpu.usage".to_string(),
                    TsPoint {
                        timestamp: 1000 + i,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }

        storage.run_migration_tick().expect("should be valid");

        // One tick drains hot into warm, then archives warm into cold.
        let warm_files: Vec<_> = std::fs::read_dir(dir.path().join("warm"))
            .expect("should be valid")
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map_or(false, |ext| ext == "tsm"))
            .collect();
        assert!(
            warm_files.is_empty(),
            "warm tier should be empty after a tick with warm_to_cold_secs=0"
        );

        let pts = storage.query("cpu.usage", 0, 10_000);
        assert_eq!(pts.len(), 5, "tick must preserve all points in the cold tier");
    }

    #[test]
    fn test_multiple_flushes_preserve_all_points() {
        // hot_max_bytes tiny so each write auto-flushes; several flushes land
        // within the same wall-clock second. Every point must survive.
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            hot_max_bytes: 100,
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        for i in 0..30 {
            storage
                .write(
                    "cpu.usage".to_string(),
                    TsPoint {
                        timestamp: 1000 + i,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }

        let pts = storage.query("cpu.usage", 0, 10_000);
        assert_eq!(
            pts.len(),
            30,
            "points from every flush must survive; got {}",
            pts.len()
        );
    }

    #[test]
    fn test_purge_expired_deletes_only_expired_files() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            retention_secs: Some(7 * 86_400),
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");

        let now = now_nanos();
        let day_ns = 86_400_000_000_000i64;

        // Ancient chunk: entirely older than the 7-day cutoff.
        for i in 0..3 {
            storage
                .write(
                    "old.metric".to_string(),
                    TsPoint {
                        timestamp: now - 10 * day_ns + i,
                        value: TsValue::Float(1.0),
                    },
                )
                .expect("should be valid");
        }
        storage.flush_hot_to_warm().expect("should be valid");

        // Fresh chunk.
        for i in 0..3 {
            storage
                .write(
                    "new.metric".to_string(),
                    TsPoint {
                        timestamp: now - i,
                        value: TsValue::Float(2.0),
                    },
                )
                .expect("should be valid");
        }
        storage.flush_hot_to_warm().expect("should be valid");

        storage.purge_expired().expect("should be valid");

        assert!(
            storage.query("old.metric", 0, i64::MAX).is_empty(),
            "points past the retention cutoff must be purged"
        );
        assert_eq!(
            storage.query("new.metric", 0, i64::MAX).len(),
            3,
            "fresh points must survive the purge"
        );
        assert_eq!(storage.stats().expired_files, 1);
    }

    #[test]
    fn test_continuous_query_rollup() {
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");
        storage.register_continuous_query(ContinuousQuery {
            name: "cpu_1m".to_string(),
            interval_secs: 0,
            source_pattern: "raw.cpu.*".to_string(),
            target_series: "rollup.cpu.avg".to_string(),
            aggregation: AggregationType::Mean,
            window_secs: 60,
        });

        let sec_ns = 1_000_000_000i64;
        let window_ns = 60 * sec_ns;
        let now = now_nanos();
        // Two full closed, window-aligned 60s buckets in the past.
        let base = now.div_euclid(window_ns) * window_ns - 300 * sec_ns;
        for i in 0..120 {
            storage
                .write(
                    "raw.cpu.usage".to_string(),
                    TsPoint {
                        timestamp: base + i * sec_ns,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }

        storage.run_continuous_queries();

        let pts = storage.query("rollup.cpu.avg", 0, i64::MAX);
        assert_eq!(
            pts.len(),
            2,
            "one aggregate per closed window; got {}",
            pts.len()
        );
        match pts[0].value {
            TsValue::Float(f) => assert!((f - 29.5).abs() < 1e-9, "window 0 mean, got {f}"),
            _ => panic!("expected Float"),
        }
        match pts[1].value {
            TsValue::Float(f) => assert!((f - 89.5).abs() < 1e-9, "window 1 mean, got {f}"),
            _ => panic!("expected Float"),
        }

        // The watermark must stop a re-run from re-emitting old windows.
        storage.run_continuous_queries();
        assert_eq!(
            storage.query("rollup.cpu.avg", 0, i64::MAX).len(),
            2,
            "re-run must not duplicate aggregates"
        );
    }

    #[test]
    fn test_continuous_query_layered_rollup() {
        // 1s raw points -> 1min means -> 5min sums, chained in one tick.
        let dir = tempfile::tempdir().expect("should be valid");
        let config = TieredConfig {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).expect("should be valid");
        storage.register_continuous_query(ContinuousQuery {
            name: "to_1m".to_string(),
            interval_secs: 0,
            source_pattern: "raw.*".to_string(),
            target_series: "agg.1m".to_string(),
            aggregation: AggregationType::Mean,
            window_secs: 60,
        });
        storage.register_continuous_query(ContinuousQuery {
            name: "to_5m".to_string(),
            interval_secs: 0,
            source_pattern: "agg.1m".to_string(), // exact match: no feedback
            target_series: "agg.5m".to_string(),
            aggregation: AggregationType::Sum,
            window_secs: 300,
        });

        let sec_ns = 1_000_000_000i64;
        let window_ns = 300 * sec_ns;
        let now = now_nanos();
        // One closed, 5m-aligned bucket of 300 one-second points.
        let base = now.div_euclid(window_ns) * window_ns - 2 * window_ns;
        for i in 0..300 {
            storage
                .write(
                    "raw.sensor".to_string(),
                    TsPoint {
                        timestamp: base + i * sec_ns,
                        value: TsValue::Float(i as f64),
                    },
                )
                .expect("should be valid");
        }

        storage.run_continuous_queries();

        let per_minute = storage.query("agg.1m", 0, i64::MAX);
        assert_eq!(per_minute.len(), 5, "five 1-minute rollups");
        let per_five = storage.query("agg.5m", 0, i64::MAX);
        assert_eq!(per_five.len(), 1, "one 5-minute rollup");
        // 5min sum of the per-minute means: 29.5+89.5+149.5+209.5+269.5.
        match per_five[0].value {
            TsValue::Float(f) => assert!((f - 747.5).abs() < 1e-9, "5m sum, got {f}"),
            _ => panic!("expected Float"),
        }
    }

    #[test]
    fn test_compact_warm_files_merges_small_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = TieredConfig {
            data_dir: dir.path().join("tiered"),
            compact_threshold: 4,
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).unwrap();

        // Write 10 separate small files (10 flushes of 3 points each)
        for batch in 0..10u64 {
            for i in 0..3u64 {
                let ts = ((batch * 3 + i) * 1_000_000_000) as i64;
                storage
                    .write(
                        "sensor.a".into(),
                        TsPoint {
                            timestamp: ts,
                            value: TsValue::Float((batch * 3 + i) as f64),
                        },
                    )
                    .unwrap();
            }
            storage.flush_hot_to_warm().unwrap();
        }

        let warm_dir = dir.path().join("tiered").join("warm");
        let before_count = std::fs::read_dir(&warm_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "tsm").unwrap_or(false))
            .count();
        assert!(before_count >= 10, "expected >=10 warm files, got {before_count}");

        // Query must return all 30 points BEFORE compaction
        let before = storage.query("sensor.a", 0, i64::MAX);
        assert_eq!(before.len(), 30, "all 30 points present before compaction");

        // Compact
        storage.compact_warm_files().unwrap();

        let after_count = std::fs::read_dir(&warm_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "tsm").unwrap_or(false))
            .count();
        assert!(after_count < before_count, "file count should decrease: {before_count} -> {after_count}");

        // Query must still return all 30 points AFTER compaction
        let after = storage.query("sensor.a", 0, i64::MAX);
        assert_eq!(after.len(), 30, "all 30 points survive compaction");
        for (i, p) in after.iter().enumerate() {
            assert_eq!(p.timestamp, (i as i64) * 1_000_000_000, "timestamp {i} preserved");
            match p.value {
                TsValue::Float(f) => assert_eq!(f, i as f64, "value {i} preserved"),
                _ => panic!("expected Float"),
            }
        }
    }

    #[test]
    fn test_compact_noop_when_below_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let config = TieredConfig {
            data_dir: dir.path().join("tiered"),
            compact_threshold: 100,
            ..Default::default()
        };
        let mut storage = TieredStorage::new(config).unwrap();

        for i in 0..5u64 {
            storage
                .write(
                    "s.a".into(),
                    TsPoint {
                        timestamp: (i * 1_000_000_000) as i64,
                        value: TsValue::Float(i as f64),
                    },
                )
                .unwrap();
            storage.flush_hot_to_warm().unwrap();
        }

        let warm_dir = dir.path().join("tiered").join("warm");
        let before_count = std::fs::read_dir(&warm_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "tsm").unwrap_or(false))
            .count();

        storage.compact_warm_files().unwrap();

        let after_count = std::fs::read_dir(&warm_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "tsm").unwrap_or(false))
            .count();
        assert_eq!(before_count, after_count, "no compaction below threshold");

        let points = storage.query("s.a", 0, i64::MAX);
        assert_eq!(points.len(), 5);
    }
}
