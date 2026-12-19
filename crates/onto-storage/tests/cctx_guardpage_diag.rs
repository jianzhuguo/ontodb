//! Diagnostic: does a recycled zstd CCtx touch previous src/dst buffers?
//!
//! Allocates buffers with VirtualAlloc and sets PAGE_NOACCESS after "free".
//! Any read or write through a stale pin becomes an ACCESS_VIOLATION.
#![cfg(windows)]

use std::ptr;

const PAGE_READWRITE: u32 = 0x04;
const PAGE_NOACCESS: u32 = 0x01;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;

extern "system" {
    fn VirtualAlloc(lpAddress: *mut u8, dwSize: usize, flAllocationType: u32, flProtect: u32) -> *mut u8;
    fn VirtualFree(lpAddress: *mut u8, dwSize: usize, dwFreeType: u32) -> i32;
    fn VirtualProtect(lpAddress: *mut u8, dwSize: usize, flNewProtect: u32, lpflOldProtect: *mut u32) -> i32;
}

struct GuardedBuf {
    ptr: *mut u8,
    size: usize,
}

impl GuardedBuf {
    fn new(size: usize) -> Self {
        let size = size.max(1);
        let p = unsafe { VirtualAlloc(ptr::null_mut(), size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
        assert!(!p.is_null(), "VirtualAlloc failed");
        unsafe { ptr::write_bytes(p, 0xAB, size) };
        GuardedBuf { ptr: p, size }
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.size) }
    }

    /// "Free": make the pages inaccessible. Next touch = AV.
    fn free_to_guard(&mut self) {
        let mut old = 0u32;
        let ok = unsafe {
            VirtualProtect(self.ptr, self.size, PAGE_NOACCESS, &mut old)
        };
        assert!(ok != 0, "VirtualProtect NOACCESS failed");
    }
}

impl Drop for GuardedBuf {
    fn drop(&mut self) {
        unsafe { VirtualFree(self.ptr, 0, MEM_RELEASE) };
    }
}

#[test]
fn recycled_cctx_touches_previous_src_or_dst() {
    use zstd::bulk::Compressor;

    let mut c = Compressor::new(3).expect("compressor");

    // Round 1: compress with guarded src/dst.
    let mut src = GuardedBuf::new(4096);
    for (i, b) in src.as_mut_slice().iter_mut().enumerate() {
        *b = (i % 64) as u8;
    }
    let mut dst = GuardedBuf::new(zstd::zstd_safe::compress_bound(4096) + 64);
    let n = {
        let src_s = src.as_slice();
        let dst_s = dst.as_mut_slice();
        let bound = zstd::zstd_safe::compress_bound(src_s.len());
        c.compress_to_buffer(src_s, &mut dst_s[..bound])
            .expect("compress 1")
    };
    assert!(n > 0);

    // Drop pins: pages become NOACCESS. If the recycled CCtx ever
    // dereferences the old src/dst (window / expectedInBuffer / dst pin),
    // the next compress will AV and this test will fail loudly.
    src.free_to_guard();
    dst.free_to_guard();

    // Round 2: same pattern content so window match-finder has a reason
    // to consult the previous segment (extDict).
    let mut src2 = GuardedBuf::new(4096);
    for (i, b) in src2.as_mut_slice().iter_mut().enumerate() {
        *b = (i % 64) as u8;
    }
    let mut dst2 = GuardedBuf::new(zstd::zstd_safe::compress_bound(4096) + 64);
    let _ = {
        let src_s = src2.as_slice();
        let dst_s = dst2.as_mut_slice();
        let bound = zstd::zstd_safe::compress_bound(src_s.len());
        c.compress_to_buffer(src_s, &mut dst_s[..bound])
            .expect("compress 2")
    };

    // If we got here, the recycled CCtx did NOT touch the old buffers
    // under this workload.
    eprintln!("no stale-pin touch observed in one-shot compress2 workload");
}

#[test]
fn recycled_cctx_varying_sizes_then_touch() {
    use zstd::bulk::Compressor;

    let mut c = Compressor::new(3).expect("compressor");
    let mut guardeds: Vec<GuardedBuf> = Vec::new();

    for round in 0..8usize {
        let len = 512 * (round + 1);
        let mut src = GuardedBuf::new(len);
        for (i, b) in src.as_mut_slice().iter_mut().enumerate() {
            *b = ((i + round) % 64) as u8;
        }
        let mut dst = GuardedBuf::new(zstd::zstd_safe::compress_bound(len) + 64);
        let bound = zstd::zstd_safe::compress_bound(len);
        let _ = c
            .compress_to_buffer(src.as_slice(), &mut dst.as_mut_slice()[..bound])
            .expect("compress");

        // Guard the previous pair.
        if guardeds.len() >= 2 {
            // free older ones
        }
        guardeds.push(src);
        guardeds.push(dst);
        if guardeds.len() > 6 {
            let mut old = guardeds.remove(0);
            old.free_to_guard();
            let mut old2 = guardeds.remove(0);
            old2.free_to_guard();
            // Keep them alive (guarded) — store aside
            std::mem::forget(old);
            std::mem::forget(old2);
        }
    }

    // One more compress after several old buffers are NOACCESS.
    let mut src = GuardedBuf::new(3000);
    for (i, b) in src.as_mut_slice().iter_mut().enumerate() {
        *b = (i % 64) as u8;
    }
    let mut dst = GuardedBuf::new(zstd::zstd_safe::compress_bound(3000) + 64);
    let bound = zstd::zstd_safe::compress_bound(3000);
    let _ = c
        .compress_to_buffer(src.as_slice(), &mut dst.as_mut_slice()[..bound])
        .expect("compress after guard");
}
