// SPDX-License-Identifier: MPL-2.0
//! Emission-shape handles of the open VFX effect in the level viewport (FX-03, ADR-13331).
//!
//! When the VFX editor ([`crate::vfx_editor`]) has an effect open and its "Shape handles" switch is
//! on, the selected emitter's init shape is drawn as a wireframe at the primary selection's world
//! transform (the selection stands in for where the effect plays: no level component names an
//! effect). A sphere shows its outer and inner radius, a box its extents, a cone its apex, its two
//! length discs and its half-angle; a mesh shape shows the mesh name. Grab points resize the shape:
//!
//! - sphere: `radius_max` on local +X, `radius_min` on local +Y;
//! - box: `half_x`, `half_y`, `half_z` on the +X, +Y and +Z faces;
//! - cone: `length_max` and `length_min` on the +Z axis, `angle` on the rim of the far disc.
//!
//! A dragged point is taken into the object's local frame and projected on the handle's axis (the
//! angle handle reads the angle from +Z), clamped so the minimum never passes the maximum and the
//! cone stays under the validator's 89°. Each drag frame is a `set_param` edit of the init module
//! ([`crate::vfx_editor::edit_effect`]); those coalesce under one key, and the undo stack is sealed
//! when the drag starts and ends, so a whole drag is one undo step. The math is free functions
//! ([`handles_for`], [`resized`], [`wire_segments`]) tested without a viewport.
//!
//! The handles replace the transform gizmo on the selection while they show (the switch is off by
//! default and turns them off again). Agent surface: `editor.vfx_shape_handles` and
//! `editor.vfx_shape_handle_drag` (`book/agents/vfx.md`).

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::prelude::*;
use regia_vfx::format::ShapeDef;
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::handles::{DragPhase, Handle, SnapSet};
use crate::hierarchy_ops::world_affine;
use crate::selection::Selection;
use crate::vfx_editor::modules::{ModuleKind, ParamValue};
use crate::vfx_editor::{HINT, VfxChange, VfxEditorPanel, edit_effect, err};
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Largest cone half-angle a handle sets, degrees (the validator refuses 89 and above).
pub const CONE_ANGLE_MAX: f32 = 88.9;
/// Distance along the cone axis of the angle handle when `length_max` is shorter, metres (a cone
/// of zero length still gets a usable angle handle).
pub const MIN_CONE_REACH: f32 = 0.25;
/// Segments of a drawn circle.
const CIRCLE_SEGMENTS: usize = 32;

/// What a handle edits: one init-module parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShapeHandleKind {
    /// Sphere or ring `radius_max`.
    RadiusMax,
    /// Sphere or ring `radius_min`.
    RadiusMin,
    /// Box `half_x`.
    HalfX,
    /// Box `half_y`.
    HalfY,
    /// Box `half_z`.
    HalfZ,
    /// Cone `length_max`.
    LengthMax,
    /// Cone `length_min`.
    LengthMin,
    /// Cone `angle` (half-angle, degrees).
    Angle,
}

impl ShapeHandleKind {
    /// Every kind.
    pub const ALL: [Self; 8] = [
        Self::RadiusMax,
        Self::RadiusMin,
        Self::HalfX,
        Self::HalfY,
        Self::HalfZ,
        Self::LengthMax,
        Self::LengthMin,
        Self::Angle,
    ];

    /// The init-module parameter it edits, also its wire name.
    #[must_use]
    pub fn param(self) -> &'static str {
        match self {
            Self::RadiusMax => "radius_max",
            Self::RadiusMin => "radius_min",
            Self::HalfX => "half_x",
            Self::HalfY => "half_y",
            Self::HalfZ => "half_z",
            Self::LengthMax => "length_max",
            Self::LengthMin => "length_min",
            Self::Angle => "angle",
        }
    }

    /// Parses [`Self::param`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.param() == text)
    }
}

/// One handle: what it edits and where it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapeGrip {
    /// What it edits.
    pub kind: ShapeHandleKind,
    /// The handle, world space.
    pub handle: Handle,
}

/// The cone's disc radius at `length` along its axis.
fn disc_radius(angle: f32, length: f32) -> f32 {
    length * angle.clamp(0.0, CONE_ANGLE_MAX).to_radians().tan()
}

/// Where the cone's angle handle sits along the axis.
fn cone_reach(length_max: f32) -> f32 {
    length_max.max(MIN_CONE_REACH)
}

/// The handle points of `shape` in its local frame (empty for a point or a mesh).
fn local_points(shape: &ShapeDef) -> Vec<(ShapeHandleKind, Vec3)> {
    match shape {
        ShapeDef::Sphere { radius, .. } => vec![
            (ShapeHandleKind::RadiusMax, Vec3::X * radius.max),
            (ShapeHandleKind::RadiusMin, Vec3::Y * radius.min),
        ],
        ShapeDef::Ring { radius } => vec![
            (ShapeHandleKind::RadiusMax, Vec3::X * radius.max),
            (ShapeHandleKind::RadiusMin, Vec3::Y * radius.min),
        ],
        ShapeDef::Box { half_extents, .. } => vec![
            (ShapeHandleKind::HalfX, Vec3::X * half_extents.0),
            (ShapeHandleKind::HalfY, Vec3::Y * half_extents.1),
            (ShapeHandleKind::HalfZ, Vec3::Z * half_extents.2),
        ],
        ShapeDef::Cone { angle, length } => {
            let reach = cone_reach(length.max);
            vec![
                (ShapeHandleKind::LengthMax, Vec3::Z * length.max),
                (ShapeHandleKind::LengthMin, Vec3::Z * length.min),
                (
                    ShapeHandleKind::Angle,
                    Vec3::new(disc_radius(*angle, reach), 0.0, reach),
                ),
            ]
        }
        _ => Vec::new(),
    }
}

/// The handles of `shape` on an object at `object` (world space). The maximum comes before the
/// minimum, so where they coincide the widget picks the maximum (it gives ties to the earlier one).
#[must_use]
pub fn handles_for(shape: &ShapeDef, object: Affine3A) -> Vec<ShapeGrip> {
    local_points(shape)
        .into_iter()
        .map(|(kind, local)| ShapeGrip {
            kind,
            handle: Handle::Point {
                pos: object.transform_point3(local),
            },
        })
        .collect()
}

/// The value handle `kind` sets when dragged to the world point `point`, for `shape` on an object
/// at `object`: the point in the object's frame, projected on the handle's axis (the angle from +Z
/// for the cone angle), clamped to `0..`, under the matching maximum for a minimum, over the
/// minimum for a maximum, and under [`CONE_ANGLE_MAX`]. `None` when the handle is not one of this
/// shape's or the point is not finite in the object's frame.
#[must_use]
pub fn resized(shape: &ShapeDef, object: Affine3A, kind: ShapeHandleKind, point: Vec3) -> Option<f32> {
    if !point.is_finite() {
        return None;
    }
    let local = object.inverse().transform_point3(point);
    if !local.is_finite() {
        return None;
    }
    let value = match (shape, kind) {
        (ShapeDef::Sphere { radius, .. } | ShapeDef::Ring { radius }, ShapeHandleKind::RadiusMax) => {
            local.x.max(radius.min).max(0.0)
        }
        (ShapeDef::Sphere { radius, .. } | ShapeDef::Ring { radius }, ShapeHandleKind::RadiusMin) => {
            local.y.min(radius.max).max(0.0)
        }
        (ShapeDef::Box { .. }, ShapeHandleKind::HalfX) => local.x.max(0.0),
        (ShapeDef::Box { .. }, ShapeHandleKind::HalfY) => local.y.max(0.0),
        (ShapeDef::Box { .. }, ShapeHandleKind::HalfZ) => local.z.max(0.0),
        (ShapeDef::Cone { length, .. }, ShapeHandleKind::LengthMax) => local.z.max(length.min).max(0.0),
        (ShapeDef::Cone { length, .. }, ShapeHandleKind::LengthMin) => local.z.min(length.max).max(0.0),
        (ShapeDef::Cone { .. }, ShapeHandleKind::Angle) => {
            let off_axis = local.x.hypot(local.y);
            off_axis.atan2(local.z).to_degrees().clamp(0.0, CONE_ANGLE_MAX)
        }
        _ => return None,
    };
    value.is_finite().then_some(value)
}

/// A circle of `radius` about the local axis `axis` (X, Y or Z) through `center`, as segments.
fn circle(out: &mut Vec<(Vec3, Vec3)>, center: Vec3, axis: usize, radius: f32) {
    let point = |i: usize| {
        let a = std::f32::consts::TAU * i as f32 / CIRCLE_SEGMENTS as f32;
        let (s, c) = a.sin_cos();
        let offset = match axis {
            0 => Vec3::new(0.0, c, s),
            1 => Vec3::new(c, 0.0, s),
            _ => Vec3::new(c, s, 0.0),
        };
        center + offset * radius
    };
    for i in 0..CIRCLE_SEGMENTS {
        out.push((point(i), point(i + 1)));
    }
}

/// The wireframe of `shape` in its local frame: a sphere's three great circles at each nonzero
/// radius, a ring's circle at each nonzero radius, a box's twelve edges, a cone's two length discs
/// and four apex-to-rim lines. Empty for a point or a mesh.
#[must_use]
pub fn wire_segments(shape: &ShapeDef) -> Vec<(Vec3, Vec3)> {
    let mut out = Vec::new();
    match shape {
        ShapeDef::Sphere { radius, .. } => {
            for r in [radius.max, radius.min] {
                if r > 0.0 {
                    for axis in 0..3 {
                        circle(&mut out, Vec3::ZERO, axis, r);
                    }
                }
            }
        }
        ShapeDef::Ring { radius } => {
            for r in [radius.max, radius.min] {
                if r > 0.0 {
                    circle(&mut out, Vec3::ZERO, 2, r);
                }
            }
        }
        ShapeDef::Box { half_extents, .. } => {
            let h = Vec3::new(half_extents.0, half_extents.1, half_extents.2);
            let corner = |i: usize| {
                Vec3::new(
                    if i & 1 == 0 { -h.x } else { h.x },
                    if i & 2 == 0 { -h.y } else { h.y },
                    if i & 4 == 0 { -h.z } else { h.z },
                )
            };
            for i in 0..8 {
                for bit in [1, 2, 4] {
                    if i & bit == 0 {
                        out.push((corner(i), corner(i | bit)));
                    }
                }
            }
        }
        ShapeDef::Cone { angle, length } => {
            for l in [length.max, length.min] {
                if l > 0.0 {
                    circle(&mut out, Vec3::Z * l, 2, disc_radius(*angle, l));
                }
            }
            let reach = cone_reach(length.max);
            let rim = disc_radius(*angle, reach);
            for dir in [Vec3::X, Vec3::NEG_X, Vec3::Y, Vec3::NEG_Y] {
                out.push((Vec3::ZERO, Vec3::Z * reach + dir * rim));
            }
        }
        _ => {}
    }
    out
}

/// The open effect's selected emitter index and init shape, when the shape handles are on.
fn shown_shape(world: &World) -> Option<(usize, ShapeDef)> {
    let panel = world.get_resource::<VfxEditorPanel>()?;
    if !panel.ui.shape_handles_on {
        return None;
    }
    let doc = panel.doc()?;
    let emitter = panel.ui.selected;
    let shape = doc.state.def.emitters.get(emitter)?.init.shape.clone();
    Some((emitter, shape))
}

/// Whether `entity` can carry the shape: live, and not owned by the DCC feed.
fn carries(world: &World, entity: Entity) -> bool {
    world.get_entity(entity).is_ok() && world.get::<regia_scene::prelude::FeedOwned>(entity).is_none()
}

/// Whether the shape handles show on `entity`: an effect is open, the switch is on, the selected
/// emitter's shape has handles (a sphere, ring, box or cone), and the entity is live and not owned by the
/// DCC feed.
#[must_use]
pub fn handles_show(world: &World, entity: Entity) -> bool {
    carries(world, entity) && shown_shape(world).is_some_and(|(_, shape)| !local_points(&shape).is_empty())
}

/// A handle drag in progress.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ActiveDrag {
    entity: Entity,
    emitter: usize,
    kind: ShapeHandleKind,
    changed: bool,
}

/// The drag in progress (a resource of the edit world).
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct ShapeHandleDrag {
    drag: Option<ActiveDrag>,
}

impl ShapeHandleDrag {
    /// Whether a drag is in progress.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

fn active(world: &World) -> Option<ActiveDrag> {
    world.get_resource::<ShapeHandleDrag>().and_then(|d| d.drag)
}

fn seal(world: &mut World) {
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .seal();
}

/// Starts a drag of `kind` on `entity`: seals the undo stack, so the drag does not merge into an
/// earlier edit of the same parameter. `false` when the handles do not show there.
pub fn begin_drag(world: &mut World, entity: Entity, kind: ShapeHandleKind) -> bool {
    if !handles_show(world, entity) {
        return false;
    }
    let Some((emitter, _)) = shown_shape(world) else {
        return false;
    };
    seal(world);
    world.get_resource_or_insert_with(ShapeHandleDrag::default).drag = Some(ActiveDrag {
        entity,
        emitter,
        kind,
        changed: false,
    });
    true
}

/// Moves the dragged handle to the world point `point`: sets the parameter on the open effect (the
/// frames of one drag coalesce into one undo step). Returns whether it changed.
pub fn update_drag(world: &mut World, point: Vec3) -> bool {
    let (Some(drag), Some((emitter, shape))) = (active(world), shown_shape(world)) else {
        return false;
    };
    if emitter != drag.emitter {
        return false;
    }
    let object = world_affine(world, drag.entity);
    let Some(value) = resized(&shape, object, drag.kind, point) else {
        return false;
    };
    let change = VfxChange::SetParam(
        emitter,
        ModuleKind::Init,
        drag.kind.param().to_owned(),
        ParamValue::Num(value),
    );
    // A refused value (the validator's) leaves the effect as it was; the drag goes on.
    let changed = edit_effect(world, &change).unwrap_or(false);
    if changed
        && let Some(mut state) = world.get_resource_mut::<ShapeHandleDrag>()
        && let Some(drag) = state.drag.as_mut()
    {
        drag.changed = true;
    }
    changed
}

/// Ends the drag and seals the undo stack, so the next edit is a step of its own. Returns whether
/// the drag changed the effect (pushed its one undo step).
pub fn end_drag(world: &mut World) -> bool {
    let Some(drag) = world
        .get_resource_mut::<ShapeHandleDrag>()
        .and_then(|mut d| d.drag.take())
    else {
        return false;
    };
    seal(world);
    drag.changed
}

/// Draws the open effect's emission shape at the primary selection over `rect` (viewport pane
/// `pane`) and runs its handle drags. Returns whether the handles own the pointer this frame (one is
/// hovered or dragged), so the viewport does not also box-select or pick.
pub fn viewport_input(
    ui: &mut egui::Ui,
    world: &mut World,
    view: &ViewCamera,
    rect: egui::Rect,
    pane: usize,
) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "vfx_shape_handles").entered();
    let primary = world.get_resource::<Selection>().and_then(Selection::primary);
    // The handles went away under a drag (the selection, the switch, the emitter or the open effect
    // changed): what the drag set stays one undo step.
    if let Some(drag) = active(world)
        && (Some(drag.entity) != primary
            || !handles_show(world, drag.entity)
            || shown_shape(world).map(|(e, _)| e) != Some(drag.emitter))
    {
        end_drag(world);
    }
    let Some(entity) = primary else {
        return false;
    };
    let Some((_, shape)) = shown_shape(world) else {
        return false;
    };
    if !carries(world, entity) {
        return false;
    }
    let object = world_affine(world, entity);
    let size = regia_core::math::Vec2::new(rect.width(), rect.height());
    let color = crate::theme::tokens(world).overlay.bounds;
    let to_screen = |p: Vec3| {
        view.project(object.transform_point3(p), size)
            .map(|s| egui::pos2(rect.min.x + s.x, rect.min.y + s.y))
    };
    {
        let painter = ui.painter_at(rect);
        for (a, b) in wire_segments(&shape) {
            if let (Some(a), Some(b)) = (to_screen(a), to_screen(b)) {
                painter.line_segment([a, b], egui::Stroke::new(1.5, color));
            }
        }
        if let ShapeDef::MeshSurface { mesh } | ShapeDef::SkinnedMesh { mesh, .. } = &shape
            && let Some(at) = to_screen(Vec3::ZERO)
        {
            painter.text(
                at,
                egui::Align2::CENTER_BOTTOM,
                crate::tr!(
                    "ed-vfx-shape-handles-mesh",
                    "mesh: { $mesh }",
                    mesh = mesh.as_str()
                ),
                egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                color,
            );
        }
    }
    if !handles_show(world, entity) {
        return false;
    }
    let grips = handles_for(&shape, object);
    let shapes: Vec<Handle> = grips.iter().map(|g| g.handle).collect();
    let id = ui.id().with(("vfx-shape-handles", entity.to_bits(), pane));
    let Some(event) = crate::handles::handles(ui, view, rect, id, &shapes, &SnapSet::empty()) else {
        return false;
    };
    match event.phase {
        DragPhase::Hover => {}
        DragPhase::Begin => {
            if let Some(grip) = grips.get(event.handle) {
                begin_drag(world, entity, grip.kind);
            }
        }
        DragPhase::Drag | DragPhase::End => {
            update_drag(world, event.position);
            if event.phase == DragPhase::End {
                end_drag(world);
            }
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    err(code, message).rpc(HINT)
}

/// The entity the handles show on, from `entity`.
fn shown_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    if world
        .get_resource::<VfxEditorPanel>()
        .and_then(VfxEditorPanel::doc)
        .is_none()
    {
        return Err(refused(
            "no_effect",
            "no effect is open; call editor.vfx_open first",
        ));
    }
    if !handles_show(world, entity) {
        return Err(refused(
            "shape_handles_not_shown",
            "the shape handles do not show on this entity: the switch is off (pass enabled: true), the \
             selected emitter's shape is a point or a mesh, or the DCC feed owns the entity",
        ));
    }
    Ok(entity)
}

/// `editor.vfx_shape_handles`.
fn shape_handles_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(on) = params.get("enabled") {
        let on = on
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`enabled` must be boolean"))?;
        world
            .get_resource_or_insert_with(VfxEditorPanel::default)
            .ui
            .shape_handles_on = on;
    }
    let panel = world.get_resource::<VfxEditorPanel>();
    let doc = panel.and_then(VfxEditorPanel::doc);
    let selected = panel.map_or(0, |p| p.ui.selected);
    let emitter = doc.and_then(|d| d.state.def.emitters.get(selected));
    let mut out = json!({
        "enabled": panel.is_some_and(|p| p.ui.shape_handles_on),
        "open": doc.is_some(),
        "emitter": emitter.map(|e| e.name.clone()),
        "shape": emitter.map(|e| shape_name(&e.init.shape)),
    });
    if params.get("entity").is_none() {
        return Ok(out);
    }
    let entity = shown_entity(world, params)?;
    let Some((_, shape)) = shown_shape(world) else {
        return Err(refused(
            "no_effect",
            "no effect is open; call editor.vfx_open first",
        ));
    };
    let handles: Vec<Value> = handles_for(&shape, world_affine(world, entity))
        .iter()
        .map(|grip| json!({ "name": grip.kind.param(), "position": grip.handle.anchor().to_array() }))
        .collect();
    out["entity"] = json!(entity.to_bits());
    out["handles"] = json!(handles);
    Ok(out)
}

fn shape_name(shape: &ShapeDef) -> &'static str {
    match shape {
        ShapeDef::Point => "point",
        ShapeDef::Sphere { .. } => "sphere",
        ShapeDef::Box { .. } => "box",
        ShapeDef::Cone { .. } => "cone",
        ShapeDef::Ring { .. } => "ring",
        ShapeDef::MeshSurface { .. } => "mesh_surface",
        ShapeDef::SkinnedMesh { .. } => "skinned_mesh",
    }
}

/// `editor.vfx_shape_handle_drag`.
fn shape_handle_drag_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = shown_entity(world, params)?;
    let name = params.get("handle").and_then(Value::as_str).ok_or_else(|| {
        RpcError::invalid_params("`handle` (a name from editor.vfx_shape_handles) is required")
    })?;
    let Some((_, shape)) = shown_shape(world) else {
        return Err(refused(
            "no_effect",
            "no effect is open; call editor.vfx_open first",
        ));
    };
    let object = world_affine(world, entity);
    let grip = ShapeHandleKind::parse(name)
        .and_then(|kind| handles_for(&shape, object).into_iter().find(|g| g.kind == kind))
        .ok_or_else(|| {
            refused(
                "shape_handle_unknown",
                format!("the selected emitter's shape has no handle {name:?}"),
            )
        })?;
    let to = crate::handles::vec3_param(params, "to")?;
    if !to.is_finite() {
        return Err(RpcError::invalid_params("`to` must be finite"));
    }
    let steps = match params.get("steps") {
        None | Some(Value::Null) => 4,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`steps` must be a non-negative integer"))?
            .clamp(1, 240),
    };
    let start = grip.handle.anchor();
    begin_drag(world, entity, grip.kind);
    for step in 1..=steps {
        update_drag(world, start.lerp(to, step as f32 / steps as f32));
    }
    let changed = end_drag(world);
    let mut out = crate::vfx_editor::agent::state_json(world);
    out["entity"] = json!(entity.to_bits());
    out["changed"] = json!(changed);
    Ok(out)
}

/// The shape handle agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.vfx_shape_handles",
                tool: "vfx_shape_handles",
                description: "Reads or sets the VFX editor's viewport shape-handle switch, and lists the handles of the \
                    selected emitter's emission shape (sphere radii, box extents, cone lengths and angle; world space) \
                    on an entity, drawn at its transform.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: false,
                        description: "The entity the shape is drawn at. Omitted: only the state.",
                    },
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: false,
                        description: "Turn the shape handles on or off (view state, not an edit; off by default).",
                    },
                ],
                result: "{ enabled, open, emitter, shape, entity?, handles?: [{ name, position }] }",
                mutating: true,
                permission: Permission::Assets,
            },
            shape_handles_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vfx_shape_handle_drag",
                tool: "vfx_shape_handle_drag",
                description: "Drags an emission-shape handle through the viewport's drag code to a world point: the \
                    point is taken into the entity's frame and projected on the handle's axis, and the init module's \
                    parameter follows. The whole drag is one undo step on the open effect.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "The entity the shape is drawn at.",
                    },
                    ParamSchema {
                        name: "handle",
                        kind: "string",
                        required: true,
                        description: "Handle name: radius_max, radius_min, half_x, half_y, half_z, length_max, \
                            length_min or angle.",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "array",
                        required: true,
                        description: "[x, y, z] world point the handle ends on.",
                    },
                    ParamSchema {
                        name: "steps",
                        kind: "number",
                        required: false,
                        description: "Intermediate positions of the drag (default 4, cap 240).",
                    },
                ],
                result: "editor.vfx_open's result plus { entity, changed }",
                mutating: true,
                permission: Permission::Assets,
            },
            shape_handle_drag_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests;
