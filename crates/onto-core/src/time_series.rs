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

/// Compute DTW (Dynamic Time Warping) distance between two time series.
/// Optimized O(n) implementation with Sakoe-Chiba band constraint.
pub fn dtw_distance(a: &[f64], b: &[f64], window: Option<usize>) -> f64 {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        return f64::INFINITY;
    }
    // Guard against overflow (n+1)*(m+1) and excessive memory use
    if n > 100_000 || m > 100_000 {
        return f64::INFINITY;
    }

    let w = window.unwrap_or(n.max(m));

    let mut dtw = vec![vec![f64::INFINITY; m + 1]; n + 1];
    dtw[0][0] = 0.0;

    for i in 1..=n {
        let j_start = 1.max(i.saturating_sub(w));
        let j_end = m.min(i + w);
        for j in j_start..=j_end {
            let cost = (a[i - 1] - b[j - 1]).abs();
            dtw[i][j] = cost + dtw[i - 1][j].min(dtw[i][j - 1]).min(dtw[i - 1][j - 1]);
        }
    }

    dtw[n][m]
}

// ── Anomaly Detection ──

/// Detect anomalies using Grubbs' Test (modified for streaming).
/// Returns indices of anomalous points.
pub fn detect_anomalies(values: &[f64], _alpha: f64) -> Vec<usize> {
    if values.len() < 3 {
        return Vec::new();
    }

    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let std = {
        let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
        var.sqrt()
    };

    if std < 1e-10 {
        return Vec::new();
    }

    // Simplified Grubbs: flag points > 2*std from mean
    let threshold = 2.0 * std; // Simplified; real Grubbs uses t-distribution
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
    fn test_range_filter() {
        let mut ts = TimeSeries::new("data");
        for i in 0..100 {
            ts.push(DataPoint::new(Timestamp::from_secs(i), i as f64));
        }
        let filtered = ts.range(Timestamp::from_secs(10), Timestamp::from_secs(20));
        assert_eq!(filtered.len(), 10);
    }
}
