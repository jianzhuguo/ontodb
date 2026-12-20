// Copyright (c) 2024-2026 Guo Jianzhu (郭建筑)
// Licensed under the Apache License, Version 2.0.
// See LICENSE for details.
//! STTRL spatio-temporal rule service: `/api/sttrl/*`.
//!
//! Wraps `onto_core::sttrl::RuleEngine` so the 9 rule types are reachable
//! from the running server (previously only tests / benches called `evaluate`).
//!
//! - `GET  /api/sttrl/rules`     — list registered rules
//! - `POST /api/sttrl/rule`      — register (or replace) a rule
//! - `POST /api/sttrl/evaluate`  — evaluate one event against all rules
//! - `DELETE /api/sttrl/rule/:name` — drop a rule

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, Mutex};

use onto_core::sttrl::{Rule, RuleEngine, RuleResult, SpatioTemporalEvent};

use crate::http::{ApiResponse, AppState};

/// Shared handle to the process-wide STTRL rule engine.
pub type SharedSttrlService = Arc<SttrlService>;

/// In-process STTRL rule registry + evaluator.
pub struct SttrlService {
    engine: Mutex<RuleEngine>,
}

impl SttrlService {
    pub fn new() -> Self {
        Self {
            engine: Mutex::new(RuleEngine::new()),
        }
    }

    /// Register a rule. An existing rule with the same name is replaced.
    pub fn upsert_rule(&self, rule: Rule) -> usize {
        let mut eng = self.engine.lock().expect("sttrl engine lock");
        eng.remove_rule(&rule.name);
        eng.add_rule(rule);
        eng.rule_count()
    }

    /// Drop a rule by name. `true` if it existed.
    pub fn remove_rule(&self, name: &str) -> bool {
        let mut eng = self.engine.lock().expect("sttrl engine lock");
        eng.remove_rule(name).is_some()
    }

    /// Snapshot of registered rules.
    pub fn rules(&self) -> Vec<Rule> {
        self.engine
            .lock()
            .expect("sttrl engine lock")
            .rules()
            .to_vec()
    }

    /// Evaluate one event; returns only triggered results (engine filters
    /// `NotTriggered`). History is updated inside the engine for
    /// context-dependent rules (dwell / recurring / stop).
    pub fn evaluate(&self, event: &SpatioTemporalEvent) -> Vec<RuleResult> {
        self.engine
            .lock()
            .expect("sttrl engine lock")
            .evaluate(event)
    }

    pub fn rule_count(&self) -> usize {
        self.engine.lock().expect("sttrl engine lock").rule_count()
    }
}

impl Default for SttrlService {
    fn default() -> Self {
        Self::new()
    }
}

/// POST /api/sttrl/rule — body is a full `Rule` (name + rule_type + …).
#[derive(Debug, Deserialize)]
pub struct UpsertRuleRequest {
    pub rule: Rule,
}

/// POST /api/sttrl/evaluate — body is a full `SpatioTemporalEvent`.
#[derive(Debug, Deserialize)]
pub struct EvaluateRequest {
    pub event: SpatioTemporalEvent,
}

#[derive(Debug, Serialize)]
pub struct UpsertRuleResponse {
    pub rule_count: usize,
}

#[derive(Debug, Serialize)]
pub struct EvaluateResponse {
    /// Only rules that triggered; `NotTriggered` is omitted (same as engine).
    pub results: Vec<RuleResult>,
    pub triggered: usize,
}

/// GET /api/sttrl/rules
pub async fn list_rules(State(state): State<AppState>) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let rules = state.sttrl.rules();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (StatusCode::OK, Json(ApiResponse::success(rules, elapsed)))
}

/// POST /api/sttrl/rule
pub async fn upsert_rule(
    State(state): State<AppState>,
    Json(req): Json<UpsertRuleRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let rule = req.rule;
    if rule.name.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<UpsertRuleResponse>::error(
                "rule.name must be non-empty",
            )),
        );
    }
    let rule_count = state.sttrl.upsert_rule(rule);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(UpsertRuleResponse { rule_count }, elapsed)),
    )
}

/// DELETE /api/sttrl/rule/:name
pub async fn delete_rule(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    if !state.sttrl.remove_rule(&name) {
        return (
            StatusCode::NOT_FOUND,
            Json(ApiResponse::<Value>::error(format!(
                "rule not found: {name}"
            ))),
        );
    }
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            serde_json::json!({ "removed": name, "rule_count": state.sttrl.rule_count() }),
            elapsed,
        )),
    )
}

/// POST /api/sttrl/evaluate
pub async fn evaluate_event(
    State(state): State<AppState>,
    Json(req): Json<EvaluateRequest>,
) -> impl IntoResponse {
    let start = std::time::Instant::now();
    let event = req.event;
    if event.entity_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<EvaluateResponse>::error(
                "event.entity_id must be non-empty",
            )),
        );
    }
    if !(-90.0..=90.0).contains(&event.lat) || !(-180.0..=180.0).contains(&event.lon) {
        return (
            StatusCode::BAD_REQUEST,
            Json(ApiResponse::<EvaluateResponse>::error(
                "event lon/lat out of range",
            )),
        );
    }
    let results = state.sttrl.evaluate(&event);
    let triggered = results.len();
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    (
        StatusCode::OK,
        Json(ApiResponse::success(
            EvaluateResponse {
                results,
                triggered,
            },
            elapsed,
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use onto_core::sttrl::{Region, RuleType};

    fn circle_rule() -> Rule {
        Rule::new(
            "geofence_hq",
            RuleType::GeofenceEnter {
                region: Region::Circle {
                    center_lon: 116.4,
                    center_lat: 39.9,
                    radius_m: 500.0,
                },
            },
        )
    }

    #[test]
    fn upsert_replace_and_remove() {
        let svc = SttrlService::new();
        assert_eq!(svc.upsert_rule(circle_rule()), 1);
        // Same name replaces, does not duplicate.
        let mut r2 = circle_rule();
        r2.description = "v2".into();
        assert_eq!(svc.upsert_rule(r2), 1);
        assert_eq!(svc.rules().len(), 1);
        assert_eq!(svc.rules()[0].description, "v2");
        assert!(svc.remove_rule("geofence_hq"));
        assert!(!svc.remove_rule("geofence_hq"));
        assert_eq!(svc.rule_count(), 0);
    }

    #[test]
    fn evaluate_triggers_geofence_enter() {
        let svc = SttrlService::new();
        svc.upsert_rule(circle_rule());
        // ~116.4, 39.9 is inside the 500 m circle around itself.
        let event = SpatioTemporalEvent {
            entity_id: "truck_1".into(),
            lon: 116.4,
            lat: 39.9,
            timestamp: 1_700_000_000_000_000_000,
            properties: Default::default(),
        };
        let results = svc.evaluate(&event);
        assert_eq!(results.len(), 1, "geofence must fire, got {results:?}");
        match &results[0] {
            RuleResult::Triggered {
                rule_name,
                entity_id,
                ..
            } => {
                assert_eq!(rule_name, "geofence_hq");
                assert_eq!(entity_id, "truck_1");
            }
            other => panic!("expected Triggered, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_ignores_outside_and_disabled() {
        let svc = SttrlService::new();
        let mut rule = circle_rule();
        rule.enabled = false;
        svc.upsert_rule(rule);
        let event = SpatioTemporalEvent {
            entity_id: "truck_1".into(),
            lon: 116.4,
            lat: 39.9,
            timestamp: 0,
            properties: Default::default(),
        };
        assert!(svc.evaluate(&event).is_empty(), "disabled rule must not fire");

        // Re-enable; far-away point must not fire.
        svc.upsert_rule(circle_rule());
        let far = SpatioTemporalEvent {
            entity_id: "truck_1".into(),
            lon: 0.0,
            lat: 0.0,
            timestamp: 0,
            properties: Default::default(),
        };
        assert!(svc.evaluate(&far).is_empty());
    }
}
