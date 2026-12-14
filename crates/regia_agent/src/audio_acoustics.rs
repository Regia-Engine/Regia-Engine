// SPDX-License-Identifier: MPL-2.0
//! Agent methods for spatial acoustics (`docs/specs/16-audio.md` § 3g, ADR-11235):
//! `audio.acoustics_info` reports the tier, budget, room estimate, per-emitter spectral occlusion
//! and extended-source hearings; `audio.acoustics_set` changes the tier, budget and switches and can
//! install an analytic scene of boxes, spheres, caves and a ground; `audio.acoustics_probe` answers
//! "what would a listener here hear of a source there" (occlusion bands, diffraction edges,
//! extended-source spread, room and early reflections) without moving anything;
//! `audio.set_extended_source` turns an emitter into a line or area source.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_audio::acoustics::{
    AcousticGeometry, AcousticMaterial, AcousticPrimitives, AcousticsTier, AudioAcoustics,
    AudioExtendedSource, ExtendedHearing, ExtendedShape, ExtendedSource, OcclusionSettings, OpenFace,
    RoomEstimate, RoomProbe, SpectralLoss, SpectralOcclusion, early_reflections, reverb_drive,
};
use regia_audio::{Audio, AudioEmitter};
use regia_core::math::Vec3;
use serde_json::{Map, Value, json};

use crate::protocol::{self, RpcError};

fn require_audio(world: &World) -> Result<(), RpcError> {
    if world.get_resource::<Audio>().is_none() {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0013",
            "no audio in this app",
            "add regia_audio::AudioPlugin (regia::DefaultPlugins includes it)",
        ));
    }
    Ok(())
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn num(params: &Map<String, Value>, field: &str, range: (f32, f32)) -> Result<Option<f32>, RpcError> {
    let Some(value) = params.get(field) else {
        return Ok(None);
    };
    let n = value
        .as_f64()
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number")))? as f32;
    if !n.is_finite() || n < range.0 || n > range.1 {
        return Err(RpcError::invalid_params(format!(
            "`{field}` must be within {}..={}",
            range.0, range.1
        )));
    }
    Ok(Some(n))
}

fn flag(params: &Map<String, Value>, field: &str) -> Result<Option<bool>, RpcError> {
    params
        .get(field)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be true or false")))
        })
        .transpose()
}

fn vec3(value: &Value, field: &str) -> Result<Vec3, RpcError> {
    let bad = || RpcError::invalid_params(format!("`{field}` must be [x, y, z] numbers"));
    let a = value.as_array().filter(|a| a.len() == 3).ok_or_else(bad)?;
    let mut out = [0.0f32; 3];
    for (slot, v) in out.iter_mut().zip(a) {
        let n = v.as_f64().filter(|n| n.is_finite()).ok_or_else(bad)?;
        *slot = n as f32;
    }
    Ok(Vec3::from_array(out))
}

fn points(value: &Value, field: &str, max: usize) -> Result<Vec<Vec3>, RpcError> {
    let list = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a list of [x, y, z]")))?;
    if list.len() > max {
        return Err(RpcError::invalid_params(format!(
            "`{field}` has more than {max} points"
        )));
    }
    list.iter().map(|p| vec3(p, field)).collect()
}

fn material(obj: &Map<String, Value>) -> Result<AcousticMaterial, RpcError> {
    match obj.get("material") {
        None => Ok(AcousticMaterial::Rock),
        Some(v) => {
            let name = v
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`material` must be a name"))?;
            AcousticMaterial::from_name(name).ok_or_else(|| {
                let names: Vec<&str> = AcousticMaterial::ALL.iter().map(|m| m.name()).collect();
                RpcError::invalid_params(format!(
                    "unknown material `{name}`; use one of {}",
                    names.join(", ")
                ))
            })
        }
    }
}

/// Parses `[{ kind: box|sphere|ground|cave|tunnel, ... }]` into an analytic scene.
fn parse_primitives(value: &Value) -> Result<AcousticPrimitives, RpcError> {
    let list = value
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`primitives` must be a list of shapes"))?;
    if list.len() > 512 {
        return Err(RpcError::invalid_params("`primitives` has more than 512 shapes"));
    }
    let mut scene = AcousticPrimitives::new();
    for item in list {
        let obj = item
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("each primitive is an object with a `kind`"))?;
        let kind = crate::params::opt_str(obj, "kind")?.unwrap_or("");
        let m = material(obj)?;
        let need = |name: &str| {
            obj.get(name)
                .ok_or_else(|| RpcError::invalid_params(format!("`{kind}` needs `{name}`")))
        };
        scene = match kind {
            "ground" => scene.with_ground(num(obj, "height", (-100_000.0, 100_000.0))?.unwrap_or(0.0), m),
            "sphere" => scene.with_sphere(
                vec3(need("center")?, "center")?,
                num(obj, "radius", (0.0, 10_000.0))?
                    .ok_or_else(|| RpcError::invalid_params("`sphere` needs `radius`"))?,
                m,
            ),
            "box" => scene.with_box(
                vec3(need("center")?, "center")?,
                vec3(need("half_extents")?, "half_extents")?.abs(),
                m,
            ),
            "cave" | "tunnel" => {
                let center = vec3(need("center")?, "center")?;
                let half = vec3(need("half_extents")?, "half_extents")?.abs();
                let wall = num(obj, "wall", (0.01, 1000.0))?.unwrap_or(2.0);
                if kind == "tunnel" {
                    let along_x = crate::params::opt_str(obj, "axis")?.unwrap_or("x") == "x";
                    scene.with_tunnel(center, half, wall, m, along_x)
                } else {
                    let open = match crate::params::opt_str(obj, "open")?.unwrap_or("+z") {
                        "-x" => OpenFace::NegX,
                        "+x" => OpenFace::PosX,
                        "-z" => OpenFace::NegZ,
                        "+z" => OpenFace::PosZ,
                        other => {
                            return Err(RpcError::invalid_params(format!(
                                "`open` `{other}` is not -x, +x, -z or +z"
                            )));
                        }
                    };
                    scene.with_cave(center, half, wall, m, open)
                }
            }
            other => {
                return Err(RpcError::invalid_params(format!(
                    "primitive kind `{other}` is not box, sphere, ground, cave or tunnel"
                )));
            }
        };
    }
    Ok(scene)
}

fn bands(b: [f32; 3]) -> Value {
    json!({ "250": b[0], "1000": b[1], "4000": b[2] })
}

fn loss_json(loss: &SpectralLoss) -> Value {
    json!({
        "band_db": bands(loss.band_db),
        "gain_db": loss.gain_db(),
        "cutoff_hz": loss.cutoff_hz(),
        "fraction_blocked": loss.fraction_blocked,
        "detour_m": loss.detour_m,
        "edges": loss.edges,
    })
}

fn hearing_json(h: &ExtendedHearing) -> Value {
    json!({
        "nearest": v3(h.nearest),
        "distance": h.distance,
        "along_m": h.along_m,
        "inside": h.inside,
        "spread": h.spread,
        "gain_db": h.gain_db,
        "variation_db": h.variation_db,
        "pitch": h.pitch,
        "segments_tested": h.segments_tested,
        "taps": h.taps.iter().map(|t| json!({
            "position": v3(t.position), "weight": t.weight, "cell": t.cell,
            "variation_db": t.variation_db, "pitch": t.pitch,
        })).collect::<Vec<_>>(),
    })
}

fn room_json(est: &RoomEstimate) -> Value {
    let mix = reverb_drive(est);
    json!({
        "enclosure": est.enclosure,
        "volume_m3": est.volume_m3,
        "surface_m2": est.surface_m2,
        "absorption": bands(est.absorption),
        "rt60_s": bands(est.rt60_s),
        "rt60_sabine_s": bands(est.rt60_sabine_s),
        "damping": est.damping(),
        "mean_free_path_m": est.mean_free_path_m,
        "echo_density_per_s": est.echo_density_per_s,
        "dominant_material": est.dominant_material.map(AcousticMaterial::name),
        "planes": est.planes.iter().map(|p| json!({
            "point": v3(p.point), "normal": v3(p.normal), "area_m2": p.area_m2,
            "radius_m": p.radius_m, "material": p.material.name(),
        })).collect::<Vec<_>>(),
        "answered": est.answered,
        "reverb": {
            "weight": mix.weight, "send_db": mix.send_db, "feedback": mix.feedback,
            "damping": mix.damping, "stereo_width": mix.stereo_width,
        },
    })
}

fn budget_json(a: &AudioAcoustics) -> Value {
    let b = a.budget;
    json!({
        "occlusion": b.occlusion_enabled,
        "rays_per_emitter": b.occlusion.rays_per_emitter,
        "edge_directions": b.occlusion.edge_directions,
        "queries_per_frame": b.queries_per_frame,
        "max_occluded_emitters": b.max_occluded_emitters,
        "room": b.room_enabled,
        "room_directions": b.room.directions,
        "room_rays_per_frame": b.room.rays_per_frame,
        "early_reflections": b.room.early_reflections,
        "room_ir": b.room_ir,
        "extended": b.extended_enabled,
        "extended_taps": b.extended_taps,
    })
}

/// `audio.acoustics_info`: the tier, budget, last frame's work, the room around player 0, every
/// emitter's spectral occlusion and every extended source's hearing.
pub fn acoustics_info(world: &mut World) -> Result<Value, RpcError> {
    require_audio(world)?;
    let Some(a) = world.get_resource::<AudioAcoustics>() else {
        return Ok(json!({ "installed": false, "tier": Value::Null }));
    };
    let s = a.stats();
    Ok(json!({
        "installed": true,
        "tier": a.tier().name(),
        "enabled": a.enabled,
        "geometry": a.geometry().is_some(),
        "budget": budget_json(a),
        "listener": v3(a.listener()),
        "frame": {
            "frames": s.frames,
            "occlusion_queries": s.occlusion_queries,
            "occluded_emitters": s.occluded_emitters,
            "blocked_emitters": s.blocked_emitters,
            "room_rays": s.room_rays,
            "extended_sources": s.extended_sources,
            "extended_segments": s.extended_segments,
            "room_ir_builds": s.room_ir_builds,
        },
        "room": room_json(a.room()),
        "room_ir": a.room_ir_ready(),
        "occlusion": a.occlusions().iter().map(|(e, l)| {
            let mut v = loss_json(l);
            v["entity"] = json!(e.to_bits());
            v
        }).collect::<Vec<_>>(),
        "extended": a.hearings().iter().map(|(e, h)| {
            let mut v = hearing_json(h);
            v["entity"] = json!(e.to_bits());
            v
        }).collect::<Vec<_>>(),
    }))
}

/// `audio.acoustics_set`: tier, switches, budgets, and optionally an analytic scene
/// (`primitives`; an empty list removes the geometry). Inserts the resource when missing (the
/// `AcousticsPlugin` system still has to run for the mixer to hear it).
pub fn acoustics_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let Some(fields) = params.as_object() else {
        return Err(RpcError::invalid_params("params must be an object"));
    };
    let tier = match fields.get("tier") {
        None => None,
        Some(v) => {
            let name = v
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`tier` must be a name"))?;
            Some(AcousticsTier::from_name(name).ok_or_else(|| {
                RpcError::invalid_params(format!("unknown tier `{name}`; use off, phone, deck or desktop"))
            })?)
        }
    };
    let scene = fields.get("primitives").map(parse_primitives).transpose()?;
    let enabled = flag(fields, "enabled")?;
    let occlusion = flag(fields, "occlusion")?;
    let room = flag(fields, "room")?;
    let room_ir = flag(fields, "room_ir")?;
    let extended = flag(fields, "extended")?;
    let queries = num(fields, "queries_per_frame", (0.0, 100_000.0))?;
    let room_rays = num(fields, "room_rays_per_frame", (0.0, 4096.0))?;
    let created = world.get_resource::<AudioAcoustics>().is_none();
    if created {
        world.insert_resource(AudioAcoustics::default());
    }
    let mut a = world.resource_mut::<AudioAcoustics>();
    if let Some(t) = tier {
        a.set_tier(t);
    }
    if let Some(v) = enabled {
        a.enabled = v;
    }
    if let Some(v) = occlusion {
        a.budget.occlusion_enabled = v;
    }
    if let Some(v) = room {
        a.budget.room_enabled = v;
    }
    if let Some(v) = room_ir {
        a.budget.room_ir = v;
    }
    if let Some(v) = extended {
        a.budget.extended_enabled = v;
    }
    if let Some(v) = queries {
        a.budget.queries_per_frame = v as usize;
    }
    if let Some(v) = room_rays {
        a.budget.room.rays_per_frame = v as usize;
    }
    let mut primitives = Value::Null;
    if let Some(scene) = scene {
        primitives = json!(scene.primitives.len());
        if scene.primitives.is_empty() {
            a.clear_geometry();
        } else {
            a.set_geometry(Arc::new(scene));
        }
    }
    Ok(json!({
        "created": created,
        "tier": a.tier().name(),
        "enabled": a.enabled,
        "geometry": a.geometry().is_some(),
        "primitives": primitives,
        "budget": budget_json(&a),
    }))
}

/// `audio.acoustics_probe`: occlusion, diffraction, extended spread, room and early reflections
/// for a listener and a source (a point `emitter`, or a `line` / `area` of points) over the
/// installed geometry or inline `primitives`. Settles every amortised state; moves nothing.
pub fn acoustics_probe(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let Some(fields) = params.as_object() else {
        return Err(RpcError::invalid_params("params must be an object"));
    };
    let listener = vec3(
        fields
            .get("listener")
            .ok_or_else(|| RpcError::invalid_params("`listener` [x, y, z] is required"))?,
        "listener",
    )?;
    let max_distance = num(fields, "max_distance", (0.001, 100_000.0))?.unwrap_or(200.0);
    let geometry: Option<Arc<dyn AcousticGeometry>> = match fields.get("primitives") {
        Some(v) => Some(Arc::new(parse_primitives(v)?)),
        None => world
            .get_resource::<AudioAcoustics>()
            .and_then(|a| a.geometry().cloned()),
    };
    let tier = world
        .get_resource::<AudioAcoustics>()
        .map_or(AcousticsTier::Desktop, AudioAcoustics::tier);
    let budget = if tier == AcousticsTier::Off {
        AcousticsTier::Desktop.budget()
    } else {
        tier.budget()
    };
    let fan = budget.occlusion.rays_per_emitter;
    let (source, hearing, targets) = if let Some(e) = fields.get("emitter") {
        (vec3(e, "emitter")?, None, Vec::new())
    } else {
        let shape = if let Some(line) = fields.get("line") {
            ExtendedShape::Line {
                points: points(line, "line", 4096)?
                    .into_iter()
                    .map(|p| p.to_array())
                    .collect(),
                closed: flag(fields, "closed")?.unwrap_or(false),
            }
        } else if let Some(area) = fields.get("area") {
            ExtendedShape::Area {
                polygon: points(area, "area", 1024)?
                    .into_iter()
                    .map(|p| p.to_array())
                    .collect(),
            }
        } else {
            return Err(RpcError::invalid_params(
                "give `emitter` [x, y, z], `line` or `area` points",
            ));
        };
        let prepared = ExtendedSource::with_shape(shape)
            .prepare()
            .ok_or_else(|| RpcError::invalid_params("a line needs 2+ finite points, an area 3+"))?;
        let h = prepared.hear(listener, max_distance);
        let targets = prepared.occlusion_targets(listener, fan);
        (h.nearest, Some(h), targets)
    };
    let mut out = json!({
        "listener": v3(listener),
        "source": v3(source),
        "distance": listener.distance(source),
        "tier": tier.name(),
        "geometry": geometry.is_some(),
        "extended": hearing.as_ref().map(hearing_json),
    });
    if let Some(geom) = geometry {
        // A line samples itself (equal-energy targets); an area a disk widened by its spread.
        let spread = hearing.as_ref().map_or(0.0, |h| h.spread);
        let settings = OcclusionSettings {
            source_radius_m: budget.occlusion.source_radius_m
                + if targets.is_empty() { 3.0 * spread } else { 0.0 },
            ..budget.occlusion
        };
        let mut occ = SpectralOcclusion::new();
        let mut queries = 0;
        for _ in 0..4 {
            let mut b = 100_000;
            queries += occ.step_toward(geom.as_ref(), listener, source, &targets, &settings, &mut b);
        }
        out["occlusion"] = loss_json(&occ.target());
        out["occlusion_queries"] = json!(queries);
        let mut probe = RoomProbe::new(budget.room);
        for _ in 0..budget.room.directions.div_ceil(budget.room.rays_per_frame.max(1)) + 1 {
            let mut b = usize::MAX;
            probe.step(geom.as_ref(), listener, 1.0 / 60.0, &mut b);
        }
        let est = probe.raw().clone();
        let refl = early_reflections(listener, source, &est.planes, Some(geom.as_ref()));
        out["room"] = room_json(&est);
        out["early_reflections"] = json!(
            refl.iter()
                .map(|r| json!({
                    "delay_ms": r.delay_s * 1000.0, "gain_db": bands(r.gain_db),
                    "direction": v3(r.direction), "material": r.material.name(),
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

/// `audio.set_extended_source`: makes `entity`'s emitter a line (`line` points, `closed`) or area
/// (`area` polygon) source, or removes that (`remove: true`).
pub fn set_extended_source(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_audio(world)?;
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "use audio.list_emitters or scene.query_entities",
        ));
    }
    if world.get::<AudioEmitter>(entity).is_none() {
        return Err(RpcError::invalid_params(format!(
            "entity {} has no AudioEmitter; add one with audio.set_emitter first",
            entity.to_bits()
        )));
    }
    let Some(fields) = params.as_object() else {
        return Err(RpcError::invalid_params("params must be an object"));
    };
    if flag(fields, "remove")? == Some(true) {
        let removed = world.entity_mut(entity).take::<AudioExtendedSource>().is_some();
        return Ok(json!({ "entity": entity.to_bits(), "removed": removed }));
    }
    let shape = if let Some(line) = fields.get("line") {
        ExtendedShape::Line {
            points: points(line, "line", 4096)?
                .into_iter()
                .map(|p| p.to_array())
                .collect(),
            closed: flag(fields, "closed")?.unwrap_or(false),
        }
    } else if let Some(area) = fields.get("area") {
        ExtendedShape::Area {
            polygon: points(area, "area", 1024)?
                .into_iter()
                .map(|p| p.to_array())
                .collect(),
        }
    } else {
        return Err(RpcError::invalid_params(
            "give `line` or `area` points, or `remove: true`",
        ));
    };
    let mut source = ExtendedSource::with_shape(shape);
    if let Some(v) = num(fields, "reference_m", (0.01, 1000.0))? {
        source.reference_m = v;
    }
    if let Some(v) = num(fields, "variation_db", (0.0, 24.0))? {
        source.variation_db = v;
    }
    if let Some(v) = num(fields, "variation_cell_m", (0.1, 1000.0))? {
        source.variation_cell_m = v;
    }
    if let Some(v) = num(fields, "seed", (0.0, 4_294_967_295.0))? {
        source.seed = v as u64;
    }
    let prepared = source
        .prepare()
        .ok_or_else(|| RpcError::invalid_params("a line needs 2+ finite points, an area 3+"))?;
    let length = prepared.length_m();
    world.entity_mut(entity).insert(AudioExtendedSource(source));
    Ok(json!({ "entity": entity.to_bits(), "length_m": length, "removed": false }))
}
