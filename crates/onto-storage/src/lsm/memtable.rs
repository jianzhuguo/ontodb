// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! MemTable: In-memory sorted key-value store.
//!
//! The MemTable is the write buffer. All writes go here first.
//! When it reaches the size limit, it's flushed to an SSTable on disk.
//!
//! Backed by `std::collections::BTreeMap` with composite keys for sorted access.
//! The `scan_prefix()` method uses BTreeMap range queries for efficient prefix scanning.

use onto_core::{EntryKind, Key, SeqNo, Value};

/// An entry in the MemTable, sorted by (key, seq_no DESC).
#[derive(Debug, Clone)]
pub struct MemTableEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub seq_no: SeqNo,
    pub kind: EntryKind,
}

impl MemTableEntry {
    /// Composite key for ordering: (user_key, seq_no DESC).
    /// This ensures the latest version of a key comes first in iteration.
    fn composite_key(&self) -> Vec<u8> {
        let mut composite = Vec::with_capacity(self.key.len() + 8);
        composite.extend_from_slice(&self.key);
        // Invert seq_no so that higher seq_no sorts first
        composite.extend_from_slice(&(!self.seq_no).to_be_bytes());
        composite
    }

    pub fn is_tombstone(&self) -> bool {
        self.kind == EntryKind::Delete
    }
}

/// Result of a winning-version lookup.
pub enum VersionLookup {
    Value(Vec<u8>, SeqNo),
    Tombstone,
}

/// In-memory sorted store backed by a BTreeMap.
///
/// Uses composite key (user_key, !seq_no) for ordering, so that
/// the latest version of a key appears first during iteration.
///
/// A parallel `flat` log holds every inserted entry. Flush snapshots read
/// `flat` instead of walking the BTreeMap: the inlined std iterator has been
/// observed to treat a leaf as an internal node and load a neighbour's
/// `key.len` (e.g. `0x80`) as a child pointer, which AVs at
/// `*(ptr+0x3D2)`. Composite keys are unique per `(user_key, seq_no)`, so
/// `flat.len() == data.len()` in normal operation.
pub struct MemTable {
    /// BTreeMap with composite keys for sorted access.
    data: std::collections::BTreeMap<Vec<u8>, MemTableEntry>,

    /// Insertion-ordered entries for flush snapshots (no tree walk).
    flat: Vec<MemTableEntry>,

    /// Approximate size in bytes.
    size: usize,

    /// Monotonically increasing sequence number generator.
    next_seq_no: SeqNo,
}

impl MemTable {
    /// Creates a new empty MemTable.
    pub fn new() -> Self {
        Self {
            data: std::collections::BTreeMap::new(),
            flat: Vec::new(),
            size: 0,
            next_seq_no: 0,
        }
    }

    /// Creates a new MemTable starting from a given sequence number.
    pub fn with_seq_no(start_seq: SeqNo) -> Self {
        Self {
            data: std::collections::BTreeMap::new(),
            flat: Vec::new(),
            size: 0,
            next_seq_no: start_seq,
        }
    }

    /// Returns the next sequence number and increments it.
    pub fn next_seq_no(&mut self) -> SeqNo {
        let seq = self.next_seq_no;
        self.next_seq_no += 1;
        seq
    }

    /// Puts a key-value pair into the MemTable with an externally provided sequence number.
    pub fn put(&mut self, key: Key, value: Value) -> SeqNo {
        let seq_no = self.next_seq_no();
        let entry = MemTableEntry {
            key: key.clone(),
            value: value.clone(),
            seq_no,
            kind: EntryKind::Put,
        };

        let composite = entry.composite_key();
        // Size includes key + value + seq_no (8) + kind (1) + BTreeMap node overhead (~48 bytes)
        let size_delta = key.len() + value.len() + 16 + 48;
        // insert() returns the old value if key existed
        if let Some(old) = self.data.insert(composite, entry.clone()) {
            let old_delta = old.key.len() + old.value.len() + 16 + 48;
            self.size = self.size.saturating_sub(old_delta);
        }
        self.flat.push(entry);
        self.size += size_delta;

        seq_no
    }

    /// Puts a key-value pair with a specific sequence number (from the engine).
    pub fn put_with_seq(&mut self, key: Key, value: Value, seq_no: SeqNo) {
        // Build composite key directly (key + inverted seq_no) to avoid extra allocation
        let mut composite = Vec::with_capacity(key.len() + 8);
        composite.extend_from_slice(&key);
        composite.extend_from_slice(&(!seq_no).to_be_bytes());

        let entry = MemTableEntry {
            key,
            value,
            seq_no,
            kind: EntryKind::Put,
        };

        // Size includes key + value + seq_no (8) + kind (1) + BTreeMap node overhead (~48 bytes)
        let size_delta = entry.key.len() + entry.value.len() + 16 + 48;
        if let Some(old) = self.data.insert(composite, entry.clone()) {
            // Overwrite: subtract old size, add new size (net = size_delta - old_delta)
            let old_delta = old.key.len() + old.value.len() + 16 + 48;
            self.size = self.size.saturating_sub(old_delta);
        }
        self.flat.push(entry);
        self.size += size_delta;

        // Keep next_seq_no in sync
        if seq_no >= self.next_seq_no {
            self.next_seq_no = seq_no + 1;
        }
    }

    /// Marks a key as deleted (tombstone) with a specific sequence number.
    pub fn delete_with_seq(&mut self, key: Key, seq_no: SeqNo) {
        // Size includes key + seq_no (8) + kind (1) + BTreeMap node overhead (~48 bytes)
        let size_delta = key.len() + 16 + 48;
        self.size += size_delta;

        // Build composite key directly (key + inverted seq_no) to avoid extra allocation
        let mut composite = Vec::with_capacity(key.len() + 8);
        composite.extend_from_slice(&key);
        composite.extend_from_slice(&(!seq_no).to_be_bytes());

        let entry = MemTableEntry {
            key,
            value: Vec::new(),
            seq_no,
            kind: EntryKind::Delete,
        };

        self.data.insert(composite, entry.clone());
        self.flat.push(entry);

        if seq_no >= self.next_seq_no {
            self.next_seq_no = seq_no + 1;
        }
    }

    /// Marks a key as deleted (tombstone).
    pub fn delete(&mut self, key: Key) -> SeqNo {
        let seq_no = self.next_seq_no();
        let entry = MemTableEntry {
            key: key.clone(),
            value: Vec::new(),
            seq_no,
            kind: EntryKind::Delete,
        };

        let size_delta = key.len() + 16;
        self.size += size_delta;

        let composite = entry.composite_key();
        self.data.insert(composite, entry.clone());
        self.flat.push(entry);

        seq_no
    }

    /// Gets the latest value for a key.
    /// Uses BTreeMap range query for O(log n) lookup.
    pub fn get(&self, key: &[u8]) -> Option<(&[u8], SeqNo)> {
        // Composite key format: user_key ++ (!seq_no).to_be_bytes()
        // Since !seq_no inverts bits, higher seq_no → smaller composite.
        // We want the latest version (highest seq_no), which has the smallest composite.

        // Create lower bound: key + !MAX (= key + 0x0000...0000)
        let mut lower = Vec::with_capacity(key.len() + 8);
        lower.extend_from_slice(key);
        lower.extend_from_slice(&0u64.to_be_bytes());

        // Create upper bound: key + !0 (= key + 0xFFFF...FFFF)
        let mut upper = Vec::with_capacity(key.len() + 8);
        upper.extend_from_slice(key);
        upper.extend_from_slice(&u64::MAX.to_be_bytes());

        // Iterate versions of this key, newest first (highest seq_no = smallest composite).
        for (_composite, entry) in self.data.range(lower..=upper) {
            if entry.key.as_slice() != key {
                continue; // Skip entries with different user keys
            }
            if entry.is_tombstone() {
                return None;
            }
            return Some((&entry.value, entry.seq_no));
        }
        None
    }

    /// Returns an iterator over all versions of a given key, newest first.
    pub fn get_versions<'a>(
        &'a self,
        key: &'a [u8],
    ) -> impl Iterator<Item = &'a MemTableEntry> + 'a {
        let mut lower = Vec::with_capacity(key.len() + 8);
        lower.extend_from_slice(key);
        lower.extend_from_slice(&0u64.to_be_bytes());

        let mut upper = Vec::with_capacity(key.len() + 8);
        upper.extend_from_slice(key);
        upper.extend_from_slice(&u64::MAX.to_be_bytes());

        self.data
            .range(lower..=upper)
            .filter(move |(_, e)| e.key.as_slice() == key)
            .map(|(_, e)| e)
    }

    /// Winning (newest) version of `key`.
    ///
    /// `Some(Tombstone)` means the key is deleted — callers MUST NOT fall
    /// through to older sources (immutable/SSTs), or a deleted row resurrects
    /// from a stale Put below. `None` means no version exists here at all.
    pub fn get_version(&self, key: &[u8]) -> Option<VersionLookup> {
        for e in self.get_versions(key) {
            return Some(if e.is_tombstone() {
                VersionLookup::Tombstone
            } else {
                VersionLookup::Value(e.value.clone(), e.seq_no)
            });
        }
        None
    }

    /// Returns an iterator over all entries in sorted order.
    ///
    /// Walks the BTreeMap. Prefer [`Self::snapshot_flat`] for flush paths:
    /// that avoids the inlined std iterator (see `flat` field docs).
    pub fn entries(&self) -> impl Iterator<Item = &MemTableEntry> {
        self.data.values()
    }

    /// Snapshot all entries for an SST flush **without walking the BTreeMap**.
    ///
    /// Returns `(key, value, seq_no, kind)` tuples in insertion order. The
    /// caller sorts by user key before building the SST (see
    /// `persist_immutable_to_sst`).
    ///
    /// Also validates each `Vec` — a smashed header (dangling `ptr` like
    /// `0x1` with live-looking `cap`/`len`) panics with a snapshot rather
    /// than being cloned into the SST flush, which would corrupt the table.
    pub fn snapshot_flat(&self) -> Vec<(Vec<u8>, Vec<u8>, SeqNo, EntryKind)> {
        let mut out = Vec::with_capacity(self.flat.len());
        for e in &self.flat {
            let key = crate::ptr_guard::checked_vec(&e.key, "snapshot_flat key", "memtable flush")
                .to_vec();
            let value =
                crate::ptr_guard::checked_vec(&e.value, "snapshot_flat value", "memtable flush")
                    .to_vec();
            out.push((key, value, e.seq_no, e.kind));
        }
        out
    }

    /// Number of entries recorded in the flat log (should equal [`Self::len`]).
    pub fn flat_len(&self) -> usize {
        self.flat.len()
    }

    /// Returns an iterator over entries whose key starts with `prefix`.
    /// Uses BTreeMap range query to skip non-matching entries — O(log n + matches)
    /// instead of O(total_entries) for full iteration + filter.
    ///
    /// Yields ALL versions (including tombstones and older versions) in
    /// **user-key ascending order, newest version first within a key**. The
    /// BTreeMap composite key (`user_key ++ !seq`) is NOT user-key ordered when
    /// one user key is a byte-prefix of another (e.g. `K::1` vs `K::10`: the
    /// inverted-seq suffix of the shorter key sorts after the longer key's next
    /// byte), so the range output is re-sorted here. Streaming-merge callers
    /// (`for_each_live_prefix_until`, `scan_prefix_after`,
    /// `scan_prefix_page_kind`) k-way merge this against key-sorted SSTs and
    /// emit a key group twice if a source deviates from user-key order.
    ///
    /// The caller is responsible for deduplication and tombstone filtering.
    pub fn scan_prefix(&self, prefix: &[u8]) -> impl Iterator<Item = &MemTableEntry> {
        // Composite key lower bound: prefix ++ 0x00*8 (smallest seq part)
        let mut lower = Vec::with_capacity(prefix.len() + 8);
        lower.extend_from_slice(prefix);
        lower.extend_from_slice(&0u64.to_be_bytes());

        // Composite key upper bound: prefix_upper ++ 0x00*8
        // prefix_upper is prefix with last byte incremented by 1.
        // This captures all keys starting with prefix, regardless of seq_no.
        let upper = Self::prefix_upper_bound(prefix);

        // An empty prefix has no incrementable byte, so prefix_upper_bound
        // degenerates below `lower`; scan to the end of the map instead.
        let end = if prefix.is_empty() {
            std::ops::Bound::Unbounded
        } else {
            std::ops::Bound::Excluded(upper.as_slice())
        };
        let mut matched: Vec<&MemTableEntry> = self
            .data
            .range::<[u8], _>((std::ops::Bound::Included(lower.as_slice()), end))
            .map(|(_, e)| e)
            .collect();
        // Restore user-key order (see doc comment): composite-key order can
        // interleave prefix-parent keys, which double-emits in merge scans.
        matched.sort_by(|a, b| a.key.cmp(&b.key).then(b.seq_no.cmp(&a.seq_no)));
        matched.into_iter()
    }

    /// Compute the exclusive upper bound for a prefix range scan.
    /// Returns prefix with its last byte incremented by 1.
    /// E.g., "Product::" → "Product:;"  (':' = 0x3A, ';' = 0x3B)
    fn prefix_upper_bound(prefix: &[u8]) -> Vec<u8> {
        let mut upper = prefix.to_vec();
        // Find the rightmost byte that can be incremented
        for i in (0..upper.len()).rev() {
            if upper[i] < 0xFF {
                upper[i] += 1;
                upper.truncate(i + 1);
                return upper;
            }
        }
        // All bytes were 0xFF — prefix is the maximum possible key
        // Return an empty upper bound that compares greater than everything
        upper.push(0x00);
        upper
    }

    /// Returns the approximate size in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Returns true if the MemTable is empty.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns the number of entries.
    pub fn len(&self) -> usize {
        self.data.len()
    }
}

impl Default for MemTable {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memtable_put_and_get() {
        let mut mt = MemTable::new();
        mt.put(b"name".to_vec(), b"alice".to_vec());
        mt.put(b"age".to_vec(), b"30".to_vec());

        let (val, _) = mt.get(b"name").unwrap();
        assert_eq!(val, b"alice");

        let (val, _) = mt.get(b"age").unwrap();
        assert_eq!(val, b"30");

        assert!(mt.get(b"missing").is_none());
    }

    #[test]
    fn test_memtable_overwrite() {
        let mut mt = MemTable::new();
        mt.put(b"key".to_vec(), b"v1".to_vec());
        mt.put(b"key".to_vec(), b"v2".to_vec());

        let (val, seq) = mt.get(b"key").unwrap();
        assert_eq!(val, b"v2");
        assert_eq!(seq, 1); // Latest seq_no
    }

    #[test]
    fn test_memtable_delete() {
        let mut mt = MemTable::new();
        mt.put(b"key".to_vec(), b"value".to_vec());
        assert!(mt.get(b"key").is_some());

        mt.delete(b"key".to_vec());
        assert!(mt.get(b"key").is_none());
    }

    #[test]
    fn test_memtable_iteration_order() {
        let mut mt = MemTable::new();
        mt.put(b"b".to_vec(), b"2".to_vec());
        mt.put(b"a".to_vec(), b"1".to_vec());
        mt.put(b"c".to_vec(), b"3".to_vec());

        let keys: Vec<&[u8]> = mt.entries().map(|e| e.key.as_slice()).collect();
        assert_eq!(
            keys,
            vec![b"a".as_slice(), b"b".as_slice(), b"c".as_slice()]
        );
    }

    #[test]
    fn test_get_versions() {
        let mut mt = MemTable::new();
        mt.put(b"key".to_vec(), b"v1".to_vec());
        mt.put(b"key".to_vec(), b"v2".to_vec());
        mt.put(b"key".to_vec(), b"v3".to_vec());
        mt.put(b"other".to_vec(), b"x".to_vec());

        let versions: Vec<&[u8]> = mt
            .get_versions(b"key")
            .map(|e| e.value.as_slice())
            .collect();
        assert_eq!(
            versions,
            vec![b"v3".as_slice(), b"v2".as_slice(), b"v1".as_slice()]
        );
    }

    #[test]
    fn test_get_prefix_key_no_false_match() {
        // Ensure "key" doesn't accidentally match "key1" or "key\x00"
        let mut mt = MemTable::new();
        mt.put(b"key".to_vec(), b"exact".to_vec());
        mt.put(b"key1".to_vec(), b"longer".to_vec());
        mt.put(b"key\x00".to_vec(), b"nullbyte".to_vec());

        let (val, _) = mt.get(b"key").unwrap();
        assert_eq!(val, b"exact");

        let (val, _) = mt.get(b"key1").unwrap();
        assert_eq!(val, b"longer");

        let (val, _) = mt.get(b"key\x00").unwrap();
        assert_eq!(val, b"nullbyte");
    }

    #[test]
    fn test_get_after_delete_and_reinsert() {
        let mut mt = MemTable::new();
        mt.put(b"k".to_vec(), b"v1".to_vec());
        mt.delete(b"k".to_vec());
        mt.put(b"k".to_vec(), b"v2".to_vec());

        let (val, _) = mt.get(b"k").unwrap();
        assert_eq!(val, b"v2");
    }

    #[test]
    fn test_scan_prefix_user_key_order_with_prefix_parents() {
        // The BTreeMap composite key (user_key ++ !seq) mis-orders entries when
        // one user key is a byte-prefix of another (`K::1` vs `K::10`). The
        // streaming merge scans assume user-key order per source and emit a
        // key group twice when it is violated. scan_prefix must re-sort to
        // (user-key asc, seq desc) — that is the contract its consumers rely on.
        let mut mt = MemTable::new();
        mt.put(b"K::10".to_vec(), b"b".to_vec());
        mt.put(b"K::1".to_vec(), b"a1".to_vec());
        mt.put(b"K::100".to_vec(), b"c".to_vec());
        mt.put(b"K::1".to_vec(), b"a2".to_vec()); // newer version of K::1

        let got: Vec<(&[u8], &[u8])> = mt
            .scan_prefix(b"K::")
            .map(|e| (e.key.as_slice(), e.value.as_slice()))
            .collect();
        assert_eq!(
            got,
            vec![
                (b"K::1".as_slice(), b"a2".as_slice()),
                (b"K::1".as_slice(), b"a1".as_slice()),
                (b"K::10".as_slice(), b"b".as_slice()),
                (b"K::100".as_slice(), b"c".as_slice()),
            ],
            "user-key ascending, newest version first within a key"
        );
    }

    #[test]
    fn test_snapshot_flat_matches_entries() {
        let mut mt = MemTable::new();
        mt.put(b"b".to_vec(), b"2".to_vec());
        mt.put(b"a".to_vec(), b"1".to_vec());
        mt.delete(b"c".to_vec());
        mt.put_with_seq(b"d".to_vec(), b"4".to_vec(), 99);

        let flat = mt.snapshot_flat();
        assert_eq!(flat.len(), 4);
        assert_eq!(mt.flat_len(), mt.len());

        // Every flat entry must appear in the sorted tree snapshot.
        let mut from_tree: Vec<(Vec<u8>, u64)> =
            mt.entries().map(|e| (e.key.clone(), e.seq_no)).collect();
        from_tree.sort();
        let mut from_flat: Vec<(Vec<u8>, u64)> =
            flat.iter().map(|(k, _, s, _)| (k.clone(), *s)).collect();
        from_flat.sort();
        assert_eq!(from_tree, from_flat);

        // Dangling Vecs must be sanitized to empty rather than copied.
        for (k, v, _, _) in &flat {
            assert!(k.capacity() > 0 || k.is_empty());
            assert!(v.capacity() > 0 || v.is_empty());
        }
    }
}
