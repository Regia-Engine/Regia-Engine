// SPDX-License-Identifier: MPL-2.0
//! Moving-water wetness for agents: `terrain.wave_wet`, `terrain.wave_wet_set` and
//! `terrain.wave_wet_step` (book/agents/wave-wet.md, ADR-16544, ADR-16959).

use regia_ecs::prelude::*;
use regia_terrain::sand_wet::{SandWetError, WetnessMask};
use regia_terrain::wave_wet::{WaveWetInput, WetStep, cover_depth, normal_y_from_slope_deg, step_wave_wet};
use regia_terrain::wave_wet_live::{
    WINDOW_CELL_M, WINDOW_CELLS, WaveWetLive, WaveWetMode, WaveWetState, WetMaterial, WetMaterialTable,
    WetRates,
};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_f64, opt_object, opt_str, opt_u64};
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

fn driver_state(world: &World) -> WaveWetState {
    world
        .get_resource::<WaveWetLive>()
        .map_or(WaveWetState::Manual, WaveWetLive::state)
}

/// The material table with the entries of `rates` set, or an error that names the first bad one.
fn table_with(
    table: WetMaterialTable,
    rates: &serde_json::Map<String, Value>,
) -> Result<WetMaterialTable, RpcError> {
    let mut table = table;
    for (name, entry) in rates {
        let Some(material) = WetMaterial::from_name(name) else {
            return Err(bad_params(format!(
                "`rates.{name}` is not a material: use sand, rock, soil or other"
            )));
        };
        let Some(entry) = entry.as_object() else {
            return Err(bad_params(format!("`rates.{name}` must be an object")));
        };
        let mut rates = table.get(material);
        for (key, value) in entry {
            let field = format!("rates.{name}.{key}");
            let Some(value) = value.as_f64() else {
                return Err(bad_params(format!("`{field}` must be a number")));
            };
            match key.as_str() {
                "evaporation_per_s" => {
                    rates.evaporation_per_s = ranged(&field, value, 0.0, WetRates::MAX_PER_S)?;
                }
                "drainage_per_s" => rates.drainage_per_s = ranged(&field, value, 0.0, WetRates::MAX_PER_S)?,
                "runoff" => rates.runoff = ranged(&field, value, 0.0, WetRates::MAX_RUNOFF)?,
                _ => {
                    return Err(bad_params(format!(
                        "`{field}` is unknown: use evaporation_per_s, drainage_per_s or runoff"
                    )));
                }
            }
        }
        if !table.set(material, rates) {
            return Err(bad_params(format!("`rates.{name}` is out of range")));
        }
    }
    Ok(table)
}

/// The driver's part of the answer: who steps the film, its window and the drying rates.
fn driver_json(world: &World) -> Value {
    let live = world.get_resource::<WaveWetLive>();
    let state = driver_state(world);
    let table = world
        .get_resource::<WetMaterialTable>()
        .copied()
        .unwrap_or_default();
    let rates: serde_json::Map<String, Value> = WetMaterial::ALL
        .into_iter()
        .map(|material| {
            let rates = table.get(material);
            (
                material.name().to_owned(),
                json!({
                    "evaporation_per_s": rates.evaporation_per_s,
                    "drainage_per_s": rates.drainage_per_s,
                    "runoff": rates.runoff,
                }),
            )
        })
        .collect();
    let window = live.filter(|_| state == WaveWetState::Live).map(|live| {
        let origin = live.window().origin();
        json!({
            "origin_x": origin[0],
            "origin_z": origin[1],
            "cells": WINDOW_CELLS,
            "cell_m": WINDOW_CELL_M,
            "wet": live.window().any_wet(),
            "steps": live.steps(),
            "step_us": live.step_us(),
        })
    });
    json!({
        "mode": live.map_or(WaveWetMode::Manual, |live| live.mode).name(),
        "state": state.name(),
        "window": window,
        "rates": rates,
    })
}

/// `terrain.wave_wet`: read the render film, creating a dry beach when none is present.
#[doc(hidden)]
pub fn wave_wet(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET, params, &[])?;
    if world.get_resource::<WetnessMask>().is_none() {
        world.insert_resource(WetnessMask::beach());
    }
    let points = points_of(params)?;
    let mask = world
        .get_resource::<WetnessMask>()
        .ok_or_else(|| bad_params("wave wetness mask is missing"))?;
    Ok(mask_json(world, mask, &points))
}

/// `terrain.wave_wet_set`: install or resize the film. `{}` creates the default dry beach.
#[doc(hidden)]
pub fn wave_wet_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET_SET, params, &[])?;
    let width = opt_u64(params, "width")?;
    let rows = opt_u64(params, "rows")?;
    if width.is_some() != rows.is_some() {
        return Err(bad_params("pass width and rows together"));
    }
    let dry = opt_bool(params, "dry")?.unwrap_or(false);
    let mode = opt_str(params, "driver")?
        .map(|name| WaveWetMode::from_name(name).ok_or_else(|| bad_params("`driver` is auto, manual or off")))
        .transpose()?;
    let table = opt_object(params, "rates")?
        .map(|rates| {
            let table = world.get_resource::<WetMaterialTable>().copied();
            table_with(table.unwrap_or_default(), rates)
        })
        .transpose()?;
    if (mode.is_some() || table.is_some()) && world.get_resource::<WaveWetLive>().is_none() {
        return Err(bad_params("`driver` and `rates` need a running world with water"));
    }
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
    if let (Some(mode), Some(mut live)) = (mode, world.get_resource_mut::<WaveWetLive>()) {
        live.mode = mode;
    }
    if let Some(table) = table {
        world.insert_resource(table);
    }
    let body = mask_json(world, &mask, &[]);
    world.insert_resource(mask);
    Ok(body)
}

/// `terrain.wave_wet_step`: advance the render film. `{}` steps one dry frame. Refused unless the
/// film waits for calls: the game steps the live film itself.
#[doc(hidden)]
pub fn wave_wet_step(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(WAVE_WET_STEP, params, &[])?;
    let state = driver_state(world);
    if state != WaveWetState::Manual {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "wave_wet_live",
            format!("the wave film is {}, so a call cannot step it", state.name()),
            "call terrain.wave_wet_set { \"driver\": \"manual\" } first; see book/agents/wave-wet.md",
        ));
    }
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

fn mask_json(world: &World, mask: &WetnessMask, points: &[(f32, f32)]) -> Value {
    let live = world
        .get_resource::<WaveWetLive>()
        .filter(|live| live.state() == WaveWetState::Live);
    let samples: Vec<Value> = points
        .iter()
        .map(|(x, z)| {
            let wetness = live.map_or_else(|| mask.sample(*x, *z), |live| live.sample(*x, *z));
            json!({ "x": x, "z": z, "wetness": wetness })
        })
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
        "driver": driver_json(world),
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

    /// A world whose film is live: water plugin, beach terrain, shore strip.
    fn live_beach() -> regia_app::App {
        use regia_terrain::water_body::{SwashConfig, SwashSettings, WaterPlugin};
        let heights = (0..65 * 65).map(|i| ((i / 65) as f32 - 32.0) * 0.1).collect();
        let map = ok(regia_terrain::TerrainMap::from_heights(
            65, 65, heights, 64.0, 20.0, -10.0,
        ));
        let terrain = ok(regia_terrain::Terrain::new(
            &map.to_heightfield(),
            64.0,
            20.0,
            -10.0,
            regia_terrain::CdlodConfig::default(),
            3,
            regia_terrain::TerrainLayers::default(),
        ));
        let mut app = regia_app::App::new();
        regia_app::enable_fixed_step(&mut app, 60.0);
        app.add_plugins(WaterPlugin);
        app.insert_resource(SwashSettings {
            enabled: true,
            config: SwashConfig {
                strip_size: [16.0, 16.0],
                cell_size: 0.5,
                ..Default::default()
            },
            generation: 1,
            ..Default::default()
        });
        app.world_mut().spawn(terrain);
        for _ in 0..8 {
            app.update();
        }
        app
    }

    #[test]
    fn a_live_film_reports_its_window_and_refuses_steps() {
        let mut app = live_beach();
        let world = app.world_mut();
        let read = ok(wave_wet(world, &json!({ "points": [[0.0, -4.0], [0.0, 6.0]] })));
        crate::contract::assert_result_named("terrain.wave_wet", &read);
        assert_eq!(read["driver"]["state"], "live");
        assert_eq!(read["driver"]["window"]["cells"], 256);
        assert!(read["driver"]["window"]["step_us"].as_f64().unwrap_or(0.0) > 0.0);
        assert!(
            read["samples"][0]["wetness"].as_f64().unwrap_or(0.0) > 0.5,
            "{read}"
        );
        assert_eq!(read["samples"][1]["wetness"], 0.0);

        let refused = err(wave_wet_step(world, &json!({})));
        assert_eq!(code(&refused), "wave_wet_live");
        crate::contract::assert_listed("terrain.wave_wet_step", "wave_wet_live");

        let off = ok(wave_wet_set(world, &json!({ "driver": "off" })));
        assert_eq!(off["driver"]["state"], "off");
        assert!(off["driver"]["window"].is_null());
        assert_eq!(code(&err(wave_wet_step(world, &json!({})))), "wave_wet_live");

        let manual = ok(wave_wet_set(world, &json!({ "driver": "manual" })));
        assert_eq!(manual["driver"]["state"], "manual");
        let _ = ok(wave_wet_step(world, &json!({})));
    }

    #[test]
    fn rates_are_set_per_material_or_not_at_all() {
        let mut app = live_beach();
        let world = app.world_mut();
        let set = ok(wave_wet_set(
            world,
            &json!({ "rates": { "sand": { "evaporation_per_s": 0.5, "drainage_per_s": 0.25 }, "soil": { "runoff": 1.5 } } }),
        ));
        assert_eq!(set["driver"]["rates"]["sand"]["evaporation_per_s"], 0.5);
        assert_eq!(set["driver"]["rates"]["sand"]["drainage_per_s"], 0.25);
        assert_eq!(set["driver"]["rates"]["sand"]["runoff"], 4.0, "kept");
        assert_eq!(set["driver"]["rates"]["soil"]["runoff"], 1.5);
        let before = *world.resource::<WetMaterialTable>();
        for bad in [
            json!({ "rates": { "sand": { "runoff": 2.0 }, "lava": {} } }),
            json!({ "rates": { "sand": { "runoff": 2.0 }, "rock": { "evaporation_per_s": 11.0 } } }),
            json!({ "rates": { "sand": { "speed": 1.0 } } }),
            json!({ "rates": { "sand": 1.0 } }),
            json!({ "driver": "live" }),
        ] {
            assert_eq!(
                code(&err(wave_wet_set(world, &bad))),
                "wave_wet_bad_params",
                "{bad}"
            );
        }
        assert_eq!(*world.resource::<WetMaterialTable>(), before);
        // Without water there is no driver to talk to.
        let alone = err(wave_wet_set(&mut World::new(), &json!({ "driver": "auto" })));
        assert_eq!(code(&alone), "wave_wet_bad_params");
    }
}
