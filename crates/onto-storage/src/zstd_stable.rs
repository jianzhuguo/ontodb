//! Plan ③ — caller-side buffer stabilization for zstd CCtx reuse.
//!
//! `zstd::bulk::Compressor::compress_to_buffer` forwards to `ZSTD_compress2`,
//! which forces `inBufferMode/outBufferMode = ZSTD_bm_stable`. zstd then pins
//! caller `src`/`dst` (and window-derived pointers into `src`) for the lifetime
//! of the CCtx. Production recycles that CCtx every [`RECYCLE_AFTER`] blocks
//! on a thread-local, so every buffer handed to zstd must live exactly as long
//! as the slot that owns the compressor — not as a per-call temporary.
//!
//! This module keeps `src`/`dst` scratch in the same thread-local slot as the
//! `Compressor`, so they are dropped together (pins die with the CCtx) and
//! never outlive it nor get freed while it is still reused. Callers receive a
//! fresh `Vec` copy and may free it immediately.

use std::cell::RefCell;

/// Bound on CCtx reuse. Warm workspace matters (fresh CCtx per block made a
/// 100-row SELECT take 157s); this caps stale-state exposure. When the slot
/// is recycled, compressor + scratch die together.
const RECYCLE_AFTER: u32 = 32;

/// Extra output slack so `ZSTD_wildcopy` cannot store past the allocation.
/// Matches the decompress-side margin (dump 3724: 64 bytes was not enough).
pub(crate) const ZSTD_WILDCOPY_MARGIN: usize = 4096;

/// Guard bytes after the wildcopy slack.
pub(crate) const ZSTD_GUARD_CANARY: [u8; 16] = [
    0xC5, 0x9A, 0x3B, 0x71, 0xE2, 0x4D, 0x88, 0x16, 0x5F, 0xA3, 0x0C, 0xD7, 0x64, 0x29, 0xB1, 0x7E,
];

struct CompressSlot {
    compressor: zstd::bulk::Compressor<'static>,
    level: i32,
    /// Stable src scratch. Window pins from `ZSTD_compress2` point here.
    src: Vec<u8>,
    /// Stable dst scratch. Stable-output pin (if any) points here.
    dst: Vec<u8>,
    uses: u32,
}

thread_local! {
    static SLOT: RefCell<Option<CompressSlot>> = const { RefCell::new(None) };
}

fn dst_need_for(src_len: usize) -> usize {
    let bound = zstd::zstd_safe::compress_bound(src_len);
    bound
        .saturating_add(ZSTD_WILDCOPY_MARGIN)
        .saturating_add(ZSTD_GUARD_CANARY.len())
}

/// Compress `data` through a thread-local CCtx whose src/dst scratch live and
/// die with that CCtx.
///
/// Returns `None` on compressor init failure or compress error — callers fall
/// back to a raw/uncompressed representation.
pub(crate) fn compress_stable(data: &[u8], level: i32) -> Option<Vec<u8>> {
    if level <= 0 {
        return None;
    }
    SLOT.with(|cell| {
        let mut slot = cell.borrow_mut();

        let dst_need = dst_need_for(data.len());
        // Growing scratch would realloc and dangle the previous call's pins.
        // Recycle the whole slot (compressor + scratch) so pins die with it.
        let must_recreate = match slot.as_ref() {
            None => true,
            Some(s) => {
                s.level != level
                    || s.uses >= RECYCLE_AFTER
                    || s.src.capacity() < data.len()
                    || s.dst.capacity() < dst_need
            }
        };
        if must_recreate {
            *slot = None;
            let mut src = Vec::new();
            src.reserve(data.len().max(4096));
            let mut dst = Vec::new();
            dst.reserve(dst_need);
            let compressor = match zstd::bulk::Compressor::new(level) {
                Ok(c) => c,
                Err(_) => return None,
            };
            *slot = Some(CompressSlot {
                compressor,
                level,
                src,
                dst,
                uses: 0,
            });
        }

        let s = slot.as_mut()?;
        s.uses += 1;

        // Copy into scratch that outlives this call. Capacity is sufficient
        // (checked above) so `extend_from_slice` does not realloc.
        s.src.clear();
        s.src.extend_from_slice(data);

        let bound = zstd::zstd_safe::compress_bound(s.src.len());
        let canary_start = bound;
        let alloc = dst_need_for(s.src.len());
        if s.dst.len() < alloc {
            // Should not happen (capacity checked); keep the canary layout.
            s.dst.resize(alloc, 0);
        }
        s.dst[canary_start.saturating_add(ZSTD_WILDCOPY_MARGIN)..alloc]
            .copy_from_slice(&ZSTD_GUARD_CANARY);

        let result = s
            .compressor
            .compress_to_buffer(s.src.as_slice(), &mut s.dst[..bound]);

        LAST_IO.with(|c| {
            c.set(Some((
                s.src.as_ptr() as usize,
                s.src.len(),
                s.dst.as_ptr() as usize,
                bound,
            )));
        });

        if s.dst[canary_start.saturating_add(ZSTD_WILDCOPY_MARGIN)..alloc] != ZSTD_GUARD_CANARY[..]
        {
            tracing::warn!(
                "zstd compress smashed guard canary (src_len={}) — dropping CCtx slot",
                s.src.len()
            );
            *slot = None;
            return None;
        }
        match result {
            Ok(n) if n <= bound => {
                // Caller-owned copy. The real dst scratch stays in the slot.
                Some(s.dst[..n].to_vec())
            }
            Ok(_) | Err(_) => {
                // Drop the slot: a failed compress can leave zstd 1.5.7
                // workspace half-reserved.
                *slot = None;
                None
            }
        }
    })
}

/// Test-only: current scratch addresses and use count for this thread.
///
/// `None` when the slot is empty. Used to pin the lifetime invariant —
/// scratch must not move or be freed while the compressor is reused.
#[cfg(test)]
pub(crate) fn debug_scratch_state() -> Option<(usize, usize, u32, i32)> {
    SLOT.with(|cell| {
        cell.borrow().as_ref().map(|s| {
            (
                s.src.as_ptr() as usize,
                s.dst.as_ptr() as usize,
                s.uses,
                s.level,
            )
        })
    })
}

/// Last compress I/O addresses on this thread (write-site forensics).
/// `(src_ptr, src_len, dst_ptr, dst_len)`.
pub(crate) fn last_compress_io() -> Option<(usize, usize, usize, usize)> {
    LAST_IO.with(|c| c.get())
}

thread_local! {
    static LAST_IO: std::cell::Cell<Option<(usize, usize, usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add((i % 64) as u8)).collect()
    }

    #[test]
    fn roundtrip_through_stable_scratch() {
        let raw = payload(3, 4096);
        let compressed = compress_stable(&raw, 3).expect("compress");
        let back = zstd::bulk::decompress(&compressed, raw.len()).expect("decompress");
        assert_eq!(back, raw);
    }

    #[test]
    fn scratch_addresses_stable_while_slot_reused() {
        // Same-size payloads → same scratch capacities → no recycle from
        // growth. Addresses must not change (plan ③ invariant).
        let a = payload(1, 2048);
        compress_stable(&a, 3).expect("compress 1");
        let (src1, dst1, uses1, _) = debug_scratch_state().expect("slot");
        assert_eq!(uses1, 1);

        for i in 0..10 {
            let raw = payload(1 + i, 2048);
            compress_stable(&raw, 3).expect("compress loop");
        }
        let (src2, dst2, uses2, _) = debug_scratch_state().expect("slot");
        assert_eq!(src1, src2, "src scratch must not move while CCtx is reused");
        assert_eq!(dst1, dst2, "dst scratch must not move while CCtx is reused");
        assert!(uses2 >= 11);
    }

    #[test]
    fn scratch_and_cctx_drop_together_on_recycle() {
        let raw = payload(2, 1024);
        compress_stable(&raw, 3).expect("compress");
        let (_, _, uses1, _) = debug_scratch_state().expect("slot");
        assert_eq!(uses1, 1);

        // Burn enough uses to force RECYCLE_AFTER.
        for i in 0..RECYCLE_AFTER {
            let raw = payload(2 + (i as u8), 1024);
            compress_stable(&raw, 3).expect("compress burn");
        }
        // Slot was replaced: use count restarts. Compressor + scratch are
        // dropped together (old pins die with the old CCtx); the allocator
        // may hand back the same address, so we do not assert pointer
        // inequality — only that the slot was recreated.
        let (_, _, uses2, _) = debug_scratch_state().expect("slot");
        assert_eq!(
            uses2, 1,
            "recycle must recreate the slot (uses restart at 1)"
        );
    }

    #[test]
    fn growth_recycles_slot_instead_of_reallocating_scratch() {
        let small = payload(5, 512);
        compress_stable(&small, 3).expect("compress small");
        let (src1, dst1, _, _) = debug_scratch_state().expect("slot");

        // Much larger payload needs more scratch. Realloc would dangle pins,
        // so the slot must be recreated wholesale.
        let big = payload(5, 256 * 1024);
        let out = compress_stable(&big, 3).expect("compress big");
        let back = zstd::bulk::decompress(&out, big.len()).expect("decompress");
        assert_eq!(back, big);

        let (src2, dst2, _, _) = debug_scratch_state().expect("slot");
        assert_ne!(src1, src2, "growth must replace src scratch");
        assert_ne!(dst1, dst2, "growth must replace dst scratch");
    }

    #[test]
    fn level_change_recycles_slot() {
        compress_stable(&payload(9, 256), 3).expect("l3");
        let (_, _, _, lvl) = debug_scratch_state().expect("slot");
        assert_eq!(lvl, 3);
        compress_stable(&payload(9, 256), 1).expect("l1");
        let (_, _, _, lvl) = debug_scratch_state().expect("slot");
        assert_eq!(lvl, 1);
    }

    #[test]
    fn non_positive_level_is_rejected() {
        assert!(compress_stable(&payload(0, 16), 0).is_none());
        assert!(compress_stable(&payload(0, 16), -1).is_none());
    }
}
