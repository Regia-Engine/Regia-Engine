// SPDX-License-Identifier: MPL-2.0
//! Read-only deterministic debris replay probe over an explicitly supplied plane.
use crate::protocol::{self, RpcError};
use regia_phys_core::arena::EntityId;
use regia_phys_core::debris::error::DebrisError;
use regia_phys_core::debris::floor::PlaneFloor;
use regia_phys_core::debris::replay::{DebrisParams, ReplayCollision, ReplayLimits, tick_replay_at};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use serde::Deserialize;
use serde_json::{Value, json};

/// Most ticks one probe replays (18 minutes at 60 Hz). The probe runs on the world thread, so the caller's
/// own `max_ticks` cannot raise it.
const MAX_PROBE_TICKS: u32 = 65_536;
/// Most impacts one probe resolves in a tick, whatever `max_impacts` asks for.
const MAX_PROBE_IMPACTS: u32 = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    origin: [f32; 3],
    velocity: [f32; 3],
    gravity: [f32; 3],
    age: u32,
    tick_hz: u32,
    floor_point: [f32; 3],
    floor_normal: [f32; 3],
    restitution: f32,
    rest_speed: f32,
    max_ticks: u32,
    max_impacts: u32,
    normal_tolerance: f32,
}
fn vector(v: [f32; 3]) -> Vec3 {
    Vec3::new(v[0], v[1], v[2])
}
fn error(e: DebrisError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        e.code(),
        e.code(),
        "Use finite inputs, an upward unit normal, and sufficient bounded work limits.",
    )
}

/// `physics.debris_replay`: evaluates one Strict swept tick replay without changing world state.
#[doc(hidden)]
pub fn probe(value: &Value) -> Result<Value, RpcError> {
    let request: Probe =
        serde_json::from_value(value.clone()).map_err(|_| error(DebrisError::InvalidInput))?;
    let params = DebrisParams {
        throw: vector(request.velocity),
        spread: Vec3::ZERO,
        gravity: vector(request.gravity),
        tick_hz: request.tick_hz,
        restitution: request.restitution,
        rest_speed: request.rest_speed,
        tumble_rate: 0.0,
        collision: ReplayCollision::Swept,
        limits: ReplayLimits {
            max_ticks: request.max_ticks.min(MAX_PROBE_TICKS),
            max_impacts_per_tick: request.max_impacts.min(MAX_PROBE_IMPACTS),
            max_triangles: 0,
            normal_tolerance: request.normal_tolerance,
        },
        ..DebrisParams::default()
    };
    // A plane has one analytical primitive; no triangle budget is consumed.
    let floor = PlaneFloor {
        point: vector(request.floor_point),
        normal: vector(request.floor_normal),
    };
    let p = tick_replay_at(
        EntityId {
            index: 0,
            generation: 0,
        },
        0,
        vector(request.origin),
        request.age,
        &params,
        &floor,
    )
    .map_err(error)?;
    Ok(json!({"position":[p.position.x,p.position.y,p.position.z],
        "velocity":[p.velocity.x,p.velocity.y,p.velocity.z],"tumble":p.tumble,
        "landed":p.landed,"present":p.is_present(request.age),"state_hash":format!("{:016x}",p.state_hash()),
        "integration":"semi_implicit_euler","collision":"swept","mode":"strict"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Value {
        json!({"origin":[0,1,0],"velocity":[0,-2,0],"gravity":[0,0,0],
        "age":1,"tick_hz":1,"floor_point":[0,0,0],"floor_normal":[0,1,0],
        "restitution":0,"rest_speed":1,"max_ticks":10,"max_impacts":4,"normal_tolerance":0.001})
    }
    #[test]
    fn probe_exposes_finite_repeatable_state_and_typed_errors() {
        let q = request();
        let a = probe(&q).expect("valid fixture");
        assert_eq!(a, probe(&q).expect("valid fixture"));
        assert_eq!(a["position"], json!([0.0, 0.0, 0.0]));
        assert_eq!(a["landed"], 1);
        let mut invalid = q.clone();
        invalid["age"] = json!(11);
        let e = probe(&invalid).expect_err("invalid probe must fail");
        assert!(
            serde_json::to_string(&e)
                .expect("valid fixture")
                .contains("debris_tick_budget")
        );
        let mut invalid = q.clone();
        invalid["floor_normal"] = json!([0, 2, 0]);
        assert!(
            serde_json::to_string(&probe(&invalid).expect_err("invalid probe must fail"))
                .expect("valid fixture")
                .contains("debris_invalid_input")
        );
        let mut invalid = q;
        invalid["velocity"] = json!([3.4e38, 0, 0]);
        assert!(
            serde_json::to_string(&probe(&invalid).expect_err("invalid probe must fail"))
                .expect("valid fixture")
                .contains("debris_overflow")
        );
    }

    /// The caller's budgets are capped: the probe runs on the world thread, and a piece that never
    /// lands is evaluated tick by tick.
    #[test]
    fn the_work_budgets_have_a_ceiling() {
        let mut q = request();
        q["velocity"] = json!([0, 0, 0]);
        q["tick_hz"] = json!(60);
        q["max_ticks"] = json!(u32::MAX);
        q["max_impacts"] = json!(u32::MAX);
        q["age"] = json!(MAX_PROBE_TICKS);
        assert!(probe(&q).expect("at the ceiling")["landed"].is_null());
        q["age"] = json!(MAX_PROBE_TICKS + 1);
        let error = probe(&q).expect_err("over the ceiling");
        assert_eq!(error.message, "debris_tick_budget");
    }
}
