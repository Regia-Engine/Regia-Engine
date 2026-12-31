// SPDX-License-Identifier: MPL-2.0
//! Water bodies on the agent protocol (ADR-1399, `book/agents/water.md`): `water.state` reports the
//! bodies, the tier, the clock and what the last frame drew; `water.probe` says what the water is
//! at points (surface height, flow, Froude number, standing-wave length); `water.set` switches the
//! water, its tier and debug view, holds or steps the clock, and edits one body's look and ice.
//!
//! Swell (ADR-1620): `water.surface` answers the visible surface at points (height, normal,
//! velocity, crest foam) through the same CPU surface the shader mirrors, `water.raycast` the
//! first crossing of a ray, and `water.set { swell }` puts trochoidal waves on planes and outline lakes.
//! `water.set { terrain_planes }` switches the runtime bodies of the terrains' shoreline planes.
//!
//! Water finish (spec 87, ADR-1828): `water.state` reports each plane's baked shore field,
//! `water.set { shore }` switches the shore fields, and `water.surface` and `water.raycast` answer
//! the highest wet surface over every body kind (the bed taken into account). `water.surface`
//! adds depth, shoreline distance, breaker and shore foam. `water.raycast` adds depth, breaker
//! and shore foam, and does not include shoreline distance (spec 87 § 6). `water.floaters`
//! lists the floating bodies.
//!
//! FFT ocean (ADR-1969, `book/agents/water-ocean.md`): `water.set { ocean }` puts a spectrum on a
//! plane or outline lake. `water.set { ocean_draw }` switches its drawing. `water.ocean` reports its sea
//! state and bands, and `water.ocean_check` compares the compute pass with the CPU mirror on the
//! GPU in use. `water.set_mode` switches a plane or lake between its swell and its ocean and picks the
//! drawn grid, and `water.ocean_cost` times the compute pass at each grid (ADR-2126).
//! `ocean.foam_look` and `ocean.tile_blend` (ADR-16498) default off, so a save from before them
//! still loads and the drawn sea stays as it was. `look.preset` (`cove`, `clear_stream`, `lake`,
//! `ocean`) replaces the look and is not reported back; [`WaterLook::clear_stream`], `lake` and
//! `ocean` are unchanged.

use regia_app::prelude::*;
use regia_scene::weather::ObjectWetness;
use regia_terrain::water_body::float::Floater;
use regia_terrain::water_body::hull_float::HullFloater;
use regia_terrain::water_body::mesh_shape;
use regia_terrain::water_body::ocean::{self, FftOcean, OCEAN_GRIDS, OCEAN_LOOP_SECONDS, OCEAN_QUERY_SIZE};
use regia_terrain::water_body::query::ShoreMode;
use regia_terrain::water_body::swell::{MAX_RAY_DISTANCE, MAX_SWELL_WAVES};
use regia_terrain::water_body::{
    BodyRef, FloaterState, MIN_FETCH, SeaWind, ShoreField, TerrainWater, WakeField, WakeTrail, WaterDebug,
    WaterPoint, WaterShore, WaterSurface, WaveMode, WeatherSea, raycast_all, surface_at,
};
use regia_terrain::{
    IceShelf, LavaLook, MAX_MESH_TRIANGLES, MAX_MESH_VERTICES, SwashBed, SwashBedGrid, SwashConfig,
    SwashSettings, SwashStats, SwashWetnessMask, Swell, WaterBody, WaterCaustics, WaterClock, WaterLook,
    WaterMeshVertex, WaterSettings, WaterShape, WaterState, WaterTier,
};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::protocol::RpcError;

/// Points one `water.probe` call answers at most.
const PROBES_MAX: usize = 64;

/// The grids `water.ocean_cost` times unless told otherwise.
const COST_GRIDS: [u32; 3] = [256, 512, 1024];

/// Evolves per grid `water.ocean_cost` times unless told otherwise, and at most.
const COST_FRAMES: (u64, u64) = (32, 256);

fn no_plugin() -> RpcError {
    RpcError::not_found(
        "no WaterSettings resource in this app",
        "add regia_terrain::WaterPlugin (it inserts WaterSettings and WaterClock)",
    )
}

/// Every water body, in entity order (the order the renderer draws them).
fn bodies(world: &mut World) -> Vec<(Entity, WaterBody)> {
    let mut query = world.query::<(Entity, &WaterBody)>();
    let mut list: Vec<(Entity, WaterBody)> = query.iter(world).map(|(e, b)| (e, b.clone())).collect();
    list.sort_by_key(|(entity, _)| *entity);
    list
}

/// Every water body with its shore field (spec 87), in entity order.
fn bodies_with_shore(world: &mut World) -> Vec<(Entity, WaterBody, Option<Arc<ShoreField>>)> {
    let mut query = world.query::<(Entity, &WaterBody, Option<&WaterShore>)>();
    let mut list: Vec<_> = query
        .iter(world)
        .map(|(e, b, s)| (e, b.clone(), s.map(|s| Arc::clone(&s.field))))
        .collect();
    list.sort_by_key(|(entity, _, _)| *entity);
    list
}

fn refs(list: &[(Entity, WaterBody, Option<Arc<ShoreField>>)]) -> impl Iterator<Item = BodyRef<'_>> {
    list.iter().map(|(entity, body, shore)| BodyRef {
        entity: *entity,
        body,
        shore: shore.as_deref(),
    })
}

/// The shore switch in effect (on without the plugin, as `WaterQuery` does).
fn shore_mode(world: &World) -> ShoreMode {
    ShoreMode::from_settings(world.get_resource::<WaterSettings>())
}

/// The wake switch in effect (on without the plugin, as `WaterQuery` does).
fn wake_on(world: &World) -> bool {
    world.get_resource::<WaterSettings>().is_none_or(|s| s.wake)
}

/// The bodies the queries answer with: as the tier draws them when
/// `WaterSettings::queries_follow_tier` is on (ADR-2843), as authored otherwise.
fn query_bodies(world: &mut World) -> Vec<(Entity, WaterBody, Option<Arc<ShoreField>>)> {
    let follow = world
        .get_resource::<WaterSettings>()
        .and_then(|s| s.query_tier(world.get_resource::<regia_render::RenderSettings>()));
    let list = bodies_with_shore(world);
    // The renderer's own fallbacks (a grid the device refused, a second spectrum; ADR-3251).
    let drawn = world.get_resource::<regia_terrain::water_body::WaterDrawnOceans>();
    match follow {
        None => list,
        Some((tier, draw)) => list
            .into_iter()
            .map(|(e, b, s)| {
                let body_tier = b.drawn_tier(tier);
                let ocean =
                    regia_terrain::water_body::WaterDrawnOceans::ocean_drawn(drawn, e, body_tier, draw);
                (
                    e,
                    b.drawn_with(tier, ocean).into_owned(),
                    s.filter(|_| body_tier != WaterTier::Low),
                )
            })
            .collect(),
    }
}

/// The sea-state table's state of a body with a [`WeatherSea`] (ADR-2342), or `null`.
fn sea_json(world: &World, entity: Entity) -> Value {
    let Some(sea) = world.get::<WeatherSea>(entity) else {
        return Value::Null;
    };
    let wind = world.get_resource::<SeaWind>().copied().unwrap_or_default();
    let state = sea.state_for(wind);
    let row = state.row();
    let (height, wavelength) = state.height_and_wavelength();
    let drives = if world.get::<WaterBody>(entity).is_some_and(|b| b.ocean.is_some()) {
        "ocean_wind"
    } else {
        "swell"
    };
    json!({
        "drives": drives,
        "fetch": sea.fetch,
        "waves": sea.waves,
        "wind_m_s": state.wind_m_per_s,
        "force": row.force,
        "height_m": height,
        "wavelength_m": wavelength,
    })
}

fn shore_json(world: &World, entity: Entity) -> Value {
    match world.get::<WaterShore>(entity) {
        None => Value::Null,
        Some(shore) => {
            let st = shore.field.stats();
            json!({
                "size": st.size,
                "cell_m": st.cell,
                "level": st.level,
                "wet_fraction": st.wet_fraction,
                "max_depth_m": finite_or_null(st.max_depth),
                "shoreline_texels": st.shoreline_texels,
            })
        }
    }
}

fn finite_or_null(v: f32) -> Value {
    if v.is_finite() { json!(v) } else { Value::Null }
}

fn swell_json(body: &WaterBody) -> Value {
    match &body.swell {
        None => Value::Null,
        Some(swell) => json!({
            "waves": swell.waves.len(),
            "fold_sum": swell.fold_sum(),
            "max_rise_m": swell.max_rise(),
            "max_shift_m": swell.max_shift(),
            "longest_m": swell.waves.iter().map(|w| w.wavelength).fold(0.0f32, f32::max),
            "crest_foam": swell.crest_foam,
            "foam_onset": swell.foam_onset,
            "active": body.active_swell().is_some(),
        }),
    }
}

fn ocean_json(body: &WaterBody) -> Value {
    body.active_ocean().map_or(Value::Null, ocean_json_of)
}

fn ocean_json_of(o: &FftOcean) -> Value {
    json!({
        "seed": o.seed,
        "spectrum": o.spectrum.name(),
        "wind_speed_m_s": o.wind_speed,
        "wave_height_m": o.expected_height(),
        "peak_wavelength_m": o.peak_wavelength(),
        "tiles_m": o.tiles,
        "grid": o.grid,
        "foam_decay_s": o.foam_decay,
        "foam_growth_s": o.foam_growth,
        "whitecap_rescale": o.whitecap_rescale,
        "foam_look": o.foam_look,
        "tile_blend": o.tile_blend,
    })
}

/// A look as JSON with every field listed: the saved form leaves `low_refraction` out while off.
fn look_json(look: &WaterLook) -> Result<Value, RpcError> {
    let mut value = serde_json::to_value(look)
        .map_err(|e| RpcError::internal(format!("water look serialization failed: {e}")))?;
    if let Value::Object(map) = &mut value {
        map.insert("low_refraction".to_owned(), Value::Bool(look.low_refraction));
    }
    Ok(value)
}

fn body_json(entity: Entity, body: &WaterBody, terrain: Option<Entity>) -> Result<Value, RpcError> {
    let look = look_json(&body.look)?;
    let ice = serde_json::to_value(body.ice)
        .map_err(|e| RpcError::internal(format!("water ice serialization failed: {e}")))?;
    let shape = match &body.shape {
        WaterShape::Plane {
            center,
            half_extent,
            flow,
        } => json!({
            "kind": "plane",
            "center": center,
            "half_extent": half_extent,
            "flow": flow,
        }),
        WaterShape::Ribbon { points } => {
            let speeds = body.point_speeds();
            let span = |lo: f32, hi: f32, v: f32| (lo.min(v), hi.max(v));
            let (w_lo, w_hi) = points
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), p| {
                    span(lo, hi, p.width)
                });
            let (s_lo, s_hi) = speeds
                .iter()
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), v| span(lo, hi, *v));
            let drop =
                points.first().map_or(0.0, |a| a.position[1]) - points.last().map_or(0.0, |b| b.position[1]);
            json!({
                "kind": "ribbon",
                "points": points.len(),
                "length_m": body.length(),
                "drop_m": drop,
                "width_m": [finite_or_null(w_lo), finite_or_null(w_hi)],
                "speed_m_s": [finite_or_null(s_lo), finite_or_null(s_hi)],
            })
        }
        WaterShape::Outline {
            level,
            outline,
            holes,
            flow,
        } => {
            let bounds = regia_terrain::water_body::outline::outline_bounds_xz(outline);
            let area = regia_terrain::water_body::outline::outline_area(outline, holes);
            json!({
                "kind": "outline",
                "level": finite_or_null(*level),
                "points": outline.len(),
                "holes": holes.len(),
                "area_m2": area,
                "bounds": bounds,
                "flow": flow,
            })
        }
        WaterShape::Mesh { vertices, indices } => {
            let (lo, hi) =
                mesh_shape::mesh_bounds(vertices, indices).unwrap_or(([f32::NAN; 3], [f32::NAN; 3]));
            json!({
                "kind": "mesh",
                "vertices": vertices.len(),
                "triangles": indices.len() / 3,
                "area_m2": mesh_shape::mesh_plan_area(vertices, indices),
                "bounds": [finite_or_null(lo[0]), finite_or_null(lo[2]), finite_or_null(hi[0]), finite_or_null(hi[2])],
                "height_m": [finite_or_null(lo[1]), finite_or_null(hi[1])],
                "has_flow": vertices.iter().any(|v| v.flow != [0.0, 0.0]),
                "has_depth": vertices.iter().any(|v| v.depth.is_some()),
            })
        }
    };
    Ok(json!({
        "entity": entity.to_bits(),
        "shape": shape,
        "obstacles": body.obstacles.len(),
        "ice": ice,
        "manning_n": body.manning_n,
        "look": look,
        "tier": body.tier.map(WaterTier::name),
        "swell": swell_json(body),
        "ocean": ocean_json(body),
        "mode": body.wave_mode().map(WaveMode::name),
        "parked_ocean": body.parked_ocean.is_some(),
        "terrain": terrain.map(Entity::to_bits),
    }))
}

/// The terrain each runtime body of a shoreline plane draws ([`TerrainWater`]).
fn terrain_of(world: &World, entity: Entity) -> Option<Entity> {
    world.get::<TerrainWater>(entity).map(|tag| tag.terrain)
}

/// `water.state`: the settings, the clock, the tier in effect, the last frame's draw and every
/// body. Works without the plugin (`plugin: false`, settings `null`).
#[doc(hidden)]
pub fn state(world: &mut World) -> Result<Value, RpcError> {
    let settings = world.get_resource::<WaterSettings>().copied();
    let clock = world.get_resource::<WaterClock>().copied();
    let tier = settings.map(|s| s.effective_tier(world.get_resource::<regia_render::RenderSettings>()));
    let stats = world
        .get_resource::<WaterState>()
        .map(|state| state.renderer.stats());
    let last_frame = serde_json::to_value(stats)
        .map_err(|e| RpcError::internal(format!("water stats serialization failed: {e}")))?;
    let list = bodies(world)
        .iter()
        .map(|(entity, body)| {
            let terrain = terrain_of(world, *entity);
            let mut v = body_json(*entity, body, terrain)?;
            v["shore"] = shore_json(world, *entity);
            v["sea"] = sea_json(world, *entity);
            Ok(v)
        })
        .collect::<Result<Vec<_>, RpcError>>()?;
    Ok(json!({
        "plugin": settings.is_some(),
        "enabled": settings.map(|s| s.enabled),
        "tier": tier.map(WaterTier::name),
        "forced_tier": settings.and_then(|s| s.tier).map(WaterTier::name),
        "debug": settings.map(|s| s.debug.name()),
        "terrain_planes": settings.map(|s| s.terrain_planes),
        "shore": settings.map(|s| s.shore),
        "shore_refraction": settings.map(|s| s.shore_refraction),
        "ocean_draw": settings.map(|s| s.ocean_draw),
        "underwater": settings.map(|s| s.underwater),
        "ring_culling": settings.map(|s| s.ring_culling),
        "ring_snap": settings.map(|s| s.ring_snap),
        "queries_follow_tier": settings.map(|s| s.queries_follow_tier),
        "wake": settings.map(|s| s.wake),
        "dry_half_life_s": settings.map(|s| s.dry_half_life_s),
        "gpu_timing": settings.map(|s| s.gpu_timing),
        "sea_wind": world.get_resource::<SeaWind>().map(|w| w.wind_m_per_s),
        "clock": clock.map(|c| json!({
            "tick": c.tick,
            "step_seconds": c.step_seconds,
            "seconds": c.seconds(),
            "running": c.running,
        })),
        "renderer": stats.is_some(),
        // ADR-11028: the renderer is built on a warm worker in a windowed app; true until it lands.
        "renderer_building": renderer_building(world),
        "wake_field": world.get_resource::<WakeField>().map(|w| {
            let clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
            json!({
                "patches": w.len(),
                "live": w.live(&clock),
                "injected": w.injected(),
                "dropped": w.dropped(),
            })
        }),
        "last_frame": last_frame,
        "bodies": list,
    }))
}

fn point_json(at: [f32; 2], hit: Option<(Entity, WaterPoint)>) -> Value {
    match hit {
        None => json!({ "at": at, "body": Value::Null }),
        Some((entity, p)) => json!({
            "at": at,
            "body": entity.to_bits(),
            "surface_height": p.surface_height,
            "flow": p.flow,
            "speed": p.speed(),
            "lateral": p.lateral,
            "half_width": finite_or_null(p.half_width),
            "depth": p.depth,
            "distance_along": p.distance_along,
            "froude": p.froude(),
            "standing_wavelength_m": p.standing_wavelength(),
        }),
    }
}

/// `at: [[x, z], ...]` (absent: none), at most [`PROBES_MAX`] finite points.
fn points_param(params: &Value) -> Result<Vec<[f32; 2]>, RpcError> {
    Ok(match params.get("at") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > PROBES_MAX {
                return Err(RpcError::invalid_params(format!(
                    "`at` holds {} points; at most {PROBES_MAX} per call",
                    items.len()
                )));
            }
            items
                .iter()
                .map(|item| {
                    let pair = item
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| RpcError::invalid_params("`at[]` must be [x, z] in meters"))?;
                    let x = pair[0].as_f64().map(|v| v as f32);
                    let z = pair[1].as_f64().map(|v| v as f32);
                    match (x, z) {
                        (Some(x), Some(z)) if x.is_finite() && z.is_finite() => Ok([x, z]),
                        _ => Err(RpcError::invalid_params("`at[]` must hold two finite numbers")),
                    }
                })
                .collect::<Result<_, _>>()?
        }
        Some(_) => return Err(RpcError::invalid_params("`at` must be an array of [x, z] points")),
    })
}

/// `water.probe { at: [[x, z], ...] }`: per point, the first body (entity order) that holds it and
/// what the water is there; `body: null` outside every body.
#[doc(hidden)]
pub fn probe(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let points = points_param(params)?;
    let list = bodies(world);
    let probes: Vec<Value> = points
        .iter()
        .map(|at| {
            let hit = list
                .iter()
                .find_map(|(entity, body)| body.probe(at[0], at[1]).map(|p| (*entity, p)));
            point_json(*at, hit)
        })
        .collect();
    Ok(json!({ "bodies": list.len(), "probes": probes }))
}

fn surface_json(at: [f32; 2], hit: Option<(Entity, WaterSurface)>) -> Value {
    match hit {
        None => json!({ "at": at, "body": Value::Null }),
        Some((entity, s)) => json!({
            "at": at,
            "body": entity.to_bits(),
            "height": s.height,
            "normal": s.normal,
            "velocity": s.velocity,
            "crest_foam": s.crest_foam,
            "rest": s.rest,
            "miss_m": s.miss,
            "depth_m": s.depth.map(finite_or_null),
            "shore_m": s.shore_distance.map(finite_or_null),
            "breaking": s.breaking,
            "shore_foam": s.shore_foam,
        }),
    }
}

/// `water.surface { at: [[x, z], ...] }`: per point, the highest wet surface over it among every
/// body (spec 87 § 4; ties: the lower entity), at the water clock's tick: height, normal, velocity
/// (orbital plus drift or flow), crest foam, the rest point, the inverse's horizontal miss, and
/// the depth, shoreline distance, breaker and shore foam where a shore field or a ribbon knows
/// them. A swell plane answers with every wave, whatever the tier draws; with a shore field (and
/// `shore` on) its waves are shoaled and dry land answers no body.
#[doc(hidden)]
pub fn surface(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let points = points_param(params)?;
    let clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
    let shore = shore_mode(world);
    let list = query_bodies(world);
    let wake = if wake_on(world) {
        world.get_resource::<WakeField>()
    } else {
        None
    };
    let answers: Vec<Value> = points
        .iter()
        .map(|at| surface_json(*at, surface_at(refs(&list), at[0], at[1], &clock, shore, wake)))
        .collect();
    Ok(json!({
        "shore": shore != ShoreMode::Off,
        "bodies": list.len(),
        "tick": clock.tick,
        "seconds": clock.seconds(),
        "points": answers,
    }))
}

fn vec3_param(params: &Value, name: &str, required: bool) -> Result<Option<[f32; 3]>, RpcError> {
    let Some(v) = params.get(name) else {
        return if required {
            Err(RpcError::invalid_params(format!(
                "`{name}` is required: [x, y, z]"
            )))
        } else {
            Ok(None)
        };
    };
    let a = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be [x, y, z]")))?;
    let mut out = [0.0f32; 3];
    for (o, item) in out.iter_mut().zip(a) {
        *o = item
            .as_f64()
            .map(|x| x as f32)
            .filter(|x| x.is_finite())
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must hold three finite numbers")))?;
    }
    Ok(Some(out))
}

/// `water.raycast { origin, direction, max_distance }`: the nearest crossing of the ray with any
/// body's surface at the water clock's tick; `hit: false` when there is none.
#[doc(hidden)]
pub fn raycast(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let origin = vec3_param(params, "origin", true)?.unwrap_or_default();
    let direction = vec3_param(params, "direction", true)?.unwrap_or_default();
    if direction.iter().map(|c| c * c).sum::<f32>() < 1.0e-12 {
        return Err(RpcError::invalid_params("`direction` must not be zero"));
    }
    let max_distance = match params.get("max_distance") {
        None => 1000.0,
        Some(v) => v
            .as_f64()
            .map(|x| x as f32)
            .filter(|x| x.is_finite() && *x >= 0.0 && *x <= MAX_RAY_DISTANCE)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`max_distance` must be a number in 0..={MAX_RAY_DISTANCE}"
                ))
            })?,
    };
    let clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
    let shore = shore_mode(world);
    let list = query_bodies(world);
    let wake = if wake_on(world) {
        world.get_resource::<WakeField>()
    } else {
        None
    };
    let best = raycast_all(refs(&list), origin, direction, max_distance, &clock, shore, wake);
    Ok(match best {
        None => json!({ "hit": false, "bodies": list.len(), "tick": clock.tick }),
        Some((entity, h)) => json!({
            "hit": true,
            "bodies": list.len(),
            "tick": clock.tick,
            "body": entity.to_bits(),
            "distance": h.distance,
            "point": h.point,
            "normal": h.normal,
            "from_below": h.from_below,
            "step_m": h.step,
            "velocity": h.surface.velocity,
            "crest_foam": h.surface.crest_foam,
            "depth_m": h.surface.depth.map(finite_or_null),
            "breaking": h.surface.breaking,
            "shore_foam": h.surface.shore_foam,
        }),
    })
}

/// `water.floaters { entity? }`: every floating body (spec 87 § 5) in entity order, or one: its
/// spheres, the fluid density and drag, and the last fixed step's buoyancy (`state`: force,
/// torque, submerged volume and fraction, wet spheres, tick; `null` before the first step or
/// without `regia_framework::buoyancy::BuoyancyPlugin`).
#[doc(hidden)]
pub fn floaters(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let only = match params.get("entity") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (u64 bits)"))?,
        ),
    };
    let mut query = world.query::<(
        Entity,
        AnyOf<(&Floater, &HullFloater)>,
        Option<&FloaterState>,
        Option<&WakeTrail>,
    )>();
    let mut list: Vec<(Entity, Value)> = query
        .iter(world)
        .filter(|(e, _, _, _)| only.is_none_or(|o| o == *e))
        .map(|(e, (f, hull), st, trail)| {
            let choice = regia_framework::buoyancy::buoyancy_owner(world, e);
            // The bridge uses the hull when a body has both, so the shared keys come from it.
            let (volume, density, linear, angular) = match (hull, f) {
                (Some(h), _) => (h.volume(), h.fluid_density, h.linear_drag, h.angular_drag),
                (None, Some(f)) => (f.volume(), f.fluid_density, f.linear_drag, f.angular_drag),
                (None, None) => (0.0, 0.0, 0.0, 0.0),
            };
            let hull = hull.map(|h| {
                json!({
                    "vertices": h.vertices.len(),
                    "triangles": h.triangles.len(),
                    "problem": h.validate().err().map(|e| e.to_string()),
                })
            });
            let state = st.map(|st| {
                json!({
                    "tick": st.tick,
                    "force": st.forces.force,
                    "torque": st.forces.torque,
                    "submerged_volume_m3": st.forces.submerged_volume,
                    "submerged_fraction": st.forces.submerged_fraction,
                    "wet_points": st.forces.wet_points,
                })
            });
            let wake = trail.map(|t| {
                json!({
                    "last_pos": t.last_pos,
                    "last_tick": t.last_tick,
                })
            });
            (
                e,
                json!({
                    "entity": e.to_bits(),
                    "owner": choice.owner,
                    "problem": choice.problem,
                    "points": f.map_or(0, |f| f.points.len()),
                    "hull": hull,
                    "volume_m3": volume,
                    "fluid_density": density,
                    "linear_drag": linear,
                    "angular_drag": angular,
                    "state": state,
                    "wake": wake,
                }),
            )
        })
        .collect();
    if let Some(entity) = only
        && list.is_empty()
    {
        return Err(RpcError::not_found(
            format!("entity {} has no Floater or HullFloater", entity.to_bits()),
            "water.floaters without `entity` lists every floating body",
        ));
    }
    list.sort_by_key(|(e, _)| *e);
    Ok(json!({
        "count": list.len(),
        "floaters": list.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    }))
}

/// `water.wetness { entity? }`: every object that has been driven wet (`ObjectWetness`, spec 99
/// § 18.6) in entity order, or one: its wet value, with the setting that dries it. The value is
/// render state; no physics or network path reads it.
#[doc(hidden)]
pub fn wetness(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let only = match params.get("entity") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (u64 bits)"))?,
        ),
    };
    let mut query = world.query::<(Entity, &ObjectWetness)>();
    let mut list: Vec<(Entity, f32)> = query
        .iter(world)
        .filter(|(e, _)| only.is_none_or(|o| o == *e))
        .map(|(e, wet)| (e, wet.amount()))
        .collect();
    if let Some(entity) = only
        && list.is_empty()
    {
        return Err(RpcError::not_found(
            format!("entity {} has no ObjectWetness", entity.to_bits()),
            "water.wetness without `entity` lists every object with a wet value; a floater gets one while dry_half_life_s is above 0",
        ));
    }
    list.sort_by_key(|(e, _)| *e);
    Ok(json!({
        "dry_half_life_s": world.get_resource::<WaterSettings>().map(|s| s.dry_half_life_s),
        "count": list.len(),
        "objects": list
            .into_iter()
            .map(|(e, wet)| json!({ "entity": e.to_bits(), "wet": wet }))
            .collect::<Vec<_>>(),
    }))
}

/// The ocean bodies of `list`, or the one `entity` names (`F0003` when it has no ocean).
fn ocean_bodies(
    params: &Value,
    list: Vec<(Entity, WaterBody)>,
) -> Result<Vec<(Entity, WaterBody)>, RpcError> {
    let only = match params.get("entity") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (u64 bits)"))?,
        ),
    };
    let found: Vec<(Entity, WaterBody)> = list
        .into_iter()
        .filter(|(e, b)| b.active_ocean().is_some() && only.is_none_or(|o| o == *e))
        .collect();
    match only {
        Some(entity) if found.is_empty() => Err(RpcError::not_found(
            format!("entity {} has no FFT ocean", entity.to_bits()),
            "water.ocean without `entity` lists every ocean; water.set { ocean: {} } adds one",
        )),
        _ => Ok(found),
    }
}

/// `water.ocean { entity? }`: every plane or outline lake with an FFT ocean (ADR-1969), in entity order: the
/// authored fields; the sea state (significant height, peak wavelength and period, the loop); each
/// band's tile, wave numbers, modes, variance and mean square slope, on the query grid; and the
/// surface at this tick: its reach, the inverse's share of compressed texels, and what the tier
/// draws.
#[doc(hidden)]
pub fn ocean_report(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let list = ocean_bodies(params, bodies(world))?;
    let clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
    let tier = world
        .get_resource::<WaterSettings>()
        .map(|s| s.effective_tier(world.get_resource::<regia_render::RenderSettings>()));
    let draw = world.get_resource::<WaterSettings>().is_none_or(|s| s.ocean_draw);
    let report = list
        .iter()
        .map(|(entity, body)| {
            let o = body.active_ocean().copied().unwrap_or_default();
            let tables = ocean::tables_for(&o, OCEAN_QUERY_SIZE);
            let frame = ocean::frame_at(&o, clock.seconds());
            let spec = serde_json::to_value(o)
                .map_err(|e| RpcError::internal(format!("ocean serialization failed: {e}")))?;
            let bands: Vec<Value> = tables
                .bands
                .iter()
                .map(|b| {
                    json!({
                        "tile_m": b.tile,
                        "k_min": b.limits[0],
                        "k_max": finite_or_null(b.limits[1] as f32),
                        "modes": b.modes.len(),
                        "variance_m2": b.variance,
                        "mean_square_slope": b.slope_variance,
                        "rms_wavelength_m": finite_or_null((std::f64::consts::TAU / b.rms_k) as f32),
                    })
                })
                .collect();
            let peak = o.peak_frequency();
            Ok(json!({
                "entity": entity.to_bits(),
                "ocean": spec,
                "wave_height_m": tables.significant_height(),
                "expected_height_m": o.expected_height(),
                "peak_wavelength_m": o.peak_wavelength(),
                "peak_period_s": std::f64::consts::TAU / peak,
                "loop_s": OCEAN_LOOP_SECONDS,
                "query_size": OCEAN_QUERY_SIZE,
                "bands": bands,
                "max_rise_m": frame.max_rise(),
                "max_shift_m": frame.max_shift(),
                "folded_share": frame.compressed_share(0.0, 64),
                "drawn_size": drawn_size(&o, draw, tier),
            }))
        })
        .collect::<Result<Vec<_>, RpcError>>()?;
    Ok(json!({
        "count": report.len(),
        "tick": clock.tick,
        "seconds": clock.seconds(),
        "tier": tier.map(WaterTier::name),
        "ocean_draw": draw,
        "oceans": report,
    }))
}

/// Texels per side of the maps `ocean` draws now (0: the swell alone).
fn drawn_size(ocean: &FftOcean, draw: bool, tier: Option<WaterTier>) -> u32 {
    match (draw, tier) {
        (true, Some(tier)) => ocean.drawn_size(tier),
        _ => 0,
    }
}

/// Whether a warm job is building the water renderer now (ADR-11028).
fn renderer_building(world: &World) -> bool {
    world
        .get_resource::<regia_terrain::WaterRendererWarm>()
        .is_some_and(regia_terrain::WaterRendererWarm::is_building)
}

/// The water renderer (`F0003` without one).
fn water_renderer(world: &World) -> Result<regia_terrain::WaterRenderer, RpcError> {
    world
        .get_resource::<WaterState>()
        .map(|state| state.renderer.clone())
        .ok_or_else(|| {
            if renderer_building(world) {
                RpcError::not_found(
                    "the water renderer is still being built",
                    "it compiles on a warm worker (ADR-11028): wait until water.state reports renderer_building false",
                )
            } else {
                RpcError::not_found(
                    "no water renderer in this app",
                    "a render device must exist: add regia_terrain::WaterPlugin to a rendered app",
                )
            }
        })
}

/// `water.ocean_check {}`: reads the frame's ocean maps back from the GPU and compares every
/// field of every band with the CPU mirror at the same tick and map size: the largest difference,
/// its field and band, and the largest height. Blocks until the GPU is done. `F0003` without a
/// renderer; `drawn: false` when no ocean is drawn (Low, the switch off, no ocean body).
#[doc(hidden)]
pub fn ocean_check(world: &mut World) -> Result<Value, RpcError> {
    let clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
    let renderer = water_renderer(world)?;
    let maps = renderer
        .read_ocean_maps()
        .map_err(|e| RpcError::internal(format!("ocean readback failed: {e}")))?;
    let Some(maps) = maps else {
        return Ok(json!({ "drawn": false, "tick": clock.tick }));
    };
    // Not through the frame memo: a frame of the 1024 grid would stay in memory after the check.
    let cpu = ocean::OceanFrame::at(
        &ocean::tables_for(&maps.ocean, maps.size),
        ocean::loop_fraction(clock.seconds()),
    );
    let names = ["dx", "h", "dz", "dxz", "hx", "hz", "dxx", "dzz"];
    let mut worst = (0.0f32, 0usize, 0usize);
    let mut peak = 0.0f32;
    for (b, g) in cpu.grids.iter().enumerate() {
        let fields = [&g.dx, &g.h, &g.dz, &g.dxz, &g.hx, &g.hz, &g.dxx, &g.dzz];
        for row in 0..maps.size {
            for column in 0..maps.size {
                let i = (row * maps.size + column) as usize;
                let (t0, t1) = (maps.texel(b, 0, column, row), maps.texel(b, 1, column, row));
                let gpu = t0.into_iter().chain(t1);
                for (f, (field, g)) in fields.iter().zip(gpu).enumerate() {
                    let e = (field[i] - g).abs();
                    if e > worst.0 {
                        worst = (e, f, b);
                    }
                }
                peak = peak.max(t0[1].abs());
            }
        }
    }
    Ok(json!({
        "drawn": true,
        "tick": clock.tick,
        "size": maps.size,
        "worst_error": worst.0,
        "worst_field": names[worst.1],
        "worst_band": worst.2,
        "peak_height_m": peak,
    }))
}

/// `water.ocean_cost { grids?, frames?, entity? }`: times the compute pass at each grid on the
/// device in use, on a simulation of its own (the frame's maps are not disturbed): GPU time by
/// timestamps where the device has them, wall time from submit to done, modes and memory. The
/// ocean is `entity`'s, else the first body's, else the default. `F0003` without a renderer.
/// Blocks until the GPU is done, for every frame. No time here is a promise.
#[doc(hidden)]
pub fn ocean_cost(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let grids: Vec<u32> = match params.get("grids") {
        None => COST_GRIDS.to_vec(),
        Some(Value::Array(items)) if !items.is_empty() && items.len() <= OCEAN_GRIDS.len() => items
            .iter()
            .map(|item| {
                item.as_u64()
                    .and_then(|g| u32::try_from(g).ok())
                    .filter(|g| OCEAN_GRIDS.contains(g))
                    .ok_or_else(|| {
                        RpcError::invalid_params(format!("`grids[]` must be one of {OCEAN_GRIDS:?}"))
                    })
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(RpcError::invalid_params(format!(
                "`grids` must be an array of 1 to {} of {OCEAN_GRIDS:?}",
                OCEAN_GRIDS.len()
            )));
        }
    };
    let frames = match params.get("frames") {
        None => COST_FRAMES.0,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=COST_FRAMES.1).contains(n))
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`frames` must be a whole number in 1..={}",
                    COST_FRAMES.1
                ))
            })?,
    } as u32;
    let renderer = water_renderer(world)?;
    let list = ocean_bodies(params, bodies(world))?;
    let spec = list
        .first()
        .and_then(|(_, body)| body.active_ocean().copied())
        .unwrap_or_default();
    let costs = grids
        .iter()
        .map(|grid| {
            // A grid the device's limits refuse is named, not just skipped (ADR-3251).
            if let Err(refused) = renderer.check_ocean_grid(&spec, *grid) {
                return Ok(json!({
                    "size": grid,
                    "ran": false,
                    "refused": refused,
                    "error": refused.to_string(),
                }));
            }
            let cost = renderer
                .measure_ocean_cost(&spec, *grid, frames)
                .map_err(|e| RpcError::internal(format!("ocean cost measurement failed: {e}")))?;
            let Some(cost) = cost else {
                return Ok(json!({ "size": grid, "ran": false }));
            };
            let mut v = serde_json::to_value(cost)
                .map_err(|e| RpcError::internal(format!("ocean cost serialization failed: {e}")))?;
            v["ran"] = json!(true);
            Ok(v)
        })
        .collect::<Result<Vec<_>, RpcError>>()?;
    Ok(json!({
        "ocean": ocean_json_of(&spec),
        "frames": frames,
        "costs": costs,
    }))
}

/// A number field of an object, inside `min..=max`, or `default` when absent.
fn number_in(
    obj: &serde_json::Map<String, Value>,
    name: &str,
    min: f64,
    max: f64,
    default: Option<f64>,
) -> Result<f64, RpcError> {
    match obj.get(name) {
        None => {
            default.ok_or_else(|| RpcError::invalid_params(format!("`swell.open_sea.{name}` is required")))
        }
        Some(v) => v
            .as_f64()
            .filter(|x| x.is_finite() && *x >= min && *x <= max)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`swell.open_sea.{name}` must be a number in {min}..={max}"
                ))
            }),
    }
}

/// The swell a `water.set { swell }` patch gives: `{ open_sea: { direction, height, wavelength,
/// count } }` starts from [`Swell::open_sea`], otherwise from the body's swell (or the default);
/// the other fields patch over that.
fn swell_from_patch(current: Option<&Swell>, patch: &Value) -> Result<Swell, RpcError> {
    let Value::Object(fields) = patch else {
        return Err(RpcError::invalid_params("`swell` must be an object, or false"));
    };
    let mut rest = fields.clone();
    let base = match rest.remove("open_sea") {
        None => current.cloned().unwrap_or_default(),
        Some(Value::Object(sea)) => {
            let direction = match sea.get("direction") {
                None => [1.0, 0.0],
                Some(v) => v
                    .as_array()
                    .filter(|a| a.len() == 2)
                    .and_then(|a| Some([a[0].as_f64()? as f32, a[1].as_f64()? as f32]))
                    .filter(|d| d.iter().all(|c| c.is_finite()) && d[0] * d[0] + d[1] * d[1] > 1.0e-12)
                    .ok_or_else(|| {
                        RpcError::invalid_params("`swell.open_sea.direction` must be a non-zero [x, z]")
                    })?,
            };
            let height = number_in(&sea, "height", 0.0, 40.0, None)? as f32;
            let wavelength = number_in(&sea, "wavelength", 0.25, 2000.0, None)? as f32;
            // A whole number: `as usize` truncated `count: 1.9` to one wave and still answered
            // success (audit-seq Low).
            let count = number_in(&sea, "count", 1.0, 32.0, Some(16.0))?;
            if count.fract() != 0.0 {
                return Err(RpcError::invalid_params(
                    "`swell.open_sea.count` must be a whole number in 1..=32",
                ));
            }
            let count = count as usize;
            Swell::open_sea(direction, height, wavelength, count)
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`swell.open_sea` must be { direction, height, wavelength, count }",
            ));
        }
    };
    patched::<Swell>(&base, &Value::Object(rest), "swell")
}

fn bool_param(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a boolean")))
        })
        .transpose()
}

fn str_param<'a>(params: &'a Value, name: &str) -> Result<Option<&'a str>, RpcError> {
    params
        .get(name)
        .map(|v| {
            v.as_str()
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a string")))
        })
        .transpose()
}

/// `patch` (an object of known fields) over `base`, validated by deserializing.
fn patched<T: serde::Serialize + serde::de::DeserializeOwned>(
    base: &T,
    patch: &Value,
    what: &str,
) -> Result<T, RpcError> {
    let merged = serde_json::to_value(base)
        .map_err(|e| RpcError::internal(format!("{what} serialization failed: {e}")))?;
    patched_value(merged, patch, what)
}

/// [`patched`] over `merged`, the current value as JSON with every patchable field listed.
fn patched_value<T: serde::de::DeserializeOwned>(
    mut merged: Value,
    patch: &Value,
    what: &str,
) -> Result<T, RpcError> {
    let (Value::Object(patch), Value::Object(target)) = (patch, &mut merged) else {
        return Err(RpcError::invalid_params(format!("`{what}` must be an object")));
    };
    for (k, v) in patch {
        if !target.contains_key(k) {
            return Err(RpcError::invalid_params(format!(
                "unknown {what} field `{k}` (known: {})",
                target.keys().cloned().collect::<Vec<_>>().join(", ")
            )));
        }
        target.insert(k.clone(), v.clone());
    }
    serde_json::from_value(merged).map_err(|e| RpcError::invalid_params(format!("invalid {what}: {e}")))
}

/// A named [`WaterLook`] a `look.preset` string may select. Not a field of the look.
fn look_from_preset(name: &str) -> Result<WaterLook, RpcError> {
    match name {
        "cove" => Ok(WaterLook::cove()),
        "clear_stream" => Ok(WaterLook::clear_stream()),
        "lake" => Ok(WaterLook::lake()),
        "ocean" => Ok(WaterLook::ocean()),
        other => Err(RpcError::invalid_params(format!(
            "unknown look preset `{other}` (cove | clear_stream | lake | ocean)"
        ))),
    }
}

/// A `look` patch over `base`: a field patch whose `lava` is itself a field patch over the
/// current or default [`LavaLook`], or `false` or `null` to draw the body as water again
/// (ADR-14606). `preset` (`cove`, `clear_stream`, `lake`, `ocean`) replaces `base` first; the
/// other fields then patch that look. `preset` is not a look field and is not written back.
fn look_patched(base: &WaterLook, patch: &Value) -> Result<WaterLook, RpcError> {
    let Value::Object(fields) = patch else {
        return Err(RpcError::invalid_params("`look` must be an object"));
    };
    let mut rest = fields.clone();
    let lava = rest.remove("lava");
    let preset = rest.remove("preset");
    let preset_look = match preset {
        None => None,
        Some(Value::String(name)) => Some(look_from_preset(&name)?),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`look.preset` must be a string (cove | clear_stream | lake | ocean)",
            ));
        }
    };
    let base_look = preset_look.as_ref().unwrap_or(base);
    let mut look = patched_value::<WaterLook>(look_json(base_look)?, &Value::Object(rest), "look")?;
    match lava {
        None => {}
        Some(Value::Bool(false) | Value::Null) => look.lava = None,
        Some(p) => {
            look.lava = Some(patched::<LavaLook>(
                &base_look.lava.unwrap_or_default(),
                &p,
                "lava",
            )?)
        }
    }
    Ok(look)
}

/// `entity` of a body edit (`None` when absent).
fn entity_param(params: &Value) -> Result<Option<Entity>, RpcError> {
    params
        .get("entity")
        .map(|v| {
            v.as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (u64 bits)"))
        })
        .transpose()
}

/// The body `entity` names, or the first one (`F0003` when there is none).
fn body_to_edit(world: &mut World, entity: Option<Entity>) -> Result<(Entity, WaterBody), RpcError> {
    let list = bodies(world);
    match entity {
        Some(entity) => list.into_iter().find(|(e, _)| *e == entity).ok_or_else(|| {
            RpcError::not_found(
                format!("entity {} has no WaterBody", entity.to_bits()),
                "water.state lists the bodies and their entities",
            )
        }),
        None => list.into_iter().next().ok_or_else(|| {
            RpcError::not_found(
                "no WaterBody in the world",
                "spawn an entity with regia_terrain::WaterBody",
            )
        }),
    }
}

/// `water.set_mode { mode, entity?, grid?, ocean? }`: switches one plane or lake (`entity`, default the
/// first body) between its trochoidal swell and its FFT ocean, keeping both setups (ADR-2126).
/// `fft` brings a parked ocean back, or the default one, with `ocean` (a field patch) and `grid`
/// over it. `swell` parks the ocean, and queries and drawing go back to the swell. Validated before
/// anything changes. Returns the mode before, the mode now and the map size that draws.
#[doc(hidden)]
pub fn set_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_object() {
        return Err(RpcError::invalid_params("params must be an object"));
    }
    let name = str_param(params, "mode")?
        .ok_or_else(|| RpcError::invalid_params("`mode` is required: swell | fft"))?;
    let mode = WaveMode::from_name(name)
        .ok_or_else(|| RpcError::invalid_params(format!("unknown mode `{name}` (swell | fft)")))?;
    let grid = params
        .get("grid")
        .map(|v| {
            v.as_u64()
                .and_then(|g| u32::try_from(g).ok())
                .ok_or_else(|| RpcError::invalid_params("`grid` must be 0 or one of 128, 256, 512, 1024"))
        })
        .transpose()?;
    let patch = params.get("ocean");
    if mode == WaveMode::Swell && (grid.is_some() || patch.is_some()) {
        return Err(RpcError::invalid_params(
            "`grid` and `ocean` go with mode fft; a parked ocean keeps its own",
        ));
    }
    let entity = entity_param(params)?;
    let settings = world
        .get_resource::<WaterSettings>()
        .copied()
        .ok_or_else(no_plugin)?;
    let (entity, body) = body_to_edit(world, entity)?;
    let mut edited = body.clone();
    edited
        .set_wave_mode(mode)
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if let Some(patch) = patch {
        edited.ocean = Some(patched::<FftOcean>(
            &edited.ocean.unwrap_or_default(),
            patch,
            "ocean",
        )?);
    }
    if let (Some(grid), Some(ocean)) = (grid, edited.ocean.as_mut()) {
        ocean.grid = grid;
    }
    edited
        .validate_for_surface()
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if let Some(mut slot) = world.get_mut::<WaterBody>(entity) {
        *slot = edited.clone();
    }
    let tier = settings.effective_tier(world.get_resource::<regia_render::RenderSettings>());
    Ok(json!({
        "entity": entity.to_bits(),
        "before": body.wave_mode().map(WaveMode::name),
        "mode": edited.wave_mode().map(WaveMode::name),
        "tier": tier.name(),
        "ocean_draw": settings.ocean_draw,
        "drawn_size": edited
            .active_ocean()
            .map_or(0, |o| drawn_size(o, settings.ocean_draw, Some(tier))),
        "ocean": ocean_json(&edited),
        "swell": swell_json(&edited),
        "parked_ocean": edited.parked_ocean.is_some(),
    }))
}

/// `water.set_caustics { entity?, body?, enabled?, strength?, scale?, speed?, chromatic?,
/// shaft_steps?, tier_cost?, shaft_accumulate?, shafts_from_above? }` (ADR-2432, ADR-3251): a field patch over one body's caustics (`entity`, or
/// its alias `body`, default the first body). Validated before anything changes; `F0002` on an
/// unknown or bad field, a `low` tier cost or a step count outside 0 / 8..=16; `F0003` without the
/// plugin or without the body. Returns the setting before and after, whether it draws at the
/// effective tier, and whether the tier compiles it out.
#[doc(hidden)]
pub fn set_caustics(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_object() {
        return Err(RpcError::invalid_params("params must be an object"));
    }
    let mut patch = params.clone();
    let mut entity = None;
    if let Value::Object(map) = &mut patch {
        for key in ["entity", "body"] {
            if let Some(v) = map.remove(key) {
                entity = Some(v.as_u64().and_then(Entity::try_from_bits).ok_or_else(|| {
                    RpcError::invalid_params(format!("`{key}` must be an entity id (u64 bits)"))
                })?);
            }
        }
    }
    let settings = world
        .get_resource::<WaterSettings>()
        .copied()
        .ok_or_else(no_plugin)?;
    let (entity, body) = body_to_edit(world, entity)?;
    let before = body.look.caustics;
    let after = patched::<WaterCaustics>(&before, &patch, "caustics")?;
    let mut edited = body.clone();
    edited.look.caustics = after;
    edited
        .validate_for_surface()
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    if let Some(mut slot) = world.get_mut::<WaterBody>(entity) {
        *slot = edited;
    }
    let tier = settings.effective_tier(world.get_resource::<regia_render::RenderSettings>());
    Ok(json!({
        "entity": entity.to_bits(),
        "before": before,
        "caustics": after,
        "tier": tier.name(),
        "active": after.active_at(tier),
        "compiled_out": matches!(tier, WaterTier::Low),
    }))
}

/// `water.caustics_stats { depth? }` (ADR-2432): what the caustic passes did (bodies on, tile
/// size, passes recorded, the shaft target), and, once a tile pass has run, the tile read back
/// from the GPU and summarized at `depth` metres (default 1): the mean and largest relative
/// irradiance over the tile (the mean stays near 1 by energy conservation; the largest is the
/// focusing). `F0002` on a bad depth; `F0003` without a water renderer.
#[doc(hidden)]
pub fn caustics_stats(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let depth = match params.get("depth") {
        None => 1.0,
        Some(v) => v
            .as_f64()
            .filter(|d| d.is_finite() && (0.0..=20.0).contains(d))
            .ok_or_else(|| RpcError::invalid_params("`depth` must be a number in 0..=20 (metres)"))?
            as f32,
    };
    let renderer = water_renderer(world)?;
    let settings = world.get_resource::<WaterSettings>().copied();
    let tier = settings.map(|s| s.effective_tier(world.get_resource::<regia_render::RenderSettings>()));
    let list = bodies(world);
    let enabled = list.iter().filter(|(_, b)| b.look.caustics.enabled).count();
    let active = tier.map_or(0, |t| {
        list.iter().filter(|(_, b)| b.look.caustics.active_at(t)).count()
    });
    let first = tier.and_then(|t| list.iter().find(|(_, b)| b.look.caustics.active_at(t)));
    let stats = renderer.caustic_stats();
    let tile = renderer.read_caustic_tile().map(|texels| {
        // Depth in tile lengths of the first active body.
        let length = first
            .map_or(1.5, |(_, b)| b.look.ripple_scale * b.look.caustics.scale)
            .max(0.1);
        let (mean, max) = regia_terrain::water_body::caustics::tile_density_summary(&texels, depth / length);
        json!({ "depth": depth, "tile_length": length, "mean_density": mean, "max_density": max })
    });
    Ok(json!({
        "tier": tier.map(WaterTier::name),
        "compiled_out": tier.is_some_and(|t| matches!(t, WaterTier::Low)),
        "enabled_bodies": enabled,
        "active_bodies": active,
        "passes": stats,
        "tile": tile,
    }))
}

fn parse_xz_ring(value: &Value, label: &str) -> Result<Vec<[f32; 2]>, RpcError> {
    let items = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params(format!("`{label}` must be an array of [x, z] pairs")))?;
    let mut ring = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let pair = item
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| RpcError::invalid_params(format!("`{label}[{i}]` must be [x, z]")))?;
        let x =
            pair[0].as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
                RpcError::invalid_params(format!("`{label}[{i}][0]` must be a finite number"))
            })? as f32;
        let z =
            pair[1].as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
                RpcError::invalid_params(format!("`{label}[{i}][1]` must be a finite number"))
            })? as f32;
        ring.push([x, z]);
    }
    Ok(ring)
}

fn outline_from_patch(current: &WaterShape, patch: &Value) -> Result<WaterShape, RpcError> {
    let obj = patch
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("`outline` must be an object"))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "level" | "points" | "holes" | "flow") {
            return Err(RpcError::invalid_params(format!(
                "unknown outline field `{key}` (expected level, points, holes, flow)"
            )));
        }
    }
    let (mut level, mut outline, mut holes, mut flow) = match current {
        WaterShape::Outline {
            level,
            outline,
            holes,
            flow,
        } => (*level, outline.clone(), holes.clone(), *flow),
        WaterShape::Plane { center, flow, .. } => (center[1], Vec::new(), Vec::new(), *flow),
        WaterShape::Ribbon { points } => (
            points.first().map_or(0.0, |p| p.position[1]),
            Vec::new(),
            Vec::new(),
            [0.0, 0.0],
        ),
        WaterShape::Mesh { vertices, indices } => (
            mesh_shape::mesh_bounds(vertices, indices).map_or(0.0, |(_, hi)| hi[1]),
            Vec::new(),
            Vec::new(),
            [0.0, 0.0],
        ),
    };
    if let Some(v) = obj.get("level") {
        level = v
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| RpcError::invalid_params("`outline.level` must be a finite number"))?
            as f32;
    }
    if let Some(v) = obj.get("points") {
        outline = parse_xz_ring(v, "outline.points")?;
    } else if outline.is_empty() {
        return Err(RpcError::invalid_params(
            "`outline.points` is required when converting a body to an outline lake",
        ));
    }
    if let Some(v) = obj.get("holes") {
        let items = v
            .as_array()
            .ok_or_else(|| RpcError::invalid_params("`outline.holes` must be an array of rings"))?;
        let mut parsed = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            parsed.push(parse_xz_ring(item, &format!("outline.holes[{i}]"))?);
        }
        holes = parsed;
    }
    if let Some(v) = obj.get("flow") {
        let pair = v
            .as_array()
            .filter(|a| a.len() == 2)
            .ok_or_else(|| RpcError::invalid_params("`outline.flow` must be [fx, fz]"))?;
        let fx = pair[0]
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| RpcError::invalid_params("`outline.flow[0]` must be a finite number"))?
            as f32;
        let fz = pair[1]
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| RpcError::invalid_params("`outline.flow[1]` must be a finite number"))?
            as f32;
        flow = [fx, fz];
    }
    Ok(WaterShape::Outline {
        level,
        outline,
        holes,
        flow,
    })
}

/// Reads one finite JSON number as `f32`. The label is built only for the error, so reading a
/// large array formats nothing per number.
fn finite_f32(value: &Value, label: impl FnOnce() -> String) -> Result<f32, RpcError> {
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .map(|n| n as f32)
        .ok_or_else(|| RpcError::invalid_params(format!("`{}` must be a finite number", label())))
}

/// Reads a JSON array of fixed-length number tuples (`[[a, b, ...], ...]`), at most `max` long.
fn parse_tuples<const N: usize>(value: &Value, label: &str, max: usize) -> Result<Vec<[f32; N]>, RpcError> {
    let items = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params(format!("`{label}` must be an array")))?;
    if items.len() > max {
        return Err(RpcError::invalid_params(format!(
            "`{label}` has {} entries (at most {max})",
            items.len()
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let tuple = item
            .as_array()
            .filter(|a| a.len() == N)
            .ok_or_else(|| RpcError::invalid_params(format!("`{label}[{i}]` must hold {N} numbers")))?;
        let mut parsed = [0.0; N];
        for (k, v) in tuple.iter().enumerate() {
            parsed[k] = finite_f32(v, || format!("{label}[{i}][{k}]"))?;
        }
        out.push(parsed);
    }
    Ok(out)
}

/// Builds a mesh shape from a `water.set { mesh }` object: world-space `vertices` ([[x, y, z]]),
/// triangle `indices`, and optional per-vertex `flow` ([[fx, fz]]) and `depth` (meters or null),
/// each as long as `vertices`. The geometry itself is checked by `WaterBody::validate`.
fn mesh_from_patch(patch: &Value) -> Result<WaterShape, RpcError> {
    let obj = patch
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("`mesh` must be an object"))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "vertices" | "indices" | "flow" | "depth") {
            return Err(RpcError::invalid_params(format!(
                "unknown mesh field `{key}` (expected vertices, indices, flow, depth)"
            )));
        }
    }
    let positions = parse_tuples::<3>(
        obj.get("vertices")
            .ok_or_else(|| RpcError::invalid_params("`mesh.vertices` is required"))?,
        "mesh.vertices",
        MAX_MESH_VERTICES,
    )?;
    let raw_indices = obj
        .get("indices")
        .ok_or_else(|| RpcError::invalid_params("`mesh.indices` is required"))?
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`mesh.indices` must be an array of whole numbers"))?;
    if raw_indices.len() > MAX_MESH_TRIANGLES * 3 {
        return Err(RpcError::invalid_params(format!(
            "`mesh.indices` has {} entries (at most {})",
            raw_indices.len(),
            MAX_MESH_TRIANGLES * 3
        )));
    }
    let mut indices = Vec::with_capacity(raw_indices.len());
    for (i, v) in raw_indices.iter().enumerate() {
        indices.push(v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
            RpcError::invalid_params(format!("`mesh.indices[{i}]` must be a whole number ≥ 0"))
        })?);
    }
    let mut vertices: Vec<WaterMeshVertex> = positions.into_iter().map(WaterMeshVertex::at).collect();
    if let Some(v) = obj.get("flow") {
        let flows = parse_tuples::<2>(v, "mesh.flow", MAX_MESH_VERTICES)?;
        if flows.len() != vertices.len() {
            return Err(RpcError::invalid_params(
                "`mesh.flow` must have one [fx, fz] per vertex",
            ));
        }
        for (vertex, flow) in vertices.iter_mut().zip(flows) {
            vertex.flow = flow;
        }
    }
    if let Some(v) = obj.get("depth") {
        let depths = v
            .as_array()
            .filter(|a| a.len() == vertices.len())
            .ok_or_else(|| {
                RpcError::invalid_params("`mesh.depth` must have one depth (or null) per vertex")
            })?;
        for (i, (vertex, d)) in vertices.iter_mut().zip(depths).enumerate() {
            vertex.depth = match d {
                Value::Null => None,
                d => Some(finite_f32(d, || format!("mesh.depth[{i}]"))?),
            };
        }
    }
    Ok(WaterShape::Mesh { vertices, indices })
}

/// `water.set`: any of `enabled`, `tier` (auto | low | high | ultra), `debug`, `running`, `tick`,
/// `terrain_planes`; and, for one body (`entity`, default the first), `look` (a field patch),
/// `ice` (a field patch over the current or default shelf, or `false` to remove it) and `swell`
/// (a field patch over the current or default swell, `waves` replaced whole, or `false` to remove
/// it), `outline` (reshape as an outline lake) or `mesh` (reshape as a triangle mesh, ADR-14610).
/// Every change is validated before any is applied. Returns the state before and after.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_object() && !params.is_null() {
        return Err(RpcError::invalid_params("params must be an object"));
    }
    let enabled = bool_param(params, "enabled")?;
    let running = bool_param(params, "running")?;
    let terrain_planes = bool_param(params, "terrain_planes")?;
    let shore = bool_param(params, "shore")?;
    let shore_refraction = bool_param(params, "shore_refraction")?;
    let ocean_draw = bool_param(params, "ocean_draw")?;
    let underwater = bool_param(params, "underwater")?;
    let ring_culling = bool_param(params, "ring_culling")?;
    let ring_snap = bool_param(params, "ring_snap")?;
    let queries_follow_tier = bool_param(params, "queries_follow_tier")?;
    let wake = bool_param(params, "wake")?;
    let dry_half_life_s = f32_param_opt(params, "dry_half_life_s")?;
    if dry_half_life_s.is_some_and(|s| s < 0.0) {
        return Err(RpcError::invalid_params(
            "`dry_half_life_s` must be a number of seconds ≥ 0 (0 turns the dry-off off)",
        ));
    }
    let gpu_timing = match params.get("gpu_timing") {
        None => None,
        Some(v) => Some(v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
            RpcError::invalid_params("`gpu_timing` must be a whole number of frames ≥ 0 (0 stops)")
        })?),
    };
    let tier = match str_param(params, "tier")? {
        None => None,
        Some("auto") => Some(None),
        Some(name) => Some(Some(WaterTier::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!("unknown tier `{name}` (auto | low | high | ultra)"))
        })?)),
    };
    let debug = match str_param(params, "debug")? {
        None => None,
        Some(name) => Some(WaterDebug::from_name(name).ok_or_else(|| {
            let names: Vec<&str> = WaterDebug::ALL.iter().map(|d| d.name()).collect();
            RpcError::invalid_params(format!("unknown debug view `{name}` ({})", names.join(" | ")))
        })?),
    };
    let tick = match params.get("tick") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| RpcError::invalid_params("`tick` must be a whole number ≥ 0"))?,
        ),
    };
    // The body's own tier (ADR-14609): `auto` follows the plugin's.
    let body_tier = match str_param(params, "body_tier")? {
        None => None,
        Some("auto") => Some(None),
        Some(name) => Some(Some(WaterTier::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!("unknown body_tier `{name}` (auto | low | high | ultra)"))
        })?)),
    };
    let look_patch = params.get("look");
    let ice_patch = params.get("ice");
    let swell_patch = params.get("swell");
    let ocean_patch = params.get("ocean");
    let sea_patch = params.get("sea");
    let outline_patch = params.get("outline");
    let mesh_patch = params.get("mesh");
    if outline_patch.is_some() && mesh_patch.is_some() {
        return Err(RpcError::invalid_params("pass `outline` or `mesh`, not both"));
    }
    let entity_param = entity_param(params)?;
    let body_edit = look_patch.is_some()
        || body_tier.is_some()
        || ice_patch.is_some()
        || swell_patch.is_some()
        || ocean_patch.is_some()
        || sea_patch.is_some()
        || outline_patch.is_some()
        || mesh_patch.is_some();
    if entity_param.is_some() && !body_edit {
        return Err(RpcError::invalid_params(
            "`entity` selects the body `look`, `body_tier`, `ice`, `swell`, `ocean`, `sea`, `outline` or `mesh` edits",
        ));
    }
    if [
        enabled.is_some(),
        running.is_some(),
        tier.is_some(),
        debug.is_some(),
        tick.is_some(),
        terrain_planes.is_some(),
        shore.is_some(),
        shore_refraction.is_some(),
        ocean_draw.is_some(),
        underwater.is_some(),
        ring_culling.is_some(),
        ring_snap.is_some(),
        queries_follow_tier.is_some(),
        wake.is_some(),
        dry_half_life_s.is_some(),
        gpu_timing.is_some(),
        body_edit,
    ]
    .iter()
    .all(|set| !set)
    {
        return Err(RpcError::invalid_params(
            "pass any of enabled, tier, debug, running, tick, terrain_planes, shore, shore_refraction, ocean_draw, underwater, ring_culling, ring_snap, queries_follow_tier, wake, dry_half_life_s, gpu_timing, look, body_tier, ice, swell, ocean, sea, outline, mesh",
        ));
    }
    let settings = world
        .get_resource::<WaterSettings>()
        .copied()
        .ok_or_else(no_plugin)?;
    let before = state(world)?;

    // Validate the body edit before applying anything.
    let mut new_body: Option<(Entity, WaterBody)> = None;
    let mut new_sea: Option<(Entity, Option<WeatherSea>)> = None;
    if body_edit {
        let (entity, body) = body_to_edit(world, entity_param)?;
        let mut edited = body.clone();
        if let Some(patch) = look_patch {
            edited.look = look_patched(&body.look, patch)?;
        }
        if let Some(tier) = body_tier {
            edited.tier = tier;
        }
        match ice_patch {
            None => {}
            Some(Value::Bool(false)) => edited.ice = None,
            Some(patch) => {
                edited.ice = Some(patched::<IceShelf>(&body.ice.unwrap_or_default(), patch, "ice")?)
            }
        }
        match swell_patch {
            None => {}
            Some(Value::Bool(false)) => edited.swell = None,
            Some(patch) => edited.swell = Some(swell_from_patch(body.swell.as_ref(), patch)?),
        }
        match ocean_patch {
            None => {}
            Some(Value::Bool(false)) => edited.ocean = None,
            Some(patch) => {
                edited.ocean = Some(patched::<FftOcean>(
                    &body.ocean.unwrap_or_default(),
                    patch,
                    "ocean",
                )?)
            }
        }
        if let Some(patch) = outline_patch {
            edited.shape = outline_from_patch(&edited.shape, patch)?;
        }
        if let Some(patch) = mesh_patch {
            edited.shape = mesh_from_patch(patch)?;
        }
        edited
            .validate_for_surface()
            .map_err(|e| RpcError::invalid_params(e.to_string()))?;
        match sea_patch {
            None => {}
            Some(Value::Bool(false)) => new_sea = Some((entity, None)),
            Some(patch) => {
                if !matches!(edited.shape, WaterShape::Plane { .. }) {
                    return Err(RpcError::invalid_params("`sea` needs a plane body"));
                }
                let current = world.get::<WeatherSea>(entity).copied().unwrap_or_default();
                let sea = patched::<WeatherSea>(&current, patch, "sea")?;
                if !(sea.fetch.is_finite() && (MIN_FETCH..=1.0).contains(&sea.fetch)) {
                    return Err(RpcError::invalid_params(format!(
                        "`sea.fetch` must be {MIN_FETCH}..=1"
                    )));
                }
                if !(1..=MAX_SWELL_WAVES).contains(&sea.waves) {
                    return Err(RpcError::invalid_params(format!(
                        "`sea.waves` must be 1..={MAX_SWELL_WAVES}"
                    )));
                }
                new_sea = Some((entity, Some(sea)));
            }
        }
        new_body = Some((entity, edited));
    }

    let mut next = settings;
    if let Some(enabled) = enabled {
        next.enabled = enabled;
    }
    if let Some(tier) = tier {
        next.tier = tier;
    }
    if let Some(debug) = debug {
        next.debug = debug;
    }
    if let Some(terrain_planes) = terrain_planes {
        next.terrain_planes = terrain_planes;
    }
    if let Some(shore) = shore {
        next.shore = shore;
    }
    if let Some(shore_refraction) = shore_refraction {
        next.shore_refraction = shore_refraction;
    }
    if let Some(ocean_draw) = ocean_draw {
        next.ocean_draw = ocean_draw;
    }
    if let Some(underwater) = underwater {
        next.underwater = underwater;
    }
    if let Some(ring_culling) = ring_culling {
        next.ring_culling = ring_culling;
    }
    if let Some(ring_snap) = ring_snap {
        next.ring_snap = ring_snap;
    }
    if let Some(queries_follow_tier) = queries_follow_tier {
        next.queries_follow_tier = queries_follow_tier;
    }
    if let Some(wake) = wake {
        next.wake = wake;
    }
    if let Some(dry_half_life_s) = dry_half_life_s {
        next.dry_half_life_s = dry_half_life_s;
    }
    if let Some(gpu_timing) = gpu_timing {
        next.gpu_timing = gpu_timing;
    }
    world.insert_resource(next);
    if running.is_some() || tick.is_some() {
        let mut clock = world.get_resource::<WaterClock>().copied().unwrap_or_default();
        if let Some(running) = running {
            clock.running = running;
        }
        if let Some(tick) = tick {
            clock.tick = tick;
        }
        world.insert_resource(clock);
    }
    if let Some((entity, body)) = new_body
        && let Some(mut slot) = world.get_mut::<WaterBody>(entity)
    {
        *slot = body;
    }
    if let Some((entity, sea)) = new_sea {
        match sea {
            Some(sea) => {
                world.entity_mut(entity).insert(sea);
            }
            None => {
                world.entity_mut(entity).remove::<WeatherSea>();
            }
        }
    }
    let after = state(world)?;
    Ok(json!({ "before": before, "after": after }))
}

fn swash_config_json(cfg: &SwashConfig) -> Value {
    json!({
        "origin": cfg.origin,
        "strip_size": cfg.strip_size,
        "cell_size": cfg.cell_size,
        "yaw": cfg.yaw,
        "edge_margin": cfg.edge_margin,
        "grid_size": cfg.grid_size(),
        "sea_level": cfg.sea_level,
        "gravity": cfg.gravity,
        "manning": cfg.manning,
        "calm": cfg.calm,
        "rim_width": cfg.rim_width,
        "rim_edges": cfg.rim_edges,
        "foam_gain": cfg.foam_gain,
        "foam_life": cfg.foam_life,
        "wet_dry_seconds": cfg.wet_dry_seconds,
        "wave_amplitude": cfg.wave_amplitude,
        "wave_period": cfg.wave_period,
        "wave_dir": cfg.wave_dir,
        "wave_variation": cfg.wave_variation,
        "wave_seed": cfg.wave_seed,
        "breaking_index": cfg.breaking_index,
    })
}

/// The bed source as reported by the swash methods: the kind and its small parameters, never the
/// grid's heights.
fn swash_bed_json(bed: &SwashBed) -> Value {
    match bed {
        SwashBed::Slope { slope } => json!({ "source": bed.kind(), "slope": slope }),
        SwashBed::Grid(grid) => json!({
            "source": bed.kind(),
            "origin": grid.origin(),
            "spacing": grid.spacing(),
            "size": grid.size(),
        }),
        SwashBed::Terrain | SwashBed::Function(_) => json!({ "source": bed.kind() }),
    }
}

/// Parses the `bed` parameter of `water.swash_set_strip`.
fn swash_bed_param(params: &Value) -> Result<Option<SwashBed>, RpcError> {
    let Some(bed) = params.get("bed") else {
        return Ok(None);
    };
    let required = |name: &str| RpcError::invalid_params(format!("`bed.{name}` is required for this source"));
    let source = bed.get("source").and_then(Value::as_str).ok_or_else(|| {
        RpcError::invalid_params("`bed` must be an object with a `source` of terrain, slope or grid")
    })?;
    match source {
        "terrain" => Ok(Some(SwashBed::Terrain)),
        "slope" => {
            let slope = f32_param_opt(bed, "slope")?.ok_or_else(|| required("slope"))?;
            Ok(Some(SwashBed::Slope { slope }))
        }
        "grid" => {
            let origin = vec2_param_opt(bed, "origin")?.ok_or_else(|| required("origin"))?;
            let spacing = vec2_param_opt(bed, "spacing")?.ok_or_else(|| required("spacing"))?;
            let bad_size = || RpcError::invalid_params("`bed.size` must be [nx, nz] sample counts");
            let size = bed.get("size").and_then(Value::as_array).ok_or_else(bad_size)?;
            let side = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
            let size = match size.as_slice() {
                [nx, nz] => side(nx).zip(side(nz)).map(|(nx, nz)| [nx, nz]),
                _ => None,
            }
            .ok_or_else(bad_size)?;
            let bad_heights = || RpcError::invalid_params("`bed.heights` must be an array of numbers");
            let heights = bed
                .get("heights")
                .and_then(Value::as_array)
                .ok_or_else(bad_heights)?
                .iter()
                .map(|h| h.as_f64().map(|h| h as f32))
                .collect::<Option<Vec<f32>>>()
                .ok_or_else(bad_heights)?;
            SwashBedGrid::new(origin, spacing, size, heights)
                .map(|grid| Some(SwashBed::Grid(grid)))
                .map_err(|e| RpcError::invalid_params(format!("invalid swash bed: {e}")))
        }
        "function" => Err(RpcError::invalid_params(
            "a `function` bed comes from host code only (SwashSettings::set_bed); send a `grid` instead",
        )),
        other => Err(RpcError::invalid_params(format!(
            "unknown bed source `{other}`; use terrain, slope or grid"
        ))),
    }
}

fn swash_no_plugin() -> RpcError {
    RpcError::not_found(
        "no SwashSettings resource in this app",
        "add regia_terrain::WaterPlugin (it inserts SwashSettings and SwashWetnessMask)",
    )
}

fn vec2_param_opt(params: &Value, name: &str) -> Result<Option<[f32; 2]>, RpcError> {
    let Some(v) = params.get(name) else {
        return Ok(None);
    };
    let arr = v
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be [x, z]")))?;
    let x = arr[0]
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite())
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}[0]` must be a finite number")))?;
    let z = arr[1]
        .as_f64()
        .map(|n| n as f32)
        .filter(|n| n.is_finite())
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}[1]` must be a finite number")))?;
    Ok(Some([x, z]))
}

fn f32_param_opt(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    let Some(v) = params.get(name) else {
        return Ok(None);
    };
    let n = v
        .as_f64()
        .map(|x| x as f32)
        .filter(|x| x.is_finite())
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a finite number")))?;
    Ok(Some(n))
}

fn bool_param_opt(params: &Value, name: &str) -> Result<Option<bool>, RpcError> {
    let Some(v) = params.get(name) else {
        return Ok(None);
    };
    v.as_bool()
        .map(Some)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a boolean")))
}

/// `water.swash_enable { enabled, reset?, paused? }`: turns the shallow-water swash solver on or
/// off, optionally pausing or scheduling a reset to still sea level (ADR-16505).
#[doc(hidden)]
pub fn swash_enable(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::invalid_params("`enabled` (boolean) is required"))?;
    let reset = bool_param_opt(params, "reset")?;
    let paused = bool_param_opt(params, "paused")?;
    let mut settings = world
        .get_resource::<SwashSettings>()
        .cloned()
        .ok_or_else(swash_no_plugin)?;
    let before = json!({
        "enabled": settings.enabled,
        "paused": settings.paused,
        "generation": settings.generation,
    });
    if settings.enabled != enabled {
        settings.enabled = enabled;
        settings.generation = settings.generation.wrapping_add(1);
    }
    if let Some(p) = paused {
        settings.paused = p;
    }
    if reset == Some(true) {
        settings.reset_requested = true;
    }
    let reply = json!({
        "before": before,
        "enabled": settings.enabled,
        "paused": settings.paused,
        "generation": settings.generation,
        "reset_requested": settings.reset_requested,
        "bed": swash_bed_json(&settings.bed),
        "bed_revision": settings.bed_revision,
        "config": swash_config_json(&settings.config),
    });
    world.insert_resource(settings);
    Ok(reply)
}

/// `water.swash_set_strip { origin?, strip_size?, cell_size?, bed?, ... }`: updates the shore strip
/// geometry, bed source and shallow-water / surf parameters, validates before applying, and bumps
/// the swash generation, and the bed revision with a `bed` (ADR-16505).
#[doc(hidden)]
pub fn swash_set_strip(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut settings = world
        .get_resource::<SwashSettings>()
        .cloned()
        .ok_or_else(swash_no_plugin)?;
    let before = json!({
        "enabled": settings.enabled,
        "generation": settings.generation,
        "bed": swash_bed_json(&settings.bed),
        "bed_revision": settings.bed_revision,
        "config": swash_config_json(&settings.config),
    });
    let bed = swash_bed_param(params)?;
    let mut cfg = settings.config;
    if let Some(v) = vec2_param_opt(params, "origin")? {
        cfg.origin = v;
    }
    if let Some(v) = vec2_param_opt(params, "strip_size")? {
        cfg.strip_size = v;
    }
    if let Some(v) = f32_param_opt(params, "cell_size")? {
        cfg.cell_size = v;
    }
    if let Some(v) = f32_param_opt(params, "yaw")? {
        cfg.yaw = v;
    }
    if let Some(v) = vec2_param_opt(params, "edge_margin")? {
        cfg.edge_margin = v;
    }
    if let Some(v) = f32_param_opt(params, "sea_level")? {
        cfg.sea_level = v;
    }
    if let Some(v) = f32_param_opt(params, "manning")? {
        cfg.manning = v;
    }
    if let Some(v) = f32_param_opt(params, "calm")? {
        cfg.calm = v;
    }
    if let Some(v) = f32_param_opt(params, "rim_width")? {
        cfg.rim_width = v;
    }
    if let Some(v) = params.get("rim_edges") {
        let bits = v
            .as_u64()
            .filter(|b| *b <= 15)
            .ok_or_else(|| RpcError::invalid_params("`rim_edges` must be an integer bitmask in 0..=15"))?;
        cfg.rim_edges = bits as u32;
    }
    if let Some(v) = f32_param_opt(params, "foam_gain")? {
        cfg.foam_gain = v;
    }
    if let Some(v) = f32_param_opt(params, "foam_life")? {
        cfg.foam_life = v;
    }
    if let Some(v) = f32_param_opt(params, "wet_dry_seconds")? {
        cfg.wet_dry_seconds = v;
    }
    if let Some(v) = f32_param_opt(params, "wave_amplitude")? {
        cfg.wave_amplitude = v;
    }
    if let Some(v) = f32_param_opt(params, "wave_period")? {
        cfg.wave_period = v;
    }
    if let Some(v) = vec2_param_opt(params, "wave_dir")? {
        cfg.wave_dir = v;
    }
    if let Some(v) = f32_param_opt(params, "wave_variation")? {
        cfg.wave_variation = v;
    }
    if let Some(v) = params.get("wave_seed") {
        let seed = v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| RpcError::invalid_params("`wave_seed` must be an unsigned 32-bit integer"))?;
        cfg.wave_seed = seed;
    }
    if let Some(v) = f32_param_opt(params, "breaking_index")? {
        cfg.breaking_index = v;
    }
    if bool_param_opt(params, "align_to_shore")? == Some(true) {
        let mut q = world.query::<&WaterShore>();
        if let Some(shore) = q.iter(world).next() {
            cfg.align_to_shore_field(&shore.field);
        }
    }
    cfg.validate()
        .map_err(|e| RpcError::invalid_params(format!("invalid swash strip config: {e}")))?;

    if let Some(en) = bool_param_opt(params, "enabled")? {
        settings.enabled = en;
    }
    if bool_param_opt(params, "reset")? == Some(true) {
        settings.reset_requested = true;
    }
    settings.config = cfg;
    settings.generation = settings.generation.wrapping_add(1);
    if let Some(bed) = bed {
        settings.set_bed(bed);
    }

    let reply = json!({
        "before": before,
        "enabled": settings.enabled,
        "generation": settings.generation,
        "grid_size": cfg.grid_size(),
        "bed": swash_bed_json(&settings.bed),
        "bed_revision": settings.bed_revision,
        "config": swash_config_json(&cfg),
    });
    world.insert_resource(settings);
    Ok(reply)
}

/// `water.swash_stats { readback? }`: reports swash strip configuration, wetness mask format and
/// metadata, and live GPU solver statistics (ADR-16505).
#[doc(hidden)]
pub fn swash_stats(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let readback = bool_param_opt(params, "readback")?.unwrap_or(false);
    let settings = world.get_resource::<SwashSettings>().cloned();
    let wetness = world.get_resource::<SwashWetnessMask>().cloned();
    let renderer = world.get_resource::<WaterState>().map(|s| s.renderer.clone());
    let stats: SwashStats = match (&renderer, readback) {
        (Some(r), true) if settings.as_ref().is_some_and(|s| s.enabled) => r
            .swash_stats_readback()
            .map_err(|e| RpcError::internal(format!("swash readback failed: {e}")))?,
        (Some(r), _) => r.swash_stats(),
        (None, _) => SwashStats {
            enabled: settings.as_ref().is_some_and(|s| s.enabled),
            grid_size: settings.as_ref().map_or([0, 0], |s| s.config.grid_size()),
            strip_size: settings.as_ref().map_or([0.0, 0.0], |s| s.config.strip_size),
            cell_size: settings.as_ref().map_or(0.0, |s| s.config.cell_size),
            ..SwashStats::default()
        },
    };
    let stats_val = serde_json::to_value(stats)
        .map_err(|e| RpcError::internal(format!("swash stats serialization failed: {e}")))?;
    Ok(json!({
        "plugin": settings.is_some(),
        "renderer": renderer.is_some(),
        "enabled": settings.as_ref().map(|s| s.enabled),
        "paused": settings.as_ref().map(|s| s.paused),
        "generation": settings.as_ref().map(|s| s.generation),
        "deterministic_sim_path": false,
        "bed": settings.as_ref().map(|s| swash_bed_json(&s.bed)),
        "bed_revision": settings.as_ref().map(|s| s.bed_revision),
        "config": settings.as_ref().map(|s| swash_config_json(&s.config)),
        "wetness_mask": wetness.map(|m| json!({
            "format": "Rg32Float",
            "channels": ["wetness_01", "last_wet_time_s"],
            "origin": m.origin,
            "yaw": m.yaw,
            "grid_size": m.grid_size,
            "cell_size": m.cell_size,
            "sim_time_s": m.sim_time_s,
            "gpu_ready": m.texture_view.is_some(),
        })),
        "stats": stats_val,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{RibbonPoint, WaterPlugin, WaterRenderer};

    #[test]
    fn mesh_patch_errors_name_the_bad_number() {
        let message = |patch: Value| match mesh_from_patch(&patch) {
            Ok(shape) => panic!("refused patch parsed: {shape:?}"),
            Err(err) => err.message,
        };
        let bad_vertex = json!({ "vertices": [[0, 0, 0], [1, 0, "x"], [0, 0, 1]], "indices": [0, 1, 2] });
        assert_eq!(
            message(bad_vertex),
            "`mesh.vertices[1][2]` must be a finite number"
        );
        let bad_depth = json!({
            "vertices": [[0, 0, 0], [1, 0, 0], [0, 0, 1]],
            "indices": [0, 1, 2],
            "depth": [1.0, null, "deep"]
        });
        assert_eq!(message(bad_depth), "`mesh.depth[2]` must be a finite number");
    }

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let points = (0..4)
            .map(|i| RibbonPoint {
                position: [i as f32 * 2.0, 5.0 - 0.05 * i as f32, 0.0],
                width: 1.4,
                depth: 0.12,
                speed: None,
            })
            .collect();
        app.world_mut()
            .spawn(WaterBody::ribbon(points, WaterLook::clear_stream()));
        app
    }

    #[test]
    fn state_lists_the_stream_and_the_clock() {
        let mut app = app();
        let state = state(app.world_mut()).expect("state");
        assert_eq!(state["plugin"], json!(true));
        assert_eq!(state["tier"], json!("high"));
        assert_eq!(state["bodies"][0]["shape"]["kind"], json!("ribbon"));
        assert_eq!(state["bodies"][0]["shape"]["points"], json!(4));
        let drop = state["bodies"][0]["shape"]["drop_m"].as_f64().expect("drop");
        assert!((drop - 0.15).abs() < 1.0e-4);
        assert_eq!(state["clock"]["tick"], json!(0));
    }

    #[test]
    fn probe_reports_flow_inside_and_null_outside() {
        let mut app = app();
        let out = probe(app.world_mut(), &json!({ "at": [[3.0, 0.0], [3.0, 5.0]] })).expect("probe");
        let inside = &out["probes"][0];
        assert!(inside["body"].is_u64());
        assert!(inside["speed"].as_f64().expect("speed") > 0.1);
        assert!(inside["froude"].as_f64().is_some());
        assert!(out["probes"][1]["body"].is_null());
        assert!(probe(app.world_mut(), &json!({ "at": [[f64::MAX, "x"]] })).is_err());
        let too_many: Vec<Value> = (0..65).map(|_| json!([0.0, 0.0])).collect();
        assert!(probe(app.world_mut(), &json!({ "at": too_many })).is_err());
    }

    #[test]
    fn set_switches_tier_debug_clock_and_edits_the_look() {
        let mut app = app();
        let out = set(
            app.world_mut(),
            &json!({ "tier": "low", "debug": "normal", "running": false, "tick": 600, "look": { "roughness": 0.2 }, "ice": {} }),
        )
        .expect("set");
        assert_eq!(out["after"]["tier"], json!("low"));
        assert_eq!(out["after"]["forced_tier"], json!("low"));
        assert_eq!(out["after"]["debug"], json!("normal"));
        assert_eq!(out["after"]["clock"]["tick"], json!(600));
        assert_eq!(out["after"]["clock"]["running"], json!(false));
        let rough = out["after"]["bodies"][0]["look"]["roughness"]
            .as_f64()
            .expect("roughness");
        assert!((rough - 0.2).abs() < 1.0e-6);
        assert!(out["after"]["bodies"][0]["ice"].is_object());
        // Back to auto, ice off.
        let out = set(app.world_mut(), &json!({ "tier": "auto", "ice": false })).expect("set");
        assert_eq!(out["after"]["forced_tier"], Value::Null);
        assert!(out["after"]["bodies"][0]["ice"].is_null());
        // Bad values change nothing.
        assert!(set(app.world_mut(), &json!({ "look": { "roughness": -1.0 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "look": { "colour": 1.0 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "tier": "max" })).is_err());
        assert!(set(app.world_mut(), &json!({})).is_err());
        let state = state(app.world_mut()).expect("state");
        let rough = state["bodies"][0]["look"]["roughness"]
            .as_f64()
            .expect("roughness");
        assert!((rough - 0.2).abs() < 1.0e-6);
    }

    /// An ocean starts at glitter 0.25. A `look` patch that omits `glitter` keeps it, and an
    /// explicit 0 stays 0 (ADR-16468).
    #[test]
    fn set_glitter_keeps_an_explicit_zero_and_an_unpatched_ocean() {
        let mut ocean = sea_app();
        let glitter = state(ocean.world_mut()).expect("state")["bodies"][0]["look"]["glitter"]
            .as_f64()
            .expect("glitter");
        assert!((glitter - 0.25).abs() < 1.0e-6);
        let patched = set(ocean.world_mut(), &json!({ "look": { "roughness": 0.2 } })).expect("set");
        let kept = patched["after"]["bodies"][0]["look"]["glitter"]
            .as_f64()
            .expect("glitter");
        assert!(
            (kept - 0.25).abs() < 1.0e-6,
            "omitting glitter keeps the ocean value"
        );
        let zero = set(ocean.world_mut(), &json!({ "look": { "glitter": 0.0 } })).expect("set");
        let off = zero["after"]["bodies"][0]["look"]["glitter"]
            .as_f64()
            .expect("glitter");
        assert!(off.abs() < 1.0e-6, "an explicit 0 stays 0");
        // A stream starts at 0.
        let mut stream = app();
        let stream_glitter = state(stream.world_mut()).expect("state")["bodies"][0]["look"]["glitter"]
            .as_f64()
            .expect("glitter");
        assert!(stream_glitter.abs() < 1.0e-6);
    }

    fn sea_app() -> App {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        app.world_mut().spawn(WaterBody::plane(
            [0.0, 2.0, 0.0],
            [200.0, 200.0],
            WaterLook::ocean(),
        ));
        app
    }

    #[test]
    fn shore_swell_agent_toggles_the_same_beach_for_surfaces_and_rays() {
        use regia_terrain::water_body::ShoreBakeDesc;
        let mut app = sea_app();
        let sea = bodies(app.world_mut())[0].0;
        let field = ShoreField::bake(
            &ShoreBakeDesc {
                level: 2.0,
                min: [-12.0; 2],
                max: [12.0; 2],
                cell: 0.25,
                period: 8.0,
            },
            |x, _| 2.0 + x / 8.0,
        )
        .expect("bank");
        app.world_mut().entity_mut(sea).insert(WaterShore {
            field: Arc::new(field),
            period: 8.0,
        });
        let at = json!({"at":[[0.25,0.0]]});
        let ray = json!({"origin":[0.25,5.0,0.0],"direction":[0.0,-1.0,0.0]});
        set(app.world_mut(),&json!({"tick":0,"swell":{"waves":[{"wavelength":24.0,"height":1.0,"direction":[1.0,0.0],"steepness":0.2,"phase":1.5}]}})).expect("wave");
        assert!(surface(app.world_mut(), &at).expect("sand")["points"][0]["body"].is_null());
        let after = set(app.world_mut(), &json!({"shore_refraction":true})).expect("turn");
        assert_eq!(after["after"]["shore_refraction"], true);
        let sheet = surface(app.world_mut(), &at).expect("surface");
        let hit = raycast(app.world_mut(), &ray).expect("ray");
        assert_eq!(hit["hit"], true);
        assert_eq!(sheet["points"][0]["height"], hit["point"][1]);
        assert!(sheet["points"][0]["depth_m"].as_f64().is_some_and(|d| d > 0.0));
        set(app.world_mut(), &json!({"shore_refraction":false})).expect("reset");
        assert_eq!(raycast(app.world_mut(), &ray).expect("sand")["hit"], false);
    }

    #[test]
    fn shore_swell_agent_edits_waves_without_filling_an_island() {
        let mut app = sea_app();
        let result = set(
            app.world_mut(),
            &json!({
                "outline":{"points":[[0,0],[20,0],[20,20],[0,20]],"holes":[[[3,3],[6,3],[6,6],[3,6]]]},
                "swell":{"open_sea":{"height":1.2,"wavelength":24.0,"count":4}}
            }),
        )
        .expect("wavy lake");
        assert_eq!(result["after"]["bodies"][0]["swell"]["active"], true);
        for mode in ["fft", "swell"] {
            let result = set_mode(app.world_mut(), &json!({"mode":mode})).expect("mode");
            assert_eq!(result["mode"], mode);
            let s = surface(app.world_mut(), &json!({"at":[[4,4],[10,10]]})).expect("surface");
            assert!(s["points"][0]["body"].is_null());
            assert!(s["points"][1]["height"].is_number());
            assert_eq!(s["points"][1]["rest"], json!([10.0, 10.0]));
        }
    }

    /// `water.set { wake: false }` ignores the wake field in `water.surface`, so the agent query
    /// and the `WaterQuery` the buoyancy reads stay in step.
    #[test]
    fn wake_switch_ignores_the_field_in_surface() {
        let mut app = sea_app();
        app.world_mut()
            .resource_mut::<WakeField>()
            .inject([0.0, 0.0], [1.0, 0.0], 3.0, 1.0, 0);
        let on = surface(app.world_mut(), &json!({ "at": [[0.0, 0.0]] })).expect("surface");
        assert_ne!(
            on["points"][0]["height"].as_f64().expect("height"),
            2.0,
            "a live wake disturbs the surface"
        );
        set(app.world_mut(), &json!({ "wake": false })).expect("set");
        let off = surface(app.world_mut(), &json!({ "at": [[0.0, 0.0]] })).expect("surface");
        assert_eq!(
            off["points"][0]["height"].as_f64().expect("height"),
            2.0,
            "the wake switch ignores the field"
        );
    }

    /// A swell put on by `water.set` shows in `water.state`, moves the surface `water.surface`
    /// answers, and a fold-over swell is refused without changing anything.
    #[test]
    fn swell_set_state_and_surface() {
        let mut app = sea_app();
        let flat = surface(app.world_mut(), &json!({ "at": [[3.0, 4.0]] })).expect("surface");
        assert_eq!(flat["points"][0]["height"], json!(2.0));
        assert_eq!(flat["points"][0]["normal"], json!([0.0, 1.0, 0.0]));
        let out = set(
            app.world_mut(),
            &json!({ "tick": 300, "swell": { "waves": [
                { "wavelength": 30.0, "height": 1.5, "direction": [1.0, 0.0], "steepness": 0.7 },
                { "wavelength": 11.0, "height": 0.4, "direction": [0.3, 1.0] }
            ] } }),
        )
        .expect("set swell");
        let swell = &out["after"]["bodies"][0]["swell"];
        assert_eq!(swell["waves"], json!(2));
        assert_eq!(swell["active"], json!(true));
        assert!(out["before"]["bodies"][0]["swell"].is_null());
        let at: Vec<Value> = (0..8).map(|i| json!([i as f64 * 3.7, 1.0])).collect();
        let waved = surface(app.world_mut(), &json!({ "at": at })).expect("surface");
        let heights: Vec<f64> = waved["points"]
            .as_array()
            .expect("points")
            .iter()
            .map(|p| p["height"].as_f64().expect("height"))
            .collect();
        assert!(heights.iter().any(|h| (h - 2.0).abs() > 0.2), "{heights:?}");
        assert!(
            heights.iter().all(|h| (h - 2.0).abs() <= 0.95 + 1.0e-3),
            "{heights:?}"
        );
        assert!(waved["points"][0]["miss_m"].as_f64().expect("miss") < 1.0e-3);
        // Folding crests are refused; the swell stays.
        let err = set(
            app.world_mut(),
            &json!({ "swell": { "waves": [{ "wavelength": 5.0, "height": 4.0, "direction": [1.0, 0.0], "steepness": 1.0 }] } }),
        );
        assert!(err.is_err());
        let state = state(app.world_mut()).expect("state");
        assert_eq!(state["bodies"][0]["swell"]["waves"], json!(2));
        // Unknown swell fields are refused; `false` removes the swell.
        assert!(set(app.world_mut(), &json!({ "swell": { "chop": 1.0 } })).is_err());
        let off = set(app.world_mut(), &json!({ "swell": false })).expect("off");
        assert!(off["after"]["bodies"][0]["swell"].is_null());
        // `open_sea` builds a spread; other fields patch over it; bad numbers are refused.
        let sea = set(
            app.world_mut(),
            &json!({ "swell": { "open_sea": { "direction": [1.0, 0.5], "height": 2.0, "wavelength": 45.0, "count": 12 }, "crest_foam": 2.0 } }),
        )
        .expect("open sea");
        let swell = &sea["after"]["bodies"][0]["swell"];
        assert_eq!(swell["waves"], json!(12));
        assert_eq!(swell["crest_foam"], json!(2.0));
        assert!(
            set(
                app.world_mut(),
                &json!({ "swell": { "open_sea": { "height": 2.0 } } })
            )
            .is_err()
        );
        assert!(
            set(
                app.world_mut(),
                &json!({ "swell": { "open_sea": { "height": 99.0, "wavelength": 10.0 } } })
            )
            .is_err()
        );
        assert!(set(app.world_mut(), &json!({ "swell": { "open_sea": 3 } })).is_err());
        // audit-seq (Low): a fractional count was truncated (1.9 built one wave) and succeeded.
        for count in [json!(1.9), json!(12.5), json!(0.5)] {
            let error = set(
                app.world_mut(),
                &json!({ "swell": { "open_sea": { "height": 2.0, "wavelength": 45.0, "count": count } } }),
            )
            .expect_err("fractional count");
            assert!(error.message.contains("count"), "{}", error.message);
        }
        let whole = set(
            app.world_mut(),
            &json!({ "swell": { "open_sea": { "height": 2.0, "wavelength": 45.0, "count": 2.0 } } }),
        )
        .expect("2.0 is whole");
        assert_eq!(whole["after"]["bodies"][0]["swell"]["waves"], json!(2));
    }

    /// A ray from above hits the level sea at the expected distance; one pointing away misses;
    /// a zero direction is refused.
    #[test]
    fn raycast_hits_the_surface() {
        let mut app = sea_app();
        let hit = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 12.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(hit["hit"], json!(true));
        let d = hit["distance"].as_f64().expect("distance");
        assert!((d - 10.0).abs() < 1.0e-3, "{hit}");
        assert_eq!(hit["from_below"], json!(false));
        let miss = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 12.0, 0.0], "direction": [0.0, 1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(miss["hit"], json!(false));
        assert!(
            raycast(
                app.world_mut(),
                &json!({ "origin": [0.0, 1.0, 0.0], "direction": [0.0, 0.0, 0.0] })
            )
            .is_err()
        );
        assert!(raycast(app.world_mut(), &json!({ "direction": [0.0, -1.0, 0.0] })).is_err());
        assert!(
            raycast(
                app.world_mut(),
                &json!({ "origin": [0.0, 1.0, 0.0], "direction": [0.0, -1.0, 0.0], "max_distance": -1.0 })
            )
            .is_err()
        );
    }

    /// `water.set { dry_half_life_s }` shows in the state, 0 is accepted and a refused value changes
    /// nothing; `water.wetness` lists wet values in entity order, filters by entity and refuses an
    /// entity without one.
    #[test]
    fn dry_half_life_and_wetness_read() {
        let mut app = app();
        let st = state(app.world_mut()).expect("state");
        assert_eq!(st["dry_half_life_s"], json!(4.5));
        for bad in [json!(-1.0), json!("slow"), json!(true)] {
            assert!(set(app.world_mut(), &json!({ "dry_half_life_s": bad })).is_err());
        }
        let out = set(app.world_mut(), &json!({ "dry_half_life_s": 2.0 })).expect("set");
        assert_eq!(out["before"]["dry_half_life_s"], json!(4.5));
        assert_eq!(out["after"]["dry_half_life_s"], json!(2.0));

        let none = wetness(app.world_mut(), &json!({})).expect("wetness");
        assert_eq!(none, json!({ "dry_half_life_s": 2.0, "count": 0, "objects": [] }));
        let world = app.world_mut();
        let a = world.spawn(ObjectWetness(0.75)).id();
        let b = world.spawn(ObjectWetness(0.0)).id();
        let plain = world.spawn_empty().id();
        let all = wetness(world, &json!({})).expect("wetness");
        assert_eq!(all["count"], json!(2));
        let mut want = vec![(a, 0.75), (b, 0.0)];
        want.sort_by_key(|(e, _)| *e);
        for (row, (entity, wet)) in want.into_iter().enumerate() {
            assert_eq!(
                all["objects"][row],
                json!({ "entity": entity.to_bits(), "wet": wet })
            );
        }
        let one = wetness(world, &json!({ "entity": a.to_bits() })).expect("one");
        assert_eq!(one["objects"], json!([{ "entity": a.to_bits(), "wet": 0.75 }]));
        assert_eq!(
            wetness(world, &json!({ "entity": plain.to_bits() }))
                .expect_err("dry entity")
                .code,
            RpcError::not_found("", "").code
        );
        assert!(wetness(world, &json!({ "entity": "boat" })).is_err());

        let off = set(app.world_mut(), &json!({ "dry_half_life_s": 0 })).expect("off");
        assert_eq!(off["after"]["dry_half_life_s"], json!(0.0));
    }

    /// `from_below` is the side of a steep ribbon the ray starts on, the side the frame shows
    /// (ADR-17421), not whether the origin is lower than the hit: a ray from beneath the slope
    /// down to its lower reach starts below, one from in front of the foot up to its upper reach
    /// starts above.
    #[test]
    fn raycast_tells_the_side_of_a_steep_ribbon() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        // 8 m down over 12 m along +z.
        let points = (0..7)
            .map(|i| RibbonPoint {
                position: [0.0, 8.0 - 8.0 * i as f32 / 6.0, -8.0 + 2.0 * i as f32],
                width: 8.0,
                depth: 0.3,
                speed: None,
            })
            .collect();
        app.world_mut()
            .spawn(WaterBody::ribbon(points, WaterLook::clear_stream()));
        for (origin, target, from_below) in [
            ([0.0f64, 13.0 / 3.0, -4.0], [0.0f64, 8.0 / 3.0, 0.0], true),
            ([0.0, 1.0, 6.0], [0.0, 13.0 / 3.0, -2.5], false),
            ([0.0, 11.0, -10.0], [0.0, 4.0, -2.0], false),
        ] {
            let direction: Vec<f64> = (0..3).map(|i| target[i] - origin[i]).collect();
            let hit = raycast(
                app.world_mut(),
                &json!({ "origin": origin, "direction": direction }),
            )
            .expect("raycast");
            assert_eq!(hit["hit"], json!(true), "{origin:?}: {hit}");
            assert_eq!(hit["from_below"], json!(from_below), "{origin:?}: {hit}");
            for (i, t) in target.iter().enumerate() {
                let at = hit["point"][i].as_f64().expect("point");
                assert!((at - t).abs() < 0.05, "{origin:?}: {hit}");
            }
        }
    }

    /// Water extras (ADR-2342): `underwater`, `ring_culling`, `ring_snap` and `gpu_timing` are off
    /// by default, show in the state and validate; `sea` adds, patches and removes the weather sea
    /// of a plane and refuses values out of range.
    #[test]
    fn extras_switch_and_sea_component() {
        let mut app = sea_app();
        let st = state(app.world_mut()).expect("state");
        assert_eq!(st["underwater"], json!(false));
        assert_eq!(st["ring_culling"], json!(false));
        assert_eq!(st["ring_snap"], json!(false));
        assert_eq!(st["gpu_timing"], json!(0));
        let out = set(
            app.world_mut(),
            &json!({ "underwater": true, "ring_culling": true, "ring_snap": true, "gpu_timing": 30 }),
        )
        .expect("set");
        assert_eq!(out["after"]["underwater"], json!(true));
        assert_eq!(out["after"]["ring_culling"], json!(true));
        assert_eq!(out["after"]["ring_snap"], json!(true));
        assert_eq!(out["after"]["gpu_timing"], json!(30));
        assert!(set(app.world_mut(), &json!({ "gpu_timing": -1 })).is_err());
        assert!(set(app.world_mut(), &json!({ "underwater": 3 })).is_err());
        assert!(set(app.world_mut(), &json!({ "ring_snap": "yes" })).is_err());
        assert!(state(app.world_mut()).expect("state")["bodies"][0]["sea"].is_null());
        let out = set(app.world_mut(), &json!({ "sea": { "fetch": 0.5, "waves": 6 } })).expect("sea");
        let sea = &out["after"]["bodies"][0]["sea"];
        assert_eq!(sea["fetch"], json!(0.5));
        assert_eq!(sea["waves"], json!(6));
        assert_eq!(sea["drives"], json!("swell"));
        assert!(
            sea["wavelength_m"].is_number() && sea["force"].is_number(),
            "{sea}"
        );
        // A patch keeps what it does not name.
        let out = set(app.world_mut(), &json!({ "sea": { "waves": 9 } })).expect("sea");
        assert_eq!(out["after"]["bodies"][0]["sea"]["fetch"], json!(0.5));
        assert_eq!(out["after"]["bodies"][0]["sea"]["waves"], json!(9));
        assert!(set(app.world_mut(), &json!({ "sea": { "fetch": 2.0 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "sea": { "waves": 0 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "sea": { "waves": 99 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "sea": { "bogus": 1 } })).is_err());
        let out = set(app.world_mut(), &json!({ "sea": false })).expect("sea off");
        assert!(out["after"]["bodies"][0]["sea"].is_null());
    }

    /// `terrain_planes` toggles the setting and shows in the state.
    #[test]
    fn terrain_planes_switch() {
        let mut app = sea_app();
        assert_eq!(
            state(app.world_mut()).expect("state")["terrain_planes"],
            json!(true)
        );
        let out = set(app.world_mut(), &json!({ "terrain_planes": false })).expect("set");
        assert_eq!(out["after"]["terrain_planes"], json!(false));
        assert!(out["after"]["bodies"][0]["terrain"].is_null());
    }

    /// A sea with a baked beach (spec 87): `water.state` reports the field, `water.surface` is
    /// dry on the beach and reports depth and shoreline distance offshore, `water.set { shore:
    /// false }` makes the beach answer the sea again, a lake above the sea wins over it.
    #[test]
    fn shore_field_dries_land_and_switches() {
        use regia_terrain::water_body::{ShoreBakeDesc, ShoreField, WaterShore};
        let mut app = sea_app();
        let sea = app
            .world_mut()
            .query_filtered::<Entity, With<WaterBody>>()
            .iter(app.world())
            .next()
            .expect("sea");
        // Bed rising toward +x: the shoreline at x = 50.
        let field = ShoreField::bake(
            &ShoreBakeDesc {
                level: 2.0,
                min: [-200.0, -200.0],
                max: [200.0, 200.0],
                cell: 2.0,
                period: 8.0,
            },
            |x, _| 2.0 + (x - 50.0) / 10.0,
        )
        .expect("bake");
        app.world_mut().entity_mut(sea).insert(WaterShore {
            field: Arc::new(field),
            period: 8.0,
        });
        app.world_mut().spawn(WaterBody::plane(
            [100.0, 9.0, 0.0],
            [10.0, 10.0],
            WaterLook::lake(),
        ));
        let state = state(app.world_mut()).expect("state");
        assert_eq!(state["shore"], json!(true));
        // Bodies are listed in entity order, which is not spawn order: find the sea by its id.
        let sea_state = state["bodies"]
            .as_array()
            .and_then(|b| b.iter().find(|b| b["entity"] == json!(sea.to_bits())))
            .expect("sea listed");
        assert!(sea_state["shore"]["size"].is_array(), "{state}");
        // Spec 87 § 6: the whole shore object. 400 m at 2 m: 201 texels a side; wet where
        // x < 50 (125 of 201 columns); deepest at x = -200: 2 - (2 - 25) = 25 m.
        let shore = &sea_state["shore"];
        assert_eq!(shore["size"], json!([201, 201]), "{shore}");
        assert_eq!(shore["cell_m"], json!(2.0), "{shore}");
        assert_eq!(shore["level"], json!(2.0), "{shore}");
        let wet_fraction = shore["wet_fraction"].as_f64().expect("wet_fraction");
        assert!((wet_fraction - 125.0 / 201.0).abs() < 1e-3, "{shore}");
        let deepest = shore["max_depth_m"].as_f64().expect("max_depth_m");
        assert!((deepest - 25.0).abs() < 1e-3, "{shore}");
        assert!(
            shore["shoreline_texels"].as_u64().is_some_and(|n| n > 0),
            "{shore}"
        );
        let out = surface(
            app.world_mut(),
            &json!({ "at": [[0.0, 0.0], [80.0, 0.0], [100.0, 0.0]] }),
        )
        .expect("surface");
        let sea_pt = &out["points"][0];
        assert_eq!(sea_pt["body"], json!(sea.to_bits()));
        let depth = sea_pt["depth_m"].as_f64().expect("depth");
        assert!((depth - 5.0).abs() < 0.1, "{sea_pt}");
        let shore_m = sea_pt["shore_m"].as_f64().expect("shore");
        assert!((shore_m - 50.0).abs() < 2.0, "{sea_pt}");
        // Breaker and shore foam are numbers in 0..=1; 50 m offshore is past the foam band.
        for key in ["breaking", "shore_foam"] {
            let v = sea_pt[key].as_f64().expect(key);
            assert!((0.0..=1.0).contains(&v), "{key}: {sea_pt}");
        }
        assert_eq!(sea_pt["shore_foam"], json!(0.0), "{sea_pt}");
        // Spec 87 § 6 puts shoreline distance on `water.surface` only. The hit still carries
        // the field's depth.
        let wet = raycast(
            app.world_mut(),
            &json!({ "origin": [0.0, 20.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(wet["hit"], json!(true), "{wet}");
        assert_eq!(wet["body"], json!(sea.to_bits()), "{wet}");
        let ray_depth = wet["depth_m"].as_f64().expect("ray depth");
        assert!((ray_depth - depth).abs() < 1.0, "{wet}");
        assert!(wet.get("shore_m").is_none(), "raycast omits shore_m: {wet}");
        for key in ["breaking", "shore_foam"] {
            let v = wet[key].as_f64().expect(key);
            assert!((0.0..=1.0).contains(&v), "{key}: {wet}");
        }
        assert!(
            out["points"][1]["body"].is_null(),
            "dry beach: {}",
            out["points"][1]
        );
        assert_ne!(out["points"][2]["body"], json!(sea.to_bits()), "the lake wins");
        assert_eq!(out["points"][2]["height"], json!(9.0));
        let off = set(app.world_mut(), &json!({ "shore": false })).expect("set");
        assert_eq!(off["after"]["shore"], json!(false));
        let out = surface(app.world_mut(), &json!({ "at": [[80.0, 0.0]] })).expect("surface");
        assert_eq!(out["points"][0]["body"], json!(sea.to_bits()));
        assert!(out["points"][0]["depth_m"].is_null());
        // A ray onto the beach misses with the field and hits the sea without it.
        let hit = raycast(
            app.world_mut(),
            &json!({ "origin": [80.0, 20.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(hit["hit"], json!(true));
        set(app.world_mut(), &json!({ "shore": true })).expect("set");
        let miss = raycast(
            app.world_mut(),
            &json!({ "origin": [80.0, 20.0, 0.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(miss["hit"], json!(false));
    }

    /// `water.floaters` lists floaters with their state, filters by entity and refuses an entity
    /// without a `Floater`.
    #[test]
    fn floaters_are_listed() {
        let mut app = sea_app();
        let none = floaters(app.world_mut(), &json!({})).expect("floaters");
        assert_eq!(none["count"], json!(0));
        let ball = app.world_mut().spawn(Floater::sphere(0.5)).id();
        let crate_box = app
            .world_mut()
            .spawn((
                Floater::box_points([0.5, 0.5, 0.5], [2, 2, 2]),
                FloaterState {
                    tick: 7,
                    ..FloaterState::default()
                },
            ))
            .id();
        let all = floaters(app.world_mut(), &json!({})).expect("floaters");
        assert_eq!(all["count"], json!(2));
        // Listed in entity order, which is not spawn order: look each one up by its id.
        let listed = |e: Entity| {
            all["floaters"]
                .as_array()
                .and_then(|f| f.iter().find(|f| f["entity"] == json!(e.to_bits())))
                .cloned()
                .expect("listed")
        };
        assert!(listed(ball)["state"].is_null());
        assert_eq!(listed(ball)["points"], json!(1));
        assert_eq!(listed(crate_box)["points"], json!(8));
        assert_eq!(listed(crate_box)["state"]["tick"], json!(7));
        let ids: Vec<u64> = all["floaters"]
            .as_array()
            .map(|f| f.iter().filter_map(|f| f["entity"].as_u64()).collect())
            .unwrap_or_default();
        assert!(ids.is_sorted(), "entity order: {ids:?}");
        let one = floaters(app.world_mut(), &json!({ "entity": crate_box.to_bits() })).expect("one");
        assert_eq!(one["count"], json!(1));
        let empty = app.world_mut().spawn_empty().id();
        let err = floaters(app.world_mut(), &json!({ "entity": empty.to_bits() })).expect_err("no floater");
        let code = err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("F0003"));
        assert!(floaters(app.world_mut(), &json!({ "entity": "x" })).is_err());
    }

    /// A body with a `HullFloater` is listed with its hull's counts and volume, beside or without
    /// spheres, and a hull that is not closed says so.
    #[test]
    fn hull_floaters_are_listed() {
        let mut app = sea_app();
        let ball = app.world_mut().spawn(Floater::sphere(0.5)).id();
        let mut dense = HullFloater::cuboid([1.0, 0.5, 2.0]);
        dense.fluid_density = 1025.0;
        dense.linear_drag = 900.0;
        let raft = app.world_mut().spawn(dense.clone()).id();
        let both = app.world_mut().spawn((Floater::sphere(0.5), dense)).id();
        let mut open = HullFloater::cuboid([0.5; 3]);
        open.triangles.pop();
        let open = app.world_mut().spawn(open).id();
        let all = floaters(app.world_mut(), &json!({})).expect("floaters");
        assert_eq!(all["count"], json!(4));
        let mut one = |e: Entity| {
            let out = floaters(app.world_mut(), &json!({ "entity": e.to_bits() })).expect("one");
            out["floaters"][0].clone()
        };
        assert!(one(ball)["hull"].is_null());
        for (body, points) in [(raft, 0), (both, 1)] {
            let row = one(body);
            assert_eq!(row["points"], json!(points));
            assert_eq!(
                row["hull"],
                json!({ "vertices": 8, "triangles": 12, "problem": null })
            );
            assert_eq!(row["fluid_density"], json!(1025.0));
            assert_eq!(row["linear_drag"], json!(900.0));
            let volume = row["volume_m3"].as_f64().expect("volume");
            assert!((volume - 8.0).abs() < 1.0e-4, "{volume}");
        }
        let problem = one(open)["hull"]["problem"].clone();
        assert!(
            problem.as_str().is_some_and(|p| p.contains("open_edges")),
            "{problem}"
        );
    }

    /// An ocean put on by `water.set` shows in `water.state` and `water.ocean`, moves the surface
    /// `water.surface` answers on the same clock, a bad field or a ribbon is refused without
    /// changing anything, and `false` removes it.
    #[test]
    fn ocean_set_state_report_and_surface() {
        let mut app = sea_app();
        let sea = app
            .world_mut()
            .query_filtered::<Entity, With<WaterBody>>()
            .iter(app.world())
            .next()
            .expect("sea");
        let none = ocean_report(app.world_mut(), &json!({})).expect("report");
        assert_eq!(none["count"], json!(0));
        let out = set(
            app.world_mut(),
            &json!({ "tick": 600, "ocean": { "wind_speed": 15.0, "seed": 3 } }),
        )
        .expect("set ocean");
        assert!(out["before"]["bodies"][0]["ocean"].is_null());
        let state = &out["after"]["bodies"][0]["ocean"];
        assert_eq!(state["seed"], json!(3));
        assert_eq!(state["spectrum"], json!("jonswap"));
        assert_eq!(out["after"]["ocean_draw"], json!(true));
        let report = ocean_report(app.world_mut(), &json!({ "entity": sea.to_bits() })).expect("report");
        assert_eq!(report["count"], json!(1));
        let one = &report["oceans"][0];
        assert_eq!(one["bands"].as_array().map(Vec::len), Some(3));
        assert_eq!(one["query_size"], json!(128));
        assert_eq!(one["ocean"]["wind_speed"], json!(15.0));
        let hs = one["wave_height_m"].as_f64().expect("height");
        assert!(hs > 1.0 && hs < 8.0, "{one}");
        assert!(one["max_rise_m"].as_f64().expect("rise") > 0.5, "{one}");
        assert!(one["peak_period_s"].as_f64().expect("period") > 3.0, "{one}");
        assert_eq!(one["drawn_size"], json!(128), "the default tier is High");
        // `water.surface` answers the mirror, deterministically.
        let at = json!({ "at": [[3.0, 4.0], [40.0, -11.0]] });
        let a = surface(app.world_mut(), &at).expect("surface");
        let b = surface(app.world_mut(), &at).expect("surface");
        assert_eq!(a, b);
        let height = a["points"][0]["height"].as_f64().expect("height");
        assert!((height - 2.0).abs() > 1.0e-3 && (height - 2.0).abs() < 8.0, "{a}");
        let ray = raycast(
            app.world_mut(),
            &json!({ "origin": [3.0, 20.0, 4.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert_eq!(ray["hit"], json!(true));
        assert!(
            (ray["point"][1].as_f64().expect("y") - height).abs() < 0.02,
            "{ray}"
        );
        // Refused edits change nothing.
        assert!(set(app.world_mut(), &json!({ "ocean": { "wind_speed": 400.0 } })).is_err());
        assert!(set(app.world_mut(), &json!({ "ocean": { "waves": 3 } })).is_err());
        assert!(
            set(
                app.world_mut(),
                &json!({ "ocean": { "tiles": [10.0, 10.0, 10.0] } })
            )
            .is_err()
        );
        let state_now = state_fn(&mut app);
        assert_eq!(state_now["bodies"][0]["ocean"]["seed"], json!(3));
        // The drawing switch leaves queries alone.
        let off = set(app.world_mut(), &json!({ "ocean_draw": false })).expect("off");
        assert_eq!(off["after"]["ocean_draw"], json!(false));
        assert_eq!(surface(app.world_mut(), &at).expect("surface"), a);
        let report = ocean_report(app.world_mut(), &json!({})).expect("report");
        assert_eq!(report["oceans"][0]["drawn_size"], json!(0));
        // No renderer in this app.
        let err = ocean_check(app.world_mut()).expect_err("no renderer");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("F0003")
        );
        let gone = set(app.world_mut(), &json!({ "ocean": false })).expect("off");
        assert!(gone["after"]["bodies"][0]["ocean"].is_null());
        let err = ocean_report(app.world_mut(), &json!({ "entity": sea.to_bits() })).expect_err("gone");
        assert_eq!(
            err.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("F0003")
        );
        assert!(ocean_report(app.world_mut(), &json!({ "entity": "x" })).is_err());
    }

    /// `water.ocean_check` on a real GPU (lavapipe in CI): the compute pass agrees with the CPU
    /// mirror on High and Ultra, a body's own spectrum included, and Low draws nothing to compare.
    #[test]
    fn ocean_check_compares_the_gpu_with_the_mirror() {
        let Ok(device) = crate::seeing::headless_render_device() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let mut app = sea_app();
        let plain = WaterBody::plane([0.0, 2.0, 0.0], [200.0, 200.0], WaterLook::ocean());
        let mut sea = plain.clone();
        sea.ocean = Some(FftOcean {
            seed: 11,
            wind_speed: 16.0,
            ..FftOcean::default()
        });
        let renderer = WaterRenderer::new(&device);
        renderer.set_bodies(&[&sea]);
        renderer.set_clock(WaterClock {
            tick: 900,
            ..WaterClock::default()
        });
        app.world_mut().insert_resource(WaterClock {
            tick: 900,
            ..WaterClock::default()
        });
        app.world_mut().insert_resource(WaterState {
            renderer: renderer.clone(),
            tier: WaterTier::High,
        });
        for (tier, size) in [(WaterTier::High, 128), (WaterTier::Ultra, 256)] {
            renderer.set_tier(tier);
            let got = ocean_check(app.world_mut()).expect("check");
            assert_eq!(got["drawn"], json!(true), "{got}");
            assert_eq!(got["size"], json!(size), "{got}");
            assert_eq!(got["tick"], json!(900), "{got}");
            assert!(got["worst_error"].as_f64().expect("error") < 1.0e-3, "{got}");
            assert!(got["peak_height_m"].as_f64().expect("peak") > 0.2, "{got}");
        }
        renderer.set_tier(WaterTier::Low);
        let low = ocean_check(app.world_mut()).expect("check");
        assert_eq!(low, json!({ "drawn": false, "tick": 900 }));
        renderer.set_tier(WaterTier::High);
        renderer.set_bodies(&[&plain]);
        let none = ocean_check(app.world_mut()).expect("check");
        assert_eq!(none["drawn"], json!(false), "{none}");
    }

    fn code(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
    }

    /// `water.set_mode` switches a plane to the ocean and back: the surface goes with it, the swell
    /// comes back to the same bits, and the ocean comes back as it was tuned.
    #[test]
    fn set_mode_switches_a_plane_and_keeps_both_setups() {
        let mut app = sea_app();
        set(
            app.world_mut(),
            &json!({ "tick": 600, "swell": { "open_sea": { "height": 1.2, "wavelength": 24.0, "count": 8 } } }),
        )
        .expect("swell");
        let at = json!({ "at": [[3.0, 4.0], [40.0, -11.0]] });
        let swell_answer = surface(app.world_mut(), &at).expect("surface");
        let start = state_fn(&mut app);
        assert_eq!(start["bodies"][0]["mode"], json!("swell"), "off by default");
        assert_eq!(start["bodies"][0]["parked_ocean"], json!(false));
        assert!(start["bodies"][0]["ocean"].is_null());

        let on = set_mode(
            app.world_mut(),
            &json!({ "mode": "fft", "grid": 512, "ocean": { "seed": 5, "wind_speed": 18.0 } }),
        )
        .expect("fft");
        assert_eq!(on["before"], json!("swell"), "{on}");
        assert_eq!(on["mode"], json!("fft"), "{on}");
        assert_eq!(on["drawn_size"], json!(512), "{on}");
        assert_eq!(on["ocean"]["seed"], json!(5), "{on}");
        assert_eq!(on["ocean"]["grid"], json!(512), "{on}");
        let ocean_answer = surface(app.world_mut(), &at).expect("surface");
        assert_ne!(
            ocean_answer["points"], swell_answer["points"],
            "the ocean answers now"
        );
        let report = ocean_report(app.world_mut(), &json!({})).expect("report");
        assert_eq!(report["oceans"][0]["drawn_size"], json!(512), "{report}");
        assert_eq!(report["oceans"][0]["ocean"]["grid"], json!(512), "{report}");
        assert_eq!(report["oceans"][0]["query_size"], json!(128), "{report}");

        let off = set_mode(app.world_mut(), &json!({ "mode": "swell" })).expect("swell");
        assert_eq!(off["before"], json!("fft"), "{off}");
        assert_eq!(off["mode"], json!("swell"), "{off}");
        assert_eq!(off["drawn_size"], json!(0), "{off}");
        assert_eq!(off["parked_ocean"], json!(true), "{off}");
        assert_eq!(
            surface(app.world_mut(), &at).expect("surface")["points"],
            swell_answer["points"],
            "the swell answers exactly as before"
        );

        let back = set_mode(app.world_mut(), &json!({ "mode": "fft" })).expect("fft");
        assert_eq!(
            back["ocean"]["seed"],
            json!(5),
            "the tuned ocean came back: {back}"
        );
        assert_eq!(back["ocean"]["grid"], json!(512), "{back}");
        assert_eq!(back["parked_ocean"], json!(false), "{back}");
        assert_eq!(
            surface(app.world_mut(), &at).expect("surface")["points"],
            ocean_answer["points"]
        );

        // Grid 0 hands the choice back to the tier, and the tier gates the drawing.
        let auto = set_mode(app.world_mut(), &json!({ "mode": "fft", "grid": 0 })).expect("auto");
        assert_eq!(auto["drawn_size"], json!(128), "{auto}");
        set(app.world_mut(), &json!({ "tier": "ultra" })).expect("ultra");
        let ultra = set_mode(app.world_mut(), &json!({ "mode": "fft" })).expect("fft");
        assert_eq!(ultra["drawn_size"], json!(256), "{ultra}");
        set(app.world_mut(), &json!({ "tier": "low" })).expect("low");
        let low = set_mode(app.world_mut(), &json!({ "mode": "fft", "grid": 1024 })).expect("fft");
        assert_eq!(low["drawn_size"], json!(0), "Low never computes: {low}");
        assert_eq!(low["ocean"]["grid"], json!(1024), "{low}");
        set(app.world_mut(), &json!({ "tier": "auto", "ocean_draw": false })).expect("switch");
        let unswitched = set_mode(app.world_mut(), &json!({ "mode": "fft" })).expect("fft");
        assert_eq!(unswitched["drawn_size"], json!(0), "{unswitched}");
    }

    /// `water.set_caustics` patches one body's caustics, refuses bad values with `F0002` and changes
    /// nothing, says when the tier compiles the pass out, and leaves the default off.
    #[test]
    fn set_caustics_patches_validates_and_defaults_off() {
        let mut app = sea_app();
        let start = state_fn(&mut app);
        assert!(
            start["bodies"][0]["look"].get("caustics").is_none(),
            "the default look carries no caustics: {start}"
        );
        set(app.world_mut(), &json!({ "tier": "high" })).expect("high");
        let on = set_caustics(
            app.world_mut(),
            &json!({ "enabled": true, "strength": 2.5, "shaft_steps": 12, "tier_cost": "ultra" }),
        )
        .expect("set");
        assert_eq!(on["before"]["enabled"], json!(false), "{on}");
        assert_eq!(on["caustics"]["strength"], json!(2.5), "{on}");
        assert_eq!(on["caustics"]["tier_cost"], json!("ultra"), "{on}");
        assert_eq!(
            on["active"],
            json!(false),
            "ultra-only is not drawn on high: {on}"
        );
        let ultra = set(app.world_mut(), &json!({ "tier": "ultra" }));
        assert!(ultra.is_ok());
        let body_bits = bodies(app.world_mut())[0].0.to_bits();
        let again = set_caustics(app.world_mut(), &json!({ "body": body_bits, "scale": 2.0 }))
            .expect("alias and a second patch");
        assert_eq!(again["caustics"]["scale"], json!(2.0), "{again}");
        assert_eq!(
            again["caustics"]["strength"],
            json!(2.5),
            "a patch keeps the other fields: {again}"
        );
        assert_eq!(again["active"], json!(true), "{again}");
        assert_eq!(again["compiled_out"], json!(false));
        set(app.world_mut(), &json!({ "tier": "low" })).expect("low");
        let low = set_caustics(app.world_mut(), &json!({})).expect("empty patch");
        assert_eq!(low["active"], json!(false), "{low}");
        assert_eq!(
            low["compiled_out"],
            json!(true),
            "Low compiles the pass out: {low}"
        );
        let after = bodies(app.world_mut())[0].1.look.caustics;
        for (bad, why) in [
            (json!({ "strength": 9.0 }), "strength"),
            (json!({ "shaft_steps": 5 }), "steps"),
            (json!({ "tier_cost": "low" }), "tier"),
            (json!({ "chromatic": -1.0 }), "chromatic"),
            (json!({ "colour": 1 }), "unknown field"),
            (json!({ "enabled": "yes" }), "type"),
            (json!({ "entity": "x" }), "entity"),
        ] {
            let err = set_caustics(app.world_mut(), &bad).expect_err(why);
            assert_eq!(code(&err), Some("F0002"), "{why}: {err:?}");
        }
        assert_eq!(
            bodies(app.world_mut())[0].1.look.caustics,
            after,
            "a refused call changed nothing"
        );
        let ghost = app.world_mut().spawn_empty().id();
        let err =
            set_caustics(app.world_mut(), &json!({ "entity": ghost.to_bits() })).expect_err("no such body");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        let mut bare = App::new();
        let err = set_caustics(bare.world_mut(), &json!({})).expect_err("no plugin");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
    }

    /// `water.set { look: { lava } }` turns a body to lava over the default lava look, patches it
    /// field by field, refuses bad values with `F0002` and changes nothing, and `false` turns it
    /// back to water; `water.state` reports the lava look under the body's `look`.
    #[test]
    fn set_look_lava_patches_reports_and_removes() {
        let mut app = sea_app();
        let start = state_fn(&mut app);
        assert!(
            start["bodies"][0]["look"].get("lava").is_none(),
            "water carries no lava look: {start}"
        );
        set(
            app.world_mut(),
            &json!({ "look": { "lava": { "luminance": 4000.0, "crust_coverage": 0.3 } } }),
        )
        .expect("lava on");
        let lava = bodies(app.world_mut())[0].1.look.lava.expect("the body is lava");
        assert_eq!(lava.luminance, 4000.0);
        assert_eq!(lava.crust_coverage, 0.3);
        assert_eq!(
            lava.crust_scale,
            LavaLook::default().crust_scale,
            "the rest are defaults"
        );
        let shown = state_fn(&mut app);
        assert_eq!(
            shown["bodies"][0]["look"]["lava"]["luminance"],
            json!(4000.0),
            "{shown}"
        );
        set(
            app.world_mut(),
            &json!({ "look": { "roughness": 0.3, "lava": { "crust_scale": 5.0 } } }),
        )
        .expect("second patch");
        let look = bodies(app.world_mut())[0].1.look;
        let lava = look.lava.expect("still lava");
        assert_eq!(
            (lava.luminance, lava.crust_scale),
            (4000.0, 5.0),
            "a patch keeps the rest"
        );
        assert_eq!(look.roughness, 0.3);
        for (bad, why) in [
            (
                json!({ "look": { "lava": { "crust_coverage": 2.0 } } }),
                "coverage",
            ),
            (json!({ "look": { "lava": { "ramp": [0.0, 1.0, 1.0] } } }), "ramp"),
            (json!({ "look": { "lava": { "heat": 1.0 } } }), "unknown field"),
            (json!({ "look": { "lava": true } }), "not an object"),
        ] {
            let err = set(app.world_mut(), &bad).expect_err(why);
            assert_eq!(code(&err), Some("F0002"), "{why}: {err:?}");
        }
        assert_eq!(
            bodies(app.world_mut())[0].1.look,
            look,
            "a refused call changed nothing"
        );
        set(app.world_mut(), &json!({ "look": { "lava": false } })).expect("lava off");
        assert!(bodies(app.world_mut())[0].1.look.lava.is_none());
    }

    /// `water.caustics_stats` refuses a bad depth, needs a renderer, and reports no tile and no
    /// passes before one has run.
    #[test]
    fn caustics_stats_reports_nothing_before_a_pass() {
        let mut app = sea_app();
        let err = caustics_stats(app.world_mut(), &json!({ "depth": -1.0 })).expect_err("bad depth");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        let err = caustics_stats(app.world_mut(), &json!({})).expect_err("no renderer");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        let Ok(device) = crate::seeing::headless_render_device() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let renderer = WaterRenderer::new(&device);
        app.world_mut().insert_resource(WaterState {
            renderer: renderer.clone(),
            tier: WaterTier::High,
        });
        set_caustics(app.world_mut(), &json!({ "enabled": true })).expect("on");
        let stats = caustics_stats(app.world_mut(), &json!({ "depth": 2.0 })).expect("stats");
        assert_eq!(stats["enabled_bodies"], json!(1), "{stats}");
        assert_eq!(stats["passes"]["tile_passes"], json!(0), "{stats}");
        assert!(stats["tile"].is_null(), "{stats}");
        // ADR-3251: the occluder, accumulation and view-from-above fields, all idle.
        for (key, idle) in [
            ("shadow_bound", json!(false)),
            ("from_above", json!(false)),
            ("resolves", json!(0)),
            ("history_resets", json!(0)),
            ("history_frames", json!(0)),
        ] {
            assert_eq!(stats["passes"][key], idle, "{key}: {stats}");
        }
        let out = set_caustics(
            app.world_mut(),
            &json!({ "shaft_accumulate": true, "shafts_from_above": true }),
        )
        .expect("patch");
        assert_eq!(out["before"]["shaft_accumulate"], json!(false), "{out}");
        assert_eq!(out["caustics"]["shaft_accumulate"], json!(true), "{out}");
        assert_eq!(out["caustics"]["shafts_from_above"], json!(true), "{out}");
    }

    /// Bad calls are refused with their code and change nothing.
    #[test]
    fn set_mode_refuses_bad_calls() {
        let mut app = sea_app();
        let before = state_fn(&mut app);
        for bad in [
            json!({}),
            json!(null),
            json!({ "mode": 3 }),
            json!({ "mode": "gerstner" }),
            json!({ "mode": "fft", "grid": 100 }),
            json!({ "mode": "fft", "grid": 2048 }),
            json!({ "mode": "fft", "grid": -1 }),
            json!({ "mode": "fft", "grid": "large" }),
            json!({ "mode": "fft", "ocean": { "wind_speed": 400.0 } }),
            json!({ "mode": "fft", "ocean": { "waves": 3 } }),
            json!({ "mode": "fft", "ocean": 3 }),
            json!({ "mode": "swell", "grid": 512 }),
            json!({ "mode": "swell", "ocean": {} }),
            json!({ "mode": "fft", "entity": "x" }),
        ] {
            let err = set_mode(app.world_mut(), &bad).expect_err("refused");
            assert_eq!(code(&err), Some("F0002"), "{bad}: {err:?}");
        }
        assert_eq!(state_fn(&mut app), before, "nothing changed");
        // Asking for an entity that is no body, a world without bodies, an app without the plugin.
        let gone = app.world_mut().spawn_empty().id();
        let err = set_mode(
            app.world_mut(),
            &json!({ "mode": "fft", "entity": gone.to_bits() }),
        )
        .expect_err("no body");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        let mut empty = App::new();
        empty.add_plugins(WaterPlugin);
        let err = set_mode(empty.world_mut(), &json!({ "mode": "fft" })).expect_err("no body");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        let mut bare = App::new();
        let err = set_mode(bare.world_mut(), &json!({ "mode": "fft" })).expect_err("no plugin");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        // A ribbon has no waves to switch.
        let mut river = self::app();
        let err = set_mode(river.world_mut(), &json!({ "mode": "fft" })).expect_err("ribbon");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        assert!(state_fn(&mut river)["bodies"][0]["mode"].is_null());
    }

    /// `water.ocean_cost` on a real GPU (lavapipe in CI) reports the pass's shape at each grid and
    /// leaves the frame's maps alone. Its times are reported, never compared.
    #[test]
    fn ocean_cost_reports_each_grid() {
        let mut app = sea_app();
        let err = ocean_cost(app.world_mut(), &json!({})).expect_err("no renderer");
        assert_eq!(code(&err), Some("F0003"), "{err:?}");
        let Ok(device) = crate::seeing::headless_render_device() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let renderer = WaterRenderer::new(&device);
        app.world_mut().insert_resource(WaterState {
            renderer: renderer.clone(),
            tier: WaterTier::High,
        });
        for bad in [
            json!({ "grids": [] }),
            json!({ "grids": [100] }),
            json!({ "grids": "all" }),
            json!({ "grids": [128, 256, 512, 1024, 128] }),
            json!({ "frames": 0 }),
            json!({ "frames": 1000 }),
            json!({ "frames": "many" }),
        ] {
            let err = ocean_cost(app.world_mut(), &bad).expect_err("refused");
            assert_eq!(code(&err), Some("F0002"), "{bad}: {err:?}");
        }
        let out = ocean_cost(app.world_mut(), &json!({ "grids": [128, 256], "frames": 2 })).expect("cost");
        assert_eq!(out["frames"], json!(2), "{out}");
        for (cost, (size, stages)) in out["costs"]
            .as_array()
            .expect("costs")
            .iter()
            .zip([(128u64, 14u64), (256, 16)])
        {
            assert_eq!(cost["ran"], json!(true), "{cost}");
            assert_eq!(cost["size"], json!(size), "{cost}");
            assert_eq!(cost["dispatches"], json!(3 + 3 * stages), "{cost}");
            assert!(cost["modes"].as_u64().expect("modes") > 1000, "{cost}");
            assert!(
                cost["gpu_bytes"].as_u64().expect("bytes") >= 4 * 6 * size * size * 16,
                "{cost}"
            );
            assert!(cost["submit_ms"].as_f64().expect("wall") >= 0.0, "{cost}");
        }
        assert_eq!(
            renderer.stats().ocean_evolves,
            0,
            "the frame's ocean did not move"
        );
        // ADR-2843: lingering foam adds its dispatches and memory, and only when it is on.
        for cost in out["costs"].as_array().expect("costs") {
            assert_eq!(cost["history_bytes"], json!(0), "{cost}");
            assert_eq!(cost["history_dispatches"], json!(0), "{cost}");
        }
        set(app.world_mut(), &json!({ "ocean": { "foam_decay": 2.0 } })).expect("lingering foam");
        let on = ocean_cost(app.world_mut(), &json!({ "grids": [128], "frames": 2 })).expect("cost");
        let cost = &on["costs"][0];
        assert_eq!(cost["history_dispatches"], json!(3), "{cost}");
        assert_eq!(cost["dispatches"], json!(3 + 3 * 14 + 3), "{cost}");
        assert_eq!(cost["history_bytes"], json!(2 * 3 * 128 * 128 * 16), "{cost}");
    }

    /// ADR-3251: on a device with a 128 MiB storage binding (the mobile min-spec profile) a 1024
    /// grid with a lingering-foam history is refused by name, without running; the same grid
    /// without the history is not refused.
    #[test]
    fn ocean_cost_names_a_grid_the_device_refuses() {
        let mut app = sea_app();
        let Ok(device) =
            regia_render::RenderDevice::headless_with_profile(regia_render::minspec::MinspecProfile::Mobile)
        else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        // Its own device (the profile): kept, not destroyed under other tests (ADR-7531).
        crate::seeing::keep_until_exit(&device);
        app.world_mut().insert_resource(WaterState {
            renderer: WaterRenderer::new(&device),
            tier: WaterTier::High,
        });
        set(app.world_mut(), &json!({ "ocean": { "foam_decay": 2.0 } })).expect("lingering foam");
        let out = ocean_cost(app.world_mut(), &json!({ "grids": [1024], "frames": 1 })).expect("cost");
        let cost = &out["costs"][0];
        assert_eq!(cost["ran"], json!(false), "{cost}");
        assert_eq!(cost["refused"]["code"], json!("storage_binding"), "{cost}");
        assert_eq!(cost["refused"]["limit"], json!(128u64 << 20), "{cost}");
        assert_eq!(cost["refused"]["needed"], json!(150_994_944u64), "{cost}");
        assert!(
            cost["error"]
                .as_str()
                .is_some_and(|e| e.contains("storage binding")),
            "{cost}"
        );
        let renderer = &app.world().resource::<WaterState>().renderer;
        let no_history = FftOcean::default();
        assert_eq!(renderer.check_ocean_grid(&no_history, 1024), Ok(()));
    }

    /// `water.ocean_check` follows the grid: the map size in use is the one it compares.
    #[test]
    fn ocean_check_follows_the_grid() {
        let Ok(device) = crate::seeing::headless_render_device() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let mut app = sea_app();
        let mut sea = WaterBody::plane([0.0, 2.0, 0.0], [200.0, 200.0], WaterLook::ocean());
        sea.ocean = Some(FftOcean {
            seed: 11,
            grid: 512,
            ..FftOcean::default()
        });
        let renderer = WaterRenderer::new(&device);
        renderer.set_bodies(&[&sea]);
        renderer.set_tier(WaterTier::High);
        renderer.set_clock(WaterClock {
            tick: 900,
            ..WaterClock::default()
        });
        app.world_mut().insert_resource(WaterClock {
            tick: 900,
            ..WaterClock::default()
        });
        app.world_mut().insert_resource(WaterState {
            renderer,
            tier: WaterTier::High,
        });
        let got = ocean_check(app.world_mut()).expect("check");
        assert_eq!(got["size"], json!(512), "{got}");
        assert!(got["worst_error"].as_f64().expect("error") < 1.0e-3, "{got}");
    }

    fn state_fn(app: &mut App) -> Value {
        state(app.world_mut()).expect("state")
    }

    /// ADR-2843: the ocean's foam fields go through `water.set` and come back in `water.state`,
    /// out-of-range ones are refused, and `queries_follow_tier` makes `water.surface` and
    /// `water.raycast` answer the stand-in swell Low draws instead of the ocean.
    #[test]
    fn foam_fields_and_queries_that_follow_the_tier() {
        let mut app = sea_app();
        let out = set(
            app.world_mut(),
            &json!({ "tick": 600, "ocean": { "wind_speed": 14.0, "foam_decay": 3.0, "foam_growth": 0.2, "whitecap_rescale": true } }),
        )
        .expect("set ocean");
        let ocean = &out["after"]["bodies"][0]["ocean"];
        assert_eq!(ocean["foam_decay_s"], json!(3.0), "{ocean}");
        assert!((ocean["foam_growth_s"].as_f64().expect("growth") - 0.2).abs() < 1.0e-6);
        assert_eq!(ocean["whitecap_rescale"], json!(true));
        assert_eq!(out["after"]["queries_follow_tier"], json!(false));
        for bad in [
            json!({ "ocean": { "foam_decay": -1.0 } }),
            json!({ "ocean": { "foam_decay": 1000.0 } }),
            json!({ "ocean": { "foam_growth": 31.0 } }),
            json!({ "ocean": { "whitecap_rescale": 2 } }),
            json!({ "queries_follow_tier": "yes" }),
        ] {
            let err = set(app.world_mut(), &bad).expect_err("refused");
            assert_eq!(code(&err), Some("F0002"), "{bad}: {err:?}");
        }
        assert_eq!(
            state_fn(&mut app)["bodies"][0]["ocean"]["foam_decay_s"],
            json!(3.0)
        );
        assert_eq!(
            state_fn(&mut app)["bodies"][0]["ocean"]["foam_look"],
            json!(false)
        );
        assert_eq!(
            state_fn(&mut app)["bodies"][0]["ocean"]["tile_blend"],
            json!(false)
        );
        let at = json!({ "at": [[3.0, 4.0], [40.0, -11.0], [-70.0, 25.0]] });
        let ocean_answer = surface(app.world_mut(), &at).expect("surface");
        // Low, queries still on the ocean (the default): the same answer as on High.
        set(app.world_mut(), &json!({ "tier": "low" })).expect("low");
        assert_eq!(surface(app.world_mut(), &at).expect("surface"), ocean_answer);
        let on = set(app.world_mut(), &json!({ "queries_follow_tier": true })).expect("follow");
        assert_eq!(on["after"]["queries_follow_tier"], json!(true));
        let drawn = surface(app.world_mut(), &at).expect("surface");
        assert_ne!(drawn, ocean_answer, "Low answers its stand-in swell");
        let body = app
            .world_mut()
            .query::<&WaterBody>()
            .iter(app.world())
            .next()
            .cloned()
            .expect("sea");
        let clock = *app.world().resource::<WaterClock>();
        let stand_in = body.drawn_for(WaterTier::Low, true);
        assert!(stand_in.ocean.is_none() && stand_in.swell.is_some());
        let want = stand_in.surface(3.0, 4.0, &clock).expect("wet").height;
        let got = drawn["points"][0]["height"].as_f64().expect("height") as f32;
        assert!((got - want).abs() < 1.0e-6, "{got} vs {want}");
        let ray = raycast(
            app.world_mut(),
            &json!({ "origin": [3.0, 20.0, 4.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast");
        assert!(
            (ray["point"][1].as_f64().expect("y") as f32 - want).abs() < 0.02,
            "{ray}"
        );
        // High draws the ocean: following the tier answers the ocean again.
        set(app.world_mut(), &json!({ "tier": "high" })).expect("high");
        assert_eq!(surface(app.world_mut(), &at).expect("surface"), ocean_answer);
    }

    /// ADR-16498: `foam_look` and `tile_blend` round-trip through `water.set`, a non-boolean is
    /// `F0002` and leaves them, and `look.preset` selects a look without becoming a reported field.
    #[test]
    fn foam_look_tile_blend_and_cove_preset() {
        let mut app = sea_app();
        let out = set(
            app.world_mut(),
            &json!({ "ocean": { "foam_look": true, "tile_blend": true } }),
        )
        .expect("flags");
        let ocean = &out["after"]["bodies"][0]["ocean"];
        assert_eq!(ocean["foam_look"], json!(true), "{ocean}");
        assert_eq!(ocean["tile_blend"], json!(true), "{ocean}");
        let err = set(app.world_mut(), &json!({ "ocean": { "foam_look": "yes" } })).expect_err("type");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        assert_eq!(state_fn(&mut app)["bodies"][0]["ocean"]["foam_look"], json!(true));
        let cove = set(app.world_mut(), &json!({ "look": { "preset": "cove" } })).expect("cove");
        let look = &cove["after"]["bodies"][0]["look"];
        assert!(look.get("preset").is_none(), "{look}");
        let blue = look["absorption"][2].as_f64().expect("blue");
        assert!((blue - 0.02).abs() < 1.0e-6, "{look}");
        let wet_w = look["wet_width"].as_f64().expect("wet_width");
        assert!((wet_w - 0.8).abs() < 1.0e-5, "{look}");
        let err = set(app.world_mut(), &json!({ "look": { "preset": "lagoon" } })).expect_err("name");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        let err = set(app.world_mut(), &json!({ "look": { "preset": 1 } })).expect_err("preset type");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        let still = state_fn(&mut app)["bodies"][0]["look"]["absorption"][2]
            .as_f64()
            .expect("blue");
        assert!((still - 0.02).abs() < 1.0e-6);
        let ocean_look = set(app.world_mut(), &json!({ "look": { "preset": "ocean" } })).expect("ocean");
        let ocean_blue = ocean_look["after"]["bodies"][0]["look"]["absorption"][2]
            .as_f64()
            .expect("blue");
        let ocean_wet_w = ocean_look["after"]["bodies"][0]["look"]["wet_width"]
            .as_f64()
            .expect("ocean wet_width");
        assert!((ocean_blue - 0.03).abs() < 1.0e-5, "{ocean_look}");
        assert!((ocean_wet_w - 3.0).abs() < 1.0e-5, "{ocean_look}");
        assert!((ocean_blue - blue).abs() > 1.0e-4);
    }

    /// ADR-14609: `water.set { body_tier, look: { low_refraction } }` pins one body's tier and opts
    /// it into the Low one tap, `water.state` lists both, a query that follows the tier answers the
    /// pinned tier's surface, `auto` unpins, and a bad name changes nothing.
    #[test]
    fn set_pins_a_body_tier_and_the_low_refraction() {
        let mut app = sea_app();
        set(
            app.world_mut(),
            &json!({ "tick": 600, "ocean": { "wind_speed": 14.0 } }),
        )
        .expect("ocean");
        let before = state_fn(&mut app);
        assert_eq!(before["bodies"][0]["tier"], Value::Null);
        assert_eq!(before["bodies"][0]["look"]["low_refraction"], json!(false));
        let at = json!({ "at": [[3.0, 4.0], [40.0, -11.0]] });
        let ocean_answer = surface(app.world_mut(), &at).expect("surface");
        set(
            app.world_mut(),
            &json!({ "tier": "low", "queries_follow_tier": true }),
        )
        .expect("low");
        let swell_answer = surface(app.world_mut(), &at).expect("surface");
        assert_ne!(swell_answer, ocean_answer, "Low answers its stand-in swell");

        let out = set(
            app.world_mut(),
            &json!({ "body_tier": "high", "look": { "low_refraction": true } }),
        )
        .expect("pin");
        assert_eq!(out["after"]["bodies"][0]["tier"], json!("high"));
        assert_eq!(out["after"]["bodies"][0]["look"]["low_refraction"], json!(true));
        let body = app
            .world_mut()
            .query::<&WaterBody>()
            .iter(app.world())
            .next()
            .cloned()
            .expect("sea");
        assert_eq!(body.tier, Some(WaterTier::High));
        assert!(body.look.low_refraction);
        assert_eq!(
            surface(app.world_mut(), &at).expect("surface"),
            ocean_answer,
            "a body pinned High answers its ocean in a Low frame"
        );

        let err = set(app.world_mut(), &json!({ "body_tier": "max" })).expect_err("refused");
        assert_eq!(code(&err), Some("F0002"), "{err:?}");
        assert_eq!(state_fn(&mut app)["bodies"][0]["tier"], json!("high"));

        let out = set(
            app.world_mut(),
            &json!({ "body_tier": "auto", "look": { "low_refraction": false } }),
        )
        .expect("unpin");
        assert_eq!(out["after"]["bodies"][0]["tier"], Value::Null);
        assert_eq!(out["after"]["bodies"][0]["look"]["low_refraction"], json!(false));
        assert_eq!(surface(app.world_mut(), &at).expect("surface"), swell_answer);
    }

    #[test]
    fn set_without_the_plugin_is_not_found() {
        let mut app = App::new();
        let err = set(app.world_mut(), &json!({ "enabled": false })).expect_err("no plugin");
        let code = err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("F0003"));
        assert_eq!(state(app.world_mut()).expect("state")["plugin"], json!(false));
    }

    /// Without `WaterSettings`, the settings fields are null. `renderer` stays a boolean and
    /// `bodies` still lists any `WaterBody`.
    #[test]
    fn state_without_the_plugin_nulls_settings_and_still_lists_bodies() {
        let mut app = App::new();
        let empty = state(app.world_mut()).expect("empty");
        assert_eq!(empty["plugin"], json!(false));
        assert!(empty["enabled"].is_null());
        assert!(empty["tier"].is_null());
        assert!(empty["forced_tier"].is_null());
        assert!(empty["debug"].is_null());
        assert!(empty["terrain_planes"].is_null());
        assert!(empty["shore"].is_null());
        assert!(empty["clock"].is_null());
        assert!(empty["sea_wind"].is_null());
        assert!(empty["last_frame"].is_null());
        assert_eq!(empty["renderer"], json!(false));
        assert_eq!(empty["bodies"], json!([]));
        app.world_mut()
            .spawn(WaterBody::plane([0.0, 0.0, 0.0], [10.0, 10.0], WaterLook::lake()));
        let listed = state(app.world_mut()).expect("body");
        assert_eq!(listed["plugin"], json!(false));
        assert_eq!(listed["renderer"], json!(false));
        assert!(listed["enabled"].is_null());
        assert_eq!(listed["bodies"].as_array().map(Vec::len), Some(1));
        assert_eq!(listed["renderer_building"], json!(false));
    }

    /// ADR-11028: with a started warm queue `WaterPlugin` builds the renderer on a warm worker.
    /// While that job waits (behind a job holding the only worker), `water.state` reports
    /// `renderer_building: true` and `renderer: false`, and a method that needs the renderer
    /// answers F0003 naming the build; once the job lands, `renderer` is true. Needs the headless
    /// device (lavapipe).
    #[test]
    fn state_reports_a_water_renderer_still_building_on_a_warm_worker() {
        let Ok(device) = regia_render::RenderDevice::shared_headless() else {
            eprintln!("skipping: no GPU adapter (lavapipe) available");
            return;
        };
        let queue = regia_render::PipelineWarmQueue::new(1);
        let (started_tx, started) = std::sync::mpsc::channel::<()>();
        let (release, resume) = std::sync::mpsc::channel::<()>();
        queue.push(
            regia_render::WarmTier::Boot,
            "holds the only worker",
            move |_: &regia_render::RenderDevice| {
                let _ = started_tx.send(());
                let _ = resume.recv();
                Ok(())
            },
        );
        queue.start(&device);
        started
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("the blocking job runs");
        let mut app = App::new();
        app.add_plugins(WaterPlugin)
            .insert_resource(device)
            .insert_resource(queue.clone());
        app.update();
        let building = state(app.world_mut()).expect("state");
        assert_eq!(building["renderer"], json!(false));
        assert_eq!(building["renderer_building"], json!(true));
        let err = water_renderer(app.world()).err().map(|e| e.message);
        assert_eq!(err.as_deref(), Some("the water renderer is still being built"));
        assert!(release.send(()).is_ok(), "the blocking job waits for its release");
        assert!(
            queue.wait_tier(regia_render::WarmTier::Map, std::time::Duration::from_secs(300)),
            "map tier"
        );
        app.update();
        let ready = state(app.world_mut()).expect("state");
        assert_eq!(ready["renderer"], json!(true));
        assert_eq!(ready["renderer_building"], json!(false));
        queue.shutdown();
    }

    #[test]
    fn water_agent_outline_lake_state_set_probe_surface_raycast() {
        let mut app = App::new();
        app.insert_resource(WaterSettings::default())
            .insert_resource(WaterClock::default());
        let entity = app
            .world_mut()
            .spawn(WaterBody::plane([0.0, 1.0, 0.0], [5.0, 5.0], WaterLook::lake()))
            .id();

        // Reshape the plane into a concave L-shaped outline lake with an island hole via water.set.
        let res = set(
            app.world_mut(),
            &json!({
                "entity": entity.to_bits(),
                "outline": {
                    "level": 2.5,
                    "points": [
                        [0.0, 0.0], [12.0, 0.0], [12.0, 6.0],
                        [6.0, 6.0], [6.0, 12.0], [0.0, 12.0]
                    ],
                    "holes": [
                        [[1.5, 1.5], [4.5, 1.5], [4.5, 4.5], [1.5, 4.5]]
                    ],
                    "flow": [0.1, 0.0]
                }
            }),
        )
        .expect("set outline lake");
        let shape = &res["after"]["bodies"][0]["shape"];
        assert_eq!(shape["kind"], json!("outline"));
        assert_eq!(shape["level"], json!(2.5));
        assert_eq!(shape["points"], json!(6));
        assert_eq!(shape["holes"], json!(1));
        let area = shape["area_m2"].as_f64().expect("area_m2");
        assert!((area - 99.0).abs() < 1.0e-3, "108 - 9 = 99 m², got {area}");

        // Invalid self-intersecting outline is refused with F0002 and leaves the body intact.
        let bad = set(
            app.world_mut(),
            &json!({
                "entity": entity.to_bits(),
                "outline": {
                    "points": [[0.0, 0.0], [4.0, 4.0], [4.0, 0.0], [0.0, 4.0]]
                }
            }),
        )
        .expect_err("self-intersecting outline refused");
        assert_eq!(bad.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(
            state(app.world_mut()).expect("state")["bodies"][0]["shape"]["points"],
            json!(6)
        );

        // Probe and surface match the concave outline and island hole.
        let surf = surface(
            app.world_mut(),
            &json!({ "at": [[9.0, 3.0], [9.0, 9.0], [3.0, 3.0]] }),
        )
        .expect("water.surface");
        let list = surf["points"].as_array().expect("points array");
        assert_eq!(list[0]["body"], json!(entity.to_bits()), "wet arm hits");
        assert_eq!(list[0]["height"], json!(2.5));
        assert!(list[1]["body"].is_null(), "concave bay misses");
        assert!(list[2]["body"].is_null(), "island hole misses");

        // Raycast hits wet arm and misses concave bay and island hole.
        let hit = raycast(
            app.world_mut(),
            &json!({ "origin": [9.0, 8.0, 3.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast wet");
        assert_eq!(hit["hit"], json!(true));
        let miss_bay = raycast(
            app.world_mut(),
            &json!({ "origin": [9.0, 8.0, 9.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast bay");
        assert_eq!(miss_bay["hit"], json!(false));
        let miss_hole = raycast(
            app.world_mut(),
            &json!({ "origin": [3.0, 8.0, 3.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast hole");
        assert_eq!(miss_hole["hit"], json!(false));
    }

    #[test]
    fn water_agent_mesh_body_state_set_surface_raycast() {
        let mut app = App::new();
        app.insert_resource(WaterSettings::default())
            .insert_resource(WaterClock::default());
        let entity = app
            .world_mut()
            .spawn(WaterBody::plane([0.0, 1.0, 0.0], [5.0, 5.0], WaterLook::lake()))
            .id();

        // An L of six triangles at y = 1.5, one arm with reversed winding; the square with
        // x and z both in 0..6 is the gap.
        let res = set(
            app.world_mut(),
            &json!({
                "entity": entity.to_bits(),
                "mesh": {
                    "vertices": [
                        [-6.0, 1.5, -6.0], [0.0, 1.5, -6.0], [6.0, 1.5, -6.0], [6.0, 1.5, 0.0],
                        [0.0, 1.5, 0.0], [-6.0, 1.5, 0.0], [0.0, 1.5, 6.0], [-6.0, 1.5, 6.0]
                    ],
                    "indices": [0, 1, 4, 0, 4, 5, 1, 2, 3, 1, 3, 4, 5, 4, 6, 5, 6, 7],
                    "flow": [
                        [0.5, 0.0], [0.5, 0.0], [0.5, 0.0], [0.5, 0.0],
                        [0.5, 0.0], [0.5, 0.0], [0.5, 0.0], [0.5, 0.0]
                    ],
                    "depth": [2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0, null]
                }
            }),
        )
        .expect("set mesh body");
        let shape = &res["after"]["bodies"][0]["shape"];
        assert_eq!(shape["kind"], json!("mesh"));
        assert_eq!(shape["vertices"], json!(8));
        assert_eq!(shape["triangles"], json!(6));
        assert_eq!(shape["has_flow"], json!(true));
        assert_eq!(shape["has_depth"], json!(true));
        assert_eq!(shape["bounds"], json!([-6.0, -6.0, 6.0, 6.0]));
        assert_eq!(shape["height_m"], json!([1.5, 1.5]));
        let area = shape["area_m2"].as_f64().expect("area_m2");
        assert!((area - 108.0).abs() < 1.0e-3, "three 6 m squares, got {area}");

        // An index past the vertices is refused and leaves the body as it was.
        let bad = set(
            app.world_mut(),
            &json!({
                "entity": entity.to_bits(),
                "mesh": { "vertices": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]], "indices": [0, 1, 9] }
            }),
        )
        .expect_err("out-of-range index refused");
        assert_eq!(bad.code, crate::protocol::INVALID_PARAMS);
        let both = set(
            app.world_mut(),
            &json!({
                "entity": entity.to_bits(),
                "mesh": { "vertices": [], "indices": [] },
                "outline": { "points": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]] }
            }),
        )
        .expect_err("mesh with outline refused");
        assert_eq!(both.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(
            state(app.world_mut()).expect("state")["bodies"][0]["shape"]["triangles"],
            json!(6)
        );

        // Each arm is wet at the mesh height; the corner gap is dry.
        let surf = surface(
            app.world_mut(),
            &json!({ "at": [[-3.0, 3.0], [3.0, -3.0], [-3.0, -3.0], [3.0, 3.0]] }),
        )
        .expect("water.surface");
        let list = surf["points"].as_array().expect("points array");
        for (i, p) in list.iter().take(3).enumerate() {
            assert_eq!(p["body"], json!(entity.to_bits()), "arm point {i} is wet");
            let h = p["height"].as_f64().expect("height");
            assert!(
                (h - 1.5).abs() < 1.0e-5,
                "arm point {i} at the mesh height, got {h}"
            );
        }
        assert!(list[3]["body"].is_null(), "corner gap is dry");

        let hit = raycast(
            app.world_mut(),
            &json!({ "origin": [3.0, 8.0, -3.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast arm");
        assert_eq!(hit["hit"], json!(true));
        let miss = raycast(
            app.world_mut(),
            &json!({ "origin": [3.0, 8.0, 3.0], "direction": [0.0, -1.0, 0.0] }),
        )
        .expect("raycast gap");
        assert_eq!(miss["hit"], json!(false));
    }

    #[test]
    fn swash_agent_enable_set_strip_and_stats_roundtrip() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);

        let st0 = swash_stats(app.world_mut(), &json!({})).expect("swash.stats");
        assert_eq!(st0["plugin"], json!(true));
        assert_eq!(st0["enabled"], json!(false));
        assert_eq!(st0["deterministic_sim_path"], json!(false));
        assert_eq!(st0["wetness_mask"]["format"], json!("Rg32Float"));

        let en =
            swash_enable(app.world_mut(), &json!({ "enabled": true, "reset": true })).expect("swash.enable");
        assert_eq!(en["before"]["enabled"], json!(false));
        assert_eq!(en["enabled"], json!(true));
        assert_eq!(en["reset_requested"], json!(true));

        let strip = swash_set_strip(
            app.world_mut(),
            &json!({
                "origin": [10.0, -4.0],
                "strip_size": [256.0, 48.0],
                "cell_size": 0.25,
                "yaw": 0.35,
                "edge_margin": [24.0, 10.0],
                "wave_amplitude": 0.4,
                "wave_period": 6.5,
                "wave_variation": 0.55,
                "wave_seed": 17,
                "breaking_index": 0.78
            }),
        )
        .expect("swash.set_strip");
        assert_eq!(strip["grid_size"], json!([1024, 192]));
        assert_eq!(strip["config"]["origin"], json!([10.0, -4.0]));
        assert_eq!(strip["config"]["strip_size"], json!([256.0, 48.0]));
        assert!(
            (strip["config"]["yaw"].as_f64().expect("yaw") - 0.35).abs() < 1.0e-5,
            "yaw mismatch: {}",
            strip["config"]["yaw"]
        );
        assert_eq!(strip["config"]["edge_margin"], json!([24.0, 10.0]));
        assert!(
            (strip["config"]["wave_variation"]
                .as_f64()
                .expect("wave_variation")
                - 0.55)
                .abs()
                < 1.0e-5,
            "wave_variation mismatch: {}",
            strip["config"]["wave_variation"]
        );
        assert_eq!(strip["config"]["wave_seed"], json!(17));

        // Validation rejects zero wave_dir, out-of-range wave_variation, or negative margin.
        let bad = swash_set_strip(app.world_mut(), &json!({ "wave_dir": [0.0, 0.0] }))
            .expect_err("zero wave_dir refused");
        assert_eq!(bad.code, crate::protocol::INVALID_PARAMS);
        let bad_var = swash_set_strip(app.world_mut(), &json!({ "wave_variation": 1.5 }))
            .expect_err("wave_variation > 1 refused");
        assert_eq!(bad_var.code, crate::protocol::INVALID_PARAMS);
        let bad_margin = swash_set_strip(app.world_mut(), &json!({ "edge_margin": [-1.0, 4.0] }))
            .expect_err("negative edge_margin refused");
        assert_eq!(bad_margin.code, crate::protocol::INVALID_PARAMS);

        let st1 = swash_stats(app.world_mut(), &json!({})).expect("swash.stats after");
        assert_eq!(st1["enabled"], json!(true));
        assert_eq!(st1["config"]["grid_size"], json!([1024, 192]));
    }

    #[test]
    fn swash_agent_sets_and_reports_the_bed_source() {
        let mut app = App::new();
        app.add_plugins(WaterPlugin);
        let st = swash_stats(app.world_mut(), &json!({})).expect("stats");
        assert_eq!(st["bed"], json!({ "source": "terrain" }));
        assert_eq!(st["bed_revision"], json!(0));

        let slope = json!({ "bed": { "source": "slope", "slope": 0.125 } });
        let reply = swash_set_strip(app.world_mut(), &slope).expect("slope");
        assert_eq!(reply["before"]["bed"], json!({ "source": "terrain" }));
        assert_eq!(reply["bed"], json!({ "source": "slope", "slope": 0.125 }));
        assert_eq!(reply["bed_revision"], json!(1));

        let grid = json!({ "bed": {
            "source": "grid", "origin": [-8.0, -4.0], "spacing": [16.0, 8.0], "size": [2, 2],
            "heights": [-1.0, -1.0, 0.5, 0.75]
        } });
        let reply = swash_set_strip(app.world_mut(), &grid).expect("grid");
        assert_eq!(
            reply["bed"],
            json!({ "source": "grid", "origin": [-8.0, -4.0], "spacing": [16.0, 8.0], "size": [2, 2] })
        );
        let SwashBed::Grid(set) = &app.world().resource::<SwashSettings>().bed else {
            panic!("a grid bed");
        };
        assert_eq!(set.heights(), [-1.0, -1.0, 0.5, 0.75]);

        // A strip edit without `bed` keeps the source and its revision.
        let reply = swash_set_strip(app.world_mut(), &json!({ "foam_gain": 1.0 })).expect("strip");
        assert_eq!(reply["bed"]["source"], json!("grid"));
        assert_eq!(reply["bed_revision"], json!(2));

        for bad in [
            json!("terrain"),
            json!({ "source": "mesh" }),
            json!({ "source": "function" }),
            json!({ "source": "slope" }),
            json!({ "source": "slope", "slope": "steep" }),
            json!({ "source": "grid", "origin": [0.0, 0.0], "spacing": [1.0, 1.0], "size": [2, 2] }),
            json!({ "source": "grid", "origin": [0.0, 0.0], "spacing": [1.0, 1.0], "size": [2, 2],
                "heights": [0.0, 0.0, 0.0] }),
            json!({ "source": "grid", "origin": [0.0, 0.0], "spacing": [0.0, 1.0], "size": [2, 2],
                "heights": [0.0, 0.0, 0.0, 0.0] }),
        ] {
            let err = swash_set_strip(app.world_mut(), &json!({ "bed": bad })).expect_err("bad bed refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        let settings = app.world().resource::<SwashSettings>();
        assert_eq!((settings.bed.kind(), settings.bed_revision), ("grid", 2));
    }
}
