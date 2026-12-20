// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! TSM (Time-Structured Merge) storage for time series data.
//!
//! TSM is a column-oriented storage format optimized for time series workloads.
//! It stores data in blocks, where each block contains a compressed column of
//! values for a single metric/field.
//!
//! Key features:
//! - Column-oriented: each field is stored separately for efficient compression
//! - Time-based partitioning: data is partitioned by time range
//! - Delta encoding for timestamps (high compression ratio)
//! - Gorilla encoding for float values (high compression ratio)
//! - Block-level compression with zstd
//! - Index for fast point lookups
//!
//! Design:
//! - Each TSM file contains blocks of (timestamp, value) pairs for a single field
//! - Blocks are sorted by time and compressed
//! - An index at the end of the file maps (series_key, time_range) → block_offset
//! - Hot data lives in MemTable, warm data in TSM files, cold data in archived TSM files

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ── Configuration ──

/// Maximum block size (number of entries per block).
pub(crate) const MAX_BLOCK_SIZE: usize = 1000;

/// TSM file header magic bytes.
const TSM_MAGIC: &[u8; 4] = b"TSM1";

/// TSM file version.
const TSM_VERSION: u8 = 1;

// ── Data Types ──

/// A time series value type.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TsValue {
    Float(f64),
    Integer(i64),
    Boolean(bool),
    String(String),
}

/// A single time series data point.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TsPoint {
    /// Timestamp in nanoseconds since Unix epoch.
    pub timestamp: i64,
    /// The value.
    pub value: TsValue,
}

/// A block of time series data for a single series.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TsBlock {
    /// Series key (e.g., "cpu.usage{host=server1}").
    pub series_key: String,
    /// Minimum timestamp in this block.
    pub min_timestamp: i64,
    /// Maximum timestamp in this block.
    pub max_timestamp: i64,
    /// Sorted timestamps.
    pub timestamps: Vec<i64>,
    /// Values (same length as timestamps).
    pub values: Vec<TsValue>,
}

impl TsBlock {
    /// Create a new empty block for a series.
    pub fn new(series_key: String) -> Self {
        Self {
            series_key,
            min_timestamp: i64::MAX,
            max_timestamp: i64::MIN,
            timestamps: Vec::new(),
            values: Vec::new(),
        }
    }

    /// Add a point to this block.
    pub fn push(&mut self, point: TsPoint) {
        if point.timestamp < self.min_timestamp {
            self.min_timestamp = point.timestamp;
        }
        if point.timestamp > self.max_timestamp {
            self.max_timestamp = point.timestamp;
        }
        self.timestamps.push(point.timestamp);
        self.values.push(point.value);
    }

    /// Whether this block is full.
    pub fn is_full(&self) -> bool {
        self.timestamps.len() >= MAX_BLOCK_SIZE
    }

    /// Number of points in this block.
    pub fn len(&self) -> usize {
        self.timestamps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.timestamps.is_empty()
    }
}

// ── TSM File Format ──

/// TSM file block entry in the index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockEntry {
    /// Series key.
    pub series_key: String,
    /// Minimum timestamp.
    pub min_timestamp: i64,
    /// Maximum timestamp.
    pub max_timestamp: i64,
    /// Block offset in the file.
    pub offset: u64,
    /// Block size in bytes.
    pub size: u32,
}

/// TSM file index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TsmIndex {
    /// Block entries sorted by (series_key, min_timestamp).
    pub entries: Vec<BlockEntry>,
}

// ── Timestamp Encoding (Delta + Delta-of-Delta) ──
// ── Bit Writer / Bit Reader ──

/// Simple MSB-first bit writer for Gorilla / delta-of-delta encoding.
struct BitWriter {
    buf: Vec<u8>,
    /// Current byte being filled.
    current: u8,
    /// Number of bits written into `current` (0..8).
    bits_used: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(64),
            current: 0,
            bits_used: 0,
        }
    }

    /// Write `n` bits from `value` (MSB of the n-bit field first).
    fn write_bits(&mut self, value: u64, n: u8) {
        debug_assert!(n <= 64);
        if n == 0 {
            return;
        }
        let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        let mut remaining = n;
        let v = value & mask;
        while remaining > 0 {
            let space = 8 - self.bits_used;
            let take = space.min(remaining);
            let shift = remaining - take;
            let chunk = ((v >> shift) & ((1u64 << take) - 1)) as u8;
            self.current |= chunk << (space - take);
            self.bits_used += take;
            remaining -= take;
            if self.bits_used == 8 {
                self.buf.push(self.current);
                self.current = 0;
                self.bits_used = 0;
            }
        }
    }

    /// Write a single bit.
    fn write_bit(&mut self, bit: bool) {
        self.write_bits(bit as u64, 1);
    }

    /// Flush any partial byte (padded with zeros) and return the buffer.
    fn finish(mut self) -> Vec<u8> {
        if self.bits_used > 0 {
            self.buf.push(self.current);
        }
        self.buf
    }
}

/// MSB-first bit reader for decoding.
struct BitReader<'a> {
    data: &'a [u8],
    /// Byte position.
    pos: usize,
    /// Bit position within current byte (0..8).
    bit: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit: 0,
        }
    }

    /// Read `n` bits (MSB first). Returns None on EOF.
    fn read_bits(&mut self, n: u8) -> Option<u64> {
        debug_assert!(n <= 64);
        if n == 0 {
            return Some(0);
        }
        let mut result: u64 = 0;
        let mut remaining = n;
        while remaining > 0 {
            if self.pos >= self.data.len() {
                return None;
            }
            let space = 8 - self.bit;
            let take = space.min(remaining);
            let shift = space - take;
            let chunk = ((self.data[self.pos] >> shift) & ((1u16 << take) - 1) as u8) as u64;
            result = (result << take) | chunk;
            self.bit += take;
            remaining -= take;
            if self.bit == 8 {
                self.pos += 1;
                self.bit = 0;
            }
        }
        Some(result)
    }

    /// Read a single bit. Returns None on EOF.
    fn read_bit(&mut self) -> Option<bool> {
        self.read_bits(1).map(|v| v != 0)
    }
}

// ── Timestamp Encoding (Delta-of-Delta) ──

/// Encode timestamps using delta-of-delta with variable-length groups.
///
/// Layout:
/// - First timestamp: raw i64 LE (8 bytes)
/// - Second timestamp: raw delta i64 LE (8 bytes)
/// - Subsequent: variable-width delta-of-delta groups:
///   `0`        → dod == 0                          (1 bit)
///   `10`       → -63 ≤ dod ≤ 64                    (2 + 7 bits)
///   `110`      → -255 ≤ dod ≤ 256                   (3 + 9 bits)
///   `1110`     → -2047 ≤ dod ≤ 2048                 (4 + 12 bits)
///   `1111`     → raw i64                           (4 + 64 bits)
///
/// All variable-width fields are written MSB-first via `BitWriter`.
pub fn encode_timestamps(timestamps: &[i64]) -> Vec<u8> {
    if timestamps.is_empty() {
        return Vec::new();
    }

    let mut buf = Vec::with_capacity(16 + timestamps.len() * 2);
    buf.extend_from_slice(&timestamps[0].to_le_bytes());

    if timestamps.len() == 1 {
        return buf;
    }

    let delta0 = timestamps[1] - timestamps[0];
    buf.extend_from_slice(&delta0.to_le_bytes());

    if timestamps.len() == 2 {
        return buf;
    }

    let mut bw = BitWriter::new();
    let mut prev_delta = delta0;

    for i in 2..timestamps.len() {
        let delta = timestamps[i] - timestamps[i - 1];
        let dod = delta.wrapping_sub(prev_delta);

        if dod == 0 {
            bw.write_bit(false);
        } else if (-63..=64).contains(&dod) {
            bw.write_bits(0b10, 2);
            bw.write_bits((dod + 63) as u64, 7);
        } else if (-255..=256).contains(&dod) {
            bw.write_bits(0b110, 3);
            bw.write_bits((dod + 255) as u64, 9);
        } else if (-2047..=2048).contains(&dod) {
            bw.write_bits(0b1110, 4);
            bw.write_bits((dod + 2047) as u64, 12);
        } else {
            bw.write_bits(0b1111, 4);
            bw.write_bits(dod as u64, 64);
        }

        prev_delta = delta;
    }

    buf.extend_from_slice(&bw.finish());
    buf
}

/// Decode timestamps from delta-of-delta encoding.
pub fn decode_timestamps(data: &[u8], count: usize) -> Option<Vec<i64>> {
    if count == 0 {
        return Some(Vec::new());
    }
    if data.len() < 8 {
        return None;
    }

    let mut timestamps = Vec::with_capacity(count);
    let first = i64::from_le_bytes(data[0..8].try_into().ok()?);
    timestamps.push(first);

    if count == 1 {
        return Some(timestamps);
    }

    if data.len() < 16 {
        return None;
    }
    let delta0 = i64::from_le_bytes(data[8..16].try_into().ok()?);
    timestamps.push(first + delta0);

    if count == 2 {
        return Some(timestamps);
    }

    let mut br = BitReader::new(&data[16..]);
    let mut prev_delta = delta0;

    while timestamps.len() < count {
        let bit = br.read_bit()?;
        if !bit {
            // dod == 0
            let delta = prev_delta;
            timestamps.push(timestamps.last()? + delta);
            prev_delta = delta;
            continue;
        }

        let bit2 = br.read_bit()?;
        if !bit2 {
            // 10: 7-bit signed
            let raw = br.read_bits(7)?;
            let dod = raw as i64 - 63;
            let delta = prev_delta.wrapping_add(dod);
            timestamps.push(timestamps.last()? + delta);
            prev_delta = delta;
            continue;
        }

        let bit3 = br.read_bit()?;
        if !bit3 {
            // 110: 9-bit signed
            let raw = br.read_bits(9)?;
            let dod = raw as i64 - 255;
            let delta = prev_delta.wrapping_add(dod);
            timestamps.push(timestamps.last()? + delta);
            prev_delta = delta;
            continue;
        }

        let bit4 = br.read_bit()?;
        if !bit4 {
            // 1110: 12-bit signed
            let raw = br.read_bits(12)?;
            let dod = raw as i64 - 2047;
            let delta = prev_delta.wrapping_add(dod);
            timestamps.push(timestamps.last()? + delta);
            prev_delta = delta;
        } else {
            // 1111: raw i64 dod
            let raw = br.read_bits(64)?;
            let dod = raw as i64;
            let delta = prev_delta.wrapping_add(dod);
            timestamps.push(timestamps.last()? + delta);
            prev_delta = delta;
        }
    }

    Some(timestamps)
}

// ── Float Value Encoding (Gorilla) ──

/// Encode float values using Gorilla XOR encoding (Facebook 2015).
///
/// - First value: raw f64 LE (8 bytes)
/// - Subsequent values: XOR with previous, then:
///   - XOR == 0 → single `0` bit
///   - XOR ≠ 0 → `1` + control bit:
///     - `0` → reuse previous leading/trailing zero window
///     - `1` → new window: 5-bit leading, 6-bit significant length, then bits
///
/// Achieves near-1 bit/point for slowly-varying floats.
pub fn encode_floats(values: &[f64]) -> Vec<u8> {
    if values.is_empty() {
        return Vec::new();
    }

    let mut buf = Vec::with_capacity(8 + values.len());
    buf.extend_from_slice(&values[0].to_le_bytes());

    if values.len() == 1 {
        return buf;
    }

    let mut bw = BitWriter::new();
    let mut prev_bits = values[0].to_bits();
    let mut prev_leading: u8 = 0;
    let mut prev_trailing: u8 = 0;
    let mut has_prev_window = false;

    for v in &values[1..] {
        let cur_bits = v.to_bits();
        let xor = cur_bits ^ prev_bits;

        if xor == 0 {
            bw.write_bit(false);
        } else {
            bw.write_bit(true);
            // Gorilla spec: clamp leading zeros to 31 (5-bit field).
            let leading = (xor.leading_zeros() as u8).min(31);
            let trailing = xor.trailing_zeros() as u8;

            // Can we reuse the previous window?
            if has_prev_window
                && leading >= prev_leading
                && trailing >= prev_trailing
                && (64 - prev_leading - prev_trailing) <= 64
            {
                // Reuse window
                bw.write_bit(false);
                let sig_len = 64 - prev_leading - prev_trailing;
                if sig_len > 0 {
                    bw.write_bits(xor >> prev_trailing, sig_len as u8);
                }
            } else {
                // New window
                bw.write_bit(true);
                let sig_len = 64 - leading - trailing;
                bw.write_bits(leading as u64, 5);
                bw.write_bits(sig_len as u64, 6);
                if sig_len > 0 {
                    bw.write_bits(xor >> trailing, sig_len as u8);
                }
                prev_leading = leading;
                prev_trailing = trailing;
            }
            has_prev_window = true;
        }
        prev_bits = cur_bits;
    }

    buf.extend_from_slice(&bw.finish());
    buf
}

/// Decode float values from Gorilla XOR encoding.
pub fn decode_floats(data: &[u8], count: usize) -> Option<Vec<f64>> {
    if count == 0 {
        return Some(Vec::new());
    }
    if data.len() < 8 {
        return None;
    }

    let mut values = Vec::with_capacity(count);
    let first = f64::from_le_bytes(data[0..8].try_into().ok()?);
    values.push(first);

    if count == 1 {
        return Some(values);
    }

    let mut br = BitReader::new(&data[8..]);
    let mut prev_bits = first.to_bits();
    let mut prev_leading: u8 = 0;
    let mut prev_trailing: u8 = 0;
    let mut has_prev_window = false;

    while values.len() < count {
        let is_different = br.read_bit()?;
        if !is_different {
            values.push(f64::from_bits(prev_bits));
            continue;
        }

        // Bit convention (matches encoder / Gorilla paper): 0 = reuse window, 1 = new window.
        let is_new_window = br.read_bit()?;
        let (_leading, trailing, sig_len) = if !is_new_window {
            if !has_prev_window {
                return None;
            }
            let sig_len = 64 - prev_leading - prev_trailing;
            (prev_leading, prev_trailing, sig_len)
        } else {
            let leading = br.read_bits(5)? as u8;
            let sig_len = br.read_bits(6)? as u8;
            // sig_len of 0 means 64 significant bits (encoded as 0 in 6-bit field)
            let sig_len = if sig_len == 0 { 64 } else { sig_len };
            if leading as u32 + sig_len as u32 > 64 {
                return None;
            }
            let trailing = 64 - leading - sig_len;
            prev_leading = leading;
            prev_trailing = trailing;
            has_prev_window = true;
            (leading, trailing, sig_len)
        };

        if sig_len == 0 {
            // All zero XOR shouldn't reach here (handled by is_different=false),
            // but guard against it.
            return None;
        }

        let meaningful = br.read_bits(sig_len)?;
        let xor = meaningful << trailing;
        let cur_bits = prev_bits ^ xor;
        values.push(f64::from_bits(cur_bits));
        prev_bits = cur_bits;
    }

    Some(values)
}

// ── Integer Value Encoding (Delta-of-Delta) ──

/// Encode integer values using delta-of-delta (same scheme as timestamps).
///
/// Reuses the variable-width dod groups from `encode_timestamps`.
pub fn encode_integers(values: &[i64]) -> Vec<u8> {
    encode_timestamps(values)
}

/// Decode integer values from delta-of-delta encoding.
pub fn decode_integers(data: &[u8], count: usize) -> Option<Vec<i64>> {
    decode_timestamps(data, count)
}


// ── Block Compression ──

/// Compress a block using zstd.
///
/// Plan ③: goes through `zstd_stable::compress_stable`, whose src/dst scratch
/// lives in the same thread-local slot as the CCtx (see module docs). The
/// returned `Vec` is a caller-owned copy and may be freed immediately.
pub fn compress_block(data: &[u8]) -> Vec<u8> {
    // Historical note: this site hardcoded level 3 while sstable uses the
    // configured `compression_level`. Kept at 3 to avoid a silent
    // compatibility change in on-disk TSM blocks.
    const TSM_COMPRESSION_LEVEL: i32 = 3;
    match crate::zstd_stable::compress_stable(data, TSM_COMPRESSION_LEVEL) {
        Some(compressed) => compressed,
        None => {
            tracing::warn!(
                "zstd compress failed — storing RAW tsm block (len={})",
                data.len()
            );
            data.to_vec()
        }
    }
}

/// Decompress a block using zstd.
///
/// Bounded one-shot path — never `zstd::decode_all`. The streaming decoder
/// can wildcopy-write past the caller buffer on a full/corrupt frame, which
/// is the heap-corruption class we already fixed in SSTable reads.
/// DCtx is fresh per call (reuse disabled — see sstable::zstd_decompress_to).
pub fn decompress_block(data: &[u8]) -> onto_core::Result<Vec<u8>> {
    const MAX_BLOCK: usize = 64 * 1024 * 1024;
    if data.is_empty() {
        return Err(onto_core::CoreError::corruption("empty zstd block"));
    }
    let declared = match zstd::zstd_safe::get_frame_content_size(data) {
        Ok(Some(0)) => {
            return Err(onto_core::CoreError::corruption(
                "zstd frame declares empty content",
            ))
        }
        Ok(Some(n)) if n as usize > MAX_BLOCK => {
            return Err(onto_core::CoreError::corruption(format!(
                "zstd frame declares {} bytes, exceeds limit {}",
                n, MAX_BLOCK
            )))
        }
        Ok(Some(n)) => Some(n as usize),
        Ok(None) => None,
        Err(_) => {
            return Err(onto_core::CoreError::corruption(
                "invalid zstd frame header",
            ))
        }
    };

    let try_once = |out_cap: usize| -> std::result::Result<Vec<u8>, isize> {
        if out_cap == 0 {
            return Err(-64);
        }
        // Layout: [out_cap dst][wildcopy slack][guard canary]. zstd only
        // sees out_cap; intact canary proves nothing wrote past the allocation.
        const MARGIN: usize = 64;
        const CANARY: [u8; 16] = [
            0xC5, 0x9A, 0x3B, 0x71, 0xE2, 0x4D, 0x88, 0x16, 0x5F, 0xA3, 0x0C, 0xD7, 0x64, 0x29,
            0xB1, 0x7E,
        ];
        let canary_start = out_cap.saturating_add(MARGIN);
        let mut buf = vec![0u8; canary_start.saturating_add(CANARY.len())];
        buf[canary_start..].copy_from_slice(&CANARY);
        let written = crate::lsm::sstable::zstd_decompress_to(&mut buf[..out_cap], data)?;
        if buf[canary_start..] != CANARY[..] {
            return Err(-80);
        }
        buf.truncate(written);
        Ok(buf)
    };

    if let Some(n) = declared {
        return try_once(n).map_err(|e| {
            if e == -80 {
                onto_core::CoreError::corruption(
                    "zstd wrote past output buffer (guard canary smashed — corrupt frame)",
                )
            } else {
                onto_core::CoreError::corruption(format!("zstd decompression failed: {}", e))
            }
        });
    }

    let mut cap = data
        .len()
        .saturating_mul(4)
        .clamp(64 * 1024, 4 * 1024 * 1024)
        .min(MAX_BLOCK);
    loop {
        match try_once(cap) {
            Ok(buf) => return Ok(buf),
            Err(e) => {
                if e == -80 {
                    return Err(onto_core::CoreError::corruption(
                        "zstd wrote past output buffer (guard canary smashed — corrupt frame)",
                    ));
                }
                if e != -70 || cap >= MAX_BLOCK {
                    return Err(onto_core::CoreError::corruption(format!(
                        "zstd decompression failed: {}",
                        e
                    )));
                }
                cap = cap.saturating_mul(2).min(MAX_BLOCK);
            }
        }
    }
}

// ── TSM Writer ──

/// Writer for TSM files.
pub struct TsmWriter {
    /// Current blocks being built (one per series).
    blocks: BTreeMap<String, TsBlock>,
    /// Written blocks (ready for flushing).
    written_blocks: Vec<TsBlock>,
}

impl Default for TsmWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl TsmWriter {
    pub fn new() -> Self {
        Self {
            blocks: BTreeMap::new(),
            written_blocks: Vec::new(),
        }
    }

    /// Write a point to the appropriate block.
    pub fn write(&mut self, series_key: String, point: TsPoint) {
        let key = series_key.clone();
        let is_full = {
            let block = self
                .blocks
                .entry(series_key)
                .or_insert_with(|| TsBlock::new(key.clone()));
            block.push(point);
            block.is_full()
        };

        if is_full {
            if let Some(full_block) = self.blocks.remove(&key) {
                self.written_blocks.push(full_block);
            }
        }
    }

    /// Flush all remaining blocks.
    pub fn flush(&mut self) -> Vec<TsBlock> {
        let mut blocks: Vec<TsBlock> = self.blocks.values().cloned().collect();
        self.blocks.clear();
        blocks.append(&mut self.written_blocks);
        blocks
    }

    /// Encode blocks to bytes for storage.
    pub fn encode_blocks(blocks: &[TsBlock]) -> Vec<u8> {
        let mut buf = Vec::new();

        // Write header
        buf.extend_from_slice(TSM_MAGIC);
        buf.push(TSM_VERSION);

        // Write block count (saturating cast)
        let block_count = blocks.len().min(u32::MAX as usize) as u32;
        buf.extend_from_slice(&block_count.to_le_bytes());

        let mut index = TsmIndex {
            entries: Vec::with_capacity(blocks.len()),
        };

        // Write each block, tracking offsets for the footer index
        for block in blocks {
            let block_offset = buf.len() as u64;

            // Encode timestamps
            let ts_encoded = encode_timestamps(&block.timestamps);

            // Encode values based on type
            let val_encoded = match block.values.first() {
                Some(TsValue::Float(_)) => {
                    let floats: Vec<f64> = block
                        .values
                        .iter()
                        .filter_map(|v| {
                            if let TsValue::Float(f) = v {
                                Some(*f)
                            } else {
                                None
                            }
                        })
                        .collect();
                    encode_floats(&floats)
                }
                Some(TsValue::Integer(_)) => {
                    let ints: Vec<i64> = block
                        .values
                        .iter()
                        .filter_map(|v| {
                            if let TsValue::Integer(i) = v {
                                Some(*i)
                            } else {
                                None
                            }
                        })
                        .collect();
                    encode_integers(&ints)
                }
                _ => Vec::new(),
            };

            // Write block header (saturating casts)
            let key_len = block.series_key.len().min(u16::MAX as usize) as u16;
            let count = block.timestamps.len().min(u32::MAX as usize) as u32;
            buf.extend_from_slice(&key_len.to_le_bytes());
            buf.extend_from_slice(block.series_key.as_bytes());
            buf.extend_from_slice(&block.min_timestamp.to_le_bytes());
            buf.extend_from_slice(&block.max_timestamp.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());

            // Write compressed timestamp data
            let ts_compressed = compress_block(&ts_encoded);
            let ts_len = ts_compressed.len().min(u32::MAX as usize) as u32;
            buf.extend_from_slice(&ts_len.to_le_bytes());
            buf.extend_from_slice(&ts_compressed);

            // Write compressed value data
            let val_compressed = compress_block(&val_encoded);
            let val_len = val_compressed.len().min(u32::MAX as usize) as u32;
            buf.extend_from_slice(&val_len.to_le_bytes());
            buf.extend_from_slice(&val_compressed);

            let block_size = (buf.len() as u64) - block_offset;
            index.entries.push(BlockEntry {
                series_key: block.series_key.clone(),
                min_timestamp: block.min_timestamp,
                max_timestamp: block.max_timestamp,
                offset: block_offset,
                size: block_size.min(u32::MAX as u64) as u32,
            });
        }

        // Sort index by (series_key, min_timestamp) for binary search
        index.entries.sort_by(|a, b| {
            a.series_key
                .cmp(&b.series_key)
                .then(a.min_timestamp.cmp(&b.min_timestamp))
        });

        // Write footer: [index entries...] [entry_count:u32] [footer_len:u32] [magic:"TSMI"]
        let footer_start = buf.len();
        for entry in &index.entries {
            let key_len = entry.series_key.len().min(u16::MAX as usize) as u16;
            buf.extend_from_slice(&key_len.to_le_bytes());
            buf.extend_from_slice(entry.series_key.as_bytes());
            buf.extend_from_slice(&entry.min_timestamp.to_le_bytes());
            buf.extend_from_slice(&entry.max_timestamp.to_le_bytes());
            buf.extend_from_slice(&entry.offset.to_le_bytes());
            buf.extend_from_slice(&entry.size.to_le_bytes());
        }
        let footer_len = (buf.len() - footer_start) as u32;
        let entry_count = index.entries.len().min(u32::MAX as usize) as u32;
        buf.extend_from_slice(&entry_count.to_le_bytes());
        buf.extend_from_slice(&footer_len.to_le_bytes());
        buf.extend_from_slice(b"TSMI");

        buf
    }
}

// ── TSM Reader ──

/// Reader for TSM files.
pub struct TsmReader;

impl TsmReader {
    /// Decode blocks from bytes (skipping footer if present).
    pub fn decode_blocks(data: &[u8]) -> Option<Vec<TsBlock>> {
        if data.len() < 9 {
            return None;
        }

        // Verify magic
        if &data[0..4] != TSM_MAGIC {
            return None;
        }

        let _version = data[4];
        let block_count = u32::from_le_bytes(data[5..9].try_into().ok()?) as usize;
        // Cap allocation to prevent OOM from malformed data
        if block_count > 1_000_000 {
            return None;
        }

        // Determine data boundary (before footer if present)
        let data_end = Self::data_end(data);

        let mut blocks = Vec::with_capacity(block_count);
        let mut pos = 9;

        for _ in 0..block_count {
            if pos + 2 > data_end {
                return None;
            }
            let key_len = u16::from_le_bytes(data[pos..pos + 2].try_into().ok()?) as usize;
            pos += 2;

            if pos + key_len > data_end {
                return None;
            }
            let series_key = String::from_utf8(data[pos..pos + key_len].to_vec()).ok()?;
            pos += key_len;

            if pos + 24 > data_end {
                return None;
            }
            let min_timestamp = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            let max_timestamp = i64::from_le_bytes(data[pos + 8..pos + 16].try_into().ok()?);
            let count = u32::from_le_bytes(data[pos + 16..pos + 20].try_into().ok()?) as usize;
            pos += 20;

            // Read compressed timestamp data
            if pos + 4 > data_end {
                return None;
            }
            let ts_size = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;

            if pos + ts_size > data_end {
                return None;
            }
            let ts_compressed = &data[pos..pos + ts_size];
            pos += ts_size;

            // Read compressed value data
            if pos + 4 > data_end {
                return None;
            }
            let val_size = u32::from_le_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
            pos += 4;

            if pos + val_size > data_end {
                return None;
            }
            let val_compressed = &data[pos..pos + val_size];
            pos += val_size;

            // Decompress and decode
            let ts_data = decompress_block(ts_compressed).ok()?;
            let timestamps = decode_timestamps(&ts_data, count)?;

            let val_data = decompress_block(val_compressed).ok()?;
            // For now, assume float values
            let floats = decode_floats(&val_data, count)?;
            let values: Vec<TsValue> = floats.into_iter().map(TsValue::Float).collect();

            blocks.push(TsBlock {
                series_key,
                min_timestamp,
                max_timestamp,
                timestamps,
                values,
            });
        }

        Some(blocks)
    }

    /// Determine the end of the block data region (before footer if present).
    ///
    /// Returns `data.len()` for legacy files without a footer, or the offset
    /// where the footer index starts.
    fn data_end(data: &[u8]) -> usize {
        // Footer layout (at end): [entries...] [entry_count:u32] [footer_len:u32] [magic:"TSMI"]
        // Check last 12 bytes for footer magic.
        if data.len() < 12 {
            return data.len();
        }
        let len = data.len();
        if &data[len - 4..len] == b"TSMI" {
            let footer_len = u32::from_le_bytes(data[len - 8..len - 4].try_into().unwrap_or([0; 4])) as usize;
            let entry_count = u32::from_le_bytes(data[len - 12..len - 8].try_into().unwrap_or([0; 4])) as usize;
            // Validate: footer should not exceed data size
            if entry_count <= 1_000_000 && footer_len <= len {
                return len - 12 - footer_len;
            }
        }
        data.len()
    }

    /// Decode the footer index from a TSM file. Returns None if no footer.
    pub fn decode_index(data: &[u8]) -> Option<TsmIndex> {
        if data.len() < 12 {
            return None;
        }
        let len = data.len();
        if &data[len - 4..len] != b"TSMI" {
            return None;
        }
        let footer_len = u32::from_le_bytes(data[len - 8..len - 4].try_into().ok()?) as usize;
        let entry_count = u32::from_le_bytes(data[len - 12..len - 8].try_into().ok()?) as usize;

        if entry_count > 1_000_000 || footer_len > len {
            return None;
        }

        let footer_start = len - 12 - footer_len;
        let mut pos = footer_start;
        let mut entries = Vec::with_capacity(entry_count);

        for _ in 0..entry_count {
            if pos + 2 > len - 12 {
                return None;
            }
            let key_len = u16::from_le_bytes(data[pos..pos + 2].try_into().ok()?) as usize;
            pos += 2;

            if pos + key_len > len - 12 {
                return None;
            }
            let series_key = String::from_utf8(data[pos..pos + key_len].to_vec()).ok()?;
            pos += key_len;

            if pos + 28 > len - 12 {
                return None;
            }
            let min_timestamp = i64::from_le_bytes(data[pos..pos + 8].try_into().ok()?);
            let max_timestamp = i64::from_le_bytes(data[pos + 8..pos + 16].try_into().ok()?);
            let offset = u64::from_le_bytes(data[pos + 16..pos + 24].try_into().ok()?);
            let size = u32::from_le_bytes(data[pos + 24..pos + 28].try_into().ok()?);
            pos += 28;

            entries.push(BlockEntry {
                series_key,
                min_timestamp,
                max_timestamp,
                offset,
                size,
            });
        }

        Some(TsmIndex { entries })
    }
}

// ── TsmStore: file-level TSM management for engine integration ──

/// Manages TSM files on disk and an in-memory writer.
///
/// Time-series entries (detected by a `ts:` key prefix in the memtable) are
/// routed here during flush. Points accumulate in a `TsmWriter`; when the
/// block limit is reached or an explicit flush occurs, the writer encodes
/// blocks to a `.tsm` file under `data_dir`.
pub struct TsmStore {
    /// Directory that holds `.tsm` files.
    data_dir: std::path::PathBuf,
    /// Current in-memory writer.
    writer: TsmWriter,
    /// File ID counter.
    file_counter: u64,
    /// Paths of all TSM files written so far.
    files: Vec<std::path::PathBuf>,
}

impl TsmStore {
    pub fn new(data_dir: std::path::PathBuf) -> Self {
        Self {
            data_dir,
            writer: TsmWriter::new(),
            file_counter: 0,
            files: Vec::new(),
        }
    }

    /// Write a single time-series point.
    pub fn write_point(&mut self, series_key: String, point: TsPoint) {
        self.writer.write(series_key, point);
    }

    /// Flush the in-memory writer to a `.tsm` file if it has data.
    /// Returns the file path written, or `None` if there was nothing to flush.
    pub fn flush_to_file(&mut self) -> Option<std::path::PathBuf> {
        let blocks = self.writer.flush();
        if blocks.is_empty() {
            return None;
        }
        let encoded = TsmWriter::encode_blocks(&blocks);
        self.file_counter += 1;
        let path = self.data_dir.join(format!("tsm_{:06}.tsm", self.file_counter));
        std::fs::create_dir_all(&self.data_dir).ok()?;
        std::fs::write(&path, &encoded).ok()?;
        self.files.push(path.clone());
        Some(path)
    }

    /// Query points for a series within `[start_ts, end_ts]` (inclusive).
    /// Scans all TSM files; results are sorted by timestamp.
    pub fn query(
        &self,
        series_key: &str,
        start_ts: i64,
        end_ts: i64,
    ) -> Vec<TsPoint> {
        let mut result = Vec::new();
        for path in &self.files {
            let data = match std::fs::read(path) {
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
                    if *ts >= start_ts && *ts <= end_ts {
                        result.push(TsPoint {
                            timestamp: *ts,
                            value: val.clone(),
                        });
                    }
                }
            }
        }
        result.sort_by_key(|p| p.timestamp);
        result
    }

    /// Paths of all TSM files on disk.
    pub fn file_paths(&self) -> &[std::path::PathBuf] {
        &self.files
    }

    /// Number of TSM files.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tsm_index_roundtrip() {
        let mut writer = TsmWriter::new();
        writer.write(
            "cpu.usage".to_string(),
            TsPoint {
                timestamp: 1000,
                value: TsValue::Float(1.0),
            },
        );
        writer.write(
            "cpu.usage".to_string(),
            TsPoint {
                timestamp: 2000,
                value: TsValue::Float(2.0),
            },
        );
        let blocks = writer.flush();
        let encoded = TsmWriter::encode_blocks(&blocks);

        let index = TsmReader::decode_index(&encoded).expect("footer index must decode");
        assert_eq!(index.entries.len(), 1);
        assert_eq!(index.entries[0].series_key, "cpu.usage");
        assert_eq!(index.entries[0].min_timestamp, 1000);
        assert_eq!(index.entries[0].max_timestamp, 2000);
    }

    #[test]
    fn test_timestamp_encoding() {
        let timestamps = vec![1000, 1010, 1020, 1030, 1040];
        let encoded = encode_timestamps(&timestamps);
        let decoded = decode_timestamps(&encoded, timestamps.len()).unwrap();
        assert_eq!(timestamps, decoded);
    }

    #[test]
    fn test_timestamp_encoding_irregular() {
        let timestamps = vec![1000, 1005, 2000, 2001, 5000];
        let encoded = encode_timestamps(&timestamps);
        let decoded = decode_timestamps(&encoded, timestamps.len()).unwrap();
        assert_eq!(timestamps, decoded);
    }

    #[test]
    fn test_float_encoding() {
        let values = vec![1.0, 1.1, 1.2, 1.3, 1.4];
        let encoded = encode_floats(&values);
        let decoded = decode_floats(&encoded, values.len()).unwrap();
        assert_eq!(values.len(), decoded.len());
        for (a, b) in values.iter().zip(decoded.iter()) {
            assert!((a - b).abs() < 1e-10);
        }
    }

    #[test]
    fn test_integer_encoding() {
        let values = vec![100, 110, 120, 130, 140];
        let encoded = encode_integers(&values);
        let decoded = decode_integers(&encoded, values.len()).unwrap();
        assert_eq!(values, decoded);
    }

    #[test]
    fn test_block_operations() {
        let mut block = TsBlock::new("cpu.usage".to_string());
        block.push(TsPoint {
            timestamp: 1000,
            value: TsValue::Float(0.5),
        });
        block.push(TsPoint {
            timestamp: 1010,
            value: TsValue::Float(0.6),
        });

        assert_eq!(block.len(), 2);
        assert_eq!(block.min_timestamp, 1000);
        assert_eq!(block.max_timestamp, 1010);
    }

    #[test]
    fn test_tsm_writer_reader() {
        let mut writer = TsmWriter::new();

        // Write some points
        for i in 0..10 {
            writer.write(
                "cpu.usage".to_string(),
                TsPoint {
                    timestamp: 1000 + i * 10,
                    value: TsValue::Float(0.5 + i as f64 * 0.1),
                },
            );
        }

        let blocks = writer.flush();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].len(), 10);

        // Encode and decode
        let encoded = TsmWriter::encode_blocks(&blocks);
        let decoded = TsmReader::decode_blocks(&encoded).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].series_key, "cpu.usage");
        assert_eq!(decoded[0].timestamps.len(), 10);
    }

    #[test]
    fn test_tsm_multiple_series() {
        let mut writer = TsmWriter::new();

        // Write to multiple series
        for i in 0..5 {
            writer.write(
                "cpu.usage".to_string(),
                TsPoint {
                    timestamp: 1000 + i,
                    value: TsValue::Float(0.5),
                },
            );
            writer.write(
                "memory.used".to_string(),
                TsPoint {
                    timestamp: 1000 + i,
                    value: TsValue::Integer(1024),
                },
            );
        }

        let blocks = writer.flush();
        assert_eq!(blocks.len(), 2);
    }

    #[test]
    fn debug_float_encoding() {
        let values = vec![1.0f64, 1.1];
        let encoded = encode_floats(&values);
        eprintln!("encoded len={}, bytes={:?}", encoded.len(), &encoded[..encoded.len().min(40)]);
        let decoded = decode_floats(&encoded, values.len());
        eprintln!("decoded={:?}", decoded);
        assert!(decoded.is_some(), "decode returned None");
        let d = decoded.unwrap();
        assert_eq!(d.len(), 2);
        assert!((d[0] - 1.0).abs() < 1e-15);
        assert!((d[1] - 1.1).abs() < 1e-15);
    }

    #[test]
    fn test_compression_roundtrip() {
        let data = b"Hello, World! This is a test of compression.";
        let compressed = compress_block(data);
        let decompressed = decompress_block(&compressed).unwrap();
        assert_eq!(data.to_vec(), decompressed);
    }
}
