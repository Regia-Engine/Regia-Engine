// SPDX-License-Identifier: MPL-2.0
//! Shoreline sand wetness for agents: `terrain.sand_wet`, `terrain.sand_wet_step`,
//! `terrain.sand_wet_write`, `terrain.sand_shade` and `terrain.sand_footprint`
//! (book/agents/sand-wet.md, ADR-16499).

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_terrain::sand_wet::{
    FootprintDecal, SandWetError, ShoreWetness, SwashWetnessWrite, WetnessMask, WetnessWriter, footprint_at,
    shade_rock, shade_sand, step_wetness, wave_runup_m,
};
use regia_vfx::{Decal, DecalPool, DecalSurface};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_array, opt_f64, opt_str, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

const SAND_WET: &str = "terrain.sand_wet";
const SAND_WET_STEP: &str = "terrain.sand_wet_step";
const SAND_WET_WRITE: &str = "terrain.sand_wet_write";
const SAND_SHADE: &str = "terrain.sand_shade";
const SAND_FOOTPRINT: &str = "terrain.sand_footprint";

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "sand_wet_bad_params",
        message,
        "see book/agents/sand-wet.md for the shoreline wetness parameters",
    )
}

fn size_err(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "sand_wet_size",
        message,
        "width and depth are 1..=1024 and the arrays must match width*depth; the agent write holds at most 65536 samples",
    )
}

fn no_pool() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "sand_footprint_no_pool",
        "the decal pool has no room for a footprint",
        "omit DecalPool so the call creates one, or insert a pool with capacity greater than 0",
    )
}

fn map_err(err: SandWetError) -> RpcError {
    match err {
        SandWetError::Size => size_err("sand wetness grid is empty, oversized, or its buffers do not match"),
        SandWetError::BadParams => bad_params("sand wetness setting is non-finite or out of range"),
        SandWetError::Io(text) => bad_params(text),
    }
}

fn finite(name: &str, value: f64) -> Result<f32, RpcError> {
    let narrowed = value as f32;
    if !value.is_finite() || !narrowed.is_finite() {
        return Err(bad_params(format!("`{name}` must be finite")));
    }
    Ok(narrowed)
}

fn opt_finite(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    opt_f64(params, name)?
        .map(|value| finite(name, value))
        .transpose()
}

/// `terrain.sand_wet`: the mask, creating the default beach when none is present.
#[doc(hidden)]
pub fn sand_wet(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(SAND_WET, params, &[])?;
    if world.get_resource::<WetnessMask>().is_none() {
        world.insert_resource(WetnessMask::beach());
    }
    let mask = world
        .get_resource::<WetnessMask>()
        .ok_or_else(|| bad_params("sand wetness mask is missing"))?;
    Ok(mask_json(mask, ShoreWetness::default()))
}

/// `terrain.sand_wet_step`: advance the mask. `{}` steps the beach at `time_s` 1.
#[doc(hidden)]
pub fn sand_wet_step(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(SAND_WET_STEP, params, &[])?;
    let time_s = opt_finite(params, "time_s")?.unwrap_or(1.0);
    let width = opt_u64(params, "width")?;
    let depth = opt_u64(params, "depth")?;
    if width.is_some() != depth.is_some() {
        return Err(bad_params("pass width and depth together"));
    }
    let swash = world.get_resource::<SwashWetnessWrite>().cloned();
    let mut mask = world.get_resource::<WetnessMask>().cloned().unwrap_or_default();
    let shore = shore_from(params, &mask)?;
    if let (Some(width), Some(depth)) = (width, depth) {
        let width = u32::try_from(width).map_err(|_| size_err("width does not fit"))?;
        let depth = u32::try_from(depth).map_err(|_| size_err("depth does not fit"))?;
        if width != mask.width || depth != mask.depth {
            let origin_x = opt_finite(params, "origin_x")?.unwrap_or(mask.origin_x);
            let origin_z = opt_finite(params, "origin_z")?.unwrap_or(mask.origin_z);
            let cell_m = opt_finite(params, "cell_m")?.unwrap_or(mask.cell_m);
            mask = WetnessMask::try_new(origin_x, origin_z, cell_m, width, depth, shore.tau_s)
                .map_err(map_err)?;
        }
    }
    apply_pose(&mut mask, params)?;
    if mask.tau_s != shore.tau_s {
        mask.tau_s = shore.tau_s;
    }
    step_wetness(&mut mask, time_s, &shore, swash.as_ref()).map_err(map_err)?;
    let body = step_json(&mask, time_s, &shore);
    world.insert_resource(mask);
    Ok(body)
}

/// `terrain.sand_wet_write`: copy a reach stamp. `{}` changes nothing.
#[doc(hidden)]
pub fn sand_wet_write(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(SAND_WET_WRITE, params, &[])?;
    let wetness = opt_array(params, "wetness")?;
    let last = opt_array(params, "last_wet_s")?;
    if wetness.is_none() && last.is_none() {
        return Ok(write_json(world.get_resource::<WetnessMask>(), false));
    }
    let (Some(wetness), Some(last)) = (wetness, last) else {
        return Err(size_err("wetness and last_wet_s must be the same length"));
    };
    let wetness = floats(wetness, "wetness")?;
    let last_wet_s = floats(last, "last_wet_s")?;
    if wetness.len() != last_wet_s.len() {
        return Err(size_err("wetness and last_wet_s must be the same length"));
    }
    let time_s = opt_finite(params, "time_s")?.unwrap_or(0.0);
    let generation = opt_u64(params, "generation")?.unwrap_or(0);
    let mut mask = match world.get_resource::<WetnessMask>().cloned() {
        Some(mask) => mask,
        None if wetness.len() == WetnessMask::beach().len() => WetnessMask::beach(),
        None => return Err(size_err("no wetness mask matches this stamp")),
    };
    if wetness.len() != mask.len() {
        return Err(size_err("the stamp length does not match the wetness mask"));
    }
    let before = mask.applied_generation;
    let write = SwashWetnessWrite {
        generation,
        wetness,
        last_wet_s,
    };
    let shore = ShoreWetness {
        tau_s: mask.tau_s,
        ..ShoreWetness::default()
    };
    step_wetness(&mut mask, time_s, &shore, Some(&write)).map_err(map_err)?;
    let applied = mask.applied_generation != before;
    let body = write_json(Some(&mask), applied);
    world.insert_resource(write);
    world.insert_resource(mask);
    Ok(body)
}

/// `terrain.sand_shade`: coral sand or waterline rock at one point. Does not create a mask.
#[doc(hidden)]
pub fn sand_shade(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(SAND_SHADE, params, &[])?;
    let x = opt_finite(params, "x")?.unwrap_or(0.0);
    let y = opt_finite(params, "y")?.unwrap_or(0.0);
    let z = opt_finite(params, "z")?.unwrap_or(0.0);
    let water_y = opt_finite(params, "water_y")?.unwrap_or(0.0);
    let kind = opt_str(params, "kind")?.unwrap_or("sand");
    let wetness = world
        .get_resource::<WetnessMask>()
        .map(|mask| mask.sample(x, z))
        .unwrap_or(0.0);
    let sample = match kind {
        "sand" => shade_sand(x, y, z, wetness, water_y),
        "rock" => shade_rock(y, wetness, water_y),
        _ => return Err(bad_params("`kind` must be \"sand\" or \"rock\"")),
    };
    Ok(json!({
        "kind": kind,
        "albedo": sample.albedo,
        "normal": sample.normal,
        "wetness": sample.wetness,
    }))
}

/// `terrain.sand_footprint`: one decal print. `{}` places it at `(1, 0, 1)`.
#[doc(hidden)]
pub fn sand_footprint(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(SAND_FOOTPRINT, params, &[])?;
    let x = opt_finite(params, "x")?.unwrap_or(1.0);
    let y = opt_finite(params, "y")?.unwrap_or(0.0);
    let z = opt_finite(params, "z")?.unwrap_or(1.0);
    let yaw = opt_finite(params, "yaw")?.unwrap_or(0.0);
    let wetness = world
        .get_resource::<WetnessMask>()
        .map(|mask| mask.sample(x, z))
        .unwrap_or(0.0);
    let print = footprint_at(x, y, z, yaw, wetness);
    if world.get_resource::<DecalPool>().is_none() {
        world.insert_resource(DecalPool::new(64));
    }
    let id = {
        let mut pool = world.get_resource_mut::<DecalPool>().ok_or_else(no_pool)?;
        let decal = decal_of(&print);
        let surface = DecalSurface::from_decal(&decal);
        let id = pool.spawn_with(decal, surface);
        if !pool.contains(id) {
            return Err(no_pool());
        }
        id
    };
    Ok(json!({
        "center": print.center,
        "half_size": [print.half_u, print.half_v, print.half_depth],
        "yaw": print.yaw,
        "albedo": print.albedo,
        "wetness": print.wetness,
        "cell_x": print.cell_x,
        "cell_z": print.cell_z,
        "decal_slot": id.slot,
        "decal_generation": id.generation,
    }))
}

fn decal_of(print: &FootprintDecal) -> Decal {
    Decal {
        position: Vec3::new(print.center[0], print.center[1], print.center[2]),
        rotation: Quat::from_rotation_y(print.yaw) * Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
        half_size: Vec3::new(print.half_u, print.half_v, print.half_depth),
        color: [print.albedo[0], print.albedo[1], print.albedo[2], 1.0],
        age: 0.0,
        lifetime: None,
    }
}

fn shore_from(params: &Value, mask: &WetnessMask) -> Result<ShoreWetness, RpcError> {
    let defaults = ShoreWetness::default();
    Ok(ShoreWetness {
        water_y: opt_finite(params, "water_y")?.unwrap_or(defaults.water_y),
        ground_at_origin_y: opt_finite(params, "ground_y")?.unwrap_or(defaults.ground_at_origin_y),
        inland_slope: opt_finite(params, "slope")?.unwrap_or(defaults.inland_slope),
        wave_height_m: opt_finite(params, "wave_height_m")?.unwrap_or(defaults.wave_height_m),
        period_s: opt_finite(params, "period_s")?.unwrap_or(defaults.period_s),
        beach_slope: opt_finite(params, "beach_slope")?.unwrap_or(defaults.beach_slope),
        tau_s: opt_finite(params, "tau_s")?.unwrap_or(mask.tau_s),
    })
}

fn apply_pose(mask: &mut WetnessMask, params: &Value) -> Result<(), RpcError> {
    if let Some(origin_x) = opt_finite(params, "origin_x")? {
        mask.origin_x = origin_x;
    }
    if let Some(origin_z) = opt_finite(params, "origin_z")? {
        mask.origin_z = origin_z;
    }
    if let Some(cell_m) = opt_finite(params, "cell_m")? {
        if cell_m <= 0.0 {
            return Err(bad_params("`cell_m` must be positive"));
        }
        mask.cell_m = cell_m;
    }
    Ok(())
}

fn floats(values: &[Value], name: &str) -> Result<Vec<f32>, RpcError> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let Some(number) = value.as_f64() else {
            return Err(RpcError::wrong_type(name, "an array of numbers"));
        };
        out.push(finite(name, number)?);
    }
    Ok(out)
}

fn mask_json(mask: &WetnessMask, shore: ShoreWetness) -> Value {
    json!({
        "origin_x": mask.origin_x,
        "origin_z": mask.origin_z,
        "cell_m": mask.cell_m,
        "width": mask.width,
        "depth": mask.depth,
        "writer": mask.writer.name(),
        "generation": mask.applied_generation.unwrap_or(0),
        "tau_s": mask.tau_s,
        "mean_wetness": mask.mean_wetness(),
        "runup_m": wave_runup_m(shore.wave_height_m, shore.period_s, shore.beach_slope),
    })
}

fn step_json(mask: &WetnessMask, time_s: f32, shore: &ShoreWetness) -> Value {
    json!({
        "time_s": time_s,
        "runup_m": wave_runup_m(shore.wave_height_m, shore.period_s, shore.beach_slope),
        "writer": mask.writer.name(),
        "generation": mask.applied_generation.unwrap_or(0),
        "mean_wetness": mask.mean_wetness(),
        "wet_cells": mask.wet_cells(),
    })
}

fn write_json(mask: Option<&WetnessMask>, applied: bool) -> Value {
    let (generation, writer, mean) = mask.map_or((0, WetnessWriter::Shore.name(), 0.0), |mask| {
        (
            mask.applied_generation.unwrap_or(0),
            mask.writer.name(),
            mask.mean_wetness(),
        )
    });
    json!({
        "applied": applied,
        "generation": generation,
        "writer": writer,
        "mean_wetness": mean,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        world.insert_resource(regia_app::Time::default());
        match crate::dispatch::call_in_process(world, method, params) {
            Some(result) => result,
            None => panic!("{method} deferred its answer"),
        }
    }

    fn ok<T, E: core::fmt::Debug>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("{err:?}"),
        }
    }

    fn err<T: core::fmt::Debug, E>(result: Result<T, E>) -> E {
        match result {
            Ok(value) => panic!("expected an error, got {value:?}"),
            Err(error) => error,
        }
    }

    fn mask_of(world: &World) -> &WetnessMask {
        match world.get_resource::<WetnessMask>() {
            Some(mask) => mask,
            None => panic!("sand wetness mask is missing"),
        }
    }

    fn code(error: &RpcError) -> &str {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    #[test]
    fn empty_calls_stay_inside_the_contract() {
        let mut world = World::new();
        let got = ok(sand_wet(&mut world, &json!({})));
        crate::contract::assert_result_named("terrain.sand_wet", &got);
        assert!(world.get_resource::<WetnessMask>().is_some());
        let again = ok(call(&mut world, "terrain.sand_wet", json!({})));
        assert_eq!(again["width"], 32);

        let stepped = ok(sand_wet_step(&mut world, &json!({})));
        crate::contract::assert_result_named("terrain.sand_wet_step", &stepped);
        let repeat = ok(call(&mut world, "terrain.sand_wet_step", json!({})));
        assert_eq!(stepped["mean_wetness"], repeat["mean_wetness"]);

        let idle = ok(sand_wet_write(&mut world, &json!({})));
        crate::contract::assert_result_named("terrain.sand_wet_write", &idle);
        assert_eq!(idle["applied"], false);
        let _ = ok(call(&mut world, "terrain.sand_wet_write", json!({})));

        let mut bare = World::new();
        let shade = ok(sand_shade(&mut bare, &json!({})));
        crate::contract::assert_result_named("terrain.sand_shade", &shade);
        assert_eq!(shade["kind"], "sand");
        assert_eq!(shade["wetness"], 0.0);
        assert!(bare.get_resource::<WetnessMask>().is_none());
        let _ = ok(call(&mut bare, "terrain.sand_shade", json!({})));

        let print = ok(sand_footprint(&mut bare, &json!({})));
        crate::contract::assert_result_named("terrain.sand_footprint", &print);
        assert_eq!(print["cell_x"], 0);
        assert_eq!(print["cell_z"], 0);
        let _ = ok(call(&mut bare, "terrain.sand_footprint", json!({})));
    }

    #[test]
    fn bad_shape_and_a_full_pool_answer_the_documented_codes() {
        let mut world = World::new();
        let _ = ok(sand_wet_step(&mut world, &json!({})));
        let step_err = err(sand_wet_step(&mut world, &json!({ "width": 4 })));
        assert_eq!(code(&step_err), "sand_wet_bad_params");
        crate::contract::assert_listed("terrain.sand_wet_step", "sand_wet_bad_params");
        assert_eq!(mask_of(&world).width, 32);

        let write_err = err(sand_wet_write(
            &mut world,
            &json!({ "wetness": [1.0], "last_wet_s": [0.0] }),
        ));
        assert_eq!(code(&write_err), "sand_wet_size");
        crate::contract::assert_listed("terrain.sand_wet_write", "sand_wet_size");
        assert_eq!(mask_of(&world).writer, WetnessWriter::Shore);

        let shade_err = err(sand_shade(&mut world, &json!({ "kind": "mud" })));
        assert_eq!(code(&shade_err), "sand_wet_bad_params");
        crate::contract::assert_listed("terrain.sand_shade", "sand_wet_bad_params");

        world.insert_resource(DecalPool::new(0));
        let pool_err = err(sand_footprint(&mut world, &json!({})));
        assert_eq!(code(&pool_err), "sand_footprint_no_pool");
        crate::contract::assert_listed("terrain.sand_footprint", "sand_footprint_no_pool");
    }
}
