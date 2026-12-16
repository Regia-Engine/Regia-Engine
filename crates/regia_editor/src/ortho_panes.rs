// SPDX-License-Identifier: MPL-2.0
//! Orthographic panes: the clip range fitted to the level or the selection, grab panning, and
//! linked panes (ADR-14910).
//!
//! **Depth fit.** An orthographic pane is a telephoto ([`crate::views`]) whose default clip range
//! is a ±[`ORTHO_DEPTH`] slab around its target. [`pane_view`] widens it to the box the
//! `camera.ortho_depth` preference names: the whole level (every drawn mesh and every placed
//! entity) or the selection (the level when nothing is selected). The level box is cached and
//! measured again only when the undo history or the entity count changes, so an idle frame does
//! not walk the level; a mesh's own box is measured once per shared mesh.
//!
//! **Grab pan.** [`grab_pan`] moves an orthographic camera so the world point under the pointer
//! where the drag started is under the pointer where it is now, at any zoom.
//!
//! **Linked panes.** With `camera.link_ortho` on, panning or zooming one orthographic pane copies
//! its zoom, and its center along every screen axis two panes share, into the others
//! ([`link_panes`]): a top and a front pane keep the same X under the same column, a front and a
//! side pane the same height on the same row.
//!
//! Agent surface: `editor.ortho_panes`. None of this is a document edit: the panes' cameras and
//! the options are view state and stay off the undo stack.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::ecs::world::WorldId;
use regia_ecs::prelude::*;
use regia_render::{CpuMesh, MeshRenderer};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;
use crate::views::{ORTHO_DEPTH, ViewCamera, ViewKind, ViewportLayout};

// ---------------------------------------------------------------------------------------------
// Depth fit
// ---------------------------------------------------------------------------------------------

/// What an orthographic pane's clip range holds besides the default slab
/// (the `camera.ortho_depth` preference).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrthoDepthFit {
    /// The whole level: every drawn mesh and every placed entity.
    #[default]
    Level,
    /// The selection's bounds (the level when nothing is selected).
    Selection,
}

/// The `camera.ortho_depth` preference's choices ([`OrthoDepthFit::name`]).
pub const ORTHO_DEPTH_FIT_NAMES: &[&str] = &["level", "selection"];

impl OrthoDepthFit {
    /// Stable name (preference value, agent protocol).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Level => "level",
            Self::Selection => "selection",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "level" => Some(Self::Level),
            "selection" => Some(Self::Selection),
            _ => None,
        }
    }
}

type BoundsKey = (WorldId, Option<u64>, u32);
type MeshBounds = Option<(Vec3, Vec3)>;
type MeshBoundsCache = HashMap<usize, (Weak<CpuMesh>, MeshBounds)>;

#[derive(Default)]
struct BoundsState {
    key: Option<BoundsKey>,
    bounds: Option<(Vec3, Vec3)>,
    /// Model-space boxes of shared meshes, by `Arc` address; the weak handle tells a reused
    /// address from the mesh that was measured.
    meshes: MeshBoundsCache,
}

/// The cached level box [`level_bounds`] reads ([`ensure_cache`] inserts it in each world a pane
/// draws; without it the box is measured on every call).
#[derive(Resource, Default)]
pub struct LevelBoundsCache(Mutex<BoundsState>);

/// Inserts the [`LevelBoundsCache`] into `world` when it is missing, so the orthographic panes of
/// the edit world and of a play world measure the level box once per change instead of per frame.
pub fn ensure_cache(world: &mut World) {
    if !world.contains_resource::<LevelBoundsCache>() {
        world.init_resource::<LevelBoundsCache>();
    }
}

fn mesh_box(mesh: &CpuMesh) -> Option<(Vec3, Vec3)> {
    let mut lo = Vec3::splat(f32::MAX);
    let mut hi = Vec3::splat(f32::MIN);
    let mut any = false;
    for vertex in &mesh.vertices {
        let p = Vec3::from_array(vertex.position);
        if p.is_finite() {
            lo = lo.min(p);
            hi = hi.max(p);
            any = true;
        }
    }
    any.then_some((lo, hi))
}

fn include(acc: &mut Option<(Vec3, Vec3)>, p: Vec3) {
    if !p.is_finite() {
        return;
    }
    *acc = Some(match *acc {
        Some((lo, hi)) => (lo.min(p), hi.max(p)),
        None => (p, p),
    });
}

/// `entity`'s world matrix composed from the local `Transform` chain, which is current right
/// after an edit (the propagated `GlobalTransform` lags until the next propagation run, and the
/// box is cached until the next edit). An entity with only a `GlobalTransform` uses that; one
/// with neither has no placement.
fn placement(world: &World, entity: Entity) -> Option<regia_core::math::Affine3A> {
    if world.get::<Transform>(entity).is_some() {
        return Some(crate::hierarchy_ops::world_affine(world, entity));
    }
    world
        .get::<regia_scene::prelude::GlobalTransform>(entity)
        .map(|global| global.0)
}

fn measure_level(world: &World, meshes: &mut MeshBoundsCache) -> Option<(Vec3, Vec3)> {
    let _span = tracing::trace_span!(target: "regia_editor", "ortho_level_bounds").entered();
    let mut acc = None;
    meshes.retain(|_, (weak, _)| weak.strong_count() > 0);
    if let Some(mut query) = world.try_query::<(Entity, &MeshRenderer)>() {
        for (entity, renderer) in query.iter(world) {
            let address = Arc::as_ptr(&renderer.mesh) as usize;
            let local = match meshes.get(&address) {
                Some((weak, local)) if weak.upgrade().is_some_and(|m| Arc::ptr_eq(&m, &renderer.mesh)) => {
                    *local
                }
                _ => {
                    let local = mesh_box(&renderer.mesh);
                    meshes.insert(address, (Arc::downgrade(&renderer.mesh), local));
                    local
                }
            };
            let (Some((min, max)), Some(model)) = (local, placement(world, entity)) else {
                continue;
            };
            for i in 0..8 {
                let corner = Vec3::new(
                    if i & 1 == 0 { min.x } else { max.x },
                    if i & 2 == 0 { min.y } else { max.y },
                    if i & 4 == 0 { min.z } else { max.z },
                );
                include(&mut acc, model.transform_point3(corner));
            }
        }
    }
    if let Some(mut query) = world.try_query::<(Entity, &Transform)>() {
        let entities: Vec<Entity> = query.iter(world).map(|(entity, _)| entity).collect();
        for entity in entities {
            if let Some(model) = placement(world, entity) {
                include(&mut acc, model.translation.into());
            }
        }
    }
    acc
}

/// The world box of the level: every drawn mesh's bounds and every placed entity's position.
/// `None` for an empty level. Cached per world until the undo history or the entity count
/// changes ([`LevelBoundsCache`]); a world with no undo stack (play) refreshes on spawns and
/// despawns.
#[must_use]
pub fn level_bounds(world: &World) -> Option<(Vec3, Vec3)> {
    let key = (
        world.id(),
        world
            .get_resource::<crate::command::UndoStack>()
            .map(crate::command::UndoStack::revision),
        world.entity_count(),
    );
    let Some(cache) = world.get_resource::<LevelBoundsCache>() else {
        return measure_level(world, &mut HashMap::new());
    };
    let Ok(mut state) = cache.0.lock() else {
        return measure_level(world, &mut HashMap::new());
    };
    if state.key != Some(key) {
        let state = &mut *state;
        state.bounds = measure_level(world, &mut state.meshes);
        state.key = Some(key);
    }
    state.bounds
}

/// The session's navigation options (the `camera.*` preferences' defaults when unset).
fn nav(world: &World) -> crate::camera_nav::CameraNav {
    world
        .get_resource::<crate::camera_nav::CameraNav>()
        .copied()
        .unwrap_or_default()
}

/// The world box an orthographic pane's clip range holds, by `camera.ortho_depth`.
#[must_use]
pub fn depth_bounds(world: &World) -> Option<(Vec3, Vec3)> {
    if nav(world).ortho_depth == OrthoDepthFit::Selection
        && let Some(selection) = world.get_resource::<crate::selection::Selection>()
        && !selection.entities().is_empty()
        && let Some(bounds) = crate::viewport_ops::selection_bounds(world, selection.entities())
    {
        return Some(bounds);
    }
    level_bounds(world)
}

/// The camera an editor pane of `kind` renders, picks and draws its overlays with:
/// [`ViewCamera::of`], with an orthographic pane's clip range fitted to [`depth_bounds`].
#[must_use]
pub fn pane_view(world: &World, kind: ViewKind, camera: &EditorCamera) -> ViewCamera {
    let view = ViewCamera::of(kind, camera);
    if !view.ortho {
        return view;
    }
    match depth_bounds(world) {
        Some((min, max)) => view.fit_ortho_depth(min, max),
        None => view,
    }
}

// ---------------------------------------------------------------------------------------------
// Grab pan and linked panes
// ---------------------------------------------------------------------------------------------

/// The point a pane pixel shows on the plane through the view's target facing the view.
fn plane_point(view: &ViewCamera, pixel: Vec2, size: Vec2) -> Option<Vec3> {
    crate::camera_nav::cursor_anchor(view, pixel, size)
}

/// Pans an orthographic camera so the target-plane point under `from` (pane pixels, of a pane
/// `size` drawn with `view`) is under `to`: the grabbed point follows the pointer exactly at any
/// zoom. False (no move) for a perspective view or a pixel whose ray misses the plane.
pub fn grab_pan(camera: &mut EditorCamera, view: &ViewCamera, from: Vec2, to: Vec2, size: Vec2) -> bool {
    if !view.ortho {
        return false;
    }
    let (Some(grabbed), Some(now)) = (plane_point(view, from, size), plane_point(view, to, size)) else {
        return false;
    };
    let shift = grabbed - now;
    if !shift.is_finite() {
        return false;
    }
    camera.target += shift;
    true
}

/// True when the `camera.link_ortho` option is on for this session.
#[must_use]
pub fn linked(world: &World) -> bool {
    nav(world).link_ortho
}

/// Copies orthographic pane `from`'s zoom, and its center along every screen axis it shares with
/// another orthographic pane, into that pane, so the panes stay in register. Perspective panes
/// and `from` itself are untouched; nothing happens when pane `from` is not orthographic.
/// Returns the indices of the panes that moved.
pub fn link_panes(layout: &mut ViewportLayout, from: usize) -> Vec<usize> {
    let from = from.min(3);
    let source_kind = layout.panes[from].kind;
    let Some((right, up)) = source_kind.screen_axes() else {
        return Vec::new();
    };
    let source = layout.panes[from].camera.clone();
    let mut moved = Vec::new();
    for (index, pane) in layout.panes.iter_mut().enumerate() {
        if index == from {
            continue;
        }
        let Some((r, u)) = pane.kind.screen_axes() else {
            continue;
        };
        let before = pane.camera.clone();
        for axis in [r, u] {
            if axis.dot(right).abs() > 0.999 || axis.dot(up).abs() > 0.999 {
                let along = (source.target - pane.camera.target).dot(axis);
                pane.camera.target += axis * along;
            }
        }
        pane.camera.distance = source.distance;
        if pane.camera != before {
            moved.push(index);
        }
    }
    moved
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn vec2_param(value: &Value, name: &str) -> Result<Vec2, RpcError> {
    let bad = || RpcError::invalid_params(format!("`{name}` must be [x, y] pane pixels"));
    let items = value.as_array().filter(|a| a.len() == 2).ok_or_else(bad)?;
    let x = items[0].as_f64().ok_or_else(bad)? as f32;
    let y = items[1].as_f64().ok_or_else(bad)? as f32;
    let p = Vec2::new(x, y);
    if p.is_finite() { Ok(p) } else { Err(bad()) }
}

fn pane_param(params: &Value, layout: &ViewportLayout) -> Result<usize, RpcError> {
    let pane = params
        .get("pane")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::invalid_params("`pane` (0-3) is required"))?;
    if pane > 3 {
        return Err(RpcError::invalid_params("`pane` must be 0-3"));
    }
    let pane = pane as usize;
    if !layout.panes[pane].kind.is_ortho() {
        return Err(refused(
            "ortho_pane_perspective",
            format!("pane {pane} is a perspective pane"),
            "name an orthographic pane (top, front, side, bottom, back or opposite side)",
        ));
    }
    Ok(pane)
}

fn pane_size(params: &Value) -> Result<Vec2, RpcError> {
    let size = match params.get("size") {
        None | Some(Value::Null) => Vec2::new(800.0, 600.0),
        Some(v) => vec2_param(v, "size")?,
    };
    if size.x < 1.0 || size.y < 1.0 {
        return Err(RpcError::invalid_params("`size` must be at least [1, 1]"));
    }
    Ok(size)
}

fn pane_json(world: &World, layout: &ViewportLayout, index: usize, size: Vec2) -> Value {
    let pane = &layout.panes[index];
    let view = pane_view(world, pane.kind, &pane.camera);
    json!({
        "pane": index,
        "kind": pane.kind.name(),
        "target": pane.camera.target.to_array(),
        "distance": pane.camera.distance,
        "near": view.near,
        "far": view.far,
        "standoff": (view.target - view.eye).length(),
        "units_per_pixel": view.units_per_pixel(size.y),
    })
}

/// `editor.ortho_panes`.
fn ortho_panes_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut nav = nav(world);
    if let Some(v) = params.get("link").filter(|v| !v.is_null()) {
        nav.link_ortho = v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`link` must be a boolean"))?;
    }
    if let Some(v) = params.get("depth_fit").filter(|v| !v.is_null()) {
        let name = v
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`depth_fit` must be a string"))?;
        nav.ortho_depth = OrthoDepthFit::from_name(name).ok_or_else(|| {
            refused(
                "ortho_depth_fit_unknown",
                format!("no depth fit named {name:?}"),
                "use level or selection",
            )
        })?;
    }
    world.insert_resource(nav);
    let size = pane_size(params)?;
    let mut layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let mut moved: Vec<usize> = Vec::new();
    let pan = params.get("pan").filter(|v| !v.is_null());
    let zoom = params.get("zoom").filter(|v| !v.is_null());
    if pan.is_some() || zoom.is_some() {
        let index = pane_param(params, &layout)?;
        let kind = layout.panes[index].kind;
        let mut camera = layout.panes[index].camera.clone();
        if let Some(pan) = pan {
            let from = vec2_param(pan.get("from").unwrap_or(&Value::Null), "pan.from")?;
            let to = vec2_param(pan.get("to").unwrap_or(&Value::Null), "pan.to")?;
            let view = pane_view(world, kind, &camera);
            grab_pan(&mut camera, &view, from, to, size);
        }
        if let Some(zoom) = zoom {
            let factor = zoom
                .get("factor")
                .and_then(Value::as_f64)
                .filter(|f| f.is_finite() && *f > 0.0)
                .ok_or_else(|| RpcError::invalid_params("`zoom.factor` must be a positive number"))?
                as f32;
            match zoom.get("at").filter(|v| !v.is_null()) {
                Some(at) => {
                    let at = vec2_param(at, "zoom.at")?;
                    let view = ViewCamera::of(kind, &camera);
                    match crate::camera_nav::cursor_anchor(&view, at, size) {
                        Some(anchor) => crate::camera_nav::zoom_toward(&mut camera, factor, anchor),
                        None => camera.zoom(factor),
                    }
                }
                None => camera.zoom(factor),
            }
        }
        if camera != layout.panes[index].camera {
            layout.set_pane_camera(world, index, camera);
            moved.push(index);
            if nav.link_ortho {
                moved.extend(link_panes(&mut layout, index));
            }
        }
        world.insert_resource(layout.clone());
    }
    let panes: Vec<Value> = (0..4)
        .filter(|i| layout.panes[*i].kind.is_ortho())
        .map(|i| pane_json(world, &layout, i, size))
        .collect();
    let level = level_bounds(world).map(|(lo, hi)| json!({ "min": lo.to_array(), "max": hi.to_array() }));
    Ok(json!({
        "link": nav.link_ortho,
        "depth_fit": nav.ortho_depth.name(),
        "default_depth": ORTHO_DEPTH,
        "level_bounds": level,
        "moved": moved,
        "panes": panes,
    }))
}

/// The orthographic pane agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.ortho_panes",
            tool: "ortho_panes",
            description: "Reads the main viewport's orthographic panes (center, zoom, clip range fitted to the level or selection, eye standoff, world units per pixel) and sets the session's linked-panes and depth-fit options. With pane plus pan and/or zoom it grab-pans that pane (the world point under pan.from ends under pan.to) and zooms it (toward zoom.at when given); with linking on, the other orthographic panes follow and stay in register. View state only: nothing goes on the undo stack. Refusals: ortho_pane_perspective, ortho_depth_fit_unknown.",
            params: &[
                ParamSchema {
                    name: "link",
                    kind: "boolean",
                    required: false,
                    description: "Link the orthographic panes' pans and zooms (session value of camera.link_ortho).",
                },
                ParamSchema {
                    name: "depth_fit",
                    kind: "string",
                    required: false,
                    description: "What the orthographic clip range holds: level or selection (session value of camera.ortho_depth).",
                },
                ParamSchema {
                    name: "pane",
                    kind: "number",
                    required: false,
                    description: "Orthographic pane 0-3 to pan or zoom (required with pan or zoom).",
                },
                ParamSchema {
                    name: "pan",
                    kind: "object",
                    required: false,
                    description: "{ from: [x, y], to: [x, y] } pane pixels: a grab pan.",
                },
                ParamSchema {
                    name: "zoom",
                    kind: "object",
                    required: false,
                    description: "{ factor, at?: [x, y] }: multiplies the zoom distance (below 1 zooms in), keeping the point under `at` in place.",
                },
                ParamSchema {
                    name: "size",
                    kind: "array",
                    required: false,
                    description: "[width, height] of the pane in pixels the pixel coordinates refer to (default [800, 600]).",
                },
            ],
            result: "{ link, depth_fit, default_depth, level_bounds: { min, max } | null, moved: [pane], panes: [{ pane, kind, target, distance, near, far, standoff, units_per_pixel }] }",
            mutating: false,
            permission: Permission::Read,
        },
        ortho_panes_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tall_box_level() -> World {
        let mut world = World::new();
        world.insert_resource(LevelBoundsCache::default());
        let (vertices, indices) = regia_render::box_mesh([0.5, 0.5, 0.5]);
        let mesh = Arc::new(CpuMesh { vertices, indices });
        let material = Arc::new(regia_render::CpuMaterial::default());
        for y in [5000.0, -6000.0, 0.0] {
            world.spawn((
                Transform::from_translation(Vec3::new(1.0, y, 2.0)),
                MeshRenderer::new(mesh.clone(), material.clone()),
            ));
        }
        regia_scene::prelude::propagate_transforms(&mut world);
        world
    }

    fn ortho_camera() -> EditorCamera {
        EditorCamera {
            target: Vec3::ZERO,
            distance: 20.0,
            ..EditorCamera::default()
        }
    }

    #[test]
    fn a_level_taller_than_the_slab_is_visible_and_pickable_from_top_and_side() {
        let world = tall_box_level();
        let size = Vec2::new(600.0, 400.0);
        for kind in [ViewKind::Top, ViewKind::Bottom, ViewKind::Side, ViewKind::Front] {
            let mut camera = ortho_camera();
            // The side views look along the level's width; widen the zoom to see the tall column.
            if !matches!(kind, ViewKind::Top | ViewKind::Bottom) {
                camera.distance = 30_000.0;
            }
            let view = pane_view(&world, kind, &camera);
            for y in [5000.0, -6000.0] {
                let point = Vec3::new(1.0, y, 2.0);
                let depth = (point - view.eye).dot(view.forward());
                assert!(
                    depth > view.near && depth < view.far,
                    "{kind:?}: the box at y={y} sits at depth {depth}, outside {}..{}",
                    view.near,
                    view.far
                );
                let pixel = view.project(point, size).expect("in front of the eye");
                assert!(
                    pixel.x >= 0.0 && pixel.x <= size.x && pixel.y >= 0.0 && pixel.y <= size.y,
                    "{kind:?}: y={y} projects off the pane at {pixel:?}"
                );
                // The pick ray through that pixel starts in front of the box and reaches it.
                let (origin, direction) = view.ray(pixel, size);
                let t = (point - origin).dot(direction);
                assert!(
                    t > 0.0,
                    "{kind:?}: the pick ray starts past the box at y={y} (t={t})"
                );
                assert!(
                    t < view.far - view.near + 1.0,
                    "{kind:?}: the box at y={y} is past the far plane"
                );
                let miss = (origin + direction * t - point).length();
                assert!(
                    miss < 2.0,
                    "{kind:?}: the pick ray misses the box at y={y} by {miss} m"
                );
            }
        }
    }

    #[test]
    fn a_level_inside_the_slab_keeps_the_default_view() {
        let mut world = World::new();
        world.insert_resource(LevelBoundsCache::default());
        world.spawn(Transform::from_translation(Vec3::new(0.0, 300.0, 0.0)));
        for kind in ViewKind::ALL {
            let camera = ortho_camera();
            assert_eq!(
                pane_view(&world, kind, &camera),
                ViewCamera::of(kind, &camera),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_fitted_view_keeps_the_target_plane_scale_and_the_edge_parallax() {
        let camera = ortho_camera();
        let size = Vec2::new(500.0, 500.0);
        let plain = ViewCamera::of(ViewKind::Top, &camera);
        // The top view looks down -Y: y = 5000 is 5 km in front of the target plane, y = -6000 is
        // 6 km behind it.
        let fitted = plain.fit_ortho_depth(Vec3::new(-1.0, -6000.0, -1.0), Vec3::new(1.0, 5000.0, 1.0));
        let standoff = (fitted.target - fitted.eye).length();
        assert!(standoff > crate::views::ORTHO_STANDOFF, "{fitted:?}");
        assert!(
            fitted.near < standoff - 5000.0 && fitted.far > standoff + 6000.0,
            "{fitted:?}"
        );
        assert!((fitted.units_per_pixel(size.y) - plain.units_per_pixel(size.y)).abs() < 1e-5);
        for p in [Vec3::new(5.0, 0.0, -7.0), Vec3::new(-12.0, 0.0, 3.0)] {
            let a = plain.project(p, size).expect("visible");
            let b = fitted.project(p, size).expect("visible");
            assert!((a - b).length() < 0.01, "{a:?} {b:?}");
        }
        // Parallax at the range edge: reach ÷ standoff stays the default slab's ratio (the reach is
        // the far side plus the 2 % margin of the 11 km span).
        let reach = 6000.0 + 11_000.0 * crate::views::ORTHO_DEPTH_MARGIN;
        let ratio = ORTHO_DEPTH / crate::views::ORTHO_STANDOFF;
        assert!((reach / standoff - ratio).abs() < 1e-4, "{fitted:?}");
    }

    #[test]
    fn selection_fit_follows_the_selection_and_falls_back_to_the_level() {
        let mut world = tall_box_level();
        world.insert_resource(crate::camera_nav::CameraNav {
            ortho_depth: OrthoDepthFit::Selection,
            ..Default::default()
        });
        world.insert_resource(crate::selection::Selection::default());
        let level = depth_bounds(&world).expect("level");
        assert!(level.0.y < -5999.0 && level.1.y > 4999.0, "{level:?}");
        let low = world
            .query::<(Entity, &Transform)>()
            .iter(&world)
            .find(|(_, t)| t.translation.y < -5000.0)
            .map(|(e, _)| e)
            .expect("low box");
        world
            .resource_mut::<crate::selection::Selection>()
            .select_only(&[low]);
        let selected = depth_bounds(&world).expect("selection");
        assert!(selected.1.y < -5000.0, "{selected:?}");
    }

    #[test]
    fn the_level_box_is_cached_until_the_entity_count_changes() {
        let mut world = tall_box_level();
        let first = level_bounds(&world).expect("bounds");
        // A move with no undo push and no spawn keeps the cached box.
        let mut query = world.query::<&mut Transform>();
        for mut t in query.iter_mut(&mut world) {
            t.translation.y *= 2.0;
        }
        assert_eq!(level_bounds(&world), Some(first));
        world.spawn(Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)));
        let second = level_bounds(&world).expect("bounds");
        assert!(second.1.y > first.1.y, "{first:?} {second:?}");
    }

    #[test]
    fn grab_pan_keeps_the_grabbed_point_under_the_pointer_at_every_zoom() {
        let size = Vec2::new(640.0, 480.0);
        for kind in [ViewKind::Top, ViewKind::Front, ViewKind::Side, ViewKind::Back] {
            for distance in [0.05, 1.0, 20.0, 750.0, 40_000.0] {
                let mut camera = EditorCamera {
                    target: Vec3::new(3.0, -2.0, 7.0),
                    distance,
                    ..EditorCamera::default()
                };
                let from = Vec2::new(200.0, 150.0);
                let to = Vec2::new(431.0, 377.0);
                let before = ViewCamera::of(kind, &camera);
                let grabbed = crate::camera_nav::cursor_anchor(&before, from, size).expect("on the plane");
                assert!(grab_pan(&mut camera, &before, from, to, size));
                let after = ViewCamera::of(kind, &camera);
                let pixel = after.project(grabbed, size).expect("visible");
                assert!(
                    (pixel - to).length() < 0.05,
                    "{kind:?} at zoom {distance}: the grabbed point is at {pixel:?}, the pointer at {to:?}"
                );
            }
        }
    }

    fn quad() -> ViewportLayout {
        ViewportLayout {
            quad: true,
            ..ViewportLayout::default()
        }
    }

    fn call_ortho_panes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.ortho_panes")
            .expect("editor.ortho_panes registered");
        handler(world, params)
    }

    fn shared_axes_agree(layout: &ViewportLayout) {
        let size = Vec2::new(500.0, 500.0);
        for a in 1..4 {
            for b in 1..4 {
                let (pa, pb) = (&layout.panes[a], &layout.panes[b]);
                let (ra, ua) = pa.kind.screen_axes().expect("ortho");
                let (rb, ub) = pb.kind.screen_axes().expect("ortho");
                for x in [ra, ua] {
                    if [rb, ub].iter().any(|y| y.dot(x).abs() > 0.999) {
                        let d = (pa.camera.target - pb.camera.target).dot(x);
                        assert!(d.abs() < 1e-3, "panes {a} and {b} differ by {d} along {x:?}");
                    }
                }
                let va = ViewCamera::of(pa.kind, &pa.camera);
                let vb = ViewCamera::of(pb.kind, &pb.camera);
                assert!((va.units_per_pixel(size.y) - vb.units_per_pixel(size.y)).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn linked_panes_stay_in_register_after_pans_and_zooms() {
        let mut world = World::new();
        world.insert_resource(quad());
        let pan = |world: &mut World, pane: usize, from: [f32; 2], to: [f32; 2]| {
            call_ortho_panes(
                world,
                &json!({ "pane": pane, "pan": { "from": from, "to": to }, "size": [500, 500] }),
            )
            .expect("pan")
        };
        // Unlinked: a pan moves only its own pane.
        let out = pan(&mut world, 1, [250.0, 250.0], [300.0, 220.0]);
        assert_eq!(out["moved"], json!([1]));
        // Linked: every orthographic pane follows.
        call_ortho_panes(&mut world, &json!({ "link": true })).expect("link");
        for (pane, from, to) in [
            (1, [10.0, 20.0], [200.0, 400.0]),
            (2, [250.0, 250.0], [90.0, 130.0]),
            (3, [0.0, 0.0], [499.0, 1.0]),
        ] {
            pan(&mut world, pane, from, to);
            shared_axes_agree(world.resource::<ViewportLayout>());
        }
        let out = call_ortho_panes(
            &mut world,
            &json!({ "pane": 2, "zoom": { "factor": 0.25, "at": [100, 400] }, "size": [500, 500] }),
        )
        .expect("zoom");
        assert!(out["moved"].as_array().is_some_and(|m| m.len() == 3), "{out}");
        shared_axes_agree(world.resource::<ViewportLayout>());
        // Linking is view state: nothing reached an undo stack.
        assert!(
            world
                .get_resource::<crate::command::UndoStack>()
                .is_none_or(|s| s.revision() == 0)
        );
    }

    #[test]
    fn the_agent_method_reports_the_fitted_range_and_refuses_perspective_panes() {
        let mut world = tall_box_level();
        world.insert_resource(quad());
        let out = call_ortho_panes(&mut world, &json!({})).expect("read");
        let top = &out["panes"][0];
        assert_eq!(top["kind"], json!("top"));
        // The boxes span y = -6000..5000: the range reaches 5 km in front of the target plane
        // and 6 km behind it, measured from the fitted eye.
        let standoff = top["standoff"].as_f64().expect("standoff");
        assert!(standoff > f64::from(crate::views::ORTHO_STANDOFF), "{out}");
        assert!(
            top["near"].as_f64().is_some_and(|n| n < standoff - 5000.0),
            "{out}"
        );
        assert!(
            top["far"].as_f64().is_some_and(|f| f > standoff + 6000.0),
            "{out}"
        );
        let err = call_ortho_panes(&mut world, &json!({ "pane": 0, "zoom": { "factor": 2.0 } }))
            .expect_err("perspective pane refused");
        assert!(format!("{err:?}").contains("ortho_pane_perspective"), "{err:?}");
        let err = call_ortho_panes(&mut world, &json!({ "depth_fit": "everything" }))
            .expect_err("unknown depth_fit refused");
        assert!(format!("{err:?}").contains("ortho_depth_fit_unknown"), "{err:?}");
    }
}
