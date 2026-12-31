// SPDX-License-Identifier: MPL-2.0
//! The agent surface of [`crate::camera_nav`] (ADR-7755, `book/agents/viewport-tools.md`):
//! the navigation fields of `editor.set_viewport`, `editor.camera_to_selection`,
//! `editor.selection_to_camera` and `editor.viewport_layout`. Errors carry the lowercase codes of
//! [`crate::camera_nav::CameraMoveError::code`] or `bad_layout`, `bad_view`, `bad_clip`,
//! `bad_speed`, `bad_fov`, `bad_preset`.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

use crate::camera_nav::{CameraMoveError, CameraNav, NavPreset};
use crate::viewport::EditorCamera;
use crate::views::{PaneSplit, ViewKind, ViewportLayout};

/// A protocol handler.
pub type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see book/agents/viewport-tools.md")
}

fn move_error(err: CameraMoveError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        err.code(),
        err.message(),
        "select an entity with a transform (editor.select)",
    )
}

fn number(params: &Value, name: &str, code: &str) -> Result<Option<f32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|x| x as f32)
            .filter(|x| x.is_finite())
            .map(Some)
            .ok_or_else(|| bad(code, format!("`{name}` must be a finite number"))),
    }
}

fn camera_json(camera: &EditorCamera) -> Value {
    json!({
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "yaw": camera.yaw,
        "pitch": camera.pitch,
        "eye": camera.eye().to_array(),
        "speed": camera.speed,
        "fov": camera.fov_deg,
        "near": camera.near,
        "far": camera.far,
    })
}

/// The navigation fields `editor.set_viewport` reads and returns for the main camera.
#[cfg(test)]
pub(crate) fn nav_json(world: &World) -> Map<String, Value> {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    nav_json_for_pane(world, &layout, 0)
}

/// The navigation fields `editor.set_viewport` reads and returns for pane `pane` (ADR-7755,
/// ADR-14089).
pub(crate) fn nav_json_for_pane(world: &World, layout: &ViewportLayout, pane: usize) -> Map<String, Value> {
    let nav = world.get_resource::<CameraNav>().copied().unwrap_or_default();
    let (_, camera) = layout.pane_camera(world, pane);
    let mut out = Map::new();
    out.insert(
        "invert".into(),
        json!({
            "orbit_x": nav.invert.orbit_x,
            "orbit_y": nav.invert.orbit_y,
            "pan_x": nav.invert.pan_x,
            "pan_y": nav.invert.pan_y,
            "fly_y": nav.invert.fly_y,
            "wheel": nav.invert.wheel,
        }),
    );
    out.insert("speed".into(), json!(camera.speed));
    out.insert(
        "speed_step".into(),
        json!(crate::camera_nav::speed_step(camera.speed)),
    );
    out.insert("speed_with_distance".into(), json!(nav.speed_with_distance));
    out.insert("orbit_selection".into(), json!(nav.orbit_selection));
    out.insert("zoom_to_cursor".into(), json!(nav.zoom_to_cursor));
    out.insert("navigation_preset".into(), json!(nav.preset.name()));
    out.insert("fov".into(), json!(camera.fov_deg));
    out.insert("near".into(), json!(camera.near));
    out.insert("far".into(), json!(camera.far));
    out
}

/// Reads the navigation fields of `editor.set_viewport` (all optional) and applies them to the
/// session ([`CameraNav`] and the main camera) only when every one is valid.
#[cfg(test)]
pub(crate) fn apply_nav_params(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let mut layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    apply_nav_params_for_pane(world, &mut layout, 0, params)
}

/// Reads the navigation fields of `editor.set_viewport` (all optional) and applies them to the
/// session ([`CameraNav`] and pane `pane`'s camera) only when every one is valid (ADR-14089).
///
/// # Errors
///
/// `bad_speed`, `bad_fov`, `bad_clip`, `bad_preset`, or `F0002` for a wrong type.
pub(crate) fn apply_nav_params_for_pane(
    world: &mut World,
    layout: &mut ViewportLayout,
    pane: usize,
    params: &Value,
) -> Result<(), RpcError> {
    let mut nav = world.get_resource::<CameraNav>().copied().unwrap_or_default();
    let (_, mut camera) = layout.pane_camera(world, pane);
    let before = camera.clone();
    let flag = |name: &str| -> Result<Option<bool>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(RpcError::wrong_type(name, "a boolean")),
        }
    };
    if let Some(invert) = params.get("invert").filter(|v| !v.is_null()) {
        let object = invert
            .as_object()
            .ok_or_else(|| RpcError::wrong_type("invert", "an object of booleans"))?;
        for (name, value) in object {
            let slot = match name.as_str() {
                "orbit_x" => &mut nav.invert.orbit_x,
                "orbit_y" => &mut nav.invert.orbit_y,
                "pan_x" => &mut nav.invert.pan_x,
                "pan_y" => &mut nav.invert.pan_y,
                "fly_y" => &mut nav.invert.fly_y,
                "wheel" => &mut nav.invert.wheel,
                other => {
                    return Err(RpcError::invalid_params(format!(
                        "unknown invert axis `{other}` (orbit_x, orbit_y, pan_x, pan_y, fly_y, wheel)"
                    )));
                }
            };
            *slot = value
                .as_bool()
                .ok_or_else(|| RpcError::wrong_type(&format!("invert.{name}"), "a boolean"))?;
        }
    }
    for (name, slot) in [
        ("orbit_selection", &mut nav.orbit_selection),
        ("zoom_to_cursor", &mut nav.zoom_to_cursor),
        ("speed_with_distance", &mut nav.speed_with_distance),
    ] {
        if let Some(on) = flag(name)? {
            *slot = on;
        }
    }
    if let Some(name) = params.get("navigation_preset").filter(|v| !v.is_null()) {
        let name = name
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("navigation_preset", "a string"))?;
        nav.preset = NavPreset::from_name(name).ok_or_else(|| {
            bad(
                "bad_preset",
                format!("unknown navigation preset `{name}` (regia_default, three_button, numpad)"),
            )
        })?;
    }
    if let Some(speed) = number(params, "speed", "bad_speed")? {
        let (min, max) = crate::camera_nav::SPEED_RANGE;
        if !(min..=max).contains(&speed) {
            return Err(bad(
                "bad_speed",
                format!("speed {speed} is outside {min}..={max} m/s"),
            ));
        }
        camera.speed = speed;
    }
    if let Some(step) = params.get("speed_step").filter(|v| !v.is_null()) {
        let step = step
            .as_u64()
            .filter(|s| (1..=crate::camera_nav::SPEED_STEPS.len() as u64).contains(s))
            .ok_or_else(|| bad("bad_speed", "`speed_step` must be a whole number from 1 to 8"))?;
        camera.speed = crate::camera_nav::speed_for_step(step as usize);
    }
    if let Some(fov) = number(params, "fov", "bad_fov")? {
        if !(20.0..=120.0).contains(&fov) {
            return Err(bad("bad_fov", format!("fov {fov} is outside 20..=120 degrees")));
        }
        camera.fov_deg = fov;
    }
    let near = number(params, "near", "bad_clip")?.unwrap_or(camera.near);
    let far = number(params, "far", "bad_clip")?.unwrap_or(camera.far);
    crate::viewport::check_clip(near, far).map_err(|message| bad("bad_clip", message))?;
    (camera.near, camera.far) = (near, far);
    world.insert_resource(nav);
    if camera != before {
        layout.set_pane_camera(world, pane, camera);
    }
    Ok(())
}

/// `editor.camera_to_selection`.
fn camera_to_selection(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let moved = crate::camera_nav::move_camera_to_selection(world, &camera, crate::viewport_ops::MAIN_CAMERA)
        .map_err(move_error)?;
    world.insert_resource(moved.clone());
    Ok(json!({ "from": camera_json(&camera), "camera": camera_json(&moved) }))
}

/// `editor.selection_to_camera`.
fn selection_to_camera(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let transform = crate::camera_nav::selection_to_camera(world, &camera).map_err(move_error)?;
    let selection = world
        .get_resource::<crate::selection::Selection>()
        .cloned()
        .unwrap_or_default();
    let entity = selection.primary().map(Entity::to_bits);
    // The group that moved (KI-ED-013): the selection's top-level members with a transform.
    let moved: Vec<u64> = crate::camera_nav::moving_roots(world, selection.entities())
        .into_iter()
        .map(Entity::to_bits)
        .collect();
    Ok(json!({
        "entity": entity,
        "moved": moved,
        "translation": transform.translation.to_array(),
        "rotation": transform.rotation.to_array(),
        "scale": transform.scale.to_array(),
        "undoable": true,
    }))
}

fn layout_json(world: &World, layout: &ViewportLayout, perspective: Option<&EditorCamera>) -> Value {
    let shown = if layout.quad { layout.split.pane_count() } else { 1 };
    let panes: Vec<Value> = (0..shown)
        .map(|i| {
            let index = if layout.quad { i } else { layout.active_pane() };
            json!({ "index": index, "kind": layout.panes[index].kind.name() })
        })
        .collect();
    let pane_states: Vec<Value> = (0..shown)
        .map(|i| {
            let index = if layout.quad { i } else { layout.active_pane() };
            let (kind, camera) = pane_state_camera(world, layout, index, perspective);
            let display = layout.display(index);
            json!({
                "index": index,
                "kind": kind.name(),
                "camera": camera_json(&camera),
                "view_mode": display.view_mode.name(),
                "quality": display.quality.name(),
                "show": display.show.diff_from_default(),
            })
        })
        .collect();
    json!({
        "layout": layout.layout_name(),
        "active": layout.active_pane(),
        "panes": panes,
        "pane_states": pane_states,
    })
}

/// The camera `editor.viewport_layout` reports for pane `index`.
///
/// Pane 0 in perspective uses `perspective` when the caller has one (an independent viewport's
/// own camera). Otherwise it is the main `EditorCamera` resource, which is what
/// `ViewportLayout::pane_camera` reads. Every other pane keeps the camera stored on the layout.
fn pane_state_camera(
    world: &World,
    layout: &ViewportLayout,
    index: usize,
    perspective: Option<&EditorCamera>,
) -> (ViewKind, EditorCamera) {
    let index = index.min(3);
    if index == 0
        && layout.panes[index].kind == ViewKind::Perspective
        && let Some(camera) = perspective
    {
        return (layout.panes[index].kind, camera.clone());
    }
    layout.pane_camera(world, index)
}

/// Applies `preset`, `kinds` and `active`. On error the caller discards `layout`.
fn apply_layout_params(layout: &mut ViewportLayout, params: &Value) -> Result<(), RpcError> {
    if let Some(name) = params.get("preset").filter(|v| !v.is_null()) {
        let name = name
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("preset", "a string"))?;
        if !layout.set_layout_name(name) {
            let names: Vec<&str> = std::iter::once("single")
                .chain(PaneSplit::ALL.iter().map(|s| s.name()))
                .collect();
            return Err(bad(
                "bad_layout",
                format!("unknown layout `{name}` ({})", names.join(", ")),
            ));
        }
    }
    if let Some(kinds) = params.get("kinds").filter(|v| !v.is_null()) {
        let kinds = kinds
            .as_array()
            .filter(|k| k.len() <= 4)
            .ok_or_else(|| RpcError::wrong_type("kinds", "an array of up to 4 view names"))?;
        let mut next = layout.panes.clone();
        for (index, kind) in kinds.iter().enumerate() {
            if kind.is_null() {
                continue;
            }
            let name = kind.as_str().unwrap_or_default();
            let kind = ViewKind::from_name(name).ok_or_else(|| {
                bad(
                    "bad_view",
                    format!(
                        "unknown view `{name}` for pane {index} (perspective, top, front, side, bottom, back, opposite_side)"
                    ),
                )
            })?;
            next[index].kind = kind;
        }
        layout.panes = next;
    }
    if let Some(active) = params.get("active").filter(|v| !v.is_null()) {
        let index = active
            .as_u64()
            .filter(|i| *i < 4)
            .ok_or_else(|| bad("bad_pane", "`active` must be an integer 0..=3"))?
            as usize;
        if layout.quad && index >= layout.split.pane_count() {
            return Err(bad(
                "bad_pane",
                format!(
                    "pane {index} is not shown in layout `{}` (0..{})",
                    layout.layout_name(),
                    layout.split.pane_count()
                ),
            ));
        }
        layout.active = index;
    }
    Ok(())
}

/// `editor.viewport_layout`.
fn viewport_layout(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = match params.get("instance") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| RpcError::wrong_type("instance", "a viewport instance id"))?,
        ),
    };
    if let Some(id) = instance {
        let known = world
            .get_resource::<crate::viewport_instance::ViewportInstances>()
            .is_some_and(|registry| registry.get(id).is_some());
        if !known {
            return Err(RpcError::not_found(
                format!("no viewport instance {id}"),
                "list them with editor.viewport_instances",
            ));
        }
    }
    if world.get_resource::<ViewportLayout>().is_none() {
        world.insert_resource(ViewportLayout::default());
    }
    let mut layout = match instance {
        Some(id) => {
            let Some(current) = world
                .get_resource::<crate::viewport_instance::ViewportInstances>()
                .and_then(|registry| registry.get(id).map(|record| record.instance.layout.clone()))
            else {
                return Err(RpcError::not_found(
                    format!("no viewport instance {id}"),
                    "list them with editor.viewport_instances",
                ));
            };
            current
        }
        None => world.resource::<ViewportLayout>().clone(),
    };
    let instance_camera = instance.and_then(|id| {
        world
            .get_resource::<crate::viewport_instance::ViewportInstances>()
            .and_then(|registry| registry.get(id).map(|record| record.instance.camera.clone()))
    });
    apply_layout_params(&mut layout, params)?;
    if let Some(id) = instance {
        crate::viewport_instance::ViewportInstances::edit(world, id, false, |record| {
            record.layout = layout.clone();
        });
    } else {
        world.insert_resource(layout.clone());
    }
    Ok(layout_json(world, &layout, instance_camera.as_ref()))
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.camera_to_selection",
                tool: "camera_to_selection",
                description: "Move camera to selection: the perspective camera's eye goes to the primary selected \
                    entity, looking along its forward (-Z), so a selected camera or light is looked through. \
                    A selected scene camera also gives its vertical field of view (clamped to 1..179 degrees); \
                    the orbit distance, speed and clip planes stay.",
                params: &[],
                result: "{ from, camera }",
                mutating: false,
                permission: Permission::Read,
            },
            camera_to_selection as Handler,
        ),
        (
            MethodSchema {
                name: "editor.selection_to_camera",
                tool: "selection_to_camera",
                description: "Move selection to camera: the primary selected entity goes to the perspective camera's \
                    eye, facing where it looks (-Z forward), keeping its scale; the other top-level selected \
                    entities move with it as one rigid group (same rotation about the primary, same offset), \
                    and an entity under a selected parent follows that parent. One undo step. `moved` lists \
                    the top-level entities moved; `translation`, `rotation` and `scale` are the primary's \
                    new local transform.",
                params: &[],
                result: "{ entity, moved, translation, rotation, scale, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            selection_to_camera as Handler,
        ),
        (
            MethodSchema {
                name: "editor.viewport_layout",
                tool: "viewport_layout",
                description: "A viewport's pane layout: 1 pane, 2 side by side or stacked, 3 (one large plus \
                    two) or 4. Each pane keeps its own camera, view kind, view mode, quality preset and show flags \
                    (ADR-14089). `instance` names an independent viewport (omitted: the main viewport), including \
                    an orthographic pane 0. Without params, reads the main layout. Error codes: bad_layout, bad_view, \
                    bad_pane. An unknown instance is the existing not-found error (`no viewport instance {id}`).",
                params: &[
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Viewport instance id (the widget's id, including 0). Omit for the main viewport. \
                            An unknown id is not found and changes nothing.",
                    },
                    ParamSchema {
                        name: "preset",
                        kind: "string",
                        required: false,
                        description: "single, side_by_side, stacked, one_large_two or quad.",
                    },
                    ParamSchema {
                        name: "kinds",
                        kind: "array",
                        required: false,
                        description: "View kind per pane index (null keeps one): perspective, top, front, side, \
                            bottom, back or opposite_side. Pane 0 may be orthographic.",
                    },
                    ParamSchema {
                        name: "active",
                        kind: "integer",
                        required: false,
                        description: "Focused pane index (0-3; must be shown in a multi-pane preset).",
                    },
                ],
                result: "{ layout, active, panes: [{ index, kind }], pane_states: [{ index, kind, camera, view_mode, quality, show }] }",
                mutating: false,
                permission: Permission::Read,
            },
            viewport_layout as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(EditorCamera::default());
        world
    }

    #[test]
    fn set_viewport_fields_apply_together_or_not_at_all() {
        let mut w = world();
        apply_nav_params(
            &mut w,
            &json!({ "invert": { "orbit_x": true, "wheel": true }, "speed_step": 6, "near": 0.5, "far": 800.0,
                     "orbit_selection": true, "navigation_preset": "three_button", "fov": 75.0 }),
        )
        .expect("valid");
        let nav = *w.resource::<CameraNav>();
        assert!(nav.invert.orbit_x && nav.invert.wheel && !nav.invert.pan_x && nav.orbit_selection);
        assert_eq!(nav.preset, NavPreset::ThreeButton);
        let camera = w.resource::<EditorCamera>().clone();
        assert_eq!(
            (camera.speed, camera.near, camera.far, camera.fov_deg),
            (24.0, 0.5, 800.0, 75.0)
        );
        let out = nav_json(&w);
        assert_eq!(out["speed_step"], json!(6));
        // One bad field: nothing changes.
        let err = apply_nav_params(&mut w, &json!({ "orbit_selection": false, "near": 90.0 }))
            .expect_err("far < 10 near");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!("bad_clip"))
        );
        assert!(w.resource::<CameraNav>().orbit_selection);
        for (params, code) in [
            (json!({ "speed": 0.0 }), "bad_speed"),
            (json!({ "speed_step": 9 }), "bad_speed"),
            (json!({ "fov": 5.0 }), "bad_fov"),
            (json!({ "navigation_preset": "other" }), "bad_preset"),
        ] {
            let err = apply_nav_params(&mut w, &params).expect_err("bad");
            assert_eq!(
                err.data.as_ref().and_then(|d| d.get("code")),
                Some(&json!(code)),
                "{params}"
            );
        }
    }

    #[test]
    fn layouts_and_pane_kinds_are_set_by_name() {
        let mut w = world();
        let out = viewport_layout(
            &mut w,
            &json!({ "preset": "one_large_two", "kinds": [null, "bottom", "back"] }),
        )
        .expect("ok");
        assert_eq!(out["layout"], json!("one_large_two"));
        assert_eq!(out["panes"].as_array().map(Vec::len), Some(3));
        assert_eq!(out["panes"][1]["kind"], json!("bottom"));
        let err = viewport_layout(&mut w, &json!({ "preset": "nine" })).expect_err("bad");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!("bad_layout"))
        );
        let out = viewport_layout(&mut w, &json!({ "kinds": ["top"] })).expect("pane 0 orthographic");
        assert_eq!(out["panes"][0]["kind"], json!("top"));
        let err = camera_to_selection(&mut w, &json!({})).expect_err("nothing selected");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!("nothing_selected"))
        );
    }

    /// KIF-1821: pane 0 may be orthographic. An unknown view name is still `bad_view`.
    #[test]
    fn kib_editor_layout_state_ortho_pane_zero() {
        let mut w = world();
        let out = viewport_layout(&mut w, &json!({ "kinds": ["top"] })).expect("pane 0 orthographic");
        assert_eq!(out["panes"][0]["kind"], json!("top"));
        assert_eq!(w.resource::<ViewportLayout>().panes[0].kind, ViewKind::Top);
        let err = viewport_layout(&mut w, &json!({ "kinds": ["not_a_view"] })).expect_err("unknown view");
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("code")),
            Some(&json!("bad_view"))
        );
        assert_eq!(
            w.resource::<ViewportLayout>().panes[0].kind,
            ViewKind::Top,
            "a refused kind must not change the layout"
        );
    }

    /// KIF-1822: `editor.viewport_layout` edits the named instance, including an orthographic pane 0.
    #[test]
    fn kib_editor_layout_state_instance_layout_matches_the_widget() {
        use crate::viewport_instance::{ViewportInstance, ViewportInstances};
        let mut w = world();
        ViewportInstances::publish(&mut w, &ViewportInstance::new(1));
        ViewportInstances::publish(&mut w, &ViewportInstance::new(2));
        ViewportInstances::publish(&mut w, &ViewportInstance::new(0));
        let out = viewport_layout(&mut w, &json!({ "instance": 0, "kinds": ["front"] }))
            .expect("instance 0 pane 0 orthographic");
        assert_eq!(out["panes"][0]["kind"], json!("front"));
        assert_eq!(
            w.resource::<ViewportLayout>().panes[0].kind,
            ViewKind::Perspective,
            "the main viewport stays perspective"
        );
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(0)
                .expect("instance 0")
                .instance
                .layout
                .panes[0]
                .kind,
            ViewKind::Front
        );
        let out = viewport_layout(
            &mut w,
            &json!({ "instance": 2, "preset": "quad", "kinds": [null, "side"] }),
        )
        .expect("instance 2");
        assert_eq!(out["panes"][1]["kind"], json!("side"));
        assert_eq!(w.resource::<ViewportLayout>().panes[1].kind, ViewKind::Top);
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(1)
                .expect("instance 1")
                .instance
                .layout
                .panes[1]
                .kind,
            ViewKind::Top,
            "editing instance 2 must leave instance 1"
        );
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(2)
                .expect("instance 2")
                .instance
                .layout
                .panes[1]
                .kind,
            ViewKind::Side
        );
        let before = w.resource::<ViewportLayout>().clone();
        let err = viewport_layout(&mut w, &json!({ "instance": 404, "kinds": [null, "back"] }))
            .expect_err("unknown instance");
        assert!(
            err.message.contains("no viewport instance"),
            "invalid id must match the widget's unknown-instance error, got {err:?}"
        );
        assert_eq!(w.resource::<ViewportLayout>().panes[1].kind, before.panes[1].kind);
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(2)
                .expect("instance 2")
                .instance
                .layout
                .panes[1]
                .kind,
            ViewKind::Side,
            "a refused id must not edit another instance"
        );
    }

    /// A read of `editor.viewport_layout` for an instance reports that instance's perspective
    /// camera. Pane 0 in perspective is not the main viewport's [`EditorCamera`].
    #[test]
    fn kib_editor_layout_state_instance_layout_reports_its_camera() {
        use crate::viewport_instance::{ViewportInstance, ViewportInstances};
        let mut w = world();
        w.resource_mut::<EditorCamera>().target = regia_core::math::Vec3::new(1.0, 2.0, 3.0);
        let mut instance = ViewportInstance::new(7);
        instance.camera.target = regia_core::math::Vec3::new(9.0, 8.0, 7.0);
        ViewportInstances::publish(&mut w, &instance);
        let out = viewport_layout(&mut w, &json!({ "instance": 7 })).expect("read instance 7");
        assert_eq!(
            out["pane_states"][0]["camera"]["target"],
            json!([9.0, 8.0, 7.0]),
            "pane 0 perspective must be the instance camera, not the main viewport's; got {out}"
        );
        assert_eq!(
            w.resource::<EditorCamera>().target,
            regia_core::math::Vec3::new(1.0, 2.0, 3.0),
            "reading an instance must not replace the main camera"
        );
    }

    fn select(w: &mut World, entities: &[Entity]) {
        use crate::selection::{SelectMode, Selection};
        let mut selection = Selection::default();
        for (i, entity) in entities.iter().enumerate() {
            selection.select(
                *entity,
                if i == 0 {
                    SelectMode::Replace
                } else {
                    SelectMode::Add
                },
            );
        }
        w.insert_resource(selection);
    }

    fn world_translation(w: &World, entity: Entity) -> regia_core::math::Vec3 {
        crate::hierarchy_ops::world_affine(w, entity).translation.into()
    }

    /// KI-ED-013 (ADR-10173): Move camera to selection on a scene camera takes that camera's
    /// field of view, so the viewport frames what the camera frames. Fails on the base, where
    /// the editor camera kept its own 60 degrees.
    #[test]
    fn camera_to_selection_takes_a_selected_scene_cameras_field_of_view() {
        use regia_scene::prelude::Transform;
        let mut w = world();
        let before = w.resource::<EditorCamera>().fov_deg;
        let camera = w
            .spawn((
                Transform::from_translation(regia_core::math::Vec3::new(3.0, 2.0, 5.0)),
                regia_render::Camera {
                    fov_y: 30.0_f32.to_radians(),
                    ..regia_render::Camera::default()
                },
            ))
            .id();
        select(&mut w, &[camera]);
        let out = camera_to_selection(&mut w, &json!({})).expect("moved");
        let fov = w.resource::<EditorCamera>().fov_deg;
        assert!((fov - 30.0).abs() < 1e-3, "field of view {fov} (was {before})");
        assert_eq!(out["camera"]["fov"], json!(fov));
        // A light (no camera component) keeps the viewport's field of view.
        let light = w
            .spawn(Transform::from_translation(regia_core::math::Vec3::new(
                0.0, 4.0, 0.0,
            )))
            .id();
        w.resource_mut::<EditorCamera>().fov_deg = 72.0;
        select(&mut w, &[light]);
        camera_to_selection(&mut w, &json!({})).expect("moved");
        assert_eq!(w.resource::<EditorCamera>().fov_deg, 72.0);
    }

    /// KI-ED-013 (ADR-10173): Move selection to camera moves the whole selection as one rigid
    /// group (one undo step), and a selected child follows its selected parent. Fails on the
    /// base, which moved the primary only (`b` stayed at x = 2).
    #[test]
    fn selection_to_camera_moves_the_selection_as_one_group() {
        use regia_core::math::{Quat, Vec3};
        use regia_scene::prelude::Transform;
        let mut w = world();
        w.insert_resource(crate::command::UndoStack::new());
        let a = w
            .spawn(Transform::from_translation(regia_core::math::Vec3::new(
                0.0, 0.0, 0.0,
            )))
            .id();
        let b = w
            .spawn(Transform {
                translation: Vec3::new(2.0, 0.0, 0.0),
                rotation: Quat::from_rotation_y(0.3),
                scale: Vec3::splat(2.0),
            })
            .id();
        let child = w
            .spawn((
                Transform::from_translation(regia_core::math::Vec3::new(0.0, 1.0, 0.0)),
                ChildOf(b),
            ))
            .id();
        regia_scene::propagate::propagate_transforms(&mut w);
        let child_local = *w.get::<Transform>(child).expect("child");
        // `a` is the primary (selected last).
        select(&mut w, &[b, child, a]);
        let offset_before = world_translation(&w, b) - world_translation(&w, a);
        let child_offset_before = world_translation(&w, child) - world_translation(&w, b);
        let out = selection_to_camera(&mut w, &json!({})).expect("moved");
        let camera = w.resource::<EditorCamera>().clone();
        assert!(
            world_translation(&w, a).distance(camera.eye()) < 1e-4,
            "primary at the eye"
        );
        let offset_after = world_translation(&w, b) - world_translation(&w, a);
        assert!(
            (offset_after.length() - offset_before.length()).abs() < 1e-4,
            "the group keeps its shape: {offset_before} -> {offset_after}"
        );
        assert!(
            offset_after.distance(offset_before) > 0.1,
            "b moved with the primary: {offset_after}"
        );
        let rotation = crate::camera_nav::look_rotation(camera.forward());
        assert!(
            offset_after.distance(rotation * offset_before) < 1e-4,
            "same rotation about the primary"
        );
        assert_eq!(
            w.get::<Transform>(b).map(|t| t.scale),
            Some(Vec3::splat(2.0)),
            "scale kept"
        );
        assert_eq!(
            *w.get::<Transform>(child).expect("child"),
            child_local,
            "the child follows its parent"
        );
        let child_offset_after = world_translation(&w, child) - world_translation(&w, b);
        assert!((child_offset_after.length() - child_offset_before.length()).abs() < 1e-4);
        let mut moved: Vec<u64> = out["moved"]
            .as_array()
            .expect("moved")
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        moved.sort_unstable();
        let mut want = vec![a.to_bits(), b.to_bits()];
        want.sort_unstable();
        assert_eq!(moved, want);
        // One undo step puts both back.
        w.resource_scope(|w, mut stack: Mut<crate::command::UndoStack>| assert!(stack.undo(w)));
        regia_scene::propagate::propagate_transforms(&mut w);
        assert!(world_translation(&w, a).length() < 1e-5);
        assert!(world_translation(&w, b).distance(Vec3::new(2.0, 0.0, 0.0)) < 1e-5);
    }

    /// The reported group is the one that moved: a folder without a transform carries nothing.
    #[test]
    fn selection_to_camera_reports_a_child_of_a_folder_without_a_transform() {
        use regia_scene::prelude::Transform;
        let mut w = World::new();
        let folder = w.spawn_empty().id();
        let child = w.spawn((Transform::default(), ChildOf(folder))).id();
        let mut selection = crate::selection::Selection::default();
        selection.select(folder, crate::selection::SelectMode::Add);
        selection.select(child, crate::selection::SelectMode::Add);
        w.insert_resource(selection);
        let out = selection_to_camera(&mut w, &json!({})).expect("moved");
        assert_eq!(out["moved"], json!([child.to_bits()]), "{out}");
    }
}
