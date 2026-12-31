// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for mechanical physics joints (`physics.joints`, `physics.joint_create`,
//! `physics.joint_path_sample`, `physics.joint_set_motor`; ADR-16716,
//! `book/agents/physics-joints.md`).

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::{
    Joint, JointKind, JointMotorConfig, JointNoContacts, PathControlPoint, PathMotorMode, PathRotationMode,
    PhysicsWorld, approx_path_length, closest_point_on_path, evaluate_path,
};
use regia_scene::prelude::{GlobalTransform, Transform};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;

fn coded_invalid(code: &str, msg: impl Into<String>) -> RpcError {
    RpcError::invalid_params(format!("[{code}] {}", msg.into()))
}

fn coded_not_found(code: &str, msg: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::not_found(format!("[{code}] {}", msg.into()), hint)
}

/// World position and rotation of `entity`. An identity [`GlobalTransform`] beside a [`Transform`] that is
/// not the identity has not been propagated yet, so the local transform is used then.
fn entity_pose(world: &World, entity: Entity) -> (Vec3, Quat) {
    let local = world.get::<Transform>(entity);
    match world.get::<GlobalTransform>(entity) {
        Some(global)
            if *global != GlobalTransform::IDENTITY || local.is_none_or(|l| *l == Transform::IDENTITY) =>
        {
            let (_, rotation, position) = global.0.to_scale_rotation_translation();
            (position, rotation.normalize())
        }
        _ => local.map_or((Vec3::ZERO, Quat::IDENTITY), |l| (l.translation, l.rotation)),
    }
}

fn v3_json(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn parse_entity(params: &Value, field: &str) -> Result<Entity, RpcError> {
    let bits = params
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| coded_invalid("joint_invalid_params", format!("`{field}` must be an entity u64")))?;
    Entity::try_from_bits(bits).ok_or_else(|| {
        coded_invalid(
            "joint_invalid_params",
            format!("`{field}` ({bits}) is not a valid entity id"),
        )
    })
}

fn parse_f32(v: &Value, field: &str) -> Result<f32, RpcError> {
    let n = v
        .as_f64()
        .ok_or_else(|| coded_invalid("joint_invalid_params", format!("`{field}` must be a number")))?
        as f32;
    if !n.is_finite() {
        return Err(coded_invalid(
            "joint_invalid_params",
            format!("`{field}` must be finite"),
        ));
    }
    Ok(n)
}

fn opt_f32(map: &Map<String, Value>, key: &str, default: f32) -> Result<f32, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => parse_f32(v, key),
    }
}

fn parse_vec3_val(v: &Value, field: &str) -> Result<Vec3, RpcError> {
    let arr = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| coded_invalid("joint_invalid_params", format!("`{field}` must be [x, y, z]")))?;
    Ok(Vec3::new(
        parse_f32(&arr[0], field)?,
        parse_f32(&arr[1], field)?,
        parse_f32(&arr[2], field)?,
    ))
}

fn opt_vec3(map: &Map<String, Value>, key: &str, default: Vec3) -> Result<Vec3, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => parse_vec3_val(v, key),
    }
}

fn parse_rotation_mode(s: &str) -> Result<PathRotationMode, RpcError> {
    match s {
        "free" => Ok(PathRotationMode::Free),
        "around_tangent" => Ok(PathRotationMode::AroundTangent),
        "around_normal" => Ok(PathRotationMode::AroundNormal),
        "around_binormal" => Ok(PathRotationMode::AroundBinormal),
        "to_path" => Ok(PathRotationMode::ToPath),
        "fully_constrained" => Ok(PathRotationMode::FullyConstrained),
        other => Err(coded_invalid(
            "joint_invalid_params",
            format!("unknown path rotation_mode `{other}`"),
        )),
    }
}

fn rotation_mode_str(mode: PathRotationMode) -> &'static str {
    match mode {
        PathRotationMode::Free => "free",
        PathRotationMode::AroundTangent => "around_tangent",
        PathRotationMode::AroundNormal => "around_normal",
        PathRotationMode::AroundBinormal => "around_binormal",
        PathRotationMode::ToPath => "to_path",
        PathRotationMode::FullyConstrained => "fully_constrained",
    }
}

fn parse_motor_mode(s: &str) -> Result<PathMotorMode, RpcError> {
    match s {
        "off" => Ok(PathMotorMode::Off),
        "velocity" => Ok(PathMotorMode::Velocity),
        "position" => Ok(PathMotorMode::Position),
        other => Err(coded_invalid(
            "joint_invalid_params",
            format!("unknown path motor_mode `{other}`"),
        )),
    }
}

fn motor_mode_str(mode: PathMotorMode) -> &'static str {
    match mode {
        PathMotorMode::Off => "off",
        PathMotorMode::Velocity => "velocity",
        PathMotorMode::Position => "position",
    }
}

fn kind_name(kind: &JointKind) -> &'static str {
    match kind {
        JointKind::Fixed => "fixed",
        JointKind::Revolute { .. } => "revolute",
        JointKind::Prismatic { .. } => "prismatic",
        JointKind::Spherical { .. } => "spherical",
        JointKind::Distance { .. } => "distance",
        JointKind::SwingTwist { .. } => "swing_twist",
        JointKind::Gear { .. } => "gear",
        JointKind::RackAndPinion { .. } => "rack_and_pinion",
        JointKind::Pulley { .. } => "pulley",
        JointKind::Path { .. } => "path",
    }
}

fn joint_entry_json(world: &World, entity: Entity, joint: &Joint) -> Value {
    let no_contacts = world.get::<JointNoContacts>(entity).is_some();
    let live = world.get_resource::<PhysicsWorld>().is_some_and(|pw| {
        pw.path_joint_fraction(entity).is_some() || world.get::<regia_physics::JointHandle>(entity).is_some()
    });

    let mut row = json!({
        "entity": entity.to_bits(),
        "connected": joint.connected.to_bits(),
        "kind": kind_name(&joint.kind),
        "anchor": v3_json(joint.anchor),
        "connected_anchor": v3_json(joint.connected_anchor),
        "break_force": joint.break_force,
        "no_contacts": no_contacts,
        "live": live,
    });

    match &joint.kind {
        JointKind::Gear {
            axis_a,
            axis_b,
            ratio,
        } => {
            row["params"] = json!({
                "axis_a": v3_json(*axis_a),
                "axis_b": v3_json(*axis_b),
                "ratio": ratio,
            });
        }
        JointKind::RackAndPinion {
            hinge_axis,
            slider_axis,
            ratio,
        } => {
            row["params"] = json!({
                "hinge_axis": v3_json(*hinge_axis),
                "slider_axis": v3_json(*slider_axis),
                "ratio": ratio,
            });
        }
        JointKind::Pulley {
            fixed_point_a,
            fixed_point_b,
            ratio,
            min_length,
            max_length,
        } => {
            let (pa, ra) = entity_pose(world, entity);
            let (pb, rb) = entity_pose(world, joint.connected);
            let la = ((pa + ra * joint.anchor) - *fixed_point_a).length();
            let lb = ((pb + rb * joint.connected_anchor) - *fixed_point_b).length();
            row["params"] = json!({
                "fixed_point_a": v3_json(*fixed_point_a),
                "fixed_point_b": v3_json(*fixed_point_b),
                "ratio": ratio,
                "min_length": min_length,
                "max_length": max_length,
            });
            row["effective_length"] = json!(la + *ratio * lb);
        }
        JointKind::Path {
            points,
            looped,
            rotation_mode,
            motor_mode,
            motor_target,
            motor_stiffness,
            motor_damping,
            max_force,
            max_friction,
        } => {
            let approx_length = approx_path_length(points, *looped, 8);
            let live_fraction = world
                .get_resource::<PhysicsWorld>()
                .and_then(|pw| pw.path_joint_fraction(entity));
            row["params"] = json!({
                "point_count": points.len(),
                "looped": looped,
                "rotation_mode": rotation_mode_str(*rotation_mode),
                "motor_mode": motor_mode_str(*motor_mode),
                "motor_target": motor_target,
                "motor_stiffness": motor_stiffness,
                "motor_damping": motor_damping,
                "max_force": max_force,
                "max_friction": max_friction,
                "approx_length": approx_length,
            });
            if let Some(frac) = live_fraction {
                row["path_fraction"] = json!(frac);
            }
        }
        JointKind::Revolute { axis, limits, .. } | JointKind::Prismatic { axis, limits, .. } => {
            row["params"] = json!({
                "axis": v3_json(*axis),
                "limits": limits.map(|(lo, hi)| json!([lo, hi])),
            });
        }
        JointKind::Spherical { cone_limit } => {
            row["params"] = json!({ "cone_limit": cone_limit });
        }
        JointKind::Distance { min, max } => {
            row["params"] = json!({ "min": min, "max": max });
        }
        JointKind::Fixed | JointKind::SwingTwist { .. } => {
            row["params"] = json!({});
        }
    }
    row
}

/// `physics.joints`: list every entity with a `Joint` component, or inspect one named `entity`.
pub fn joints(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(ent_val) = params.get("entity").filter(|v| !v.is_null()) {
        let bits = ent_val
            .as_u64()
            .ok_or_else(|| coded_invalid("joint_invalid_params", "`entity` must be an entity u64"))?;
        let entity = Entity::try_from_bits(bits).ok_or_else(|| {
            coded_invalid(
                "joint_invalid_params",
                format!("`entity` ({bits}) is not a valid entity id"),
            )
        })?;
        let Some(joint) = world.get::<Joint>(entity).cloned() else {
            return Err(coded_not_found(
                "joint_missing_entity",
                format!("entity {bits} does not have a Joint component"),
                "call physics.joints with no entity to list all joint entities",
            ));
        };
        let entry = joint_entry_json(world, entity, &joint);
        return Ok(json!({ "count": 1, "joints": [entry] }));
    }

    let mut q = world.query::<(Entity, &Joint)>();
    let mut rows: Vec<(Entity, Joint)> = q.iter(world).map(|(e, j)| (e, j.clone())).collect();
    rows.sort_by_key(|(e, _)| e.to_bits());
    let out: Vec<Value> = rows.iter().map(|(e, j)| joint_entry_json(world, *e, j)).collect();
    Ok(json!({ "count": out.len(), "joints": out }))
}

fn parse_path_points(value: &Value, looped: bool) -> Result<Vec<PathControlPoint>, RpcError> {
    let arr = value.as_array().ok_or_else(|| {
        coded_invalid(
            "joint_invalid_params",
            "`points` must be an array of at least 2 positions or {position, tangent, normal} objects",
        )
    })?;
    if arr.len() < 2 {
        return Err(coded_invalid(
            "joint_invalid_params",
            "path joint requires at least 2 control points",
        ));
    }
    if arr.first().is_some_and(Value::is_array) {
        let mut positions = Vec::with_capacity(arr.len());
        for item in arr {
            positions.push(parse_vec3_val(item, "points")?);
        }
        return Ok(PathControlPoint::catmull_rom(&positions, Vec3::Y, looped));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(|| {
            coded_invalid(
                "joint_invalid_params",
                "each path point must be [x,y,z] or {position, tangent?, normal?}",
            )
        })?;
        let position = obj
            .get("position")
            .ok_or_else(|| coded_invalid("joint_invalid_params", "path point missing `position`"))
            .and_then(|v| parse_vec3_val(v, "position"))?;
        let tangent = opt_vec3(obj, "tangent", Vec3::X)?;
        let normal = opt_vec3(obj, "normal", Vec3::Y)?;
        out.push(PathControlPoint {
            position,
            tangent,
            normal,
        });
    }
    Ok(out)
}

/// `physics.joint_create`: create or replace a `Joint` component on `entity` connected to `connected`.
pub fn joint_create(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = parse_entity(params, "entity")?;
    let connected = parse_entity(params, "connected")?;
    if entity == connected {
        return Err(coded_invalid(
            "joint_same_body",
            "a joint cannot connect an entity to itself",
        ));
    }
    if world.get_entity(entity).is_err() {
        return Err(coded_not_found(
            "joint_missing_entity",
            format!("entity {} does not exist", entity.to_bits()),
            "spawn both bodies before calling physics.joint_create",
        ));
    }
    if world.get_entity(connected).is_err() {
        return Err(coded_not_found(
            "joint_missing_entity",
            format!("connected entity {} does not exist", connected.to_bits()),
            "spawn both bodies before calling physics.joint_create",
        ));
    }
    let root = params
        .as_object()
        .ok_or_else(|| coded_invalid("joint_invalid_params", "params must be a JSON object"))?;
    let kind_str = root
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| coded_invalid("joint_invalid_params", "`kind` string is required"))?;
    let anchor = opt_vec3(root, "anchor", Vec3::ZERO)?;
    let connected_anchor = opt_vec3(root, "connected_anchor", Vec3::ZERO)?;
    let break_force = opt_f32(root, "break_force", 0.0)?;
    if break_force < 0.0 {
        return Err(coded_invalid(
            "joint_invalid_params",
            "`break_force` cannot be negative",
        ));
    }
    let no_contacts = crate::params::opt_bool(root, "no_contacts")?.unwrap_or(false);
    let sub = crate::params::opt_object(root, "params")?.unwrap_or(root);

    let kind = match kind_str {
        "gear" => {
            let axis_a = opt_vec3(sub, "axis_a", Vec3::Z)?;
            let axis_b = opt_vec3(sub, "axis_b", Vec3::Z)?;
            if axis_a.length_squared() <= 1.0e-12 || axis_b.length_squared() <= 1.0e-12 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "gear axes must be non-zero",
                ));
            }
            let ratio = if let (Some(ta), Some(tb)) = (
                crate::params::opt_u64(sub, "teeth_a")?,
                crate::params::opt_u64(sub, "teeth_b")?,
            ) {
                if ta == 0 || tb == 0 {
                    return Err(coded_invalid(
                        "joint_invalid_params",
                        "gear tooth counts must be positive",
                    ));
                }
                tb as f32 / ta as f32
            } else {
                opt_f32(sub, "ratio", 1.0)?
            };
            if ratio.abs() <= 1.0e-6 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "gear `ratio` must be non-zero",
                ));
            }
            JointKind::Gear {
                axis_a,
                axis_b,
                ratio,
            }
        }
        "rack_and_pinion" => {
            let hinge_axis = opt_vec3(sub, "hinge_axis", Vec3::Z)?;
            let slider_axis = opt_vec3(sub, "slider_axis", Vec3::X)?;
            if hinge_axis.length_squared() <= 1.0e-12 || slider_axis.length_squared() <= 1.0e-12 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "rack_and_pinion axes must be non-zero",
                ));
            }
            let ratio = if let (Some(rt), Some(pt), Some(rl)) = (
                crate::params::opt_u64(sub, "rack_teeth")?,
                crate::params::opt_u64(sub, "pinion_teeth")?,
                sub.get("rack_length"),
            ) {
                let len = parse_f32(rl, "rack_length")?;
                if rt == 0 || pt == 0 || len <= 1.0e-6 {
                    return Err(coded_invalid(
                        "joint_invalid_params",
                        "rack_teeth, pinion_teeth and rack_length must be positive",
                    ));
                }
                (std::f32::consts::TAU * rt as f32) / (len * pt as f32)
            } else {
                opt_f32(sub, "ratio", 1.0)?
            };
            if ratio.abs() <= 1.0e-6 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "rack_and_pinion `ratio` must be non-zero",
                ));
            }
            JointKind::RackAndPinion {
                hinge_axis,
                slider_axis,
                ratio,
            }
        }
        "pulley" => {
            let fixed_point_a = sub
                .get("fixed_point_a")
                .ok_or_else(|| coded_invalid("joint_invalid_params", "pulley requires `fixed_point_a`"))
                .and_then(|v| parse_vec3_val(v, "fixed_point_a"))?;
            let fixed_point_b = sub
                .get("fixed_point_b")
                .ok_or_else(|| coded_invalid("joint_invalid_params", "pulley requires `fixed_point_b`"))
                .and_then(|v| parse_vec3_val(v, "fixed_point_b"))?;
            let ratio = opt_f32(sub, "ratio", 1.0)?;
            if ratio <= 1.0e-6 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "pulley `ratio` must be positive",
                ));
            }
            let min_length = opt_f32(sub, "min_length", 0.0)?;
            let max_length = opt_f32(sub, "max_length", -1.0)?;
            if min_length >= 0.0 && max_length >= 0.0 && min_length > max_length {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "pulley `min_length` cannot exceed `max_length`",
                ));
            }
            JointKind::Pulley {
                fixed_point_a,
                fixed_point_b,
                ratio,
                min_length,
                max_length,
            }
        }
        "path" => {
            let looped = crate::params::opt_bool(sub, "looped")?.unwrap_or(false);
            let points_val = sub
                .get("points")
                .ok_or_else(|| coded_invalid("joint_invalid_params", "path joint requires `points`"))?;
            let points = parse_path_points(points_val, looped)?;
            let rotation_mode = match crate::params::opt_str(sub, "rotation_mode")? {
                Some(s) => parse_rotation_mode(s)?,
                None => PathRotationMode::Free,
            };
            let motor_mode = match crate::params::opt_str(sub, "motor_mode")? {
                Some(s) => parse_motor_mode(s)?,
                None => PathMotorMode::Off,
            };
            let motor_target = opt_f32(sub, "motor_target", 0.0)?;
            let motor_stiffness = opt_f32(sub, "motor_stiffness", 4.0)?;
            let motor_damping = opt_f32(sub, "motor_damping", 1.0)?;
            let max_force = opt_f32(sub, "max_force", 0.0)?;
            let max_friction = opt_f32(sub, "max_friction", 0.0)?;
            if motor_stiffness < 0.0 || motor_damping < 0.0 || max_force < 0.0 || max_friction < 0.0 {
                return Err(coded_invalid(
                    "joint_invalid_params",
                    "path motor stiffness, damping, max_force and max_friction must be non-negative",
                ));
            }
            JointKind::Path {
                points,
                looped,
                rotation_mode,
                motor_mode,
                motor_target,
                motor_stiffness,
                motor_damping,
                max_force,
                max_friction,
            }
        }
        "fixed" => JointKind::Fixed,
        "revolute" => JointKind::Revolute {
            axis: opt_vec3(sub, "axis", Vec3::Z)?,
            limits: None,
            motor: None,
        },
        "prismatic" => JointKind::Prismatic {
            axis: opt_vec3(sub, "axis", Vec3::X)?,
            limits: None,
            motor: None,
        },
        "spherical" => JointKind::Spherical {
            cone_limit: sub
                .get("cone_limit")
                .filter(|v| !v.is_null())
                .map(|v| parse_f32(v, "cone_limit"))
                .transpose()?,
        },
        "distance" => JointKind::Distance {
            min: opt_f32(sub, "min", 0.0)?,
            max: opt_f32(sub, "max", 1.0)?,
        },
        other => {
            return Err(coded_invalid(
                "joint_invalid_params",
                format!("unknown joint kind `{other}`"),
            ));
        }
    };

    let joint = Joint {
        kind,
        connected,
        anchor,
        connected_anchor,
        break_force,
    };
    let mut e = world.entity_mut(entity);
    e.insert(joint.clone());
    if no_contacts {
        e.insert(JointNoContacts);
    } else {
        e.remove::<JointNoContacts>();
    }
    Ok(joint_entry_json(world, entity, &joint))
}

/// `physics.joint_path_sample`: evaluate a `JointKind::Path` at `fraction` or project world `point`.
pub fn joint_path_sample(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = parse_entity(params, "entity")?;
    let Some(joint) = world.get::<Joint>(entity).cloned() else {
        return Err(coded_not_found(
            "joint_missing_entity",
            format!("entity {} does not have a Joint component", entity.to_bits()),
            "call physics.joints to list joint entities",
        ));
    };
    let JointKind::Path { points, looped, .. } = &joint.kind else {
        return Err(coded_invalid(
            "joint_not_path",
            format!(
                "entity {} carries a `{}` joint, not a path joint",
                entity.to_bits(),
                kind_name(&joint.kind)
            ),
        ));
    };
    let (pos_a, rot_a) = entity_pose(world, entity);
    let anchor_a = pos_a + rot_a * joint.anchor;
    let approx_length = approx_path_length(points, *looped, 8);

    if let Some(pt_val) = params.get("point").filter(|v| !v.is_null()) {
        let world_pt = parse_vec3_val(pt_val, "point")?;
        let local_pt = rot_a.inverse() * (world_pt - anchor_a);
        let (fraction, _) = closest_point_on_path(points, *looped, local_pt, -1.0)
            .ok_or_else(|| coded_invalid("joint_invalid_params", "path has fewer than 2 valid points"))?;
        let sample = evaluate_path(points, *looped, fraction)
            .ok_or_else(|| coded_invalid("joint_invalid_params", "path has fewer than 2 valid points"))?;
        let wp = anchor_a + rot_a * sample.position;
        return Ok(json!({
            "entity": entity.to_bits(),
            "fraction": fraction,
            "position": v3_json(wp),
            "tangent": v3_json(rot_a * sample.tangent),
            "normal": v3_json(rot_a * sample.normal),
            "binormal": v3_json(rot_a * sample.binormal),
            "distance": (wp - world_pt).length(),
            "approx_length": approx_length,
            "looped": looped,
        }));
    }

    let fraction = match params.get("fraction").filter(|v| !v.is_null()) {
        Some(v) => parse_f32(v, "fraction")?,
        None => world
            .get_resource::<PhysicsWorld>()
            .and_then(|pw| pw.path_joint_fraction(entity))
            .unwrap_or(0.0),
    };
    let sample = evaluate_path(points, *looped, fraction)
        .ok_or_else(|| coded_invalid("joint_invalid_params", "path has fewer than 2 valid points"))?;
    Ok(json!({
        "entity": entity.to_bits(),
        "fraction": fraction,
        "position": v3_json(anchor_a + rot_a * sample.position),
        "tangent": v3_json(rot_a * sample.tangent),
        "normal": v3_json(rot_a * sample.normal),
        "binormal": v3_json(rot_a * sample.binormal),
        "speed": sample.speed,
        "approx_length": approx_length,
        "looped": looped,
    }))
}

/// Parse a finite number that must not be negative.
fn parse_non_negative(v: &Value, key: &str) -> Result<f32, RpcError> {
    let x = parse_f32(v, key)?;
    if x < 0.0 {
        return Err(coded_invalid("joint_invalid_params", format!("`{key}` < 0")));
    }
    Ok(x)
}

/// `physics.joint_set_motor`: update motor fields on a `Path`, `Revolute` or `Prismatic` joint.
pub fn joint_set_motor(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = parse_entity(params, "entity")?;
    let root = params
        .as_object()
        .ok_or_else(|| coded_invalid("joint_invalid_params", "params must be a JSON object"))?;
    let Some(mut joint) = world.get::<Joint>(entity).cloned() else {
        return Err(coded_not_found(
            "joint_missing_entity",
            format!("entity {} does not have a Joint component", entity.to_bits()),
            "call physics.joints to list joint entities",
        ));
    };

    match &mut joint.kind {
        JointKind::Path {
            motor_mode,
            motor_target,
            motor_stiffness,
            motor_damping,
            max_force,
            max_friction,
            ..
        } => {
            if let Some(m) = crate::params::opt_str(root, "motor_mode")? {
                *motor_mode = parse_motor_mode(m)?;
            }
            if let Some(v) = root.get("motor_target").filter(|v| !v.is_null()) {
                *motor_target = parse_f32(v, "motor_target")?;
            }
            if let Some(v) = root.get("motor_stiffness").filter(|v| !v.is_null()) {
                *motor_stiffness = parse_non_negative(v, "motor_stiffness")?;
            }
            if let Some(v) = root.get("motor_damping").filter(|v| !v.is_null()) {
                *motor_damping = parse_non_negative(v, "motor_damping")?;
            }
            if let Some(v) = root.get("max_force").filter(|v| !v.is_null()) {
                *max_force = parse_non_negative(v, "max_force")?;
            }
            if let Some(v) = root.get("max_friction").filter(|v| !v.is_null()) {
                *max_friction = parse_non_negative(v, "max_friction")?;
            }
        }
        JointKind::Revolute { motor, .. } | JointKind::Prismatic { motor, .. } => {
            let mut cfg = motor.unwrap_or(JointMotorConfig {
                target_position: 0.0,
                target_velocity: 0.0,
                stiffness: 0.0,
                damping: 0.0,
                max_force: 0.0,
            });
            if let Some(v) = root.get("motor_target").filter(|v| !v.is_null()) {
                let t = parse_f32(v, "motor_target")?;
                match crate::params::opt_str(root, "motor_mode")? {
                    Some("position") => cfg.target_position = t,
                    _ => cfg.target_velocity = t,
                }
            }
            if let Some(v) = root.get("motor_stiffness").filter(|v| !v.is_null()) {
                cfg.stiffness = parse_non_negative(v, "motor_stiffness")?;
            }
            if let Some(v) = root.get("motor_damping").filter(|v| !v.is_null()) {
                cfg.damping = parse_non_negative(v, "motor_damping")?;
            }
            if let Some(v) = root.get("max_force").filter(|v| !v.is_null()) {
                cfg.max_force = parse_non_negative(v, "max_force")?;
            }
            *motor = if crate::params::opt_str(root, "motor_mode")? == Some("off") {
                None
            } else {
                Some(cfg)
            };
        }
        other => {
            return Err(coded_invalid(
                "joint_no_motor",
                format!("joint kind `{}` does not have a motor", kind_name(other)),
            ));
        }
    }

    world.entity_mut(entity).insert(joint.clone());
    Ok(joint_entry_json(world, entity, &joint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_joint_create_list_sample_and_motor_roundtrip() {
        let mut world = World::new();
        let a = world
            .spawn(Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)))
            .id();
        let b = world
            .spawn(Transform::from_translation(Vec3::new(2.0, 2.0, 0.0)))
            .id();

        // Create a gear joint using tooth counts.
        let created_gear = joint_create(
            &mut world,
            &json!({
                "entity": a.to_bits(),
                "connected": b.to_bits(),
                "kind": "gear",
                "params": { "axis_a": [0, 0, 1], "axis_b": [0, 0, 1], "teeth_a": 10, "teeth_b": 30 }
            }),
        )
        .expect("gear create");
        assert_eq!(created_gear["kind"], "gear");
        assert!((created_gear["params"]["ratio"].as_f64().expect("a number") - 3.0).abs() < 1e-5);

        // Replace with a path joint and sample it.
        let created_path = joint_create(
            &mut world,
            &json!({
                "entity": a.to_bits(),
                "connected": b.to_bits(),
                "kind": "path",
                "params": {
                    "points": [[0, 0, 0], [2, 0, 0], [4, 2, 0]],
                    "looped": false,
                    "rotation_mode": "to_path",
                    "motor_mode": "velocity",
                    "motor_target": 2.0
                }
            }),
        )
        .expect("path create");
        assert_eq!(created_path["kind"], "path");
        assert_eq!(created_path["params"]["point_count"], 3);

        let listed = joints(&mut world, &json!({})).expect("list");
        assert_eq!(listed["count"], 1);

        let sampled = joint_path_sample(&mut world, &json!({ "entity": a.to_bits(), "fraction": 1.0 }))
            .expect("sample fraction");
        // World offset is a's position (0, 2, 0) + local point (2, 0, 0) = (2, 2, 0).
        let pos = sampled["position"].as_array().expect("pos array");
        assert!((pos[0].as_f64().expect("a number") - 2.0).abs() < 1e-4);
        assert!((pos[1].as_f64().expect("a number") - 2.0).abs() < 1e-4);

        let projected = joint_path_sample(
            &mut world,
            &json!({ "entity": a.to_bits(), "point": [2.0, 3.0, 0.0] }),
        )
        .expect("project point");
        assert!(projected["distance"].as_f64().expect("a number") < 1.1);

        let motored = joint_set_motor(
            &mut world,
            &json!({
                "entity": a.to_bits(),
                "motor_mode": "position",
                "motor_target": 1.5,
                "max_force": 80.0
            }),
        )
        .expect("set motor");
        assert_eq!(motored["params"]["motor_mode"], "position");
        assert!((motored["params"]["motor_target"].as_f64().expect("a number") - 1.5).abs() < 1e-5);

        // Error paths.
        let same_err = joint_create(
            &mut world,
            &json!({ "entity": a.to_bits(), "connected": a.to_bits(), "kind": "gear" }),
        )
        .expect_err("same body");
        assert!(same_err.message.contains("joint_same_body"));
    }

    #[test]
    fn hinge_and_slider_motors_reject_negative_gains_and_force() {
        for kind in [
            JointKind::Revolute {
                axis: Vec3::Z,
                limits: None,
                motor: None,
            },
            JointKind::Prismatic {
                axis: Vec3::X,
                limits: None,
                motor: None,
            },
        ] {
            let mut world = World::new();
            let connected = world.spawn(Transform::IDENTITY).id();
            let entity = world
                .spawn((
                    Transform::IDENTITY,
                    Joint {
                        connected,
                        kind,
                        ..Joint::default()
                    },
                ))
                .id();
            for key in ["motor_stiffness", "motor_damping", "max_force"] {
                let mut params = json!({ "entity": entity.to_bits(), "motor_mode": "velocity" });
                params[key] = json!(-1.0);
                let err = joint_set_motor(&mut world, &params).expect_err(key);
                assert!(
                    err.message.contains("joint_invalid_params"),
                    "{key}: {}",
                    err.message
                );
            }
        }
    }
}
