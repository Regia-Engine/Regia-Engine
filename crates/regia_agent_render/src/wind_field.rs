// SPDX-License-Identifier: MPL-2.0
//! The wind field on the agent protocol (spec 141 § 12, ADR-11450, `book/agents/wind-field.md`):
//! `wind.field` reads the layers, the gusts in flight and the sources; `wind.sample` evaluates the
//! CPU mirror at points; `wind.set_field` tunes (and inserts) the field; `wind.apply_preset` sets
//! the trade mean and gustiness (ADR-16503); `wind.gust` sends a gust front; `wind.add_source` and
//! `wind.remove_source` place and remove local sources.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::Transform;
use regia_scene::wind_field::{
    GustFront, WIND_BLAST_DECAYING_FRONT, WIND_BLAST_FRONT_SPEED_M_PER_S, WIND_GUSTS_MAX,
    WIND_OCTAVE_WAVELENGTH_M, WIND_SOURCES_HARD_LIMIT, WindField, WindSample, WindSource, WindSourceKind,
    kaimal_octave_weights,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most points one `wind.sample` evaluates.
pub(crate) const WIND_SAMPLE_MAX_POINTS: usize = 4096;
/// The fastest speed a source or a gust parameter accepts, m/s.
const MAX_SPEED: f64 = 200.0;

fn no_field() -> RpcError {
    RpcError::not_found(
        "no WindField resource in this app",
        "call wind.set_field (it inserts the field), or insert regia_scene::wind_field::WindField and \
         add WindFieldPlugin (regia_vfx::weather::WindFieldWeatherPlugin drives it from the weather)",
    )
}

fn bad(param: &str, expected: &str) -> RpcError {
    RpcError::wrong_type(param, expected)
}

fn object(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    match params {
        Value::Object(map) => Ok(map),
        Value::Null => {
            static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
            Ok(EMPTY.get_or_init(Map::new))
        }
        _ => Err(RpcError::invalid_params("params must be an object")),
    }
}

/// An optional number in `min..=max`.
fn number(map: &Map<String, Value>, key: &str, min: f64, max: f64) -> Result<Option<f64>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(x) if x.is_finite() && x >= min && x <= max => Ok(Some(x)),
            _ => Err(bad(key, &format!("a number in {min}..={max}"))),
        },
    }
}

fn number_or(map: &Map<String, Value>, key: &str, min: f64, max: f64, default: f64) -> Result<f32, RpcError> {
    Ok(number(map, key, min, max)?.unwrap_or(default) as f32)
}

/// An optional `[x, …]` of `N` finite numbers, each within `±limit`.
fn vector<const N: usize>(
    map: &Map<String, Value>,
    key: &str,
    limit: f64,
) -> Result<Option<[f32; N]>, RpcError> {
    let Some(v) = map.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let expected = format!("an array of {N} numbers within ±{limit}");
    let arr = v
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| bad(key, &expected))?;
    let mut out = [0.0f32; N];
    for (slot, item) in out.iter_mut().zip(arr) {
        match item.as_f64() {
            Some(x) if x.is_finite() && x.abs() <= limit => *slot = x as f32,
            _ => return Err(bad(key, &expected)),
        }
    }
    Ok(Some(out))
}

fn vec3(v: [f32; 3]) -> Vec3 {
    Vec3::new(v[0], v[1], v[2])
}

fn gust_json(g: &GustFront) -> Value {
    json!({
        "spawn_tick": g.spawn_tick,
        "origin_m": g.origin_m,
        "direction": g.direction,
        "speed_m_per_s": g.speed_m_per_s,
        "strength_m_per_s": g.strength_m_per_s,
        "lateral_extent_m": g.lateral_extent_m,
        "rise_m": g.rise_m,
        "decay_m": g.decay_m,
    })
}

fn kind_json(kind: &WindSourceKind) -> Value {
    let v = |x: Vec3| json!([x.x, x.y, x.z]);
    match *kind {
        WindSourceKind::Blast {
            charge_kg,
            front_speed_m_per_s,
            start_tick,
        } => {
            json!({ "kind": "blast", "charge_kg": charge_kg, "front_speed_m_per_s": front_speed_m_per_s, "start_tick": start_tick })
        }
        WindSourceKind::Rotor { thrust_n, radius_m } => json!({
            "kind": "rotor", "thrust_n": thrust_n, "radius_m": radius_m,
            "induced_m_per_s": WindSourceKind::rotor_induced_velocity(thrust_n, radius_m),
        }),
        WindSourceKind::Vehicle {
            velocity_m_per_s,
            frontal_area_m2,
        } => {
            json!({ "kind": "vehicle", "velocity_m_per_s": v(velocity_m_per_s), "frontal_area_m2": frontal_area_m2 })
        }
        WindSourceKind::Directional {
            velocity_m_per_s,
            length_m,
            radius_m,
            soft_edge_m,
        } => json!({
            "kind": "directional", "velocity_m_per_s": v(velocity_m_per_s), "length_m": length_m,
            "radius_m": radius_m, "soft_edge_m": soft_edge_m,
        }),
        WindSourceKind::Swirl {
            axis,
            core_radius_m,
            max_speed_m_per_s,
            radius_m,
            half_height_m,
        } => json!({
            "kind": "swirl", "axis": v(axis), "core_radius_m": core_radius_m,
            "max_speed_m_per_s": max_speed_m_per_s, "radius_m": radius_m, "half_height_m": half_height_m,
        }),
        WindSourceKind::Radial {
            strength_m_per_s,
            radius_m,
        } => json!({ "kind": "radial", "strength_m_per_s": strength_m_per_s, "radius_m": radius_m }),
    }
}

fn settings_json(field: &WindField) -> Value {
    json!({
        "seed": field.seed,
        "turbulence": field.turbulence_override,
        "gustiness": field.gustiness_override,
        "turbulence_intensity": field.turbulence_intensity(),
        "effective_gustiness": field.effective_gustiness(),
        "max_sources": field.max_sources,
        "focus_m": field.focus_m,
    })
}

fn sample_json(s: &WindSample) -> Value {
    json!({ "velocity": s.velocity, "turbulence": s.turbulence, "gusting": s.gusting })
}

/// `wind.field` → `{ tick, tick_hz, off, layers: { mean, profile, shelter, turbulence }, gusts,
/// dropped_gusts, sources: [{ id, position, gameplay, source, auto }], source_entities, max_sources, dropped_sources,
/// dropped_sources_last_tick, settings, at_focus }`.
#[doc(hidden)]
pub fn field(world: &mut World) -> Result<Value, RpcError> {
    let authored: std::collections::BTreeSet<u64> = world
        .query_filtered::<Entity, With<WindSource>>()
        .iter(world)
        .map(Entity::to_bits)
        .collect();
    let source_entities = authored.len();
    let field = world.get_resource::<WindField>().ok_or_else(no_field)?;
    let weights = kaimal_octave_weights();
    let rough = &field.roughness;
    let (shelter, wake) = field.shelter_at(field.focus_m);
    let sources: Vec<Value> = field
        .sources
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "position": s.position,
                "gameplay": s.source.gameplay,
                "source": kind_json(&s.source.kind),
                // Offered without a WindSource entity: a moving body's automatic wake (ADR-11113).
                "auto": !authored.contains(&s.id),
            })
        })
        .collect();
    Ok(json!({
        "tick": field.tick,
        "tick_hz": field.tick_hz,
        "off": field.off,
        "layers": {
            "mean": { "mean_m_per_s": field.mean_m_per_s, "speed_m_per_s": field.mean_speed() },
            "profile": {
                "reference_height_m": regia_scene::wind_field::WIND_REFERENCE_HEIGHT_M,
                "ground_height_m": field.ground_height_m,
                "roughness_default_m": rough.default_m,
                "roughness_map": { "width": rough.width, "depth": rough.depth, "cell_m": rough.cell_m, "origin_m": rough.origin_m },
                "canopy_height_m": field.canopy_height_m,
                "canopy_attenuation": field.canopy_attenuation,
            },
            "shelter": {
                "at_focus": shelter,
                "wake_at_focus": wake,
                "maps": field.shelter.table.is_some() || field.shelter.canopy.is_some(),
                "table": field.shelter.table.as_deref().map(|t| json!({
                    "origin_m": t.origin_m,
                    "cell_m": t.cell_m,
                    "width": t.width,
                    "depth": t.depth,
                    "sectors": regia_scene::wind_field::SHELTER_SECTORS,
                })),
                "canopy": field.shelter.canopy.as_deref().map(|c| json!({
                    "origin_m": c.origin_m,
                    "cell_m": c.cell_m,
                    "width": c.width,
                    "depth": c.depth,
                })),
                "generation": field.shelter.generation,
                "ground_at_focus_m": field.ground_at(field.focus_m[0], field.focus_m[2]),
            },
            "turbulence": {
                "intensity": field.turbulence_intensity(),
                "sigma_m_per_s": field.turbulence_intensity() * field.mean_speed(),
                "octave_wavelengths_m": WIND_OCTAVE_WAVELENGTH_M,
                "octave_weights": weights,
            },
        },
        "gusts": field.gusts.iter().map(gust_json).collect::<Vec<_>>(),
        "dropped_gusts": field.dropped_gusts,
        "max_gusts": WIND_GUSTS_MAX,
        "sources": sources,
        "source_entities": source_entities,
        "max_sources": field.max_sources,
        "dropped_sources": field.dropped_sources,
        "dropped_sources_last_tick": field.dropped_sources_last_tick,
        "settings": settings_json(field),
        "at_focus": sample_json(&field.sample(field.focus_m, field.tick)),
    }))
}

/// `wind.sample { points: [[x, y, z], …], tick? }` → `{ tick, samples: [{ velocity, turbulence,
/// gusting }] }` from the CPU mirror (the field's current tick by default).
#[doc(hidden)]
pub fn sample(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let field = world.get_resource::<WindField>().ok_or_else(no_field)?;
    let expected = "an array of 1 to 4096 [x, y, z] points (finite, within ±1e7 m)";
    let points = map
        .get("points")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("points", expected))?;
    if points.is_empty() || points.len() > WIND_SAMPLE_MAX_POINTS {
        return Err(bad("points", expected));
    }
    let tick = match map.get("tick") {
        None | Some(Value::Null) => field.tick,
        Some(v) => v.as_u64().ok_or_else(|| bad("tick", "a non-negative integer"))?,
    };
    let frame = field.frame(tick);
    let mut samples = Vec::with_capacity(points.len());
    for p in points {
        let xyz = p
            .as_array()
            .filter(|a| a.len() == 3)
            .and_then(|a| {
                let f = |i: usize| a[i].as_f64().filter(|x| x.is_finite() && x.abs() <= 1.0e7);
                Some([f(0)? as f32, f(1)? as f32, f(2)? as f32])
            })
            .ok_or_else(|| bad("points", expected))?;
        samples.push(sample_json(&frame.sample(xyz)));
    }
    Ok(json!({ "tick": tick, "samples": samples }))
}

/// `wind.set_field { turbulence?, gustiness?, seed?, max_sources?, focus? }` → `{ before, after,
/// inserted }`. Inserts a default field when there is none. `turbulence` and `gustiness` pin the
/// value (`null` returns it to the weather's).
#[doc(hidden)]
pub fn set_field(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let pin = |key: &str| -> Result<Option<Option<f32>>, RpcError> {
        match map.get(key) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(_) => Ok(Some(number(map, key, 0.0, 1.0)?.map(|x| x as f32))),
        }
    };
    let turbulence = pin("turbulence")?;
    let gustiness = pin("gustiness")?;
    let seed = match map.get("seed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| bad("seed", "a non-negative integer"))?),
    };
    let max_sources = number(map, "max_sources", 1.0, f64::from(WIND_SOURCES_HARD_LIMIT))?;
    if max_sources.is_some_and(|m| m.fract() != 0.0) {
        return Err(bad("max_sources", "an integer in 1..=64"));
    }
    let focus = vector::<3>(map, "focus", 1.0e7)?;
    let inserted = !world.contains_resource::<WindField>();
    if inserted {
        world.insert_resource(WindField::default());
    }
    let mut field = world.resource_mut::<WindField>();
    let before = settings_json(&field);
    if let Some(t) = turbulence {
        field.turbulence_override = t;
    }
    if let Some(g) = gustiness {
        field.gustiness_override = g;
    }
    if let Some(seed) = seed {
        field.seed = seed;
    }
    if let Some(m) = max_sources {
        field.max_sources = m as u32;
    }
    if let Some(f) = focus {
        field.focus_m = f;
    }
    Ok(json!({ "before": before, "after": settings_json(&field), "inserted": inserted }))
}

/// `wind.gust { amplitude, direction?, extent?, speed_m_per_s?, distance_m? }` → `{ gust,
/// peak_tick_at_focus, gusts_in_flight }`: a front that leaves a line `distance_m` upwind of the
/// focus now.
#[doc(hidden)]
pub fn gust(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let amplitude = number(map, "amplitude", 0.0, MAX_SPEED)?
        .ok_or_else(|| bad("amplitude", "the extra wind at the peak, m/s, 0..=200"))?
        as f32;
    let direction = vector::<2>(map, "direction", 1.0e6)?;
    let extent = number_or(map, "extent", 10.0, 2_000.0, 200.0)?;
    let speed = number(map, "speed_m_per_s", 1.0, MAX_SPEED)?;
    let distance = number_or(map, "distance_m", 0.0, 5_000.0, 50.0)?;
    let rise = number_or(map, "rise_m", 1.0, 200.0, 15.0)?;
    let decay = number_or(map, "decay_m", 1.0, 1_000.0, 60.0)?;
    let mut field = world.get_resource_mut::<WindField>().ok_or_else(no_field)?;
    if field.gusts.len() >= WIND_GUSTS_MAX {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "wind_gust_limit",
            format!("{WIND_GUSTS_MAX} gust fronts are in flight"),
            "wait for a front to pass the focus (wind.field lists them)",
        ));
    }
    let dir = match direction {
        Some([x, z]) => {
            let len = x.hypot(z);
            if len.is_nan() || len <= 1.0e-6 {
                return Err(bad("direction", "a non-zero [x, z]"));
            }
            [x / len, z / len]
        }
        None => {
            let s = field.mean_speed();
            if s > 1.0e-3 {
                [field.mean_m_per_s[0] / s, field.mean_m_per_s[1] / s]
            } else {
                [1.0, 0.0]
            }
        }
    };
    let speed = speed.map_or_else(|| (1.1 * field.mean_speed()).max(2.0), |s| s as f32);
    let focus = [field.focus_m[0], field.focus_m[2]];
    let gust = GustFront {
        spawn_tick: field.tick,
        origin_m: [focus[0] - dir[0] * distance, focus[1] - dir[1] * distance],
        direction: dir,
        speed_m_per_s: speed,
        strength_m_per_s: amplitude,
        lateral_extent_m: extent,
        rise_m: rise,
        decay_m: decay,
    };
    field.push_gust(gust);
    let hz = field.tick_hz;
    Ok(json!({
        "gust": gust_json(&gust),
        "peak_tick_at_focus": gust.peak_tick_at(focus, hz),
        "gusts_in_flight": field.gusts.len(),
    }))
}

fn parse_kind(map: &Map<String, Value>, tick: u64) -> Result<WindSourceKind, RpcError> {
    let kind = map
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("kind", "one of blast, rotor, vehicle, directional, swirl, radial"))?;
    let speed3 = |key: &str, default: [f32; 3]| -> Result<Vec3, RpcError> {
        Ok(vec3(vector::<3>(map, key, MAX_SPEED)?.unwrap_or(default)))
    };
    Ok(match kind {
        "blast" => WindSourceKind::Blast {
            charge_kg: number_or(map, "charge_kg", 0.001, 1.0e6, 10.0)?,
            front_speed_m_per_s: match number(map, "front_speed_m_per_s", 0.0, 2_000.0)? {
                None => WIND_BLAST_FRONT_SPEED_M_PER_S,
                // The charge's own decaying front (ADR-17526).
                Some(0.0) => WIND_BLAST_DECAYING_FRONT,
                Some(_) => number_or(map, "front_speed_m_per_s", 1.0, 2_000.0, 0.0)?,
            },
            start_tick: match map.get("start_tick") {
                None | Some(Value::Null) => tick,
                Some(v) => v
                    .as_u64()
                    .ok_or_else(|| bad("start_tick", "a non-negative integer"))?,
            },
        },
        "rotor" => WindSourceKind::Rotor {
            thrust_n: number_or(map, "thrust_n", 1.0, 1.0e7, 19_620.0)?,
            radius_m: number_or(map, "radius_m", 0.1, 100.0, 5.0)?,
        },
        "vehicle" => WindSourceKind::Vehicle {
            velocity_m_per_s: speed3("velocity_m_per_s", [10.0, 0.0, 0.0])?,
            frontal_area_m2: number_or(map, "frontal_area_m2", 0.01, 500.0, 3.0)?,
        },
        "directional" => {
            let v = speed3("velocity_m_per_s", [0.0, 0.0, 5.0])?;
            if v == Vec3::ZERO {
                return Err(bad("velocity_m_per_s", "a non-zero velocity"));
            }
            WindSourceKind::Directional {
                velocity_m_per_s: v,
                length_m: number_or(map, "length_m", 0.1, 1_000.0, 10.0)?,
                radius_m: number_or(map, "radius_m", 0.1, 500.0, 2.0)?,
                soft_edge_m: number_or(map, "soft_edge_m", 0.0, 100.0, 0.5)?,
            }
        }
        "swirl" => {
            let axis = vec3(vector::<3>(map, "axis", 1.0e6)?.unwrap_or([0.0, 1.0, 0.0]));
            if axis.length() <= 1.0e-6 {
                return Err(bad("axis", "a non-zero axis"));
            }
            WindSourceKind::Swirl {
                axis,
                core_radius_m: number_or(map, "core_radius_m", 0.01, 500.0, 2.0)?,
                max_speed_m_per_s: number_or(map, "max_speed_m_per_s", -MAX_SPEED, MAX_SPEED, 10.0)?,
                radius_m: number_or(map, "radius_m", 0.1, 1_000.0, 20.0)?,
                half_height_m: number_or(map, "half_height_m", 0.1, 1_000.0, 10.0)?,
            }
        }
        "radial" => WindSourceKind::Radial {
            strength_m_per_s: number_or(map, "strength_m_per_s", -MAX_SPEED, MAX_SPEED, 5.0)?,
            radius_m: number_or(map, "radius_m", 0.1, 1_000.0, 5.0)?,
        },
        _ => {
            return Err(bad(
                "kind",
                "one of blast, rotor, vehicle, directional, swirl, radial",
            ));
        }
    })
}

/// `wind.add_source { kind, position, gameplay?, …kind parameters }` → `{ id, source,
/// source_entities }`: spawns an entity with a `WindSource` and a `Transform` at `position`.
/// Refused with `wind_source_limit` when the tier's limit of sources already exists.
#[doc(hidden)]
pub fn add_source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let (tick, limit) = {
        let field = world.get_resource::<WindField>().ok_or_else(no_field)?;
        (
            field.tick,
            field.max_sources.min(WIND_SOURCES_HARD_LIMIT) as usize,
        )
    };
    let position = vector::<3>(map, "position", 1.0e7)?
        .ok_or_else(|| bad("position", "an array of 3 numbers within ±1e7"))?;
    let kind = parse_kind(map, tick)?;
    let gameplay = match map.get("gameplay") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| bad("gameplay", "a boolean"))?,
    };
    let existing = world.query::<&WindSource>().iter(world).count();
    if existing >= limit {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "wind_source_limit",
            format!("{existing} wind sources exist and this tier evaluates {limit}"),
            "remove one with wind.remove_source, or raise max_sources with wind.set_field (at most 64)",
        ));
    }
    let entity = world
        .spawn((
            Transform::from_translation(vec3(position)),
            WindSource { kind, gameplay },
        ))
        .id();
    Ok(json!({
        "id": entity.to_bits(),
        "position": position,
        "gameplay": gameplay,
        "source": kind_json(&kind),
        "source_entities": existing + 1,
    }))
}

/// `wind.remove_source { id }` → `{ removed }`: despawns the entity if it carries a `WindSource`.
#[doc(hidden)]
pub fn remove_source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let id = map
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad("id", "the integer id wind.add_source returned"))?;
    let entity = Entity::try_from_bits(id).ok_or_else(|| bad("id", "an entity id"))?;
    let is_source = world.get_entity(entity).is_ok_and(|e| e.contains::<WindSource>());
    if !is_source {
        return Err(RpcError::not_found(
            format!("no wind source with id {id}"),
            "wind.field lists the sources this tick (sources[].id)",
        ));
    }
    if !world.despawn(entity) {
        return Err(RpcError::not_found(
            format!("wind source {id} could not be removed"),
            "wind.field lists the sources this tick (sources[].id)",
        ));
    }
    Ok(json!({ "removed": id }))
}

/// `wind.apply_preset { name }` → `{ name, mean_m_per_s, gustiness, inserted }`.
///
/// `name: "trade"` writes the trade mean (6 m/s on world +X) and gustiness 0.08 onto the field,
/// inserting a default field when the app has none. Seed, gust fronts and `gustiness_override`
/// stay as they were, so a later weather pin still wins. Any other name, including a missing
/// name, is `unknown_preset`.
#[doc(hidden)]
pub fn apply_preset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    let name = match map.get("name") {
        Some(Value::String(s)) => s.as_str(),
        None | Some(Value::Null) => "",
        Some(_) => return Err(bad("name", "a preset name")),
    };
    if name != "trade" {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "unknown_preset",
            format!("unknown wind preset {name:?}"),
            "the only preset is \"trade\" (6 m/s on world +X, gustiness 0.08)",
        ));
    }
    let trade = WindField::trade();
    let inserted = !world.contains_resource::<WindField>();
    if inserted {
        world.insert_resource(WindField::default());
    }
    let mut field = world.resource_mut::<WindField>();
    field.mean_m_per_s = trade.mean_m_per_s;
    field.gustiness = trade.gustiness;
    Ok(json!({
        "name": "trade",
        "mean_m_per_s": field.mean_m_per_s,
        "gustiness": field.gustiness,
        "inserted": inserted,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn param(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d["param"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    /// ADR-11113: `wind.field` marks a source offered without a `WindSource` entity (a moving
    /// body's automatic wake) `auto: true`, and `wind.remove_source` refuses it.
    #[test]
    fn auto_wakes_are_marked_and_not_removable() {
        let mut world = World::new();
        world.insert_resource(WindField::default());
        let authored = WindSource {
            kind: WindSourceKind::Radial {
                strength_m_per_s: 2.0,
                radius_m: 3.0,
            },
            gameplay: false,
        };
        let placed = world.spawn((Transform::default(), authored)).id();
        let car = world.spawn(Transform::default()).id();
        let wake = WindSource {
            kind: WindSourceKind::Vehicle {
                velocity_m_per_s: Vec3::new(15.0, 0.0, 0.0),
                frontal_area_m2: 3.0,
            },
            gameplay: false,
        };
        world.resource_mut::<WindField>().set_sources(vec![
            regia_scene::wind_field::WindSourceInstance {
                id: placed.to_bits(),
                position: [0.0; 3],
                source: authored,
            },
            regia_scene::wind_field::WindSourceInstance {
                id: car.to_bits(),
                position: [0.0; 3],
                source: wake,
            },
        ]);
        let out = field(&mut world).expect("field");
        let list = out["sources"].as_array().expect("sources");
        let by_id = |id: u64| list.iter().find(|s| s["id"] == id).expect("listed");
        assert_eq!(by_id(placed.to_bits())["auto"], false);
        assert_eq!(by_id(car.to_bits())["auto"], true);
        assert_eq!(by_id(car.to_bits())["source"]["kind"], "vehicle");
        assert_eq!(out["source_entities"], 1);
        let err = remove_source(&mut world, &json!({ "id": car.to_bits() })).expect_err("auto");
        assert_eq!(code(&err), "F0003");
        assert!(world.get_entity(car).is_ok(), "the car is not despawned");
    }

    /// Spec 141 § 14 Agent: without a field every read and play method answers F0003 with a hint;
    /// `wind.set_field` inserts it with the documented defaults.
    #[test]
    fn methods_without_a_field_and_the_set_field_defaults() {
        let mut world = World::new();
        assert_eq!(code(&field(&mut world).expect_err("no field")), "F0003");
        let points = json!({ "points": [[0.0, 10.0, 0.0]] });
        assert_eq!(code(&sample(&mut world, &points).expect_err("no field")), "F0003");
        assert_eq!(
            code(&gust(&mut world, &json!({ "amplitude": 3.0 })).expect_err("x")),
            "F0003"
        );
        let add = json!({ "kind": "radial", "position": [0.0, 1.0, 0.0] });
        assert_eq!(code(&add_source(&mut world, &add).expect_err("x")), "F0003");
        let out = set_field(&mut world, &json!({})).expect("inserts");
        assert_eq!(out["inserted"], true);
        let after = &out["after"];
        assert_eq!(after["max_sources"], 16);
        assert_eq!(after["turbulence"], Value::Null);
        assert_eq!(after["gustiness"], Value::Null);
        assert!((after["turbulence_intensity"].as_f64().expect("f") - 0.16).abs() < 1e-6);
        let read = field(&mut world).expect("field");
        assert_eq!(read["off"], false);
        assert_eq!(read["max_gusts"], 8);
        assert_eq!(read["layers"]["shelter"]["at_focus"], 1.0);
        assert_eq!(
            read["layers"]["turbulence"]["octave_wavelengths_m"],
            json!([48.0, 12.0, 3.0])
        );
    }

    /// `wind.set_field` pins and unpins, sets the seed, the limit and the focus, and refuses
    /// out-of-range values naming the parameter.
    #[test]
    fn set_field_ranges_and_pins() {
        let mut world = World::new();
        let out = set_field(
            &mut world,
            &json!({ "turbulence": 0.25, "gustiness": 0.5, "seed": 9, "max_sources": 4, "focus": [1.0, 2.0, 3.0] }),
        )
        .expect("set");
        assert_eq!(out["after"]["turbulence"], 0.25);
        assert_eq!(out["after"]["seed"], 9);
        assert_eq!(out["after"]["max_sources"], 4);
        assert_eq!(out["after"]["focus_m"], json!([1.0, 2.0, 3.0]));
        let field = world.resource::<WindField>();
        assert_eq!(field.turbulence_override, Some(0.25));
        assert_eq!(field.gustiness_override, Some(0.5));
        let out = set_field(&mut world, &json!({ "turbulence": null })).expect("unpin");
        assert_eq!(out["after"]["turbulence"], Value::Null);
        assert_eq!(out["after"]["gustiness"], 0.5, "untouched");
        for (key, value) in [
            ("turbulence", json!(1.5)),
            ("gustiness", json!(-0.1)),
            ("seed", json!(-1)),
            ("max_sources", json!(0)),
            ("max_sources", json!(65)),
            ("max_sources", json!(2.5)),
            ("focus", json!([1.0, 2.0])),
            ("turbulence", json!("high")),
        ] {
            let mut params = json!({});
            params[key] = value;
            let err = set_field(&mut world, &params).expect_err(key);
            assert_eq!(code(&err), "F0002", "{key}");
            assert_eq!(param(&err), key, "{key}");
        }
        assert_eq!(
            code(&set_field(&mut world, &json!([1])).expect_err("array")),
            "F0002"
        );
    }

    /// `wind.sample` equals the mirror, defaults to the field's tick and refuses bad points.
    #[test]
    fn sample_equals_the_mirror() {
        let mut world = World::new();
        let mut f = WindField::with_mean([6.0, 2.0]);
        f.tick = 77;
        world.insert_resource(f.clone());
        let out = sample(
            &mut world,
            &json!({ "points": [[3.0, 12.0, -4.0], [0.0, -1.0, 0.0]] }),
        )
        .expect("s");
        assert_eq!(out["tick"], 77);
        let want = f.sample([3.0, 12.0, -4.0], 77);
        assert_eq!(out["samples"][0], sample_json(&want));
        assert_eq!(
            out["samples"][1]["velocity"],
            json!([0.0, 0.0, 0.0]),
            "below ground"
        );
        let at = sample(&mut world, &json!({ "points": [[3.0, 12.0, -4.0]], "tick": 500 })).expect("s");
        assert_eq!(at["samples"][0], sample_json(&f.sample([3.0, 12.0, -4.0], 500)));
        let too_many: Vec<Value> = (0..4097).map(|_| json!([0.0, 1.0, 0.0])).collect();
        for bad_params in [
            json!({}),
            json!({ "points": [] }),
            json!({ "points": too_many }),
            json!({ "points": [[0.0, 1.0]] }),
            json!({ "points": [[0.0, 1.0, "x"]] }),
            json!({ "points": [[0.0, 1.0, 0.0]], "tick": -3 }),
        ] {
            let err = sample(&mut world, &bad_params).expect_err("bad");
            assert_eq!(code(&err), "F0002", "{bad_params}");
        }
    }

    /// `wind.gust` defaults (mean direction, extent 200, speed 1.1 x mean, 50 m upwind), its
    /// ranges and `wind_gust_limit` at eight fronts.
    #[test]
    fn gust_defaults_ranges_and_limit() {
        let mut world = World::new();
        world.insert_resource(WindField::with_mean([0.0, 10.0]));
        let out = gust(&mut world, &json!({ "amplitude": 4.0 })).expect("gust");
        let g = &out["gust"];
        assert_eq!(g["direction"], json!([0.0, 1.0]));
        assert_eq!(g["lateral_extent_m"], 200.0);
        assert_eq!(g["origin_m"], json!([0.0, -50.0]));
        assert!((g["speed_m_per_s"].as_f64().expect("f") - 11.0).abs() < 1e-5);
        assert_eq!(g["strength_m_per_s"], 4.0);
        assert!(out["peak_tick_at_focus"].as_u64().expect("tick") > 0);
        for (key, value) in [
            ("amplitude", json!(-1.0)),
            ("amplitude", json!(500.0)),
            ("extent", json!(5.0)),
            ("speed_m_per_s", json!(0.5)),
            ("direction", json!([0.0, 0.0])),
            ("distance_m", json!(9000.0)),
        ] {
            let mut params = json!({ "amplitude": 2.0 });
            params[key] = value;
            let err = gust(&mut world, &params).expect_err(key);
            assert_eq!((code(&err), param(&err)), ("F0002".to_owned(), key.to_owned()));
        }
        assert_eq!(param(&gust(&mut world, &json!({})).expect_err("x")), "amplitude");
        for _ in 1..WIND_GUSTS_MAX {
            gust(&mut world, &json!({ "amplitude": 1.0 })).expect("room");
        }
        let err = gust(&mut world, &json!({ "amplitude": 1.0 })).expect_err("full");
        assert_eq!(code(&err), "wind_gust_limit");
    }

    /// `wind.add_source` defaults per kind, its ranges, `wind_source_limit`; `wind.remove_source`
    /// removes and then answers F0003.
    #[test]
    fn sources_add_remove_defaults_and_limit() {
        let mut world = World::new();
        world.insert_resource(WindField {
            max_sources: 3,
            tick: 40,
            ..WindField::default()
        });
        let add = |world: &mut World, params: Value| add_source(world, &params);
        let blast = add(
            &mut world,
            json!({ "kind": "blast", "position": [0.0, 1.0, 0.0] }),
        )
        .expect("blast");
        assert_eq!(blast["source"]["charge_kg"], 10.0);
        assert_eq!(blast["source"]["front_speed_m_per_s"], 60.0);
        assert_eq!(blast["source"]["start_tick"], 40);
        // 0 is the charge's own decaying front; a speed between 0 and 1 is refused.
        let front = |speed: Value| json!({ "kind": "blast", "position": [0.0, 1.0, 0.0], "front_speed_m_per_s": speed });
        for bad in [json!(0.5), json!(-1.0), json!(3_000.0), json!("fast")] {
            let err = add(&mut world, front(bad)).expect_err("front speed");
            assert_eq!(param(&err), "front_speed_m_per_s");
        }
        let decaying = add(&mut world, front(json!(0))).expect("decaying blast");
        assert_eq!(decaying["source"]["front_speed_m_per_s"], 0.0);
        remove_source(&mut world, &json!({ "id": decaying["id"] })).expect("remove");
        let rotor = add(
            &mut world,
            json!({ "kind": "rotor", "position": [0.0, 20.0, 0.0], "gameplay": true }),
        )
        .expect("rotor");
        assert_eq!(rotor["source"]["thrust_n"], 19_620.0);
        assert_eq!(rotor["source"]["radius_m"], 5.0);
        assert_eq!(rotor["gameplay"], true);
        let swirl = add(
            &mut world,
            json!({ "kind": "swirl", "position": [0.0, 0.0, 0.0] }),
        )
        .expect("swirl");
        assert_eq!(swirl["source"]["axis"], json!([0.0, 1.0, 0.0]));
        assert_eq!(swirl["source_entities"], 3);
        let err = add(
            &mut world,
            json!({ "kind": "radial", "position": [0.0, 0.0, 0.0] }),
        )
        .expect_err("limit");
        assert_eq!(code(&err), "wind_source_limit");
        let id = swirl["id"].as_u64().expect("id");
        assert_eq!(
            remove_source(&mut world, &json!({ "id": id })).expect("rm")["removed"],
            id
        );
        assert_eq!(
            code(&remove_source(&mut world, &json!({ "id": id })).expect_err("gone")),
            "F0003"
        );
        assert_eq!(
            code(&remove_source(&mut world, &json!({})).expect_err("no id")),
            "F0002"
        );
        for (kind, defaults) in [
            (
                "vehicle",
                json!({ "velocity_m_per_s": [10.0, 0.0, 0.0], "frontal_area_m2": 3.0 }),
            ),
            (
                "directional",
                json!({ "velocity_m_per_s": [0.0, 0.0, 5.0], "length_m": 10.0, "radius_m": 2.0, "soft_edge_m": 0.5 }),
            ),
        ] {
            let out = add(&mut world, json!({ "kind": kind, "position": [1.0, 1.0, 1.0] })).expect(kind);
            for (k, v) in defaults.as_object().expect("o") {
                assert_eq!(&out["source"][k], v, "{kind}.{k}");
            }
            let rm = out["id"].as_u64().expect("id");
            remove_source(&mut world, &json!({ "id": rm })).expect("rm");
        }
        let radial = add(
            &mut world,
            json!({ "kind": "radial", "position": [0.0, 0.0, 0.0] }),
        )
        .expect("radial");
        assert_eq!(radial["source"]["strength_m_per_s"], 5.0);
        assert_eq!(radial["source"]["radius_m"], 5.0);
        for (params, key) in [
            (json!({ "kind": "tornado", "position": [0.0, 0.0, 0.0] }), "kind"),
            (json!({ "kind": "radial" }), "position"),
            (
                json!({ "kind": "radial", "position": [0.0, 0.0, 0.0], "radius_m": 0.0 }),
                "radius_m",
            ),
            (
                json!({ "kind": "rotor", "position": [0.0, 0.0, 0.0], "thrust_n": 0.0 }),
                "thrust_n",
            ),
            (
                json!({ "kind": "blast", "position": [0.0, 0.0, 0.0], "charge_kg": 1e9 }),
                "charge_kg",
            ),
            (
                json!({ "kind": "vehicle", "position": [0.0, 0.0, 0.0], "velocity_m_per_s": [500.0, 0.0, 0.0] }),
                "velocity_m_per_s",
            ),
            (
                json!({ "kind": "directional", "position": [0.0, 0.0, 0.0], "velocity_m_per_s": [0.0, 0.0, 0.0] }),
                "velocity_m_per_s",
            ),
            (
                json!({ "kind": "swirl", "position": [0.0, 0.0, 0.0], "axis": [0.0, 0.0, 0.0] }),
                "axis",
            ),
            (
                json!({ "kind": "radial", "position": [0.0, 0.0, 0.0], "gameplay": "yes" }),
                "gameplay",
            ),
        ] {
            let err = add(&mut world, params.clone()).expect_err("bad");
            assert_eq!(
                (code(&err), param(&err)),
                ("F0002".to_owned(), key.to_owned()),
                "{params}"
            );
        }
    }

    #[test]
    fn trade_preset_sets_the_mean_and_leaves_seed_gusts_and_the_override() {
        let mut world = World::new();
        let missing = apply_preset(&mut world, &json!({})).expect_err("no name");
        assert_eq!(code(&missing), "unknown_preset");
        crate::contract::assert_listed("wind.apply_preset", "unknown_preset");
        let hostile = apply_preset(&mut world, &json!([1, 2])).expect_err("array");
        assert_eq!(code(&hostile), "F0002");
        let typed = apply_preset(&mut world, &json!({ "name": 1 })).expect_err("number");
        assert_eq!(code(&typed), "F0002");
        let unknown = apply_preset(&mut world, &json!({ "name": "storm" })).expect_err("storm");
        assert_eq!(code(&unknown), "unknown_preset");

        world.insert_resource(WindField {
            seed: 99,
            mean_m_per_s: [1.0, 2.0],
            gustiness: 0.4,
            gustiness_override: Some(0.5),
            gusts: vec![GustFront {
                spawn_tick: 3,
                origin_m: [1.0, 2.0],
                direction: [1.0, 0.0],
                speed_m_per_s: 4.0,
                strength_m_per_s: 1.0,
                lateral_extent_m: 10.0,
                rise_m: 5.0,
                decay_m: 20.0,
            }],
            ..WindField::default()
        });
        let out = apply_preset(&mut world, &json!({ "name": "trade" })).expect("trade");
        crate::contract::assert_result_named("wind.apply_preset", &out);
        assert_eq!(out["inserted"], json!(false));
        let mean = out["mean_m_per_s"].as_array().expect("mean");
        assert!((mean[0].as_f64().unwrap_or(0.0) - 6.0).abs() < 1.0e-5);
        assert!(mean[1].as_f64().unwrap_or(1.0).abs() < 1.0e-5);
        assert!((out["gustiness"].as_f64().unwrap_or(0.0) - 0.08).abs() < 1.0e-5);
        let field = world.resource::<WindField>();
        assert_eq!(field.seed, 99);
        assert_eq!(field.gustiness_override, Some(0.5));
        assert_eq!(field.gusts.len(), 1);
        assert_eq!(field.gusts[0].spawn_tick, 3);

        let mut fresh = World::new();
        let inserted = apply_preset(&mut fresh, &json!({ "name": "trade" })).expect("insert");
        assert_eq!(inserted["inserted"], true);
        assert_eq!(fresh.resource::<WindField>().mean_m_per_s, [6.0, 0.0]);
    }
}
