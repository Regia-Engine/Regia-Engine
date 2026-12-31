// SPDX-License-Identifier: MPL-2.0
//! `foliage.trample` and `foliage.clear_trample` (spec 141 § 12, ADR-11174,
//! `book/agents/terrain-grass.md` "Trampling"): the grass trample field's texels around a point,
//! and a reset.
//!
//! - `foliage.trample { center, radius?, step?, class?, limit? }` → `{ tick, hz, epoch, window,
//!   counts, classes, class, coarse_share, samples: [{ x, z, tick, age_s, strength, crushed,
//!   direction, bend_deg }] }`. `F0002` names the parameter (an unknown `class` included), `F0003`
//!   without the trample field (`GrassTramplePlugin`).
//! - `foliage.clear_trample {}` → `{ cleared, trails_removed }`. `F0003` without the field.

use regia_app::prelude::*;
use regia_terrain::grass::trample::blade_bend_rad;
use regia_terrain::grass::trample_run::{GrassTrample, window_bounds};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn no_field() -> RpcError {
    RpcError::not_found(
        "no grass trample field in this app",
        "add regia_terrain::grass::trample_run::GrassTramplePlugin (regia_framework's FoliageContactPlugin adds \
         it); see book/agents/terrain-grass.md",
    )
}

fn object<'a>(params: &'a Value, empty: &'a Map<String, Value>) -> Result<&'a Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => Ok(empty),
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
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

/// `center`: `[x, z]` or `[x, y, z]` (y ignored), each within 1e6.
fn center(map: &Map<String, Value>) -> Result<[f32; 2], RpcError> {
    let expected = "[x, z] or [x, y, z] with each component in -1000000..=1000000";
    let Some(Value::Array(a)) = map.get("center") else {
        return Err(RpcError::wrong_type("center", expected));
    };
    let v: Option<Vec<f32>> = a
        .iter()
        .map(|v| {
            v.as_f64()
                .filter(|x| x.is_finite() && x.abs() <= 1.0e6)
                .map(|x| x as f32)
        })
        .collect();
    match (v, a.len()) {
        (Some(v), 2) => Ok([v[0], v[1]]),
        (Some(v), 3) => Ok([v[0], v[2]]),
        _ => Err(RpcError::wrong_type("center", expected)),
    }
}

/// `foliage.trample { center, radius?, step?, class?, limit? }`.
#[doc(hidden)]
pub fn trample(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let map = object(params, &empty)?;
    let c = center(map)?;
    let radius = number(map, "radius", 4.0, 0.0, 64.0)? as f32;
    let limit = number(map, "limit", 1024.0, 1.0, 16384.0)? as usize;
    let class_name = match map.get("class") {
        None | Some(Value::Null) => "meadow".to_owned(),
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 64 => s.clone(),
        Some(_) => return Err(RpcError::wrong_type("class", "a trample class name (1-64 bytes)")),
    };
    let t = world.get_resource::<GrassTrample>().ok_or_else(no_field)?;
    let texel = t.field.texel_m();
    let step = (number(map, "step", f64::from(texel), 0.01, 64.0)? as f32).max(texel);
    let class = t.class(&class_name).ok_or_else(|| {
        RpcError::wrong_type(
            "class",
            &format!(
                "one of {}",
                t.classes()
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    })?;
    let crushed = t
        .class("crushed")
        .unwrap_or(regia_terrain::grass::trample::TrampleRecovery::CRUSHED);
    let hz = t.hz();
    let tick = t.last_tick().unwrap_or(0);
    let samples: Vec<Value> = t
        .field
        .samples(c, radius, step, limit)
        .into_iter()
        .map(|(p, texel)| {
            let age_s = tick.saturating_sub(texel.tick) as f32 / hz;
            json!({
                "x": p[0],
                "z": p[1],
                "tick": texel.tick,
                "age_s": age_s,
                "strength": texel.strength,
                "crushed": texel.crushed,
                "direction": texel.direction,
                "bend_deg": blade_bend_rad(&texel, age_s, class, crushed).to_degrees(),
            })
        })
        .collect();
    let counts = t.field.counts();
    let w = t.field.window();
    Ok(json!({
        "tick": tick,
        "hz": hz,
        "epoch": t.field.epoch(),
        "window": {
            "origin": w.origin,
            "side": w.side,
            "texel_m": texel,
            "bounds": window_bounds(w, texel),
        },
        "counts": {
            "stamps": counts.stamps,
            "restamps": counts.restamps,
            "trails": counts.trails,
            "dropped_trails": counts.dropped_trails,
            "ticks": counts.ticks,
            "dropped_pushers": t.dropped_pushers(),
            "coarse_cells": t.field.coarse().len(),
        },
        "classes": t.classes().iter().map(|(n, c)| json!({
            "name": n, "hold_s": c.hold_s, "recovery_s": c.recovery_s,
        })).collect::<Vec<_>>(),
        "class": class_name,
        "coarse_share": t.field.coarse().bend_share(c[0], c[1], tick, hz, class),
        "samples": samples,
    }))
}

/// `foliage.clear_trample {}`.
#[doc(hidden)]
pub fn clear_trample(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    object(params, &empty)?;
    let mut t = world.get_resource_mut::<GrassTrample>().ok_or_else(no_field)?;
    let trails = t.field.counts().trails;
    t.clear();
    Ok(json!({ "cleared": true, "trails_removed": trails }))
}

#[cfg(test)]
mod tests {
    use regia_terrain::grass::trample::{TrampleCapsule, TramplePusher};

    use super::*;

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
    fn foliage_trample_defaults_ranges_and_codes() {
        let mut world = World::new();
        let e = trample(&mut world, &json!({ "center": [0.0, 0.0] })).expect_err("no field");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.trample", &code(&e));
        let e = clear_trample(&mut world, &json!({})).expect_err("no field");
        assert_eq!(code(&e), "F0003");
        crate::contract::assert_listed("foliage.clear_trample", &code(&e));
        world.insert_resource(GrassTrample::default());
        for (bad, name) in [
            (json!({}), "center"),
            (json!({ "center": [0.0] }), "center"),
            (json!({ "center": [0.0, 1e9] }), "center"),
            (json!({ "center": [0.0, 0.0], "radius": 65.0 }), "radius"),
            (json!({ "center": [0.0, 0.0], "step": 0.001 }), "step"),
            (json!({ "center": [0.0, 0.0], "class": "lava" }), "class"),
            (json!({ "center": [0.0, 0.0], "limit": 0 }), "limit"),
        ] {
            let e = trample(&mut world, &bad).expect_err("bad params");
            assert_eq!(code(&e), "F0002", "{bad}");
            assert_eq!(param(&e), name, "{bad}");
            crate::contract::assert_listed("foliage.trample", &code(&e));
        }
        let ok = trample(&mut world, &json!({ "center": [0.0, 0.0, 0.0] })).expect("empty field");
        assert_eq!(ok["samples"].as_array().map(Vec::len), Some(0));
        assert_eq!(ok["window"]["side"], 512);
        assert_eq!(ok["class"], "meadow");
    }

    #[test]
    fn foliage_trample_reads_a_stamped_trail_and_clear_removes_it() {
        let mut world = World::new();
        let mut t = GrassTrample::default();
        t.field.recenter([0.0, 0.0]);
        for k in 0..60u64 {
            let x = -1.0 + k as f32 * 0.025;
            t.field.stamp_tick(
                k + 1,
                60.0,
                &[TramplePusher {
                    key: 1,
                    capsules: vec![TrampleCapsule {
                        a: [x, 0.3, 0.0],
                        b: [x, 1.5, 0.0],
                        radius: 0.3,
                    }],
                    velocity: [1.5, 0.0, 0.0],
                    mass_kg: 70.0,
                    strength: 1.0,
                    ground_y: 0.0,
                }],
            );
        }
        world.insert_resource(t);
        let ok = trample(&mut world, &json!({ "center": [0.0, 0.0], "radius": 0.5 })).expect("samples");
        let samples = ok["samples"].as_array().expect("array");
        assert!(!samples.is_empty());
        assert!(
            samples
                .iter()
                .all(|s| s["bend_deg"].as_f64().unwrap_or(0.0) > 45.0)
        );
        let cleared = clear_trample(&mut world, &json!({})).expect("clear");
        assert_eq!(cleared["cleared"], true);
        assert_eq!(cleared["trails_removed"], 1);
        let ok = trample(&mut world, &json!({ "center": [0.0, 0.0], "radius": 0.5 })).expect("samples");
        assert_eq!(ok["samples"].as_array().map(Vec::len), Some(0));
    }
}
