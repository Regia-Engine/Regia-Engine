// SPDX-License-Identifier: MPL-2.0
//! `detsim.hover_hull_seam`: steps a [`HoverSeam`] (`regia_detsim::hover::host::seam` <->
//! `regia_phys_core::seam`, ADR-15574) of up to `MAX_SEAM_HULLS` hover hulls with real per-part
//! convex hulls and up to `MAX_SEAM_BODIES` solver bodies, stateless.
//!
//! Errors: `hover_bad_params` (`data.field`, `data.reason`: `unknown_field`, `wrong_type`,
//! `out_of_range`, `too_many`, `bad_hull_shape`, `bad_mass`, `bad_seam`, `bad_body`, or a
//! `HoverParamsErrorKind` code), `hover_bad_input` (non-finite or malformed hull/body state or
//! input), and `hover_steps_limit` (`steps` outside `1..=10000`).

use std::sync::Arc;

use regia_detsim::hover::host::{
    FlatFloor, FleetHull, FleetInput, HoverBody, HoverHullGeometry, HoverHullShape, HoverRotationMode,
    HoverSeam,
};
use regia_detsim::hover::{ClimbTuning, HoverLimits, HoverParams, WorldPhysics};
use regia_detsim::tick::tick_dt;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, BodyType, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::seam::{
    EventKind, SeamEvent, SeamParams, StandIn, collider_to_shape_with_model, hull_shape_from_model,
};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::WorldDef;
use serde_json::{Map, Value, json};

use super::{bad_input, bad_params, f32_of, object, overlay};
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most hover hulls in one call.
pub(crate) const MAX_SEAM_HULLS: usize = 32;
/// Most hull types in one call.
const MAX_SEAM_HULL_TYPES: usize = 8;
/// Most solver bodies in one call.
const MAX_SEAM_BODIES: usize = 64;
/// Most convex parts in one multi-part collision model.
const MAX_HULL_PARTS: usize = 16;
/// Most vertices in one convex part point cloud.
const MAX_PART_POINTS: usize = 64;
/// Most ticks one call steps.
pub(crate) const MAX_SEAM_STEPS: u64 = 10_000;
/// Most events returned inline (totals count all events).
const MAX_LISTED_EVENTS: usize = 256;

const GUIDE_PAGE: &str = "book/agents/hover-hull-seam.md";

fn steps_limit(v: &Value) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "hover_steps_limit",
        format!("[hover_steps_limit] `steps` = {v} is not a whole number from 1 to {MAX_SEAM_STEPS}"),
        format!("split a longer run into calls; see {GUIDE_PAGE}"),
    )
}

fn array<'a>(params: &'a Value, key: &str, max: usize) -> Result<&'a [Value], RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) if items.len() <= max => Ok(items),
        Some(Value::Array(_)) => Err(bad_params(
            key,
            "too_many",
            format!("`{key}` holds more than {max} entries"),
        )),
        Some(_) => Err(bad_params(key, "wrong_type", format!("`{key}` must be an array"))),
    }
}

fn number(map: &Map<String, Value>, key: &str, what: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => f32_of(v, what),
    }
}

fn floats<const N: usize>(value: Option<&Value>, what: &str) -> Result<Option<[f32; N]>, RpcError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| bad_input(format!("`{what}` must be an array of {N} numbers")))?;
    let mut out = [0.0_f32; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = f32_of(item, what)?;
    }
    Ok(Some(out))
}

fn parse_parts_model(parts_val: &[Value], field: &str) -> Result<CollisionModel, RpcError> {
    if parts_val.is_empty() {
        return Err(bad_params(
            field,
            "bad_hull_shape",
            format!("`{field}` must contain at least one convex part"),
        ));
    }
    if parts_val.len() > MAX_HULL_PARTS {
        return Err(bad_params(
            field,
            "too_many",
            format!("`{field}` exceeds {MAX_HULL_PARTS} convex parts"),
        ));
    }
    let hp = HullParams::default();
    let mut built = Vec::with_capacity(parts_val.len());
    for (idx, entry) in parts_val.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params(field, "wrong_type", "each convex part must be an object"))?;
        let name = match map.get("name").filter(|v| !v.is_null()) {
            None => format!("part_{idx}"),
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                return Err(bad_params(
                    &format!("{field}.name"),
                    "wrong_type",
                    "part `name` must be a string",
                ));
            }
        };
        let points: Vec<[f32; 3]> = if let Some(pts_val) = map.get("points").filter(|v| !v.is_null()) {
            let arr = pts_val.as_array().ok_or_else(|| {
                bad_params(
                    &format!("{field}.points"),
                    "wrong_type",
                    "part `points` must be an array of [x, y, z]",
                )
            })?;
            if arr.len() > MAX_PART_POINTS {
                return Err(bad_params(
                    &format!("{field}.points"),
                    "too_many",
                    format!("part `{name}` exceeds {MAX_PART_POINTS} points"),
                ));
            }
            let mut pts = Vec::with_capacity(arr.len());
            for p in arr {
                pts.push(
                    floats::<3>(Some(p), &format!("{field}.points"))?
                        .ok_or_else(|| bad_input("missing point"))?,
                );
            }
            pts
        } else {
            let center = floats::<3>(map.get("center"), &format!("{field}.center"))?.unwrap_or([0.0; 3]);
            let half = floats::<3>(map.get("half"), &format!("{field}.half"))?.ok_or_else(|| {
                bad_params(
                    &format!("{field}.half"),
                    "bad_hull_shape",
                    format!("part `{name}` needs either `points` or `half`"),
                )
            })?;
            if !half.iter().all(|h| *h > 0.0) {
                return Err(bad_params(
                    &format!("{field}.half"),
                    "out_of_range",
                    format!("part `{name}` half extents must be positive"),
                ));
            }
            let mut pts = Vec::with_capacity(8);
            for sx in [-1.0f32, 1.0] {
                for sy in [-1.0, 1.0] {
                    for sz in [-1.0, 1.0] {
                        pts.push([
                            center[0] + sx * half[0],
                            center[1] + sy * half[1],
                            center[2] + sz * half[2],
                        ]);
                    }
                }
            }
            pts
        };
        let part = ConvexPart::from_points(&name, &points, &hp).ok_or_else(|| {
            bad_params(
                field,
                "bad_hull_shape",
                format!("part `{name}` did not form a valid 3D convex hull"),
            )
        })?;
        built.push(part);
    }
    CollisionModel::from_parts(built)
        .ok_or_else(|| bad_params(field, "bad_hull_shape", "collision model has no parts"))
}

fn parse_shape_spec(
    shape_val: &Value,
    field: &str,
) -> Result<(ColliderShape, Option<Arc<CollisionModel>>), RpcError> {
    let map = shape_val
        .as_object()
        .ok_or_else(|| bad_params(field, "wrong_type", format!("`{field}` must be an object")))?;
    if let Some(parts) = map.get("parts").filter(|v| !v.is_null()) {
        let arr = parts.as_array().ok_or_else(|| {
            bad_params(
                &format!("{field}.parts"),
                "wrong_type",
                "`parts` must be an array",
            )
        })?;
        let model = parse_parts_model(arr, &format!("{field}.parts"))?;
        let collider = hull_shape_from_model(&model);
        collider_to_shape_with_model(collider, Some(&model))
            .map_err(|e| bad_params(field, "bad_hull_shape", e.to_string()))?;
        return Ok((collider, Some(Arc::new(model))));
    }
    if let Some(box_val) = map.get("box").filter(|v| !v.is_null()) {
        let bmap = box_val
            .as_object()
            .ok_or_else(|| bad_params(&format!("{field}.box"), "wrong_type", "`box` must be an object"))?;
        let centre = floats::<3>(bmap.get("centre"), &format!("{field}.box.centre"))?.unwrap_or([0.0; 3]);
        let half = floats::<3>(bmap.get("half"), &format!("{field}.box.half"))?.ok_or_else(|| {
            bad_params(
                &format!("{field}.box.half"),
                "bad_hull_shape",
                "`box.half` is required",
            )
        })?;
        let collider = ColliderShape::Box { centre, half };
        collider_to_shape_with_model(collider, None)
            .map_err(|e| bad_params(field, "bad_hull_shape", e.to_string()))?;
        return Ok((collider, None));
    }
    if let Some(sphere_val) = map.get("sphere").filter(|v| !v.is_null()) {
        let smap = sphere_val.as_object().ok_or_else(|| {
            bad_params(
                &format!("{field}.sphere"),
                "wrong_type",
                "`sphere` must be an object",
            )
        })?;
        let radius = number(smap, "radius", &format!("{field}.sphere.radius"), -1.0)?;
        let collider = ColliderShape::Sphere { radius };
        collider_to_shape_with_model(collider, None)
            .map_err(|e| bad_params(field, "bad_hull_shape", e.to_string()))?;
        return Ok((collider, None));
    }
    Err(bad_params(
        field,
        "bad_hull_shape",
        format!("`{field}` must specify one of `parts`, `box`, or `sphere`"),
    ))
}

fn parse_stand_in(val: Option<&Value>, field: &str) -> Result<StandIn, RpcError> {
    match val.filter(|v| !v.is_null()) {
        None => Ok(StandIn::Kinematic),
        Some(Value::String(s)) if s == "kinematic" => Ok(StandIn::Kinematic),
        Some(Value::Object(map)) => {
            if let Some(driven) = map.get("driven").and_then(Value::as_object) {
                let hertz = number(driven, "hertz", &format!("{field}.driven.hertz"), 10.0)?;
                let damping_ratio = number(
                    driven,
                    "damping_ratio",
                    &format!("{field}.driven.damping_ratio"),
                    1.0,
                )?;
                let max_force = number(driven, "max_force", &format!("{field}.driven.max_force"), 1.0e5)?;
                if !(hertz >= 0.0 && damping_ratio >= 0.0 && max_force >= 0.0) {
                    return Err(bad_params(
                        field,
                        "out_of_range",
                        "driven stand-in parameters must be non-negative",
                    ));
                }
                Ok(StandIn::Driven {
                    hertz,
                    damping_ratio,
                    max_force,
                })
            } else {
                Err(bad_params(
                    field,
                    "wrong_type",
                    "`stand_in` must be \"kinematic\" or { \"driven\": { hertz, damping_ratio, max_force } }",
                ))
            }
        }
        Some(_) => Err(bad_params(
            field,
            "wrong_type",
            "`stand_in` must be \"kinematic\" or { \"driven\": { ... } }",
        )),
    }
}

fn parse_hull_types(params: &Value) -> Result<Vec<(FleetHull, HoverHullShape)>, RpcError> {
    let entries = array(params, "hull_types", MAX_SEAM_HULL_TYPES)?;
    let mut out = Vec::new();
    for entry in entries {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("hull_types", "wrong_type", "each hull type must be an object"))?;
        let hp: HoverParams = overlay(
            &HoverParams::DEFAULT_HULL,
            object(entry, "params")?,
            "hull_types.params",
            true,
        )?;
        hp.validate().map_err(|e| {
            bad_params(
                &format!("hull_types.params.{}", e.field),
                e.kind.code(),
                e.to_string(),
            )
        })?;
        let half_length = number(map, "half_length", "hull_types.half_length", 2.0)?;
        let half_width = number(map, "half_width", "hull_types.half_width", 1.0)?;
        let half_height_m = number(map, "half_height_m", "hull_types.half_height_m", 0.75)?;
        let mass_kg = number(map, "mass_kg", "hull_types.mass_kg", 1000.0)?;
        for (f, v) in [
            ("half_length", half_length),
            ("half_width", half_width),
            ("half_height_m", half_height_m),
        ] {
            if !(v > 0.0 && v <= 1.0e4) {
                return Err(bad_params(
                    &format!("hull_types.{f}"),
                    "out_of_range",
                    format!("`{f}` = {v} must be in (0, 10000]"),
                ));
            }
        }
        if !(mass_kg > 0.0 && mass_kg <= 1.0e7) {
            return Err(bad_params(
                "hull_types.mass_kg",
                "bad_mass",
                format!("`mass_kg` = {mass_kg} must be in (0, 1e7]"),
            ));
        }
        let fleet_hull = FleetHull::new(hp, half_length, half_width);
        let geometry = match map.get("shape").filter(|v| !v.is_null()) {
            None => HoverHullGeometry::from_fleet_hull(&fleet_hull, half_height_m),
            Some(shape_val) => {
                let (collider, model) = parse_shape_spec(shape_val, "hull_types.shape")?;
                match (collider, model) {
                    (ColliderShape::Hull { wall, .. }, Some(m)) => HoverHullGeometry::Model {
                        model: m,
                        wall_radius: wall,
                    },
                    (ColliderShape::Box { centre, half }, None) => HoverHullGeometry::Box { centre, half },
                    (ColliderShape::Sphere { radius }, None) => HoverHullGeometry::Sphere { radius },
                    _ => {
                        return Err(bad_params(
                            "hull_types.shape",
                            "bad_hull_shape",
                            "unsupported hull shape specification",
                        ));
                    }
                }
            }
        };
        let stand_in = parse_stand_in(map.get("stand_in"), "hull_types.stand_in")?;
        let hs = HoverHullShape {
            geometry,
            mass_kg,
            stand_in,
        };
        hs.validate()
            .map_err(|e| bad_params("hull_types", e.code(), e.to_string()))?;
        out.push((fleet_hull, hs));
    }
    if out.is_empty() {
        let fh = FleetHull::new(HoverParams::DEFAULT_HULL, 2.0, 1.0);
        let hs = HoverHullShape {
            geometry: HoverHullGeometry::from_fleet_hull(&fh, 0.75),
            mass_kg: 1000.0,
            stand_in: StandIn::Kinematic,
        };
        out.push((fh, hs));
    }
    Ok(out)
}

fn parse_seam_params(params: &Value) -> Result<SeamParams, RpcError> {
    let mut sp = SeamParams::default();
    let Some(map) = object(params, "seam")? else {
        return Ok(sp);
    };
    const KNOWN: &[&str] = &[
        "obstacle_mass_ratio",
        "stand_in_restitution",
        "stand_in_friction",
        "obstacle_restitution",
        "obstacle_friction",
        "event_threshold",
        "edge_axes",
        "solver_passes",
    ];
    for key in map.keys() {
        if !KNOWN.contains(&key.as_str()) {
            return Err(bad_params(
                &format!("seam.{key}"),
                "unknown_field",
                format!("`seam` has no field `{key}`"),
            ));
        }
    }
    sp.obstacle_mass_ratio = number(
        map,
        "obstacle_mass_ratio",
        "seam.obstacle_mass_ratio",
        sp.obstacle_mass_ratio,
    )?;
    sp.stand_in_restitution = number(
        map,
        "stand_in_restitution",
        "seam.stand_in_restitution",
        sp.stand_in_restitution,
    )?;
    sp.stand_in_friction = number(
        map,
        "stand_in_friction",
        "seam.stand_in_friction",
        sp.stand_in_friction,
    )?;
    sp.obstacle_restitution = number(
        map,
        "obstacle_restitution",
        "seam.obstacle_restitution",
        sp.obstacle_restitution,
    )?;
    sp.obstacle_friction = number(
        map,
        "obstacle_friction",
        "seam.obstacle_friction",
        sp.obstacle_friction,
    )?;
    sp.event_threshold = number(map, "event_threshold", "seam.event_threshold", sp.event_threshold)?;
    if !(sp.obstacle_mass_ratio > 0.0
        && (0.0..=1.0).contains(&sp.stand_in_restitution)
        && sp.stand_in_friction >= 0.0
        && (0.0..=1.0).contains(&sp.obstacle_restitution)
        && sp.obstacle_friction >= 0.0
        && sp.event_threshold >= 0.0)
    {
        return Err(bad_params(
            "seam",
            "out_of_range",
            "seam parameters are out of range",
        ));
    }
    if let Some(v) = map.get("edge_axes").filter(|v| !v.is_null()) {
        sp.pipeline.contact.edge_axes = v
            .as_bool()
            .ok_or_else(|| bad_params("seam.edge_axes", "wrong_type", "`edge_axes` must be a boolean"))?;
    }
    if let Some(v) = map.get("solver_passes").filter(|v| !v.is_null()) {
        let n = v
            .as_u64()
            .and_then(|u| u32::try_from(u).ok())
            .filter(|&u| (1..=8).contains(&u))
            .ok_or_else(|| {
                bad_params(
                    "seam.solver_passes",
                    "out_of_range",
                    "`solver_passes` must be an integer from 1 to 8",
                )
            })?;
        sp.pipeline.response.solver_passes = n;
    }
    Ok(sp)
}

fn shape_summary(shape: Option<&Shape>) -> (&'static str, usize) {
    match shape {
        Some(Shape::Hull(_)) => ("hull", 1),
        Some(Shape::Compound(c)) => ("compound", c.children().len()),
        Some(Shape::Sphere(_)) => ("sphere", 1),
        Some(Shape::Capsule(_)) => ("capsule", 1),
        Some(Shape::HalfSpace(_)) => ("half_space", 1),
        Some(Shape::Mesh(_)) => ("mesh", 1),
        Some(Shape::HeightField(_)) => ("height_field", 1),
        None => ("none", 0),
    }
}

fn event_kind_str(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Obstacle => "obstacle",
        EventKind::Push => "push",
        EventKind::ControllerPair => "controller_pair",
    }
}

fn mix_event(e: &SeamEvent, tick: u64, mix: &mut Mix) {
    mix.u64(tick);
    mix.u64(e.kind as u64);
    mix.u64(u64::from(e.a.index));
    mix.u64(u64::from(e.b.index));
    e.impulse.hash_into(mix);
    mix.f32(e.normal_impulse);
    e.point.hash_into(mix);
    e.normal.hash_into(mix);
    mix.f32(e.closing_speed);
}

fn event_json(e: &SeamEvent, tick: u64) -> Value {
    json!({
        "tick": tick,
        "kind": event_kind_str(e.kind),
        "a": e.a.index,
        "b": e.b.index,
        "impulse": [e.impulse.x, e.impulse.y, e.impulse.z],
        "normal_impulse": e.normal_impulse,
        "point": [e.point.x, e.point.y, e.point.z],
        "normal": [e.normal.x, e.normal.y, e.normal.z],
        "closing_speed": e.closing_speed,
    })
}

/// `detsim.hover_hull_seam`: step hover hulls as `regia_phys_core::seam` controllers with real
/// per-part convex hulls and solver bodies (stateless).
pub(crate) fn hover_hull_seam(params: &Value) -> Result<Value, RpcError> {
    hover_hull_seam_inner(params).map_err(|mut error| {
        if let Some(Value::String(hint)) = error.data.as_mut().and_then(|data| data.get_mut("hint")) {
            *hint = hint.replace("book/agents/det-hover.md", GUIDE_PAGE);
        }
        error
    })
}

fn hover_hull_seam_inner(params: &Value) -> Result<Value, RpcError> {
    let steps = match params.get("steps").filter(|v| !v.is_null()) {
        None => 60,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_SEAM_STEPS).contains(&n) => n,
            _ => return Err(steps_limit(v)),
        },
    };
    let dt = match params.get("dt").filter(|v| !v.is_null()) {
        None => tick_dt(),
        Some(v) => {
            let d = f32_of(v, "dt")?;
            if !(d > 0.0 && d <= 0.1) {
                return Err(bad_input(format!("`dt` = {d} must be in (0, 0.1]")));
            }
            d
        }
    };
    let mode = match params.get("mode").filter(|v| !v.is_null()) {
        None => Mode::Strict,
        Some(Value::String(s)) if s == "strict" => Mode::Strict,
        Some(Value::String(s)) if s == "fast" => Mode::Fast,
        Some(_) => {
            return Err(bad_params(
                "mode",
                "out_of_range",
                "`mode` must be \"strict\" or \"fast\"",
            ));
        }
    };
    let rotation_mode = match params.get("rotation_mode").filter(|v| !v.is_null()) {
        None => HoverRotationMode::FullAttitude,
        Some(Value::String(s)) if s == "full_attitude" => HoverRotationMode::FullAttitude,
        Some(Value::String(s)) if s == "yaw_only" => HoverRotationMode::YawOnly,
        Some(_) => {
            return Err(bad_params(
                "rotation_mode",
                "out_of_range",
                "`rotation_mode` must be \"full_attitude\" or \"yaw_only\"",
            ));
        }
    };
    let floor_y = match params.get("floor_y").filter(|v| !v.is_null()) {
        None => 0.0_f32,
        Some(v) => f32_of(v, "floor_y")?,
    };

    let hull_specs = parse_hull_types(params)?;
    let seam_params = parse_seam_params(params)?;
    let hull_entries = array(params, "hulls", MAX_SEAM_HULLS)?;
    if hull_entries.is_empty() {
        return Err(bad_input("`hulls` is required and must contain 1 to 32 entries"));
    }

    let world_def = WorldDef {
        mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    };
    let mut hs = HoverSeam::new(hull_specs, world_def, seam_params)
        .map_err(|e| bad_params("hull_types", e.code(), e.to_string()))?
        .with_rotation_mode(rotation_mode);

    let mut inputs = Vec::with_capacity(hull_entries.len());
    for entry in hull_entries {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_input("each entry of `hulls` must be an object"))?;
        let pos3 = if let Some(v) = map.get("pos").filter(|v| !v.is_null()) {
            let arr = v
                .as_array()
                .ok_or_else(|| bad_input("`hulls.pos` must be [x, z] or [x, y, z]"))?;
            match arr.len() {
                2 => [
                    f32_of(&arr[0], "hulls.pos")?,
                    floor_y,
                    f32_of(&arr[1], "hulls.pos")?,
                ],
                3 => [
                    f32_of(&arr[0], "hulls.pos")?,
                    f32_of(&arr[1], "hulls.pos")?,
                    f32_of(&arr[2], "hulls.pos")?,
                ],
                _ => return Err(bad_input("`hulls.pos` must have 2 or 3 numbers")),
            }
        } else {
            return Err(bad_input("each hull needs `pos`"));
        };
        let yaw = number(map, "yaw", "hulls.yaw", 0.0)?;
        let hull_type = match map.get("type").filter(|v| !v.is_null()) {
            None => 0u32,
            Some(v) => v
                .as_u64()
                .and_then(|u| u32::try_from(u).ok())
                .filter(|&u| (u as usize) < hs.fleet().hulls().len())
                .ok_or_else(|| bad_params("hulls.type", "out_of_range", "`hulls.type` is out of range"))?,
        };
        let mut body = HoverBody::at_rest(pos3, yaw, &hs.fleet().hulls()[hull_type as usize].params);
        if let Some(vel) = floats::<3>(map.get("velocity"), "hulls.velocity")? {
            body.state.velocity = vel;
            body.state.vertical_vel = vel[1];
        }
        let (slot, _) = hs
            .push_hull(body, hull_type)
            .map_err(|e| bad_params("hulls", e.code(), e.to_string()))?;
        let axes = floats::<3>(map.get("input"), "hulls.input")?.unwrap_or([0.0; 3]);
        inputs.push(FleetInput::new(slot, axes));
    }

    let body_entries = array(params, "bodies", MAX_SEAM_BODIES)?;
    let mut body_records = Vec::with_capacity(body_entries.len());
    for (idx, entry) in body_entries.iter().enumerate() {
        let map = entry
            .as_object()
            .ok_or_else(|| bad_params("bodies", "wrong_type", "each solver body must be an object"))?;
        let entity_index = match map.get("entity_id").filter(|v| !v.is_null()) {
            None => 1000u32 + idx as u32,
            Some(v) => v
                .as_u64()
                .and_then(|u| u32::try_from(u).ok())
                .ok_or_else(|| bad_params("bodies.entity_id", "wrong_type", "`entity_id` must be a u32"))?,
        };
        let entity = EntityId {
            index: entity_index,
            generation: 1,
        };
        let body_type = match map.get("body_type").filter(|v| !v.is_null()) {
            None => BodyType::Dynamic,
            Some(Value::String(s)) if s == "static" => BodyType::Static,
            Some(Value::String(s)) if s == "kinematic" => BodyType::Kinematic,
            Some(Value::String(s)) if s == "dynamic" => BodyType::Dynamic,
            Some(_) => {
                return Err(bad_params(
                    "bodies.body_type",
                    "out_of_range",
                    "`body_type` must be \"static\", \"kinematic\", or \"dynamic\"",
                ));
            }
        };
        let pos_arr = floats::<3>(map.get("pos"), "bodies.pos")?
            .ok_or_else(|| bad_input("each solver body needs `pos: [x, y, z]`"))?;
        let vel_arr = floats::<3>(map.get("velocity"), "bodies.velocity")?.unwrap_or([0.0; 3]);
        let shape_val = map
            .get("shape")
            .ok_or_else(|| bad_params("bodies.shape", "bad_hull_shape", "each solver body needs `shape`"))?;
        let (collider, model) = parse_shape_spec(shape_val, "bodies.shape")?;
        let solver_shape = collider_to_shape_with_model(collider, model.as_deref())
            .map_err(|e| bad_params("bodies.shape", "bad_hull_shape", e.to_string()))?;
        let mut bdef = BodyDef::new(
            body_type,
            Vec3::new(pos_arr[0], pos_arr[1], pos_arr[2]),
            ShapeDef::new(solver_shape.clone()),
        );
        bdef.linear_velocity = Vec3::new(vel_arr[0], vel_arr[1], vel_arr[2]);
        bdef.enable_sleep = false;
        let body_id = hs
            .create_body(entity, &bdef, collider, model)
            .map_err(|e| bad_params("bodies", "bad_body", e.to_string()))?;
        if body_type == BodyType::Dynamic {
            let mass_kg = number(map, "mass_kg", "bodies.mass_kg", 50.0)?;
            if !(mass_kg > 0.0 && mass_kg <= 1.0e8) {
                return Err(bad_params(
                    "bodies.mass_kg",
                    "bad_mass",
                    format!("`bodies.mass_kg` = {mass_kg} must be in (0, 1e8]"),
                ));
            }
            let unit = solver_shape.mass_data(1.0);
            if unit.mass > 0.0 {
                hs.seam_mut().world_mut().set_mass_data(
                    body_id,
                    regia_phys_core::MassData {
                        mass: mass_kg,
                        center: unit.center,
                        inertia: unit.inertia.scale(mass_kg / unit.mass),
                    },
                );
            }
        }
        body_records.push((entity, body_type, body_id));
    }

    let floor = FlatFloor(floor_y);
    let mut event_mix = Mix::new(STATE_HASH_TAG);
    let mut events_json = Vec::new();
    let mut total_events = 0usize;
    let mut push_contacts = 0usize;
    let mut obstacle_contacts = 0usize;
    let mut controller_pair_contacts = 0usize;
    let mut contacts_applied = 0usize;
    let mut max_push_depth = 0.0_f32;
    let mut max_stand_in_drift = 0.0_f32;
    let mut last_push_pairs = 0usize;
    let mut last_obstacle_pairs = 0usize;

    for tick in 0..steps {
        let rep = hs.step_all(
            &inputs,
            &floor,
            &NoStatics,
            &WorldPhysics::EARTH,
            &HoverLimits::DEFAULT,
            &ClimbTuning::AIR_TIME,
            dt,
        );
        contacts_applied += rep.contacts_applied;
        last_push_pairs = rep.seam.push_pairs;
        last_obstacle_pairs = rep.seam.obstacle_pairs;
        if rep.seam.max_push_depth > max_push_depth {
            max_push_depth = rep.seam.max_push_depth;
        }
        if rep.seam.max_stand_in_drift > max_stand_in_drift {
            max_stand_in_drift = rep.seam.max_stand_in_drift;
        }
        for e in hs.events() {
            total_events += 1;
            match e.kind {
                EventKind::Push => push_contacts += 1,
                EventKind::Obstacle => obstacle_contacts += 1,
                EventKind::ControllerPair => controller_pair_contacts += 1,
            }
            mix_event(e, tick, &mut event_mix);
            if events_json.len() < MAX_LISTED_EVENTS {
                events_json.push(event_json(e, tick));
            }
        }
    }

    let hull_types_out: Vec<Value> = hs
        .hull_shapes()
        .iter()
        .enumerate()
        .map(|(index, shape)| {
            let (kind, part_count, fingerprint) = match &shape.geometry {
                HoverHullGeometry::Model { model, .. } => {
                    let kind = if model.parts.len() == 1 {
                        "hull"
                    } else {
                        "compound"
                    };
                    let fp = model.fingerprint().ok().map(|h| format!("{h:016x}"));
                    (kind, model.parts.len(), fp)
                }
                HoverHullGeometry::Box { .. } => ("hull", 1, None),
                HoverHullGeometry::Sphere { .. } => ("sphere", 1, None),
            };
            json!({
                "index": index,
                "shape_kind": kind,
                "part_count": part_count,
                "fingerprint": fingerprint,
            })
        })
        .collect();

    let hulls_out: Vec<Value> = (0..hs.fleet().len())
        .map(|slot| {
            let body = hs.fleet().body(slot as u32);
            let entity = hs.entity_of(slot as u32);
            let (shape_kind, part_count) = shape_summary(entity.and_then(|e| hs.seam().controller_shape(e)));
            json!({
                "slot": slot,
                "entity_id": entity.map(|e| e.index),
                "pos": body.pos,
                "velocity": body.state.velocity,
                "yaw": body.state.yaw,
                "altitude": body.state.altitude,
                "shape_kind": shape_kind,
                "part_count": part_count,
            })
        })
        .collect();

    let bodies_out: Vec<Value> = body_records
        .iter()
        .map(|&(entity, body_type, body_id)| {
            let w = hs.seam().world();
            let p = w.position(body_id);
            let v = w.linear_velocity(body_id);
            let av = w.angular_velocity(body_id);
            let (shape_kind, part_count) = shape_summary(hs.seam().body_shape(entity));
            json!({
                "entity_id": entity.index,
                "body_type": match body_type {
                    BodyType::Static => "static",
                    BodyType::Kinematic => "kinematic",
                    BodyType::Dynamic => "dynamic",
                },
                "pos": [p.x, p.y, p.z],
                "velocity": [v.x, v.y, v.z],
                "angular_velocity": [av.x, av.y, av.z],
                "mass": w.mass(body_id),
                "shape_kind": shape_kind,
                "part_count": part_count,
            })
        })
        .collect();

    Ok(json!({
        "steps": steps,
        "dt": dt,
        "mode": match mode {
            Mode::Strict => "strict",
            Mode::Fast => "fast",
        },
        "rotation_mode": match rotation_mode {
            HoverRotationMode::FullAttitude => "full_attitude",
            HoverRotationMode::YawOnly => "yaw_only",
        },
        "state_hash": format!("{:016x}", hs.state_hash()),
        "event_digest": format!("{:016x}", event_mix.finish()),
        "hull_types": hull_types_out,
        "hulls": hulls_out,
        "bodies": bodies_out,
        "stats": {
            "push_pairs": last_push_pairs,
            "obstacle_pairs": last_obstacle_pairs,
            "push_contacts": push_contacts,
            "obstacle_contacts": obstacle_contacts,
            "controller_pair_contacts": controller_pair_contacts,
            "total_events": total_events,
            "contacts_applied": contacts_applied,
            "max_push_depth": max_push_depth,
            "max_stand_in_drift": max_stand_in_drift,
        },
        "events": events_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multi_part_scene(mode: &str, body_x: f32) -> Value {
        json!({
            "mode": mode,
            "steps": 60,
            "hull_types": [{
                "half_length": 2.0,
                "half_width": 2.0,
                "mass_kg": 2000.0,
                "shape": {
                    "parts": [
                        { "name": "chassis", "center": [0.0, -0.15, 0.0], "half": [2.0, 0.35, 2.0] },
                        { "name": "turret", "center": [0.0, 1.2, 0.0], "half": [0.4, 1.0, 0.5] },
                        { "name": "left_fin", "center": [-1.8, 1.1, 0.0], "half": [0.2, 0.9, 0.5] }
                    ]
                }
            }],
            "hulls": [{
                "pos": [0.0, -4.0],
                "yaw": 0.0,
                "input": [1.0, 0.0, 0.0]
            }],
            "bodies": [{
                "entity_id": 100,
                "body_type": "dynamic",
                "pos": [body_x, 2.4, 1.0],
                "mass_kg": 60.0,
                "shape": { "sphere": { "radius": 0.2 } }
            }]
        })
    }

    #[test]
    fn hover_hull_seam_uses_real_parts_and_matches_strict_and_fast() {
        let turret_strict = hover_hull_seam(&multi_part_scene("strict", 0.0)).expect("turret strict");
        let turret_fast = hover_hull_seam(&multi_part_scene("fast", 0.0)).expect("turret fast");
        assert_eq!(turret_strict["state_hash"], turret_fast["state_hash"]);
        assert_eq!(turret_strict["event_digest"], turret_fast["event_digest"]);
        assert_eq!(turret_strict["hull_types"][0]["shape_kind"], "compound");
        assert_eq!(turret_strict["hull_types"][0]["part_count"], 3);
        assert!(turret_strict["hull_types"][0]["fingerprint"].is_string());
        assert!(
            turret_strict["stats"]["push_contacts"].as_u64().unwrap_or(0) > 0,
            "turret hit should produce push contacts: {turret_strict}"
        );

        let notch = hover_hull_seam(&multi_part_scene("strict", 1.3)).expect("notch");
        assert_eq!(
            notch["stats"]["total_events"].as_u64(),
            Some(0),
            "open concave notch must not hit the suspended crate: {notch}"
        );
    }

    #[test]
    fn hover_hull_seam_refuses_bad_inputs_with_documented_codes() {
        fn err_code(e: &RpcError) -> Option<&str> {
            e.data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
        }
        let no_hulls = hover_hull_seam(&json!({})).expect_err("no hulls");
        assert_eq!(err_code(&no_hulls), Some("hover_bad_input"));
        let bad_steps = hover_hull_seam(&json!({
            "hulls": [{ "pos": [0.0, 0.0] }],
            "steps": 0
        }))
        .expect_err("zero steps");
        assert_eq!(err_code(&bad_steps), Some("hover_steps_limit"));
        let bad_shape = hover_hull_seam(&json!({
            "hull_types": [{ "shape": { "parts": [] } }],
            "hulls": [{ "pos": [0.0, 0.0] }],
            "steps": 1
        }))
        .expect_err("empty parts");
        assert_eq!(err_code(&bad_shape), Some("hover_bad_params"));
        let hint = bad_shape
            .data
            .as_ref()
            .and_then(|d| d.get("hint"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            hint.contains(GUIDE_PAGE),
            "error hint must point to {GUIDE_PAGE}: {hint}"
        );
    }
}
