// SPDX-License-Identifier: MPL-2.0
//! Pane view changes shared by the axis orientation widget, the camera step commands and keys,
//! and their agent methods (`editor.pane_view`, `editor.camera_step`; `specs/19` § 3).
//!
//! Pane 0 shows the viewport's perspective camera when in perspective view and keeps its own
//! camera in orthographic views; panes 1–3 keep their own camera in every view. Turning pane 0
//! orthographic copies the perspective camera's target and distance into pane 0, so the picture
//! keeps its framing at the target; turning an orthographic pane perspective keeps that pane's
//! target, zoom and view direction. View state is not a document edit: none of these changes go
//! on the undo stack.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport::EditorCamera;
use crate::viewport_ops::{CameraEases, MAIN_CAMERA, TOP_PITCH, ViewPreset};
use crate::views::{ViewCamera, ViewKind, ViewportLayout};

/// The angle of one orbit step, degrees.
pub const ORBIT_STEP_DEGREES: f32 = 15.0;

/// One end of a world axis: the six directions the axis widget shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AxisEnd {
    /// +X.
    PosX,
    /// −X.
    NegX,
    /// +Y (up).
    PosY,
    /// −Y.
    NegY,
    /// +Z.
    PosZ,
    /// −Z.
    NegZ,
}

impl AxisEnd {
    /// Every end, positive before negative per axis.
    pub const ALL: [Self; 6] = [
        Self::PosX,
        Self::NegX,
        Self::PosY,
        Self::NegY,
        Self::PosZ,
        Self::NegZ,
    ];

    /// The protocol name (`+x`, `-x`, `+y`, `-y`, `+z`, `-z`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::PosX => "+x",
            Self::NegX => "-x",
            Self::PosY => "+y",
            Self::NegY => "-y",
            Self::PosZ => "+z",
            Self::NegZ => "-z",
        }
    }

    /// Parses a protocol name; a bare axis letter is its positive end.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "x" => Some(Self::PosX),
            "y" => Some(Self::PosY),
            "z" => Some(Self::PosZ),
            _ => Self::ALL.into_iter().find(|end| end.name() == name),
        }
    }

    /// The unit world direction.
    #[must_use]
    pub fn direction(self) -> Vec3 {
        match self {
            Self::PosX => Vec3::X,
            Self::NegX => Vec3::NEG_X,
            Self::PosY => Vec3::Y,
            Self::NegY => Vec3::NEG_Y,
            Self::PosZ => Vec3::Z,
            Self::NegZ => Vec3::NEG_Z,
        }
    }

    /// The axis: 0 for X, 1 for Y, 2 for Z.
    #[must_use]
    pub fn axis(self) -> usize {
        match self {
            Self::PosX | Self::NegX => 0,
            Self::PosY | Self::NegY => 1,
            Self::PosZ | Self::NegZ => 2,
        }
    }

    /// Whether this is the positive end.
    #[must_use]
    pub fn positive(self) -> bool {
        matches!(self, Self::PosX | Self::PosY | Self::PosZ)
    }

    /// The orthographic view that looks from this end toward the origin: the end points at the
    /// viewer.
    #[must_use]
    pub fn view(self) -> ViewKind {
        match self {
            Self::PosX => ViewKind::Side,
            Self::NegX => ViewKind::OppositeSide,
            Self::PosY => ViewKind::Top,
            Self::NegY => ViewKind::Bottom,
            Self::PosZ => ViewKind::Front,
            Self::NegZ => ViewKind::Back,
        }
    }
}

/// The orthographic view looking the other way (the perspective view is its own opposite).
#[must_use]
pub fn opposite(kind: ViewKind) -> ViewKind {
    match kind {
        ViewKind::Perspective => ViewKind::Perspective,
        ViewKind::Top => ViewKind::Bottom,
        ViewKind::Bottom => ViewKind::Top,
        ViewKind::Front => ViewKind::Back,
        ViewKind::Back => ViewKind::Front,
        ViewKind::Side => ViewKind::OppositeSide,
        ViewKind::OppositeSide => ViewKind::Side,
    }
}

/// The view a click on `end` turns a pane showing `current` to: the end's view, or the opposite
/// one when the pane already shows the end's view.
#[must_use]
pub fn end_target(current: ViewKind, end: AxisEnd) -> ViewKind {
    let view = end.view();
    if current == view { opposite(view) } else { view }
}

/// The orthographic view closest to looking along `forward` (eye toward target): the view of the
/// axis end that points most toward the viewer.
#[must_use]
pub fn nearest_view(forward: Vec3) -> ViewKind {
    let toward_viewer = -forward;
    let mut best = AxisEnd::PosZ;
    let mut best_dot = f32::NEG_INFINITY;
    for end in AxisEnd::ALL {
        let dot = end.direction().dot(toward_viewer);
        if dot > best_dot {
            best = end;
            best_dot = dot;
        }
    }
    best.view()
}

/// The preset whose angles the perspective camera takes when a pane showing `kind` turns
/// perspective.
fn preset_of(kind: ViewKind) -> ViewPreset {
    match kind {
        ViewKind::Perspective => ViewPreset::Perspective,
        ViewKind::Top => ViewPreset::Top,
        ViewKind::Front => ViewPreset::Front,
        ViewKind::Side => ViewPreset::Side,
        ViewKind::Bottom => ViewPreset::Bottom,
        ViewKind::Back => ViewPreset::Back,
        ViewKind::OppositeSide => ViewPreset::OppositeSide,
    }
}

/// One camera step: a fixed orbit, a half turn, or the projection toggle. Each is a command
/// ([`Self::command_id`]), a key on the keypad layout (`crate::camera_nav::NUMPAD_STEP_KEYS`) and
/// `editor.camera_step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CameraStep {
    /// The camera circles the pivot toward its left by [`ORBIT_STEP_DEGREES`].
    OrbitLeft,
    /// The camera circles the pivot toward its right.
    OrbitRight,
    /// The camera rises over the pivot.
    OrbitUp,
    /// The camera sinks under the pivot.
    OrbitDown,
    /// The camera goes round to the other side of the pivot (180° about the vertical; an
    /// orthographic pane turns to the opposite view).
    TurnAround,
    /// The pane switches between perspective and orthographic.
    ToggleProjection,
}

impl CameraStep {
    /// Every step.
    pub const ALL: [Self; 6] = [
        Self::OrbitLeft,
        Self::OrbitRight,
        Self::OrbitUp,
        Self::OrbitDown,
        Self::TurnAround,
        Self::ToggleProjection,
    ];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::OrbitLeft => "orbit_left",
            Self::OrbitRight => "orbit_right",
            Self::OrbitUp => "orbit_up",
            Self::OrbitDown => "orbit_down",
            Self::TurnAround => "turn_around",
            Self::ToggleProjection => "toggle_projection",
        }
    }

    /// Parses a protocol name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.name() == name)
    }

    /// The Command Palette command that runs the step on the active pane.
    #[must_use]
    pub fn command_id(self) -> &'static str {
        match self {
            Self::OrbitLeft => "view.orbit_left",
            Self::OrbitRight => "view.orbit_right",
            Self::OrbitUp => "view.orbit_up",
            Self::OrbitDown => "view.orbit_down",
            Self::TurnAround => "view.turn_around",
            Self::ToggleProjection => "view.toggle_projection",
        }
    }

    /// The step a command id runs.
    #[must_use]
    pub fn from_command(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.command_id() == id)
    }
}

/// The command ids of [`CameraStep::ALL`], in order.
pub const COMMAND_IDS: [&str; 6] = [
    "view.orbit_left",
    "view.orbit_right",
    "view.orbit_up",
    "view.orbit_down",
    "view.turn_around",
    "view.toggle_projection",
];

/// A change to one pane's view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewOp {
    /// A click on an axis end of the widget: that end's orthographic view, or the opposite one
    /// when the pane shows it already ([`end_target`]).
    End(AxisEnd),
    /// Turn the pane to a view.
    View(ViewKind),
    /// Switch between perspective and orthographic (the widget's center).
    ToggleProjection,
    /// Orbit by these angles, radians (a drag on the widget); an orthographic pane turns
    /// perspective first.
    Orbit {
        /// Added to the yaw (positive moves the eye toward the camera's right).
        yaw: f32,
        /// Added to the pitch (positive raises the eye).
        pitch: f32,
    },
    /// A camera step.
    Step(CameraStep),
}

fn wrap_angle(angle: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let wrapped = (angle + std::f32::consts::PI).rem_euclid(tau) - std::f32::consts::PI;
    if wrapped.is_finite() { wrapped } else { 0.0 }
}

/// Turns pane `index` of `layout` to `target`; `perspective` is the camera pane 0 shows when in
/// perspective view. Panes 1–3 always keep their own stored camera (`layout.panes[index].camera`).
fn set_view(layout: &mut ViewportLayout, perspective: &mut EditorCamera, index: usize, target: ViewKind) {
    let pane = &mut layout.panes[index];
    match (pane.kind.is_ortho(), target.is_ortho()) {
        (false, true) => {
            if index == 0 {
                pane.camera = perspective.clone();
            }
            pane.kind = target;
        }
        (true, true) => pane.kind = target,
        (true, false) => {
            let (yaw, pitch) = preset_of(pane.kind).angles();
            if index == 0 {
                perspective.target = pane.camera.target;
                perspective.distance = pane.camera.distance;
                perspective.yaw = yaw;
                perspective.pitch = pitch;
                pane.camera = perspective.clone();
            } else {
                pane.camera.yaw = yaw;
                pane.camera.pitch = pitch;
            }
            pane.kind = ViewKind::Perspective;
        }
        (false, false) => {}
    }
}

fn orbit(layout: &mut ViewportLayout, perspective: &mut EditorCamera, index: usize, yaw: f32, pitch: f32) {
    set_view(layout, perspective, index, ViewKind::Perspective);
    if index == 0 {
        perspective.yaw = wrap_angle(perspective.yaw + yaw);
        perspective.pitch = (perspective.pitch + pitch).clamp(-TOP_PITCH, TOP_PITCH);
        layout.panes[0].camera = perspective.clone();
    } else {
        let camera = &mut layout.panes[index].camera;
        camera.yaw = wrap_angle(camera.yaw + yaw);
        camera.pitch = (camera.pitch + pitch).clamp(-TOP_PITCH, TOP_PITCH);
    }
}

/// Applies `op` to pane `index` (clamped to 0..=3) of `layout`; `perspective` is the camera pane 0
/// shows when in perspective view. Returns the pane's view kind afterwards.
pub fn apply(
    layout: &mut ViewportLayout,
    perspective: &mut EditorCamera,
    index: usize,
    op: ViewOp,
) -> ViewKind {
    let index = index.min(3);
    let current = layout.panes[index].kind;
    let step = ORBIT_STEP_DEGREES.to_radians();
    match op {
        ViewOp::End(end) => set_view(layout, perspective, index, end_target(current, end)),
        ViewOp::View(kind) => set_view(layout, perspective, index, kind),
        ViewOp::ToggleProjection | ViewOp::Step(CameraStep::ToggleProjection) => {
            let target = if current.is_ortho() {
                ViewKind::Perspective
            } else {
                let forward = if index == 0 {
                    perspective.forward()
                } else {
                    layout.panes[index].camera.forward()
                };
                nearest_view(forward)
            };
            set_view(layout, perspective, index, target);
        }
        ViewOp::Orbit { yaw, pitch } => orbit(layout, perspective, index, yaw, pitch),
        ViewOp::Step(CameraStep::OrbitLeft) => orbit(layout, perspective, index, -step, 0.0),
        ViewOp::Step(CameraStep::OrbitRight) => orbit(layout, perspective, index, step, 0.0),
        ViewOp::Step(CameraStep::OrbitUp) => orbit(layout, perspective, index, 0.0, step),
        ViewOp::Step(CameraStep::OrbitDown) => orbit(layout, perspective, index, 0.0, -step),
        ViewOp::Step(CameraStep::TurnAround) => {
            if current.is_ortho() {
                layout.panes[index].kind = opposite(current);
            } else if index == 0 {
                perspective.yaw = wrap_angle(perspective.yaw + std::f32::consts::PI);
                layout.panes[0].camera = perspective.clone();
            } else {
                let camera = &mut layout.panes[index].camera;
                camera.yaw = wrap_angle(camera.yaw + std::f32::consts::PI);
            }
        }
    }
    layout.panes[index].kind
}

/// The camera pane `index` shows: its kind and the camera its picture is built from. Pane 0 uses
/// `perspective` when perspective; every other pane (and any orthographic pane) uses its own
/// stored camera.
#[must_use]
pub fn pane_camera(
    layout: &ViewportLayout,
    perspective: &EditorCamera,
    index: usize,
) -> (ViewKind, EditorCamera) {
    let index = index.min(3);
    let pane = &layout.panes[index];
    if index == 0 && pane.kind == ViewKind::Perspective {
        (pane.kind, perspective.clone())
    } else {
        (pane.kind, pane.camera.clone())
    }
}

/// Where each axis end sits in the axis widget of a pane drawn with `view`: its screen offset
/// from the widget's center, in units of the axis length (x right, y down), and its depth
/// (positive toward the viewer). Sorted back to front, the order the widget draws them in.
#[must_use]
pub fn project_ends(view: &ViewCamera) -> [ProjectedEnd; 6] {
    let matrix = view.view();
    let mut ends = AxisEnd::ALL.map(|end| {
        let v = matrix.transform_vector3(end.direction());
        ProjectedEnd {
            end,
            offset: Vec2::new(v.x, -v.y),
            depth: v.z,
        }
    });
    ends.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    ends
}

/// One axis end as the widget shows it ([`project_ends`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectedEnd {
    /// Which end.
    pub end: AxisEnd,
    /// Screen offset from the widget's center in units of the axis length (x right, y down).
    pub offset: Vec2,
    /// View-space depth: positive toward the viewer.
    pub depth: f32,
}

/// Applies `op` to pane `index` of the main viewport (the active pane when `None`): the
/// [`ViewportLayout`] and [`EditorCamera`] resources. A running eased move of the pane stops, so
/// it does not undo the change. Returns the pane index.
pub fn apply_main(world: &mut World, index: Option<usize>, op: ViewOp) -> usize {
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let mut camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let index = index.unwrap_or(layout.active).min(3);
    apply(&mut layout, &mut camera, index, op);
    if let Some(mut eases) = world.get_resource_mut::<CameraEases>() {
        if index == 0 {
            eases.moves.remove(&MAIN_CAMERA);
        }
        eases.moves.remove(&(0, index));
    }
    world.insert_resource(layout);
    world.insert_resource(camera);
    index
}

/// Runs a camera step command on the main viewport's active pane; the status line.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    let step = CameraStep::from_command(id)?;
    let index = apply_main(world, None, ViewOp::Step(step));
    let kind = world.resource::<ViewportLayout>().panes[index].kind;
    Some(format!("pane {}: {}", index + 1, kind.name()))
}

// ---------------------------------------------------------------------------------------------
// Agent methods

/// A protocol handler.
pub type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "see book/agents/viewport-axis-widget.md",
    )
}

fn pane_param(params: &Value) -> Result<Option<usize>, RpcError> {
    match params.get("pane").filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|n| *n <= 3)
            .map(|n| Some(n as usize))
            .ok_or_else(|| bad("bad_pane", "`pane` must be an integer 0..=3")),
    }
}

/// The JSON of pane `index` of `layout` and `perspective`.
fn pane_json_for(layout: &ViewportLayout, perspective: &EditorCamera, index: usize) -> Value {
    let index = index.min(3);
    let (kind, camera) = pane_camera(layout, perspective, index);
    let view = ViewCamera::of(kind, &camera);
    let axes: Vec<Value> = project_ends(&view)
        .iter()
        .map(|end| {
            json!({
                "end": end.end.name(),
                "offset": [end.offset.x, end.offset.y],
                "depth": end.depth,
            })
        })
        .collect();
    json!({
        "pane": index,
        "active": layout.active == index,
        "view": kind.name(),
        "projection": if kind.is_ortho() { "orthographic" } else { "perspective" },
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "forward": view.forward().to_array(),
        "yaw": if kind.is_ortho() { Value::Null } else { json!(camera.yaw) },
        "pitch": if kind.is_ortho() { Value::Null } else { json!(camera.pitch) },
        "axes": axes,
    })
}

fn instance_param(params: &Value) -> Result<Option<u64>, RpcError> {
    match params.get("instance") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::wrong_type("instance", "a viewport instance id")),
    }
}

fn read_viewport(world: &World, instance: Option<u64>) -> Result<(ViewportLayout, EditorCamera), RpcError> {
    match instance {
        None => Ok((
            world
                .get_resource::<ViewportLayout>()
                .cloned()
                .unwrap_or_default(),
            world.get_resource::<EditorCamera>().cloned().unwrap_or_default(),
        )),
        Some(id) => world
            .get_resource::<crate::viewport_instance::ViewportInstances>()
            .and_then(|registry| {
                registry
                    .get(id)
                    .map(|record| (record.instance.layout.clone(), record.instance.camera.clone()))
            })
            .ok_or_else(|| {
                RpcError::not_found(
                    format!("no viewport instance {id}"),
                    "list them with editor.viewport_instances",
                )
            }),
    }
}

fn apply_instance(
    world: &mut World,
    id: u64,
    index: Option<usize>,
    op: ViewOp,
) -> Result<(usize, Value), RpcError> {
    let (mut layout, mut camera) = read_viewport(world, Some(id))?;
    let index = index.unwrap_or(layout.active).min(3);
    apply(&mut layout, &mut camera, index, op);
    if let Some(mut eases) = world.get_resource_mut::<CameraEases>() {
        eases.moves.remove(&(id, index));
    }
    let out = pane_json_for(&layout, &camera, index);
    crate::viewport_instance::ViewportInstances::edit(world, id, false, |record| {
        record.layout = layout.clone();
        record.camera = camera.clone();
    });
    Ok((index, out))
}

/// The JSON of pane `index` of the main viewport.
#[must_use]
pub fn pane_json(world: &World, index: usize) -> Value {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let perspective = world.get_resource::<EditorCamera>().cloned().unwrap_or_default();
    pane_json_for(&layout, &perspective, index)
}

fn degrees_pair(value: &Value) -> Option<(f32, f32)> {
    let items = value.as_array().filter(|a| a.len() == 2)?;
    let yaw = items[0].as_f64()? as f32;
    let pitch = items[1].as_f64()? as f32;
    if !yaw.is_finite() || !pitch.is_finite() {
        return None;
    }
    Some((yaw.to_radians(), pitch.to_radians()))
}

/// `editor.pane_view`.
fn pane_view(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = instance_param(params)?;
    let (layout_snapshot, camera_snapshot) = read_viewport(world, instance)?;
    let pane = pane_param(params)?;
    let given = |name: &str| params.get(name).filter(|v| !v.is_null());
    let mut changes = 0usize;
    let mut op = None;
    if let Some(view) = given("view") {
        changes += 1;
        let name = view
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("view", "a string"))?;
        let kind = ViewKind::from_name(name).ok_or_else(|| {
            bad(
                "bad_view",
                format!("unknown view `{name}` (perspective, top, front, side, bottom, back, opposite_side)"),
            )
        })?;
        op = Some(ViewOp::View(kind));
    }
    if let Some(end) = given("end") {
        changes += 1;
        let name = end
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("end", "a string"))?;
        let end = AxisEnd::from_name(name).ok_or_else(|| {
            bad(
                "bad_end",
                format!("unknown axis end `{name}` (+x, -x, +y, -y, +z, -z)"),
            )
        })?;
        op = Some(ViewOp::End(end));
    }
    if let Some(projection) = given("projection") {
        changes += 1;
        let name = projection
            .as_str()
            .ok_or_else(|| RpcError::wrong_type("projection", "a string"))?;
        let index = pane.unwrap_or(layout_snapshot.active).min(3);
        let ortho = layout_snapshot.panes[index].kind.is_ortho();
        let toggle = match name {
            "toggle" => true,
            "perspective" => ortho,
            "orthographic" => !ortho,
            other => {
                return Err(bad(
                    "bad_projection",
                    format!("unknown projection `{other}` (perspective, orthographic, toggle)"),
                ));
            }
        };
        if toggle {
            op = Some(ViewOp::ToggleProjection);
        }
    }
    if let Some(drag) = given("orbit") {
        changes += 1;
        let (yaw, pitch) = degrees_pair(drag).ok_or_else(|| {
            bad(
                "bad_orbit",
                "`orbit` must be [yaw_degrees, pitch_degrees], two finite numbers",
            )
        })?;
        op = Some(ViewOp::Orbit { yaw, pitch });
    }
    if changes > 1 {
        return Err(bad(
            "conflicting_params",
            "give at most one of `view`, `end`, `projection` and `orbit`",
        ));
    }
    match (instance, op) {
        (Some(id), Some(op)) => Ok(apply_instance(world, id, pane, op)?.1),
        (Some(_), None) => {
            let index = pane.unwrap_or(layout_snapshot.active).min(3);
            Ok(pane_json_for(&layout_snapshot, &camera_snapshot, index))
        }
        (None, Some(op)) => {
            let index = apply_main(world, pane, op);
            Ok(pane_json(world, index))
        }
        (None, None) => {
            let index = pane.unwrap_or(layout_snapshot.active).min(3);
            Ok(pane_json_for(&layout_snapshot, &camera_snapshot, index))
        }
    }
}

/// `editor.camera_step`.
fn camera_step(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let instance = instance_param(params)?;
    let _ = read_viewport(world, instance)?;
    let pane = pane_param(params)?;
    let name = params
        .get("step")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("step", "a string"))?;
    let step = CameraStep::from_name(name).ok_or_else(|| {
        let names: Vec<&str> = CameraStep::ALL.iter().map(|s| s.name()).collect();
        bad(
            "bad_step",
            format!("unknown camera step `{name}` ({})", names.join(", ")),
        )
    })?;
    let mut out = match instance {
        Some(id) => apply_instance(world, id, pane, ViewOp::Step(step))?.1,
        None => {
            let index = apply_main(world, pane, ViewOp::Step(step));
            pane_json(world, index)
        }
    };
    if let Some(map) = out.as_object_mut() {
        map.insert("step".into(), json!(step.name()));
    }
    Ok(out)
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.pane_view",
                tool: "pane_view",
                description: "Read or set one viewport pane's view, as the axis orientation widget does: \
                    `instance` names an independent viewport (omitted: the main viewport); \
                    `view` turns it to a named view; `end` clicks an axis end (that end's orthographic view, or \
                    the opposite one when the pane shows it already); `projection` switches between perspective \
                    and orthographic (orthographic snaps to the nearest axis view); `orbit` [yaw, pitch] degrees \
                    orbits like a drag on the widget (an orthographic pane turns perspective first). Give at most \
                    one. Without them, reads the pane. View state only: no undo step.",
                params: &[
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Viewport instance id (editor.viewport_instances); omitted or null is the main viewport.",
                    },
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "Pane 0-3 (default: the active pane).",
                    },
                    ParamSchema {
                        name: "view",
                        kind: "string",
                        required: false,
                        description: "perspective, top, front, side, bottom, back or opposite_side.",
                    },
                    ParamSchema {
                        name: "end",
                        kind: "string",
                        required: false,
                        description: "+x, -x, +y, -y, +z or -z (a bare letter is the positive end).",
                    },
                    ParamSchema {
                        name: "projection",
                        kind: "string",
                        required: false,
                        description: "perspective, orthographic or toggle.",
                    },
                    ParamSchema {
                        name: "orbit",
                        kind: "array",
                        required: false,
                        description: "[yaw_degrees, pitch_degrees]: positive yaw moves the eye to the right, positive pitch raises it.",
                    },
                ],
                result: "{ pane, active, view, projection, target, distance, forward, yaw, pitch, axes: [{ end, offset, depth }] }",
                mutating: false,
                permission: Permission::Read,
            },
            pane_view as Handler,
        ),
        (
            MethodSchema {
                name: "editor.camera_step",
                tool: "camera_step",
                description: "Run one camera step on a viewport pane (the step commands and keypad keys): \
                    orbit_left, orbit_right, orbit_up or orbit_down by 15 degrees (an orthographic pane turns \
                    perspective first), turn_around (180 degrees about the vertical; an orthographic pane turns \
                    to the opposite view) or toggle_projection. `instance` names an independent viewport (omitted: \
                    the main viewport). View state only: no undo step.",
                params: &[
                    ParamSchema {
                        name: "step",
                        kind: "string",
                        required: true,
                        description: "orbit_left, orbit_right, orbit_up, orbit_down, turn_around or toggle_projection.",
                    },
                    ParamSchema {
                        name: "instance",
                        kind: "integer",
                        required: false,
                        description: "Viewport instance id (editor.viewport_instances); omitted or null is the main viewport.",
                    },
                    ParamSchema {
                        name: "pane",
                        kind: "integer",
                        required: false,
                        description: "Pane 0-3 (default: the active pane).",
                    },
                ],
                result: "{ step, pane, active, view, projection, target, distance, forward, yaw, pitch, axes }",
                mutating: false,
                permission: Permission::Read,
            },
            camera_step as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(ViewportLayout::default());
        world.insert_resource(EditorCamera::default());
        world
    }

    #[test]
    fn each_axis_end_turns_to_the_view_it_faces_and_again_to_the_opposite() {
        for end in AxisEnd::ALL {
            let view = ViewCamera::of(end.view(), &EditorCamera::default());
            // The end's view looks from the end toward the origin: the end points at the viewer.
            assert!(view.forward().dot(end.direction()) < -0.99, "{end:?}");
            assert_eq!(end_target(ViewKind::Perspective, end), end.view());
            assert_eq!(end_target(end.view(), end), opposite(end.view()));
            assert_eq!(opposite(opposite(end.view())), end.view());
            assert_eq!(AxisEnd::from_name(end.name()), Some(end));
        }
    }

    #[test]
    fn the_projection_toggle_keeps_the_framing_and_the_view_direction() {
        let mut layout = ViewportLayout::default();
        let mut camera = EditorCamera {
            yaw: 0.1,
            pitch: 1.2,
            distance: 7.0,
            target: Vec3::new(1.0, 2.0, 3.0),
            ..EditorCamera::default()
        };
        // Looking down steeply: the nearest axis view is the top.
        assert_eq!(
            apply(&mut layout, &mut camera, 0, ViewOp::ToggleProjection),
            ViewKind::Top
        );
        assert_eq!(layout.panes[0].camera.distance, 7.0);
        assert_eq!(layout.panes[0].camera.target, Vec3::new(1.0, 2.0, 3.0));
        // Back to perspective: the perspective camera looks down from the top view's target.
        camera.target = Vec3::ZERO;
        assert_eq!(
            apply(&mut layout, &mut camera, 0, ViewOp::ToggleProjection),
            ViewKind::Perspective
        );
        assert_eq!(camera.target, Vec3::new(1.0, 2.0, 3.0));
        assert!((camera.pitch - TOP_PITCH).abs() < 1e-6);
    }

    #[test]
    fn camera_steps_orbit_by_the_fixed_angle_and_turn_around() {
        let mut layout = ViewportLayout::default();
        let mut camera = EditorCamera {
            yaw: 0.0,
            pitch: 0.0,
            ..EditorCamera::default()
        };
        let right = camera.right();
        let eye = camera.eye();
        apply(&mut layout, &mut camera, 0, ViewOp::Step(CameraStep::OrbitLeft));
        assert!((camera.yaw + ORBIT_STEP_DEGREES.to_radians()).abs() < 1e-6);
        assert!(
            (camera.eye() - eye).dot(right) < 0.0,
            "orbit left moves the eye to the left"
        );
        apply(&mut layout, &mut camera, 0, ViewOp::Step(CameraStep::OrbitRight));
        apply(&mut layout, &mut camera, 0, ViewOp::Step(CameraStep::OrbitUp));
        assert!((camera.pitch - ORBIT_STEP_DEGREES.to_radians()).abs() < 1e-6);
        apply(&mut layout, &mut camera, 0, ViewOp::Step(CameraStep::OrbitDown));
        apply(&mut layout, &mut camera, 0, ViewOp::Step(CameraStep::TurnAround));
        assert!((camera.yaw.abs() - std::f32::consts::PI).abs() < 1e-5);
        // An orthographic pane turns to its opposite view.
        assert_eq!(layout.panes[1].kind, ViewKind::Top);
        apply(&mut layout, &mut camera, 1, ViewOp::Step(CameraStep::TurnAround));
        assert_eq!(layout.panes[1].kind, ViewKind::Bottom);
        // An orbit step in an orthographic pane turns it perspective first and moves only that pane.
        let main_before = camera.clone();
        apply(&mut layout, &mut camera, 1, ViewOp::Step(CameraStep::OrbitLeft));
        assert_eq!(layout.panes[1].kind, ViewKind::Perspective);
        assert_eq!(camera, main_before, "pane 1 orbit leaves pane 0 untouched");
        assert!(
            (layout.panes[1].camera.yaw + ORBIT_STEP_DEGREES.to_radians()).abs() < 1e-5,
            "pane 1 keeps its own yaw: {}",
            layout.panes[1].camera.yaw
        );
    }

    #[test]
    fn secondary_pane_operations_never_clobber_pane_zero_camera() {
        let mut layout = ViewportLayout::default();
        let mut main_cam = EditorCamera {
            target: Vec3::new(3.0, 4.0, 5.0),
            distance: 9.0,
            yaw: 0.7,
            pitch: 0.3,
            ..EditorCamera::default()
        };
        let main_saved = main_cam.clone();
        layout.panes[1].camera.target = Vec3::new(-4.0, 2.0, 1.0);
        layout.panes[1].camera.distance = 18.0;

        // Top -> Perspective on pane 1 updates pane 1's own camera only.
        assert_eq!(
            apply(&mut layout, &mut main_cam, 1, ViewOp::ToggleProjection),
            ViewKind::Perspective
        );
        assert_eq!(main_cam, main_saved);
        assert_eq!(layout.panes[1].camera.target, Vec3::new(-4.0, 2.0, 1.0));
        assert_eq!(layout.panes[1].camera.distance, 18.0);
        assert!((layout.panes[1].camera.pitch - TOP_PITCH).abs() < 1e-6);

        // `pane_camera` agrees with pane 1's own camera.
        let (kind1, cam1) = pane_camera(&layout, &main_cam, 1);
        assert_eq!(kind1, ViewKind::Perspective);
        assert_eq!(cam1, layout.panes[1].camera);

        // TurnAround and ToggleProjection on perspective pane 1 use pane 1's own camera.
        apply(
            &mut layout,
            &mut main_cam,
            1,
            ViewOp::Step(CameraStep::TurnAround),
        );
        assert_eq!(main_cam, main_saved);
        assert!((layout.panes[1].camera.yaw.abs() - std::f32::consts::PI).abs() < 1e-5);
        assert_eq!(
            apply(&mut layout, &mut main_cam, 1, ViewOp::ToggleProjection),
            ViewKind::Top
        );
        assert_eq!(main_cam, main_saved);
        assert_eq!(layout.panes[1].camera.target, Vec3::new(-4.0, 2.0, 1.0));
        assert_eq!(layout.panes[1].camera.distance, 18.0);
    }

    #[test]
    fn projected_ends_sort_back_to_front_and_the_facing_end_sits_at_the_center() {
        let view = ViewCamera::of(ViewKind::Front, &EditorCamera::default());
        let ends = project_ends(&view);
        assert!(ends.windows(2).all(|w| w[0].depth <= w[1].depth));
        let front = ends[5];
        assert_eq!(front.end, AxisEnd::PosZ);
        assert!(front.offset.length() < 1e-3);
        let x = ends.iter().find(|e| e.end == AxisEnd::PosX).copied();
        assert!(x.is_some_and(|x| (x.offset - Vec2::X).length() < 1e-3), "{x:?}");
        let y = ends.iter().find(|e| e.end == AxisEnd::PosY).copied();
        assert!(
            y.is_some_and(|y| (y.offset - Vec2::NEG_Y).length() < 1e-3),
            "+Y is up: {y:?}"
        );
    }

    #[test]
    fn pane_view_and_camera_step_methods_validate_and_read_back() {
        let mut w = world();
        let read = pane_view(&mut w, &json!({})).expect("read");
        assert_eq!(read["view"], "perspective");
        assert_eq!(read["axes"].as_array().map(Vec::len), Some(6));
        let top = pane_view(&mut w, &json!({ "pane": 0, "end": "+y" })).expect("end");
        assert_eq!(top["view"], "top");
        let bottom = pane_view(&mut w, &json!({ "pane": 0, "end": "+y" })).expect("same end");
        assert_eq!(bottom["view"], "bottom");
        let code = |e: RpcError| e.data.and_then(|d| d.get("code").cloned());
        assert_eq!(
            pane_view(&mut w, &json!({ "end": "+w" }))
                .map_err(code)
                .err()
                .flatten(),
            Some(json!("bad_end"))
        );
        assert_eq!(
            pane_view(&mut w, &json!({ "pane": 9 }))
                .map_err(code)
                .err()
                .flatten(),
            Some(json!("bad_pane"))
        );
        assert_eq!(
            pane_view(&mut w, &json!({ "view": "top", "end": "+x" }))
                .map_err(code)
                .err()
                .flatten(),
            Some(json!("conflicting_params"))
        );
        let stepped = camera_step(&mut w, &json!({ "step": "turn_around", "pane": 0 })).expect("step");
        assert_eq!(stepped["view"], "top");
        assert_eq!(
            camera_step(&mut w, &json!({ "step": "spin" }))
                .map_err(code)
                .err()
                .flatten(),
            Some(json!("bad_step"))
        );
    }

    /// KIF-1822: `editor.pane_view` and `editor.camera_step` address independent viewport
    /// instances (including instance 0 and orthographic pane 0) and refuse unknown ids without
    /// editing the main viewport or another instance.
    #[test]
    fn kib_editor_layout_state_pane_view_and_camera_step_address_instances() {
        use crate::viewport_instance::{ViewportInstance, ViewportInstances};
        let mut w = world();
        ViewportInstances::publish(&mut w, &ViewportInstance::new(0));
        ViewportInstances::publish(&mut w, &ViewportInstance::new(2));

        let turned = pane_view(&mut w, &json!({ "instance": 0, "pane": 0, "end": "+y" }))
            .expect("instance 0 pane 0 top");
        assert_eq!(turned["view"], "top");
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
            ViewKind::Top
        );
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(2)
                .expect("instance 2")
                .instance
                .layout
                .panes[0]
                .kind,
            ViewKind::Perspective,
            "editing instance 0 leaves instance 2 untouched"
        );

        let stepped = camera_step(
            &mut w,
            &json!({ "instance": 0, "pane": 0, "step": "turn_around" }),
        )
        .expect("step instance 0");
        assert_eq!(stepped["view"], "bottom");
        assert_eq!(stepped["step"], "turn_around");
        assert_eq!(
            w.resource::<ViewportLayout>().panes[0].kind,
            ViewKind::Perspective
        );

        let err = pane_view(&mut w, &json!({ "instance": 404, "pane": 0, "view": "front" }))
            .expect_err("unknown instance");
        assert!(err.message.contains("no viewport instance"), "{err:?}");
        let err = camera_step(
            &mut w,
            &json!({ "instance": 404, "pane": 0, "step": "turn_around" }),
        )
        .expect_err("unknown instance step");
        assert!(err.message.contains("no viewport instance"), "{err:?}");
        assert_eq!(
            w.resource::<ViewportLayout>().panes[0].kind,
            ViewKind::Perspective
        );
        assert_eq!(
            w.resource::<ViewportInstances>()
                .get(0)
                .expect("instance 0")
                .instance
                .layout
                .panes[0]
                .kind,
            ViewKind::Bottom
        );
    }
}
