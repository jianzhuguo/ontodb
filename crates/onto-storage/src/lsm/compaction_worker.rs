// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Background compaction worker.
//!
//! Runs compaction in a separate thread to avoid blocking the write path.
//! The main engine sends flush notifications; the worker decides when and
//! how to compact, performs the I/O-heavy merge, and reports results back.
//!
//! Design:
//! - `levels` metadata is shared via `Arc<Mutex<Vec<Vec<SsTableInfo>>>>`
//! - The worker holds a reference to the shared levels
//! - The worker owns its own SSTable handles for reading during compaction
//! - The main engine adds flush results to levels[0] under the lock
//! - The worker acquires the lock briefly to read metadata and write results

use crate::lsm::sstable::{sst_file_name, SsTable, SsTableBuilder};
use crate::options::StorageOptions;
use onto_core::{Entry, EntryKind, Result, SeqNo};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Hard cap on compressed input bytes pulled into one merge. Keeps open-SST
/// handles, builder buffers and merge working set inside a predictable
/// envelope — a 20-SST / 24M-entry grab was an OOM source under load.
pub(crate) const MAX_MERGE_INPUT_BYTES: u64 = 256 * 1024 * 1024;
/// Hard cap on SST files opened by one merge (source + next-level overlap).
pub(crate) const MAX_SSTABLES_PER_MERGE: usize = 8;
/// Hard ceiling on one in-progress output SST's in-memory residency
/// (stored blocks + block being assembled). The raw-size cut targets assume
/// ~3-4x zstd compression; on raw fallback the builder holds raw bytes and
/// those estimates run 3-4x short, so residency is the only unit that
/// actually bounds memory pressure (a tight zstd workspace that fails its
/// reservation is what turns into heap writes).
pub(crate) const BUILDER_RESIDENT_CAP: usize = 256 * 1024 * 1024;

/// Metadata about an SSTable file, kept in memory.
#[derive(Clone, Debug)]
pub struct SsTableInfo {
    /// File path.
    pub path: PathBuf,
    /// Approximate size in bytes.
    pub size: u64,
    /// Min key in this SSTable.
    pub min_key: Vec<u8>,
    /// Max key in this SSTable.
    pub max_key: Vec<u8>,
    /// Newest sequence number in the file. Levels stay sorted oldest-first
    /// by this value (see `load_sstables`); peers' files adopted by
    /// `discover_new_ssts` slot in by it.
    pub max_seq: SeqNo,
}

/// Retire a compacted-away SSTable: rename it aside to `*.dead` instead of
/// deleting, so a peer process's open file handle keeps reading it (observed
/// as `flush must succeed: NotFound` / engine-open races on shared data dirs).
/// `LsmEngine::cleanup_tmp_files` GC's `.dead` files after a staleness
/// window. A second retire of the same file — two processes compacting the
/// same inputs — hits ENOENT and is tolerated: the file is already aside.
fn retire_sst(path: &Path) {
    let dead = path.with_extension("dead");
    match fs::rename(path, &dead) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!("retire rename failed for {:?}: {} (deleting)", path, e);
            let _ = fs::remove_file(path);
        }
    }
}

/// Messages sent from the engine to the compaction worker.
pub enum CompactionMsg {
    /// A new SSTable was flushed to the given level.
    Flushed { level: usize },
    /// Perform all pending compaction and signal completion.
    FlushAndNotify,
    /// Shut down the worker.
    Shutdown,
}

/// Notifications sent from the compaction worker back to the engine.
pub enum CompactionNotification {
    /// Compaction completed. The engine should evict these SSTable paths from its cache.
    Compacted { evicted_paths: Vec<PathBuf> },
    /// All pending compaction work is done (response to FlushAndNotify).
    FlushDone,
}

/// Background compaction worker.
pub struct CompactionWorker {
    /// Shared level metadata (same data the main engine uses for reads).
    levels: Arc<Mutex<Vec<Vec<SsTableInfo>>>>,
    /// Engine configuration.
    options: StorageOptions,
    /// SSTable file ID counter (shared with engine).
    sst_counter: Arc<AtomicU64>,
    /// Channel receiver for messages from the engine.
    receiver: mpsc::Receiver<CompactionMsg>,
    /// Channel sender for notifications back to the engine.
    notif_sender: Option<mpsc::Sender<CompactionNotification>>,
    /// Cache of opened SSTable handles for reading during compaction.
    sst_cache: HashMap<PathBuf, SsTable>,
    /// Engine-side SSTable handle cache (shared with `LsmEngine`). Retired
    /// inputs must be removed here synchronously — dropping the engine's
    /// `Arc<SsTable>` closes the file handle, which is what actually releases
    /// disk space when the `.dead` name is unlinked later. The async
    /// notification channel alone never got consumed (its fast-path gate was
    /// never armed), pinning merged-away files as delete-pending until the
    /// process exited — 16.5 GB observed in production.
    engine_cache: Arc<Mutex<HashMap<PathBuf, Arc<SsTable>>>>,
    /// Skip compaction until this instant (backoff after merge timeout).
    cooldown_until: Option<std::time::Instant>,
    /// Last successful L6 self-merge, used to rate-limit rewrites.
    last_l6_merge: Option<std::time::Instant>,
    /// Last time each level was compacted. Drives a starvation boost so a
    /// permanently-busy deepest level cannot lock mid-levels (L1 sat at
    /// score 9.9 for 15+ min while L6 held 10.8 and won every round).
    last_compact: Vec<Option<std::time::Instant>>,
    /// Last memtable flush, used to defer L6 rewrites during write peaks.
    last_flush_at: Option<std::time::Instant>,
    /// Consecutive no-win self-merge discards per level.
    no_win_streak: Vec<u32>,
    /// Skip compaction at this level until this instant after a no-win
    /// discard 鈥攖he file-count trigger re-fires ~16s later otherwise and
    /// each retry burns ~10min of CPU for zero progress.
    no_win_until: Vec<Option<std::time::Instant>>,
    /// Shared write-backpressure signal: `max_level_score * 100`. The engine
    /// reads this on the write path and sleeps when compaction is behind.
    debt: Arc<AtomicU64>,
    /// Shared with the engine: false until the background index+vector
    /// rebuild thread finishes. Gates proactive compaction while
    /// `options.defer_compaction_until_rebuild_done` is set.
    index_rebuild_done: Arc<AtomicBool>,
}

impl CompactionWorker {
    /// Spawns the compaction worker in a background thread.
    ///
    /// Returns:
    /// - The shared levels (Arc<Mutex>) for the engine to use
    /// - A sender to communicate with the worker
    /// - A notification receiver for compaction results (cache invalidation)
    /// - The join handle for the worker thread
    pub fn spawn(
        options: StorageOptions,
        initial_levels: Vec<Vec<SsTableInfo>>,
        sst_counter: Arc<AtomicU64>,
        index_rebuild_done: Arc<AtomicBool>,
        engine_sst_cache: Arc<Mutex<HashMap<PathBuf, Arc<SsTable>>>>,
    ) -> (
        Arc<Mutex<Vec<Vec<SsTableInfo>>>>,
        mpsc::Sender<CompactionMsg>,
        mpsc::Receiver<CompactionNotification>,
        JoinHandle<()>,
        Arc<AtomicU64>,
    ) {
        let initial_levels_len = initial_levels.len();
        let levels = Arc::new(Mutex::new(initial_levels));
        let levels_clone = levels.clone();
        let debt = Arc::new(AtomicU64::new(0));
        let debt_clone = debt.clone();
        let (sender, receiver) = mpsc::channel();
        let (notif_sender, notif_receiver) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("compaction-worker".into())
            .stack_size(32 * 1024 * 1024) // 32MB stack for large sort operations
            .spawn(move || {
                let mut worker = Self {
                    levels: levels_clone,
                    options,
                    sst_counter,
                    receiver,
                    notif_sender: Some(notif_sender),
                    sst_cache: HashMap::new(),
                    engine_cache: engine_sst_cache,
                    cooldown_until: None,
                    last_l6_merge: None,
                    last_flush_at: None,
                    no_win_streak: vec![0; initial_levels_len],
                    no_win_until: vec![None; initial_levels_len],
                    last_compact: vec![None; initial_levels_len],
                    debt: debt_clone,
                    index_rebuild_done,
                };
                worker.run();
            })
            .expect("failed to spawn compaction worker thread");

        (levels, sender, notif_receiver, handle, debt)
    }

    /// Adopts SSTs published by peer processes sharing the data dir (their
    /// flushes/compactions are invisible to our open-time `load_sstables`
    /// snapshot) and drops level entries whose files a peer retired.
    fn discover_new_ssts(&mut self) {
        let (known, on_disk): (std::collections::HashSet<PathBuf>, std::collections::HashSet<PathBuf>) = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let known = levels.iter().flatten().map(|e| e.path.clone()).collect();
            let mut on_disk = std::collections::HashSet::new();
            if let Ok(entries) = fs::read_dir(&self.options.data_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().map_or(false, |ext| ext == "sst") {
                        on_disk.insert(path);
                    }
                }
            }
            (known, on_disk)
        };

        let mut adopted: Vec<(usize, SsTableInfo)> = Vec::new();
        for path in on_disk.difference(&known) {
            let fname = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let level = fname
                .strip_prefix('L')
                .and_then(|s| s.split('_').next())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let Ok(sst) = SsTable::open(path) else { continue };
            let Ok(meta) = fs::metadata(path) else { continue };
            let info = SsTableInfo {
                path: path.clone(),
                size: meta.len(),
                min_key: sst.first_key().unwrap_or_default(),
                max_key: sst.max_key().to_vec(),
                max_seq: sst.max_seq_no(),
            };
            if level < self.levels.lock().unwrap_or_else(|e| e.into_inner()).len() {
                adopted.push((level, info));
            }
        }
        let vanished: Vec<PathBuf> = known.difference(&on_disk).cloned().collect();
        if adopted.is_empty() && vanished.is_empty() {
            return;
        }
        {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            for (level, info) in adopted {
                levels[level].push(info);
            }
            // Keep each level sorted oldest-first (same invariant as
            // load_sstables): read order is first-seen-wins over rev().
            for l in levels.iter_mut() {
                l.sort_by_key(|e| e.max_seq);
            }
        }
        for p in &vanished {
            self.sst_cache.remove(p);
        }
        self.notify_evicted(vanished);
    }

    /// Main loop: waits for messages and performs compaction when needed.
    fn run(&mut self) {
        // Periodic compaction check: even without flush messages, check every
        // 60s if any level needs compaction. This is essential when the
        // memtable is large (256MB+) — flushes are rare, and without a
        // periodic trigger the SST backlog never gets compacted.
        let mut idle_ticks: u64 = 0;
        let mut discover_ticks: u64 = 0;
        let mut stale_gc_ticks: u64 = 0;
        let periodic_interval: u64 = 600; // 600 × 100ms = 60s
        loop {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(CompactionMsg::Flushed { level: _ }) => {
                    idle_ticks = 0;
                    self.last_flush_at = Some(std::time::Instant::now());
                    if let Err(e) = self.try_compact() {
                        tracing::error!("Background compaction failed: {}", e);
                    }
                }
                Ok(CompactionMsg::FlushAndNotify) => {
                    idle_ticks = 0;
                    // Perform all pending compaction (includes small file merge)
                    if let Err(e) = self.try_compact() {
                        tracing::error!("Background compaction failed: {}", e);
                    }
                    // Keep compacting until no more is needed — but cap the
                    // number of consecutive passes to avoid memory buildup.
                    // Each merge holds SST input in memory; running N passes
                    // back-to-back can OOM before the allocator reclaims.
                    const MAX_CONSECUTIVE_COMPACTIONS: u32 = 6;
                    const PASS_COOLDOWN_MS: u64 = 200;
                    let mut consecutive: u32 = 0;
                    loop {
                        let (score, excessive) = {
                            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                            if levels.len() < 2 {
                                break;
                            }
                            let mut best = 0.0f64;
                            let mut excessive = false;
                            for (_i, level) in levels.iter().enumerate().skip(1) {
                                if level.len() > 1000 {
                                    excessive = true;
                                }
                            }
                            for level in 0..levels.len() {
                                let s = self.compaction_score(&levels, level);
                                if s > best {
                                    best = s;
                                }
                            }
                            (best, excessive)
                        };
                        // If levels have too many small files, let merge_small_files
                        // handle it across multiple ticks instead of spinning here
                        if excessive {
                            break;
                        }
                        if score <= 1.0 {
                            break;
                        }
                        if consecutive >= MAX_CONSECUTIVE_COMPACTIONS {
                            tracing::debug!(
                                "FlushAndNotify: reached {} consecutive compactions, yielding",
                                consecutive
                            );
                            break;
                        }
                        if let Err(e) = self.try_compact() {
                            tracing::error!("Background compaction failed: {}", e);
                            break;
                        }
                        consecutive += 1;
                        // Brief pause between passes to let the allocator reclaim.
                        thread::sleep(Duration::from_millis(PASS_COOLDOWN_MS));
                    }
                    // Signal completion
                    if let Some(ref sender) = self.notif_sender {
                        let _ = sender.send(CompactionNotification::FlushDone);
                    }
                }
                Ok(CompactionMsg::Shutdown) => {
                    tracing::info!("Compaction worker shutting down");
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    idle_ticks += 1;
                    discover_ticks += 1;
                    stale_gc_ticks += 1;
                    // Adopt peer-published / drop peer-retired SSTs ~5s so
                    // concurrent engines converge on one shared file set.
                    if discover_ticks >= 50 {
                        discover_ticks = 0;
                        self.discover_new_ssts();
                    }
                    // GC retired `.dead` SSTs and stale `.tmp` files every 60s.
                    // Without this, heavy merge churn piles up dead files until
                    // the next restart (11 GB / 72 files observed in production).
                    if stale_gc_ticks >= 600 {
                        stale_gc_ticks = 0;
                        if let Err(e) =
                            crate::engine::LsmEngine::cleanup_tmp_files(&self.options.data_dir)
                        {
                            tracing::warn!("stale-file GC failed: {}", e);
                        }
                    }
                    // Poll faster while any level is critically crowded so a
                    // deep backlog drains in minutes, not one batch per minute.
                    let critical = {
                        let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                        levels.iter().any(|l| l.len() > 200)
                    };
                    let interval = if critical {
                        periodic_interval / 4
                    } else {
                        periodic_interval
                    };
                    if idle_ticks >= interval {
                        idle_ticks = 0;
                        if let Err(e) = self.try_compact() {
                            tracing::error!("Background compaction failed: {}", e);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break;
                }
            }
        }
    }

    /// Tells the engine to drop `sst_cache` entries for paths this worker
    /// deleted. Without this the engine keeps stale `Arc<SsTable>` handles
    /// for files that are already gone from disk and from `levels`.
    fn notify_evicted(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        // Drop the engine's `Arc<SsTable>` handles NOW. This closes the file
        // handles so the later `.dead` unlink releases space immediately
        // instead of leaving delete-pending files held until process exit.
        {
            let mut cache = self.engine_cache.lock().unwrap_or_else(|e| e.into_inner());
            for p in &paths {
                cache.remove(p);
            }
        }
        if let Some(ref sender) = self.notif_sender {
            let _ = sender.send(CompactionNotification::Compacted {
                evicted_paths: paths,
            });
        }
    }

    /// Checks all levels and performs compaction on the most urgent one.
    fn try_compact(&mut self) -> Result<()> {
        // Respect cooldown after a timed-out merge — prevents immediately
        // re-attempting the same oversized compaction.
        if let Some(until) = self.cooldown_until {
            if std::time::Instant::now() < until {
                return Ok(());
            }
            self.cooldown_until = None;
        }

        // Startup quiet: the background index+vector rebuild scans the whole
        // keyspace for tens of minutes. Proactive merges (small-file,
        // file-count trigger, score selection incl. last-level rewrites)
        // competed with that scan — observed 2026-10-29: three L5 self-merge
        // rounds of 10-20min each, every one ending in a no-win discard,
        // stacked on top of the rebuild. Hold all proactive work until the
        // rebuild is done, with an L0 emergency valve so a write burst cannot
        // stall behind an ever-growing L0.
        if self.options.defer_compaction_until_rebuild_done
            && !self.index_rebuild_done.load(Ordering::Relaxed)
        {
            let l0_files = {
                let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                levels.first().map(|l| l.len()).unwrap_or(0)
            };
            // 2× the file-count trigger: only real write pressure gets through.
            const L0_EMERGENCY: usize = 100;
            if l0_files > L0_EMERGENCY {
                tracing::info!(
                    "Startup quiet: L0 emergency ({} files) — compacting despite rebuild in progress",
                    l0_files
                );
                self.merge_self_batch_at(0)?;
                self.compact_level(0)?;
            }
            return Ok(());
        }

        // Run small file merge FIRST — this reduces file count before normal
        // compaction, preventing OOM when normal compaction tries to open
        // thousands of tiny overlapping SSTables.
        if let Err(e) = self.merge_small_files() {
            tracing::warn!("Small file merge failed (non-fatal): {}", e);
        }

        // Cooldown: pause between compaction passes to let the allocator reclaim.
        // Without this, back-to-back merges can accumulate memory faster than
        // the OS returns it, causing OOM even with smaller batch sizes.
        thread::sleep(Duration::from_millis(100));

        // Check if any level has too many files — if so, skip normal compaction
        // and let merge_small_files reduce the count over multiple ticks.
        const MAX_FILES_PER_LEVEL: usize = 1000;
        let excessive_files = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            levels
                .iter()
                .enumerate()
                .any(|(i, l)| i > 0 && l.len() > MAX_FILES_PER_LEVEL)
        };

        if excessive_files {
            // Skip normal compaction; merge_small_files will handle it
            return Ok(());
        }

        // ── File-count hard trigger (B) ──────────────────────────────────
        // Size-score alone can sit just under 1.0 forever (we observed L2 at
        // 0.992). When any non-deepest level exceeds FILE_COUNT_TRIGGER,
        // force one bounded merge. Deepest-level file count is driven by the
        // file-count score in `compaction_score` (see below) — it must NOT
        // return early here or L6 crowds out L0–L5 forever.
        const FILE_COUNT_TRIGGER: usize = 50;
        let crowded: Option<(usize, usize)> = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let deepest = levels.len().saturating_sub(1);
            levels
                .iter()
                .enumerate()
                .map(|(i, l)| (i, l.len()))
                .filter(|(i, n)| *n > FILE_COUNT_TRIGGER && *i != deepest)
                .filter(|(i, _)| !self.in_no_win_backoff(*i))
                .max_by_key(|(_, n)| *n)
        };
        if let Some((level, nfiles)) = crowded {
            if level == 0 {
                // L0: collapse in place first. L0 files mutually overlap
                // (memtable flushes), so L0→L1 tombstone-placement safety
                // defers almost every batch and the level never drains.
                tracing::info!(
                    "File-count trigger: L0 has {} files (> {}), self-merging batch",
                    nfiles,
                    FILE_COUNT_TRIGGER
                );
                self.merge_self_batch_at(0)?;
                self.compact_level(0)?;
                if let Some(slot) = self.last_compact.get_mut(0) {
                    *slot = Some(std::time::Instant::now());
                }
            } else {
                tracing::info!(
                    "File-count trigger: L{} has {} files (> {}), merging batch",
                    level,
                    nfiles,
                    FILE_COUNT_TRIGGER
                );
                self.compact_level(level)?;
                if let Some(slot) = self.last_compact.get_mut(level) {
                    *slot = Some(std::time::Instant::now());
                }
            }
            // Fall through to score-based selection so a crowded mid-level
            // cannot starve the rest of the tree (notably L0 and L6).
        }

        // Find the level with the highest compaction score — ALL levels,
        // including the deepest. L6 is scored by file count (see
        // `compaction_score`); executing it uses self-merge rather than
        // `compact_level` (which pushes into a non-existent next level).
        let (best_level, best_score, best_files) = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let mut best_level = None;
            let mut best_score = 0.0f64;
            let mut best_files = 0usize;

            for level in 0..levels.len() {
                if self.in_no_win_backoff(level) {
                    continue;
                }
                let score = self.compaction_score(&levels, level);
                // Starvation boost: a level that keeps losing the scheduler
                // grows its score until it gets a turn. 2× after 2 min idle.
                let idle = self
                    .last_compact
                    .get(level)
                    .and_then(|t| *t)
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(f64::INFINITY);
                let boost = 1.0 + (idle / 120.0).min(3.0);
                let boosted = score * boost;
                if boosted > best_score {
                    best_score = boosted;
                    best_level = Some(level);
                    best_files = levels[level].len();
                }
            }

            (best_level, best_score, best_files)
        };

        if let Some(level) = best_level {
            if best_score > 1.0 {
                let deepest = {
                    let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                    levels.len().saturating_sub(1)
                };
                if level == deepest {
                    if !self.in_no_win_backoff(level) && self.l6_merge_allowed(best_files) {
                        // One batch nets only -1..-2 files; against a backlog
                        // of several hundred that never converges and the
                        // score>1 trigger re-fires forever (observed: score 11
                        // at 710 files, one 4-file batch per minute). When the
                        // deepest level is critically crowded, run several
                        // consecutive bounded batches in this pass instead.
                        const CRITICAL_FILES: usize = 200;
                        let passes = if best_files > CRITICAL_FILES { 8 } else { 1 };
                        for pass in 0..passes {
                            let files_now = {
                                let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                                levels.get(deepest).map(|l| l.len()).unwrap_or(0)
                            };
                            if files_now <= 64 {
                                break;
                            }
                            tracing::info!(
                                "Background compaction: L{} self-merge pass {}/{} score={:.2} files={}",
                                level,
                                pass + 1,
                                passes,
                                best_score,
                                files_now
                            );
                            self.merge_last_level_batch()?;
                            self.last_l6_merge = Some(std::time::Instant::now());
                            if let Some(slot) = self.last_compact.get_mut(level) {
                                *slot = Some(std::time::Instant::now());
                            }
                            let files_after = {
                                let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                                levels.get(deepest).map(|l| l.len()).unwrap_or(0)
                            };
                            if files_after < files_now {
                                self.note_win(level);
                            } else {
                                // Zero net reduction 鈥攕top the pass storm and
                                // back off instead of re-burning every cycle.
                                self.note_no_win(level);
                                break;
                            }
                            if pass + 1 < passes {
                                // Let the allocator reclaim between batches.
                                thread::sleep(Duration::from_millis(200));
                                // Sweep retired `.dead` SSTs between batches:
                                // the main-loop GC only fires on idle ticks,
                                // which this multi-pass storm starves for its
                                // whole duration (24 dead / 4.2 GB accumulated
                                // over 3 passes in production before any tick
                                // could fire). `cleanup_tmp_files` keeps its
                                // 60s grace, so this only sweeps the previous
                                // batch's inputs — a few ms of directory scan.
                                if let Err(e) = crate::engine::LsmEngine::cleanup_tmp_files(
                                    &self.options.data_dir,
                                ) {
                                    tracing::warn!("stale-file GC failed: {}", e);
                                }
                            }
                        }
                    }
                } else {
                    tracing::info!(
                        "Background compaction triggered: L{} score={:.2}",
                        level,
                        best_score
                    );
                    self.compact_level(level)?;
                    if let Some(slot) = self.last_compact.get_mut(level) {
                        *slot = Some(std::time::Instant::now());
                    }
                }
            }
        }

        self.publish_debt();
        Ok(())
    }

    /// Deepest-level rewrite is expensive (full read + compress + write of
    /// large SSTs) and has been a crash hotspot. Gate it on:
    /// - a minimum interval between rewrites,
    /// - write-peak deferral (recent memtable flush),
    /// - override when the level is critically crowded.
    fn l6_merge_allowed(&self, nfiles: usize) -> bool {
        const CRITICAL_FILES: usize = 200;
        const MIN_INTERVAL: Duration = Duration::from_secs(30);
        const WRITE_PEAK_QUIET: Duration = Duration::from_secs(5);

        if nfiles > CRITICAL_FILES {
            return true;
        }
        if let Some(t) = self.last_l6_merge {
            if t.elapsed() < MIN_INTERVAL {
                return false;
            }
        }
        if let Some(t) = self.last_flush_at {
            if t.elapsed() < WRITE_PEAK_QUIET {
                return false;
            }
        }
        true
    }

    /// True while a no-win backoff is active for `level`.
    fn in_no_win_backoff(&self, level: usize) -> bool {
        self.no_win_until
            .get(level)
            .and_then(|t| *t)
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// Record a no-win self-merge discard: exponential backoff (60s base,
    /// 2x per consecutive discard, capped at 15min).
    fn note_no_win(&mut self, level: usize) {
        if let Some(slot) = self.no_win_streak.get_mut(level) {
            *slot = slot.saturating_add(1);
            let streak = *slot;
            let delay_secs = (60u64 << (streak - 1).min(4)).min(900);
            if let Some(until) = self.no_win_until.get_mut(level) {
                *until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(delay_secs));
            }
            tracing::info!(
                level,
                streak,
                backoff_secs = delay_secs,
                "self-merge no-win: arming backoff"
            );
        }
    }

    /// Clear the no-win backoff after a merge that made progress.
    fn note_win(&mut self, level: usize) {
        if let Some(slot) = self.no_win_streak.get_mut(level) {
            *slot = 0;
        }
        if let Some(until) = self.no_win_until.get_mut(level) {
            *until = None;
        }
    }

    /// Computes compaction urgency score for a level.
    ///
    /// Two independent signals, take the dominant one:
    /// - **size** vs theoretical target (`memtable * size_ratio^n`). Misses
    ///   crowding on a huge last level and sits in deadzones (L2 @ 0.992).
    /// - **file count** vs per-level watermark. Directly tracks read/iterator
    ///   amp and is what production actually feels.
    ///
    /// Score > 1.0 means "should compact now".
    fn compaction_score(&self, levels: &[Vec<SsTableInfo>], level: usize) -> f64 {
        let file_count = levels[level].len();
        if file_count == 0 {
            return 0.0;
        }
        let deepest = levels.len().saturating_sub(1);

        // Per-level healthy file-count watermarks.
        let target_files: f64 = if level == 0 {
            8.0
        } else if level == deepest {
            64.0
        } else {
            32.0
        };
        let file_score = if file_count as f64 > target_files {
            1.0 + (file_count as f64 - target_files) / target_files
        } else {
            // Soft pressure: half credit at half watermark.
            file_count as f64 / (target_files * 2.0)
        };

        // Size signal. Deepest level target is intentionally huge, so size
        // never fires there — file_score is the real driver.
        let size: u64 = levels[level].iter().map(|s| s.size).sum();
        let target = self.target_level_size(level);
        let size_score = if target == 0 {
            0.0
        } else {
            size as f64 / target as f64
        };

        let mut score = if level == deepest {
            file_score
        } else {
            size_score.max(file_score)
        };

        // L0 files mutually overlap — drain even when total size is small.
        if level == 0 && file_count > 8 {
            score = score.max(1.1);
        }
        // Severely crowded levels get a kick so they win the scheduler.
        // Do NOT apply the kick to the deepest level — L6 self-merge is
        // already expensive (full read + compress + write of large SSTs),
        // and the multiplier just causes cascading OOM.
        if file_count as f64 > target_files * 3.0 && level != deepest {
            score *= 1.5;
        }
        score
    }

    /// Publish current max score so the write path can apply backpressure.
    fn publish_debt(&self) {
        let max_score = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            (0..levels.len())
                .map(|i| self.compaction_score(&levels, i))
                .fold(0.0f64, f64::max)
        };
        self.debt
            .store((max_score * 100.0) as u64, Ordering::Relaxed);
    }

    /// Returns the target size for a level.
    fn target_level_size(&self, level: usize) -> u64 {
        if level == 0 {
            (self.options.memtable_size_limit as u64) * 4
        } else {
            let l1_base =
                (self.options.memtable_size_limit as u64) * (self.options.size_ratio as u64);
            let mut target = l1_base;
            for _ in 1..level {
                target *= self.options.size_ratio as u64;
            }
            target
        }
    }

    /// Performs leveled compaction: merges SSTables from level N into level N+1.
    /// Span (min,max) of Delete-entry keys in one SST, or None when the file
    /// holds no tombstones. Used for tombstone placement safety.
    fn tombstone_span(path: &Path) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut iter = crate::lsm::streaming_merge::StreamingMergeIterator::new(&[path]).ok()?;
        let mut span: Option<(Vec<u8>, Vec<u8>)> = None;
        while iter.has_next() {
            let entry = match iter.next() {
                Some(e) => e,
                None => break,
            };
            Self::check_entry_bufs(&entry.key, &entry.value, "tombstone_span");
            if entry.kind == EntryKind::Delete {
                match &mut span {
                    None => span = Some((entry.key.clone(), entry.key.clone())),
                    Some((lo, hi)) => {
                        if entry.key < *lo {
                            *lo = entry.key.clone();
                        }
                        if entry.key > *hi {
                            *hi = entry.key.clone();
                        }
                    }
                }
            }
        }
        span
    }

    /// Corrupt-header gate for merged entries before any deref (compare,
    /// clone, or the builder's memcpy).
    ///
    /// Dump 10460: a smashed `(ptr=0x1, len=137)` key sailed past the bare
    /// `==` dedup compare straight into `memcmp` (VCRUNTIME140 AV). The
    /// `HeapEntry::key_bytes` guard only covers heap-ordering compares; the
    /// consumer loops move the key out and compare/clone it unguarded. Per
    /// the 2026-10-28 fail-fast ruling, panic with a snapshot here rather
    /// than let a silently empty key wrongly dedup/reorder and poison the
    /// output SST.
    #[track_caller]
    fn check_entry_bufs(key: &Vec<u8>, value: &Vec<u8>, ctx: &str) {
        crate::ptr_guard::checked_vec(key, "compaction entry key", ctx);
        crate::ptr_guard::checked_vec(value, "compaction entry value", ctx);
    }

    /// SsTableBuilder::build runs zstd compress on a tight workspace —
    /// the write-site candidate for the 8-byte pointer-slot smash (dump
    /// 12164 _DB00936 / dump 15828 r14=0x4). Stake the caller stack
    /// across the call and panic with compress/decompress I/O if it moves.
        /// SsTableBuilder::build runs zstd compress on a tight workspace.
    /// Stake the caller stack across the call and panic if it moves.
    fn build_with_stake(
        builder: crate::lsm::sstable::SsTableBuilder,
        sst_path: &std::path::Path,
    ) -> onto_core::Result<crate::lsm::sstable::SsTable> {
        let snap = sst_path.as_os_str().len() ^ 0xB17D_51AC;
        let stake = crate::ptr_guard::StackStake::place(snap);
        let sst = builder.build(sst_path)?;
        if let Some(f) = stake.audit("builder.build", snap) {
            panic!(
                "{f}; path={sst_path:?} compress_io={:?} decomp_io={:?}",
                crate::zstd_stable::last_compress_io(),
                crate::ptr_guard::last_decompress_io(),
            );
        }
        Ok(sst)
    }

    fn compact_level(&mut self, level: usize) -> Result<()> {
        // Step 1: Snapshot SSTables to compact (don't remove from levels yet)
        let (mut ssts_to_compact, compact_min, compact_max, empty_ssts) = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            if level >= levels.len() - 1 {
                return Ok(());
            }

            let ssts: Vec<SsTableInfo> = if level == 0 {
                // L0 files can be large (memtable-sized); take a wider batch so
                // the level drains instead of trickling 2 files at a time.
                // Bound by BOTH count and compressed bytes.
                let count = (levels[0].len() / 2).max(4).min(levels[0].len()).min(8);
                let mut picked: Vec<SsTableInfo> = Vec::new();
                let mut total: u64 = 0;
                for s in levels[0].iter().take(count) {
                    if !picked.is_empty() && total + s.size > MAX_MERGE_INPUT_BYTES {
                        break;
                    }
                    total += s.size;
                    picked.push(s.clone());
                }
                picked
            } else {
                if levels[level].is_empty() {
                    return Ok(());
                }
                // Cap source SSTables by count AND compressed bytes so a merge
                // never opens more working set than MAX_MERGE_INPUT_BYTES.
                let mut sorted: Vec<SsTableInfo> = levels[level].clone();
                sorted.sort_by_key(|s| s.size);
                let mut picked: Vec<SsTableInfo> = Vec::new();
                let mut total: u64 = 0;
                for s in sorted {
                    if picked.len() >= 4 {
                        break;
                    }
                    if !picked.is_empty() && total + s.size > MAX_MERGE_INPUT_BYTES {
                        break;
                    }
                    if picked.is_empty() && s.size > MAX_MERGE_INPUT_BYTES {
                        break;
                    }
                    total += s.size;
                    picked.push(s);
                }
                picked
            };

            // Drop 0-entry empty SSTs (57-byte shells). They carry no data and
            // only pollute the "old SST" footer-upgrade counter.
            let (empty_ssts, ssts): (Vec<SsTableInfo>, Vec<SsTableInfo>) =
                ssts.into_iter().partition(|s| s.size < 64);
            for e in &empty_ssts {
                levels[level].retain(|s| s.path != e.path);
            }

            if ssts.is_empty() {
                return Ok(());
            }

            let min = ssts
                .iter()
                .map(|s| s.min_key.as_slice())
                .min()
                .unwrap_or(b"")
                .to_vec();
            let max = ssts
                .iter()
                .map(|s| s.max_key.as_slice())
                .max()
                .unwrap_or(b"")
                .to_vec();

            (ssts, min, max, empty_ssts)
        };

        // Delete empty-shell SSTs outside the levels lock
        if !empty_ssts.is_empty() {
            let mut evicted = Vec::new();
            for e in &empty_ssts {
                self.sst_cache.remove(&e.path);
                retire_sst(&e.path);
                evicted.push(e.path.clone());
            }
            self.notify_evicted(evicted);
            tracing::info!(
                count = empty_ssts.len(),
                "Discarded empty-shell SSTs during compaction pickup"
            );
        }

        // Step 2: Find overlapping SSTables in level N+1 (snapshot, don't remove)
        // Cap total SSTables opened simultaneously to bound memory usage.
        // Each open SSTable holds bloom filter + index + block cache in memory.
        let max_overlap = MAX_SSTABLES_PER_MERGE
            .saturating_sub(ssts_to_compact.len())
            .max(2);
        let source_bytes: u64 = ssts_to_compact.iter().map(|s| s.size).sum();
        let next_level = level + 1;
        let (next_level_ssts, empty_next): (Vec<SsTableInfo>, Vec<SsTableInfo>) = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let overlapping: Vec<SsTableInfo> = levels[next_level]
                .iter()
                .filter(|sst_info| {
                    Self::ranges_overlap(
                        &compact_min,
                        &compact_max,
                        &sst_info.min_key,
                        &sst_info.max_key,
                    )
                })
                .cloned()
                .collect();
            let (empty_next, mut kept): (Vec<SsTableInfo>, Vec<SsTableInfo>) =
                overlapping.into_iter().partition(|s| s.size < 64);
            for e in &empty_next {
                levels[next_level].retain(|s| s.path != e.path);
            }
            // Bound next-level contribution by file count AND total bytes.
            let mut picked: Vec<SsTableInfo> = Vec::new();
            let mut total = source_bytes;
            for s in kept {
                if picked.len() >= max_overlap {
                    break;
                }
                if !picked.is_empty() && total + s.size > MAX_MERGE_INPUT_BYTES {
                    break;
                }
                total += s.size;
                picked.push(s);
            }
            (picked, empty_next)
        };
        for e in &empty_next {
            self.sst_cache.remove(&e.path);
            retire_sst(&e.path);
        }
        if !empty_next.is_empty() {
            self.notify_evicted(empty_next.iter().map(|e| e.path.clone()).collect());
        }

        // Step 2.5: Tombstone placement safety. L1+ selection merges the
        // SMALLEST files first, so a small tombstone file sinks below a big
        // same-key Put file — level-order reads then let the shallower put win
        // and resurrect the row. When an input file's tombstones are shadowed
        // by a SHALLOW survivor (levels 0..=level outside the merge), pull the
        // shadowing file(s) into the merge so the versions resolve together
        // (newest = tombstone wins). If the expansion would exceed the safety
        // cap, keep the affected input file OUT of this round — its tombstones
        // stay at the source level, which is safe (shallow beats deep on read).
        {
            // L0 files mutually overlap, so the shadowing set can be the whole
            // level. Cap scales with level size: a fixed 40 would defer every
            // L0 batch (liveness trap) while L1+ has disjoint ranges and needs
            // no scaling.
            const EXPAND_CAP: usize = 40;
            let mut excluded_inputs: Vec<PathBuf> = Vec::new();
            let mut kept: Vec<SsTableInfo> = Vec::with_capacity(ssts_to_compact.len());
            {
                let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                let merged_paths: std::collections::HashSet<PathBuf> = ssts_to_compact
                    .iter()
                    .chain(next_level_ssts.iter())
                    .map(|s| s.path.clone())
                    .collect();
                let shallow: Vec<SsTableInfo> = levels
                    .iter()
                    .take(level + 1)
                    .flat_map(|l| l.iter())
                    .filter(|s| !merged_paths.contains(&s.path))
                    .cloned()
                    .collect();
                // L0 files mutually overlap, so one L1 tombstone span can be
                // shadowed by the entire L0 level. A fixed cap of 40 defers
                // every L1 batch (liveness trap — L1 stuck at score 10.57).
                // Scale with the shallow population so expansion can actually
                // pull the shadowers in; hard-capped to bound open SSTs.
                let expand_cap = if level == 0 {
                    (ssts_to_compact.len() * 4).max(EXPAND_CAP)
                } else {
                    (shallow.len() + ssts_to_compact.len() + next_level_ssts.len())
                        .max(EXPAND_CAP)
                        .min(32)
                };
                let mut expanded: std::collections::HashSet<PathBuf> =
                    std::collections::HashSet::new();
                let mut kept_bytes: u64 = 0;
                let next_level_bytes: u64 = next_level_ssts.iter().map(|s| s.size).sum();
                for s in &ssts_to_compact {
                    let shadowed = match Self::tombstone_span(&s.path) {
                        Some((lo, hi)) => shallow
                            .iter()
                            .filter(|o| Self::ranges_overlap(&lo, &hi, &o.min_key, &o.max_key))
                            .cloned()
                            .collect::<Vec<_>>(),
                        None => Vec::new(),
                    };
                    if shadowed.is_empty() {
                        kept_bytes += s.size;
                        kept.push(s.clone());
                        continue;
                    }
                    let projected = ssts_to_compact.len()
                        + next_level_ssts.len()
                        + expanded.len()
                        + shadowed.len();
                    // Byte budget as well as count: expand used to be
                    // count-only, so dozens of shallow L0 files blew heap
                    // (observed 897MB alloc / process death mid-merge).
                    let shadowed_bytes: u64 = shadowed.iter().map(|o| o.size).sum();
                    let projected_bytes = kept_bytes + s.size + shadowed_bytes + next_level_bytes;
                    if projected > expand_cap || projected_bytes > MAX_MERGE_INPUT_BYTES {
                        excluded_inputs.push(s.path.clone());
                        continue;
                    }
                    for o in shadowed {
                        if expanded.insert(o.path.clone()) {
                            kept_bytes += o.size;
                            kept.push(o);
                        }
                    }
                    kept_bytes += s.size;
                    kept.push(s.clone());
                }
            }
            if !excluded_inputs.is_empty() {
                tracing::info!(
                    excluded = excluded_inputs.len(),
                    "tombstone placement: deferring input files shadowed by shallow survivors"
                );
            }
            ssts_to_compact = kept;
        }
        if ssts_to_compact.is_empty() {
            // Every input was deferred by the tombstone guard. Sinking them to
            // the next level would resurrect rows (shallow puts would win), but
            // skipping entirely is a liveness trap — L1 was observed stuck at
            // score 10.57 because every round deferred its whole batch and the
            // level never drained. Fall back to a same-level self-merge of the
            // OLDEST files (position-preserving splice): tombstones stay at
            // this level, so the guard is not needed, and file count still
            // drops.
            tracing::info!(
                level = level,
                "tombstone guard deferred entire batch — same-level self-merge fallback"
            );
            return self.merge_self_batch_at(level);
        }

        // Step 3: Streaming merge using min-heap (O(1) memory per SSTable)
        // Tombstone-drop safety: a tombstone may only be dropped when no SST
        // that SURVIVES outside this merge could still hold an older version
        // of the key — at ANY level (shallower survivors included: dropping a
        // tombstone while a put lives above it resurrects the row; and even
        // keeping it, moving it below a shallow survivor inverts level-order
        // reads). Checking only deeper levels missed same-level siblings,
        // truncated next-level files AND shallower files.
        let survivor_ranges: Vec<(Vec<u8>, Vec<u8>)> = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let merged: std::collections::HashSet<PathBuf> = ssts_to_compact
                .iter()
                .chain(next_level_ssts.iter())
                .map(|s| s.path.clone())
                .collect();
            levels
                .iter()
                .flat_map(|ssts| ssts.iter())
                .filter(|s| !merged.contains(&s.path))
                .map(|s| (s.min_key.clone(), s.max_key.clone()))
                .collect()
        };

        // Collect all SSTable paths for streaming merge
        let mut all_sst_paths: Vec<PathBuf> = Vec::new();
        for sst_info in &ssts_to_compact {
            all_sst_paths.push(sst_info.path.clone());
        }
        for sst_info in &next_level_ssts {
            all_sst_paths.push(sst_info.path.clone());
        }

        // Create streaming merge iterator
        let mut merge_iter =
            crate::lsm::streaming_merge::StreamingMergeIterator::new(&all_sst_paths).map_err(
                |e| onto_core::CoreError::Custom(format!("Failed to create merge iterator: {}", e)),
            )?;

        // Step 4: Stream entries with dedup + tombstone cleanup, write directly to new SSTables
        // 256MB raw ≈ 64MB compressed at the ~4x ratio this data sees. The old
        // 64MB raw cut produced ~16MB outputs — smaller than the L5 median
        // input, so every L5→L6 merge re-seeded L6 with a fresh pile of small
        // files for the self-merge to digest again. Output size must beat the
        // inputs or the level never drains.
        let target_sst_size = 256 * 1024 * 1024; // 256MB raw per output SST
        let merge_start = std::time::Instant::now();
        // 10 minutes: a single L1 merge can legitimately process millions of
        // entries (post-cleanup rebalance); 120s aborted those merges and the
        // LSM could never converge.
        const MERGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
        // Size bloom from actual input volume, not the output cut threshold.
        // `target_sst_size` is a 256MB floor — using it for bloom sizing gives
        // 256MB/32 = 8M expected entries → ~10MB zero bitmap for tiny batches.
        let total_input_bytes: u64 = ssts_to_compact.iter().map(|s| s.size).sum::<u64>()
            + next_level_ssts.iter().map(|s| s.size).sum::<u64>();
        let bloom_entries = (total_input_bytes as usize * 3 / 32).max(65536);
        let mut builder = SsTableBuilder::with_expected_entries(bloom_entries);
        builder.set_compression_level(self.options.compression_level);
        let mut new_ssts: Vec<SsTableInfo> = Vec::new();
        let mut current_size = 0usize;
        let mut last_key: Option<Vec<u8>> = None;
        let mut batch_first_key: Option<Vec<u8>> = None;
        let mut entry_count = 0u64;

        while merge_iter.has_next() {
            // Timeout check: abort if merge takes too long
            if merge_start.elapsed() > MERGE_TIMEOUT {
                tracing::warn!(
                    "Compaction merge timed out after {}s, aborting (processed {} entries)",
                    merge_start.elapsed().as_secs(),
                    entry_count
                );
                // Delete partial output SSTs so we don't leak files.
                for sst in &new_ssts {
                    retire_sst(&sst.path);
                }
                // Back off before the next compaction attempt — prevents
                // immediately re-triggering the same oversized merge.
                self.cooldown_until =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                // Return Err so the caller's retry loop breaks instead of
                // immediately re-triggering the same oversized compaction.
                return Err(onto_core::CoreError::Custom(format!(
                    "compaction merge timed out after {}s ({} entries)",
                    MERGE_TIMEOUT.as_secs(),
                    entry_count
                )));
            }
            let entry = merge_iter.next().unwrap();
            Self::check_entry_bufs(&entry.key, &entry.value, "compact_level");
            let key = entry.key;
            let value = entry.value;
            let seq_no = entry.seq_no;
            let kind = entry.kind;

            // Skip duplicate keys (streaming merge gives newest first per key)
            if last_key.as_ref() == Some(&key) {
                continue;
            }

            // Tombstone cleanup: drop only when no surviving SST outside this
            // merge can hold an older version of the key. The old
            // `next_level >= deepest_level` shortcut dropped tombstones even
            // when sibling files were excluded from the batch (truncate/limit),
            // resurrecting deleted rows.
            if kind == EntryKind::Delete {
                if Self::tombstone_safe_to_drop(&key, &survivor_ranges) {
                    last_key = Some(key);
                    continue;
                }
            }

            // Track first key of current batch
            if batch_first_key.is_none() {
                batch_first_key = Some(key.clone());
            }

            // Add entry to builder. One clone kept for next-iteration dedup;
            // the rest moves into the builder (bloom insert is by-reference).
            current_size += key.len() + value.len() + 16;
            let dedup_key = key.clone();
            builder.add_owned(Entry {
                key,
                value,
                seq_no,
                kind,
            });
            entry_count += 1;
            last_key = Some(dedup_key);

            // Flush SST when target size reached. The residency cap is a
            // hard bound independent of the raw-size estimate: on zstd raw
            // fallback the builder holds raw bytes and the estimate is short.
            if current_size >= target_sst_size || builder.resident_len() >= BUILDER_RESIDENT_CAP {
                // Throttle: yield between SST flushes to avoid starving queries
                std::thread::sleep(std::time::Duration::from_millis(10));
                let sst_id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
                let sst_path = self
                    .options
                    .data_dir
                    .join(sst_file_name(next_level, sst_id));
                let sst = Self::build_with_stake(builder, &sst_path)?;

                let metadata = fs::metadata(&sst_path)?;
                new_ssts.push(SsTableInfo {
                    path: sst_path,
                    size: metadata.len(),
                    min_key: batch_first_key.take().unwrap_or_default(),
                    max_key: sst.max_key().to_vec(),
                    max_seq: sst.max_seq_no(),
                });

                builder = SsTableBuilder::with_expected_entries(1 << 21);
                builder.set_compression_level(self.options.compression_level);
                current_size = 0;
            }
        }

        // Flush remaining entries
        if current_size > 0 {
            let sst_id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
            let sst_path = self
                .options
                .data_dir
                .join(sst_file_name(next_level, sst_id));
            let sst = Self::build_with_stake(builder, &sst_path)?;

            let metadata = fs::metadata(&sst_path)?;
            new_ssts.push(SsTableInfo {
                path: sst_path,
                size: metadata.len(),
                min_key: batch_first_key.unwrap_or_default(),
                max_key: sst.max_key().to_vec(),
                max_seq: sst.max_seq_no(),
            });
        }

        // Step 5: Atomically update levels, evict cache, and schedule deletions under lock
        let evicted_paths = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());

            // Remove compacted SSTables from current level AND any expanded
            // shallow levels (tombstone guard pulls L0/L1 survivors into the
            // batch; they must leave their own level or the merge duplicates
            // them into next_level while the original still shadows on read).
            let compact_paths: std::collections::HashSet<PathBuf> =
                ssts_to_compact.iter().map(|s| s.path.clone()).collect();
            for lvl in levels.iter_mut().take(level + 1) {
                lvl.retain(|s| !compact_paths.contains(&s.path));
            }

            // Remove overlapping SSTables from next level
            let overlap_paths: std::collections::HashSet<PathBuf> =
                next_level_ssts.iter().map(|s| s.path.clone()).collect();
            levels[next_level].retain(|s| !overlap_paths.contains(&s.path));

            // Add new merged SSTables. Cross-level: level-N inputs are newer
            // than any level-(N+1) file, so the output is the newest thing in
            // next_level — append at the end (read via `iter().rev()` first).
            // Do NOT `sort_by(min_key)`: that breaks the insertion-order-is-age
            // contract and lets a stale Put beat a newer Tombstone.
            levels[next_level].extend(new_ssts);

            // Evict cache entries and schedule deletions inside the same critical section
            let mut evicted = Vec::new();
            for sst_info in &ssts_to_compact {
                self.sst_cache.remove(&sst_info.path);
                evicted.push(sst_info.path.clone());
                retire_sst(&sst_info.path);
            }
            for sst_info in &next_level_ssts {
                self.sst_cache.remove(&sst_info.path);
                evicted.push(sst_info.path.clone());
                retire_sst(&sst_info.path);
            }
            evicted
        };

        // Notify the engine about evicted SSTable paths for cache invalidation
        self.notify_evicted(evicted_paths);

        tracing::info!(
            "Background compaction L{}→L{}: merged {} + {} SSTables ({} entries)",
            level,
            next_level,
            ssts_to_compact.len(),
            next_level_ssts.len(),
            entry_count
        );

        Ok(())
    }

    /// L0 in-place self-merge (no sink to L1).
    ///
    /// L0 SSTs are memtable flushes with mutually overlapping key ranges, so
    /// the L0→L1 tombstone-placement guard (Step 2.5 in `compact_level`)
    /// defers almost every input and the level never drains — a pure liveness
    /// trap under bulk load. Merging L0 files *among themselves* keeps
    /// tombstones at L0 (shallow-beats-deep reads stay correct) while cutting
    /// file count, which is the only goal of the file-count trigger.
    ///
    /// Positional invariant: `levels[0]` is flush-ordered (append = newest) and
    /// the read path does first-seen-wins over `iter().rev()` — list position,
    /// NOT seq_no, decides which SST wins. So the batch must be the OLDEST
    /// prefix (low indices) and the output must splice back at the same
    /// position. Appending merged output at the end would promote stale
    /// versions over newer non-batched flushes and resurrect deleted rows.
    fn merge_self_batch_at(&mut self, level: usize) -> Result<()> {
        // Oldest-prefix batch: list position is the age contract (see the
        // positional-invariant note above). Non-L0 batches are half the size
        // to keep the open-SST working set bounded on larger files.
        let batch_limit: usize = if level == 0 { 16 } else { 8 };

        // Snapshot the oldest L0 SSTs (low indices = early flushes = stale).
        // Empty shells (<64 B) are discarded rather than merged.
        let (batch, empty_ssts) = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            if levels.len() <= level || levels[level].len() < 2 {
                return Ok(());
            }
            let mut ssts: Vec<SsTableInfo> = Vec::new();
            let mut empty: Vec<SsTableInfo> = Vec::new();
            for s in levels[level].iter() {
                if ssts.len() + empty.len() >= batch_limit {
                    break;
                }
                if s.size < 64 {
                    empty.push(s.clone());
                } else {
                    ssts.push(s.clone());
                }
            }
            for e in &empty {
                levels[level].retain(|s| s.path != e.path);
            }
            (ssts, empty)
        };
        for e in &empty_ssts {
            self.sst_cache.remove(&e.path);
            retire_sst(&e.path);
        }
        if batch.len() < 2 {
            return Ok(());
        }

        // Output cut size must beat the compression gap. `current_size`
        // counts raw key+value bytes while blocks land zstd-compressed (~3x).
        // Cut so estimated outputs < inputs: raw_est ≈ disk*3, need
        // raw_est/cut < n. Floor 256 MB; ceiling bounds builder.data
        // (compressed ≈ raw/3, so ≤ ~170 MB resident).
        let batch_disk: u64 = batch.iter().map(|s| s.size).sum();
        let est_raw = batch_disk.saturating_mul(3);
        let max_outputs = (batch.len() as u64).saturating_sub(1).max(1);
        let target_sst_size: usize =
            (est_raw / max_outputs).clamp(256 * 1024 * 1024, 320 * 1024 * 1024) as usize;
        // Futility pre-check: refuse only when a merge cannot reduce count.
        // `midstream_cut_allowed` caps outputs at batch_len-1, so N≥2 always
        // has a count win. The old est_outputs formula ignored that budget
        // and skipped every large batch (L2/L5: 8 files @ 764MB → skip →
        // no-win backoff forever). See `self_merge_futility_skip`.
        if Self::self_merge_futility_skip(batch.len(), batch_disk) {
            self.note_no_win(level);
            return Ok(());
        }

        // Tombstone-drop safety: a tombstone may only be dropped when no SST
        // surviving outside this merge can hold an older version of the key.
        // Same contract as `compact_level` — self-merge must not resurrect
        // rows whose only remaining Put lives in an L0/L1 file we left out.
        let survivor_ranges: Vec<(Vec<u8>, Vec<u8>)> = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let merged: std::collections::HashSet<PathBuf> =
                batch.iter().map(|s| s.path.clone()).collect();
            levels
                .iter()
                .flat_map(|ssts| ssts.iter())
                .filter(|s| !merged.contains(&s.path))
                .map(|s| (s.min_key.clone(), s.max_key.clone()))
                .collect()
        };

        let paths: Vec<PathBuf> = batch.iter().map(|s| s.path.clone()).collect();
        let mut merge_iter = crate::lsm::streaming_merge::StreamingMergeIterator::new(&paths)
            .map_err(|e| {
                onto_core::CoreError::Custom(format!(
                    "L{} self-merge iterator failed: {}",
                    level, e
                ))
            })?;

        // Size bloom from actual input volume (est_raw), not the output cut
        // threshold which is clamped to a 256MB floor.
        let mut builder = SsTableBuilder::with_expected_entries((est_raw as usize / 32).max(65536));
        builder.set_compression_level(self.options.compression_level);
        let mut new_ssts: Vec<SsTableInfo> = Vec::new();
        let mut current_size = 0usize;
        let mut last_key: Option<Vec<u8>> = None;
        let mut batch_first_key: Option<Vec<u8>> = None;
        let mut entry_count = 0u64;
        let mut deduped = 0u64;

        while merge_iter.has_next() {
            let entry = merge_iter.next().unwrap();
            Self::check_entry_bufs(&entry.key, &entry.value, "merge_self_batch_at");
            let key = entry.key;
            let value = entry.value;
            let seq_no = entry.seq_no;
            let kind = entry.kind;

            // Streaming merge yields newest-first per key: keep one version.
            if last_key.as_ref() == Some(&key) {
                deduped += 1;
                continue;
            }

            if kind == EntryKind::Delete && Self::tombstone_safe_to_drop(&key, &survivor_ranges) {
                last_key = Some(key);
                continue;
            }

            if batch_first_key.is_none() {
                batch_first_key = Some(key.clone());
            }
            current_size += key.len() + value.len() + 16;
            let dedup_key = key.clone();
            builder.add_owned(Entry {
                key,
                value,
                seq_no,
                kind,
            });
            entry_count += 1;
            last_key = Some(dedup_key);

            // Periodic stake — same cadence as merge_last_level_batch. L2
            // self-merge is the shorter, more reliable trigger window
            // (dump 15828 died ~2min in on sift_up).
            if entry_count % 256 == 0 {
                if let Some(hit) = merge_iter.audit() {
                    let io = crate::zstd_stable::last_compress_io();
                    tracing::error!(
                        "HeapEntry stake HIT in merge_self_batch_at: {hit}; last_compress_io={io:?} entries={entry_count}"
                    );
                }
            }

            // Mid-stream cut under the same strict-win budget as
            // `merge_last_level_batch`: at most batch_len-2 cuts + tail
            // flush, so a batch of N always ends at ≤ N-1 outputs. The
            // discard path below becomes unreachable on count — a merge can
            // never burn minutes and then throw its output away.
            // The residency cap deliberately bypasses that budget: letting a
            // builder accumulate past its memory bound while the budget is
            // exhausted is how a tight zstd workspace turns into heap writes.
            // One extra output is an acceptable price; the win check still
            // governs adoption.
            if builder.resident_len() >= BUILDER_RESIDENT_CAP
                || (current_size >= target_sst_size
                    && Self::midstream_cut_allowed(new_ssts.len(), batch.len()))
            {
                let sst_id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
                let sst_path = self
                    .options
                    .data_dir
                    .join(sst_file_name(level, sst_id));
                let sst = Self::build_with_stake(builder, &sst_path)?;
                if let Some(hit) = merge_iter.audit() {
                    let io = crate::zstd_stable::last_compress_io();
                    tracing::error!(
                        "HeapEntry stake HIT after build (merge_self_batch_at): {hit}; last_compress_io={io:?}"
                    );
                }
                let metadata = fs::metadata(&sst_path)?;
                new_ssts.push(SsTableInfo {
                    path: sst_path,
                    size: metadata.len(),
                    min_key: batch_first_key.take().unwrap_or_default(),
                    max_key: sst.max_key().to_vec(),
                    max_seq: sst.max_seq_no(),
                });
                builder = SsTableBuilder::with_expected_entries(1 << 21);
                builder.set_compression_level(self.options.compression_level);
                current_size = 0;
            }
        }
        if current_size > 0 {
            let sst_id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
            let sst_path = self
                .options
                .data_dir
                .join(sst_file_name(level, sst_id));
            let sst = Self::build_with_stake(builder, &sst_path)?;
            let metadata = fs::metadata(&sst_path)?;
            new_ssts.push(SsTableInfo {
                path: sst_path,
                size: metadata.len(),
                min_key: batch_first_key.unwrap_or_default(),
                max_key: sst.max_key().to_vec(),
                max_seq: sst.max_seq_no(),
            });
        }

        let in_bytes: u64 = batch.iter().map(|s| s.size).sum();
        let out_bytes: u64 = new_ssts.iter().map(|s| s.size).sum();
        // Win if file count drops OR on-disk size drops ≥10%. Size wins matter
        // for size-driven scores (L1 was stuck at 10.57 on size_score); a pure
        // count check discarded real shrinkage and livelocked the level.
        let count_win = new_ssts.len() < batch.len();
        let size_win = out_bytes.saturating_mul(10) < in_bytes.saturating_mul(9);
        if !count_win && !size_win {
            // No progress. Drop the outputs — keeping them would churn.
            tracing::warn!(
                "L{} self-merge no-win: {} inputs produced {} outputs (target {} B), discarding",
                level,
                batch.len(),
                new_ssts.len(),
                target_sst_size
            );
            for sst in &new_ssts {
                retire_sst(&sst.path);
            }
            self.note_no_win(level);
            return Ok(());
        }
        let out_count = new_ssts.len();

        // Splice the output back at the batch's newest slot. Non-batched L0
        // files sit at higher indices and stay read-first (`iter().rev()`),
        // so their newer versions keep winning over the merged output.
        let evicted = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            Self::splice_outputs(&mut levels, level, &batch, new_ssts);

            let mut evicted = Vec::new();
            for s in &batch {
                self.sst_cache.remove(&s.path);
                evicted.push(s.path.clone());
                retire_sst(&s.path);
            }
            evicted
        };

        self.notify_evicted(evicted);

        tracing::info!(
            "L{} self-merge: {} → {} SSTables ({} entries, {} deduped, {} empty shells dropped)",
            level,
            batch.len(),
            out_count,
            entry_count,
            deduped,
            empty_ssts.len()
        );

        self.note_win(level);
        Ok(())
    }

    /// Bounded self-merge for the deepest level (C).
    ///
    /// Whether a mid-stream output cut may fire given `outputs_so_far` cuts
    /// in a batch of `batch_len` inputs.
    ///
    /// Goal is a real file-count drop, not the old minimum of N→N-1 (which
    /// burned minutes per batch to shave one file). Allow at most
    /// `batch_len/3` mid-stream cuts so a batch of 8 ends at ≤3 outputs
    /// (8→3), a batch of 2 never splits (2→1). The tail flush after the loop
    /// adds one more output.
    fn midstream_cut_allowed(outputs_so_far: usize, batch_len: usize) -> bool {
        let max_cuts = if batch_len < 3 { 0 } else { batch_len / 3 };
        outputs_so_far < max_cuts
    }

    /// Pick a batch of the smallest inputs (sizes pre-sorted ascending).
    ///
    /// `max_input_bytes` bounds the working set for small-file pile-ups; it
    /// must NOT prevent forming the mandatory `min_files` pair when every
    /// file is already large (L6 median ~200MB: 256MB cap picked 1 file,
    /// `min_files=2` rejected the batch, `merge_last_level_batch` returned
    /// silently — 262 files frozen at score 16).
    fn pick_smallest_batch(
        sizes: &[u64],
        max_files: usize,
        max_input_bytes: u64,
        min_files: usize,
    ) -> Vec<usize> {
        if sizes.len() < min_files || min_files == 0 || max_files == 0 {
            return Vec::new();
        }
        let mut picked: Vec<usize> = Vec::new();
        let mut total: u64 = 0;
        for (i, &sz) in sizes.iter().enumerate() {
            if picked.len() >= max_files {
                break;
            }
            // Byte cap applies only once min_files is satisfied — a 2×200MB
            // L6 pair must still merge (streaming bounds memory; the cap is
            // an OOM guard against dozens of tiny overlapping SSTs).
            if picked.len() >= min_files && total.saturating_add(sz) > max_input_bytes {
                break;
            }
            total = total.saturating_add(sz);
            picked.push(i);
        }
        picked
    }

    /// Futility pre-check for `merge_self_batch_at`: skip only when a merge
    /// cannot reduce file count.
    ///
    /// `midstream_cut_allowed` already caps outputs at `batch_len - 1`, so a
    /// batch of N≥2 always has a count win. The old `est_outputs = raw/cut+1`
    /// formula ignored that budget and skipped every large batch forever
    /// (L2/L5: 8 files @ 764MB → est_outputs=8 → skip → no-win backoff).
    fn self_merge_futility_skip(batch_len: usize, _batch_disk: u64) -> bool {
        batch_len < 2
    }

    /// The deepest level is never a size-score compaction source; file count
    /// is what drives it. A pass absorbs a batch of the SMALLEST files (the
    /// small tail is what inflates the count) and rewrites them into fewer,
    /// larger outputs.
    ///
    /// Two invariants make every pass a strict file-count win:
    /// - **output budget**: at most `batch.len() - 2` mid-stream cuts, so
    ///   with the final tail output a batch of N files always ends at
    ///   ≤ N-1 files. The old fixed cut target could regenerate N outputs
    ///   (observed: 2→2 and 3→3 passes that were then discarded, ~3.5 min
    ///   of pure waste each).
    /// - **cut sizing from the batch**: the raw:size estimate must beat the
    ///   compression gap or small batches split back into N outputs. This
    ///   data compresses ≥4x under zstd, so the old ×3 estimate under-shot
    ///   and the 384MB raw ceiling capped outputs below the ~63MB median
    ///   input file — outputs that barely shrink the count. The ceiling now
    ///   allows one output up to ~192MB compressed (the builder only keeps
    ///   compressed blocks in memory).
    fn merge_last_level_batch(&mut self) -> Result<()> {
        // Multi-in / few-out rewrite. Absorb a batch of the smallest files
        // and split the output at TARGET_OUTPUT_SIZE so one pass drops
        // several files.
        //
        // Batch bytes (not file count) bound peak memory: the merge streams
        // block-by-block and the builder accumulates compressed output of
        // one cut at a time (~raw/4). 256MB input ≈ one 384-768MB raw cut
        // ≈ 96-192MB builder data.
        const MAX_BATCH_FILES: usize = 8;
        // Byte cap is a small-file OOM guard. L6 files are ~150–270MB each
        // (ontodb_clean: min 156MB, median 200MB) — a 256MB cap formed at
        // most a 1-file batch and MIN_FILES=2 rejected it, freezing L6 at
        // 262 files. Streaming + BUILDER_RESIDENT_CAP bound real memory, so
        // the cap may scale with the deepest-level file size.
        const MAX_INPUT_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2GB ≈ 8×250MB
        // Raw cut target. Must be large enough that a batch does not split
        // into N-1 slivers (old TARGET_OUTPUT_MAX=768MB aimed at N-1
        // outputs). Residency (BUILDER_RESIDENT_CAP) is the real memory
        // bound; this is just the size-based cut line.
        const TARGET_OUTPUT_MIN: u64 = 512 * 1024 * 1024;
        const TARGET_OUTPUT_MAX: u64 = 2 * 1024 * 1024 * 1024;
        const MIN_FILES: usize = 2;

        // Drop 0-entry empty shells first — they pollute the batch budget.
        let empties: Vec<PathBuf> = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let deepest = levels.len().saturating_sub(1);
            if deepest == 0 {
                return Ok(());
            }
            levels[deepest]
                .iter()
                .filter(|s| s.size < 64)
                .map(|s| s.path.clone())
                .collect()
        };
        if !empties.is_empty() {
            {
                let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                let deepest = levels.len().saturating_sub(1);
                let empty_set: std::collections::HashSet<PathBuf> =
                    empties.iter().cloned().collect();
                levels[deepest].retain(|s| !empty_set.contains(&s.path));
            }
            for p in &empties {
                self.sst_cache.remove(p);
                retire_sst(p);
            }
            self.notify_evicted(empties.clone());
            tracing::info!(
                count = empties.len(),
                "Discarded empty-shell SSTs in merge_last_level_batch"
            );
        }

        // Pick the batch under the lock, then release before I/O.
        // Smallest first: the tail of small files is what inflates file count.
        let (level_idx, batch) = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let deepest = levels.len().saturating_sub(1);
            if deepest == 0 {
                return Ok(());
            }

            let mut sorted: Vec<SsTableInfo> = levels[deepest].clone();
            sorted.sort_by_key(|s| s.size);
            let sizes: Vec<u64> = sorted.iter().map(|s| s.size).collect();
            let idxs = Self::pick_smallest_batch(&sizes, MAX_BATCH_FILES, MAX_INPUT_BYTES, MIN_FILES);
            if idxs.len() < MIN_FILES {
                // Silent no-op looked like a "no-win" to the caller and armed
                // backoff — say why the batch could not form.
                tracing::warn!(
                    level = deepest,
                    files = sorted.len(),
                    smallest_mb = sizes.first().map(|s| s / (1024 * 1024)).unwrap_or(0),
                    "last-level batch cannot form (need >={MIN_FILES} files)"
                );
                return Ok(());
            }
            let picked: Vec<SsTableInfo> = idxs.into_iter().map(|i| sorted[i].clone()).collect();
            (deepest, picked)
        };

        let batch_disk: u64 = batch.iter().map(|s| s.size).sum();
        // Raw bytes per output: this data compresses ≥4x under zstd, so size
        // the cut from a conservative 4x estimate of the batch's raw content.
        let est_raw = batch_disk.saturating_mul(4);
        // Strict file-count win: with the tail flush that follows, at most
        // batch.len()-1 outputs can appear — never a no-win rewrite.
        let max_outputs = (batch.len() as u64).saturating_sub(1).max(1);
        let target_output_size: u64 =
            (est_raw / max_outputs).clamp(TARGET_OUTPUT_MIN, TARGET_OUTPUT_MAX);

        let paths: Vec<PathBuf> = batch.iter().map(|s| s.path.clone()).collect();
        let input_bytes: u64 = batch.iter().map(|s| s.size).sum();
        tracing::info!(
            level = level_idx,
            files = paths.len(),
            input_mb = input_bytes / (1024 * 1024),
            "Last-level batched self-merge starting"
        );

        let mut merge_iter = match crate::lsm::streaming_merge::StreamingMergeIterator::new(&paths)
        {
            Ok(iter) => iter,
            Err(e) => {
                tracing::warn!("Failed to create last-level merge iterator: {}", e);
                return Ok(());
            }
        };
        if !merge_iter.has_next() {
            return Ok(());
        }

        let mut new_ssts: Vec<SsTableInfo> = Vec::new();
        // Size the bloom from input bytes (conservative 32-byte min entry).
        let input_bytes: u64 = batch.iter().map(|s| s.size).sum();
        let mut builder =
            SsTableBuilder::with_expected_entries((input_bytes as usize / 32).max(65536));
        builder.set_compression_level(self.options.compression_level);
        let mut current_size: u64 = 0;
        let mut batch_min_key: Vec<u8> = Vec::new();
        let mut last_key: Option<Vec<u8>> = None;
        let mut total_entries: u64 = 0;
        let mut deduped: u64 = 0;

        while merge_iter.has_next() {
            let entry = merge_iter.next().unwrap();
            Self::check_entry_bufs(&entry.key, &entry.value, "merge_last_level_batch");
            // StreamingMergeIterator yields newest-first per key; keep one.
            if last_key.as_ref() == Some(&entry.key) {
                deduped += 1;
                continue;
            }
            if batch_min_key.is_empty() {
                batch_min_key = entry.key.clone();
            }

            current_size += entry.key.len() as u64 + entry.value.len() as u64 + 16;
            // One clone kept for next-iteration dedup; the rest moves into the builder.
            let dedup_key = entry.key.clone();
            let sst_entry = match entry.kind {
                EntryKind::Put => Entry::put(entry.key, entry.value, entry.seq_no),
                EntryKind::Delete => Entry::delete(entry.key, entry.seq_no),
            };
            builder.add_owned(sst_entry);
            total_entries += 1;
            last_key = Some(dedup_key);

            // Periodic stake: flush_block compresses every ~4KiB of entries
            // while the merge heap is live — catch an 8-byte foreign write
            // as soon as it lands, not only at the next key_bytes() panic.
            if total_entries % 256 == 0 {
                if let Some(hit) = merge_iter.audit() {
                    let io = crate::zstd_stable::last_compress_io();
                    tracing::error!(
                        "HeapEntry stake HIT in merge loop: {hit}; last_compress_io={io:?} entries={total_entries}"
                    );
                }
            }

            // Mid-stream cut, budgeted so the tail flush keeps the total
            // under batch.len(): at most batch.len()-2 cuts here + 1 tail.
            // A batch of 2 thus never splits — its whole content becomes
            // one output, exactly the 2→1 win the old cut target missed.
            // The residency cap deliberately bypasses that budget: letting a
            // builder accumulate past its memory bound while the budget is
            // exhausted is how a tight zstd workspace turns into heap writes.
            if builder.resident_len() >= BUILDER_RESIDENT_CAP
                || (current_size >= target_output_size
                    && Self::midstream_cut_allowed(new_ssts.len(), batch.len()))
            {
                let id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
                let path = self
                    .options
                    .data_dir
                    .join(sst_file_name(level_idx, id));
                let sst = builder.build(&path)?;
                // Stake the merge heap immediately after zstd compress.
                if let Some(hit) = merge_iter.audit() {
                    let io = crate::zstd_stable::last_compress_io();
                    tracing::error!(
                        "HeapEntry stake HIT after build: {hit}; last_compress_io={io:?}"
                    );
                }
                let metadata = fs::metadata(&path)?;
                new_ssts.push(SsTableInfo {
                    path,
                    size: metadata.len(),
                    min_key: batch_min_key.clone(),
                    max_key: sst.max_key().to_vec(),
                    max_seq: sst.max_seq_no(),
                });
                builder = SsTableBuilder::with_expected_entries(1 << 21);
                builder.set_compression_level(self.options.compression_level);
                current_size = 0;
                batch_min_key = Vec::new();
            }
        }

        if !batch_min_key.is_empty() {
            let id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
            let path = self
                .options
                .data_dir
                .join(sst_file_name(level_idx, id));
            let sst = builder.build(&path)?;
            let metadata = fs::metadata(&path)?;
            new_ssts.push(SsTableInfo {
                path,
                size: metadata.len(),
                min_key: batch_min_key,
                max_key: sst.max_key().to_vec(),
                max_seq: sst.max_seq_no(),
            });
        }

        // No file-count win: drop the outputs instead of splicing. Keeping a
        // non-reducing rewrite is what churned L6 (before=4 after=4 forever).
        if new_ssts.len() >= batch.len() {
            tracing::warn!(
                level = level_idx,
                before = batch.len(),
                after = new_ssts.len(),
                target = target_output_size,
                "last-level batch did not reduce file count — discarding outputs"
            );
            for sst in &new_ssts {
                retire_sst(&sst.path);
            }
            return Ok(());
        }

        // Swap batch → outputs inside one critical section, keeping age order.
        {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            Self::splice_outputs(&mut levels, level_idx, &batch, new_ssts.clone());
        }
        for s in &batch {
            self.sst_cache.remove(&s.path);
            retire_sst(&s.path);
        }
        let evicted: Vec<PathBuf> = batch.iter().map(|s| s.path.clone()).collect();
        self.notify_evicted(evicted);

        tracing::info!(
            level = level_idx,
            before = batch.len(),
            after = new_ssts.len(),
            entries = total_entries,
            deduped,
            "Last-level batched self-merge complete"
        );
        Ok(())
    }

    /// Merge small SSTables into larger ones to prevent file count explosion.
    /// Uses streaming merge (StreamingMergeIterator) to avoid loading all entries
    /// into memory. Processes a BATCH of small files per call to bound I/O.
    fn merge_small_files(&mut self) -> Result<()> {
        const SMALL_FILE_THRESHOLD: u64 = 16 * 1024 * 1024; // 16MB
        const MIN_FILES_TO_MERGE: usize = 4;
        const MERGE_BATCH_SIZE: usize = 4;
        // Uncompressed cut must beat the ~3x zstd gap or N small inputs
        // regenerate N outputs (observed 4→4 churn on L5/L6). Size the cut
        // from the batch; floor 256MB raw, ceiling bounds builder.data.
        const TARGET_OUTPUT_MIN: u64 = 256 * 1024 * 1024;
        const TARGET_OUTPUT_MAX: u64 = 320 * 1024 * 1024;

        // Find the level with the most small files
        let (target_level, mut small_files) = {
            let levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let mut best_level = None;
            let mut best_files = Vec::new();

            for (level_idx, level) in levels.iter().enumerate() {
                let small: Vec<SsTableInfo> = level
                    .iter()
                    .filter(|s| s.size < SMALL_FILE_THRESHOLD)
                    .cloned()
                    .collect();
                if small.len() >= MIN_FILES_TO_MERGE && small.len() > best_files.len() {
                    best_level = Some(level_idx);
                    best_files = small;
                }
            }

            match best_level {
                Some(l) => (l, best_files),
                None => return Ok(()),
            }
        };

        // Discard empty-shell SSTs (57-byte, 0-entry) instead of merging them.
        let (empty_shells, non_empty): (Vec<SsTableInfo>, Vec<SsTableInfo>) =
            small_files.into_iter().partition(|s| s.size < 64);
        small_files = non_empty;
        if !empty_shells.is_empty() {
            {
                let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
                for e in &empty_shells {
                    levels[target_level].retain(|s| s.path != e.path);
                }
            }
            for e in &empty_shells {
                self.sst_cache.remove(&e.path);
                retire_sst(&e.path);
            }
            self.notify_evicted(empty_shells.iter().map(|e| e.path.clone()).collect());
            tracing::info!(
                count = empty_shells.len(),
                "Discarded empty-shell SSTs in merge_small_files"
            );
        }

        // Limit to one batch to bound memory usage (count AND compressed bytes).
        small_files.truncate(MERGE_BATCH_SIZE);
        let mut picked: Vec<SsTableInfo> = Vec::new();
        let mut total: u64 = 0;
        for s in small_files {
            if !picked.is_empty() && total + s.size > MAX_MERGE_INPUT_BYTES {
                break;
            }
            total += s.size;
            picked.push(s);
        }
        small_files = picked;
        let batch_size = small_files.len();
        let batch_disk: u64 = small_files.iter().map(|s| s.size).sum();
        let est_raw = batch_disk.saturating_mul(3);
        let max_outputs = (batch_size as u64).saturating_sub(1).max(1);
        let target_output_size: u64 =
            (est_raw / max_outputs).clamp(TARGET_OUTPUT_MIN, TARGET_OUTPUT_MAX);

        tracing::info!(
            "Merging batch of {} small L{} SSTables (< 32MB each)",
            batch_size,
            target_level
        );

        // Collect paths for streaming merge
        let sst_paths: Vec<PathBuf> = small_files.iter().map(|s| s.path.clone()).collect();

        // Use streaming merge iterator - entries come out sorted by key, with
        // newest seq_no first for each key (dedup happens on-the-fly)
        let mut merge_iter =
            match crate::lsm::streaming_merge::StreamingMergeIterator::new(&sst_paths) {
                Ok(iter) => iter,
                Err(e) => {
                    tracing::warn!("Failed to create streaming merge iterator: {}", e);
                    return Ok(());
                }
            };

        if !merge_iter.has_next() {
            return Ok(());
        }

        // Stream entries directly into new SSTables with on-the-fly dedup.
        // StreamingMergeIterator returns entries sorted by key, with largest seq_no
        // first for duplicate keys. We keep only the first occurrence of each key.
        // Size bloom from actual input volume (est_raw), not the output cut
        // threshold which is clamped to a 256MB floor.
        let mut new_ssts: Vec<SsTableInfo> = Vec::new();
        let mut builder = SsTableBuilder::with_expected_entries((est_raw as usize / 32).max(65536));
        builder.set_compression_level(self.options.compression_level);
        let mut current_size: u64 = 0;
        let mut batch_min_key: Vec<u8> = Vec::new();
        let mut last_key: Option<Vec<u8>> = None;
        let mut total_entries: u64 = 0;
        let mut deduped_count: u64 = 0;

        while merge_iter.has_next() {
            let entry = merge_iter.next().unwrap();
            Self::check_entry_bufs(&entry.key, &entry.value, "merge_small_files");

            // Dedup: StreamingMergeIterator returns newest first per key,
            // so skip subsequent entries with the same key
            if last_key.as_ref() == Some(&entry.key) {
                deduped_count += 1;
                continue;
            }

            if batch_min_key.is_empty() {
                batch_min_key = entry.key.clone();
            }

            current_size += entry.key.len() as u64 + entry.value.len() as u64 + 16;
            // One clone kept for next-iteration dedup; the rest moves into the builder.
            let dedup_key = entry.key.clone();
            let sst_entry = match entry.kind {
                EntryKind::Put => Entry::put(entry.key, entry.value, entry.seq_no),
                EntryKind::Delete => Entry::delete(entry.key, entry.seq_no),
            };
            builder.add_owned(sst_entry);
            total_entries += 1;
            last_key = Some(dedup_key);

            // Flush SST when target size reached
            if current_size >= target_output_size {
                // Throttle: yield between SST flushes to avoid starving queries
                std::thread::sleep(std::time::Duration::from_millis(10));
                let id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
                let path = self
                    .options
                    .data_dir
                    .join(sst_file_name(target_level, id));
                tracing::info!(
                    "Merge flushing SST: current_size={} ({}MB)",
                    current_size,
                    current_size / 1024 / 1024
                );
                let sst = builder.build(&path)?;
                let metadata = fs::metadata(&path)?;
                new_ssts.push(SsTableInfo {
                    path,
                    size: metadata.len(),
                    min_key: batch_min_key.clone(),
                    max_key: sst.max_key().to_vec(),
                    max_seq: sst.max_seq_no(),
                });
                builder = SsTableBuilder::with_expected_entries(1 << 21);
                builder.set_compression_level(self.options.compression_level);
                current_size = 0;
                batch_min_key = Vec::new();
            }
        }

        // Flush remaining entries
        if !batch_min_key.is_empty() {
            let id = self.sst_counter.fetch_add(1, Ordering::Relaxed);
            let path = self
                .options
                .data_dir
                .join(sst_file_name(target_level, id));
            let sst = builder.build(&path)?;
            let metadata = fs::metadata(&path)?;
            new_ssts.push(SsTableInfo {
                path,
                size: metadata.len(),
                min_key: batch_min_key,
                max_key: sst.max_key().to_vec(),
                max_seq: sst.max_seq_no(),
            });
        }

        let new_count = new_ssts.len();
        let total_output_size: u64 = new_ssts.iter().map(|s| s.size).sum();

        tracing::info!(
            "Merge write complete: {} entries ({} deduped) → {} SSTs ({}MB total)",
            total_entries,
            deduped_count,
            new_count,
            total_output_size / 1024 / 1024
        );

        // No file-count win: drop outputs instead of splicing 4→4 forever.
        if new_count >= batch_size {
            tracing::warn!(
                level = target_level,
                before = batch_size,
                after = new_count,
                target = target_output_size,
                "small-file merge did not reduce file count — discarding outputs"
            );
            for sst in &new_ssts {
                retire_sst(&sst.path);
            }
            return Ok(());
        }

        // Replace small files with new larger files and schedule old ones for
        // deletion. Splice in place — never `sort_by(min_key)`, which would
        // destroy the insertion-order-is-age contract the read path needs.
        let evicted_small: Vec<PathBuf> = {
            let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            let small_paths: std::collections::HashSet<PathBuf> =
                small_files.iter().map(|s| s.path.clone()).collect();

            Self::splice_outputs(&mut levels, target_level, &small_files, new_ssts);

            // Retire merged-away inputs at splice time: a one-shot process
            // may exit before any later cleanup pass ever runs.
            for p in &small_paths {
                retire_sst(p);
            }
            small_paths.into_iter().collect()
        };
        self.notify_evicted(evicted_small);

        tracing::info!(
            "Small file merge batch complete (L{}): {} small files → {} larger files ({}MB)",
            target_level,
            batch_size,
            new_count,
            total_output_size / 1024 / 1024
        );

        Ok(())
    }

    /// A tombstone may be dropped only if no SST that survives outside the
    /// current merge can contain an older version of the key. Checking only
    /// deeper levels (the old behavior) resurrects deleted rows from
    /// same-level siblings and truncated next-level files.
    fn tombstone_safe_to_drop(key: &[u8], survivor_ranges: &[(Vec<u8>, Vec<u8>)]) -> bool {
        for (min_key, max_key) in survivor_ranges {
            if min_key.is_empty() && max_key.is_empty() {
                // Unknown bounds — be conservative.
                return false;
            }
            if key >= min_key.as_slice() && key <= max_key.as_slice() {
                return false;
            }
        }
        true
    }

    fn ranges_overlap(min_a: &[u8], max_a: &[u8], min_b: &[u8], max_b: &[u8]) -> bool {
        if min_a.is_empty() || max_a.is_empty() || min_b.is_empty() || max_b.is_empty() {
            return true;
        }
        min_a <= max_b && min_b <= max_a
    }

    /// Replace `batch` with `new_ssts` inside `levels[level_idx]`, preserving
    /// **insertion order = age order** (the read path's first-hit-wins contract).
    ///
    /// The merged output carries the newest versions of the batch's keys, so it
    /// belongs at the position of the batch's NEWEST member:
    /// - files inserted later (newer than the whole batch) stay after it and are
    ///   read first — correct, their versions win;
    /// - files inserted earlier (older than the whole batch) stay before it and
    ///   are read after — correct, the output's versions win;
    /// - files interleaved between batch members are older than the batch's
    ///   newest member, so the output must still be read before them.
    ///
    /// Never `sort_by(min_key)`: that rewires the list into key order and lets
    /// a stale Put file whose `min_key` sorts later beat a newer Tombstone.
    fn splice_outputs(
        levels: &mut Vec<Vec<SsTableInfo>>,
        level_idx: usize,
        batch: &[SsTableInfo],
        new_ssts: Vec<SsTableInfo>,
    ) {
        let batch_paths: std::collections::HashSet<&Path> =
            batch.iter().map(|s| s.path.as_path()).collect();
        // Position of the newest batch member in the current list.
        let mut newest_idx = 0usize;
        for (i, s) in levels[level_idx].iter().enumerate() {
            if batch_paths.contains(s.path.as_path()) {
                newest_idx = i;
            }
        }
        // Remove batch members; adjust the splice point by how many of them
        // sat at or before `newest_idx` (they will be gone when we insert).
        let mut insert_at = newest_idx;
        for (i, s) in levels[level_idx].iter().enumerate() {
            if i < newest_idx && batch_paths.contains(s.path.as_path()) {
                insert_at -= 1;
            }
        }
        levels[level_idx].retain(|s| !batch_paths.contains(s.path.as_path()));
        let insert_at = insert_at.min(levels[level_idx].len());
        for (i, sst) in new_ssts.into_iter().enumerate() {
            levels[level_idx].insert(insert_at + i, sst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use onto_core::Entry;
    use std::path::Path;
    use std::sync::mpsc;
    use tempfile::tempdir;

    fn build_sst(dir: &Path, name: &str, entries: Vec<Entry>) -> SsTableInfo {
        let path = dir.join(name);
        let mut builder = SsTableBuilder::new();
        let mut lo: Vec<u8> = Vec::new();
        let mut hi: Vec<u8> = Vec::new();
        for e in &entries {
            if lo.is_empty() || e.key < lo {
                lo = e.key.clone();
            }
            if hi.is_empty() || e.key > hi {
                hi = e.key.clone();
            }
        }
        for e in entries {
            builder.add_owned(e);
        }
        let sst = builder.build(&path).expect("build sst");
        let meta = std::fs::metadata(&path).expect("meta");
        SsTableInfo {
            path,
            size: meta.len(),
            min_key: lo,
            max_key: hi,
            max_seq: sst.max_seq_no(),
        }
    }

    fn read_winner(
        levels: &Arc<Mutex<Vec<Vec<SsTableInfo>>>>,
        key: &[u8],
    ) -> Option<Option<Vec<u8>>> {
        let lv = levels.lock().unwrap();
        for l in lv.iter() {
            for s in l.iter().rev() {
                let sst = SsTable::open(&s.path).expect("open");
                match sst.get_full(key).expect("get") {
                    Some((val, _, EntryKind::Put)) => return Some(Some(val)),
                    Some((_, _, EntryKind::Delete)) => return Some(None),
                    None => {}
                }
            }
        }
        None
    }

    /// Dump 10460 crash shape: a `(ptr=0x1, len=137)` key must be rejected
    /// with a snapshot before reaching a bare `==` dedup compare / memcmp.
    #[test]
    #[should_panic(expected = "compaction entry key: corrupt Vec header")]
    fn test_check_entry_bufs_rejects_dump_10460_shape() {
        // Fake the smashed header without owning a real allocation.
        let key: Vec<u8> = unsafe { Vec::from_raw_parts(0x1 as *mut u8, 137, 137) };
        let key = std::mem::ManuallyDrop::new(key);
        let value: Vec<u8> = Vec::new();
        CompactionWorker::check_entry_bufs(&key, &value, "test");
    }

    /// Output budget invariant: a batch of N inputs must end at ≤ N-1 files
    /// (the tail flush after the mid-stream cuts adds one output). N=2 must
    /// never split at all. Stronger goal: at most N/3 cuts so N=8 → ≤3
    /// outputs (real reduction, not N→N-1 slivers).
    #[test]
    fn test_midstream_cut_budget_guarantees_reduction() {
        for batch in 2..17usize {
            let mut cuts = 0;
            while CompactionWorker::midstream_cut_allowed(cuts, batch) {
                cuts += 1;
            }
            // cuts mid-stream + 1 tail output must stay strictly under batch
            assert!(
                cuts + 1 < batch,
                "batch={batch} allows {cuts} cuts + tail = {} outputs (>= input count)",
                cuts + 1
            );
            // At least 2:1 file-count reduction for multi-file batches.
            if batch >= 3 {
                assert!(
                    cuts + 1 <= batch / 2 + 1,
                    "batch={batch} allows {cuts} cuts + tail = {} outputs (want ≤{})",
                    cuts + 1,
                    batch / 2 + 1
                );
            }
        }
        // A pair never splits: one output for two inputs.
        assert!(!CompactionWorker::midstream_cut_allowed(0, 2));
        // A triple may cut once at most (1 + tail = 2 < 3).
        assert!(CompactionWorker::midstream_cut_allowed(0, 3));
        assert!(!CompactionWorker::midstream_cut_allowed(1, 3));
        // 8→≤3: at most 2 mid-stream cuts + tail.
        assert!(CompactionWorker::midstream_cut_allowed(0, 8));
        assert!(CompactionWorker::midstream_cut_allowed(1, 8));
        assert!(!CompactionWorker::midstream_cut_allowed(2, 8));
    }

    #[test]
    fn test_tombstone_span_detects_deletes() {
        let dir = tempdir().expect("tempdir");
        let t = build_sst(
            dir.path(),
            "T.sst",
            vec![
                Entry::put(b"a".to_vec(), b"1".to_vec(), 1),
                Entry::delete(b"k000".to_vec(), 1000),
                Entry::put(b"z".to_vec(), b"2".to_vec(), 2),
            ],
        );
        let span = CompactionWorker::tombstone_span(&t.path);
        assert_eq!(
            span,
            Some((b"k000".to_vec(), b"k000".to_vec())),
            "must detect delete keys"
        );
        let clean = build_sst(
            dir.path(),
            "C.sst",
            vec![Entry::put(b"a".to_vec(), b"1".to_vec(), 1)],
        );
        assert_eq!(CompactionWorker::tombstone_span(&clean.path), None);
    }

    /// Deterministic resurrection repro: a SMALL tombstone file and a BIG    /// same-key put file at the same level. Size-first selection merges the
    /// tombstone file alone, moving the tombstone DEEPER than the surviving
    /// put — level-order reads then resurrect the row. The placement fix
    /// must pull the shadowing put file into the merge instead.
    #[test]
    fn test_tombstone_not_placed_below_shadowing_put() {
        let dir = tempdir().expect("tempdir");

        // L1 file A: 20 puts incl. k000 (large file).
        let mut put_entries = Vec::new();
        for i in 0..20u32 {
            put_entries.push(Entry::put(
                format!("k{i:03}").into_bytes(),
                vec![b'v'; 500],
                10 + i as u64,
            ));
        }
        let a = build_sst(dir.path(), "L1_A.sst", put_entries);

        // L1 file T: one tombstone for k000 (tiny file — merges first).
        let t = build_sst(
            dir.path(),
            "L1_T.sst",
            vec![Entry::delete(b"k000".to_vec(), 1000)],
        );
        assert!(t.size < a.size, "test needs T smaller than A (size-first)");

        let levels: Arc<Mutex<Vec<Vec<SsTableInfo>>>> =
            Arc::new(Mutex::new(vec![Vec::new(), vec![t, a], Vec::new()]));

        let (_tx, rx) = mpsc::channel();
        let (ntx, _nrx) = mpsc::channel();
        let mut worker = CompactionWorker {
            levels: levels.clone(),
            options: StorageOptions {
                data_dir: dir.path().to_path_buf(),
                memtable_size_limit: 1024 * 1024,
                size_ratio: 2,
                ..Default::default()
            },
            sst_counter: Arc::new(AtomicU64::new(1000)),
            receiver: rx,
            notif_sender: Some(ntx),
            sst_cache: HashMap::new(),
            engine_cache: Arc::new(Mutex::new(HashMap::new())),
            cooldown_until: None,
            last_l6_merge: None,
            last_flush_at: None,
            no_win_streak: vec![0; 8],
            no_win_until: vec![None; 8],
            last_compact: vec![None; 8],
            debt: Arc::new(AtomicU64::new(0)),
            index_rebuild_done: Arc::new(AtomicBool::new(true)),
        };
        worker.compact_level(1).expect("compact");

        // The shadowing put file A must have been pulled INTO the merge:
        // L1 ends empty and the merged output lives at L2. Without the
        // placement fix A lingers at L1 and k000 resurrects.
        {
            let lv = levels.lock().unwrap();
            assert!(
                lv[1].is_empty(),
                "shadowing put file must join the tombstone merge; L1 still has {} files",
                lv[1].len()
            );
        }

        // k000 must NOT read back as a live Put. Two correct end states:
        // tombstone visible (Some(None)) or key fully absent (None).
        // Resurrection looks like Some(Some(_)).
        let w = read_winner(&levels, b"k000");
        assert!(
            !matches!(w, Some(Some(_))),
            "tombstone landed below a surviving put — row resurrected: {:?}",
            w
        );
        // Sibling puts from A must survive somewhere in the levels.
        assert_eq!(
            read_winner(&levels, b"k010"),
            Some(Some(vec![b'v'; 500])),
            "merge must not lose unrelated puts"
        );
    }

    /// L0 liveness: many mutually-overlapping L0 SSTs whose tombstones are
    /// shadowed by sibling L0 files. `compact_level(0)` defers every input
    /// (placement safety) and the level never drains. `merge_l0_self_batch`
    /// must cut file count in place without resurrecting deleted keys.
    #[test]
    fn test_l0_self_merge_thins_overcrowded_level() {
        let dir = tempdir().expect("tempdir");

        // 20 L0 files, same overlapping key span, each with a tombstone + puts.
        // The tombstone in file i is shadowed by puts in every other file, so
        // the L0→L1 placement guard would exclude all of them.
        let mut l0: Vec<SsTableInfo> = Vec::new();
        for f in 0..20u32 {
            let mut entries = Vec::new();
            // Shared tombstone first (d < u) so entries stay key-sorted —
            // SsTableBuilder requires sorted keys for get() to work.
            entries.push(Entry::delete(format!("d{f:03}").into_bytes(), 5 + f as u64));
            // Unique put per file so dedup can't erase the file's payload.
            entries.push(Entry::put(
                format!("u{f:03}").into_bytes(),
                vec![b'v'; 200],
                10 + f as u64,
            ));
            l0.push(build_sst(dir.path(), &format!("L0_{f}.sst"), entries));
        }
        let start_files = l0.len();
        assert!(start_files > 16, "test needs a crowded L0");

        let levels: Arc<Mutex<Vec<Vec<SsTableInfo>>>> =
            Arc::new(Mutex::new(vec![l0, Vec::new(), Vec::new()]));
        let (_tx, rx) = mpsc::channel();
        let (ntx, _nrx) = mpsc::channel();
        let mut worker = CompactionWorker {
            levels: levels.clone(),
            options: StorageOptions {
                data_dir: dir.path().to_path_buf(),
                memtable_size_limit: 1024 * 1024,
                size_ratio: 2,
                ..Default::default()
            },
            sst_counter: Arc::new(AtomicU64::new(1000)),
            receiver: rx,
            notif_sender: Some(ntx),
            sst_cache: HashMap::new(),
            engine_cache: Arc::new(Mutex::new(HashMap::new())),
            cooldown_until: None,
            last_l6_merge: None,
            last_flush_at: None,
            no_win_streak: vec![0; 8],
            no_win_until: vec![None; 8],
            last_compact: vec![None; 8],
            debt: Arc::new(AtomicU64::new(0)),
            index_rebuild_done: Arc::new(AtomicBool::new(true)),
        };

        worker.merge_self_batch_at(0).expect("self-merge");

        let after = levels.lock().unwrap()[0].len();
        assert!(
            after < start_files,
            "L0 self-merge must reduce file count: {} → {}",
            start_files,
            after
        );

        // No resurrection: every dXXX was deleted and stays deleted.
        for f in 0..20u32 {
            let w = read_winner(&levels, format!("d{f:03}").as_bytes());
            assert!(
                !matches!(w, Some(Some(_))),
                "deleted key d{:03} resurrected: {:?}",
                f,
                w
            );
        }
        // Unique puts must survive.
        for f in 0..20u32 {
            assert_eq!(
                read_winner(&levels, format!("u{f:03}").as_bytes()),
                Some(Some(vec![b'v'; 200])),
                "put u{:03} lost in self-merge",
                f
            );
        }
    }

    /// One-shot processes (edge-cli `run`) die right after their merge pass;
    /// merged-away inputs must be retired by the time the merge returns.
    /// Deferring them to `pending_deletions` for "the next try_compact" leaks
    /// them forever when that next pass never runs — field failure: 146
    /// byte-identical 10MB L0 outputs (1.4GB) stacked on one gateway.
    #[test]
    fn test_self_merge_retires_inputs_on_return() {
        let dir = tempdir().expect("tempdir");

        let mut l0: Vec<SsTableInfo> = Vec::new();
        for f in 0..20u32 {
            let mut entries = Vec::new();
            entries.push(Entry::delete(format!("d{f:03}").into_bytes(), 5 + f as u64));
            entries.push(Entry::put(
                format!("u{f:03}").into_bytes(),
                vec![b'v'; 200],
                10 + f as u64,
            ));
            l0.push(build_sst(dir.path(), &format!("L0_{f}.sst"), entries));
        }
        let inputs: Vec<PathBuf> = l0.iter().map(|s| s.path.clone()).collect();

        let levels: Arc<Mutex<Vec<Vec<SsTableInfo>>>> =
            Arc::new(Mutex::new(vec![l0, Vec::new(), Vec::new()]));
        let (_tx, rx) = mpsc::channel();
        let (ntx, _nrx) = mpsc::channel();
        let mut worker = CompactionWorker {
            levels: levels.clone(),
            options: StorageOptions {
                data_dir: dir.path().to_path_buf(),
                memtable_size_limit: 1024 * 1024,
                size_ratio: 2,
                ..Default::default()
            },
            sst_counter: Arc::new(AtomicU64::new(1000)),
            receiver: rx,
            notif_sender: Some(ntx),
            sst_cache: HashMap::new(),
            engine_cache: Arc::new(Mutex::new(HashMap::new())),
            cooldown_until: None,
            last_l6_merge: None,
            last_flush_at: None,
            no_win_streak: vec![0; 8],
            no_win_until: vec![None; 8],
            last_compact: vec![None; 8],
            debt: Arc::new(AtomicU64::new(0)),
            index_rebuild_done: Arc::new(AtomicBool::new(true)),
        };

        worker.merge_self_batch_at(0).expect("self-merge");

        // Simulate the one-shot process dying right here: whatever a follow-up
        // try_compact would have cleaned up must already be gone. Invariant:
        // an input spliced out of the levels must be retired from disk too.
        let still_listed: std::collections::HashSet<PathBuf> = {
            let lv = levels.lock().unwrap();
            lv.iter().flatten().map(|s| s.path.clone()).collect()
        };
        assert!(
            inputs.iter().any(|p| !still_listed.contains(p)),
            "sanity: the merge must consume part of the batch"
        );
        for p in &inputs {
            if still_listed.contains(p) {
                assert!(p.exists(), "listed input {p:?} must stay readable");
            } else {
                assert!(
                    !p.exists(),
                    "merged input {:?} must be retired at merge return \
                     (a one-shot process would leak it forever)",
                    p
                );
            }
        }
    }

    /// Deterministic repro of the flaky `test_tombstones_survive_compaction_no_resurrect`.
    ///
    /// Root cause chain:
    /// 1. `merge_small_files` picks the first N small SSTs by list order and
    ///    merges ONLY those — same-level siblings outside the batch survive.
    /// 2. It then `sort_by(min_key)`, rewiring the level into key order and
    ///    destroying the "insertion order = age order" contract the read path
    ///    relies on (`engine.rs:1505`: `iter().rev()` = newest first).
    /// 3. `get()` is first-hit-wins over `iter().rev()`, so after the sort an
    ///    older Put file whose `min_key` sorts later is read BEFORE a newer
    ///    Tombstone file whose `min_key` sorts earlier → deleted row resurrects.
    ///
    /// The flaky test hits this when the concurrent writer produces a small
    /// tombstone SST outside `merge_small_files`'s batch; whether it lands
    /// before/after the merged output in min_key order is timing-dependent.
    #[test]
    fn test_merge_small_files_must_not_resurrect_tombstone() {
        let dir = tempdir().expect("tempdir");

        // 5 small files (the merge batch). One holds the OLD Put k000.
        let mut l1: Vec<SsTableInfo> = Vec::new();
        for i in 0..4u32 {
            l1.push(build_sst(
                dir.path(),
                &format!("S{i}.sst"),
                vec![Entry::put(
                    format!("k1{i:03}").into_bytes(),
                    vec![b'v'; 400],
                    5 + i as u64,
                )],
            ));
        }
        l1.push(build_sst(
            dir.path(),
            "SP.sst",
            vec![Entry::put(b"k000".to_vec(), b"old".to_vec(), 10)],
        ));
        // 6th file — NOT in the batch (truncate(5) drops it). NEWER tombstone
        // for k000. min_key = a000 so it sorts BEFORE the merged output.
        l1.push(build_sst(
            dir.path(),
            "TD.sst",
            vec![
                Entry::put(b"a000".to_vec(), b"x".to_vec(), 20),
                Entry::delete(b"k000".to_vec(), 20),
            ],
        ));

        let levels: Arc<Mutex<Vec<Vec<SsTableInfo>>>> =
            Arc::new(Mutex::new(vec![Vec::new(), l1, Vec::new()]));
        let (_tx, rx) = mpsc::channel();
        let (ntx, _nrx) = mpsc::channel();
        let mut worker = CompactionWorker {
            levels: levels.clone(),
            options: StorageOptions {
                data_dir: dir.path().to_path_buf(),
                memtable_size_limit: 1024 * 1024,
                size_ratio: 2,
                ..Default::default()
            },
            sst_counter: Arc::new(AtomicU64::new(1000)),
            receiver: rx,
            notif_sender: Some(ntx),
            sst_cache: HashMap::new(),
            engine_cache: Arc::new(Mutex::new(HashMap::new())),
            cooldown_until: None,
            last_l6_merge: None,
            last_flush_at: None,
            no_win_streak: vec![0; 8],
            no_win_until: vec![None; 8],
            last_compact: vec![None; 8],
            debt: Arc::new(AtomicU64::new(0)),
            index_rebuild_done: Arc::new(AtomicBool::new(true)),
        };

        worker.merge_small_files().expect("merge_small_files");

        let w = read_winner(&levels, b"k000");
        assert!(
            !matches!(w, Some(Some(_))),
            "newer tombstone must beat older put after merge_small_files (got {:?})",
            w
        );
    }

    // ── L6 / self-merge liveness (2026-12-18 ontodb_clean: L6 262 files @ 51GB
    //    frozen, every pass "self-merge no-win" backoff) ──────────────────

    /// Repro shape from `E:\sembio\data\ontodb_clean`: L6 smallest files are
    /// ~156MB, `MAX_INPUT_BYTES=256MB` allowed only ONE file into the batch,
    /// `MIN_FILES=2` then rejected it — `merge_last_level_batch` returned
    /// silently and the caller recorded a no-win. A pair of large files must
    /// still form a batch (byte cap is a small-file OOM guard, not a reason
    /// to freeze the deepest level).
    #[test]
    fn test_pick_smallest_batch_forms_pair_of_large_files() {
        // 262 files, median 200MB — the production L6 shape.
        let sizes: Vec<u64> = (0..262).map(|i| {
            let mb = 156 + (i % 50) as u64;
            mb * 1024 * 1024
        }).collect();

        let picked = CompactionWorker::pick_smallest_batch(
            &sizes,
            8,
            256 * 1024 * 1024,
            2,
        );
        assert!(
            picked.len() >= 2,
            "large-file L6 must still form a min_files=2 batch, got {}",
            picked.len()
        );
        assert!(picked.len() <= 8, "max_files must hold");
        // Smallest first.
        for w in picked.windows(2) {
            assert!(sizes[w[0]] <= sizes[w[1]], "batch must stay size-ascending");
        }
    }

    /// A single oversized file must not block the batch when more files exist.
    #[test]
    fn test_pick_smallest_batch_never_empty_with_enough_files() {
        let sizes = vec![
            300 * 1024 * 1024,
            300 * 1024 * 1024,
            400 * 1024 * 1024,
        ];
        let picked = CompactionWorker::pick_smallest_batch(
            &sizes,
            8,
            256 * 1024 * 1024,
            2,
        );
        assert_eq!(picked.len(), 2, "must pick min_files even over the byte cap");
    }

    /// Tiny files still honor the byte cap after min_files is met.
    #[test]
    fn test_pick_smallest_batch_byte_cap_after_min_files() {
        let sizes = vec![10u64; 20]; // 20 × 10 B
        let picked = CompactionWorker::pick_smallest_batch(&sizes, 8, 25, 2);
        // min_files=2 always taken; then 10+10=20, next 10 would make 30>25.
        assert_eq!(picked.len(), 2);
    }

    /// Fewer than min_files available → no batch (same as before).
    #[test]
    fn test_pick_smallest_batch_rejects_short_level() {
        let sizes = vec![100u64];
        let picked = CompactionWorker::pick_smallest_batch(&sizes, 8, 256 * 1024 * 1024, 2);
        assert!(picked.is_empty());
    }

    /// The old `est_outputs = raw/cut + 1` formula ignored the mid-stream
    /// output budget and skipped every large batch (L2/L5: 8 files @ 764MB
    /// → est_outputs=8 → skip forever). A budgeted merge of N≥2 always
    /// reduces count — it must not be pre-skipped.
    #[test]
    fn test_self_merge_futility_allows_budgeted_reduction() {
        // Production no-win line: files=8 disk_mb=764.
        let disk = 764 * 1024 * 1024u64;
        assert!(
            !CompactionWorker::self_merge_futility_skip(8, disk),
            "8-file 764MB batch must not be futility-skipped; midstream budget guarantees 8→≤7"
        );
        assert!(!CompactionWorker::self_merge_futility_skip(2, 500 * 1024 * 1024));
        assert!(CompactionWorker::self_merge_futility_skip(1, disk), "single file cannot merge");
        assert!(CompactionWorker::self_merge_futility_skip(0, 0));
    }

    /// Budget invariant is the real guarantee: N inputs → ≤ N-1 outputs.
    #[test]
    fn test_midstream_budget_beats_stale_est_outputs() {
        // Old formula on the production batch:
        let batch_len = 8usize;
        let est_raw = (764 * 1024 * 1024u64).saturating_mul(3);
        let max_outputs = (batch_len as u64 - 1).max(1);
        let target = (est_raw / max_outputs).clamp(256 * 1024 * 1024, 320 * 1024 * 1024);
        let est_outputs = est_raw / target + 1;
        // The stale check would skip this batch…
        assert!(
            est_outputs as usize >= batch_len,
            "precondition: stale formula treats this batch as futile"
        );
        // …but the cut budget still guarantees a win.
        let mut cuts = 0;
        while CompactionWorker::midstream_cut_allowed(cuts, batch_len) {
            cuts += 1;
        }
        assert!(
            cuts + 1 < batch_len,
            "budgeted merge of {batch_len} must end at ≤ {} outputs",
            batch_len - 1
        );
    }
}
