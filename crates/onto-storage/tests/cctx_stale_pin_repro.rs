//! Repro + regression for CCtx stale-pin dangling write (heap corruption).
//!
//! Root cause (2026-12-19 定案): `zstd::bulk::Compressor::compress_to_buffer`
//! forwards to `ZSTD_compress2`, which forces `inBufferMode/outBufferMode =
//! ZSTD_bm_stable`. zstd therefore pins caller `src`/`dst` (and window-derived
//! pointers into `src`) across calls. Production code recycled the CCtx every
//! 32 blocks while passing throwaway temporary `src`/`dst` — a contract
//! violation. The next call reads/writes through the dangling pins into a
//! freed block that the allocator has reused (BinaryHeap `Vec<HeapEntry>`
//! buffer) → `HeapEntry key Vec is corrupt`.
//!
//! Plan ③ (调用方缓冲稳定化): compress scratch must live as long as the CCtx.
//!
//! These tests:
//! 1. Quarantine every freed allocation and scan for post-free scribbles
//!    (deterministic UAF-write detection in this test binary only).
//! 2. Drive the production compress paths (`tsm::compress_block` and
//!    `SsTableBuilder::flush_block`) with the recycle pattern + heap churn.
//! 3. Mechanism guard: throwaway buffers with a recycled `Compressor` are
//!    the exact contract violation; the production path must not exhibit it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Mutex;

// ── Quarantine allocator (test binary only) ──────────────────────────────
//
// On dealloc: paint the block with 0xDD and leak it into a quarantine list
// instead of returning it to the system allocator. A later write through a
// stale pin shows up as a byte that is no longer 0xDD.

struct QuarantineAlloc;

static QUARANTINE: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

fn quarantine_len() -> usize {
    QUARANTINE.lock().expect("quarantine lock").len()
}

/// Scan quarantined blocks for anything that is no longer 0xDD.
fn scan_quarantine_for_scribbles() -> Vec<(usize, usize, usize)> {
    let q = QUARANTINE.lock().expect("quarantine lock");
    let mut hits = Vec::new();
    for &(ptr, size) in q.iter() {
        if size == 0 || ptr == 0 {
            continue;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
        if let Some(off) = slice.iter().position(|&b| b != 0xDD) {
            hits.push((ptr, size, off));
        }
    }
    hits
}

unsafe impl GlobalAlloc for QuarantineAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if !ptr.is_null() && layout.size() > 0 {
            unsafe { std::ptr::write_bytes(ptr, 0xDD, layout.size()) };
            QUARANTINE
                .lock()
                .expect("quarantine lock")
                .push((ptr as usize, layout.size()));
        }
        // Intentionally leak: the block must stay mapped so a stale-pin
        // write is observable instead of silently landing on a new alloc.
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // Forward to system. Old block (on move) is freed internally by
        // System.realloc and is not quarantined — acceptable for this test.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: QuarantineAlloc = QuarantineAlloc;

fn assert_no_stale_pin_writes(context: &str) {
    let hits = scan_quarantine_for_scribbles();
    if !hits.is_empty() {
        let sample: Vec<String> = hits
            .iter()
            .take(5)
            .map(|(ptr, size, off)| {
                format!("ptr=0x{ptr:x} size={size} first_dirty_off={off}")
            })
            .collect();
        panic!(
            "stale-pin UAF write detected ({context}): {} block(s) scribbled after free; e.g. {}",
            hits.len(),
            sample.join("; ")
        );
    }
}

// ── Heap churn (BinaryHeap-like Vec traffic) ─────────────────────────────

fn churn_heap(rounds: usize) {
    let mut live: Vec<Vec<u8>> = Vec::with_capacity(64);
    for r in 0..rounds {
        let size = 24 + (r % 17) * 8;
        let mut v = Vec::with_capacity(size);
        v.resize(size, 0x11);
        live.push(v);
        if live.len() > 32 {
            let old = live.remove(0);
            // Drop → dealloc → quarantined (paint 0xDD).
            drop(old);
        }
        // Mimic HeapEntry { key: Vec<u8>, ... } header smash surface.
        let mut key = Vec::with_capacity(8 + (r % 5));
        key.extend_from_slice(&[0x22; 8]);
        drop(key);
    }
}

fn compressible_block(seed: u8, len: usize) -> Vec<u8> {
    // Repetitive enough for zstd window matching across calls, distinct
    // enough that a silent corruption is unlikely to round-trip.
    let mut v = Vec::with_capacity(len);
    for i in 0..len {
        v.push(seed.wrapping_add((i % 64) as u8));
    }
    v
}

// ── Production path: tsm::compress_block ─────────────────────────────────

#[test]
fn tsm_compress_block_recycled_cctx_no_stale_pin_write() {
    // > RECYCLE_AFTER (32) so the CCtx is actually recycled mid-test, and
    // also many more so the recycled CCtx is itself reused.
    const ROUNDS: usize = 96;
    let before = quarantine_len();

    let mut outputs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for i in 0..ROUNDS {
        let raw = compressible_block((i % 5) as u8, 4096 + (i % 3) * 128);
        let compressed = onto_storage::tsm::compress_block(&raw);

        // Drop the previous round's buffers (throwaway src/dst pattern)
        // before the next compress on the same thread.
        if outputs.len() >= 2 {
            let (old_raw, old_cmp) = outputs.remove(0);
            drop(old_raw);
            drop(old_cmp);
        }
        churn_heap(16);
        outputs.push((raw, compressed));
    }

    // Drain remaining outputs so their frees are quarantined too.
    outputs.clear();
    assert!(quarantine_len() > before, "expected quarantined frees");
    assert_no_stale_pin_writes("tsm::compress_block recycle");

    // Round-trip must still be intact.
    let raw = compressible_block(7, 8192);
    let compressed = onto_storage::tsm::compress_block(&raw);
    let back = onto_storage::tsm::decompress_block(&compressed).expect("decompress");
    assert_eq!(raw, back);
}

// ── Production path: SsTableBuilder::flush_block ────────────────────────

#[test]
fn sstable_flush_block_recycled_cctx_no_stale_pin_write() {
    use onto_core::Entry;
    use onto_storage::lsm::sstable::SsTableBuilder;
    use tempfile::tempdir;

    const BUILDS: usize = 12;
    const ENTRIES_PER_BUILD: usize = 200;
    let before = quarantine_len();
    let dir = tempdir().expect("tempdir");

    for b in 0..BUILDS {
        let mut builder = SsTableBuilder::new();
        builder.set_compression_level(3);
        for i in 0..ENTRIES_PER_BUILD {
            let key = format!("k/{b:03}/{i:05}").into_bytes();
            let val = compressible_block((i % 7) as u8, 256 + (i % 5) * 32);
            builder.add(&Entry::put(key, val, (b as u64) << 32 | i as u64));
        }
        let path = dir.path().join(format!("repro_{b:03}.sst"));
        let table = std::sync::Arc::new(builder.build(&path).expect("build sst"));

        // Heap churn between builders — the thread-local CCtx outlives each
        // builder's `current_block` / compress scratch.
        churn_heap(24);

        // Spot-check iteration so a smashed block header would surface.
        let mut it = table.iter().expect("iter");
        let mut n = 0usize;
        while it.is_valid() {
            let _ = it.key();
            let _ = it.value();
            it.next();
            n += 1;
        }
        assert_eq!(n, ENTRIES_PER_BUILD, "build {b} entry count");
    }

    assert!(quarantine_len() > before, "expected quarantined frees");
    assert_no_stale_pin_writes("SsTableBuilder::flush_block recycle");
}

// ── Mechanism: throwaway buffers violate ZSTD_bm_stable ─────────────────
//
// Same API as production (`Compressor::compress_to_buffer` → `ZSTD_compress2`)
// with the same throwaway src/dst pattern. After the first call we paint the
// freed buffers 0xDD (via the quarantine allocator on drop). The next call on
// the *same* recycled compressor must not write those blocks. This is the
// contract violation production used to hit; plan ③ keeps scratch alive so
// the production helper never looks like this.

#[test]
fn mechanism_throwaway_buffers_recycled_compressor_no_stale_pin_write() {
    use zstd::bulk::Compressor;

    let before = quarantine_len();
    let mut compressor = Compressor::new(3).expect("compressor");

    for i in 0..40usize {
        let raw = compressible_block((i % 4) as u8, 4096);
        let bound = zstd::zstd_safe::compress_bound(raw.len());
        // Throwaway dst — allocated and freed every call (production bug shape).
        let mut dst = vec![0u8; bound];
        let n = compressor
            .compress_to_buffer(&raw, &mut dst)
            .expect("compress");
        dst.truncate(n);
        drop(raw);
        drop(dst);
        churn_heap(8);
    }

    assert!(quarantine_len() > before, "expected quarantined frees");
    assert_no_stale_pin_writes("throwaway src/dst + recycled Compressor");
}

// ── After plan ③: production helper must keep scratch with the CCtx ─────
//
// This test pins the lifetime invariant: whatever `compress_block` /
// `flush_block` pass to zstd must still be allocated while the thread-local
// compressor lives. We observe that indirectly — after the fix the
// production path is quiet under the quarantine scan even under churn,
// which the tests above already cover. The explicit helper-level check
// lives in the unit tests next to the stable-scratch implementation.
