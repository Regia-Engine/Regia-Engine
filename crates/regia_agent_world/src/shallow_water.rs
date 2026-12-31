// SPDX-License-Identifier: MPL-2.0
//! Shallow water around the camera on the agent protocol (ADR-16945, ADR-17028,
//! `book/agents/water-shallow.md`).
//!
//! `water.shallow_state` reports the switch, the window, who owns the shore, the volume budget, the counters and
//! what the last frame drew.
//! `water.shallow_set` changes the switch, the settings and the coupling to the world. `water.shallow_source` adds
//! or removes rain, a spring or a drain. The water is visual and local to one machine; no simulation reads it.
//!
//! Error codes: `water_shallow_bad_params`, `water_shallow_no_plugin`, `water_shallow_no_source` and
//! `water_shallow_readback`. Explicit baking also reports `water_shallow_no_sediment`,
//! `water_shallow_no_terrain` and `water_shallow_bake`.

use regia_app::prelude::*;
use regia_terrain::shallow_water::{
    DRY_DEPTH, MAX_SEDIMENT_OFFSET, SedimentLayer, ShallowBorder, ShallowBudget, ShallowCoupling,
    ShallowDrawStats, ShallowSoakLayer, ShallowSourceKind, ShallowSurface, ShallowWaterConfig,
    ShallowWaterGpu, ShallowWaterSettings, ShallowWaterState, shore_owner,
};
use regia_terrain::{SwashSettings, Terrain, TerrainEditLayers, TerrainEdits, TerrainStrokeLog, WaterState};
use serde_json::{Map, Value, json};

use crate::protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND, RpcError};

const GUIDE: &str = "see book/agents/water-shallow.md";

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, "water_shallow_bad_params", message, GUIDE)
}

fn no_plugin() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "water_shallow_no_plugin",
        "this app has no shallow water",
        "add regia_terrain::WaterPlugin or regia_terrain::shallow_water::ShallowWaterPlugin",
    )
}

/// The value as a finite `f32`. A value past the range of `f32` becomes infinite and is refused.
fn number(value: &Value, name: &str) -> Result<f32, RpcError> {
    value
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad(format!("`{name}` must be a finite number")))
}

fn optional<T>(
    params: &Value,
    name: &str,
    read: impl Fn(&Value, &str) -> Result<T, RpcError>,
) -> Result<Option<T>, RpcError> {
    params.get(name).map(|value| read(value, name)).transpose()
}

fn boolean(value: &Value, name: &str) -> Result<bool, RpcError> {
    value
        .as_bool()
        .ok_or_else(|| bad(format!("`{name}` must be a boolean")))
}

fn integer(value: &Value, name: &str) -> Result<u32, RpcError> {
    value
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| bad(format!("`{name}` must be a whole number, zero or more")))
}

fn border(value: &Value) -> Result<ShallowBorder, RpcError> {
    match value.as_str() {
        Some("closed") => Ok(ShallowBorder::Closed),
        Some("open") => Ok(ShallowBorder::Open),
        Some(_) => Err(bad(
            "a border is \"closed\", \"open\" or the world height of the water outside",
        )),
        None => number(value, "borders").map(ShallowBorder::Level),
    }
}

fn borders(value: &Value, _name: &str) -> Result<[ShallowBorder; 4], RpcError> {
    let sides = value
        .as_array()
        .ok_or_else(|| bad("`borders` must be a list of 4 sides"))?;
    let [x0, x1, z0, z1] = sides.as_slice() else {
        return Err(bad("`borders` must have 4 sides: -X, +X, -Z, +Z"));
    };
    Ok([border(x0)?, border(x1)?, border(z0)?, border(z1)?])
}

fn center(value: &Value, name: &str) -> Result<[f32; 2], RpcError> {
    match value.as_array().map(Vec::as_slice) {
        Some([x, z]) => Ok([number(x, name)?, number(z, name)?]),
        _ => Err(bad(format!("`{name}` must be [x, z]"))),
    }
}

fn sides(value: &Value) -> Result<[bool; 4], RpcError> {
    match value.as_array().map(Vec::as_slice) {
        Some([x0, x1, z0, z1]) => {
            let side = |value| boolean(value, "coupling.sea_sides");
            Ok([side(x0)?, side(x1)?, side(z0)?, side(z1)?])
        }
        _ => Err(bad("`coupling.sea_sides` must have 4 sides: -X, +X, -Z, +Z")),
    }
}

fn soak_layers(value: &Value) -> Result<Vec<ShallowSoakLayer>, RpcError> {
    let layers = value
        .as_object()
        .ok_or_else(|| bad("`coupling.soak_layers` must map a terrain layer to its rate"))?;
    layers
        .iter()
        .map(|(layer, rate)| {
            Ok(ShallowSoakLayer {
                layer: layer.clone(),
                rate: number(rate, "coupling.soak_layers")?,
            })
        })
        .collect()
}

/// Changes the fields of `coupling` that `value` names. A field that does not exist is refused, so a typing
/// mistake cannot pass as a switch that does nothing.
fn set_coupling(coupling: &mut ShallowCoupling, value: &Value) -> Result<(), RpcError> {
    let fields = value
        .as_object()
        .ok_or_else(|| bad("`coupling` must be an object"))?;
    for (field, value) in fields {
        let name = format!("coupling.{field}");
        match field.as_str() {
            "ground" => coupling.ground = boolean(value, &name)?,
            "sea" => coupling.sea = boolean(value, &name)?,
            "sea_sides" => coupling.sea_sides = sides(value)?,
            "sea_level" if value.is_null() => coupling.sea_level = None,
            "sea_level" => coupling.sea_level = Some(number(value, &name)?),
            "strip_cells" => coupling.strip_cells = integer(value, &name)?,
            "soak" => coupling.soak = boolean(value, &name)?,
            "soak_rate" => coupling.soak_rate = number(value, &name)?,
            "soak_layers" => coupling.soak_layers = soak_layers(value)?,
            "own_shore" => coupling.own_shore = boolean(value, &name)?,
            "query" => coupling.query = boolean(value, &name)?,
            "wetness" => coupling.wetness = boolean(value, &name)?,
            "sand_angle" => coupling.sand_angle = boolean(value, &name)?,
            "bodies" => coupling.bodies = boolean(value, &name)?,
            _ => return Err(bad(format!("there is no `{name}`"))),
        }
    }
    Ok(())
}

fn config_json(config: &ShallowWaterConfig) -> Value {
    let borders = config.borders.map(|border| match border {
        ShallowBorder::Closed => json!("closed"),
        ShallowBorder::Open => json!("open"),
        ShallowBorder::Level(level) => json!(level),
    });
    json!({
        "size": config.size,
        "cell_size": config.cell_size,
        "manning": config.manning,
        "max_substeps": config.max_substeps,
        "borders": borders,
        "rest_level": config.rest_level,
        "sources": config.sources,
        "coupling": coupling_json(&config.coupling),
        "sediment": config.sediment,
    })
}

/// The coupling in the shape that `water.shallow_set` takes.
fn coupling_json(coupling: &ShallowCoupling) -> Value {
    let layers: Map<String, Value> = coupling
        .soak_layers
        .iter()
        .map(|entry| (entry.layer.clone(), json!(entry.rate)))
        .collect();
    json!({
        "ground": coupling.ground,
        "sea": coupling.sea,
        "sea_sides": coupling.sea_sides,
        "sea_level": coupling.sea_level,
        "strip_cells": coupling.strip_cells,
        "soak": coupling.soak,
        "soak_rate": coupling.soak_rate,
        "soak_layers": layers,
        "own_shore": coupling.own_shore,
        "query": coupling.query,
        "wetness": coupling.wetness,
        "sand_angle": coupling.sand_angle,
        "bodies": coupling.bodies,
    })
}

fn settings_json(settings: &ShallowWaterSettings) -> Value {
    json!({ "enabled": settings.enabled, "config": config_json(&settings.config) })
}

fn settings(world: &World) -> Result<ShallowWaterSettings, RpcError> {
    world
        .get_resource::<ShallowWaterSettings>()
        .cloned()
        .ok_or_else(no_plugin)
}

/// Stores checked settings. Unchanged settings are not written, so change detection stays quiet.
fn apply(world: &mut World, settings: ShallowWaterSettings) -> Result<(), RpcError> {
    settings
        .config
        .validate()
        .map_err(|error| bad(error.to_string()))?;
    world
        .get_resource_mut::<ShallowWaterSettings>()
        .ok_or_else(no_plugin)?
        .set_if_neq(settings);
    Ok(())
}

/// `water.shallow_state { readback?, point? }`: the switch, the window, the owners of the shore, the counters, the
/// memory and the drawing.
///
/// `readback` reads the volume, the wet cells and the budget from the GPU, and `point` also the water at world
/// `[x, z]`. Both stall the frame.
#[doc(hidden)]
pub fn state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let point = optional(params, "point", center)?;
    let readback = optional(params, "readback", boolean)?.unwrap_or(false) || point.is_some();
    let Some(settings) = world.get_resource::<ShallowWaterSettings>().cloned() else {
        return Ok(json!({ "plugin": false, "enabled": false, "deterministic_sim_path": false }));
    };
    let mut water = Value::Null;
    if readback
        && let Some(mut state) = world.get_resource_mut::<ShallowWaterState>()
        && let Some(gpu) = state.bypass_change_detection().gpu_mut()
    {
        water = measure(gpu, point)?;
    }
    let swash = world
        .get_resource::<SwashSettings>()
        .filter(|swash| swash.enabled)
        .map(|swash| &swash.config);
    let state = world.get_resource::<ShallowWaterState>();
    let shallow_area = state.and_then(ShallowWaterState::owned_area);
    if let (Some([x, z]), Some(at)) = (point, water["point"].as_object_mut()) {
        at.insert("owner".into(), json!(shore_owner(x, z, shallow_area, swash)));
    }
    let swash_area = swash.map(|strip| {
        let (axis_x, axis_z) = strip.strip_axes();
        let [half_x, half_z] = strip.strip_size.map(|side| 0.5 * side);
        [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]].map(|[x, z]: [f32; 2]| {
            let (x, z) = (x * half_x, z * half_z);
            [
                strip.origin[0] + x * axis_x[0] + z * axis_z[0],
                strip.origin[1] + x * axis_x[1] + z * axis_z[1],
            ]
        })
    });
    let gpu = state.and_then(ShallowWaterState::gpu);
    let sediment = if readback {
        water["sediment"].clone()
    } else {
        gpu.and_then(ShallowWaterGpu::sediment_copy)
            .map_or(Value::Null, sediment_json)
    };
    let window = gpu.map(ShallowWaterGpu::window);
    let stats = gpu.map(ShallowWaterGpu::stats);
    let status = serde_json::to_value(state.map(ShallowWaterState::status)).unwrap_or(Value::Null);
    let drawing = world
        .get_resource::<WaterState>()
        .and_then(|water| water.renderer.shallow_draw_stats())
        .map(|drawn| drawing_json(&drawn));
    Ok(json!({
        "plugin": true,
        "enabled": settings.enabled,
        "status": status["status"],
        "reason": status["reason"],
        "deterministic_sim_path": false,
        "config": config_json(&settings.config),
        "window": window.map(|window| json!({
            "origin": window.origin,
            "bounds": window.world_bounds(),
            "datum": window.datum,
        })),
        "cells": window.map_or(0, |window| u64::from(window.size) * u64::from(window.size)),
        "substeps": stats.map_or(0, |stats| stats.substeps),
        "substep_seconds": stats.map_or(0.0, |stats| stats.dt),
        "max_depth": stats.map_or(0.0, |stats| stats.max_depth),
        "limit_hits": {
            "capped_frames": stats.map_or(0, |stats| stats.capped_frames),
            "limited_faces": stats.map_or(0, |stats| stats.limited_faces),
        },
        "volume_m3": water["volume_m3"],
        "wet_cells": water["wet_cells"],
        "owners": { "shallow": shallow_area, "swash": swash_area },
        "edited_cells": stats.map_or(0, |stats| stats.edited_cells),
        "soaked_m3": water["budget"]["soaked"],
        "budget": water["budget"],
        "sediment": sediment,
        "point": water["point"],
        "gpu_bytes": state.map_or(0, ShallowWaterState::gpu_bytes),
        "drawing": drawing,
    }))
}

/// What the last frame drew of the window.
fn drawing_json(drawn: &ShallowDrawStats) -> Value {
    json!({
        "drawn_cells": drawn.drawn_cells,
        "triangles": drawn.triangles,
        "pipelines": drawn.pipelines,
        "gpu_bytes": drawn.gpu_bytes,
        "gpu_ms": drawn.gpu_ms,
        "gpu_ms_pixels": drawn.gpu_ms_pixels,
    })
}

/// Volume, wet cells and budget of the running window, and the water at `point`.
fn measure(gpu: &mut ShallowWaterGpu, point: Option<[f32; 2]>) -> Result<Value, RpcError> {
    let read = gpu.readback().map_err(|error| {
        RpcError::new(
            INTERNAL_ERROR,
            "water_shallow_readback",
            format!("reading the water back failed: {error}"),
            "see logs.read for details",
        )
    })?;
    let sediment = read_sediment(gpu)?;
    let budget = budget_json(&read.budget);
    let surface = ShallowSurface {
        window: gpu.window(),
        cells: read.cells,
        tick: 0,
    };
    let wet = surface.cells.iter().filter(|cell| cell[1] > DRY_DEPTH).count();
    let point = point.map(|[x, z]| {
        let height = surface.surface_at(x, z).map(|water| water.height);
        let depth = surface.depth_at(x, z);
        let cell = sediment
            .as_ref()
            .and_then(|layer| layer.cells().get(surface.cell_at(x, z)?));
        json!({
            "depth": depth, "height": height,
            "suspended_m": cell.map(|c| c.suspended),
            "offset_m": cell.map(|c| c.offset),
            "optical_load": cell.zip(depth).map(|(c,d)| gpu.config().sediment.optical_load(c.suspended, d)),
        })
    });
    Ok(
        json!({ "volume_m3": surface.volume(), "wet_cells": wet, "budget": budget, "point": point,
        "sediment": sediment.as_ref().map(sediment_json) }),
    )
}

fn read_sediment(gpu: &ShallowWaterGpu) -> Result<Option<SedimentLayer>, RpcError> {
    gpu.read_sediment().map_err(|error| {
        RpcError::new(
            INTERNAL_ERROR,
            "water_shallow_readback",
            format!("reading sediment failed: {error}"),
            GUIDE,
        )
    })
}

fn sediment_json(layer: &SedimentLayer) -> Value {
    let b = layer.budget();
    json!({
        "suspended": b.suspended, "dropped": b.dropped, "removed": b.removed,
        "exported": b.exported, "error": b.error()
    })
}

fn budget_json(budget: &ShallowBudget) -> Value {
    json!({
        "start": budget.start,
        "stored": budget.stored,
        "sources": budget.sources,
        "borders": budget.borders,
        "sea": budget.sea,
        "soaked": budget.soaked,
        "moved": budget.moved,
        "error": budget.error(),
    })
}

/// `water.shallow_set { enabled?, size?, cell_size?, manning?, max_substeps?, borders?, rest_level?, coupling?, sediment? }`.
///
/// Everything is checked first, so a refused call changes nothing.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let before = settings(world)?;
    let mut after = before.clone();
    let config = &mut after.config;
    config.size = optional(params, "size", integer)?.unwrap_or(config.size);
    config.cell_size = optional(params, "cell_size", number)?.unwrap_or(config.cell_size);
    config.manning = optional(params, "manning", number)?.unwrap_or(config.manning);
    config.max_substeps = optional(params, "max_substeps", integer)?.unwrap_or(config.max_substeps);
    config.borders = optional(params, "borders", borders)?.unwrap_or(config.borders);
    match params.get("rest_level") {
        None => {}
        Some(Value::Null) => config.rest_level = None,
        Some(level) => config.rest_level = Some(number(level, "rest_level")?),
    }
    if let Some(coupling) = params.get("coupling") {
        set_coupling(&mut config.coupling, coupling)?;
    }
    if let Some(sediment) = params.get("sediment") {
        let fields = sediment
            .as_object()
            .ok_or_else(|| bad("sediment must be an object"))?;
        let mut merged = json!(config.sediment);
        for (name, value) in fields {
            merged[name.as_str()] = value.clone();
        }
        config.sediment = serde_json::from_value(merged)
            .map_err(|error| bad(format!("invalid sediment settings: {error}")))?;
    }
    after.enabled = optional(params, "enabled", boolean)?.unwrap_or(after.enabled);
    let reply = json!({ "before": settings_json(&before), "after": settings_json(&after) });
    apply(world, after)?;
    Ok(reply)
}

fn bake_error(message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, "water_shallow_bake", message, GUIDE)
}

/// Project the visible offsets onto the sampled terrain and publish a single undo entry.
fn bake_layer(world: &mut World, entity: Entity, layer: &SedimentLayer, cap: f32) -> Result<usize, RpcError> {
    let mut query = world.query::<(
        &mut Terrain,
        Option<&mut TerrainEdits>,
        Option<&mut TerrainEditLayers>,
    )>();
    let (mut terrain, mut edits, mut layers) = query
        .get_mut(world, entity)
        .map_err(|_| bake_error("terrain unavailable"))?;
    // Change detection drives bed resampling. Publish it after the stroke has survived composition.
    let mut fresh = TerrainEdits::default();
    let target = edits.as_mut().map_or(&mut fresh, |e| e.bypass_change_detection());
    let bed = terrain.bypass_change_detection();
    let result = match &mut layers {
        Some(layers) => layer
            .bake_layered(bed, target, layers.bypass_change_detection(), cap)
            .map(|stroke| stroke.map(|(undo, layer)| (undo, Some(layer)))),
        None => layer
            .bake(bed, target, cap)
            .map(|stroke| stroke.map(|undo| (undo, None))),
    };
    let Some((stroke, layered)) = result.map_err(|e| bake_error(e.to_string()))? else {
        return Ok(0);
    };
    terrain.set_changed();
    if let Some(mut layers) = layers {
        layers.set_changed();
    }
    if let Some(mut edits) = edits {
        edits.set_changed();
    } else {
        world.entity_mut(entity).insert(fresh);
    }
    let changed = stroke.len();
    if let Some(layer) = layered {
        world
            .get_resource_or_insert_with::<regia_terrain::TerrainEditLayerLog>(Default::default)
            .push(regia_terrain::EditLayerLogEntry::Stroke {
                entity,
                stroke,
                layer,
            });
    } else {
        world
            .get_resource_or_insert_with::<TerrainStrokeLog>(Default::default)
            .push(entity, stroke);
    }
    Ok(changed)
}

/// `water.shallow_sediment_bake { cap_m }` consumes the offset after an undoable edit.
#[doc(hidden)]
pub fn sediment_bake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let cap = optional(params, "cap_m", number)?
        .filter(|v| *v > 0.0 && *v <= MAX_SEDIMENT_OFFSET)
        .ok_or_else(|| bad("cap_m must be greater than zero and at most 0.1 m"))?;
    let settings = settings(world)?;
    let no_layer = || {
        RpcError::new(
            NOT_FOUND,
            "water_shallow_no_sediment",
            "no live sediment layer matches the settings",
            GUIDE,
        )
    };
    let state = world.get_resource::<ShallowWaterState>().ok_or_else(no_plugin)?;
    let gpu = state
        .gpu()
        .filter(|g| settings.enabled && settings.config.sediment.enabled && g.config() == &settings.config)
        .ok_or_else(no_layer)?;
    let entity = state
        .terrain_entity()
        .filter(|e| world.get::<Terrain>(*e).is_some())
        .ok_or_else(|| {
            RpcError::new(
                NOT_FOUND,
                "water_shallow_no_terrain",
                "the window has no terrain",
                GUIDE,
            )
        })?;
    let layer = read_sediment(gpu)?.ok_or_else(no_layer)?;
    let changed = bake_layer(world, entity, &layer, cap)?;
    if changed > 0
        && let Some(mut state) = world.get_resource_mut::<ShallowWaterState>()
        && let Some(gpu) = state.gpu_mut()
    {
        gpu.clear_sediment();
    }
    Ok(json!({"entity":entity.to_bits(), "cap_m":cap, "changed":changed, "undoable":changed>0}))
}

/// `water.shallow_source { kind, rate, center?, radius? }` adds a source; `{ remove }` takes one away.
#[doc(hidden)]
pub fn source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut settings = settings(world)?;
    if let Some(id) = optional(params, "remove", integer)? {
        if ["kind", "rate", "center", "radius"]
            .iter()
            .any(|name| params.get(name).is_some())
        {
            return Err(bad("pass either `remove` or a new source, not both"));
        }
        if !settings.config.remove_source(id) {
            return Err(RpcError::new(
                NOT_FOUND,
                "water_shallow_no_source",
                format!("there is no source {id}"),
                "water.shallow_state lists the sources",
            ));
        }
        let reply = json!({ "removed": id, "sources": settings.config.sources });
        apply(world, settings)?;
        return Ok(reply);
    }
    let unknown = || bad("`kind` must be \"rain\", \"spring\" or \"drain\"");
    let kind = match crate::params::opt_str(params, "kind").map_err(|_| unknown())? {
        Some("rain") => ShallowSourceKind::Rain,
        Some("spring") => ShallowSourceKind::Spring,
        Some("drain") => ShallowSourceKind::Drain,
        _ => return Err(unknown()),
    };
    let rate = optional(params, "rate", number)?.ok_or_else(|| bad("`rate` (m/s) is required"))?;
    let at = optional(params, "center", center)?;
    let radius = optional(params, "radius", number)?;
    let (at, radius) = match (kind, at, radius) {
        (ShallowSourceKind::Rain, None, None) => ([0.0; 2], 0.0),
        (ShallowSourceKind::Rain, ..) => {
            return Err(bad("rain falls everywhere: it takes no `center` or `radius`"));
        }
        (_, Some(at), Some(radius)) => (at, radius),
        _ => return Err(bad("a spring or a drain needs `center` and `radius`")),
    };
    let id = settings
        .config
        .add_source(kind, at, radius, rate)
        .map_err(|error| bad(error.to_string()))?;
    let reply = json!({ "added": id, "sources": settings.config.sources });
    apply(world, settings)?;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::shallow_water::ShallowWaterPlugin;

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(ShallowWaterPlugin);
        app
    }

    fn code(error: &RpcError) -> &str {
        error
            .data
            .as_ref()
            .and_then(|data| data["code"].as_str())
            .unwrap_or("")
    }

    #[test]
    fn sediment_settings_are_atomic_and_baking_requires_a_live_window() {
        let mut app = app();
        let world = app.world_mut();
        let block =
            json!({"enabled": true, "material": "soil", "layers": {"cliff": "rock"}, "relaxation_rate": 0.0});
        let reply = set(world, &json!({"sediment": block})).expect("configure");
        assert_eq!(reply["before"]["config"]["sediment"]["enabled"], false);
        assert_eq!(reply["after"]["enabled"], false);
        let now = state(world, &json!({})).expect("state");
        for (name, value) in block.as_object().expect("fields") {
            assert_eq!(&now["config"]["sediment"][name], value);
        }
        for wrong in [
            json!({"settling_rate": -1}),
            json!({"material": "silk"}),
            json!({"rate": 1}),
        ] {
            let e = set(world, &json!({"enabled": true, "sediment": wrong})).expect_err("invalid");
            assert_eq!(code(&e), "water_shallow_bad_params");
            assert_eq!(state(world, &json!({})).expect("unchanged"), now);
        }
        let e = sediment_bake(world, &json!({"cap_m": 0.02})).expect_err("no window");
        assert_eq!(code(&e), "water_shallow_no_sediment");
        let e = sediment_bake(world, &json!({})).expect_err("explicit cap");
        assert_eq!(code(&e), "water_shallow_bad_params");
    }

    fn bake_fixture() -> (World, Entity, SedimentLayer) {
        use regia_terrain::shallow_water::ShallowWaterSim;
        use regia_terrain::{AnalyticBed, MinMaxPyramid, TerrainMap};
        let mut world = World::new();
        let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 32.0, 10.0, -5.0).expect("map");
        let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
        let entity = world
            .spawn(Terrain {
                map,
                minmax,
                root_level: 2,
                cdlod: Default::default(),
                layers: Default::default(),
                holes: None,
                water: None,
            })
            .id();
        let mut config = ShallowWaterConfig {
            size: 32,
            cell_size: 0.5,
            ..Default::default()
        };
        config.sediment.enabled = true;
        let mut sim =
            ShallowWaterSim::new(config, [0.0; 2], &AnalyticBed::new(|_: f32, _: f32| 0.0)).expect("water");
        sim.set_depths(|x, _| if x < 10 { 1.0 } else { 0.2 });
        for _ in 0..8 {
            sim.step(0.025);
        }
        (world, entity, sim.sediment().expect("layer").clone())
    }

    #[test]
    fn sediment_bake_records_a_single_capped_stroke() {
        let (mut world, entity, sediment) = bake_fixture();
        let n = bake_layer(&mut world, entity, &sediment, 0.00001).expect("bake");
        assert!(n > 0);
        let log = world.resource::<TerrainStrokeLog>();
        assert_eq!(log.strokes.len(), 1);
        assert_eq!(log.strokes[0].0, entity);
        assert_eq!(log.strokes[0].1.len(), n);
        assert!(
            world
                .get::<Terrain>(entity)
                .expect("terrain")
                .map
                .heights()
                .iter()
                .all(|h| h.abs() <= 0.00001)
        );
    }

    #[test]
    fn sediment_bake_publishes_one_layered_change_and_none_on_refusal() {
        use regia_terrain::{EditLayerBlend, EditLayerLogEntry, EditLayerPatch, TerrainEditLayerLog};

        let (mut world, entity, sediment) = bake_fixture();
        let map = &world.get::<Terrain>(entity).expect("terrain").map;
        let before = map.heights().to_vec();
        let mut stack = TerrainEditLayers::new(map);
        let id = stack.create("Sand", EditLayerBlend::Add).expect("layer");
        let patch = |locked| EditLayerPatch {
            opacity: Some(0.5),
            locked: Some(locked),
            ..Default::default()
        };
        stack.set(id, &patch(true)).expect("lock");
        world
            .entity_mut(entity)
            .insert((stack.clone(), TerrainEdits::default()));
        let cap = 0.00001;
        let refusal = bake_layer(&mut world, entity, &sediment, cap).expect_err("locked");
        assert_eq!(code(&refusal), "water_shallow_bake");
        assert_eq!(world.get::<TerrainEdits>(entity), Some(&TerrainEdits::default()));
        assert_eq!(world.get::<TerrainEditLayers>(entity), Some(&stack));
        assert_eq!(
            world.get::<Terrain>(entity).expect("terrain").map.heights(),
            before
        );
        assert!(!world.contains_resource::<TerrainEditLayerLog>());

        stack.set(id, &patch(false)).expect("unlock");
        world.entity_mut(entity).insert(stack);
        let changed = bake_layer(&mut world, entity, &sediment, cap).expect("writable");
        assert!(changed > 0);
        assert_eq!(world.get::<TerrainEdits>(entity).expect("edits").generation(), 1);
        assert!(!world.contains_resource::<TerrainStrokeLog>());
        let entries = &world.resource::<TerrainEditLayerLog>().entries;
        let [
            EditLayerLogEntry::Stroke {
                entity: target,
                stroke,
                layer,
            },
        ] = entries.as_slice()
        else {
            panic!("expected one layered stroke")
        };
        assert_eq!(*target, entity);
        assert_eq!(layer.layer, Some(id));
        assert_eq!(stroke.len(), changed);
        let mut stack = world.get::<TerrainEditLayers>(entity).expect("layers").clone();
        let after = world.get::<Terrain>(entity).expect("terrain").map.heights();
        assert_eq!(stack.flatten(), after);
        assert!(after.iter().all(|h| h.abs() <= cap));
        assert!(layer.restore(&mut stack, true));
        assert_eq!(stack.flatten(), before);
        assert!(layer.restore(&mut stack, false));
        assert_eq!(stack.flatten(), after);
    }

    #[test]
    fn shallow_state_reports_off_and_a_missing_plugin() {
        let mut bare = World::new();
        assert_eq!(state(&mut bare, &json!({})).expect("state")["plugin"], false);
        let refused = set(&mut bare, &json!({ "enabled": true })).expect_err("no plugin");
        assert_eq!(code(&refused), "water_shallow_no_plugin");

        let mut app = app();
        let reply = state(app.world_mut(), &json!({ "readback": true })).expect("state");
        assert_eq!(reply["enabled"], false);
        assert_eq!(reply["status"], "off");
        assert_eq!(reply["deterministic_sim_path"], false);
        assert_eq!(reply["gpu_bytes"], 0);
        assert_eq!(reply["window"], Value::Null);
        assert_eq!(reply["volume_m3"], Value::Null);
        assert_eq!(reply["owners"], json!({ "shallow": null, "swash": null }));
        assert_eq!(reply["edited_cells"], 0);
        assert_eq!(reply["budget"], Value::Null);
        assert_eq!(reply["drawing"], Value::Null);
        let refused = state(app.world_mut(), &json!({ "point": [1.0] })).expect_err("point");
        assert_eq!(code(&refused), "water_shallow_bad_params");
    }

    #[test]
    fn shallow_state_reports_the_swash_strip_as_owner() {
        let mut app = app();
        app.insert_resource(SwashSettings {
            enabled: true,
            config: regia_terrain::SwashConfig {
                origin: [10.0, 20.0],
                strip_size: [8.0, 4.0],
                yaw: 0.0,
                ..Default::default()
            },
            ..Default::default()
        });
        let reply = state(app.world_mut(), &json!({})).expect("state");
        assert_eq!(
            reply["owners"]["swash"],
            json!([[6.0, 18.0], [14.0, 18.0], [14.0, 22.0], [6.0, 22.0]])
        );
    }

    #[test]
    fn shallow_set_changes_the_coupling_all_or_nothing() {
        let mut app = app();
        let world = app.world_mut();
        let reply = set(
            world,
            &json!({ "coupling": {
                "sea": true, "sea_level": 0.5, "sea_sides": [true, false, false, false], "strip_cells": 8,
                "soak": true, "soak_rate": 0.001, "soak_layers": { "sand": 0.01 }, "own_shore": true,
            } }),
        )
        .expect("set");
        assert_eq!(reply["before"]["config"]["coupling"]["sea"], false);
        let now = settings(world).expect("settings");
        let coupling = &now.config.coupling;
        assert!(coupling.sea && coupling.soak && coupling.own_shore && coupling.ground);
        assert_eq!(coupling.sea_level, Some(0.5));
        assert_eq!(coupling.sea_sides, [true, false, false, false]);
        assert_eq!(coupling.layer_rate("sand"), 0.01);
        assert_eq!(coupling.layer_rate("rock"), 0.001);

        // The reply has the shape that the method takes.
        let again = reply["after"]["config"]["coupling"].clone();
        set(world, &json!({ "coupling": again })).expect("the reported coupling");
        assert_eq!(settings(world).expect("settings"), now);

        for refused in [
            json!({ "coupling": true }),
            json!({ "coupling": { "sea": false, "tide": 1.0 } }),
            json!({ "coupling": { "sea": false, "strip_cells": 0 } }),
            json!({ "coupling": { "sea": false, "soak_rate": 1.0 } }),
            json!({ "coupling": { "sea": false, "soak_layers": { "sand": -0.1 } } }),
            json!({ "coupling": { "sea": false, "sea_sides": [true] } }),
        ] {
            let error = set(world, &refused).expect_err("refused");
            assert_eq!(code(&error), "water_shallow_bad_params", "{refused}");
            assert_eq!(
                settings(world).expect("settings"),
                now,
                "{refused} changed something"
            );
        }
        set(world, &json!({ "coupling": { "sea_level": null } })).expect("set");
        assert_eq!(settings(world).expect("settings").config.coupling.sea_level, None);
    }

    #[test]
    fn shallow_set_applies_all_or_nothing() {
        let mut app = app();
        let world = app.world_mut();
        let reply = set(
            world,
            &json!({
                "enabled": true, "size": 128, "cell_size": 0.25, "manning": 0.05, "max_substeps": 4,
                "borders": ["closed", "open", 2.5, "closed"], "rest_level": 1.0,
            }),
        )
        .expect("set");
        assert_eq!(reply["before"]["enabled"], false);
        assert_eq!(
            reply["after"]["config"]["borders"],
            json!(["closed", "open", 2.5, "closed"])
        );
        let now = settings(world).expect("settings");
        assert!(now.enabled);
        assert_eq!((now.config.size, now.config.cell_size), (128, 0.25));
        assert_eq!(now.config.borders[2], ShallowBorder::Level(2.5));
        assert_eq!(now.config.rest_level, Some(1.0));

        for refused in [
            json!({ "enabled": false, "size": 100 }),
            json!({ "enabled": false, "cell_size": 0.0 }),
            json!({ "enabled": false, "manning": "rough" }),
            json!({ "enabled": false, "max_substeps": 33 }),
            json!({ "enabled": false, "borders": ["closed"] }),
            json!({ "enabled": false, "borders": ["closed", "ajar", "open", "open"] }),
            json!({ "enabled": false, "rest_level": 1.0e300 }),
            json!({ "enabled": 1 }),
        ] {
            let error = set(world, &refused).expect_err("refused");
            assert_eq!(code(&error), "water_shallow_bad_params", "{refused}");
            assert_eq!(
                settings(world).expect("settings"),
                now,
                "{refused} changed something"
            );
        }
        set(world, &json!({ "rest_level": null })).expect("set");
        assert_eq!(settings(world).expect("settings").config.rest_level, None);
    }

    #[test]
    fn shallow_source_adds_and_removes() {
        let mut app = app();
        let world = app.world_mut();
        let rain = source(world, &json!({ "kind": "rain", "rate": 1.0e-5 })).expect("rain");
        assert_eq!(rain["added"], 1);
        let spring = json!({ "kind": "spring", "center": [3.0, -4.0], "radius": 2.0, "rate": 0.1 });
        let spring = source(world, &spring).expect("spring");
        assert_eq!(spring["added"], 2);
        assert_eq!(spring["sources"][1]["center"], json!([3.0, -4.0]));

        let removed = source(world, &json!({ "remove": 1 })).expect("removed");
        assert_eq!(removed["sources"].as_array().map(Vec::len), Some(1));
        let gone = source(world, &json!({ "remove": 1 })).expect_err("gone");
        assert_eq!(code(&gone), "water_shallow_no_source");

        for refused in [
            json!({}),
            json!({ "kind": "tap", "rate": 1.0 }),
            json!({ "kind": 1, "rate": 1.0 }),
            json!({ "kind": "rain" }),
            json!({ "kind": "rain", "rate": 1.0, "radius": 2.0 }),
            json!({ "kind": "drain", "rate": 1.0, "center": [0.0, 0.0] }),
            json!({ "kind": "drain", "rate": 1.0, "center": [0.0], "radius": 1.0 }),
            json!({ "kind": "drain", "rate": -1.0, "center": [0.0, 0.0], "radius": 1.0 }),
            json!({ "kind": "spring", "rate": 1.0, "center": [0.0, 0.0], "radius": 0.0 }),
            json!({ "remove": 2, "kind": "rain" }),
        ] {
            let error = source(world, &refused).expect_err("refused");
            assert_eq!(code(&error), "water_shallow_bad_params", "{refused}");
        }
        assert_eq!(settings(world).expect("settings").config.sources.len(), 1);
    }
}
