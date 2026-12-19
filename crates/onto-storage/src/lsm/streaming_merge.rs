// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Streaming merge iterator for compaction.
//!
//! Reads from multiple SSTables in sorted order without loading all entries into memory.

use crate::lsm::sstable::{SsTable, SsTableIterator};
use onto_core::{EntryKind, SeqNo};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::path::Path;
use std::sync::Arc;

/// Entry from an SSTable iterator with comparison support for min-heap.
///
/// `canary_pre`/`canary_post` stake the in-heap slot so an 8-byte foreign
/// write (zstd stale-pin family) can be located by offset: if `canary_pre`
/// is smashed the write hit the allocation start; if only `key.ptr` is
/// smashed the write was at key-field offset (8 on this layout).
#[derive(Debug)]
pub struct HeapEntry {
    pub canary_pre: u64,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub seq_no: SeqNo,
    pub kind: EntryKind,
    /// Index of the source SSTable (for stable sort)
    pub source_idx: usize,
    pub canary_post: u64,
}

/// Stake magic. Distinct from the zstd compress/dst guard canary.
pub const HEAP_ENTRY_CANARY: u64 = 0xC0FF_EE00_11E7_A001;

impl HeapEntry {
    pub fn new(
        key: Vec<u8>,
        value: Vec<u8>,
        seq_no: SeqNo,
        kind: EntryKind,
        source_idx: usize,
    ) -> Self {
        Self {
            canary_pre: HEAP_ENTRY_CANARY,
            key,
            value,
            seq_no,
            kind,
            source_idx,
            canary_post: HEAP_ENTRY_CANARY,
        }
    }

    /// Key bytes for `memcmp`, panicking when the entry is incoherent.
    ///
    /// `cmp` must never hand `memcmp` a dangling or garbage pointer. The two
    /// crash shapes this guards: `key.cap == key.len == 0x5e` with a
    /// non-canonical `key.ptr` (dump 15936), and a smashed header like
    /// `(ptr=0x1, cap=8, len=6)` (dump 19420) — both passed the old
    /// `cap == 0` check and went straight into `memcmp`/`memcpy`. Fail fast
    /// with a snapshot instead of degrading to an empty slice: treating a
    /// corrupt entry as empty would reorder or wrongly dedup the compaction
    /// output, which corrupts SSTables - worse for a database than a crash.
    ///
    /// Detects gross corruption only; a stale pointer to freed memory that
    /// still looks canonical is indistinguishable here.
    #[track_caller]
    fn key_bytes(&self) -> &[u8] {
        let v = &self.key;
        let (cap, len) = (v.capacity(), v.len());
        let ptr = v.as_ptr() as usize;
        if !crate::ptr_guard::vec_header_coherent(ptr, cap, len) {
            // x86-64 canonical: bits 63:48 must sign-extend bit 47.
            let canonical = matches!(ptr >> 47, 0 | 0x1ffff);
            panic!(
                "HeapEntry key Vec is corrupt (ptr={ptr:#x} cap={cap} len={len} canonical={canonical}); \
                 seq_no={:?} source_idx={} kind={:?} \
                 stake=({}) \
                 raw_key_header={:016x} {:016x} {:016x}",
                self.seq_no,
                self.source_idx,
                self.kind,
                self.stake_summary(),
                ptr,
                cap,
                len
            );
        }

        v.as_slice()
    }

    /// Canary + header stake snapshot for write-site forensics.
    pub fn stake_summary(&self) -> String {
        let key_ptr = self.key.as_ptr() as usize;
        let key_cap = self.key.capacity();
        let key_len = self.key.len();
        format!(
            "pre={:#x} post={:#x} pre_ok={} post_ok={} key_ptr={:#x} key_cap={} key_len={} val_ptr={:#x} val_cap={} val_len={}",
            self.canary_pre,
            self.canary_post,
            self.canary_pre == HEAP_ENTRY_CANARY,
            self.canary_post == HEAP_ENTRY_CANARY,
            key_ptr,
            key_cap,
            key_len,
            self.value.as_ptr() as usize,
            self.value.capacity(),
            self.value.len()
        )
    }

    pub fn canaries_intact(&self) -> bool {
        self.canary_pre == HEAP_ENTRY_CANARY && self.canary_post == HEAP_ENTRY_CANARY
    }

    /// Stable fingerprint of every header field. An 8-byte foreign write
    /// (dump 12164 `_DB00936`, dump 15828 `r14=0x4`) changes this even when
    /// the canaries survive — those crashes hit a pointer slot, not the
    /// canary words.
    pub fn field_fingerprint(&self) -> u64 {
        let mut h: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut mix = |x: u64| {
            h ^= x;
            h = h.wrapping_mul(0x100_0000_01B3);
        };
        mix(self.canary_pre);
        mix(self.canary_post);
        mix(self.key.as_ptr() as u64);
        mix(self.key.capacity() as u64);
        mix(self.key.len() as u64);
        mix(self.value.as_ptr() as u64);
        mix(self.value.capacity() as u64);
        mix(self.value.len() as u64);
        mix(self.seq_no);
        mix(self.source_idx as u64);
        mix(self.kind as u64);
        h
    }

    /// Panic with a full field dump when the fingerprint moved or canaries
    /// are gone. `prev` is the fingerprint captured before the suspect call.
    #[track_caller]
    pub fn audit_fields(&self, tag: &str, prev: u64) {
        let now = self.field_fingerprint();
        if now == prev && self.canaries_intact() {
            return;
        }
        panic!(
            "HeapEntry field smash [{tag}] fp {prev:#x} -> {now:#x}; {}",
            self.stake_summary()
        );
    }
}

/// Owned copy of a slice; never reuses a dangling/empty-allocation Vec.
///
/// The 19420 crash landed exactly here: `to_vec` on a slice parked at the
/// `Vec::new()` sentinel (`ptr=0x1, len=105`) — a smashed buffer header the
/// `cap == 0` guards could not see. Check the slice's pointer before the
/// copy so the failure is a snapshot, not a bare AV inside `memcpy`.
#[track_caller]
fn owned_bytes(s: &[u8]) -> Vec<u8> {
    crate::ptr_guard::checked_slice(s, "owned_bytes", "streaming merge source");
    s.to_vec()
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.key_bytes() == other.key_bytes()
            && self.seq_no == other.seq_no
            && self.source_idx == other.source_idx
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    /// BinaryHeap is a max-heap. We want: key ascending, seq_no descending (newest first).
    /// To get min-key-first from max-heap, reverse the key comparison.
    /// For same key, we want LARGER seq_no to come out FIRST from max-heap.
    ///
    /// Dump 15828: `sift_up` computed `r14=&parent` then called `key_bytes`
    /// (r15=Gene JSON, parent entry intact) and `memcmp`; by the next
    /// `[r14+40h]` the register was `0x4` and the caller's saved `rbx` on the
    /// stack was `0x4` too. The smash window is exactly this key comparison.
    /// Stake it: canaries around the window, then re-read both entries and
    /// both references before touching `seq_no`/`source_idx`.
    #[inline(never)]
    fn cmp(&self, other: &Self) -> Ordering {
        let self_addr = self as *const Self as usize;
        let other_addr = other as *const Self as usize;
        let stake = crate::ptr_guard::StackStake::place(self_addr);
        let self_fp = self.field_fingerprint();
        let other_fp = other.field_fingerprint();

        // Key: smaller key = higher priority -> reverse for max-heap
        let key_ord = other.key_bytes().cmp(self.key_bytes());

        // Suspect window closed (key_bytes + memcmp). Catch the 8-byte
        // foreign write here rather than as a bare AV on [r14+40h].
        if let Some(hit) = stake.audit("HeapEntry::cmp/key_window", self_addr) {
            let io = crate::zstd_stable::last_compress_io();
            let dio = crate::ptr_guard::last_decompress_io();
            panic!(
                "{hit}; last_compress_io={io:?} last_decompress_io={dio:?} \
                 self={} other={}",
                self.stake_summary(),
                other.stake_summary()
            );
        }
        let self_addr2 = std::hint::black_box(self as *const Self as usize);
        let other_addr2 = std::hint::black_box(other as *const Self as usize);
        if self_addr2 != self_addr || other_addr2 != other_addr {
            panic!(
                "HeapEntry ref moved during key cmp: \
                 self {self_addr:#x}->{self_addr2:#x} other {other_addr:#x}->{other_addr2:#x}; \
                 last_compress_io={:?}",
                crate::zstd_stable::last_compress_io()
            );
        }
        if self.field_fingerprint() != self_fp {
            panic!(
                "HeapEntry self smashed during key cmp: {}; last_compress_io={:?}",
                self.stake_summary(),
                crate::zstd_stable::last_compress_io()
            );
        }
        if other.field_fingerprint() != other_fp {
            panic!(
                "HeapEntry other smashed during key cmp: {}; last_compress_io={:?}",
                other.stake_summary(),
                crate::zstd_stable::last_compress_io()
            );
        }

        key_ord
            // Seq_no: larger seq_no = higher priority -> keep ascending for max-heap
            // (max-heap pops the largest, so larger seq_no comes first)
            .then(self.seq_no.cmp(&other.seq_no))
            // Tie-break by source index (smaller index first)
            .then(self.source_idx.cmp(&other.source_idx))
    }
}

/// Streaming merge iterator that reads from multiple SSTables in sorted order.
///
/// This avoids loading all entries into memory by using a min-heap to merge
/// entries from multiple iterators on-the-fly.
pub struct StreamingMergeIterator {
    /// Min-heap for merging entries from multiple SSTables.
    heap: BinaryHeap<HeapEntry>,
    /// Source iterators (one per SSTable).
    sources: Vec<Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>, SeqNo, EntryKind)>>>,
    /// Current entry (peeked).
    current: Option<HeapEntry>,
}

impl StreamingMergeIterator {
    /// Creates a new streaming merge iterator from multiple SSTable paths.
    pub fn new(sst_paths: &[impl AsRef<Path>]) -> Result<Self, Box<dyn std::error::Error>> {
        let mut heap = BinaryHeap::new();
        let mut sources: Vec<Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>, SeqNo, EntryKind)>>> =
            Vec::new();

        for (idx, path) in sst_paths.iter().enumerate() {
            let sst = SsTable::open(path)?;
            let iter = SstEntryIterator::new(sst)?;

            // Collect first entry from each iterator
            let mut iter_box: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>, SeqNo, EntryKind)>> =
                Box::new(iter);
            if let Some(entry) = iter_box.next() {
                heap.push(HeapEntry::new(entry.0, entry.1, entry.2, entry.3, idx));
            }
            sources.push(iter_box);
        }

        let current = heap.pop();

        Ok(Self {
            heap,
            sources,
            current,
        })
    }

    /// Returns true if there are more entries.
    pub fn has_next(&self) -> bool {
        self.current.is_some()
    }

    /// Returns the current entry without advancing.
    pub fn peek(&self) -> Option<&HeapEntry> {
        self.current.as_ref()
    }

    /// Walk live HeapEntry slots and panic on the first incoherent header or
    /// smashed canary. Cheap (merge heaps hold <20 entries) and catches the
    /// 8-byte pointer-slot write before `sift_up` dereferences it.
    fn audit_live(&self, tag: &str) {
        if let Some(cur) = self.current.as_ref() {
            if !cur.canaries_intact() {
                panic!("HeapEntry current stake smash [{tag}]: {}", cur.stake_summary());
            }
            let (ptr, cap, len) = (
                cur.key.as_ptr() as usize,
                cur.key.capacity(),
                cur.key.len(),
            );
            if !crate::ptr_guard::vec_header_coherent(ptr, cap, len) {
                panic!("HeapEntry current key header smash [{tag}]: {}", cur.stake_summary());
            }
        }
        for (i, e) in self.heap.iter().enumerate() {
            if !e.canaries_intact() {
                panic!("HeapEntry heap[{i}] stake smash [{tag}]: {}", e.stake_summary());
            }
            let (ptr, cap, len) = (
                e.key.as_ptr() as usize,
                e.key.capacity(),
                e.key.len(),
            );
            if !crate::ptr_guard::vec_header_coherent(ptr, cap, len) {
                panic!("HeapEntry heap[{i}] key header smash [{tag}]: {}", e.stake_summary());
            }
            let (vptr, vcap, vlen) = (
                e.value.as_ptr() as usize,
                e.value.capacity(),
                e.value.len(),
            );
            if !crate::ptr_guard::vec_header_coherent(vptr, vcap, vlen) {
                panic!("HeapEntry heap[{i}] value header smash [{tag}]: {}", e.stake_summary());
            }
        }
    }

    /// Advances to the next entry.
    ///
    /// If a source index is out of bounds (indicating heap corruption of
    /// either the `sources` Vec header or the `HeapEntry`), iteration stops
    /// gracefully: the current entry is still returned, `current` is set to
    /// `None` so `has_next()` returns `false`, and an error is logged.
    /// Panicking here would kill the compaction-worker thread and, on
    /// Windows, escalate to a process-fatal heap-corruption crash (0xc0000374).
    pub fn next(&mut self) -> Option<HeapEntry> {
        self.audit_live("before-take");
        let result = self.current.take();

        // Refill from the source that provided the current entry
        if let Some(ref entry) = result {
            let source_idx = entry.source_idx;
            match self.sources.get_mut(source_idx) {
                Some(source) => {
                    if let Some(new_entry) = source.next() {
                        let fresh = HeapEntry::new(
                            new_entry.0,
                            new_entry.1,
                            new_entry.2,
                            new_entry.3,
                            source_idx,
                        );
                        let fp = fresh.field_fingerprint();
                        // Snapshot every live entry before push: sift_up
                        // walks them via raw pointers (dump 15828 r14=0x4).
                        let before: Vec<u64> =
                            self.heap.iter().map(|e| e.field_fingerprint()).collect();
                        self.heap.push(fresh);
                        // Push sifts through HeapEntry pointers; dump 15828
                        // had r14=0x4 here. The freshly pushed entry must
                        // still be present with the same fingerprint.
                        self.audit_live("after-push");
                        for (i, b) in before.iter().enumerate() {
                            // Heap order can change, so match by fingerprint set.
                            let _ = i;
                            if !self.heap.iter().any(|e| e.field_fingerprint() == *b) {
                                panic!(
                                    "HeapEntry vanished during push [after-push] missing fp={b:#x}; heap_len={}",
                                    self.heap.len()
                                );
                            }
                        }
                        if !self.heap.iter().any(|e| e.field_fingerprint() == fp) {
                            panic!(
                                "HeapEntry lost after push [after-push] fp={fp:#x}; heap_len={}",
                                self.heap.len()
                            );
                        }
                    }
                }
                None => {
                    tracing::error!(
                        source_idx,
                        sources_len = self.sources.len(),
                        "StreamingMergeIterator source index out of bounds — \
                         sources Vec header or HeapEntry is corrupt; \
                         stopping iteration to avoid process crash"
                    );
                    self.current = None;
                    return result;
                }
            }
        }

        // Get next from heap
        self.current = self.heap.pop();

        result
    }

    /// Stake audit: walk the live heap + current entry and report the first
    /// smashed canary or incoherent Vec header. Used to catch an 8-byte
    /// foreign write as soon as it lands (before `key_bytes` panics).
    pub fn audit(&self) -> Option<String> {
        if let Some(cur) = self.current.as_ref() {
            if !cur.canaries_intact() {
                return Some(format!("current entry stake smash: {}", cur.stake_summary()));
            }
            let (cap, len, ptr) = (
                cur.key.capacity(),
                cur.key.len(),
                cur.key.as_ptr() as usize,
            );
            if !crate::ptr_guard::vec_header_coherent(ptr, cap, len) {
                return Some(format!("current entry key header smash: {}", cur.stake_summary()));
            }
        }
        for (i, e) in self.heap.iter().enumerate() {
            if !e.canaries_intact() {
                return Some(format!("heap[{i}] stake smash: {}", e.stake_summary()));
            }
            let (cap, len, ptr) = (e.key.capacity(), e.key.len(), e.key.as_ptr() as usize);
            if !crate::ptr_guard::vec_header_coherent(ptr, cap, len) {
                return Some(format!("heap[{i}] key header smash: {}", e.stake_summary()));
            }
        }
        None
    }
}

/// Iterator wrapper for SsTable entries.
///
/// Owns the table via `Arc` — no self-referential `'static` borrow, so the
/// value is freely movable and drop-safe without field-order tricks.
struct SstEntryIterator {
    iter: SsTableIterator,
}

impl SstEntryIterator {
    fn new(sst: SsTable) -> Result<Self, Box<dyn std::error::Error>> {
        let sst = Arc::new(sst);
        let iter = sst.iter()?;
        Ok(Self { iter })
    }
}

impl Iterator for SstEntryIterator {
    type Item = (Vec<u8>, Vec<u8>, SeqNo, EntryKind);

    fn next(&mut self) -> Option<Self::Item> {
        if self.iter.is_valid() {
            // Always re-allocate from the (bounds-checked) slice — never
            // forward a Vec that might carry a dangling empty-allocation ptr.
            let entry = (
                owned_bytes(self.iter.key()),
                owned_bytes(self.iter.value()),
                self.iter.seq_no(),
                self.iter.kind(),
            );
            self.iter.next();
            Some(entry)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    /// The 19420 crash shape: a smashed Vec header `(ptr=0x1, cap=8, len=6)`
    /// passing every `cap == 0` guard. `key_bytes` must panic with a snapshot
    /// instead of feeding `memcmp` the sentinel pointer.
    #[test]
    #[should_panic(expected = "HeapEntry key Vec is corrupt")]
    fn test_key_bytes_rejects_sentinel_ptr_header() {
        // Fake the smashed header without owning a real allocation.
        let key: Vec<u8> = unsafe { Vec::from_raw_parts(0x1 as *mut u8, 6, 8) };
        let entry = std::mem::ManuallyDrop::new(HeapEntry::new(
            key,
            Vec::new(),
            7,
            EntryKind::Put,
            0,
        ));
        let _ = entry.key_bytes();
    }

    /// `owned_bytes` is the exact crash site of 19420 (`to_vec` on a slice
    /// parked at the `Vec::new()` sentinel with nonzero length).
    #[test]
    #[should_panic(expected = "owned_bytes: corrupt slice")]
    fn test_owned_bytes_rejects_sentinel_ptr_slice() {
        let s: &[u8] = unsafe { std::slice::from_raw_parts(0x1 as *const u8, 105) };
        let _ = owned_bytes(s);
    }

    /// The 166 crash shape: a `HeapEntry` with `source_idx=4` but `sources.len()==1`.
    /// `next()` must degrade gracefully — return the current entry, stop
    /// iteration, and NOT panic (a panic here escalates to 0xc0000374 on
    /// Windows and kills the whole process).
    #[test]
    fn test_next_stops_gracefully_on_stale_source_idx() {
        use crate::lsm::sstable::SsTableBuilder;
        use onto_core::Entry;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let path = dir.path().join("test.sst");
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::put(b"key1".to_vec(), b"val1".to_vec(), 10));
        builder.build(&path).unwrap();

        // Build a valid iterator with 1 source
        let mut iter = StreamingMergeIterator::new(&[&path]).unwrap();
        // Poison current with a stale source_idx=4 (simulates Vec header corruption)
        iter.current = Some(HeapEntry::new(
            b"keyX".to_vec(),
            b"valX".to_vec(),
            99,
            EntryKind::Put,
            4,
        ));
        // next() must return the poisoned entry, stop iteration, and not panic
        let entry = iter.next().expect("should return current entry");
        assert_eq!(entry.key, b"keyX");
        assert_eq!(entry.source_idx, 4);
        // Iteration must be stopped — no further entries
        assert!(!iter.has_next());
        assert!(iter.next().is_none());
    }

    #[test]
    fn test_heap_entry_ordering() {
        // Test: key ascending, seq_no descending (newest first for same key)
        let entry_a = HeapEntry::new(b"key1".to_vec(), b"val1".to_vec(), 10, EntryKind::Put, 0);
        let entry_b = HeapEntry::new(b"key1".to_vec(), b"val2".to_vec(), 20, EntryKind::Put, 1);
        let entry_c = HeapEntry::new(b"key2".to_vec(), b"val3".to_vec(), 5, EntryKind::Put, 0);

        // For max-heap: larger value has higher priority
        // entry_b (seq_no=20) should have higher priority than entry_a (seq_no=10) for same key
        assert_eq!(entry_b.cmp(&entry_a), Ordering::Greater);

        // entry_c (key2) should have higher priority than entry_a (key1) because key2 > key1
        // but we want smaller key first, so entry_a should have higher priority
        // In max-heap, Greater means higher priority
        // entry_a.key < entry_c.key, so entry_a should have higher priority
        // entry_a.cmp(&entry_c) should return Greater
        assert_eq!(entry_a.cmp(&entry_c), Ordering::Greater);
    }

    #[test]
    fn test_binary_heap_ordering() {
        // Test BinaryHeap behavior with our Ord implementation
        let mut heap = BinaryHeap::new();

        // Push entries with same key, different seq_no
        heap.push(HeapEntry::new(
            b"key1".to_vec(),
            b"val1".to_vec(),
            10,
            EntryKind::Put,
            0,
        ));
        heap.push(HeapEntry::new(
            b"key1".to_vec(),
            b"val2".to_vec(),
            20,
            EntryKind::Put,
            1,
        ));
        heap.push(HeapEntry::new(
            b"key2".to_vec(),
            b"val3".to_vec(),
            5,
            EntryKind::Put,
            0,
        ));

        // Pop should return: key1/seq20 (newest first for same key), then key1/seq10, then key2/seq5
        let first = heap.pop().unwrap();
        assert_eq!(first.key, b"key1");
        assert_eq!(first.seq_no, 20); // Newest first

        let second = heap.pop().unwrap();
        assert_eq!(second.key, b"key1");
        assert_eq!(second.seq_no, 10);

        let third = heap.pop().unwrap();
        assert_eq!(third.key, b"key2");
        assert_eq!(third.seq_no, 5);
    }

    #[test]
    fn test_stake_canaries_catch_header_scribble() {
        let mut e = HeapEntry::new(b"0123456789abcdef".to_vec(), b"v".to_vec(), 1, EntryKind::Put, 0);
        assert!(e.canaries_intact());
        // Simulate an 8-byte foreign write at the allocation start (canary_pre).
        e.canary_pre = 0x0000_0039_3537_3734;
        assert!(!e.canaries_intact());
        assert!(e.stake_summary().contains("pre_ok=false"));
    }

    #[test]
    fn test_sst_entry_iterator() {
        use crate::lsm::sstable::SsTableBuilder;
        use onto_core::Entry;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let path = dir.path().join("test.sst");

        // Create a test SSTable
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::put(b"key1".to_vec(), b"val1".to_vec(), 10));
        builder.add(&Entry::put(b"key2".to_vec(), b"val2".to_vec(), 20));
        builder.add(&Entry::put(b"key3".to_vec(), b"val3".to_vec(), 30));
        builder.build(&path).unwrap();

        // Open and iterate
        let sst = SsTable::open(&path).unwrap();
        let mut iter = SstEntryIterator::new(sst).unwrap();

        // Should return entries in order
        let entry1 = iter.next().unwrap();
        assert_eq!(entry1.0, b"key1");
        assert_eq!(entry1.2, 10);

        let entry2 = iter.next().unwrap();
        assert_eq!(entry2.0, b"key2");
        assert_eq!(entry2.2, 20);

        let entry3 = iter.next().unwrap();
        assert_eq!(entry3.0, b"key3");
        assert_eq!(entry3.2, 30);

        assert!(iter.next().is_none());
    }

    #[test]
    fn test_streaming_merge_with_tombstones() {
        use crate::lsm::sstable::SsTableBuilder;
        use onto_core::Entry;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();

        // SSTable 1: key1=v1 (seq=10), key2=v2 (seq=10)
        let path1 = dir.path().join("sst1.sst");
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::put(b"key1".to_vec(), b"v1".to_vec(), 10));
        builder.add(&Entry::put(b"key2".to_vec(), b"v2".to_vec(), 10));
        builder.build(&path1).unwrap();

        // SSTable 2: key1=DELETE (seq=20), key3=v3 (seq=10)
        let path2 = dir.path().join("sst2.sst");
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::delete(b"key1".to_vec(), 20));
        builder.add(&Entry::put(b"key3".to_vec(), b"v3".to_vec(), 10));
        builder.build(&path2).unwrap();

        // Create streaming merge iterator
        let mut iter = StreamingMergeIterator::new(&[path1, path2]).unwrap();

        // Should return: key1/DELETE (seq=20), key1/v1 (seq=10), key2/v2 (seq=10), key3/v3 (seq=10)
        // Note: same key appears twice (newest first)

        let entry1 = iter.next().unwrap();
        assert_eq!(entry1.key, b"key1");
        assert_eq!(entry1.kind, EntryKind::Delete);
        assert_eq!(entry1.seq_no, 20);

        let entry2 = iter.next().unwrap();
        assert_eq!(entry2.key, b"key1");
        assert_eq!(entry2.kind, EntryKind::Put);
        assert_eq!(entry2.seq_no, 10);

        let entry3 = iter.next().unwrap();
        assert_eq!(entry3.key, b"key2");
        assert_eq!(entry3.kind, EntryKind::Put);
        assert_eq!(entry3.seq_no, 10);

        let entry4 = iter.next().unwrap();
        assert_eq!(entry4.key, b"key3");
        assert_eq!(entry4.kind, EntryKind::Put);
        assert_eq!(entry4.seq_no, 10);

        assert!(iter.next().is_none());
    }

    #[test]
    fn test_streaming_merge_with_overwrites() {
        use crate::lsm::sstable::SsTableBuilder;
        use onto_core::Entry;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();

        // SSTable 1: key1=v1 (seq=10), key2=v2 (seq=10)
        let path1 = dir.path().join("sst1.sst");
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::put(b"key1".to_vec(), b"v1".to_vec(), 10));
        builder.add(&Entry::put(b"key2".to_vec(), b"v2".to_vec(), 10));
        builder.build(&path1).unwrap();

        // SSTable 2: key1=v1_new (seq=20), key3=v3 (seq=10)
        let path2 = dir.path().join("sst2.sst");
        let mut builder = SsTableBuilder::new();
        builder.add(&Entry::put(b"key1".to_vec(), b"v1_new".to_vec(), 20));
        builder.add(&Entry::put(b"key3".to_vec(), b"v3".to_vec(), 10));
        builder.build(&path2).unwrap();

        // Create streaming merge iterator
        let mut iter = StreamingMergeIterator::new(&[path1, path2]).unwrap();

        // Should return: key1/v1_new (seq=20), key1/v1 (seq=10), key2/v2 (seq=10), key3/v3 (seq=10)
        // Note: same key appears twice (newest first)

        let entry1 = iter.next().unwrap();
        assert_eq!(entry1.key, b"key1");
        assert_eq!(entry1.value, b"v1_new");
        assert_eq!(entry1.seq_no, 20);

        let entry2 = iter.next().unwrap();
        assert_eq!(entry2.key, b"key1");
        assert_eq!(entry2.value, b"v1");
        assert_eq!(entry2.seq_no, 10);

        let entry3 = iter.next().unwrap();
        assert_eq!(entry3.key, b"key2");
        assert_eq!(entry3.value, b"v2");
        assert_eq!(entry3.seq_no, 10);

        let entry4 = iter.next().unwrap();
        assert_eq!(entry4.key, b"key3");
        assert_eq!(entry4.value, b"v3");
        assert_eq!(entry4.seq_no, 10);

        assert!(iter.next().is_none());
    }
}
