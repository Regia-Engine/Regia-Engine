// SPDX-License-Identifier: MPL-2.0
//! `foliage.contacts` and `foliage.push` (spec 141 § 12, ADR-11019,
//! `book/agents/foliage-dynamics.md` "Brushing through plants"): the frame's pushers, contacts and
//! reactions, and a synthetic pusher for tests.
//!
//! - `foliage.contacts { debug? }` → `{ tick, counts, ranked, contacts, cpu_contacts, reactions,
//!   synthetic, debug? }`. `F0003` when the app has no foliage run time.
//! - `foliage.push { position, radius?, half_height?, velocity?, mass?, ticks?, drive?, rank?,
//!   strength? }` → `{ id, ticks, alive }`: a sphere (or a vertical capsule) moving at `velocity`
//!   for `ticks` simulation ticks. `F0002` names the parameter, `F0003` without the run time,
//!   `foliage_push_limit` when 64 synthetic pushers are alive.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::foliage_dynamics::FoliageDynamicsState;
use regia_render::foliage_dynamics::contact::{
    FoliageContactRecord, FoliageContactState, FoliagePusher, FoliageSyntheticPushers, MAX_SYNTHETIC_PUSHERS,
    PusherCapsule, PusherDrive, PusherRank,
};
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

fn no_runtime() -> RpcError {
    RpcError::not_found(
        "no foliage dynamics run time in this app",
        "add regia_render::foliage_dynamics::FoliageDynamicsPlugin (and regia_framework's FoliageContactPlugin for \
         automatic pushers); see book/agents/foliage-dynamics.md",
    )
}

fn object<'a>(params: &'a Value, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(empty),
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

fn record_json(r: &FoliageContactRecord) -> Value {
    json!({
        "pusher": r.pusher,
        "plant": r.plant,
        "bone": r.bone,
        "depth_m": r.depth_m,
        "force_n": r.force_n,
        "point": r.point,
        "tier": r.tier,
    })
}

/// `foliage.contacts { debug? }`.
pub(crate) fn contacts(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let debug = match map.get("debug") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::wrong_type("debug", "a boolean")),
    };
    let c = world
        .get_resource::<FoliageContactState>()
        .ok_or_else(no_runtime)?;
    let counts = world
        .get_resource::<FoliageDynamicsState>()
        .map(|s| s.counts)
        .unwrap_or_default();
    let synthetic: Vec<Value> = world
        .get_resource::<FoliageSyntheticPushers>()
        .map(|s| {
            s.active
                .iter()
                .map(|p| json!({ "id": p.pusher.key, "ticks_left": p.ticks_left }))
                .collect()
        })
        .unwrap_or_default();
    let mut out = json!({
        "tick": c.tick,
        "counts": {
            "pushers": counts.pushers,
            "contacts": counts.contacts,
            "dropped_pushers": counts.dropped_pushers,
            "dropped_contacts": counts.dropped_contacts,
            "t2": counts.t2,
            "pass_through": counts.pass_through,
        },
        "ranked": c.ranked,
        "contacts": c.contacts.iter().map(record_json).collect::<Vec<_>>(),
        "cpu_contacts": c.cpu_contacts.iter().map(record_json).collect::<Vec<_>>(),
        "reactions": c.reactions.iter().map(|r| json!({
            "pusher": r.pusher,
            "force_n": r.force_n,
            "energy_j": r.energy_j,
            "velocity_change": r.velocity_change,
        })).collect::<Vec<_>>(),
        "synthetic": synthetic,
    });
    if debug {
        out["debug"] = Value::Array(
            c.debug
                .iter()
                .map(|d| {
                    json!({
                        "plant": d.plant,
                        "residual_m": d.residual_m,
                        "joints": d.joints.iter().map(|(b, a, s)| json!({
                            "bone": b, "correction_rad": a, "at_alpha_max": s,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect(),
        );
    }
    Ok(out)
}

fn number(map: &Map<String, Value>, key: &str, default: f64, min: f64, max: f64) -> Result<f64, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() && (min..=max).contains(&x) => Ok(x),
            _ => Err(RpcError::wrong_type(key, &format!("a number in {min}..={max}"))),
        },
    }
}

fn vec3(
    map: &Map<String, Value>,
    key: &str,
    default: Option<[f32; 3]>,
    limit: f64,
) -> Result<[f32; 3], RpcError> {
    let expected = format!("[x, y, z] with each component in -{limit}..={limit}");
    match map.get(key) {
        None | Some(Value::Null) => default.ok_or_else(|| RpcError::wrong_type(key, &expected)),
        Some(Value::Array(a)) if a.len() == 3 => {
            let mut out = [0.0f32; 3];
            for (o, v) in out.iter_mut().zip(a) {
                match v.as_f64() {
                    Some(x) if x.is_finite() && x.abs() <= limit => *o = x as f32,
                    _ => return Err(RpcError::wrong_type(key, &expected)),
                }
            }
            Ok(out)
        }
        Some(_) => Err(RpcError::wrong_type(key, &expected)),
    }
}

/// `foliage.push { position, radius?, half_height?, velocity?, mass?, ticks?, drive?, rank?,
/// strength? }`.
pub(crate) fn push(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let position = vec3(map, "position", None, 1.0e6)?;
    let radius = number(map, "radius", 0.3, 0.01, 10.0)? as f32;
    let half_height = number(map, "half_height", 0.0, 0.0, 10.0)? as f32;
    let velocity = vec3(map, "velocity", Some([0.0; 3]), 100.0)?;
    let mass = number(map, "mass", 70.0, 0.01, 1.0e6)? as f32;
    let ticks = match map.get("ticks") {
        None | Some(Value::Null) => 60,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=3600).contains(&n) => n as u32,
            _ => return Err(RpcError::wrong_type("ticks", "an integer in 1..=3600")),
        },
    };
    let drive = match crate::params::opt_str(map, "drive")
        .map_err(|_| RpcError::wrong_type("drive", "driven or passive"))?
    {
        None | Some("driven") => PusherDrive::Driven,
        Some("passive") => PusherDrive::Passive,
        _ => return Err(RpcError::wrong_type("drive", "driven or passive")),
    };
    let rank = match crate::params::opt_str(map, "rank")
        .map_err(|_| RpcError::wrong_type("rank", "player, character or body"))?
    {
        None | Some("player") => PusherRank::Player,
        Some("character") => PusherRank::Character,
        Some("body") => PusherRank::Body,
        _ => return Err(RpcError::wrong_type("rank", "player, character or body")),
    };
    let strength = number(map, "strength", 1.0, 0.0, 10.0)? as f32;
    if !world.contains_resource::<FoliageContactState>() {
        return Err(no_runtime());
    }
    let mut synthetic = world
        .get_resource_mut::<FoliageSyntheticPushers>()
        .ok_or_else(no_runtime)?;
    let center = Vec3::from(position);
    let up = Vec3::new(0.0, half_height, 0.0);
    let pusher = FoliagePusher {
        rank,
        drive,
        capsules: vec![PusherCapsule::new(center - up, center + up, radius)],
        velocity: Vec3::from(velocity),
        center,
        mass_kg: mass,
        strength,
        gameplay: true,
        ..FoliagePusher::default()
    };
    let id = synthetic.add(pusher, ticks).ok_or_else(|| {
        RpcError::new(
            protocol::INVALID_PARAMS,
            "foliage_push_limit",
            format!("foliage.push: {MAX_SYNTHETIC_PUSHERS} synthetic pushers are alive"),
            "wait for one to expire (foliage.contacts lists them with ticks_left)",
        )
    })?;
    let alive = synthetic.active.len();
    Ok(json!({ "id": id, "ticks": ticks, "alive": alive }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_rejects_wrong_typed_enums_before_mutating_pushers() {
        let mut world = World::new();
        world.insert_resource(FoliageContactState::default());
        world.insert_resource(FoliageSyntheticPushers::default());
        for key in ["drive", "rank"] {
            for value in [json!(false), json!(1), json!([]), json!({})] {
                let mut params = json!({"position": [0, 0, 0]});
                params[key] = value;
                let error = push(&mut world, &params).expect_err("invalid enum type");
                assert_eq!(code(&error), "F0002");
                assert_eq!(param(&error), key);
                assert!(world.resource::<FoliageSyntheticPushers>().active.is_empty());
            }
        }
        push(
            &mut world,
            &json!({"position": [0, 0, 0], "drive": null, "rank": null}),
        )
        .expect("null uses defaults");
        let pusher = &world.resource::<FoliageSyntheticPushers>().active[0].pusher;
        assert_eq!(pusher.drive, PusherDrive::Driven);
        assert_eq!(pusher.rank, PusherRank::Player);
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn param(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("param"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn foliage_contacts_and_push_defaults_ranges_and_codes() {
        let mut world = World::new();
        let e = contacts(&mut world, &json!({})).expect_err("no run time");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.contacts", &code(&e));
        let e = push(&mut world, &json!({ "position": [0.0, 1.0, 0.0] })).expect_err("no run time");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.push", &code(&e));
        world.insert_resource(FoliageContactState::default());
        world.insert_resource(FoliageSyntheticPushers::default());
        let out = contacts(&mut world, &json!({})).expect("read");
        for key in [
            "tick",
            "counts",
            "ranked",
            "contacts",
            "cpu_contacts",
            "reactions",
            "synthetic",
        ] {
            assert!(out.get(key).is_some(), "foliage.contacts lists {key}");
        }
        assert!(out.get("debug").is_none(), "debug only when asked");
        let out = contacts(&mut world, &json!({ "debug": true })).expect("debug");
        assert!(out["debug"].is_array());
        // Defaults.
        let out = push(&mut world, &json!({ "position": [1.0, 0.5, -2.0] })).expect("push");
        assert_eq!(out["ticks"], 60);
        assert_eq!(out["alive"], 1);
        let p = &world.resource::<FoliageSyntheticPushers>().active[0].pusher;
        assert_eq!(p.capsules[0].radius, 0.3);
        assert_eq!(p.mass_kg, 70.0);
        assert_eq!(p.drive, PusherDrive::Driven);
        assert_eq!(p.rank, PusherRank::Player);
        assert_eq!(p.velocity, Vec3::ZERO);
        let listed = contacts(&mut world, &json!({})).expect("read");
        assert_eq!(listed["synthetic"][0]["ticks_left"], 60);
        // Ranges and codes.
        for (params, name) in [
            (json!({}), "position"),
            (json!({ "position": [0.0, 1.0] }), "position"),
            (json!({ "position": [0.0, 1.0, 0.0], "radius": 0.0 }), "radius"),
            (json!({ "position": [0.0, 1.0, 0.0], "radius": 11.0 }), "radius"),
            (
                json!({ "position": [0.0, 1.0, 0.0], "half_height": -1.0 }),
                "half_height",
            ),
            (
                json!({ "position": [0.0, 1.0, 0.0], "velocity": [101.0, 0.0, 0.0] }),
                "velocity",
            ),
            (json!({ "position": [0.0, 1.0, 0.0], "mass": 0.0 }), "mass"),
            (json!({ "position": [0.0, 1.0, 0.0], "ticks": 0 }), "ticks"),
            (json!({ "position": [0.0, 1.0, 0.0], "ticks": 3601 }), "ticks"),
            (
                json!({ "position": [0.0, 1.0, 0.0], "drive": "rolling" }),
                "drive",
            ),
            (json!({ "position": [0.0, 1.0, 0.0], "rank": "boss" }), "rank"),
            (
                json!({ "position": [0.0, 1.0, 0.0], "strength": 11.0 }),
                "strength",
            ),
        ] {
            let e = push(&mut world, &params).expect_err("range");
            assert_eq!(code(&e), "F0002", "{params}");
            assert_eq!(param(&e), name, "{params}");
            crate::contract::assert_listed("foliage.push", &code(&e));
        }
        let e = contacts(&mut world, &json!({ "debug": 3 })).expect_err("type");
        assert_eq!(code(&e), "F0002");
        // The limit.
        for _ in 1..MAX_SYNTHETIC_PUSHERS {
            push(
                &mut world,
                &json!({ "position": [0.0, 1.0, 0.0], "drive": "passive", "rank": "body" }),
            )
            .expect("room");
        }
        let e = push(&mut world, &json!({ "position": [0.0, 1.0, 0.0] })).expect_err("limit");
        assert_eq!(code(&e), "foliage_push_limit");
        crate::contract::assert_listed("foliage.push", &code(&e));
    }
}
