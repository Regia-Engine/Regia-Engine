// SPDX-License-Identifier: MPL-2.0
//! The agent surface of [`crate::viewport_ops`] (ADR-7204, `book/agents/viewport-tools.md`):
//! `editor.view_preset`, `editor.camera_ease`, `editor.set_pivot_mode`, `editor.set_snap`,
//! `editor.gizmo_drag`, `editor.gizmo_drag_session`, `editor.menu_invoke`, `editor.outliner_set`,
//! `editor.set_tool`, `editor.modal_transform` and `editor.rotate_step`.

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::data_panels::{opt_bool, opt_f32, str_param};
use crate::viewport::{EditorCamera, GizmoMode, GizmoSpace, GizmoState};
use crate::viewport_ops::drag_session::{
    Constraint, ConstraintKey, GizmoDragSession, numeric_motion, numeric_scale, tool_delta,
};
use crate::viewport_ops::{
    CameraEases, GizmoDelta, GizmoPivot, MAIN_CAMERA, MenuError, PivotMode, ViewPreset, gizmo_drag,
    invoke_menu,
};

/// A protocol handler.
pub type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn camera_json(camera: &EditorCamera) -> Value {
    json!({
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "yaw": camera.yaw,
        "pitch": camera.pitch,
        "eye": camera.eye().to_array(),
    })
}

fn vec3_param(params: &Value, name: &str) -> Result<Option<Vec3>, RpcError> {
    let Some(value) = params.get(name).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bad = || RpcError::invalid_params(format!("`{name}` must be an array of 3 finite numbers"));
    let items = value.as_array().filter(|a| a.len() == 3).ok_or_else(bad)?;
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = item.as_f64().ok_or_else(bad)? as f32;
        if !slot.is_finite() {
            return Err(bad());
        }
    }
    Ok(Some(Vec3::from_array(out)))
}

fn entity_param(world: &World, params: &Value, name: &str) -> Result<Option<Entity>, RpcError> {
    let Some(value) = params.get(name).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let bits = value
        .as_u64()
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be an entity id")))?;
    crate::command::resolve_entity(world, bits)
        .map(Some)
        .ok_or_else(|| {
            RpcError::not_found(format!("no entity {bits}"), "list entities with editor.hierarchy")
        })
}

/// `editor.view_preset`.
fn view_preset(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params.get("preset").and_then(Value::as_str).ok_or_else(|| {
        RpcError::invalid_params(
            "`preset` is required (perspective, top, front, side, bottom, back, opposite_side)",
        )
    })?;
    let preset = ViewPreset::from_name(name).ok_or_else(|| {
        RpcError::invalid_params(format!(
            "unknown preset `{name}` (perspective, top, front, side, bottom, back, opposite_side)"
        ))
    })?;
    let instant = params.get("instant").and_then(Value::as_bool).unwrap_or(false);
    let from = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let to = preset.pose(&from);
    let mut eases = world.get_resource_or_insert_with(CameraEases::default).clone();
    if instant {
        eases.moves.remove(&MAIN_CAMERA);
        world.insert_resource(to.clone());
    } else {
        eases.start(MAIN_CAMERA, from.clone(), to.clone());
    }
    world.insert_resource(eases);
    Ok(json!({
        "preset": preset.name(),
        "from": camera_json(&from),
        "to": camera_json(&to),
        "duration": if instant { 0.0 } else { crate::viewport_ops::EASE_SECONDS },
    }))
}

/// `editor.camera_ease`.
fn camera_ease(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let advance = match params.get("advance") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v
            .as_f64()
            .filter(|s| s.is_finite() && *s >= 0.0)
            .ok_or_else(|| RpcError::invalid_params("`advance` must be a number of seconds >= 0"))?
            as f32,
    };
    let mut eases = world.get_resource_or_insert_with(CameraEases::default).clone();
    let pose = eases.advance(MAIN_CAMERA, advance);
    let running = eases.moves.get(&MAIN_CAMERA).map(|e| (e.elapsed, e.duration));
    world.insert_resource(eases);
    if let Some(pose) = &pose {
        world.insert_resource(pose.clone());
    }
    let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    Ok(json!({
        "camera": camera_json(&camera),
        "active": running.is_some(),
        "elapsed": running.map(|r| r.0),
        "duration": running.map(|r| r.1),
    }))
}

fn pivot_json(world: &mut World) -> Value {
    let mode = world.get_resource_or_insert_with(GizmoPivot::default).0;
    let selected = world
        .get_resource::<crate::selection::Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    // An offset made for another selection lapses here as it does in the viewport's frame.
    crate::viewport_ops::lapse_pivot_offset(world, &selected);
    let offset = crate::viewport_ops::pivot_offset_for(world, &selected);
    json!({ "mode": mode.name(), "offset": offset.to_array() })
}

/// `editor.set_pivot_mode`.
fn set_pivot_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(name) = params.get("mode").and_then(Value::as_str) {
        let mode = PivotMode::from_name(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown mode `{name}` (median, individual, active, bounds)"
            ))
        })?;
        world.insert_resource(GizmoPivot(mode));
    }
    // The temporary pivot offset of the current selection (ADR-7756); null or [0,0,0] clears it.
    if let Some(value) = params.get("offset") {
        let offset = if value.is_null() {
            Vec3::ZERO
        } else {
            vec3_param(params, "offset")?.unwrap_or(Vec3::ZERO)
        };
        let selected = world
            .get_resource::<crate::selection::Selection>()
            .map(|s| s.entities().to_vec())
            .unwrap_or_default();
        if selected.is_empty() && offset != Vec3::ZERO {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "pivot_offset_no_selection",
                "a pivot offset belongs to a selection, and nothing is selected",
                "select entities with editor.select first",
            ));
        }
        crate::viewport_ops::set_pivot_offset(world, &selected, offset);
    }
    Ok(pivot_json(world))
}

/// `editor.set_snap`: the toolbar's snap toggle and step menus; the steps are saved to the project
/// (`viewport_ops::set_snap_steps`, ADR-7756).
fn set_snap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    crate::viewport_ops::ensure_snap_steps(world);
    let mut gizmo = world.get_resource_or_insert_with(GizmoState::default).clone();
    let step = |name: &str| -> Result<Option<f32>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_f64()
                .map(|x| x as f32)
                .filter(|x| x.is_finite() && *x > 0.0)
                .map(Some)
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a number > 0"))),
        }
    };
    let (distance, angle, scale) = (step("distance")?, step("angle_deg")?, step("scale")?);
    let flag = |name: &str| -> Result<Option<bool>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_bool()
                .map(Some)
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a boolean"))),
        }
    };
    let grid_step = match params.get("grid_step") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some("double") => Some(true),
            Some("halve") => Some(false),
            _ => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "grid_step_unknown",
                    format!("grid_step {v} (double, halve)"),
                    "pass \"double\" or \"halve\"",
                ));
            }
        },
    };
    let power_of_two = flag("power_of_two")?;
    // The 2D snaps (spec 86 § 17.5); every field is checked before any changes.
    crate::mode2d::scene_view::apply_snap_params(world, params)?;
    if let Some(enabled) = flag("enabled")? {
        gizmo.snap = enabled;
    }
    if let Some(on) = flag("grid_snap")? {
        gizmo.grid_snap = on;
    }
    if let Some(on) = flag("angle_snap")? {
        gizmo.angle_snap = on;
    }
    if let Some(on) = flag("scale_snap")? {
        gizmo.scale_snap = on;
    }
    world.insert_resource(gizmo);
    let io_error = |e: crate::viewport_ops::SnapStepError| {
        RpcError::new(
            regia_agent::protocol::INTERNAL_ERROR,
            e.code(),
            e.to_string(),
            "check that the project's .regia directory is writable",
        )
    };
    let mut saved = None;
    if let Some(on) = power_of_two {
        saved = crate::viewport_ops::set_grid_power_of_two(world, on).map_err(io_error)?;
    }
    if distance.is_some() || angle.is_some() || scale.is_some() {
        saved = crate::viewport_ops::set_snap_steps(world, distance, angle, scale).map_err(io_error)?;
    }
    if let Some(up) = grid_step {
        saved = crate::viewport_ops::step_grid(world, up).map_err(io_error)?.1;
    }
    let gizmo = world.get_resource_or_insert_with(GizmoState::default).clone();
    let snap2d = crate::mode2d::scene_view::snap_json(world);
    let mut out = json!({
        "enabled": gizmo.snap,
        "distance": gizmo.snap_distance,
        "angle_deg": gizmo.snap_angle_deg,
        "scale": gizmo.snap_scale,
        "grid_snap": gizmo.grid_snap,
        "angle_snap": gizmo.angle_snap,
        "scale_snap": gizmo.scale_snap,
        "power_of_two": gizmo.grid_power_of_two,
        "saved": saved.map(|p| p.display().to_string()),
    });
    if let Some(map) = out.as_object_mut() {
        map.extend(snap2d);
    }
    Ok(out)
}

/// `editor.set_tool`: the viewport tool (Q select, W translate, E rotate, R scale, the unbound
/// combined tool; Space cycles).
fn set_tool(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let cycle = opt_bool(params, "cycle")?.unwrap_or(false);
    if cycle && params.get("tool").is_some_and(|v| !v.is_null()) {
        return Err(RpcError::invalid_params("pass `tool` or `cycle`, not both"));
    }
    if cycle {
        let mut gizmo = world.get_resource_or_insert_with(GizmoState::default);
        gizmo.mode = gizmo.mode.next();
    }
    if let Some(value) = params.get("tool").filter(|v| !v.is_null()) {
        let name = value.as_str().unwrap_or_default();
        let mode = crate::viewport::GizmoMode::from_name(name).ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "tool_unknown",
                format!("tool {value} (select, translate, rotate, scale, combined)"),
                "pass one of select, translate, rotate, scale, combined",
            )
        })?;
        world.get_resource_or_insert_with(GizmoState::default).mode = mode;
    }
    let mode = world.get_resource_or_insert_with(GizmoState::default).mode;
    Ok(json!({ "tool": mode.name(), "gizmo": mode != crate::viewport::GizmoMode::Select }))
}

/// `editor.rotate_step`: the U / Shift+U keys.
fn rotate_step_call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let back = params.get("back").and_then(Value::as_bool).unwrap_or(false);
    let outcome = crate::viewport_ops::rotate_step(world, if back { -1.0 } else { 1.0 })
        .map_err(|e| crate::hierarchy_agent::hierarchy_rpc_error(&e))?;
    let degrees = world
        .get_resource_or_insert_with(GizmoState::default)
        .snap_angle_deg;
    let moved: Vec<Value> = outcome
        .moved
        .iter()
        .map(|e| {
            let t = world
                .get::<regia_scene::prelude::Transform>(*e)
                .copied()
                .unwrap_or_default();
            json!({ "entity": e.to_bits(), "translation": t.translation.to_array(), "rotation": t.rotation.to_array() })
        })
        .collect();
    Ok(json!({
        "moved": moved,
        "degrees": if back { -degrees } else { degrees },
        "pivot": outcome.pivot.map(|p| p.to_array()),
    }))
}

/// `editor.gizmo_drag`.
fn gizmo_drag_call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // The 2D scene view drags in X/Y and about Z (spec 86 § 17.4); its own fields need that view.
    let two_d = crate::mode2d::scene_view::is_active(world);
    if !two_d
        && ["axis", "shift", "invert_grid"]
            .iter()
            .any(|k| params.get(*k).is_some_and(|v| !v.is_null()))
    {
        return Err(crate::mode2d::scene_view::not_2d_view(
            "editor.gizmo_drag with axis, shift or invert_grid",
        ));
    }
    if two_d {
        crate::mode2d::scene_view::parse_drag_2d(params)?;
        let entities = crate::hierarchy_agent::entities_param(world, params)?;
        let active = entity_param(world, params, "active")?;
        return crate::mode2d::scene_view::gizmo_drag_2d(world, params, &entities, active);
    }
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    let active = entity_param(world, params, "active")?;
    let translation = vec3_param(params, "translate")?.unwrap_or(Vec3::ZERO);
    let rotation = vec3_param(params, "rotate_deg")?.map_or(Quat::IDENTITY, |deg| {
        Quat::from_euler(
            regia_core::glam::EulerRot::YXZ,
            deg.y.to_radians(),
            deg.x.to_radians(),
            deg.z.to_radians(),
        )
    });
    let scale = vec3_param(params, "scale")?.unwrap_or(Vec3::ONE);
    let duplicate = params.get("duplicate").and_then(Value::as_bool).unwrap_or(false);
    // `space` (ADR-7756): the axes `translate` and `rotate_deg` are given in; absent = the parent's.
    let delta = match params.get("space").filter(|v| !v.is_null()) {
        None => GizmoDelta {
            translation,
            rotation,
            scale,
            scale_basis: None,
        },
        Some(value) => {
            let space = crate::viewport::GizmoSpace::from_name(value.as_str().unwrap_or_default())
                .ok_or_else(|| {
                    RpcError::new(
                        INVALID_PARAMS,
                        "gizmo_space_unknown",
                        format!("space {value} (world, local, parent, view)"),
                        "pass one of world, local, parent, view",
                    )
                })?;
            let anchor = active
                .or_else(|| {
                    world
                        .get_resource::<crate::selection::Selection>()
                        .and_then(crate::selection::Selection::primary)
                        .filter(|p| entities.contains(p))
                })
                .or_else(|| entities.last().copied())
                .ok_or_else(|| {
                    crate::hierarchy_agent::hierarchy_rpc_error(
                        &crate::hierarchy_ops::HierarchyError::NoEntities,
                    )
                })?;
            let parent = crate::viewport_ops::parent_affine(world, anchor);
            let local = world
                .get::<regia_scene::prelude::Transform>(anchor)
                .copied()
                .unwrap_or_default();
            let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
            let view = crate::views::ViewCamera::of(crate::views::ViewKind::Perspective, &camera);
            let (_, parent_rotation, _) = parent.to_scale_rotation_translation();
            let basis = crate::viewport_ops::space_basis(
                space,
                crate::viewport_ops::to_world(parent, &local).rotation,
                parent_rotation,
                crate::viewport_ops::view_rotation(&view),
            );
            let mut delta = crate::viewport_ops::delta_in_parent(basis, parent, translation, rotation, scale);
            // A Parent or View space scale runs along that space's axes (KI-ED-014, ADR-10173).
            if matches!(
                space,
                crate::viewport::GizmoSpace::Parent | crate::viewport::GizmoSpace::View
            ) {
                delta.scale_basis = Some(basis);
            }
            delta
        }
    };
    let outcome = gizmo_drag(world, &entities, active, &delta, duplicate, true)
        .map_err(|e| crate::hierarchy_agent::hierarchy_rpc_error(&e))?;
    Ok(json!({
        "moved": drag_poses(world, &outcome.moved),
        "copies": outcome.copies.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "pivot": outcome.pivot.map(|p| p.to_array()),
        "pivot_mode": world.get_resource::<GizmoPivot>().copied().unwrap_or_default().0.name(),
    }))
}

/// Each entity's local pose after a drag (`moved` in `editor.gizmo_drag`'s result).
pub(crate) fn drag_poses(world: &World, entities: &[Entity]) -> Vec<Value> {
    entities
        .iter()
        .map(|e| {
            let t = world
                .get::<regia_scene::prelude::Transform>(*e)
                .copied()
                .unwrap_or_default();
            json!({
                "entity": e.to_bits(),
                "translation": t.translation.to_array(),
                "rotation": t.rotation.to_array(),
                "scale": t.scale.to_array(),
            })
        })
        .collect()
}

/// Adds the constraint vocabulary and vector sizes to `agent.schema`.
pub(crate) fn register_drag_shapes(extension: &mut regia_agent::extension::AgentExtension) {
    let method = "editor.gizmo_drag_session";
    extension.register_param_shape(
        method,
        "mode",
        json!({ "type": "string", "enum": ["translate", "rotate", "scale"] }),
    );
    extension.register_param_shape(
        method,
        "space",
        json!({ "type": "string", "enum": ["world", "local"] }),
    );
    extension.register_param_shape(
        method,
        "motion",
        json!({
            "type": "array", "minItems": 3, "maxItems": 3, "items": { "type": "number" }
        }),
    );
    let chords = json!({
        "type": "array", "maxItems": 32, "items": {
            "type": "object", "required": ["axis"], "additionalProperties": false,
            "properties": {
                "axis": { "type": "string", "enum": ["x", "y", "z"] },
                "plane": { "type": "boolean" }
            }
        }
    });
    extension.register_param_shape("editor.modal_transform", "constraints", chords.clone());
    extension.register_param_shape(
        "editor.modal_transform",
        "start",
        json!({ "type": "string", "enum": ["translate", "rotate", "scale"] }),
    );
    extension.register_param_shape(
        "editor.modal_transform",
        "amount",
        json!({ "type": ["string", "number"] }),
    );
    extension.register_param_shape(method, "constraints", chords);
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum DragAxis {
    X,
    Y,
    Z,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragChord {
    axis: DragAxis,
    #[serde(default)]
    plane: bool,
}

fn drag_constraint(params: &Value, space: GizmoSpace) -> Result<Option<Constraint>, RpcError> {
    Ok(drag_keys(params)?.into_iter().fold(None, |constraint, key| {
        Some(Constraint::press(constraint, key, space))
    }))
}

/// The `constraints` chords as axis keys, in order.
fn drag_keys(params: &Value) -> Result<Vec<ConstraintKey>, RpcError> {
    let Some(chords) = params.get("constraints").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let chords = chords
        .as_array()
        .filter(|chords| chords.len() <= 32)
        .ok_or_else(|| {
            RpcError::invalid_params("`constraints` must be an array of at most 32 axis chords")
        })?;
    chords
        .iter()
        .map(|chord| {
            let chord = DragChord::deserialize(chord)
                .map_err(|error| RpcError::invalid_params(format!("invalid constraint chord: {error}")))?;
            Ok(ConstraintKey {
                axis: chord.axis as usize,
                plane: chord.plane,
            })
        })
        .collect()
}

fn constraint_json(constraint: Option<Constraint>) -> Value {
    constraint.map_or(Value::Null, |constraint| {
        let axis = ["x", "y", "z"][constraint.key.axis];
        json!({
            "axis": axis,
            "plane": constraint.key.plane,
            "space": if constraint.local { "local" } else { "world" },
        })
    })
}

/// `editor.modal_transform`: the Shift+W/E/R keyboard transform. `start` queues it for the active
/// viewport pane, which starts it from the pointer when it next draws; later calls press axis
/// keys, type the amount, and confirm or cancel it.
fn modal_transform_call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::viewport::gizmo_drag::{LevelGizmoDrag, ModalError};
    let confirm = opt_bool(params, "confirm")?.unwrap_or(false);
    let cancel = opt_bool(params, "cancel")?.unwrap_or(false);
    if confirm && cancel {
        return Err(RpcError::invalid_params("pass `confirm` or `cancel`, not both"));
    }
    let keys = drag_keys(params)?;
    let amount = match params.get("amount").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(_) => return Err(RpcError::invalid_params("`amount` must be a number or a string")),
    };
    let stepping = confirm || cancel || !keys.is_empty() || amount.is_some();
    let mut committed = false;
    if let Some(start) = params.get("start").filter(|value| !value.is_null()) {
        if stepping {
            return Err(RpcError::invalid_params(
                "`start` queues the transform; press axes, type and finish in later calls",
            ));
        }
        let mode = start
            .as_str()
            .and_then(GizmoMode::from_name)
            .filter(|mode| !matches!(mode, GizmoMode::Select | GizmoMode::Combined))
            .ok_or_else(|| RpcError::invalid_params("`start` must be translate, rotate or scale"))?;
        if world
            .get_resource::<crate::selection::Selection>()
            .is_none_or(crate::selection::Selection::is_empty)
        {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "modal_transform_no_selection",
                "nothing is selected",
                "select entities with editor.select first",
            ));
        }
        LevelGizmoDrag::request_modal(world, mode);
    } else if stepping {
        let finish = (confirm || cancel).then_some(confirm);
        committed = LevelGizmoDrag::modal_step(world, &keys, amount.as_deref(), finish)
            .map_err(|error| match error {
                ModalError::NotLive => RpcError::new(
                    INVALID_PARAMS,
                    "modal_transform_not_live",
                    "no keyboard transform is running",
                    "call with `start` and let the viewport draw a frame; `live` then names the tool",
                ),
                ModalError::BadAmount(error) => RpcError::new(
                    INVALID_PARAMS,
                    error.code,
                    error.message,
                    "pass a typed entry: a finite number, `x,y[,z]`, `@dx,dy[,dz]`, `<angle`, or `distance@angle` (a bare positive number for scale)",
                ),
            })?
            .1;
    }
    let status = LevelGizmoDrag::modal_status(world);
    Ok(json!({
        "pending": status.pending.map(GizmoMode::name),
        "live": status.live.map(GizmoMode::name),
        "constraint": constraint_json(status.constraint),
        "typed": status.typed,
        "field": status.field,
        "committed": committed,
        "canceled": cancel,
    }))
}

fn gizmo_drag_session_call(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode = GizmoMode::from_name(str_param(params, "mode")?)
        .filter(|mode| !matches!(mode, GizmoMode::Select | GizmoMode::Combined))
        .ok_or_else(|| RpcError::invalid_params("`mode` must be translate, rotate or scale"))?;
    let space = match params.get("space").filter(|value| !value.is_null()) {
        Some(value) => value
            .as_str()
            .and_then(GizmoSpace::from_name)
            .filter(|space| matches!(space, GizmoSpace::World | GizmoSpace::Local))
            .ok_or_else(|| RpcError::invalid_params("`space` must be world or local"))?,
        None => GizmoSpace::World,
    };
    let constraint = drag_constraint(params, space)?;
    let cancel = opt_bool(params, "cancel")?.unwrap_or(false);
    let duplicate = opt_bool(params, "duplicate")?.unwrap_or(false);
    let snap = opt_bool(params, "snap")?.unwrap_or(false);
    let settings = world.get_resource::<GizmoState>().cloned().unwrap_or_default();
    let mut motion = vec3_param(params, "motion")?.unwrap_or(Vec3::ZERO);
    let amount = opt_f32(params, "amount")?;
    let mask = constraint.map_or(Vec3::ONE, Constraint::mask);
    motion *= mask;
    let mut stamps = stamp_motions(params)?;
    if !stamps.is_empty() && !duplicate {
        return Err(RpcError::invalid_params("`stamps` needs `duplicate: true`"));
    }
    for stamp in &mut stamps {
        *stamp *= mask;
    }
    if mode == GizmoMode::Scale
        && (amount.unwrap_or_else(|| 1.0 + motion.min_element()) <= 0.0
            || stamps.iter().any(|stamp| 1.0 + stamp.min_element() <= 0.0))
    {
        return Err(RpcError::invalid_params("scale factors must be positive"));
    }
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    let active = entity_param(world, params, "active")?;
    crate::hierarchy_ops::validate_entities(world, &entities)
        .map_err(|error| crate::hierarchy_agent::hierarchy_rpc_error(&error))?;
    crate::viewport::gizmo_drag::LevelGizmoDrag::cancel_preview(world);
    let mut drag = GizmoDragSession::begin(world, &entities, active, duplicate)
        .map_err(|error| crate::hierarchy_agent::hierarchy_rpc_error(&error))?;
    let basis = constraint.map_or_else(
        || {
            if space == GizmoSpace::Local {
                drag.frame.rotation
            } else {
                Quat::IDENTITY
            }
        },
        |constraint| constraint.basis(drag.frame.rotation),
    );
    if mode == GizmoMode::Rotate {
        motion *= std::f32::consts::PI / 180.0;
        for stamp in &mut stamps {
            *stamp *= std::f32::consts::PI / 180.0;
        }
    }
    let snapped = |motion: Vec3| {
        if snap {
            crate::viewport::drag_readout::snap_motion(mode, &settings, motion)
        } else {
            (motion, false)
        }
    };
    for stamp in stamps {
        let (stamp, _) = snapped(stamp);
        // Snapping rounds the motion, so a factor checked positive above can snap to zero or below.
        if mode == GizmoMode::Scale && 1.0 + stamp.min_element() <= 0.0 {
            drag.cancel(world);
            return Err(RpcError::invalid_params("scale factors must be positive"));
        }
        if !drag.preview(world, tool_delta(&drag, mode, basis, stamp, Some(basis))) {
            drag.cancel(world);
            return Err(RpcError::invalid_params("a stamp produced a non-finite pose"));
        }
        if let Err(error) = drag.stamp(world) {
            drag.cancel(world);
            return Err(crate::hierarchy_agent::hierarchy_rpc_error(&error));
        }
    }
    let length = world
        .get_resource::<crate::viewport::drag_readout::DisplayUnits>()
        .map(|units| units.length)
        .unwrap_or_default();
    let measure = |motion: Vec3, scale: Vec3, snapped: bool| {
        crate::viewport::drag_readout::DragReadout::measure(mode, motion, scale, snapped, length)
    };
    let step = match (amount, mode) {
        (Some(value), GizmoMode::Scale) => numeric_scale(mask, value, Some(basis))
            .map(|delta| (delta, measure(Vec3::ZERO, delta.scale, false))),
        (Some(value), _) => numeric_motion(mode, constraint, mask, motion, value).map(|motion| {
            (
                tool_delta(&drag, mode, basis, motion, None),
                measure(motion, Vec3::ONE + motion, false),
            )
        }),
        (None, _) => {
            let (motion, snapped) = snapped(motion);
            if mode == GizmoMode::Scale && 1.0 + motion.min_element() <= 0.0 {
                drag.cancel(world);
                return Err(RpcError::invalid_params("scale factors must be positive"));
            }
            Some((
                tool_delta(&drag, mode, basis, motion, Some(basis)),
                measure(basis * motion, Vec3::ONE + motion, snapped),
            ))
        }
    };
    let Some((delta, readout)) = step else {
        drag.cancel(world);
        return Err(RpcError::invalid_params("`amount` must be positive for scale"));
    };
    if !drag.preview(world, delta) {
        drag.cancel(world);
        return Err(RpcError::invalid_params("the drag produced a non-finite pose"));
    }
    let preview = drag_poses(world, &drag.outcome().moved);
    let left: Vec<u64> = drag.left().iter().map(|entity| entity.to_bits()).collect();
    let committed = if cancel {
        drag.cancel(world);
        false
    } else {
        drag.commit(world, true)
    };
    Ok(json!({
        "canceled": cancel,
        "committed": committed,
        "preview": preview,
        "constraint": constraint_json(constraint),
        "left": left,
        "readout": readout.map(|readout| readout.to_json()),
    }))
}

/// The `stamps` motions: up to 32 `[x, y, z]` arrays, in the units of `motion`.
fn stamp_motions(params: &Value) -> Result<Vec<Vec3>, RpcError> {
    let Some(value) = params.get("stamps").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .filter(|items| items.len() <= 32)
        .ok_or_else(|| RpcError::invalid_params("`stamps` must be an array of at most 32 motions"))?;
    items
        .iter()
        .map(|item| {
            vec3_param(&json!({ "stamp": item }), "stamp")?
                .ok_or_else(|| RpcError::invalid_params("each stamp must be an array of 3 finite numbers"))
        })
        .collect()
}

fn menu_rpc_error(err: &MenuError) -> RpcError {
    let (code, regia_code, hint) = match err {
        MenuError::UnknownPath(_) => (
            INVALID_PARAMS,
            "F0002",
            "menu paths are listed in book/agents/viewport-tools.md (File/Save all, Edit/Copy, ...)",
        ),
        MenuError::NothingSelected => (
            INVALID_PARAMS,
            "F0002",
            "select entities with editor.select first",
        ),
        MenuError::ClipboardEmpty => (NOT_FOUND, "F0003", "copy or cut entities first"),
        MenuError::NoRecent(_) => (NOT_FOUND, "F0003", "list them with path File/Recent"),
        MenuError::Failed(_) => (
            regia_agent::protocol::INTERNAL_ERROR,
            "F0001",
            "see logs.read for details",
        ),
        MenuError::Refused(refused) => return refused.rpc(),
    };
    let mut error = RpcError::new(code, regia_code, err.to_string(), hint);
    if let Some(data) = error.data.as_mut() {
        data["menu_error"] = json!(err.code());
    }
    error
}

/// `editor.menu_invoke`.
fn menu_invoke(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` is required (for example \"Edit/Copy\")"))?;
    let mut out = invoke_menu(world, path).map_err(|e| menu_rpc_error(&e))?;
    out["path"] = json!(path);
    Ok(out)
}

/// `editor.outliner_set`.
fn outliner_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_param(world, params, "entity")?
        .ok_or_else(|| RpcError::invalid_params("`entity` is required"))?;
    if let Some(visible) = params.get("visible").filter(|v| !v.is_null()) {
        let visible = visible
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`visible` must be a boolean"))?;
        crate::viewport_ops::set_visible(world, entity, visible);
    }
    if let Some(locked) = params.get("locked").filter(|v| !v.is_null()) {
        let locked = locked
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`locked` must be a boolean"))?;
        crate::viewport_ops::set_locked(world, entity, locked);
    }
    // Row color, unique-name marker, badges and warnings (ADR-7772).
    let row_error = |code: &str| {
        RpcError::new(
            regia_agent::protocol::INVALID_PARAMS,
            code,
            format!("outliner_set: {code}"),
            "see book/agents/outliner.md",
        )
    };
    match params.get("color") {
        None => {}
        Some(Value::Null) => {
            crate::outliner_columns::set_row_color(world, entity, None).map_err(row_error)?
        }
        Some(Value::String(color)) if color.is_empty() => {
            crate::outliner_columns::set_row_color(world, entity, None).map_err(row_error)?;
        }
        Some(Value::String(color)) => {
            crate::outliner_columns::set_row_color(world, entity, Some(color)).map_err(row_error)?;
        }
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`color` must be a color name, \"\" or null",
            ));
        }
    }
    if let Some(unique) = params.get("unique").filter(|v| !v.is_null()) {
        let unique = unique
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`unique` must be a boolean"))?;
        crate::outliner_columns::set_unique_name(world, entity, unique).map_err(row_error)?;
    }
    crate::outliner_columns::enforce_unique_names(world);
    crate::config_checks::update(world);
    let (prefab, overrides) = crate::viewport_ops::prefab_marks(world, entity);
    let warnings: Vec<&str> = world
        .get_resource::<crate::config_checks::ConfigChecks>()
        .map(|c| c.warnings_of(entity).iter().map(|w| w.code).collect())
        .unwrap_or_default();
    Ok(json!({
        "entity": entity.to_bits(),
        "visible": crate::viewport_ops::is_visible(world, entity),
        "locked": world.get::<crate::viewport_ops::EditorLocked>(entity).is_some(),
        "prefab": prefab,
        "prefab_overrides": overrides,
        "color": crate::outliner_columns::row_color_of(world, entity),
        "unique": world.get::<regia_scene::unique_name::UniqueName>(entity).is_some(),
        "badges": crate::outliner_columns::badges(world, entity).iter().map(|b| b.name()).collect::<Vec<_>>(),
        "warnings": warnings,
    }))
}

const P_ENTITIES: ParamSchema = ParamSchema {
    name: "entities",
    kind: "array",
    required: false,
    description: "Entity ids; absent = the editor selection.",
};

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.view_preset",
                tool: "view_preset",
                description: "Turn the perspective camera to a view preset (the panel's 1-4 keys, Alt+2-4 for \
                    bottom, back and the opposite side) with the eased move the panel makes; advance it with \
                    editor.camera_ease.",
                params: &[
                    ParamSchema {
                        name: "preset",
                        kind: "string",
                        required: true,
                        description: "perspective, top, front, side, bottom, back or opposite_side.",
                    },
                    ParamSchema {
                        name: "instant",
                        kind: "boolean",
                        required: false,
                        description: "Jump without easing (default false).",
                    },
                ],
                result: "{ preset, from, to, duration }",
                mutating: false,
                permission: Permission::Read,
            },
            view_preset as Handler,
        ),
        (
            MethodSchema {
                name: "editor.camera_ease",
                tool: "camera_ease",
                description: "Advance the perspective camera's eased move (view preset, focus) by a number of \
                    seconds and read the camera.",
                params: &[ParamSchema {
                    name: "advance",
                    kind: "number",
                    required: false,
                    description: "Seconds to advance (default 0: read only).",
                }],
                result: "{ camera, active, elapsed, duration }",
                mutating: false,
                permission: Permission::Read,
            },
            camera_ease as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_pivot_mode",
                tool: "set_pivot_mode",
                description: "The gizmo pivot for multi-selections: median point, individual origins, the \
                    active element or the center of the selection's mesh bounds; and the temporary pivot \
                    offset of the current selection (lapses when the selection changes). Without \
                    parameters, reads them.",
                params: &[
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "median, individual, active or bounds.",
                    },
                    ParamSchema {
                        name: "offset",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] world meters added to the pivot of the current selection; null or [0, 0, 0] clears it.",
                    },
                ],
                result: "{ mode, offset }",
                mutating: false,
                permission: Permission::Read,
            },
            set_pivot_mode as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_snap",
                tool: "set_snap",
                description: "The gizmo's master snap switch (Ctrl inverts it while held), the per-tool switches, \
                    the power-of-two grid ladder and the steps: the viewport toolbar's Snap toggle and Grid, \
                    Angle and Scale menus. Steps are saved to the open project's .regia/viewport_snap.ron \
                    (saved: its path, or null without a project); the switches are session state.",
                params: &[
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: false,
                        description: "Snap on or off.",
                    },
                    ParamSchema {
                        name: "distance",
                        kind: "number",
                        required: false,
                        description: "Translation step, metres (> 0).",
                    },
                    ParamSchema {
                        name: "angle_deg",
                        kind: "number",
                        required: false,
                        description: "Rotation step, degrees (> 0).",
                    },
                    ParamSchema {
                        name: "scale",
                        kind: "number",
                        required: false,
                        description: "Scale step (> 0).",
                    },
                    ParamSchema {
                        name: "grid_snap",
                        kind: "boolean",
                        required: false,
                        description: "Translation drags snap to the grid step while snap is on.",
                    },
                    ParamSchema {
                        name: "angle_snap",
                        kind: "boolean",
                        required: false,
                        description: "Rotation drags snap to the angle step while snap is on.",
                    },
                    ParamSchema {
                        name: "scale_snap",
                        kind: "boolean",
                        required: false,
                        description: "Scale drags snap to the scale step while snap is on.",
                    },
                    ParamSchema {
                        name: "power_of_two",
                        kind: "boolean",
                        required: false,
                        description: "Grid steps move along powers of two; on rounds the grid step to the nearest one.",
                    },
                    ParamSchema {
                        name: "grid_step",
                        kind: "string",
                        required: false,
                        description: "double or halve: the grid step one rung up or down its ladder (saved like a step).",
                    },
                    ParamSchema {
                        name: "pixel",
                        kind: "boolean",
                        required: false,
                        description: "2D view: translation drags land on whole virtual pixels (1 / pixels_per_unit); \
                            default on in pixel-art projects.",
                    },
                    ParamSchema {
                        name: "grid2d",
                        kind: "boolean",
                        required: false,
                        description: "2D view: translation drags land on the [game2d] grid instead (Ctrl inverts it for one drag).",
                    },
                    ParamSchema {
                        name: "rotation2d_deg",
                        kind: "number",
                        required: false,
                        description: "2D view: rotation snap step in degrees, (0, 360]; default 15, Shift snaps to 90.",
                    },
                ],
                result: "{ enabled, distance, angle_deg, scale, grid_snap, angle_snap, scale_snap, power_of_two, saved, \
                    pixel, pixel_step, grid2d, grid2d_step, rotation2d_deg }",
                mutating: false,
                permission: Permission::Read,
            },
            set_snap as Handler,
        ),
        (
            MethodSchema {
                name: "editor.gizmo_drag",
                tool: "gizmo_drag",
                description: "One gizmo drag over entities about the pivot mode's point, as one undo step; \
                    `duplicate` is the Alt+drag duplicate (the copies move, the originals stay).",
                params: &[
                    P_ENTITIES,
                    ParamSchema {
                        name: "active",
                        kind: "number",
                        required: false,
                        description: "The active entity for pivot mode active (default: the selection's primary).",
                    },
                    ParamSchema {
                        name: "translate",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] meters added, along the axes of `space` (default: the parent's).",
                    },
                    ParamSchema {
                        name: "rotate_deg",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] Euler degrees (applied yaw Y, then X, then Z) about the pivot, about the axes of `space`.",
                    },
                    ParamSchema {
                        name: "space",
                        kind: "string",
                        required: false,
                        description: "world, local (the active entity's axes), parent (default) or view (the perspective camera's right, up, back).",
                    },
                    ParamSchema {
                        name: "scale",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] factors about the pivot: along each entity's own axes without `space` or with world or local; along the parent's or the view's axes with space parent or view (KI-ED-014: an entity turned against those axes grows by how much each of its own axes stretches, with no shear).",
                    },
                    ParamSchema {
                        name: "duplicate",
                        kind: "boolean",
                        required: false,
                        description: "Duplicate first and move the copies (Alt+drag).",
                    },
                    ParamSchema {
                        name: "axis",
                        kind: "string",
                        required: false,
                        description: "2D view: x, y or free (default): the part of `translate` kept. In the 2D view \
                            translate and scale are [x, y], rotate_deg is degrees about Z, and a Z component is \
                            mode2d_axis_locked.",
                    },
                    ParamSchema {
                        name: "shift",
                        kind: "boolean",
                        required: false,
                        description: "2D view: rotation snaps to 90 degrees.",
                    },
                    ParamSchema {
                        name: "invert_grid",
                        kind: "boolean",
                        required: false,
                        description: "2D view: Ctrl held, grid snap inverted for this drag.",
                    },
                ],
                result: "{ moved: [{ entity, translation, rotation, scale }], copies, pivot, pivot_mode }; in the 2D view \
                    { moved, copies, pivot, view, translate, rotate_deg, snapped }",
                mutating: true,
                permission: Permission::EditScene,
            },
            gizmo_drag_call as Handler,
        ),
        (
            MethodSchema {
                name: "editor.gizmo_drag_session",
                tool: "gizmo_drag_session",
                description: "Preview and commit or cancel a level gizmo drag, using the same constraint and undo rules as the viewport.",
                params: &[
                    P_ENTITIES,
                    ParamSchema {
                        name: "active",
                        kind: "number",
                        required: false,
                        description: "Active entity id; defaults to the primary selection.",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: true,
                        description: "translate, rotate or scale.",
                    },
                    ParamSchema {
                        name: "space",
                        kind: "string",
                        required: false,
                        description: "Initial space, world (default) or local.",
                    },
                    ParamSchema {
                        name: "constraints",
                        kind: "array",
                        required: false,
                        description: "Up to 32 successive { axis: x|y|z, plane?: boolean } chords. Repeating a chord toggles World and Local.",
                    },
                    ParamSchema {
                        name: "motion",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] motion in the final basis, in meters, rotation-vector degrees, or scale factors minus one. Defaults to zero.",
                    },
                    ParamSchema {
                        name: "amount",
                        kind: "number",
                        required: false,
                        description: "Exact meters, degrees or positive scale factor. Uses the allowed axes and the motion direction.",
                    },
                    ParamSchema {
                        name: "cancel",
                        kind: "boolean",
                        required: false,
                        description: "Restore the starting poses and preserve history after returning the preview.",
                    },
                    ParamSchema {
                        name: "duplicate",
                        kind: "boolean",
                        required: false,
                        description: "Start the preview with copies, as in an Alt-drag.",
                    },
                    ParamSchema {
                        name: "stamps",
                        kind: "array",
                        required: false,
                        description: "Up to 32 [x, y, z] motions, in the units of motion. At each one the copies are left in place and the drag continues with new copies, as an Alt tap does mid-drag. Needs duplicate: true.",
                    },
                    ParamSchema {
                        name: "snap",
                        kind: "boolean",
                        required: false,
                        description: "Round motion and stamps to the gizmo's snap steps, as dragging with snapping on does.",
                    },
                ],
                result: "{ canceled, committed, preview: [{ entity, translation, rotation, scale }], constraint: { axis, plane, space } | null, left: [entity], readout: { kind: distance|angle|factor, value, unit, snapped, text } | null }",
                mutating: true,
                permission: Permission::EditScene,
            },
            gizmo_drag_session_call as Handler,
        ),
        (
            MethodSchema {
                name: "editor.menu_invoke",
                tool: "menu_invoke",
                description: "Run a File or Edit menu item by path: File/Save all, File/Recent[/n], File/Exit, \
                    Edit/Undo, Edit/Redo, Edit/Cut, Edit/Copy, Edit/Paste, Edit/Duplicate, Edit/Delete, \
                    Edit/Select all.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Menu/Item, for example \"Edit/Paste\".",
                }],
                result: "{ path, ... what the item did }",
                mutating: true,
                permission: Permission::EditScene,
            },
            menu_invoke as Handler,
        ),
        (
            MethodSchema {
                name: "editor.outliner_set",
                tool: "outliner_set",
                description: "The Outliner's visibility (an undo step) and lock (not picked or box-selected) \
                    toggles of an entity, its row color and its unique-name marker; reports its prefab link and \
                    override marks, badges and configuration warnings.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "Entity id.",
                    },
                    ParamSchema {
                        name: "visible",
                        kind: "boolean",
                        required: false,
                        description: "Show or hide in the viewport.",
                    },
                    ParamSchema {
                        name: "locked",
                        kind: "boolean",
                        required: false,
                        description: "Lock or unlock.",
                    },
                    ParamSchema {
                        name: "color",
                        kind: "string",
                        required: false,
                        description: "Row color: orange, sky, green, yellow, blue, red, pink, gray, brown or lime \
                            (\"\" or null clears it); editor-only view state.",
                    },
                    ParamSchema {
                        name: "unique",
                        kind: "boolean",
                        required: false,
                        description: "Add or remove the saved UniqueName marker (one undo step).",
                    },
                ],
                result: "{ entity, visible, locked, prefab, prefab_overrides, color, unique, badges, warnings }",
                mutating: true,
                permission: Permission::EditScene,
            },
            outliner_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.set_tool",
                tool: "set_tool",
                description: "The viewport tool (ADR-7756): select (Q, no gizmo: a click picks, a drag \
                    box-selects), translate (W), rotate (E), scale (R) or combined (move, rotate and \
                    scale handles at once; no default key, ADR-14914); `cycle` steps translate, \
                    rotate, scale (Space). Without `tool` or `cycle`, reads it.",
                params: &[
                    ParamSchema {
                        name: "tool",
                        kind: "string",
                        required: false,
                        description: "select, translate, rotate, scale or combined.",
                    },
                    ParamSchema {
                        name: "cycle",
                        kind: "boolean",
                        required: false,
                        description: "Step to the next tool: translate, rotate, scale, translate (select and combined go to translate).",
                    },
                ],
                result: "{ tool, gizmo }",
                mutating: false,
                permission: Permission::Read,
            },
            set_tool as Handler,
        ),
        (
            MethodSchema {
                name: "editor.modal_transform",
                tool: "modal_transform",
                description: "The keyboard transform (Shift+W/E/R): move, rotate or scale the selection \
                    from the pointer with no handle grabbed. `start` queues it for the active viewport \
                    pane, which starts it when it next draws; later calls press axis chords, type the \
                    amount and confirm (one undo step) or cancel. Without parameters, reads the state.",
                params: &[
                    ParamSchema {
                        name: "start",
                        kind: "string",
                        required: false,
                        description: "translate, rotate or scale. Needs a selection; not with the other parameters.",
                    },
                    ParamSchema {
                        name: "constraints",
                        kind: "array",
                        required: false,
                        description: "Up to 32 successive { axis: x|y|z, plane?: boolean } chords, as the X/Y/Z keys (Shift for a plane). Repeating a chord toggles World and Local.",
                    },
                    ParamSchema {
                        name: "amount",
                        kind: "string",
                        required: false,
                        description: "The typed amount (number or typed entry): a finite number with optional length/angle unit, `x,y[,z]`, `@dx,dy[,dz]`, `<angle`, or `distance@angle` (bare positive number for scale); empty clears it.",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: false,
                        description: "Commit the preview as one undo step (Enter or a click).",
                    },
                    ParamSchema {
                        name: "cancel",
                        kind: "boolean",
                        required: false,
                        description: "Restore the starting poses (Esc or a right-click).",
                    },
                ],
                result: "{ pending, live, constraint: { axis, plane, space } | null, typed, field, committed, canceled }",
                mutating: true,
                permission: Permission::EditScene,
            },
            modal_transform_call as Handler,
        ),
        (
            MethodSchema {
                name: "editor.rotate_step",
                tool: "rotate_step",
                description: "Turn the selection by the snap angle step about the world up axis through the \
                    pivot, as one undo step (the viewport's U key; Shift+U with back).",
                params: &[ParamSchema {
                    name: "back",
                    kind: "boolean",
                    required: false,
                    description: "Turn the other way (default false).",
                }],
                result: "{ moved: [{ entity, translation, rotation }], degrees, pivot }",
                mutating: true,
                permission: Permission::EditScene,
            },
            rotate_step_call as Handler,
        ),
    ]
}
