//! Process-identity tokens for cross-process-safe naming and sequence minting.
//!
//! Several engine instances may share one data dir (e.g. a one-shot CLI and a
//! long-lived FFI writer). Every shared name and every sequence number must
//! stay disjoint across processes without cross-process locks.

use std::sync::OnceLock;

/// Process nonce: pid folded with the process start timestamp. Unique across
/// concurrent processes (pids are unique among live processes; the timestamp
/// separates pid reuse) and stable for the life of the process. Used in
/// per-process file names (SST output names, WAL names).
pub(crate) fn nonce() -> u64 {
    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let pid = std::process::id() as u64;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        (pid << 32) | (nanos & 0xFFFF_FFFF)
    })
}

/// 22-bit token distinct among live processes (kernel-assigned pids; Linux
/// `pid_max` ≤ 2^22). Folded into the low bits of time-based sequence
/// numbers so two processes never mint the same `SeqNo`.
pub(crate) fn pid_token() -> u64 {
    u64::from(std::process::id()) & 0x3F_FFFF
}
