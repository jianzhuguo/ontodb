// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! Time series data types for OntoDB.
//!
//! Supports:
//! - Timestamp with nanosecond precision
//! - Time series data points (timestamp + value)
//! - Window functions (Tumbling, Hopping, Session)
//! - DTW distance calculation
//! - Basic statistical aggregations
//!
//! Design: Time series data is stored as regular LSM entries with
//! timestamp-encoded keys for efficient range scans.

use serde::{Deserialize, Serialize};
use std::fmt;

// ── Timestamp ──

/// Nanosecond-precision timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// Create from Unix seconds.
    pub fn from_secs(secs: i64) -> Self {
        Timestamp(secs * 1_000_000_000)
    }

    /// Create from Unix milliseconds.
    pub fn from_millis(millis: i64) -> Self {
        Timestamp(millis * 1_000_000)
    }

    /// Create from Unix nanoseconds.
    pub fn from_nanos(nanos: i64) -> Self {
        Timestamp(nanos)
    }

    /// Current time.
    pub fn now() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(i64::MAX as u128) as i64;
        Timestamp(nanos)
    }

    /// Get as Unix seconds.
    pub fn as_secs(&self) -> i64 {
        self.0 / 1_000_000_000
    }

    /// Get as Unix milliseconds.
    pub fn as_millis(&self) -> i64 {
        self.0 / 1_000_000
    }

    /// Get as Unix nanoseconds.
    pub fn as_nanos(&self) -> i64 {
        self.0
    }

    /// Duration between two timestamps.
    pub fn duration_since(&self, earlier: &Timestamp) -> Duration {
        Duration(self.0 - earlier.0)
    }

    /// Add a duration.
    pub fn add(&self, dur: Duration) -> Timestamp {
        Timestamp(self.0 + dur.0)
    }

    /// Subtract a duration.
    pub fn sub(&self, dur: Duration) -> Timestamp {
        Timestamp(self.0 - dur.0)
    }

    /// Truncate to the start of the given unit (UTC).
    ///
    /// Units: `microsecond`, `millisecond`, `second`, `minute`, `hour`,
    /// `day`, `week` (Monday-anchored), `month`, `year`. Unknown unit
    /// returns `None` (callers surface that as SQL `NULL`).
    pub fn truncate(&self, unit: &str) -> Option<Timestamp> {
        const NS_US: i64 = 1_000;
        const NS_MS: i64 = 1_000_000;
        const NS_SEC: i64 = 1_000_000_000;
        const NS_MIN: i64 = 60 * NS_SEC;
        const NS_HOUR: i64 = 60 * NS_MIN;
        const NS_DAY: i64 = 24 * NS_HOUR;
        let t = self.0;
        match unit.to_ascii_lowercase().as_str() {
            "microsecond" | "us" | "usec" => Some(Timestamp(t - t.rem_euclid(NS_US))),
            "millisecond" | "ms" | "msec" => Some(Timestamp(t - t.rem_euclid(NS_MS))),
            "second" | "s" | "sec" | "seconds" => Some(Timestamp(t - t.rem_euclid(NS_SEC))),
            "minute" | "min" | "minutes" => Some(Timestamp(t - t.rem_euclid(NS_MIN))),
            "hour" | "h" | "hours" => Some(Timestamp(t - t.rem_euclid(NS_HOUR))),
            "day" | "d" | "days" => Some(Timestamp(t - t.rem_euclid(NS_DAY))),
            "week" | "w" | "weeks" => {
                // Monday-anchored: floor to day, then back up to Monday.
                let day = Timestamp(t - t.rem_euclid(NS_DAY));
                let days = day.0.div_euclid(NS_DAY);
                // 1970-01-01 was a Thursday (weekday 4). Monday = weekday 1.
                let weekday = ((days % 7) + 4).rem_euclid(7); // 0=Sun .. 6=Sat
                let back = (weekday + 6) % 7; // days since Monday
                Some(Timestamp(day.0 - back as i64 * NS_DAY))
            }
            "month" | "months" => {
                let (y, m, _) = civil_from_days(self.0.div_euclid(NS_DAY));
                Some(Timestamp(days_from_civil(y, m, 1) * NS_DAY))
            }
            "year" | "years" => {
                let (y, _, _) = civil_from_days(self.0.div_euclid(NS_DAY));
                Some(Timestamp(days_from_civil(y, 1, 1) * NS_DAY))
            }
            _ => None,
        }
    }

    /// Format as RFC 3339 / ISO 8601 UTC: `YYYY-MM-DDTHH:MM:SS.fffffffffZ`.
    /// Sub-second digits are trimmed of trailing zeros; whole seconds drop the fraction.
    pub fn to_iso(&self) -> String {
        let (y, mo, d, h, mi, s, nanos) = self.civil_utc();
        if nanos == 0 {
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
        } else {
            let frac = format!("{nanos:09}");
            let frac = frac.trim_end_matches('0');
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{frac}Z")
        }
    }

    /// Format as a calendar date only: `YYYY-MM-DD`.
    pub fn to_date(&self) -> String {
        let (y, mo, d, _, _, _, _) = self.civil_utc();
        format!("{y:04}-{mo:02}-{d:02}")
    }

    /// Civil UTC calendar breakdown: (year, month, day, hour, minute, second, nanosecond).
    pub fn civil_utc(&self) -> (i64, u32, u32, u32, u32, u32, u32) {
        const NS_DAY: i64 = 86_400_000_000_000;
        let days = self.0.div_euclid(NS_DAY);
        let rem = self.0.rem_euclid(NS_DAY);
        let (y, mo, d) = civil_from_days(days);
        let h = (rem / 3_600_000_000_000) as u32;
        let mi = (rem % 3_600_000_000_000 / 60_000_000_000) as u32;
        let s = (rem % 60_000_000_000 / 1_000_000_000) as u32;
        let nanos = (rem % 1_000_000_000) as u32;
        (y, mo, d, h, mi, s, nanos)
    }

    /// Parse an ISO 8601 / RFC 3339 timestamp (UTC).
    ///
    /// Accepted forms:
    /// - `YYYY-MM-DD`                          → midnight UTC
    /// - `YYYY-MM-DDTHH:MM:SS[.fff…][Z|±HH:MM]`
    /// - `YYYY-MM-DD HH:MM:SS[.fff…][Z|±HH:MM]` (space separator)
    ///
    /// A missing offset is treated as UTC. Offset form is converted to UTC.
    pub fn parse_iso(s: &str) -> Option<Timestamp> {
        let s = s.trim();
        let bytes = s.as_bytes();
        if bytes.len() < 10 {
            return None;
        }
        let year: i64 = s.get(0..4)?.parse().ok()?;
        if bytes[4] != b'-' {
            return None;
        }
        let month: u32 = s.get(5..7)?.parse().ok()?;
        if bytes[7] != b'-' {
            return None;
        }
        let day: u32 = s.get(8..10)?.parse().ok()?;
        if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
            return None;
        }
        let days = days_from_civil(year, month, day);
        if s.len() == 10 {
            return Some(Timestamp(days * 86_400_000_000_000));
        }
        // Date-time part.
        let sep = bytes[10];
        if sep != b'T' && sep != b't' && sep != b' ' {
            return None;
        }
        if bytes.len() < 19 {
            return None;
        }
        let hour: u32 = s.get(11..13)?.parse().ok()?;
        if bytes[13] != b':' {
            return None;
        }
        let minute: u32 = s.get(14..16)?.parse().ok()?;
        if bytes[16] != b':' {
            return None;
        }
        let second: u32 = s.get(17..19)?.parse().ok()?;
        if hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        let mut nanos: i64 = 0;
        let mut pos = 19;
        // Fractional seconds.
        if pos < bytes.len() && bytes[pos] == b'.' {
            pos += 1;
            let start = pos;
            while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                pos += 1;
            }
            let frac = s.get(start..pos)?;
            // Normalize to 9 digits.
            let mut padded = frac.to_string();
            padded.truncate(9);
            while padded.len() < 9 {
                padded.push('0');
            }
            nanos = padded.parse::<i64>().ok()?;
        }
        // Offset: Z / z / ±HH:MM / ±HHMM / ±HH
        let mut offset_secs: i64 = 0;
        if pos < bytes.len() {
            let c = bytes[pos];
            if c == b'Z' || c == b'z' {
                pos += 1;
            } else if c == b'+' || c == b'-' {
                let sign = if c == b'-' { -1 } else { 1 };
                pos += 1;
                if pos + 2 > bytes.len() {
                    return None;
                }
                let oh: i64 = s.get(pos..pos + 2)?.parse().ok()?;
                pos += 2;
                let mut om: i64 = 0;
                if pos < bytes.len() && bytes[pos] == b':' {
                    pos += 1;
                }
                if pos + 2 <= bytes.len() && bytes[pos].is_ascii_digit() {
                    om = s.get(pos..pos + 2)?.parse().ok()?;
                    pos += 2;
                }
                if oh > 23 || om > 59 {
                    return None;
                }
                offset_secs = sign * (oh * 3600 + om * 60);
            } else {
                return None;
            }
        }
        // Trailing junk is rejected.
        if pos != bytes.len() {
            return None;
        }
        let total_ns = days * 86_400_000_000_000
            + hour as i64 * 3_600_000_000_000
            + minute as i64 * 60_000_000_000
            + second as i64 * 1_000_000_000
            + nanos
            - offset_secs * 1_000_000_000;
        Some(Timestamp(total_ns))
    }
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's civil_from_days.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as i64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) → days since 1970-01-01. Howard Hinnant's days_from_civil.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_iso())
    }
}

// ── Duration ──

/// Duration in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Duration(pub i64);

impl Duration {
    pub fn from_secs(secs: i64) -> Self {
        Duration(secs * 1_000_000_000)
    }

    pub fn from_millis(millis: i64) -> Self {
        Duration(millis * 1_000_000)
    }

    pub fn from_nanos(nanos: i64) -> Self {
        Duration(nanos)
    }

    pub fn as_secs(&self) -> f64 {
        self.0 as f64 / 1_000_000_000.0
    }

    pub fn as_millis(&self) -> f64 {
        self.0 as f64 / 1_000_000.0
    }

    /// Parse an interval string into a duration (nanoseconds).
    ///
    /// Accepts one or more `<number><unit>` pairs, whitespace/comma separated:
    /// `7 days`, `1 hour`, `30 minutes`, `1h30m`, `90s`, `'7 days'`.
    /// Units: `ns/us/ms/s/m/h/d/w` and the long `nanosecond(s)/microsecond(s)/
    /// millisecond(s)/second(s)/minute(s)/hour(s)/day(s)/week(s)`.
    /// A bare number is interpreted as **seconds** (SQL `INTERVAL '90'` style
    /// is not used; prefer an explicit unit).
    pub fn parse(s: &str) -> Option<Duration> {
        let s = s.trim().trim_matches(|c| c == '\'' || c == '"').trim();
        if s.is_empty() {
            return None;
        }
        let lower = s.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let mut total: i128 = 0;
        let mut i = 0;
        let mut saw_pair = false;
        while i < bytes.len() {
            // Skip separators.
            while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            // Number (integer or simple decimal).
            let num_start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            if num_start == i {
                return None; // expected a number
            }
            let num_str = &lower[num_start..i];
            let (int_part, frac_1e9) = if let Some(dot) = num_str.find('.') {
                let ip: i64 = num_str[..dot].parse().ok()?;
                // Take up to 9 fractional digits as a 1e-9 slice of 1.0.
                let frac = &num_str[dot + 1..];
                let mut padded = frac.to_string();
                padded.truncate(9);
                while padded.len() < 9 {
                    padded.push('0');
                }
                let fp: i64 = padded.parse().ok()?;
                (ip, fp)
            } else {
                (num_str.parse::<i64>().ok()?, 0)
            };
            // Optional whitespace between the number and its unit ("1 week").
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let unit_start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let unit = &lower[unit_start..i];
            let per_unit: i64 = match unit {
                "" | "s" | "sec" | "secs" | "second" | "seconds" => 1_000_000_000,
                "ns" | "nanosecond" | "nanoseconds" => 1,
                "us" | "usec" | "microsecond" | "microseconds" => 1_000,
                "ms" | "msec" | "millisecond" | "milliseconds" => 1_000_000,
                "m" | "min" | "mins" | "minute" | "minutes" => 60_000_000_000,
                "h" | "hr" | "hour" | "hours" => 3_600_000_000_000,
                "d" | "day" | "days" => 86_400_000_000_000,
                "w" | "week" | "weeks" => 7 * 86_400_000_000_000,
                _ => return None,
            };
            // The fraction scales the unit: `0.5h` = 30min. i128 keeps
            // `frac_1e9 * per_unit` (up to ~6e23) from overflowing.
            let nanos = (int_part as i128) * (per_unit as i128)
                + (frac_1e9 as i128 * per_unit as i128) / 1_000_000_000;
            total = total.checked_add(nanos)?;
            saw_pair = true;
        }
        if saw_pair && total >= i64::MIN as i128 && total <= i64::MAX as i128 {
            Some(Duration(total as i64))
        } else {
            None
        }
    }
}

// ── Data Point ──

/// A time series data point.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataPoint {
    pub timestamp: Timestamp,
    pub value: f64,
}

impl DataPoint {
    pub fn new(timestamp: Timestamp, value: f64) -> Self {
        Self { timestamp, value }
    }
}

// ── Time Series ──

/// A time series: sorted sequence of data points.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSeries {
    pub name: String,
    pub points: Vec<DataPoint>,
}

impl TimeSeries {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            points: Vec::new(),
        }
    }

    /// Add a data point (maintains sorted order).
    pub fn push(&mut self, point: DataPoint) {
        self.points.push(point);
    }

    /// Sort points by timestamp.
    pub fn sort(&mut self) {
        self.points.sort_by_key(|p| p.timestamp);
    }

    /// Number of points.
    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Time range of the series.
    pub fn time_range(&self) -> Option<(Timestamp, Timestamp)> {
        if self.points.is_empty() {
            return None;
        }
        Some((
            self.points.first()?.timestamp,
            self.points.last()?.timestamp,
        ))
    }

    /// Filter points by time range [start, end).
    pub fn range(&self, start: Timestamp, end: Timestamp) -> Vec<&DataPoint> {
        self.points
            .iter()
            .filter(|p| p.timestamp >= start && p.timestamp < end)
            .collect()
    }

    /// Mean value.
    pub fn mean(&self) -> f64 {
        if self.points.is_empty() {
            return 0.0;
        }
        let sum: f64 = self.points.iter().map(|p| p.value).sum();
        sum / self.points.len() as f64
    }

    /// Standard deviation.
    pub fn std_dev(&self) -> f64 {
        let mean = self.mean();
        let variance: f64 = self.points.iter().map(|p| (p.value - mean).powi(2)).sum();
        (variance / self.points.len() as f64).sqrt()
    }

    /// Min value.
    pub fn min(&self) -> f64 {
        self.points
            .iter()
            .map(|p| p.value)
            .fold(f64::INFINITY, f64::min)
    }

    /// Max value.
    pub fn max(&self) -> f64 {
        self.points
            .iter()
            .map(|p| p.value)
            .fold(f64::NEG_INFINITY, f64::max)
    }
}

// ── Window Functions ──

/// Window type for time series aggregation.
#[derive(Debug, Clone)]
pub enum WindowType {
    /// Fixed-size, non-overlapping windows.
    Tumbling(Duration),
    /// Fixed-size, potentially overlapping windows.
    Hopping { size: Duration, hop: Duration },
    /// Activity-based windows (gap between events).
    Session(Duration),
}

/// Apply a tumbling window aggregation.
pub fn tumbling_window(ts: &TimeSeries, window_size: Duration, agg: Aggregation) -> TimeSeries {
    if ts.points.is_empty() {
        return TimeSeries::new(format!("{}_tumbling", ts.name));
    }

    let mut result = TimeSeries::new(format!("{}_tumbling", ts.name));
    let mut window_start = ts.points[0].timestamp;
    let mut window_values = Vec::new();

    for point in &ts.points {
        if point.timestamp >= window_start.add(window_size) {
            // Emit window result
            if !window_values.is_empty() {
                let value = aggregate(&window_values, &agg);
                result.push(DataPoint::new(window_start, value));
            }
            window_start = point.timestamp;
            window_values.clear();
        }
        window_values.push(point.value);
    }

    // Last window
    if !window_values.is_empty() {
        let value = aggregate(&window_values, &agg);
        result.push(DataPoint::new(window_start, value));
    }

    result
}

/// Apply a hopping (sliding) window aggregation.
/// Windows of `size` advance by `hop`, so they may overlap when hop < size
/// or leave gaps when hop > size.
pub fn hopping_window(
    ts: &TimeSeries,
    size: Duration,
    hop: Duration,
    agg: Aggregation,
) -> TimeSeries {
    if ts.points.is_empty() || size.0 <= 0 || hop.0 <= 0 {
        return TimeSeries::new(format!("{}_hopping", ts.name));
    }

    let mut result = TimeSeries::new(format!("{}_hopping", ts.name));
    let start = ts.points[0].timestamp;
    let end = ts.points[ts.points.len() - 1].timestamp;

    let mut win_start = start;
    while win_start.as_nanos() <= end.as_nanos() {
        let win_end = win_start.add(size);
        let values: Vec<f64> = ts
            .points
            .iter()
            .filter(|p| p.timestamp.as_nanos() >= win_start.as_nanos() && p.timestamp.as_nanos() < win_end.as_nanos())
            .map(|p| p.value)
            .collect();
        if !values.is_empty() {
            result.push(DataPoint::new(win_start, aggregate(&values, &agg)));
        }
        win_start = win_start.add(hop);
    }

    result
}

/// Apply a session window aggregation.
/// Points separated by more than `gap` start a new session.
pub fn session_window(ts: &TimeSeries, gap: Duration, agg: Aggregation) -> TimeSeries {
    if ts.points.is_empty() {
        return TimeSeries::new(format!("{}_session", ts.name));
    }

    let mut result = TimeSeries::new(format!("{}_session", ts.name));
    let mut session_values = vec![ts.points[0].value];
    let mut session_start = ts.points[0].timestamp;

    for w in ts.points.windows(2) {
        let gap_ns = w[1].timestamp.as_nanos() - w[0].timestamp.as_nanos();
        if gap_ns > gap.0 {
            // Emit current session
            result.push(DataPoint::new(session_start, aggregate(&session_values, &agg)));
            session_values.clear();
            session_start = w[1].timestamp;
        }
        session_values.push(w[1].value);
    }

    // Last session
    if !session_values.is_empty() {
        result.push(DataPoint::new(session_start, aggregate(&session_values, &agg)));
    }

    result
}

/// Fill gaps in a time series at regular intervals.
/// `interval` sets the grid; `strategy` determines the fill value.
pub fn fill_gaps(ts: &TimeSeries, interval: Duration, strategy: FillStrategy) -> TimeSeries {
    if ts.points.is_empty() || interval.0 <= 0 {
        return ts.clone();
    }

    let mut result = TimeSeries::new(format!("{}_filled", ts.name));
    let start = ts.points[0].timestamp;
    let end = ts.points[ts.points.len() - 1].timestamp;
    let mut idx = 0;

    let mut t = start;
    while t.as_nanos() <= end.as_nanos() {
        // Advance idx to the first point >= t
        while idx < ts.points.len() && ts.points[idx].timestamp.as_nanos() < t.as_nanos() {
            idx += 1;
        }
        if idx < ts.points.len() && ts.points[idx].timestamp.as_nanos() == t.as_nanos() {
            result.push(DataPoint::new(t, ts.points[idx].value));
            idx += 1;
        } else {
            let fill_val = match strategy {
                FillStrategy::Null => f64::NAN,
                FillStrategy::Zero => 0.0,
                FillStrategy::Previous => {
                    if result.points.is_empty() {
                        f64::NAN
                    } else {
                        result.points[result.points.len() - 1].value
                    }
                }
                FillStrategy::Linear => {
                    let prev_val = if result.points.is_empty() {
                        f64::NAN
                    } else {
                        result.points[result.points.len() - 1].value
                    };
                    let next_val = if idx < ts.points.len() {
                        ts.points[idx].value
                    } else {
                        f64::NAN
                    };
                    if prev_val.is_nan() || next_val.is_nan() {
                        f64::NAN
                    } else {
                        let prev_t = result.points[result.points.len() - 1].timestamp.as_nanos();
                        let next_t = ts.points[idx].timestamp.as_nanos();
                        let frac = (t.as_nanos() - prev_t) as f64 / (next_t - prev_t) as f64;
                        prev_val + (next_val - prev_val) * frac
                    }
                }
            };
            result.push(DataPoint::new(t, fill_val));
        }
        t = t.add(interval);
    }

    result
}

/// Gap-fill strategy for missing time-series points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillStrategy {
    Null,
    Zero,
    Previous,
    Linear,
}

/// Aggregation function.
#[derive(Debug, Clone)]
pub enum Aggregation {
    Mean,
    Sum,
    Min,
    Max,
    Count,
    StdDev,
}

fn aggregate(values: &[f64], agg: &Aggregation) -> f64 {
    match agg {
        Aggregation::Mean => {
            if values.is_empty() {
                0.0
            } else {
                values.iter().sum::<f64>() / values.len() as f64
            }
        }
        Aggregation::Sum => values.iter().sum(),
        Aggregation::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
        Aggregation::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        Aggregation::Count => values.len() as f64,
        Aggregation::StdDev => {
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
            var.sqrt()
        }
    }
}

// ── DTW Distance ──

/// Upper bound on exact-DTW DP cells; larger inputs use FastDTW.
const EXACT_DTW_MAX_OPS: u64 = 20_000_000;
/// Largest (n × m) accepted by the path-extracting exact DP (FastDTW base).
const PATH_MAX_CELLS: usize = 1_000_000;

/// Compute DTW (Dynamic Time Warping) distance between two time series.
///
/// Exact rolling-array DP — O(min(n, m)) memory, two rows — with an optional
/// Sakoe-Chiba band (`window` = max |i − j|). Inputs too large for exact DP
/// fall back to FastDTW: recursive dyadic downsampling, then a constrained
/// DP inside a band projected from the coarse warp path.
pub fn dtw_distance(a: &[f64], b: &[f64], window: Option<usize>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return f64::INFINITY;
    }
    if dtw_ops(a.len(), b.len(), window) <= EXACT_DTW_MAX_OPS {
        return dtw_band_rolling(a, b, window, None);
    }
    fast_dtw(a, b, window, 2)
}

/// DP cell count for a banded (or full) DTW run.
fn dtw_ops(n: usize, m: usize, window: Option<usize>) -> u64 {
    let per_row = match window {
        Some(w) => (2u64 * w as u64 + 1).min(m as u64),
        None => m as u64,
    };
    n as u64 * per_row
}

/// Exact DTW with rolling rows. `bands[i]` optionally narrows row `i+1`
/// (samples consumed from `a`) to an inclusive `j` range in `1..=m`.
fn dtw_band_rolling(
    a: &[f64],
    b: &[f64],
    window: Option<usize>,
    bands: Option<&[(usize, usize)]>,
) -> f64 {
    let n = a.len();
    let m = b.len();
    let w = window.unwrap_or_else(|| n.max(m));

    let mut prev = vec![f64::INFINITY; m + 1];
    let mut cur = vec![f64::INFINITY; m + 1];
    prev[0] = 0.0;
    // `prev` holds real values only inside this range (rest is INF/stale).
    let mut prev_written: (usize, usize) = (0, 0);

    for i in 1..=n {
        // Sakoe-Chiba window is always applied; projected bands further
        // narrow (never widen) that range.
        let mut j_lo = 1.max(i.saturating_sub(w));
        let mut j_hi = m.min(i.saturating_add(w));
        if let Some(bands) = bands {
            if (i - 1) < bands.len() {
                let (blo, bhi) = bands[i - 1];
                j_lo = j_lo.max(blo).max(1);
                j_hi = j_hi.min(bhi).min(m);
            }
        }
        if j_lo > j_hi {
            // Unreachable row: nothing written; next row fringe-clears.
            prev_written = (1, 0);
            std::mem::swap(&mut prev, &mut cur);
            continue;
        }
        // Stale cells from older rows must read as INF inside our read region.
        let read_lo = j_lo.saturating_sub(1);
        for j in read_lo..=j_hi {
            if j < prev_written.0 || j > prev_written.1 {
                prev[j] = f64::INFINITY;
            }
        }
        cur[j_lo - 1] = f64::INFINITY;
        for j in j_lo..=j_hi {
            let cost = (a[i - 1] - b[j - 1]).abs();
            let best = prev[j].min(cur[j - 1]).min(prev[j - 1]);
            cur[j] = cost + best;
        }
        prev_written = (j_lo, j_hi);
        std::mem::swap(&mut prev, &mut cur);
    }
    if m >= prev_written.0 && m <= prev_written.1 {
        prev[m]
    } else {
        f64::INFINITY
    }
}

/// Exact DP that also reconstructs the warp path (DP-cell coordinates).
/// Only called on inputs with n × m ≤ `PATH_MAX_CELLS`.
fn dtw_exact_with_path(
    a: &[f64],
    b: &[f64],
    window: Option<usize>,
) -> (f64, Vec<(usize, usize)>) {
    let n = a.len();
    let m = b.len();
    let w = window.unwrap_or_else(|| n.max(m));

    let mut dist = vec![f64::INFINITY; (n + 1) * (m + 1)];
    let mut parent = vec![0u8; (n + 1) * (m + 1)]; // 1=from (i-1,j-1), 2=from (i-1,j), 3=from (i,j-1)
    let idx = |i: usize, j: usize| i * (m + 1) + j;
    dist[idx(0, 0)] = 0.0;

    for i in 1..=n {
        let j_lo = 1.max(i.saturating_sub(w));
        let j_hi = m.min(i.saturating_add(w));
        for j in j_lo..=j_hi {
            let cost = (a[i - 1] - b[j - 1]).abs();
            let diag = dist[idx(i - 1, j - 1)];
            let up = dist[idx(i - 1, j)];
            let left = dist[idx(i, j - 1)];
            let (best, dir) = if diag <= up && diag <= left {
                (diag, 1u8)
            } else if up <= left {
                (up, 2u8)
            } else {
                (left, 3u8)
            };
            dist[idx(i, j)] = cost + best;
            parent[idx(i, j)] = dir;
        }
    }

    let d = dist[idx(n, m)];
    let mut path = Vec::new();
    let (mut i, mut j) = (n, m);
    if d.is_finite() {
        while i > 0 || j > 0 {
            path.push((i, j));
            match parent[idx(i, j)] {
                1 => {
                    i -= 1;
                    j -= 1;
                }
                2 => i -= 1,
                3 => j -= 1,
                _ => break,
            }
        }
        path.push((0, 0));
        path.reverse();
    }
    (d, path)
}

/// Dyadic downsample: pairwise averages, odd tail kept as-is.
fn downsample_by_2(x: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len() / 2 + 1);
    let mut i = 0;
    while i + 1 < x.len() {
        out.push((x[i] + x[i + 1]) * 0.5);
        i += 2;
    }
    if i < x.len() {
        out.push(x[i]);
    }
    out
}

/// Expand a coarse warp path into per-row fine-level `j` bands.
///
/// Coarse coordinates are mapped to fine ones by **ratio** (not a naive 2×),
/// so odd lengths and the dyadic tail still cover the full fine grid from
/// `(0,0)` to `(fine_n, fine_m)`. Each band is widened by `radius`, then
/// forced 4-connected so a step (i−1, j′) → (i, j) with |j−j′| ≤ 1 always
/// exists. Start/end columns are pinned so the DP can actually reach `(n, m)`.
fn project_band(
    coarse_path: &[(usize, usize)],
    fine_n: usize,
    fine_m: usize,
    radius: usize,
) -> Vec<(usize, usize)> {
    if fine_n == 0 {
        return Vec::new();
    }
    if coarse_path.is_empty() {
        return vec![(1, fine_m.max(1)); fine_n];
    }
    let coarse_n = coarse_path.iter().map(|p| p.0).max().unwrap_or(0).max(1);
    let coarse_m = coarse_path.iter().map(|p| p.1).max().unwrap_or(0).max(1);

    let mut bands = vec![(usize::MAX, 0usize); fine_n];
    for &(ci, cj) in coarse_path {
        // Ratio map: coarse index ci on a 0..=coarse_n axis → fine 0..=fine_n.
        let fi = (ci * fine_n + coarse_n / 2) / coarse_n;
        let fj = (cj * fine_m + coarse_m / 2) / coarse_m;
        let i_lo = fi.saturating_sub(radius);
        let i_hi = (fi + 1 + radius).min(fine_n);
        let j_lo = fj.saturating_sub(radius).max(1);
        let j_hi = (fj + 1 + radius).min(fine_m).max(j_lo);
        if i_lo >= fine_n || j_lo > j_hi {
            continue;
        }
        for b in bands.iter_mut().take(i_hi).skip(i_lo) {
            b.0 = b.0.min(j_lo);
            b.1 = b.1.max(j_hi);
        }
    }

    // Fill untouched rows from the previous band, then force connectivity
    // forward so consecutive rows always share a legal step.
    let mut last = (1usize, fine_m.max(1));
    for i in 0..fine_n {
        if bands[i].0 > bands[i].1 {
            bands[i] = last;
        }
        if bands[i].0 > bands[i].1 {
            bands[i] = (1, fine_m.max(1));
        }
        if i > 0 {
            let (plo, phi) = bands[i - 1];
            let (lo, hi) = bands[i];
            let lo2 = lo.min(plo.saturating_sub(1)).max(1);
            let hi2 = hi.max((phi + 1).min(fine_m));
            bands[i] = (lo2, hi2.max(lo2));
        }
        last = bands[i];
    }

    // Pin endpoints: row 1 must be able to leave (0,0), last row must reach m.
    bands[0].0 = 1;
    bands[0].1 = bands[0].1.max(1);
    let last_i = fine_n - 1;
    bands[last_i].1 = fine_m.max(bands[last_i].1);
    bands[last_i].0 = bands[last_i].0.min(fine_m).min(bands[last_i].1);
    bands
}

/// Scale a coarse warp path onto the fine grid by ratio, clamped to the
/// fine bounds and forced to end at `(fine_n, fine_m)`.
fn scale_path(coarse_path: &[(usize, usize)], fine_n: usize, fine_m: usize) -> Vec<(usize, usize)> {
    if coarse_path.is_empty() {
        return if fine_n == 0 {
            Vec::new()
        } else {
            vec![(fine_n, fine_m)]
        };
    }
    let coarse_n = coarse_path.iter().map(|p| p.0).max().unwrap_or(0).max(1);
    let coarse_m = coarse_path.iter().map(|p| p.1).max().unwrap_or(0).max(1);
    let mut out: Vec<(usize, usize)> = coarse_path
        .iter()
        .map(|&(ci, cj)| {
            let fi = ((ci * fine_n + coarse_n / 2) / coarse_n).min(fine_n);
            let fj = ((cj * fine_m + coarse_m / 2) / coarse_m).min(fine_m);
            (fi, fj)
        })
        .collect();
    if let Some(last) = out.last_mut() {
        *last = (fine_n, fine_m);
    }
    out
}

/// FastDTW: recursive dyadic coarse-to-fine with a projected-band refine.
fn fast_dtw(a: &[f64], b: &[f64], window: Option<usize>, radius: usize) -> f64 {
    fast_dtw_with_path(a, b, window, radius).0
}

fn fast_dtw_with_path(
    a: &[f64],
    b: &[f64],
    window: Option<usize>,
    radius: usize,
) -> (f64, Vec<(usize, usize)>) {
    let n = a.len();
    let m = b.len();
    if n * m <= PATH_MAX_CELLS {
        return dtw_exact_with_path(a, b, window);
    }
    if n < 2 || m < 2 {
        return (dtw_band_rolling(a, b, window, None), Vec::new());
    }
    let a2 = downsample_by_2(a);
    let b2 = downsample_by_2(b);
    let w2 = window.map(|w| (w + 1) / 2);
    let (_coarse_d, coarse_path) = fast_dtw_with_path(&a2, &b2, w2, radius);
    let bands = project_band(&coarse_path, n, m, radius);
    let d = dtw_band_rolling(a, b, window, Some(&bands));
    let fine_path = scale_path(&coarse_path, n, m);
    (d, fine_path)
}

// ── Anomaly Detection ──

/// Incremental mean/variance via Welford's online algorithm.
#[derive(Debug, Clone, Copy)]
struct Welford {
    n: u64,
    mean: f64,
    m2: f64,
}

impl Welford {
    fn new() -> Self {
        Self {
            n: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }

    fn push(&mut self, x: f64) {
        self.n += 1;
        let delta = x - self.mean;
        self.mean += delta / self.n as f64;
        self.m2 += delta * (x - self.mean);
    }

    fn mean(&self) -> f64 {
        self.mean
    }

    /// Sample standard deviation (n − 1 denominator).
    fn std_dev(&self) -> f64 {
        if self.n < 2 {
            return 0.0;
        }
        (self.m2 / (self.n - 1) as f64).sqrt()
    }
}

/// Streaming anomaly detector (Welford incremental statistics).
///
/// Two modes:
/// * `AnomalyDetector::new(k)` — flag `|x − mean| > k · std` (`k` = sigma
///   threshold; this is the `TS_ANOMALY_DETECT` threshold parameter).
/// * `AnomalyDetector::with_grubbs(alpha)` — flag beyond the Grubbs critical
///   value at significance `alpha` (t-distribution quantile, re-evaluated as
///   the sample grows).
///
/// `push` judges a point against the statistics of previously seen values
/// (one-pass live-alerting semantics). Batch comparison over a finished
/// array uses [`detect_anomalies`] / [`detect_anomalies_grubbs`].
pub struct AnomalyDetector {
    welford: Welford,
    threshold_sigma: f64,
    grubbs_alpha: Option<f64>,
}

impl AnomalyDetector {
    /// Sigma-threshold mode: flag beyond `threshold_sigma` standard deviations.
    pub fn new(threshold_sigma: f64) -> Self {
        Self {
            welford: Welford::new(),
            threshold_sigma: if threshold_sigma > 0.0 {
                threshold_sigma
            } else {
                2.0
            },
            grubbs_alpha: None,
        }
    }

    /// Grubbs mode: flag beyond the Grubbs critical value at `alpha`.
    pub fn with_grubbs(alpha: f64) -> Self {
        Self {
            welford: Welford::new(),
            threshold_sigma: 2.0,
            grubbs_alpha: Some(if alpha > 0.0 && alpha < 1.0 { alpha } else { 0.05 }),
        }
    }

    /// Feed one value; returns its index (0-based push order) when anomalous.
    ///
    /// The point is judged against the statistics of previously seen values
    /// first, then folded in — live-alerting semantics that avoids the
    /// masking effect of letting a spike inflate its own σ.
    pub fn push(&mut self, value: f64) -> Option<usize> {
        let idx = self.welford.n as usize;
        let mut anomalous = false;
        if self.welford.n >= 3 {
            let std = self.welford.std_dev();
            if std >= 1e-10 {
                let threshold = match self.grubbs_alpha {
                    Some(alpha) => grubbs_critical(self.welford.n as usize, alpha) * std,
                    None => self.threshold_sigma * std,
                };
                anomalous = (value - self.welford.mean()).abs() > threshold;
            }
        }
        self.welford.push(value);
        if anomalous {
            Some(idx)
        } else {
            None
        }
    }

    pub fn count(&self) -> u64 {
        self.welford.n
    }

    pub fn mean(&self) -> f64 {
        self.welford.mean()
    }

    pub fn std_dev(&self) -> f64 {
        self.welford.std_dev()
    }
}

/// Grubbs' critical value G for sample size `n` at significance `alpha`.
///
/// `G = ((n−1)/√n) · √(t² / (n−2+t²))` with `t = t_{1−α/(2n), n−2}`.
fn grubbs_critical(n: usize, alpha: f64) -> f64 {
    if n < 3 {
        return f64::INFINITY;
    }
    let df = (n - 2) as f64;
    let t = t_quantile(1.0 - alpha / (2.0 * n as f64), df);
    let t2 = t * t;
    ((n - 1) as f64 / (n as f64).sqrt()) * (t2 / (df + t2)).sqrt()
}

/// Student's t inverse CDF (Cornish–Fisher expansion around the normal).
fn t_quantile(p: f64, df: f64) -> f64 {
    if df <= 0.0 {
        return f64::INFINITY;
    }
    let z = norm_quantile(p);
    let z3 = z * z * z;
    let z5 = z3 * z * z;
    let z7 = z5 * z * z;
    let g1 = (z3 + z) / 4.0;
    let g2 = (5.0 * z5 + 16.0 * z3 + 3.0 * z) / 96.0;
    let g3 = (3.0 * z7 + 19.0 * z5 + 17.0 * z3 - 15.0 * z) / 384.0;
    z + g1 / df + g2 / (df * df) + g3 / (df * df * df)
}

/// Standard-normal inverse CDF (Acklam's rational approximation).
fn norm_quantile(p: f64) -> f64 {
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    const A: [f64; 6] = [
        -3.969683028665376e+01,
        2.209460984245205e+02,
        -2.759285104469687e+02,
        1.383577518672690e+02,
        -3.066479806614716e+01,
        2.506628277459239e+00,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e+01,
        1.615858368580409e+02,
        -1.556989798598866e+02,
        6.680131188771972e+01,
        -1.328068155288572e+01,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e+00,
        -2.549732539343734e+00,
        4.374664141464968e+00,
        2.938163982698783e+00,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e+00,
        3.754408661907416e+00,
    ];
    const P_LOW: f64 = 0.02425;
    const P_HIGH: f64 = 1.0 - P_LOW;
    if p < P_LOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= P_HIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5])
            * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

/// Batch anomaly scan over a finished array: flag indices whose deviation
/// exceeds `threshold_sigma` standard deviations (Welford statistics).
///
/// `threshold_sigma` is the configurable threshold used by
/// `TS_ANOMALY_DETECT(array, threshold)`; values ≤ 0 fall back to 2.0.
/// For live alerting use [`AnomalyDetector`].
pub fn detect_anomalies(values: &[f64], threshold_sigma: f64) -> Vec<usize> {
    if values.len() < 3 {
        return Vec::new();
    }
    let k = if threshold_sigma > 0.0 {
        threshold_sigma
    } else {
        2.0
    };
    let mut w = Welford::new();
    for &v in values {
        w.push(v);
    }
    let std = w.std_dev();
    if std < 1e-10 {
        return Vec::new();
    }
    let mean = w.mean();
    values
        .iter()
        .enumerate()
        .filter(|(_, v)| (*v - mean).abs() > k * std)
        .map(|(i, _)| i)
        .collect()
}

/// Batch Grubbs-style scan: threshold from the t-distribution critical
/// value at significance `alpha` (classic Grubbs' test).
pub fn detect_anomalies_grubbs(values: &[f64], alpha: f64) -> Vec<usize> {
    if values.len() < 3 {
        return Vec::new();
    }
    let mut w = Welford::new();
    for &v in values {
        w.push(v);
    }
    let std = w.std_dev();
    if std < 1e-10 {
        return Vec::new();
    }
    let mean = w.mean();
    let threshold = grubbs_critical(values.len(), alpha) * std;
    values
        .iter()
        .enumerate()
        .filter(|(_, v)| (*v - mean).abs() > threshold)
        .map(|(i, _)| i)
        .collect()
}

// ── Tests ──

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_timestamp() {
        let t1 = Timestamp::from_secs(1000);
        let t2 = Timestamp::from_secs(1001);
        let dur = t2.duration_since(&t1);
        assert!((dur.as_secs() - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_parse_iso_date_only() {
        let t = Timestamp::parse_iso("2024-01-01").expect("parse");
        assert_eq!(t.to_date(), "2024-01-01");
        assert_eq!(t.as_nanos(), 1_704_067_200_000_000_000);
    }

    #[test]
    fn test_parse_iso_datetime_utc() {
        let t = Timestamp::parse_iso("2024-01-01T10:00:00Z").expect("parse");
        assert_eq!(t.to_iso(), "2024-01-01T10:00:00Z");
    }

    #[test]
    fn test_parse_iso_datetime_no_offset_is_utc() {
        let t = Timestamp::parse_iso("2024-01-01 10:00:00").expect("parse");
        assert_eq!(t.to_iso(), "2024-01-01T10:00:00Z");
    }

    #[test]
    fn test_parse_iso_fractional() {
        let t = Timestamp::parse_iso("2024-01-01T10:00:00.123456789Z").expect("parse");
        assert_eq!(t.to_iso(), "2024-01-01T10:00:00.123456789Z");
        let t2 = Timestamp::parse_iso("2024-01-01T10:00:00.5Z").expect("parse");
        assert_eq!(t2.to_iso(), "2024-01-01T10:00:00.5Z");
    }

    #[test]
    fn test_parse_iso_offset_converts_to_utc() {
        // +08:00 → subtract 8 hours
        let t = Timestamp::parse_iso("2024-01-01T18:00:00+08:00").expect("parse");
        assert_eq!(t.to_iso(), "2024-01-01T10:00:00Z");
        let t2 = Timestamp::parse_iso("2024-01-01T02:00:00-08:00").expect("parse");
        assert_eq!(t2.to_iso(), "2024-01-01T10:00:00Z");
    }

    #[test]
    fn test_parse_iso_rejects_garbage() {
        assert!(Timestamp::parse_iso("").is_none());
        assert!(Timestamp::parse_iso("not-a-date").is_none());
        assert!(Timestamp::parse_iso("2024-13-01").is_none());
        assert!(Timestamp::parse_iso("2024-01-01T25:00:00Z").is_none());
        assert!(Timestamp::parse_iso("2024-01-01T10:00:00Zjunk").is_none());
        assert!(Timestamp::parse_iso("2024-01-01x").is_none());
    }

    #[test]
    fn test_roundtrip_iso() {
        for s in [
            "2024-01-01",
            "2024-01-01T10:00:00Z",
            "2024-12-31T23:59:59Z",
            "1970-01-01T00:00:00Z",
            "2000-02-29T12:34:56.789Z",
        ] {
            let t = Timestamp::parse_iso(s).expect(s);
            let out = t.to_iso();
            let t2 = Timestamp::parse_iso(&out).expect(&out);
            assert_eq!(t, t2, "roundtrip failed for {s} -> {out}");
        }
    }

    #[test]
    fn test_civil_dates() {
        // 1970-01-01 = day 0
        let t = Timestamp::from_nanos(0);
        assert_eq!(t.to_date(), "1970-01-01");
        // Leap day
        let t = Timestamp::parse_iso("2024-02-29").unwrap();
        assert_eq!(t.to_date(), "2024-02-29");
        // 2000-02-29 (divisible by 400, is leap)
        let t = Timestamp::parse_iso("2000-02-29").unwrap();
        assert_eq!(t.to_date(), "2000-02-29");
        // 1900-03-01 (1900 not leap)
        let t = Timestamp::parse_iso("1900-03-01").unwrap();
        assert_eq!(t.to_date(), "1900-03-01");
    }

    #[test]
    fn test_truncate() {
        let t = Timestamp::parse_iso("2024-06-15T13:47:33.123456789Z").unwrap();
        assert_eq!(t.truncate("year").unwrap().to_iso(), "2024-01-01T00:00:00Z");
        assert_eq!(t.truncate("month").unwrap().to_iso(), "2024-06-01T00:00:00Z");
        assert_eq!(t.truncate("day").unwrap().to_iso(), "2024-06-15T00:00:00Z");
        assert_eq!(t.truncate("hour").unwrap().to_iso(), "2024-06-15T13:00:00Z");
        assert_eq!(t.truncate("minute").unwrap().to_iso(), "2024-06-15T13:47:00Z");
        assert_eq!(t.truncate("second").unwrap().to_iso(), "2024-06-15T13:47:33Z");
        assert_eq!(
            t.truncate("millisecond").unwrap().to_iso(),
            "2024-06-15T13:47:33.123Z"
        );
        assert_eq!(
            t.truncate("microsecond").unwrap().to_iso(),
            "2024-06-15T13:47:33.123456Z"
        );
        // 2024-06-15 is a Saturday; week → Monday 2024-06-10
        assert_eq!(t.truncate("week").unwrap().to_iso(), "2024-06-10T00:00:00Z");
        // Unknown unit → None (SQL NULL upstream).
        assert!(t.truncate("lightyear").is_none());
    }

    #[test]
    fn test_duration_parse() {
        assert_eq!(Duration::parse("7 days"), Some(Duration::from_secs(7 * 86400)));
        assert_eq!(Duration::parse("1 hour"), Some(Duration::from_secs(3600)));
        assert_eq!(Duration::parse("30 minutes"), Some(Duration::from_secs(1800)));
        assert_eq!(Duration::parse("90s"), Some(Duration::from_secs(90)));
        assert_eq!(Duration::parse("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(Duration::parse("'2 hours'"), Some(Duration::from_secs(7200)));
        assert_eq!(Duration::parse("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(Duration::parse("100ns"), Some(Duration::from_nanos(100)));
        assert_eq!(Duration::parse("1 week"), Some(Duration::from_secs(7 * 86400)));
        assert!(Duration::parse("").is_none());
        assert!(Duration::parse("days").is_none());
        assert!(Duration::parse("5 lightyears").is_none());
    }

    #[test]
    fn test_time_series_basic() {
        let mut ts = TimeSeries::new("temperature");
        ts.push(DataPoint::new(Timestamp::from_secs(1), 20.0));
        ts.push(DataPoint::new(Timestamp::from_secs(2), 22.0));
        ts.push(DataPoint::new(Timestamp::from_secs(3), 18.0));
        ts.sort();

        assert_eq!(ts.len(), 3);
        assert!((ts.mean() - 20.0).abs() < 0.01);
        assert_eq!(ts.min(), 18.0);
        assert_eq!(ts.max(), 22.0);
    }

    #[test]
    fn test_tumbling_window() {
        let mut ts = TimeSeries::new("sensor");
        for i in 0..10 {
            ts.push(DataPoint::new(Timestamp::from_secs(i), i as f64));
        }

        let result = tumbling_window(&ts, Duration::from_secs(3), Aggregation::Mean);
        assert_eq!(result.len(), 4); // [0,3), [3,6), [6,9), [9,10)
    }

    #[test]
    fn test_dtw_distance() {
        let a = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let b = vec![1.0, 2.5, 3.0, 4.5, 5.0];
        let d = dtw_distance(&a, &b, None);
        assert!(d > 0.0);
        assert!(d < 5.0); // Should be small for similar sequences
    }

    #[test]
    fn test_dtw_identical() {
        let a = vec![1.0, 2.0, 3.0];
        let d = dtw_distance(&a, &a, None);
        assert_eq!(d, 0.0);
    }

    #[test]
    fn test_anomaly_detection() {
        let values = vec![1.0, 1.1, 0.9, 1.0, 100.0, 1.1, 0.9];
        let anomalies = detect_anomalies(&values, 0.05);
        assert!(anomalies.contains(&4)); // 100.0 is anomalous
    }

    #[test]
    fn test_anomaly_threshold_is_honored() {
        // The spike sits at ~2.27σ of the batch stats: a 2σ threshold flags it,
        // a 3σ threshold must not. (Repro for the ignored-threshold defect.)
        let values = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 10.0];
        let tight = detect_anomalies(&values, 2.0);
        let loose = detect_anomalies(&values, 3.0);
        assert!(tight.contains(&6), "2σ must flag the spike; got {tight:?}");
        assert!(!loose.contains(&6), "3σ must not flag the spike; got {loose:?}");
    }

    #[test]
    fn test_anomaly_detector_streaming() {
        let mut det = AnomalyDetector::new(3.0);
        for v in [1.0, 1.1, 0.9, 1.0, 1.05] {
            assert!(det.push(v).is_none(), "steady values are not anomalies");
        }
        assert!(det.push(100.0).is_some(), "spike must be flagged");
        assert_eq!(det.count(), 6);
    }

    #[test]
    fn test_anomaly_grubbs_flags_outlier() {
        let values = vec![1.0, 1.1, 0.9, 1.0, 0.95, 1.05, 1.0, 100.0];
        let anomalies = detect_anomalies_grubbs(&values, 0.05);
        assert!(anomalies.contains(&7), "Grubbs must flag the outlier");
    }

    #[test]
    fn test_t_quantile_known_value() {
        // t_{0.975, 10} = 2.228
        let t = t_quantile(0.975, 10.0);
        assert!((t - 2.228).abs() < 0.02, "t_quantile(0.975,10) = {t}");
    }

    #[test]
    fn test_dtw_large_series_is_finite() {
        // 150k points used to return INFINITY from the size guard.
        let a: Vec<f64> = (0..150_000).map(|i| (i as f64 * 0.01).sin()).collect();
        let b: Vec<f64> = (0..150_000).map(|i| (i as f64 * 0.01).sin() + 0.01).collect();
        let d = dtw_distance(&a, &b, Some(16));
        assert!(d.is_finite(), "large series must produce a finite distance, got {d}");
        assert!(d > 0.0);
    }

    #[test]
    fn test_dtw_rolling_matches_reference_on_medium() {
        // Identity and a known small case stay exact after the rolling rewrite.
        let a: Vec<f64> = (0..500).map(|i| (i as f64 * 0.1).sin()).collect();
        assert_eq!(dtw_distance(&a, &a, None), 0.0);
        let b: Vec<f64> = (0..500).map(|i| (i as f64 * 0.1).sin() + 1.0).collect();
        let d = dtw_distance(&a, &b, None);
        assert!(d.is_finite() && d > 0.0);
    }

    #[test]
    fn test_dtw_window_zero_forces_diagonal_l1() {
        // window = max |i−j|; window=0 pins the path to the diagonal, so the
        // distance degenerates to L1.
        let a = vec![1.0, 2.0, 3.0, 4.0];
        let b = vec![1.5, 2.0, 2.5, 4.0];
        let d = dtw_distance(&a, &b, Some(0));
        assert!((d - 1.0).abs() < 1e-9, "L1 = 0.5+0+0.5+0 = 1.0, got {d}");
    }

    #[test]
    fn test_dtw_empty_inputs_infinite() {
        assert!(dtw_distance(&[], &[1.0], None).is_infinite());
        assert!(dtw_distance(&[1.0], &[], None).is_infinite());
    }

    #[test]
    fn test_dtw_fastdtw_identity_is_zero() {
        // n=5000 ⇒ n² = 25M > EXACT_DTW_MAX_OPS, so this takes the FastDTW path.
        let a: Vec<f64> = (0..5000).map(|i| (i as f64 * 0.01).sin()).collect();
        let d = dtw_distance(&a, &a, None);
        assert!(d.is_finite(), "FastDTW identity must be finite, got {d}");
        assert!(d.abs() < 1e-6, "identical series must be ~0, got {d}");
    }

    #[test]
    fn test_dtw_fastdtw_close_to_exact_on_shift() {
        // Strictly increasing ramp + constant offset: every off-diagonal
        // match costs more than the diagonal, so exact DTW = n · δ.
        // n=5000 takes the FastDTW path (n² = 25M > EXACT_DTW_MAX_OPS).
        let n = 5000usize;
        let a: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let b: Vec<f64> = (0..n).map(|i| i as f64 + 0.25).collect();
        let fast = dtw_distance(&a, &b, None);
        let exact = n as f64 * 0.25;
        assert!(fast.is_finite(), "FastDTW must be finite, got {fast}");
        assert!(
            (fast - exact).abs() <= exact * 0.05,
            "FastDTW {fast} must stay within 5% of exact {exact}"
        );
    }

    #[test]
    fn test_anomaly_detector_grubbs_streaming() {
        let mut det = AnomalyDetector::with_grubbs(0.05);
        for v in [1.0, 1.05, 0.95, 1.0, 1.02] {
            assert!(det.push(v).is_none(), "steady values are not anomalies");
        }
        assert!(det.push(80.0).is_some(), "spike must be flagged in Grubbs mode");
        assert_eq!(det.count(), 6);
    }

    #[test]
    fn test_anomaly_detector_accessors() {
        let mut det = AnomalyDetector::new(2.0);
        for v in [2.0, 4.0, 6.0] {
            det.push(v);
        }
        assert_eq!(det.count(), 3);
        assert!((det.mean() - 4.0).abs() < 1e-9);
        assert!((det.std_dev() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn test_detect_anomalies_flat_series_empty() {
        assert!(detect_anomalies(&[1.0, 1.0, 1.0, 1.0], 2.0).is_empty());
        assert!(detect_anomalies(&[1.0, 2.0], 2.0).is_empty(), "n<3 is out of scope");
        assert!(detect_anomalies_grubbs(&[1.0, 1.0, 1.0], 0.05).is_empty());
    }

    #[test]
    fn test_detect_anomalies_grubbs_ignores_inliers() {
        let values: Vec<f64> = (0..20).map(|i| (i as f64 * 0.1).sin()).collect();
        assert!(detect_anomalies_grubbs(&values, 0.05).is_empty());
    }

    #[test]
    fn test_range_filter() {
        let mut ts = TimeSeries::new("data");
        for i in 0..100 {
            ts.push(DataPoint::new(Timestamp::from_secs(i), i as f64));
        }
        let filtered = ts.range(Timestamp::from_secs(10), Timestamp::from_secs(20));
        assert_eq!(filtered.len(), 10);
    }
}
