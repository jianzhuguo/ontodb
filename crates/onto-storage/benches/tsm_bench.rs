//! Benchmark: TSM write/read throughput, range-query latency, and the
//! compression ratio of the Gorilla + delta-of-delta codec.
//!
//! Every workload is driven by a fixed-seed LCG so repeated runs on the same
//! host produce comparable numbers.
//!
//! Run: `cargo bench -p onto-storage --bench tsm_bench`

use onto_storage::tiered_storage::{TieredConfig, TieredStorage};
use onto_storage::tsm::{TsPoint, TsValue, TsmReader, TsmWriter};
use std::time::Instant;

const NS_PER_SEC: i64 = 1_000_000_000;

/// Deterministic LCG — keeps every run's data identical.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn unit(&mut self) -> f64 {
        ((self.next() >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

#[derive(Clone, Copy)]
enum Profile {
    Constant,
    Drift,
    Step,
    Sine,
    Noise,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Profile::Constant => "constant",
            Profile::Drift => "slow-drift",
            Profile::Step => "step",
            Profile::Sine => "sine-wave",
            Profile::Noise => "random-noise",
        }
    }

    fn points(self, n: usize, base_ts: i64, jitter: bool) -> Vec<TsPoint> {
        let mut rng = Lcg(0x5EED_5EED_5EED_5EED);
        let mut out = Vec::with_capacity(n);
        let mut ts = base_ts;
        for i in 0..n {
            if i > 0 {
                ts += NS_PER_SEC;
                if jitter {
                    // Deterministic ±0.5s jitter; steps stay ≥0.5s so order holds.
                    ts += ((rng.unit() - 0.5) * NS_PER_SEC as f64) as i64;
                }
            }
            let value = match self {
                Profile::Constant => 42.0,
                Profile::Drift => i as f64 * 0.001,
                Profile::Step => {
                    if (i / 10) % 2 == 0 {
                        1.0
                    } else {
                        10.0
                    }
                }
                Profile::Sine => ((i as f64) * 0.01).sin() * 100.0,
                Profile::Noise => rng.unit() * 1_000_000.0,
            };
            out.push(TsPoint {
                timestamp: ts,
                value: TsValue::Float(value),
            });
        }
        out
    }
}

fn encode_series(points: &[TsPoint]) -> Vec<u8> {
    let mut writer = TsmWriter::new();
    for p in points {
        writer.write("bench.series".to_string(), p.clone());
    }
    let blocks = writer.flush();
    TsmWriter::encode_blocks(&blocks)
}

fn main() {
    println!("=== TSM benchmark (Gorilla values + delta-of-delta timestamps) ===");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    println!("run unix-secs: {now_secs}\n");

    // ── 1. Compression ratio (7.6) ──
    const COMPRESS_N: usize = 100_000;
    let base_ts = 1_700_000_000 * NS_PER_SEC;
    // Uncompressed baseline: 8B timestamp + 8B f64 per point.
    let raw_bytes = COMPRESS_N * 16;
    println!("--- Compression ratio ({COMPRESS_N} points/series) ---");
    println!(
        "{:<18} {:>12} {:>12} {:>10}",
        "profile", "raw bytes", "encoded", "of raw"
    );
    for (profile, jitter) in [
        (Profile::Constant, false),
        (Profile::Drift, false),
        (Profile::Step, false),
        (Profile::Sine, false),
        (Profile::Noise, false),
        (Profile::Drift, true),
    ] {
        let pts = profile.points(COMPRESS_N, base_ts, jitter);
        let encoded = encode_series(&pts);
        let label = if jitter {
            format!("{}+jitter", profile.name())
        } else {
            profile.name().to_string()
        };
        println!(
            "{:<18} {:>12} {:>12} {:>9.1}%",
            label,
            raw_bytes,
            encoded.len(),
            encoded.len() as f64 / raw_bytes as f64 * 100.0
        );
    }

    // ── 2. Write + read throughput (7.5) ──
    const N: usize = 1_000_000;
    println!("\n--- Throughput ({N} points, slow-drift series) ---");
    let pts = Profile::Drift.points(N, base_ts, false);

    let start = Instant::now();
    let encoded = encode_series(&pts);
    let write_elapsed = start.elapsed();
    println!(
        "write+encode:       {:>8.3}s  ({:.0} points/sec)",
        write_elapsed.as_secs_f64(),
        N as f64 / write_elapsed.as_secs_f64()
    );

    let start = Instant::now();
    let blocks = TsmReader::decode_blocks(&encoded).expect("decode must succeed");
    let read_elapsed = start.elapsed();
    let decoded: usize = blocks.iter().map(|b| b.timestamps.len()).sum();
    assert_eq!(decoded, N, "decode must return every point");
    println!(
        "decode:             {:>8.3}s  ({:.0} points/sec)",
        read_elapsed.as_secs_f64(),
        decoded as f64 / read_elapsed.as_secs_f64()
    );

    // Tiered storage ingest: hot-buffer writes + flush to a warm TSM file.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut tiered = TieredStorage::new(TieredConfig {
        data_dir: dir.path().to_path_buf(),
        hot_max_bytes: 64 * 1024 * 1024,
        ..Default::default()
    })
    .expect("tiered storage");
    let start = Instant::now();
    for p in &pts {
        let _ = tiered.write("bench.series".to_string(), p.clone());
    }
    tiered.flush_hot_to_warm().expect("flush to warm");
    let ingest_elapsed = start.elapsed();
    println!(
        "tiered write+flush: {:>8.3}s  ({:.0} points/sec)",
        ingest_elapsed.as_secs_f64(),
        N as f64 / ingest_elapsed.as_secs_f64()
    );

    // ── 3. Range-query latency through TieredStorage (warm tier) ──
    let end_ts = base_ts + (N as i64) * NS_PER_SEC;
    let _ = tiered.query("bench.series", base_ts, end_ts); // warm-up
    const RUNS: u32 = 20;

    let start = Instant::now();
    for _ in 0..RUNS {
        let out = tiered.query("bench.series", base_ts, end_ts);
        std::hint::black_box(out);
    }
    let full_us = start.elapsed().as_secs_f64() * 1e6 / f64::from(RUNS);

    let mid = base_ts + (N as i64 / 2) * NS_PER_SEC;
    let narrow_end = mid + (N as i64 / 100) * NS_PER_SEC;
    let start = Instant::now();
    for _ in 0..RUNS {
        let out = tiered.query("bench.series", mid, narrow_end);
        std::hint::black_box(out);
    }
    let narrow_us = start.elapsed().as_secs_f64() * 1e6 / f64::from(RUNS);

    println!("\n--- Query latency (warm tier, avg over {RUNS} runs) ---");
    println!("full range:         {full_us:>10.1} µs  (returns {N} points)");
    println!(
        "1% window:          {narrow_us:>10.1} µs  (warm tier is a full-file scan today)"
    );

    println!("\nnote: single-threaded codec/ingest paths; host-dependent. Workloads are");
    println!("deterministic (fixed-seed LCG) so ratios and rates repeat on the same host.");
}
