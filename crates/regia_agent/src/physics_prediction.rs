// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for client-side prediction with rewind (`regia_physics::prediction`,
//! `book/agents/physics-prediction.md`, ADR-14720).
//!
//! - `physics.prediction_stats` reads the [`PhysicsPrediction`] resource's counters: reconciles,
//!   re-simulations and the ticks they ran, the last error, too-old and over-budget authorities, and
//!   the display smoother's snaps.
//! - `physics.prediction_inject` (development builds) fabricates an authority that moves one bound
//!   entity's body by an offset some ticks back and reconciles it, so an agent can watch a
//!   correction happen.

use regia_app::prelude::*;
use regia_phys_core::Vec3;
use regia_phys_core::predict::{ErrorSummary, ReconcileReport};
use regia_physics::prediction::PhysicsPrediction;
use serde_json::{Value, json};

use crate::params::opt_u64;
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Stable error code: no [`PhysicsPrediction`] resource (the scene is not predicted, or it runs on the
/// rapier backend, which cannot be predicted).
pub const PREDICTION_OFF: &str = "prediction_off";
/// Stable error code for invalid `physics.prediction_inject` parameters.
pub const PREDICTION_BAD_INPUT: &str = "prediction_bad_input";
/// Stable error code: the predictor refused the injection (`data.reason` carries its code).
pub const PREDICTION_REFUSED: &str = "prediction_refused";
/// Stable error code: `physics.prediction_inject` in a shipping build.
pub const PREDICTION_DEV_ONLY: &str = "prediction_dev_only";

const MAX_OFFSET: f64 = 1_000.0;
const HINT: &str = "see book/agents/physics-prediction.md";

fn error(code: &str, detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, format!("[{code}] {detail}"), HINT)
}

fn prediction_off() -> RpcError {
    error(
        PREDICTION_OFF,
        "the scene has no PhysicsPrediction resource (the rapier backend cannot be predicted)",
    )
}

fn summary_json(e: &ErrorSummary) -> Value {
    json!({
        "position": e.position,
        "rotation": e.rotation,
        "linear_velocity": e.linear_velocity,
        "angular_velocity": e.angular_velocity,
        "bodies_over": e.bodies_over,
    })
}

fn report_json(report: &ReconcileReport) -> Value {
    match report {
        ReconcileReport::Within { max_error } => json!({
            "kind": "within",
            "max_error": summary_json(max_error),
        }),
        ReconcileReport::Resimulated {
            from_tick,
            ticks,
            max_error,
            bodies_corrected,
        } => json!({
            "kind": "resimulated",
            "from_tick": from_tick,
            "ticks": ticks,
            "max_error": summary_json(max_error),
            "bodies_corrected": bodies_corrected,
        }),
        ReconcileReport::TooOld { tick, oldest } => json!({
            "kind": "too_old",
            "tick": tick,
            "oldest": oldest,
        }),
        ReconcileReport::BudgetExceeded {
            needed_ticks,
            max_error,
            bodies_corrected,
        } => json!({
            "kind": "budget_exceeded",
            "needed_ticks": needed_ticks,
            "max_error": summary_json(max_error),
            "bodies_corrected": bodies_corrected,
        }),
    }
}

/// `physics.prediction_stats`: the prediction counters, or `{ "present": false }` when the scene has
/// no [`PhysicsPrediction`].
pub fn prediction_stats(world: &World, _params: &Value) -> Result<Value, RpcError> {
    let Some(p) = world.get_resource::<PhysicsPrediction>() else {
        return Ok(json!({ "present": false }));
    };
    let s = p.stats();
    Ok(json!({
        "present": true,
        "backend": "phys_core",
        "tick": p.world.step_count(),
        "bound_entities": p.bindings().len(),
        "window_ticks": s.window_ticks,
        "reconciles": s.core.reconciles,
        "within": s.core.within,
        "resims": s.core.resims,
        "resim_ticks_total": s.core.resim_ticks_total,
        "max_error_last": s.max_error_last,
        "too_old": s.core.too_old,
        "budget_exceeded": s.core.budget_exceeded,
        "history_mismatches": s.core.history_mismatches,
        "smoother_snaps": s.smoothing.total_snaps,
        "smoother_active": s.smoothing.active,
        "over_budget": s.smoothing.over_budget,
        "last_report": p.last_report().as_ref().map(report_json),
    }))
}

fn parse_offset(value: &Value) -> Result<Vec3, RpcError> {
    let arr = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| error(PREDICTION_BAD_INPUT, "`position_offset` must be [x, y, z]"))?;
    let mut out = [0.0f32; 3];
    for (slot, elem) in out.iter_mut().zip(arr) {
        match elem.as_f64() {
            Some(n) if n.is_finite() && n.abs() <= MAX_OFFSET => *slot = n as f32,
            _ => {
                return Err(error(
                    PREDICTION_BAD_INPUT,
                    format!("`position_offset` entries must be finite within +/-{MAX_OFFSET}"),
                ));
            }
        }
    }
    Ok(Vec3::new(out[0], out[1], out[2]))
}

/// `physics.prediction_inject { entity, ticks_ago, position_offset }` (development builds): reconcile
/// a fabricated authority that moves `entity`'s body by `position_offset` at `ticks_ago` ticks before
/// the present. Answers the reconcile report and the counters after it.
pub fn prediction_inject(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !cfg!(debug_assertions) {
        return Err(error(
            PREDICTION_DEV_ONLY,
            "physics.prediction_inject is available in development builds only",
        ));
    }
    if !world.contains_resource::<PhysicsPrediction>() {
        return Err(prediction_off());
    }
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| error(PREDICTION_BAD_INPUT, "`entity` (an entity id) is required"))?;
    let entity = Entity::try_from_bits(bits)
        .ok_or_else(|| error(PREDICTION_BAD_INPUT, format!("{bits} is not an entity id")))?;
    let ticks_ago = opt_u64(params, "ticks_ago")
        .map_err(|e| error(PREDICTION_BAD_INPUT, e.message))?
        .unwrap_or(0);
    let offset = match params.get("position_offset") {
        None | Some(Value::Null) => return Err(error(PREDICTION_BAD_INPUT, "`position_offset` is required")),
        Some(v) => parse_offset(v)?,
    };
    let report = {
        let Some(mut p) = world.get_resource_mut::<PhysicsPrediction>() else {
            return Err(prediction_off());
        };
        let window = p.predictor().settings().window_ticks;
        if ticks_ago > u64::from(window) {
            return Err(error(
                PREDICTION_BAD_INPUT,
                format!("`ticks_ago` must be within the window (0..={window})"),
            ));
        }
        p.inject_error(entity, ticks_ago, offset).map_err(|e| {
            let mut err = error(PREDICTION_REFUSED, &e);
            if let Some(Value::Object(data)) = err.data.as_mut() {
                data.insert("reason".into(), json!(e.code()));
            }
            err
        })?
    };
    let stats = prediction_stats(world, &Value::Null)?;
    Ok(json!({ "report": report_json(&report), "stats": stats }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_phys_core::predict::PredictionSettings;
    use regia_phys_core::smoothing::SmoothingSettings;
    use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, WorldDef};
    use regia_physics::prediction::PredictionBackend;

    fn predicted_world() -> (World, Entity) {
        let mut core = regia_phys_core::World::new(WorldDef {
            substeps: 4,
            ..WorldDef::default()
        });
        let _ = core.create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ));
        let body = core
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 3.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
            ))
            .expect("body");
        let mut p = PhysicsPrediction::new(
            PredictionBackend::PhysCore,
            core,
            PredictionSettings::default(),
            SmoothingSettings::default(),
        )
        .expect("prediction");
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        p.bind(entity, body).expect("bind");
        for _ in 0..20 {
            p.step(&[]).expect("step");
        }
        world.insert_resource(p);
        (world, entity)
    }

    fn code(err: &RpcError) -> Option<&str> {
        err.data.as_ref().and_then(|d| d["code"].as_str())
    }

    #[test]
    fn stats_without_prediction_reports_absent() {
        let world = World::new();
        assert_eq!(
            prediction_stats(&world, &json!({})).expect("stats")["present"],
            false
        );
    }

    #[test]
    fn inject_without_prediction_is_off() {
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let err = prediction_inject(
            &mut world,
            &json!({ "entity": entity.to_bits(), "ticks_ago": 2, "position_offset": [0.5, 0.0, 0.0] }),
        )
        .expect_err("no resource");
        assert_eq!(code(&err), Some(PREDICTION_OFF));
    }

    #[test]
    fn inject_half_meter_resimulates() {
        let (mut world, entity) = predicted_world();
        let out = prediction_inject(
            &mut world,
            &json!({ "entity": entity.to_bits(), "ticks_ago": 4, "position_offset": [0.5, 0.0, 0.0] }),
        )
        .expect("inject");
        assert_eq!(out["report"]["kind"], "resimulated");
        assert_eq!(out["report"]["ticks"], 4);
        let stats = prediction_stats(&world, &json!({})).expect("stats");
        assert_eq!(stats["present"], true);
        assert_eq!(stats["reconciles"], 1);
        assert_eq!(stats["resims"], 1);
        assert_eq!(stats["resim_ticks_total"], 4);
        assert_eq!(stats["window_ticks"], 32);
        let err = stats["max_error_last"].as_f64().expect("number");
        assert!((err - 0.5).abs() < 1.0e-3, "max_error_last {err}");
    }

    #[test]
    fn inject_rejects_bad_input() {
        let (mut world, entity) = predicted_world();
        for params in [
            json!({ "ticks_ago": 1, "position_offset": [0.5, 0.0, 0.0] }),
            json!({ "entity": entity.to_bits(), "ticks_ago": 1, "position_offset": [0.5, 0.0] }),
            json!({ "entity": entity.to_bits(), "ticks_ago": 99, "position_offset": [0.5, 0.0, 0.0] }),
            json!({ "entity": entity.to_bits(), "position_offset": [1.0e9, 0.0, 0.0] }),
        ] {
            let err = prediction_inject(&mut world, &params).expect_err("bad input");
            assert_eq!(code(&err), Some(PREDICTION_BAD_INPUT), "{params}");
        }
        let stranger = world.spawn_empty().id();
        let err = prediction_inject(
            &mut world,
            &json!({ "entity": stranger.to_bits(), "position_offset": [0.5, 0.0, 0.0] }),
        )
        .expect_err("unbound");
        assert_eq!(code(&err), Some(PREDICTION_REFUSED));
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("unbound_entity")
        );
        assert_eq!(
            prediction_stats(&world, &json!({})).expect("stats")["reconciles"],
            0
        );
    }
}
