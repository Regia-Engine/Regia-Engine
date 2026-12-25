// SPDX-License-Identifier: MPL-2.0
//! Moving-water wetness for agents: `terrain.wave_wet`, `terrain.wave_wet_set` and
//! `terrain.wave_wet_step` (book/agents/wave-wet.md, ADR-16544).

use regia_ecs::prelude::*;
use regia_terrain::sand_wet::{SandWetError, WetnessMask};
use regia_terrain::wave_wet::{WaveWetInput, WetStep, cover_depth, normal_y_from_slope_deg, step_wave_wet};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_f64, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

const WAVE_WET: &str = "terrain.wave_wet";
const WAVE_WET_SET: &str = "terrain.wave_wet_set";
const WAVE_WET_STEP: &str = "terrain.wave_wet_step";
const MAX_CELLS: u64 = 65_536;
const MAX_STEP_WORK: u64 = 4_000_000;
const MAX_POINTS: usize = 64;

fn bad_params(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "wave_wet_bad_params",
        message,
        "see book/agents/wave-wet.md for the moving-water wetness parameters",
    )
}

fn size_err(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "wave_wet_size",
        message,
        "width and rows are 1..=1024, their product is at most 65536, and depths matches the grid",
    )
}

fn map_err(err: SandWetError) -> RpcError {
    match err {
        SandWetError::Size => size_err("the wetness grid is empty, oversized, or its buffers do not match"),
        SandWetError::BadParams => bad_params("a wetness setting is non-finite or out of range"),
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

fn ranged(name: &str, value: f64, min: f32, max: f32) -> Result<f32, RpcError> {
    let narrowed = finite(name, value)?;
    if narrowed < min || narrowed > max {
        return Err(bad_params(format!("`{name}` must be within {min}..={max}")));
    }
    Ok(narrowed)
}

fn opt_ranged(params: &Value, name: &str, min: f32, max: f32) -> Result<Option<f32>, RpcError> {
    opt_f64(params, name)?
        .map(|value| ranged(name, value, min, max))
        .transpose()
}

/// `terrain.wave_wet`: read the render film, creating a dry beach when none is present.
pub(crate) fn wave_wet(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET, params, &[])?;
    if world.get_resource::<WetnessMask>().is_none() {
        world.insert_resource(WetnessMask::beach());
    }
    let points = points_of(params)?;
    let mask = world
        .get_resource::<WetnessMask>()
        .ok_or_else(|| bad_params("wave wetness mask is missing"))?;
    Ok(mask_json(mask, &points))
}

/// `terrain.wave_wet_set`: install or resize the film. `{}` creates the default dry beach.
pub(crate) fn wave_wet_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET_SET, params, &[])?;
    let width = opt_u64(params, "width")?;
    let rows = opt_u64(params, "rows")?;
    if width.is_some() != rows.is_some() {
        return Err(bad_params("pass width and rows together"));
    }
    let dry = opt_bool(params, "dry")?.unwrap_or(false);
    let mut mask = world
        .get_resource::<WetnessMask>()
        .cloned()
        .unwrap_or_else(WetnessMask::beach);
    if let (Some(width), Some(rows)) = (width, rows) {
        let width = side("width", width)?;
        let rows = side("rows", rows)?;
        let cells = u64::from(width) * u64::from(rows);
        if cells > MAX_CELLS {
            return Err(size_err("width * rows is at most 65536"));
        }
        let origin_x = opt_ranged(params, "origin_x", -1.0e6, 1.0e6)?.unwrap_or(mask.origin_x);
        let origin_z = opt_ranged(params, "origin_z", -1.0e6, 1.0e6)?.unwrap_or(mask.origin_z);
        let cell_m = opt_ranged(params, "cell_m", 0.01, 100.0)?.unwrap_or(mask.cell_m);
        mask = WetnessMask::try_new(origin_x, origin_z, cell_m, width, rows, mask.tau_s).map_err(map_err)?;
    } else {
        if let Some(origin_x) = opt_ranged(params, "origin_x", -1.0e6, 1.0e6)? {
            mask.origin_x = origin_x;
        }
        if let Some(origin_z) = opt_ranged(params, "origin_z", -1.0e6, 1.0e6)? {
            mask.origin_z = origin_z;
        }
        if let Some(cell_m) = opt_ranged(params, "cell_m", 0.01, 100.0)? {
            mask.cell_m = cell_m;
        }
        if dry {
            mask.wetness.fill(0.0);
            mask.reach.fill(0.0);
            mask.last_wet_s.fill(f32::NEG_INFINITY);
        }
    }
    let body = mask_json(&mask, &[]);
    world.insert_resource(mask);
    Ok(body)
}

/// `terrain.wave_wet_step`: advance the render film. `{}` steps one dry frame.
pub(crate) fn wave_wet_step(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET_STEP, params, &[])?;
    let frames = opt_u64(params, "frames")?.unwrap_or(1);
    if !(1..=4096).contains(&frames) {
        return Err(bad_params("`frames` must be within 1..=4096"));
    }
    let dt = opt_ranged(params, "dt", 0.0, 60.0)?.unwrap_or(1.0 / 60.0);
    let water_depth = opt_ranged(params, "water_depth", 0.0, 1000.0)?;
    let runup = opt_ranged(params, "runup", 0.0, 1000.0)?;
    let depths = opt_array(params, "depths")?;
    let sources = u8::from(water_depth.is_some()) + u8::from(runup.is_some()) + u8::from(depths.is_some());
    if sources > 1 {
        return Err(bad_params("pass only one of water_depth, depths and runup"));
    }
    let slope_deg = opt_ranged(params, "slope_deg", 0.0, 90.0)?;
    let normal_y = opt_ranged(params, "normal_y", 0.0, 1.0)?;
    if slope_deg.is_some() && normal_y.is_some() {
        return Err(bad_params("pass slope_deg or normal_y, not both"));
    }
    let rain = opt_ranged(params, "rain", 0.0, 1.0)?.unwrap_or(0.0);
    let occlusion = opt_ranged(params, "occlusion", 0.0, 1.0)?.unwrap_or(1.0);
    let weather = opt_ranged(params, "weather", 0.0, 1.0)?.unwrap_or(0.0);
    let soften_m = opt_ranged(params, "soften_m", 0.001, 100.0)?.unwrap_or(0.25);
    let open_water_y = opt_ranged(params, "open_water_y", -1.0e4, 1.0e4)?;
    let ground_y = opt_ranged(params, "ground_y", -1.0e4, 1.0e4)?;
    if open_water_y.is_some() != ground_y.is_some() {
        return Err(bad_params("pass open_water_y and ground_y together"));
    }

    let mut mask = world
        .get_resource::<WetnessMask>()
        .cloned()
        .unwrap_or_else(WetnessMask::beach);
    let n = mask.len();
    if n == 0 || frames.saturating_mul(n as u64) > MAX_STEP_WORK {
        return Err(bad_params("frames times texels exceeds 4000000"));
    }
    let mut depth = vec![0.0f32; n];
    if let Some(value) = water_depth {
        depth.fill(value);
    } else if let Some(values) = depths {
        if values.len() > MAX_CELLS as usize {
            return Err(size_err("depths holds at most 65536 samples"));
        }
        if values.len() != n {
            return Err(size_err("depths must match the wetness grid"));
        }
        for (slot, value) in depth.iter_mut().zip(values) {
            let Some(number) = value.as_f64() else {
                return Err(bad_params("`depths` must be an array of numbers"));
            };
            *slot = ranged("depths", number, 0.0, 1000.0)?;
        }
    } else if let Some(value) = runup {
        let cols = mask.width as usize;
        let seaward = (mask.depth / 2).max(1) as usize;
        for row in 0..seaward.min(mask.depth as usize) {
            for col in 0..cols {
                depth[row * cols + col] = value;
            }
        }
    }
    if let (Some(surface), Some(ground)) = (open_water_y, ground_y) {
        for value in &mut depth {
            *value = cover_depth(*value, ground, Some(surface));
        }
    }
    let flat = match (slope_deg, normal_y) {
        (Some(deg), None) => normal_y_from_slope_deg(deg),
        (None, Some(ny)) => ny,
        _ => 1.0,
    };
    let normals = vec![flat; n];
    let covered = vec![occlusion; n];
    let step = WetStep {
        dt_s: dt,
        rain,
        weather,
        soften_m,
    };
    for frame in 0..frames {
        step_wave_wet(
            &mut mask,
            &WaveWetInput {
                time_s: dt * (frame as f32 + 1.0),
                step,
                depth_m: Some(&depth),
                normal_y: Some(&normals),
                occlusion: Some(&covered),
            },
        )
        .map_err(map_err)?;
    }
    let wet_cells = mask.wetness.iter().filter(|value| **value > 0.0).count();
    let body = json!({
        "frames": frames,
        "dt": dt,
        "mean_wetness": mask.mean_wetness(),
        "wet_cells": wet_cells,
        "render_only": true,
        "writer": mask.writer.name(),
    });
    world.insert_resource(mask);
    Ok(body)
}

fn side(name: &str, value: u64) -> Result<u32, RpcError> {
    let width = u32::try_from(value).map_err(|_| size_err(format!("{name} does not fit")))?;
    if !(1..=1024).contains(&width) {
        return Err(size_err(format!("{name} must be within 1..=1024")));
    }
    Ok(width)
}

fn points_of(params: &Value) -> Result<Vec<(f32, f32)>, RpcError> {
    let Some(points) = opt_array(params, "points")? else {
        return Ok(Vec::new());
    };
    if points.len() > MAX_POINTS {
        return Err(size_err("points holds at most 64 samples"));
    }
    let mut out = Vec::with_capacity(points.len());
    for point in points {
        let Some(pair) = point.as_array() else {
            return Err(bad_params("each point is [x, z]"));
        };
        if pair.len() != 2 {
            return Err(bad_params("each point is [x, z]"));
        }
        let Some(x) = pair[0].as_f64() else {
            return Err(bad_params("each point is [x, z]"));
        };
        let Some(z) = pair[1].as_f64() else {
            return Err(bad_params("each point is [x, z]"));
        };
        out.push((finite("points", x)?, finite("points", z)?));
    }
    Ok(out)
}

fn mask_json(mask: &WetnessMask, points: &[(f32, f32)]) -> Value {
    let samples: Vec<Value> = points
        .iter()
        .map(|(x, z)| json!({ "x": x, "z": z, "wetness": mask.sample(*x, *z) }))
        .collect();
    json!({
        "width": mask.width,
        "rows": mask.depth,
        "cell_m": mask.cell_m,
        "origin_x": mask.origin_x,
        "origin_z": mask.origin_z,
        "mean_wetness": mask.mean_wetness(),
        "render_only": true,
        "writer": mask.writer.name(),
        "samples": samples,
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

    fn code(error: &RpcError) -> &str {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    fn mean_of(value: &Value) -> f64 {
        value["mean_wetness"].as_f64().unwrap_or(-1.0)
    }

    #[test]
    fn empty_calls_stay_inside_the_contract() {
        let mut world = World::new();
        let got = ok(wave_wet(&mut world, &json!({})));
        crate::contract::assert_result_named("terrain.wave_wet", &got);
        assert_eq!(got["render_only"], true);
        assert_eq!(got["width"], 32);
        assert_eq!(got["rows"], 16);
        assert_eq!(got["samples"].as_array().map(Vec::len), Some(0));
        let again = ok(call(&mut world, "terrain.wave_wet", json!({})));
        assert_eq!(again["mean_wetness"], 0.0);

        let set = ok(wave_wet_set(&mut World::new(), &json!({})));
        crate::contract::assert_result_named("terrain.wave_wet_set", &set);
        assert_eq!(set["mean_wetness"], 0.0);
        let _ = ok(call(&mut world, "terrain.wave_wet_set", json!({})));

        let stepped = ok(wave_wet_step(&mut world, &json!({})));
        crate::contract::assert_result_named("terrain.wave_wet_step", &stepped);
        assert_eq!(stepped["frames"], 1);
        assert_eq!(mean_of(&stepped), 0.0);
        let _ = ok(call(&mut world, "terrain.wave_wet_step", json!({})));
    }

    #[test]
    fn runup_wets_and_a_query_reads_points() {
        let mut world = World::new();
        let _ = ok(wave_wet_set(&mut world, &json!({})));
        let stepped = ok(wave_wet_step(
            &mut world,
            &json!({ "runup": 2.0, "frames": 1, "dt": 0.05 }),
        ));
        assert!(mean_of(&stepped) > 0.2, "{}", mean_of(&stepped));
        let read = ok(wave_wet(
            &mut world,
            &json!({ "points": [[0.1, 0.1], [0.1, 3.5]] }),
        ));
        let samples = read["samples"].as_array().expect("samples");
        assert!(samples[0]["wetness"].as_f64().unwrap_or(0.0) > 0.5);
        assert_eq!(samples[1]["wetness"].as_f64().unwrap_or(1.0), 0.0);
        let _ = ok(call(
            &mut world,
            "terrain.wave_wet",
            json!({ "points": [[0.1, 0.1]] }),
        ));
    }

    #[test]
    fn a_slope_dries_faster_than_flat_ground() {
        let dry = |slope: Option<f64>, normal: Option<f64>| {
            let mut world = World::new();
            let _ = ok(wave_wet_set(&mut world, &json!({ "width": 4, "rows": 2 })));
            let _ = ok(wave_wet_step(
                &mut world,
                &json!({ "water_depth": 2.0, "frames": 1, "dt": 1.0 }),
            ));
            let mut params = json!({ "frames": 25, "dt": 1.0 });
            if let Some(slope) = slope {
                params["slope_deg"] = json!(slope);
            }
            if let Some(normal) = normal {
                params["normal_y"] = json!(normal);
            }
            mean_of(&ok(wave_wet_step(&mut world, &params)))
        };
        let sloped = dry(Some(30.0), None);
        let flat = dry(None, Some(1.0));
        assert!(sloped < flat, "slope {sloped} flat {flat}");
    }

    #[test]
    fn rain_under_a_roof_stays_dry_and_open_rain_wets() {
        let mut roof = World::new();
        let _ = ok(wave_wet_set(&mut roof, &json!({ "dry": true })));
        let dry = ok(wave_wet_step(
            &mut roof,
            &json!({ "rain": 1.0, "occlusion": 0.0, "frames": 8, "dt": 1.0 }),
        ));
        assert_eq!(mean_of(&dry), 0.0);
        let mut open = World::new();
        let _ = ok(wave_wet_set(&mut open, &json!({})));
        let wet = ok(wave_wet_step(
            &mut open,
            &json!({ "rain": 1.0, "occlusion": 1.0, "frames": 8, "dt": 1.0 }),
        ));
        assert!(mean_of(&wet) > 0.5, "{}", mean_of(&wet));
    }

    #[test]
    fn bad_shape_answers_the_documented_codes() {
        let mut world = World::new();
        let shape = err(wave_wet_step(
            &mut world,
            &json!({ "water_depth": 1.0, "runup": 1.0 }),
        ));
        assert_eq!(code(&shape), "wave_wet_bad_params");
        crate::contract::assert_listed("terrain.wave_wet_step", "wave_wet_bad_params");
        let both = err(wave_wet_step(
            &mut world,
            &json!({ "slope_deg": 30.0, "normal_y": 1.0 }),
        ));
        assert_eq!(code(&both), "wave_wet_bad_params");
        let wide = err(wave_wet_set(&mut world, &json!({ "width": 4 })));
        assert_eq!(code(&wide), "wave_wet_bad_params");
        let huge = err(wave_wet_set(&mut world, &json!({ "width": 1024, "rows": 1024 })));
        assert_eq!(code(&huge), "wave_wet_size");
        crate::contract::assert_listed("terrain.wave_wet_set", "wave_wet_size");
        let _ = ok(wave_wet_set(&mut world, &json!({ "width": 2, "rows": 2 })));
        let short = err(wave_wet_step(&mut world, &json!({ "depths": [1.0] })));
        assert_eq!(code(&short), "wave_wet_size");
        let low = err(wave_wet_step(&mut world, &json!({ "frames": 0 })));
        assert_eq!(code(&low), "wave_wet_bad_params");
    }
}
