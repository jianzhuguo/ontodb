//! Multi-process regression tests for one shared data dir.
//!
//! Two processes on one data dir used to mint the same `L{level}_{id}.sst`
//! and tear each other's `.sst.tmp` (field failure: `block index CRC
//! mismatch`, zeroed CRC on `L0_3877.sst`), rewrite one shared `wal.log`
//! over each other's unflushed entries, and mint colliding sequence numbers.
//! Fixes under test: process-nonce file names, O_EXCL build temps,
//! per-process WALs with cross-process recovery, time-ordered pid-tagged
//! seqs, and retire-to-`.dead` compaction.

use std::env;
use std::process::Command;

use onto_storage::engine::LsmEngine;
use onto_storage::options::StorageOptions;

const FLUSH_TEST: &str = "concurrent_process_flushes_do_not_corrupt";
const WAL_TEST: &str = "wal_entries_recover_across_processes";
const CHILDREN: usize = 4;
const KEYS_PER_CHILD: usize = 50;

fn open_engine(dir: &std::path::Path) -> LsmEngine {
    let options = StorageOptions {
        data_dir: dir.to_path_buf(),
        memtable_size_limit: 1024 * 1024,
        ..Default::default()
    };
    LsmEngine::open(options).expect("engine must open")
}

fn spawn_child(test_name: &str, dir: &std::path::Path, child_id: usize, mode: &str) -> std::process::Child {
    Command::new(env::current_exe().expect("should be valid"))
        .args(["--exact", test_name])
        .env("ONTODB_SST_CHILD_DIR", dir)
        .env("ONTODB_SST_CHILD_ID", child_id.to_string())
        .env("ONTODB_SST_CHILD_MODE", mode)
        .spawn()
        .expect("spawn child writer")
}

/// Child writers run inside the same test binary (selected via env vars).
enum ChildMode {
    /// open → put unique keys → put shared key → flush → exit.
    Flush,
    /// open → put keys → forget the engine (no flush, no Drop) → exit.
    /// Entries survive only in this process's WAL; a peer's engine open must
    /// replay them.
    Forget,
}

fn run_child(mode: ChildMode, dir: &str, child_id: usize) {
    let engine = open_engine(std::path::Path::new(dir));
    for j in 0..KEYS_PER_CHILD {
        let key = format!("k{child_id}_{j:04}");
        engine
            .put(key.into_bytes(), format!("v{child_id}_{j}").into_bytes())
            .expect("put must succeed");
    }
    match mode {
        ChildMode::Flush => {
            // Stagger the shared-key write so the last child is the latest
            // writer and must win the seq-based merge.
            std::thread::sleep(std::time::Duration::from_millis(200 * child_id as u64));
            engine
                .put(b"shared".to_vec(), format!("v{child_id}").into_bytes())
                .expect("put must succeed");
            engine.flush().expect("flush must succeed");
        }
        ChildMode::Forget => {
            // Let the 100ms WAL sync thread push the batched buffer to disk
            // (the documented durability window); then leak the engine to
            // exit without a memtable flush or Drop-time WAL cleanup.
            std::thread::sleep(std::time::Duration::from_millis(500));
            std::mem::forget(engine);
        }
    }
}

fn child_dispatch(test_name: &str) -> Option<()> {
    let dir = env::var("ONTODB_SST_CHILD_DIR").ok()?;
    let child_id: usize = env::var("ONTODB_SST_CHILD_ID")
        .expect("child id required")
        .parse()
        .expect("child id must be a number");
    let mode = env::var("ONTODB_SST_CHILD_MODE").unwrap_or_default();
    match (test_name, mode.as_str()) {
        (FLUSH_TEST, _) => run_child(ChildMode::Flush, &dir, child_id),
        (WAL_TEST, _) => run_child(ChildMode::Forget, &dir, child_id),
        _ => {}
    }
    Some(())
}

#[test]
fn concurrent_process_flushes_do_not_corrupt() {
    if child_dispatch(FLUSH_TEST).is_some() {
        return;
    }

    let dir = tempfile::tempdir().expect("should be valid");
    let dir_path = dir.path().to_path_buf();

    // Overlapping the children maximizes the chance of name/tmp collisions.
    let children: Vec<_> = (0..CHILDREN)
        .map(|i| spawn_child(FLUSH_TEST, &dir_path, i, "flush"))
        .collect();
    let child_failures: Vec<String> = children
        .into_iter()
        .enumerate()
        .filter_map(|(i, mut child)| {
            let status = child.wait().expect("wait child writer");
            if status.success() {
                None
            } else {
                Some(format!("child {i}: {status:?}"))
            }
        })
        .collect();
    assert!(
        child_failures.is_empty(),
        "child writers failed: {child_failures:?}"
    );

    // A torn SST makes LsmEngine::open fail inside load_sstables.
    let engine = open_engine(&dir_path);

    // Unique names: one L0 file per child flush. Colliding names would
    // collapse these into fewer files.
    let sst_count = std::fs::read_dir(&dir_path)
        .expect("should be valid")
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "sst"))
        .count();
    assert!(
        sst_count >= CHILDREN,
        "expected >= {CHILDREN} SST files (one per process), found {sst_count}"
    );

    for i in 0..CHILDREN {
        for j in 0..KEYS_PER_CHILD {
            let key = format!("k{i}_{j:04}");
            assert!(
                engine.get(key.as_bytes()).expect("get must succeed").is_some(),
                "lost key {key}"
            );
        }
    }

    // Every child wrote `shared`; the last child wrote it ~600ms after the
    // first, so its time-ordered seq must win the merge deterministically.
    let winner = engine
        .get(b"shared")
        .expect("get must succeed")
        .expect("shared key must survive");
    assert_eq!(
        winner,
        format!("v{}", CHILDREN - 1).into_bytes(),
        "the latest writer of a key must win the seq-based merge"
    );
}

#[test]
fn wal_entries_recover_across_processes() {
    if child_dispatch(WAL_TEST).is_some() {
        return;
    }

    let dir = tempfile::tempdir().expect("should be valid");
    let dir_path = dir.path().to_path_buf();

    // The child exits without flushing: its entries exist only in its own
    // per-process WAL (`wal.{nonce}.log`).
    let mut child = spawn_child(WAL_TEST, &dir_path, 0, "forget");
    let status = child.wait().expect("wait child writer");
    assert!(status.success(), "child writer failed: {status:?}");

    // A peer opening the data dir must replay the dead writer's WAL.
    let engine = open_engine(&dir_path);
    for j in 0..KEYS_PER_CHILD {
        let key = format!("k0_{j:04}");
        assert!(
            engine.get(key.as_bytes()).expect("get must succeed").is_some(),
            "WAL-recoverable key lost: {key}"
        );
    }
}
