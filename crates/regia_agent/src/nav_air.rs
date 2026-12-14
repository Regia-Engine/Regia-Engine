// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of crowd air control (ADR-11424,
//! `book/agents/navigation-editor-tools.md`): `nav.crowd_set_air_control` switches in-flight
//! control of ballistic link crossings, and `nav.crowd_set_air_input` sets one agent's lateral
//! input and reports its flight.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_nav::{CrowdAgentId, NavAirControl, NavFlight};
use serde_json::{Value, json};

use crate::nav::{crowd_error, vec3_param, with_crowd_cache};
use crate::protocol::RpcError;

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn air_json(air: &NavAirControl, collisions: u64) -> Value {
    json!({
        "enabled": air.enabled,
        "acceleration": air.acceleration,
        "max_speed": air.max_speed,
        "collide_agents": air.collide_agents,
        "max_fall": air.max_fall,
        "flight_collisions": collisions,
    })
}

/// One agent's flight, for `nav.crowd_set_air_input`.
pub(crate) fn flight_json(f: &NavFlight) -> Value {
    json!({
        "position": v3(f.position),
        "velocity": v3(f.velocity),
        "seconds": f.seconds,
        "steps": f.steps,
        "collisions": f.collisions,
        "last_hit": f.last_hit.map(|h| h.name()),
    })
}

fn opt_number(params: &Value, key: &str, default: f32) -> Result<f32, RpcError> {
    Ok(crate::params::opt_f64(params, key)?.map_or(default, |v| v as f32))
}

/// `nav.crowd_set_air_control`: in-flight control of ballistic crossings. Fields left out keep
/// their current values; `enabled` is required.
pub fn crowd_set_air_control(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let enabled = crate::params::opt_bool(params, "enabled")?
        .ok_or_else(|| RpcError::invalid_params("`enabled` (true or false) is required"))?;
    with_crowd_cache(world, true, |crowd, _, _| {
        let now = crowd.air_control();
        let air = NavAirControl {
            enabled,
            acceleration: opt_number(params, "acceleration", now.acceleration)?,
            max_speed: opt_number(params, "max_speed", now.max_speed)?,
            collide_agents: crate::params::opt_bool(params, "collide_agents")?.unwrap_or(now.collide_agents),
            max_fall: opt_number(params, "max_fall", now.max_fall)?,
        };
        crowd.set_air_control(air).map_err(|e| crowd_error(&e))?;
        Ok(air_json(&crowd.air_control(), crowd.flight_collisions()))
    })
}

/// `nav.crowd_set_air_input`: one agent's lateral input for flights (X and Z, clamped to length
/// 1), and its flight now.
pub fn crowd_set_air_input(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = crate::params::opt_u64(params, "id")?
        .ok_or_else(|| RpcError::invalid_params("`id` (a number) is required"))?;
    let input = vec3_param(params, "input")?;
    with_crowd_cache(world, false, |crowd, _, _| {
        let id = CrowdAgentId(id);
        crowd.set_air_input(id, input).map_err(|e| crowd_error(&e))?;
        let agent = crowd.agent(id);
        Ok(json!({
            "id": id.0,
            "input": agent.map(|a| v3(a.air_input())),
            "flight": agent.and_then(|a| a.flight()).map(flight_json),
            "state": agent.map(|a| a.state().name()),
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_nav::{NavMeshBuildParams, NavMeshBuilder};

    fn floor_world() -> World {
        let tris = vec![
            [
                Vec3::new(-4.0, 0.0, -4.0),
                Vec3::new(4.0, 0.0, -4.0),
                Vec3::new(4.0, 0.0, 4.0),
            ],
            [
                Vec3::new(-4.0, 0.0, -4.0),
                Vec3::new(4.0, 0.0, 4.0),
                Vec3::new(-4.0, 0.0, 4.0),
            ],
        ];
        let mesh = NavMeshBuilder::new(NavMeshBuildParams::default())
            .build(&tris)
            .expect("floor");
        let mut world = World::new();
        world.insert_resource(mesh);
        world
    }

    fn reason(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
    }

    #[test]
    fn air_control_round_trips_and_refuses_bad_values() {
        let mut world = floor_world();
        let reply =
            crowd_set_air_control(&mut world, &json!({ "enabled": true, "acceleration": 9.0 })).expect("set");
        assert_eq!(reply["enabled"], true);
        assert_eq!(reply["acceleration"], 9.0);
        assert_eq!(reply["max_speed"], 6.0, "left out keeps the default");
        assert_eq!(reply["flight_collisions"], 0);
        let err = crowd_set_air_control(&mut world, &json!({ "enabled": true, "max_speed": 0.0 }))
            .expect_err("refused");
        assert_eq!(reason(&err), Some("nav_invalid_crowd_config"));
        assert!(
            crowd_set_air_control(&mut world, &json!({})).is_err(),
            "enabled is required"
        );
    }

    #[test]
    fn air_input_is_clamped_and_reports_no_flight_on_the_ground() {
        let mut world = floor_world();
        let added =
            crate::nav::crowd_add_agent(&mut world, &json!({ "position": [0.0, 0.0, 0.0] })).expect("agent");
        let id = added["id"].as_u64().expect("id");
        let reply =
            crowd_set_air_input(&mut world, &json!({ "id": id, "input": [3.0, 1.0, 4.0] })).expect("input");
        let input: Vec<f64> = reply["input"]
            .as_array()
            .expect("input")
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        assert!((input[0] - 0.6).abs() < 1e-6 && input[1] == 0.0 && (input[2] - 0.8).abs() < 1e-6);
        assert!(reply["flight"].is_null());
        let err = crowd_set_air_input(&mut world, &json!({ "id": 99, "input": [1.0, 0.0, 0.0] }))
            .expect_err("unknown");
        assert_eq!(reason(&err), Some("nav_unknown_agent"));
    }
}
