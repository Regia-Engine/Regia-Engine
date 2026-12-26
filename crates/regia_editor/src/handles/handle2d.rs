// SPDX-License-Identifier: MPL-2.0
//! 2D handles for the 2D scene view (`docs/specs/86-2d-toolkit.md` § 17.4, ADR-15329).
//!
//! A handle kind (`Handle2dKind`) lists the handles an entity shows (each a point in world
//! units with an id such as `rect_right`) and applies a drag of one of them by a world-space
//! delta as one undo step. Kinds live in the `Handle2dRegistry` resource; tools register
//! more kinds (light radii, occluder points, collider edges) without touching the view.
//! `editor.handle2d_drag` drives any registered kind.
//!
//! The built-in `rect` kind resizes `Sprite::size` from an edge or corner (`rect_resize`):
//! the opposite edge stays where it is (the sprite's anchor fraction is kept, so the entity
//! moves by the part of the growth the anchor carries), and a 9-slice sprite cannot shrink
//! below its borders.

use regia_2d::{Sprite, SpriteAssets};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, UndoStack};
use crate::viewport_agent::Handler;

/// One handle an entity shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Handle2d {
    /// Handle id within its kind (`rect_left`, `rect_top_right`, …).
    pub id: String,
    /// World position.
    pub at: Vec2,
}

/// Lists an entity's handles of one kind (empty when the kind does not apply).
pub type Handle2dList = fn(&World, Entity) -> Vec<Handle2d>;
/// Applies a drag of handle `id` on an entity by a world delta, as one undo step; returns the
/// kind's result fields.
pub type Handle2dDrag = fn(&mut World, Entity, &str, Vec2) -> Result<Value, RpcError>;

/// A registered handle kind.
#[derive(Debug, Clone, Copy)]
pub struct Handle2dKind {
    /// Kind name (`rect`).
    pub name: &'static str,
    /// What the handles edit, for the method's discovery text.
    pub description: &'static str,
    /// The handles an entity shows.
    pub list: Handle2dList,
    /// The drag.
    pub drag: Handle2dDrag,
}

/// The registered 2D handle kinds.
#[derive(Resource, Debug, Clone)]
pub struct Handle2dRegistry {
    kinds: Vec<Handle2dKind>,
}

impl Default for Handle2dRegistry {
    fn default() -> Self {
        Self {
            kinds: vec![RECT_KIND],
        }
    }
}

impl Handle2dRegistry {
    /// Adds `kind`, replacing a kind of the same name.
    pub fn register(&mut self, kind: Handle2dKind) {
        self.kinds.retain(|k| k.name != kind.name);
        self.kinds.push(kind);
    }

    /// The kind called `name`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Handle2dKind> {
        self.kinds.iter().find(|k| k.name == name)
    }

    /// Every kind, in registration order.
    #[must_use]
    pub fn kinds(&self) -> &[Handle2dKind] {
        &self.kinds
    }

    /// Every handle `entity` shows, with its kind name.
    #[must_use]
    pub fn handles(&self, world: &World, entity: Entity) -> Vec<(&'static str, Handle2d)> {
        self.kinds
            .iter()
            .flat_map(|k| (k.list)(world, entity).into_iter().map(move |h| (k.name, h)))
            .collect()
    }
}

/// Which sides of a rectangle a handle moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectEdge {
    /// −1 moves the left edge, +1 the right edge, 0 neither.
    pub x: i8,
    /// −1 moves the bottom edge, +1 the top edge, 0 neither.
    pub y: i8,
}

/// The eight rect handles: id and sides.
pub const RECT_HANDLES: [(&str, RectEdge); 8] = [
    ("rect_left", RectEdge { x: -1, y: 0 }),
    ("rect_right", RectEdge { x: 1, y: 0 }),
    ("rect_bottom", RectEdge { x: 0, y: -1 }),
    ("rect_top", RectEdge { x: 0, y: 1 }),
    ("rect_bottom_left", RectEdge { x: -1, y: -1 }),
    ("rect_bottom_right", RectEdge { x: 1, y: -1 }),
    ("rect_top_left", RectEdge { x: -1, y: 1 }),
    ("rect_top_right", RectEdge { x: 1, y: 1 }),
];

/// Resizes a `size` box whose origin sits at fraction `anchor` of it by moving the `edge` sides
/// by `delta` (local units), keeping the opposite sides fixed and the size at least `min_size`.
/// Returns the new size and the local offset the origin moves by.
#[must_use]
pub fn rect_resize(size: Vec2, anchor: Vec2, edge: RectEdge, delta: Vec2, min_size: Vec2) -> (Vec2, Vec2) {
    let axis = |len: f32, frac: f32, side: i8, d: f32, min: f32| -> (f32, f32) {
        match side {
            1 => {
                let new = (len + d).max(min);
                (new, frac * (new - len))
            }
            -1 => {
                let new = (len - d).max(min);
                (new, -(1.0 - frac) * (new - len))
            }
            _ => (len, 0.0),
        }
    };
    let (w, ox) = axis(size.x, anchor.x, edge.x, delta.x, min_size.x);
    let (h, oy) = axis(size.y, anchor.y, edge.y, delta.y, min_size.y);
    (Vec2::new(w, h), Vec2::new(ox, oy))
}

/// The sprite's drawn size, anchor fraction and smallest size (its 9-slice borders, else one
/// hundredth of a unit).
fn sprite_box(world: &World, entity: Entity) -> Option<(Sprite, Vec2, Vec2, Vec2)> {
    let sprite = world.get::<Sprite>(entity)?.clone();
    let atlas = world
        .get_resource::<SpriteAssets>()?
        .atlas(&sprite.atlas)?
        .clone();
    let (_, _, base, size) = crate::mode2d::scene_view::sprite_quads(&atlas, &sprite)?;
    let anchor = if size.x != 0.0 && size.y != 0.0 {
        -base / size
    } else {
        Vec2::splat(0.5)
    };
    let nine = match &sprite.source {
        regia_2d::SpriteSource::Named(name) => atlas.atlas.sprite(name).and_then(|s| s.nine_slice),
        regia_2d::SpriteSource::Rect { .. } => None,
    };
    let min = nine.map_or(Vec2::splat(0.01), |n| {
        Vec2::new((n.left + n.right) as f32, (n.top + n.bottom) as f32).max(Vec2::splat(0.01))
    });
    Some((sprite, size, anchor, min))
}

fn rect_list(world: &World, entity: Entity) -> Vec<Handle2d> {
    let Some((_, size, anchor, _)) = sprite_box(world, entity) else {
        return Vec::new();
    };
    let affine = world
        .get::<regia_scene::GlobalTransform>(entity)
        .map(|g| g.0)
        .or_else(|| {
            world.get::<Transform>(entity).map(|t| {
                regia_core::math::Affine3A::from_scale_rotation_translation(
                    t.scale,
                    t.rotation,
                    t.translation,
                )
            })
        })
        .unwrap_or_default();
    let min = -anchor * size;
    RECT_HANDLES
        .iter()
        .map(|(id, edge)| {
            let local = min + size * Vec2::new(f32::from(edge.x + 1) * 0.5, f32::from(edge.y + 1) * 0.5);
            let p = affine.transform_point3(Vec3::new(local.x, local.y, 0.0));
            Handle2d {
                id: (*id).to_owned(),
                at: Vec2::new(p.x, p.y),
            }
        })
        .collect()
}

/// Undo entry for a rect drag: the sprite size and the local translation before and after.
struct SetSpriteRect {
    entity: Entity,
    before: (Option<[f32; 2]>, Vec3),
    after: (Option<[f32; 2]>, Vec3),
}

impl SetSpriteRect {
    fn put(world: &mut World, entity: Entity, (size, at): (Option<[f32; 2]>, Vec3)) {
        if let Some(mut sprite) = world.get_mut::<Sprite>(entity) {
            sprite.size = size;
        }
        if let Some(mut t) = world.get_mut::<Transform>(entity) {
            t.translation = at;
        }
    }
}

impl EditorCommand for SetSpriteRect {
    fn apply(&mut self, world: &mut World) {
        Self::put(world, self.entity, self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::put(world, self.entity, self.before);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(
            self.entity.to_bits(),
            Some("Sprite.size".into()),
        )]
    }

    fn description(&self) -> String {
        "Resize Sprite".into()
    }
}

fn rect_drag(world: &mut World, entity: Entity, id: &str, delta: Vec2) -> Result<Value, RpcError> {
    let edge = RECT_HANDLES
        .iter()
        .find(|(name, _)| *name == id)
        .map(|(_, e)| *e)
        .ok_or_else(|| {
            RpcError::invalid_params(format!("rect handle `{id}` (rect_left, rect_top_right, …)"))
        })?;
    let (sprite, size, anchor, min) = sprite_box(world, entity).ok_or_else(|| {
        RpcError::new(
            INVALID_PARAMS,
            "handle2d_not_applicable",
            "the entity has no drawable Sprite for the rect handles",
            "pick an entity with a Sprite whose atlas is loaded",
        )
    })?;
    let local = world.get::<Transform>(entity).copied().unwrap_or_default();
    // The world delta in the sprite's own axes and scale.
    let world_affine = crate::viewport_ops::parent_affine(world, entity)
        * regia_core::math::Affine3A::from_scale_rotation_translation(
            local.scale,
            local.rotation,
            local.translation,
        );
    let d = world_affine
        .inverse()
        .transform_vector3(Vec3::new(delta.x, delta.y, 0.0));
    let (new_size, offset) = rect_resize(size, anchor, edge, Vec2::new(d.x, d.y), min);
    let moved = local.rotation * (local.scale * Vec3::new(offset.x, offset.y, 0.0));
    let before = (sprite.size, local.translation);
    let after = (Some([new_size.x, new_size.y]), local.translation + moved);
    let mut command = SetSpriteRect {
        entity,
        before,
        after,
    };
    command.apply(world);
    world
        .get_resource_or_insert_with(UndoStack::default)
        .push(Box::new(command));
    Ok(json!({
        "size": [new_size.x, new_size.y],
        "translation": (local.translation + moved).to_array(),
    }))
}

/// The built-in rect kind: resize `Sprite::size` from edges and corners.
pub const RECT_KIND: Handle2dKind = Handle2dKind {
    name: "rect",
    description: "Sprite size from an edge or corner (rect_left, rect_right, rect_top, rect_bottom and the four corners); the opposite side stays put, 9-slice borders are the minimum.",
    list: rect_list,
    drag: rect_drag,
};

fn entity_of(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let bits = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`entity` (an entity id) is required"))?;
    let entity = Entity::try_from_bits(bits)
        .ok_or_else(|| RpcError::invalid_params("`entity` is not an entity id"))?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::new(
            regia_agent::protocol::NOT_FOUND,
            "entity_not_found",
            format!("entity {bits} does not exist"),
            "list entities with world.query",
        ));
    }
    Ok(entity)
}

/// `editor.handle2d_list`.
fn handle2d_list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_of(world, params)?;
    let registry = world
        .get_resource_or_insert_with(Handle2dRegistry::default)
        .clone();
    let handles: Vec<Value> = registry
        .handles(world, entity)
        .into_iter()
        .map(|(kind, h)| json!({ "kind": kind, "id": h.id, "at": [h.at.x, h.at.y] }))
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "kinds": registry.kinds().iter().map(|k| k.name).collect::<Vec<_>>(),
        "handles": handles,
    }))
}

/// `editor.handle2d_drag`.
fn handle2d_drag(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !crate::mode2d::scene_view::is_active(world) {
        return Err(crate::mode2d::scene_view::not_2d_view("editor.handle2d_drag"));
    }
    let entity = entity_of(world, params)?;
    let kind_name = params
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`kind` is required"))?;
    let handle = params
        .get("handle")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`handle` is required"))?;
    let delta = match params.get("delta").and_then(Value::as_array).map(Vec::as_slice) {
        Some([x, y]) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Vec2::new(x as f32, y as f32),
            _ => return Err(RpcError::invalid_params("`delta` is [x, y] world units")),
        },
        Some([_, _, _]) => return Err(crate::mode2d::scene_view::axis_locked("delta")),
        _ => return Err(RpcError::invalid_params("`delta` is [x, y] world units")),
    };
    let kind = *world
        .get_resource_or_insert_with(Handle2dRegistry::default)
        .get(kind_name)
        .ok_or_else(|| {
            RpcError::new(
                INVALID_PARAMS,
                "handle2d_unknown_kind",
                format!("no 2D handle kind `{kind_name}`"),
                "list the kinds with editor.handle2d_list",
            )
        })?;
    let mut out = (kind.drag)(world, entity, handle, delta)?;
    out["entity"] = json!(entity.to_bits());
    out["kind"] = json!(kind.name);
    out["handle"] = json!(handle);
    Ok(out)
}

/// The 2D handle methods.
pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.handle2d_list",
                tool: "handle2d_list",
                description: "The 2D handles an entity shows in the 2D scene view, by kind (rect: the sprite's \
                    edges and corners), with their world positions.",
                params: &[ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: true,
                    description: "Entity id.",
                }],
                result: "{ entity, kinds, handles: [{ kind, id, at: [x, y] }] }",
                mutating: false,
                permission: Permission::Read,
            },
            handle2d_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.handle2d_drag",
                tool: "handle2d_drag",
                description: "Drags one 2D handle by a world delta as one undo step. rect handles resize \
                    Sprite::size with the opposite side fixed (9-slice borders are the minimum). Needs the 2D \
                    view (mode2d_not_2d_view); a Z component is mode2d_axis_locked.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: true,
                        description: "Entity id.",
                    },
                    ParamSchema {
                        name: "kind",
                        kind: "string",
                        required: true,
                        description: "Handle kind (rect).",
                    },
                    ParamSchema {
                        name: "handle",
                        kind: "string",
                        required: true,
                        description: "Handle id from editor.handle2d_list (rect_right, rect_top_left, …).",
                    },
                    ParamSchema {
                        name: "delta",
                        kind: "array",
                        required: true,
                        description: "[x, y] world units the handle moves.",
                    },
                ],
                result: "{ entity, kind, handle, size, translation }",
                mutating: true,
                permission: Permission::EditScene,
            },
            handle2d_drag as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_right_edge_drag_keeps_the_left_edge() {
        let (size, offset) = rect_resize(
            Vec2::new(4.0, 2.0),
            Vec2::splat(0.5),
            RectEdge { x: 1, y: 0 },
            Vec2::new(2.0, 9.0),
            Vec2::ZERO,
        );
        assert_eq!(size, Vec2::new(6.0, 2.0));
        assert_eq!(offset, Vec2::new(1.0, 0.0));
        // Left edge before: 0 - 0.5 * 4 = -2; after: 1 - 0.5 * 6 = -2.
        assert_eq!(offset.x - 0.5 * size.x, -2.0);
    }

    #[test]
    fn a_bottom_left_corner_drag_keeps_the_top_right_corner() {
        let anchor = Vec2::new(0.0, 0.0);
        let (size, offset) = rect_resize(
            Vec2::new(4.0, 4.0),
            anchor,
            RectEdge { x: -1, y: -1 },
            Vec2::new(-1.0, -2.0),
            Vec2::ZERO,
        );
        assert_eq!(size, Vec2::new(5.0, 6.0));
        // Top-right before: (4, 4); after: offset + (1 - anchor) * size.
        assert_eq!(offset + size, Vec2::new(4.0, 4.0));
    }

    #[test]
    fn the_size_stops_at_the_minimum() {
        let (size, offset) = rect_resize(
            Vec2::new(10.0, 10.0),
            Vec2::splat(0.5),
            RectEdge { x: 1, y: 1 },
            Vec2::new(-20.0, -20.0),
            Vec2::new(6.0, 4.0),
        );
        assert_eq!(size, Vec2::new(6.0, 4.0));
        assert_eq!(offset, Vec2::new(-2.0, -3.0));
    }

    #[test]
    fn the_registry_replaces_a_kind_by_name() {
        let mut registry = Handle2dRegistry::default();
        assert!(registry.get("rect").is_some());
        let mut custom = RECT_KIND;
        custom.description = "custom";
        registry.register(custom);
        assert_eq!(registry.kinds().len(), 1);
        assert_eq!(registry.get("rect").map(|k| k.description), Some("custom"));
    }
}
