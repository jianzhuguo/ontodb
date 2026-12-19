// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Heap-pointer and Vec sanity guards.
//!
//! A `Vec` with `len > 0 && cap == 0` is an impossible allocation (dangling
//! `ptr` like `0x1`). Dereferencing it takes the process down mid-compaction
//! or mid-flush. Same for non-heap pointers that show up where a node/child
//! pointer should be (observed as `rdi=0x80` AV in `persist_immutable_to_sst`).

/// A pointer that could be a live Rust heap allocation on this process.
///
/// Rejects null, `Vec::new()` dangling (`0x1`), small integers (lengths
/// mis-read as pointers), and non-canonical / kernel-looking values.
pub fn is_plausible_heap_ptr(p: usize) -> bool {
    // User-space heap on Windows x64 sits well above 64KB and below the
    // canonical high half. Keep the band wide to avoid false negatives.
    (0x10000..0x0000_7FFF_FFFF_FFFF).contains(&p)
}

/// `Vec` is safe to read if it is empty (no deref) or has a real allocation.
pub fn vec_is_safe(v: &[u8]) -> bool {
    v.is_empty() || is_plausible_heap_ptr(v.as_ptr() as usize)
}

/// True when a `Vec` has the impossible shape `len > 0 && cap == 0`.
///
/// `Vec::new()` is `(ptr=dangling, cap=0, len=0)` — safe. The dangerous
/// shape is `len > 0` with no allocation; `as_slice()` on it is UB.
pub fn vec_is_dangling(v: &Vec<u8>) -> bool {
    v.capacity() == 0 && !v.is_empty()
}

/// True when `(ptr, cap, len)` can describe real, readable bytes.
///
/// Covers the impossible allocation shapes seen in the heap-corruption
/// crashes:
/// - `cap == 0 && len > 0` — dangling `Vec::new()` pointer carrying data;
/// - `cap > 0` but `ptr` is a sentinel / non-canonical value — the 19420
///   crash shape `(ptr=0x1, cap=8, len=6)`, which passed every `cap == 0`
///   guard and went straight into `memcpy` on address `0x1`;
/// - `cap == usize::MAX` — the `None`-marker encoding that a naive
///   `len <= cap` check accepts;
/// - `len > cap`.
///
/// Empty (`len == 0`) is always coherent: nothing is ever dereferenced, and
/// `Vec::new()`'s dangling `0x1` pointer is legal in that state.
pub fn vec_header_coherent(ptr: usize, cap: usize, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    if cap == usize::MAX || len > cap {
        return false;
    }
    // Implies canonical x86-64: the band is strictly below 2^47, so bits
    // 63:48 are zero and the sign-extension check can never trip.
    is_plausible_heap_ptr(ptr)
}

/// Bytes of `v`, panicking with a snapshot when the Vec header is in an
/// impossible state.
///
/// Per the fail-fast ruling (2026-10-28): corrupt-buffer guards must panic
/// with a snapshot rather than degrade to `&[]`. An empty key/value silently
/// emitted into compaction output reorders or wrongly dedups rows and poisons
/// SSTables — worse for a database than a crash. A legitimate empty `Vec`
/// (including `Vec::new()`) still reads as an empty slice.
#[track_caller]
pub fn checked_vec<'a>(v: &'a Vec<u8>, what: &str, ctx: &str) -> &'a [u8] {
    let (ptr, cap, len) = (v.as_ptr() as usize, v.capacity(), v.len());
    if !vec_header_coherent(ptr, cap, len) {
        panic!(
            "{what}: corrupt Vec header ({ctx}) ptr={ptr:#x} cap={cap} len={len} \
             canonical={} plausible={} — refusing to read",
            matches!(ptr >> 47, 0 | 0x1ffff),
            is_plausible_heap_ptr(ptr),
        );
    }
    v.as_slice()
}

/// Bytes of a slice, panicking with a snapshot when a non-empty slice sits at
/// an implausible address (sentinel `0x1`, small integer, non-canonical).
#[track_caller]
pub fn checked_slice<'a>(s: &'a [u8], what: &str, ctx: &str) -> &'a [u8] {
    let (ptr, len) = (s.as_ptr() as usize, s.len());
    if len > 0 && !is_plausible_heap_ptr(ptr) {
        panic!("{what}: corrupt slice ({ctx}) ptr={ptr:#x} len={len} — refusing to read",);
    }
    s
}

/// Validate a child / next node pointer before following it.
/// Returns `Err` with a short label when the pointer looks like a length,
/// a tag, or a dangling value rather than a heap node.
#[inline]
pub fn check_node_ptr(p: usize, what: &str) -> Result<usize, String> {
    if is_plausible_heap_ptr(p) {
        Ok(p)
    } else {
        Err(format!(
            "{what}: pointer 0x{p:X} is not a plausible heap node \
             (len/tag/small-int mis-read as pointer?)"
        ))
    }
}

/// Guard a `Vec` before cloning / slicing. Empty is fine; dangling is not.
#[inline]
pub fn check_vec(v: &Vec<u8>, what: &str) -> Result<(), String> {
    if vec_is_dangling(v) {
        return Err(format!(
            "{what}: dangling Vec (len={}, cap=0) — refusing to read",
            v.len()
        ));
    }
    if !v.is_empty() && !is_plausible_heap_ptr(v.as_ptr() as usize) {
        return Err(format!(
            "{what}: data ptr 0x{:X} is not a plausible heap pointer",
            v.as_ptr() as usize
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_stake_roundtrip_and_detects_smash() {
        let s = StackStake::place(0x1234);
        assert!(s.audit("ok", 0x1234).is_none());
        let mut smashed = s;
        smashed.mid = 0x363339303042445f; // `_DB00936`
        let msg = smashed.audit("smash", 0x1234).expect("must flag");
        assert!(msg.contains("mid="), "{msg}");
    }

    #[test]
    fn rejects_small_and_dangling() {
        assert!(!is_plausible_heap_ptr(0x80));
        assert!(!is_plausible_heap_ptr(0x1));
        assert!(!is_plausible_heap_ptr(0x0));
        assert!(!is_plausible_heap_ptr(0x3D2));
        assert!(is_plausible_heap_ptr(0x16E32D71900));
    }

    #[test]
    fn empty_vec_is_safe() {
        let v: Vec<u8> = Vec::new();
        assert!(vec_is_safe(&v));
        assert!(!vec_is_dangling(&v));
        assert!(check_vec(&v, "t").is_ok());
    }

    #[test]
    fn real_vec_is_safe() {
        let v = vec![1u8, 2, 3];
        assert!(vec_is_safe(&v));
        assert!(check_vec(&v, "t").is_ok());
    }

    #[test]
    fn header_coherent_accepts_legal_shapes() {
        // Vec::new(): dangling ptr is fine when nothing is read.
        assert!(vec_header_coherent(0x1, 0, 0));
        // Real allocation.
        assert!(vec_header_coherent(0x16E32D71900, 8, 6));
    }

    #[test]
    fn header_coherent_rejects_smashed_shapes() {
        // The 19420 crash shape: sentinel ptr with live-looking cap/len.
        assert!(!vec_header_coherent(0x1, 8, 6));
        // Non-canonical pointer (15936 crash shape).
        assert!(!vec_header_coherent(0xb78d20964436c2b5, 0x5e, 0x5e));
        // cap == 0 with data.
        assert!(!vec_header_coherent(0x1, 0, 6));
        // None-marker capacity.
        assert!(!vec_header_coherent(0x16E32D71900, usize::MAX, 1));
        // len > cap.
        assert!(!vec_header_coherent(0x16E32D71900, 4, 8));
    }
}


/// Stack-slot stake: a handful of canary qwords + a pointer snapshot placed as
/// locals around a suspect call. An 8-byte foreign write (the `_DB00936` /
/// `iptonidd` family) that lands in this frame is caught before the smashed
/// value is used as a pointer.
///
/// Layout is intentionally wide so a single 8-byte hit is unlikely to miss
/// every slot. Values are distinct so a partial overwrite is identifiable.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct StackStake {
    pub pre: u64,
    pub mid: u64,
    pub post: u64,
    pub snap: usize,
    pub end: u64,
}

pub const STACK_STAKE_PRE: u64 = 0xC0FF_EE00_51AC_E001;
pub const STACK_STAKE_MID: u64 = 0xA5A5_5A5A_C3C3_3C3C;
pub const STACK_STAKE_POST: u64 = 0x5A5A_A5A5_3C3C_C3C3;
pub const STACK_STAKE_END: u64 = 0xDEAD_BEEF_F00D_CAFE;

impl StackStake {
    #[inline(never)]
    pub fn place(snap: usize) -> Self {
        let s = Self {
            pre: STACK_STAKE_PRE,
            mid: STACK_STAKE_MID,
            post: STACK_STAKE_POST,
            snap,
            end: STACK_STAKE_END,
        };
        // Keep the object address live so LLVM cannot constant-fold it away.
        std::hint::black_box(&s as *const Self as usize);
        s
    }

    /// Returns a forensic string when any canary moved or `snap` drifted.
    #[inline(never)]
    pub fn audit(&self, tag: &str, expect_snap: usize) -> Option<String> {
        std::hint::black_box(self as *const Self as usize);
        let mut bad = Vec::new();
        if self.pre != STACK_STAKE_PRE {
            bad.push(format!("pre={:#x}", self.pre));
        }
        if self.mid != STACK_STAKE_MID {
            bad.push(format!("mid={:#x}", self.mid));
        }
        if self.post != STACK_STAKE_POST {
            bad.push(format!("post={:#x}", self.post));
        }
        if self.end != STACK_STAKE_END {
            bad.push(format!("end={:#x}", self.end));
        }
        if self.snap != expect_snap {
            bad.push(format!("snap={:#x} expect={:#x}", self.snap, expect_snap));
        }
        if bad.is_empty() {
            None
        } else {
            Some(format!(
                "stack stake smash [{tag}] {} raw={:016x} {:016x} {:016x} {:016x} {:016x}",
                bad.join(","),
                self.pre,
                self.mid,
                self.post,
                self.snap,
                self.end
            ))
        }
    }
}

//  Decompress-side I/O record for write-site forensics (mirrors
/// `zstd_stable::last_compress_io`).
/// `(src_ptr, src_len, dst_ptr, dst_cap, out_len)`.
thread_local! {
    static LAST_DECOMP_IO: std::cell::Cell<Option<(usize, usize, usize, usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

pub fn note_decompress_io(src: &[u8], dst_ptr: usize, dst_cap: usize, out_len: usize) {
    LAST_DECOMP_IO.with(|c| {
        c.set(Some((
            src.as_ptr() as usize,
            src.len(),
            dst_ptr,
            dst_cap,
            out_len,
        )))
    });
}

pub fn last_decompress_io() -> Option<(usize, usize, usize, usize, usize)> {
    LAST_DECOMP_IO.with(|c| c.get())
}
