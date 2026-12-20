// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! STIndex registry: per-class spatio-temporal indexes for query prefilter.
//!
//! Wraps `onto_core::spatiotemporal::STIndex` (quadtree + timeline). The
//! planner emits `PlanNode::StIndexScan` when a WHERE clause combines a
//! spatial-near predicate (`ST_DISTANCE(col, ST_POINT(lon, lat)) < r`) with a
//! time range (`ts BETWEEN a AND b`); execution then answers the candidate-id
//! set via `radius_query` and only scans those rows.

use onto_core::spatiotemporal::{STIndex, STPoint};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Columns backing one STIndex: lon / lat / timestamp of the same class.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StIndexKey {
    pub class: String,
    pub lon_col: String,
    pub lat_col: String,
    pub ts_col: String,
}

/// Registry of live STIndexes, keyed by class + column triple.
#[derive(Default)]
pub struct StIndexManager {
    indexes: HashMap<StIndexKey, STIndex>,
}

impl StIndexManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create (or replace) an empty index for the column triple.
    pub fn create(&mut self, key: StIndexKey) {
        self.indexes.insert(key, STIndex::world());
    }

    pub fn drop(&mut self, key: &StIndexKey) -> bool {
        self.indexes.remove(key).is_some()
    }

    pub fn get(&self, key: &StIndexKey) -> Option<&STIndex> {
        self.indexes.get(key)
    }

    pub fn contains_class(&self, class: &str) -> bool {
        self.indexes.keys().any(|k| k.class == class)
    }

    /// The first registered key for `class`, if any.
    pub fn key_for_class(&self, class: &str) -> Option<StIndexKey> {
        self.indexes.keys().find(|k| k.class == class).cloned()
    }

    /// Insert one point into the matching index.
    pub fn insert(&mut self, key: &StIndexKey, point: STPoint) {
        if let Some(idx) = self.indexes.get_mut(key) {
            idx.insert(point);
        }
    }

    /// Radius + time candidate ids. Empty when the index is missing.
    pub fn radius_ids(
        &self,
        key: &StIndexKey,
        lon: f64,
        lat: f64,
        radius_m: f64,
        min_time: i64,
        max_time: i64,
    ) -> Vec<String> {
        match self.indexes.get(key) {
            Some(idx) => idx
                .radius_query(lon, lat, radius_m, min_time, max_time)
                .into_iter()
                .map(|p| p.id.clone())
                .collect(),
            None => Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.indexes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.indexes.is_empty()
    }
}

/// Extract a spatial-near + time-range pair from a WHERE tree.
/// Returns `(geom_col, center_lon, center_lat, radius_m, ts_col, min_time, max_time)`.
pub fn extract_spatial_temporal(
    filter: &crate::parser::FilterExpr,
) -> Option<(String, f64, f64, f64, String, i64, i64)> {
    use crate::parser::FilterExpr as F;
    let mut spatial: Option<(String, f64, f64, f64)> = None;
    let mut temporal: Option<(String, i64, i64)> = None;

    fn walk(
        f: &F,
        spatial: &mut Option<(String, f64, f64, f64)>,
        temporal: &mut Option<(String, i64, i64)>,
    ) {
        match f {
            F::SpatialNear {
                column,
                lon,
                lat,
                radius_m,
            } => {
                if spatial.is_none() {
                    *spatial = Some((column.clone(), *lon, *lat, *radius_m));
                }
            }
            F::Between(col, lo, hi) => {
                if temporal.is_none() {
                    if let (Some(a), Some(b)) = (lit_i64(lo), lit_i64(hi)) {
                        *temporal = Some((col.clone(), a.min(b), a.max(b)));
                    }
                }
            }
            F::And(l, r) => {
                walk(l, spatial, temporal);
                walk(r, spatial, temporal);
            }
            _ => {}
        }
    }
    walk(filter, &mut spatial, &mut temporal);
    match (spatial, temporal) {
        (Some((geom_col, lon, lat, radius_m)), Some((col, t0, t1))) => {
            Some((geom_col, lon, lat, radius_m, col, t0, t1))
        }
        _ => None,
    }
}

fn lit_i64(v: &crate::parser::LiteralValue) -> Option<i64> {
    use crate::parser::LiteralValue as L;
    match v {
        L::Int(n) => Some(*n),
        L::Float(n) => Some(*n as i64),
        L::String(s) => onto_core::time_series::Timestamp::parse_iso(s).map(|t| t.as_nanos()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{FilterExpr, LiteralValue};

    #[test]
    fn manager_create_insert_radius() {
        let key = StIndexKey {
            class: "Track".into(),
            lon_col: "lon".into(),
            lat_col: "lat".into(),
            ts_col: "ts".into(),
        };
        let mut mgr = StIndexManager::new();
        mgr.create(key.clone());
        mgr.insert(
            &key,
            STPoint {
                id: "p1".into(),
                lon: 116.4,
                lat: 39.9,
                timestamp: 1_000,
            },
        );
        mgr.insert(
            &key,
            STPoint {
                id: "p2".into(),
                lon: 0.0,
                lat: 0.0,
                timestamp: 1_000,
            },
        );
        let ids = mgr.radius_ids(&key, 116.4, 39.9, 1_000.0, 0, 2_000);
        assert_eq!(ids, vec!["p1".to_string()]);
        assert!(mgr.drop(&key));
        assert!(mgr.get(&key).is_none());
    }

    #[test]
    fn extract_spatial_temporal_from_and_chain() {
        let filter = FilterExpr::And(
            Box::new(FilterExpr::SpatialNear {
                column: "geom".into(),
                lon: 116.4,
                lat: 39.9,
                radius_m: 500.0,
            }),
            Box::new(FilterExpr::Between(
                "ts".into(),
                LiteralValue::Int(0),
                LiteralValue::Int(10_000),
            )),
        );
        let (geom_col, lon, lat, r, col, t0, t1) = extract_spatial_temporal(&filter).expect("pair");
        assert_eq!(geom_col, "geom");
        assert_eq!((lon, lat, r), (116.4, 39.9, 500.0));
        assert_eq!(col, "ts");
        assert_eq!((t0, t1), (0, 10_000));
    }

    #[test]
    fn extract_requires_both_predicates() {
        let only_spatial = FilterExpr::SpatialNear {
            column: "geom".into(),
            lon: 0.0,
            lat: 0.0,
            radius_m: 1.0,
        };
        assert!(extract_spatial_temporal(&only_spatial).is_none());
    }
}
