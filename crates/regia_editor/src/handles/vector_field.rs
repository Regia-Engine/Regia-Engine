// SPDX-License-Identifier: MPL-2.0
//! Viewport handles for reflected `Vec3` fields marked `#[reflect(@VectorHandle)]` (GIZ-19,
//! ADR-14914).
//!
//! A gameplay component can mark a vector field (a target, an offset, a spawn point) with the
//! [`VectorHandle`](regia_ecs::attrs::VectorHandle) attribute. While the entity is the primary
//! selection the viewport draws a grab point at the field's value, read in the entity's local
//! space, with a guide line from the entity origin. Dragging the point moves it in the
//! camera-facing plane through it ([`Handle::Point`]); the world point is taken back into local
//! space and written to the field. The drag previews live and lands on release as one
//! [`SetProperty`] on the undo stack, so the edit is the same command the inspector issues.
//!
//! Only top-level struct fields of type `Vec3` are handled; other field types carrying the
//! attribute are skipped. Hidden and read-only fields are skipped too. At most
//! [`MAX_VECTOR_HANDLES`] handles are listed per entity, which bounds the per-frame work.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_ecs::attrs::EditorAttrs;
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent, ReflectRef, TypeInfo};
use regia_scene::prelude::FeedOwned;
use serde_json::{Value, json};

use super::{DragPhase, Handle, SnapSet};
use crate::command::{EditorCommand, SetProperty, UndoStack};
use crate::hierarchy_ops::world_affine;
use crate::overlays::OverlayShape;
use crate::selection::Selection;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// Handles listed per entity at most; further marked fields are left without a handle.
pub const MAX_VECTOR_HANDLES: usize = 64;

/// One marked vector field of an entity.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorHandleField {
    /// The component's full type path.
    pub component: String,
    /// The field name.
    pub field: String,
    /// The field's value, entity-local space.
    pub value: Vec3,
    /// Where the handle is drawn: the value through the entity's world transform.
    pub position: Vec3,
}

/// The in-progress viewport or agent drag of one vector field.
#[derive(Clone)]
struct ActiveVectorDrag {
    entity: Entity,
    component: String,
    field: String,
    start: Vec3,
    /// World space to entity-local space at the drag start.
    to_local: Affine3A,
}

/// The vector-field handle drag in progress, if any.
#[derive(Resource, Default)]
pub struct VectorHandleDrag {
    drag: Option<ActiveVectorDrag>,
}

impl VectorHandleDrag {
    /// Whether a vector-field handle drag is in progress.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// The marked `Vec3` fields of `entity`'s reflected components, in component then field order,
/// at most [`MAX_VECTOR_HANDLES`]. Empty when the entity does not exist or has none.
#[must_use]
pub fn vector_handle_fields(world: &World, entity: Entity) -> Vec<VectorHandleField> {
    let mut out = Vec::new();
    let Some(registry) = world.get_resource::<AppTypeRegistry>() else {
        return out;
    };
    let registry = registry.read();
    let Ok(entity_ref) = world.get_entity(entity) else {
        return out;
    };
    let Ok(infos) = world.inspect_entity(entity) else {
        return out;
    };
    let affine = world_affine(world, entity);
    for (_, info) in infos {
        let Some(registration) = info.type_id().and_then(|id| registry.get(id)) else {
            continue;
        };
        let TypeInfo::Struct(struct_info) = registration.type_info() else {
            continue;
        };
        let marked = struct_info
            .iter()
            .any(|field| field.is::<Vec3>() && handle_attrs(field.custom_attributes()));
        if !marked {
            continue;
        }
        let Some(value) = registration
            .data::<ReflectComponent>()
            .and_then(|data| data.reflect(entity_ref))
        else {
            continue;
        };
        let ReflectRef::Struct(fields) = value.reflect_ref() else {
            continue;
        };
        for field in struct_info.iter() {
            if !handle_attrs(field.custom_attributes()) {
                continue;
            }
            let Some(v) = fields
                .field(field.name())
                .and_then(|value| value.try_downcast_ref::<Vec3>())
                .copied()
            else {
                continue;
            };
            if out.len() == MAX_VECTOR_HANDLES {
                return out;
            }
            out.push(VectorHandleField {
                component: struct_info.type_path().to_owned(),
                field: field.name().to_owned(),
                value: v,
                position: affine.transform_point3(v),
            });
        }
    }
    out
}

fn handle_attrs(custom: &regia_ecs::reflect::attributes::CustomAttributes) -> bool {
    let attrs = EditorAttrs::from_custom(custom);
    attrs.vector_handle && !attrs.hidden && !attrs.read_only
}

/// The marked field `component.field` of `entity`. `component` is the full or short type path.
fn find_field(world: &World, entity: Entity, component: &str, field: &str) -> Option<VectorHandleField> {
    vector_handle_fields(world, entity).into_iter().find(|f| {
        f.field == field && (f.component == component || f.component.rsplit("::").next() == Some(component))
    })
}

/// Whether the viewport draws vector-field handles for `entity`: it exists, is not hidden or
/// feed-owned, and carries at least one marked `Vec3` field.
#[must_use]
pub fn handles_show(world: &World, entity: Entity) -> bool {
    world.get::<FeedOwned>(entity).is_none()
        && !crate::visibility::is_hidden(world, entity)
        && !vector_handle_fields(world, entity).is_empty()
}

/// Starts a drag of `entity`'s marked field `component.field`. Returns `false` when there is no
/// such marked `Vec3` field. A repeated begin for the same field (the second egui pass of a frame)
/// keeps the drag in progress. A drag of another field still in progress is ended first, so its
/// live edit becomes its own undo step instead of staying in the world untracked.
pub fn begin_drag(world: &mut World, entity: Entity, component: &str, field: &str) -> bool {
    let Some(found) = find_field(world, entity, component, field) else {
        return false;
    };
    let to_local = world_affine(world, entity).inverse();
    let open = world
        .get_resource::<VectorHandleDrag>()
        .and_then(|state| state.drag.as_ref())
        .map(|d| d.entity == entity && d.component == found.component && d.field == found.field);
    match open {
        Some(true) => return true,
        Some(false) => {
            end_drag(world);
        }
        None => {}
    }
    let mut state = world.get_resource_or_insert_with(VectorHandleDrag::default);
    state.drag = Some(ActiveVectorDrag {
        entity,
        component: found.component,
        field: found.field,
        start: found.value,
        to_local,
    });
    true
}

fn read_value(world: &World, drag: &ActiveVectorDrag) -> Option<Vec3> {
    crate::command::read_property(world, drag.entity, &drag.component, &drag.field)
        .ok()
        .and_then(|value| value.try_downcast_ref::<Vec3>().copied())
}

fn write_value(world: &mut World, drag: &ActiveVectorDrag, value: Vec3) {
    let mut command = property_command(drag, value);
    command.apply_or_unwind(world);
}

fn property_command(drag: &ActiveVectorDrag, new: Vec3) -> SetProperty {
    SetProperty {
        entity: drag.entity.to_bits(),
        component: drag.component.clone(),
        path: drag.field.clone(),
        old: Box::new(drag.start),
        new: Box::new(new),
        coalesce: false,
    }
}

/// Moves the dragged handle to the world point `point`, writing the field live without an undo
/// entry. Returns whether the field changed.
pub fn update_drag(world: &mut World, point: Vec3) -> bool {
    let Some(drag) = world
        .get_resource::<VectorHandleDrag>()
        .and_then(|state| state.drag.clone())
    else {
        return false;
    };
    let local = drag.to_local.transform_point3(point);
    if !local.is_finite() || read_value(world, &drag) == Some(local) {
        return false;
    }
    write_value(world, &drag, local);
    true
}

/// Ends the drag. When the field moved, pushes one [`SetProperty`] (start value to final value)
/// as its own undo step and returns `true`.
pub fn end_drag(world: &mut World) -> bool {
    let Some(drag) = world
        .get_resource_mut::<VectorHandleDrag>()
        .and_then(|mut state| state.drag.take())
    else {
        return false;
    };
    let Some(end) = read_value(world, &drag) else {
        return false;
    };
    if end == drag.start {
        return false;
    }
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.seal();
    stack.push(Box::new(property_command(&drag, end)));
    stack.seal();
    true
}

/// Draws the primary selection's vector-field handles over `rect` and drives their drags. Returns
/// whether the handles own the pointer this frame.
pub fn viewport_input(
    ui: &mut egui::Ui,
    world: &mut World,
    view: &ViewCamera,
    rect: egui::Rect,
    pane: usize,
) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "vector_handles").entered();
    let primary = world.get_resource::<Selection>().and_then(Selection::primary);
    let dragged = world
        .get_resource::<VectorHandleDrag>()
        .and_then(|state| state.drag.as_ref().map(|d| d.entity));
    if dragged.is_some_and(|e| Some(e) != primary || !handles_show(world, e)) {
        end_drag(world);
    }
    let Some(entity) = primary else {
        return false;
    };
    if world.get::<FeedOwned>(entity).is_some() || crate::visibility::is_hidden(world, entity) {
        return false;
    }
    let fields = vector_handle_fields(world, entity);
    if fields.is_empty() {
        return false;
    }
    let origin = Vec3::from(world_affine(world, entity).translation);
    let guide = crate::theme::tokens(world).overlay.gizmo_ring.gamma_multiply(0.6);
    let size = Vec2::new(rect.width(), rect.height());
    let to_screen = |p: Vec3| {
        view.project(p, size)
            .map(|px| egui::pos2(rect.min.x + px.x, rect.min.y + px.y))
    };
    let painter = ui.painter_at(rect);
    for field in &fields {
        if let (Some(a), Some(b)) = (to_screen(origin), to_screen(field.position)) {
            painter.line_segment([a, b], egui::Stroke::new(1.0, guide));
        }
    }
    let shapes: Vec<Handle> = fields.iter().map(|f| Handle::Point { pos: f.position }).collect();
    let id = ui.id().with(("vector-handles", entity.to_bits(), pane));
    let Some(event) = super::handles(ui, view, rect, id, &shapes, &SnapSet::empty()) else {
        return false;
    };
    let Some(field) = fields.get(event.handle) else {
        return false;
    };
    if let Some(at) = to_screen(event.position) {
        let font = egui::TextStyle::Small.resolve(ui.style());
        let color = ui.visuals().strong_text_color();
        painter.text(
            at + egui::vec2(8.0, -8.0),
            egui::Align2::LEFT_BOTTOM,
            &field.field,
            font,
            color,
        );
    }
    match event.phase {
        DragPhase::Hover => {}
        DragPhase::Begin => {
            begin_drag(world, entity, &field.component, &field.field);
        }
        DragPhase::Drag => {
            update_drag(world, event.position);
        }
        DragPhase::End => {
            update_drag(world, event.position);
            end_drag(world);
        }
    }
    true
}

/// The primary selection's vector-field guide lines and grab points as overlay shapes for
/// viewport captures (`overlays::paint_capture_overlays_for`). Empty when no handle draws.
#[must_use]
pub fn grip_shapes(world: &World, view: &ViewCamera, size: Vec2) -> Vec<OverlayShape> {
    let mut out = Vec::new();
    let Some(entity) = world.get_resource::<Selection>().and_then(Selection::primary) else {
        return out;
    };
    if world.get::<FeedOwned>(entity).is_some() || crate::visibility::is_hidden(world, entity) {
        return out;
    }
    let fields = vector_handle_fields(world, entity);
    if fields.is_empty() {
        return out;
    }
    let ring = crate::theme::tokens(world).overlay.gizmo_ring;
    let origin = Vec3::from(world_affine(world, entity).translation);
    for field in &fields {
        crate::overlays::push_line(
            &mut out,
            view,
            size,
            origin,
            field.position,
            ring.gamma_multiply(0.6),
        );
        if let Some(center) = view.project(field.position, size) {
            for radius in [1.0, 2.0, 3.0, 4.0, 5.0] {
                out.push(OverlayShape::Circle {
                    center,
                    radius,
                    color: ring,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn field_json(f: &VectorHandleField) -> Value {
    json!({
        "component": f.component,
        "field": f.field,
        "value": f.value.to_array(),
        "position": f.position.to_array(),
    })
}

/// `editor.vector_handles`.
fn vector_handles_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let fields = vector_handle_fields(world, entity);
    let shown = !fields.is_empty()
        && world.get::<FeedOwned>(entity).is_none()
        && !crate::visibility::is_hidden(world, entity);
    Ok(json!({
        "entity": entity.to_bits(),
        "shown": shown,
        "handles": fields.iter().map(field_json).collect::<Vec<_>>(),
    }))
}

/// `editor.vector_handle_drag`.
fn vector_handle_drag_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let component = params
        .get("component")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`component` (type name) is required"))?;
    let field = params
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`field` (field name) is required"))?;
    if world.get::<FeedOwned>(entity).is_some() {
        return Err(refused(
            "vector_handle_feed_owned",
            "the DCC feed owns this entity",
            "edit it in the DCC tool",
        ));
    }
    let Some(found) = find_field(world, entity, component, field) else {
        return Err(refused(
            "vector_handle_missing",
            format!("{component}.{field} is not a Vec3 field marked for a viewport handle"),
            "list the entity's handles with editor.vector_handles",
        ));
    };
    let to = super::vec3_param(params, "to")?;
    if !to.is_finite() {
        return Err(RpcError::invalid_params("`to` must be finite"));
    }
    let steps = params
        .get("steps")
        .and_then(Value::as_u64)
        .map_or(4, |s| s.clamp(1, 240)) as u32;

    begin_drag(world, entity, &found.component, &found.field);
    for step in 1..=steps {
        update_drag(world, found.position.lerp(to, step as f32 / steps as f32));
    }
    let changed = end_drag(world);
    let after = find_field(world, entity, &found.component, &found.field).unwrap_or(found);
    Ok(json!({
        "entity": entity.to_bits(),
        "component": after.component,
        "field": after.field,
        "changed": changed,
        "value": after.value.to_array(),
        "position": after.position.to_array(),
    }))
}

/// The agent methods of vector-field handles: `editor.vector_handles` and
/// `editor.vector_handle_drag`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    const P_ENTITY: ParamSchema = ParamSchema {
        name: "entity",
        kind: "number",
        required: true,
        description: "Entity id.",
    };
    vec![
        (
            MethodSchema {
                name: "editor.vector_handles",
                tool: "vector_handles",
                description: "The viewport handles of an entity's Vec3 fields marked with the \
                    VectorHandle attribute: component type path, field name, the value (entity-local \
                    space) and the handle's world position. `shown` is false when no handle draws \
                    (no marked field, hidden or feed-owned).",
                params: &[P_ENTITY],
                result: "{ entity, shown, handles: [{ component, field, value, position }] }",
                mutating: false,
                permission: Permission::Read,
            },
            vector_handles_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.vector_handle_drag",
                tool: "vector_handle_drag",
                description: "Drags a vector-field handle to the world point `to` in `steps` pointer \
                    moves, as the viewport does: the field takes the point in entity-local space and \
                    the whole drag is one SetProperty undo step. Refuses vector_handle_missing (not a \
                    marked Vec3 field) and vector_handle_feed_owned.",
                params: &[
                    P_ENTITY,
                    ParamSchema {
                        name: "component",
                        kind: "string",
                        required: true,
                        description: "Component type name, short or full path.",
                    },
                    ParamSchema {
                        name: "field",
                        kind: "string",
                        required: true,
                        description: "The marked Vec3 field.",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "array",
                        required: true,
                        description: "World-space target point [x, y, z].",
                    },
                    ParamSchema {
                        name: "steps",
                        kind: "number",
                        required: false,
                        description: "Pointer moves along the way, 1-240. Default 4.",
                    },
                ],
                result: "{ entity, component, field, changed, value, position }",
                mutating: true,
                permission: Permission::EditScene,
            },
            vector_handle_drag_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_without_begin_is_inert() {
        let mut world = World::new();
        assert!(!update_drag(&mut world, Vec3::ONE));
        assert!(!end_drag(&mut world));
    }

    #[test]
    fn missing_entity_has_no_fields() {
        let mut world = World::new();
        world.init_resource::<AppTypeRegistry>();
        let entity = world.spawn_empty().id();
        assert!(world.despawn(entity));
        assert!(vector_handle_fields(&world, entity).is_empty());
        assert!(!begin_drag(&mut world, entity, "Any", "field"));
    }
}
