// SPDX-License-Identifier: MPL-2.0
//! Navigation that rebuilds itself while editing (`book/agents/nav-auto-rebuild.md`, ADR-13247).
//!
//! While the navigation preview of the open level is shown ([`crate::nav_preview`]), an edit that
//! moves, adds, deletes or reshapes a nav source (a static collider, a terrain) or a nav area
//! volume ([`regia_framework::nav_world::NavAreaZone`]) marks the nav tiles its old and new
//! footprints cover dirty. Once the level has stayed unedited for the `nav.rebuild_delay_ms`
//! preference, the preview rebuilds as job `nav_preview:<n>`, without pressing Bake. The
//! `nav.auto_rebuild` preference turns it off; Show ▸ Navigation outlines the dirty tiles and the
//! ones the running rebuild covers.
//!
//! Detection costs one integer compare on a frame without an edit: the footprints are read again
//! only when the undo stack's revision changes ([`crate::command::UndoStack::revision`]), and at
//! most every [`SCAN_INTERVAL`] seconds while a drag keeps changing it. A footprint is the
//! world-space box of the source plus the change tick of its shape component, so a reshape that
//! keeps the box (a terrain sculpt) still counts. The rebuild is the preview's whole-level bake:
//! the dirty tiles say where the edit was and what the rebuild covers on screen.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Instant;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Vec3};
use regia_ecs::ecs::change_detection::{DetectChanges as _, Ref};
use regia_ecs::prelude::*;
use regia_framework::nav_world::{NavAreaZone, world_pose};
use regia_scene::streaming::{LevelStreaming, OriginOffset, StreamNavCook};
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::editor_prefs::EditorPreferences;
use crate::nav_preview::{self, NavPreview, NavPreviewError, NavPreviewJob};
use crate::viewport_agent::Handler;
use crate::views::ViewportLayout;

/// The preference that turns rebuilding while editing on (default on).
pub const PREF_AUTO_REBUILD: &str = "nav.auto_rebuild";
/// The preference that holds the quiet time before a rebuild, milliseconds (default 500).
pub const PREF_REBUILD_DELAY_MS: &str = "nav.rebuild_delay_ms";
/// Shortest time between two footprint scans while the undo revision keeps changing, seconds.
pub const SCAN_INTERVAL: f64 = 0.1;
/// Most dirty tiles kept for the outline and the agent state. An edit past it still rebuilds; the
/// state reports `dirty_overflow`.
pub const MAX_TRACKED_TILES: usize = 4096;
/// Height of the tile outline above the lowest footprint that marked the tile, metres.
const OUTLINE_LIFT: f32 = 0.1;

/// A nav tile: its X and Z index on the world-aligned grid of side [`tile_side`].
pub type Tile = [i32; 2];

/// A nav source's footprint: world box and the change tick of its shape component.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Footprint {
    min: Vec3,
    max: Vec3,
    stamp: u32,
}

/// The local box of a mesh or heightfield collider, cached by the collider's change tick so a
/// scan does not reread every vertex of an unchanged mesh.
type LocalBounds = HashMap<Entity, (u32, Option<(Vec3, Vec3)>)>;

/// What rebuilding while editing tracks (an edit-world resource, never saved).
#[derive(Resource, Debug, Default)]
pub struct NavAutoRebuild {
    /// The footprints at the last scan; `None` until the first active frame takes a baseline.
    snapshot: Option<HashMap<Entity, Footprint>>,
    local_bounds: LocalBounds,
    /// The undo revision the snapshot was taken at.
    seen_revision: u64,
    /// When the last scan ran, seconds on [`now_secs`]'s clock.
    last_scan: f64,
    /// When the last scan found a change.
    last_edit: f64,
    /// An edit waits for a rebuild.
    pending: bool,
    /// Dirty tiles and the outline height of each.
    dirty: BTreeMap<Tile, f32>,
    /// More tiles were dirty than [`MAX_TRACKED_TILES`].
    overflow: bool,
    /// The tile side the tiles were marked with, metres.
    side: f32,
    /// The rebuild this module started and the tiles it covers.
    rebuilding: Option<(String, BTreeMap<Tile, f32>)>,
    /// Rebuilds started since the editor opened.
    rebuilds: u64,
    /// The error code of the last rebuild that could not start.
    last_error: Option<&'static str>,
}

impl NavAutoRebuild {
    /// `true` while an edit waits for its rebuild.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// The dirty tiles, in order.
    pub fn dirty_tiles(&self) -> impl Iterator<Item = Tile> + '_ {
        self.dirty.keys().copied()
    }

    /// The job id of the rebuild this module started, while it runs.
    #[must_use]
    pub fn rebuilding(&self) -> Option<&str> {
        self.rebuilding.as_ref().map(|(id, _)| id.as_str())
    }

    /// Rebuilds started since the editor opened.
    #[must_use]
    pub fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    /// Forgets the baseline and every dirty tile (the next active frame takes a new baseline).
    fn reset(&mut self) {
        self.snapshot = None;
        self.local_bounds.clear();
        self.pending = false;
        self.dirty.clear();
        self.overflow = false;
    }

    /// Marks the tiles under `footprint` dirty.
    fn mark(&mut self, footprint: &Footprint) {
        self.pending = true;
        let side = f64::from(self.side);
        let index = |v: f32| (f64::from(v) / side).floor().clamp(-1.0e9, 1.0e9) as i64;
        if !(footprint.min.is_finite() && footprint.max.is_finite()) {
            return;
        }
        let (x0, x1) = (index(footprint.min.x), index(footprint.max.x));
        let (z0, z1) = (index(footprint.min.z), index(footprint.max.z));
        let count = (x1 - x0 + 1).saturating_mul(z1 - z0 + 1);
        if count < 0 || self.dirty.len() as i64 + count > MAX_TRACKED_TILES as i64 {
            self.overflow = true;
            return;
        }
        let y = footprint.min.y;
        for x in x0..=x1 {
            for z in z0..=z1 {
                let tile = [x as i32, z as i32];
                let height = self.dirty.entry(tile).or_insert(y);
                *height = height.min(y);
            }
        }
    }
}

/// Seconds on a monotonic clock that starts when it is first read.
fn now_secs() -> f64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// The two preferences: on, and the delay in seconds.
#[must_use]
pub fn settings(world: &World) -> (bool, f64) {
    let read = |prefs: &EditorPreferences| {
        (
            prefs.bool(PREF_AUTO_REBUILD),
            prefs.int(PREF_REBUILD_DELAY_MS).max(0) as f64 / 1000.0,
        )
    };
    match world.get_resource::<EditorPreferences>() {
        Some(prefs) => read(prefs),
        None => read(&EditorPreferences::default()),
    }
}

/// The nav tile side for the open level, metres: `tile_size × cell_size` of the level's
/// `LevelStreaming.nav`, else of the cook defaults.
#[must_use]
pub fn tile_side(world: &World) -> f32 {
    let cook = world
        .get_resource::<LevelStreaming>()
        .and_then(|streaming| streaming.nav)
        .unwrap_or_default();
    let side = cook.tile_size as f32 * cook.cell_size;
    if side.is_finite() && side > 0.0 {
        side
    } else {
        let cook = StreamNavCook::default();
        cook.tile_size as f32 * cook.cell_size
    }
}

/// `true` when edits rebuild the preview now: the preference is on, the editor has an undo stack,
/// the world's mesh (if any) is the preview's of the open level, and the preview or Show ▸
/// Navigation is on.
#[must_use]
pub fn is_active(world: &World) -> bool {
    settings(world).0
        && world.contains_resource::<UndoStack>()
        && nav_preview::mesh_is_ours(world)
        && !nav_preview::is_stale(world)
        && (world.contains_resource::<NavPreview>()
            || world
                .get_resource::<ViewportLayout>()
                .is_some_and(|layout| layout.any_pane_show(|show| show.navigation)))
}

/// The world box of `local` (min, max) under `pose`.
fn world_box(pose: Affine3A, low: Vec3, high: Vec3) -> (Vec3, Vec3) {
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for bits in 0..8u8 {
        let pick = |bit: u8, a: f32, b: f32| if bits & bit == 0 { a } else { b };
        let p = pose.transform_point3(Vec3::new(
            pick(1, low.x, high.x),
            pick(2, low.y, high.y),
            pick(4, low.z, high.z),
        ));
        min = min.min(p);
        max = max.max(p);
    }
    (min, max)
}

/// The local box of a collider shape the bake reads (`None` for shapes it skips or an empty one).
fn shape_bounds(shape: &regia_physics::ColliderShape) -> Option<(Vec3, Vec3)> {
    use regia_physics::ColliderShape;
    match shape {
        ColliderShape::Box { half_extents } => Some((-*half_extents, *half_extents)),
        ColliderShape::TriMesh { vertices, .. } => {
            let mut iter = vertices.iter().filter(|v| v.is_finite());
            let first = *iter.next()?;
            Some(iter.fold((first, first), |(lo, hi), v| (lo.min(*v), hi.max(*v))))
        }
        ColliderShape::HeightField { heights, scale, .. } => {
            let (low, high) = heights
                .iter()
                .filter(|h| h.is_finite())
                .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), h| {
                    (lo.min(*h), hi.max(*h))
                });
            (low <= high).then(|| {
                (
                    Vec3::new(-0.5 * scale.x, low * scale.y, -0.5 * scale.z),
                    Vec3::new(0.5 * scale.x, high * scale.y, 0.5 * scale.z),
                )
            })
        }
        _ => None,
    }
}

/// The footprints of every nav source and area volume, in the space the preview bakes in.
fn footprints(world: &World, cache: &mut LocalBounds) -> HashMap<Entity, Footprint> {
    use regia_physics::{BodyKind, Collider, RigidBody};
    let mut out = HashMap::new();
    let mut seen = HashSet::new();
    if let Some(mut colliders) = world.try_query::<(Entity, Ref<Collider>, &RigidBody)>() {
        for (entity, collider, body) in colliders.iter(world) {
            if collider.sensor || body.kind != BodyKind::Static {
                continue;
            }
            let stamp = collider.last_changed().get();
            seen.insert(entity);
            let local = match cache.get(&entity) {
                Some((cached, bounds)) if *cached == stamp => *bounds,
                _ => {
                    let bounds = shape_bounds(&collider.shape);
                    cache.insert(entity, (stamp, bounds));
                    bounds
                }
            };
            let Some((low, high)) = local else {
                continue;
            };
            let pose = world_pose(world, entity) * collider.offset.compute_affine();
            let (min, max) = world_box(pose, low, high);
            out.insert(entity, Footprint { min, max, stamp });
        }
    }
    cache.retain(|entity, _| seen.contains(entity));
    if let Some(mut zones) = world.try_query::<(Entity, Ref<NavAreaZone>)>() {
        for (entity, zone) in zones.iter(world) {
            let half = zone.half_extents.abs();
            let (min, max) = world_box(world_pose(world, entity), -half, half);
            let stamp = zone.last_changed().get();
            out.insert(entity, Footprint { min, max, stamp });
        }
    }
    if let Some(mut terrains) = world.try_query::<(Entity, Ref<regia_terrain::Terrain>)>() {
        let offset = world.get_resource::<OriginOffset>().map_or([0.0; 3], |o| o.0);
        for (entity, terrain) in terrains.iter(world) {
            let map = &terrain.map;
            if map.width() < 2 || map.height() < 2 {
                continue;
            }
            let [x0, z0] = map.sample_to_world(0, 0);
            let [x1, z1] = map.sample_to_world(map.width() - 1, map.height() - 1);
            let (low, high) = map.min_max_height();
            let shift = |x: f32, z: f32| {
                Vec3::new(
                    (f64::from(x) - offset[0]) as f32,
                    0.0,
                    (f64::from(z) - offset[2]) as f32,
                )
            };
            let (a, b) = (shift(x0, z0), shift(x1, z1));
            let min = Vec3::new(a.x.min(b.x), low, a.z.min(b.z));
            let max = Vec3::new(a.x.max(b.x), high, a.z.max(b.z));
            let stamp = terrain.last_changed().get();
            out.insert(entity, Footprint { min, max, stamp });
        }
    }
    out
}

/// Compares `before` with `after` and marks the old and new tiles of every source that moved,
/// changed, appeared or went. `true` when anything differed.
fn diff(
    state: &mut NavAutoRebuild,
    before: &HashMap<Entity, Footprint>,
    after: &HashMap<Entity, Footprint>,
) -> bool {
    let mut changed = false;
    for (entity, new) in after {
        match before.get(entity) {
            Some(old) if old == new => {}
            Some(old) => {
                state.mark(old);
                state.mark(new);
                changed = true;
            }
            None => {
                state.mark(new);
                changed = true;
            }
        }
    }
    for (entity, old) in before {
        if !after.contains_key(entity) {
            state.mark(old);
            changed = true;
        }
    }
    changed
}

/// [`tick_at`] on the editor's monotonic clock: [`crate::editor_jobs::tick`] runs it every frame.
pub fn tick(world: &mut World) {
    tick_at(world, now_secs());
}

/// One frame of rebuilding while editing at time `now` (seconds, any monotonic origin): notes a
/// finished rebuild, scans the footprints when the undo revision moved, and starts the rebuild
/// once the level has been quiet for the delay and no bake runs.
pub fn tick_at(world: &mut World, now: f64) {
    let _span = tracing::debug_span!(target: "regia_editor", "nav_auto_rebuild").entered();
    let running = world.contains_resource::<NavPreviewJob>();
    if !is_active(world) {
        if let Some(mut state) = world.get_resource_mut::<NavAutoRebuild>() {
            state.reset();
            if !running {
                state.rebuilding = None;
            }
        }
        return;
    }
    let Some(revision) = world.get_resource::<UndoStack>().map(UndoStack::revision) else {
        return;
    };
    let side = tile_side(world);
    let mut state = world.remove_resource::<NavAutoRebuild>().unwrap_or_default();
    if !running {
        state.rebuilding = None;
    }
    if state.side != side {
        state.side = side;
        state.dirty.clear();
        state.overflow = false;
    }
    match state.snapshot.take() {
        None => {
            let mut cache = std::mem::take(&mut state.local_bounds);
            state.snapshot = Some(footprints(world, &mut cache));
            state.local_bounds = cache;
            state.seen_revision = revision;
            state.last_scan = now;
        }
        Some(before) if revision != state.seen_revision && now - state.last_scan >= SCAN_INTERVAL => {
            let _span = tracing::debug_span!(target: "regia_editor", "nav_auto_rebuild_scan").entered();
            let mut cache = std::mem::take(&mut state.local_bounds);
            let after = footprints(world, &mut cache);
            state.local_bounds = cache;
            if diff(&mut state, &before, &after) {
                state.last_edit = now;
            }
            state.snapshot = Some(after);
            state.seen_revision = revision;
            state.last_scan = now;
        }
        Some(before) => state.snapshot = Some(before),
    }
    let delay = settings(world).1;
    if state.pending && !running && now - state.last_edit >= delay {
        start_rebuild(world, &mut state);
    }
    world.insert_resource(state);
}

/// Starts the rebuild of the pending edits.
fn start_rebuild(world: &mut World, state: &mut NavAutoRebuild) {
    state.pending = false;
    let tiles = std::mem::take(&mut state.dirty);
    state.overflow = false;
    match nav_preview::start_build(world, false) {
        Ok(id) => {
            tracing::debug!(target: "regia_editor", job = %id, tiles = tiles.len(), "navigation rebuild while editing");
            state.rebuilds += 1;
            state.last_error = None;
            state.rebuilding = Some((id, tiles));
        }
        Err(NavPreviewError::NoGeometry) => {
            // The last nav source went: the old preview would show ground that is gone.
            if let Err(err) = nav_preview::clear(world) {
                tracing::warn!(target: "regia_editor", code = err.code(), "navigation rebuild: {err:?}");
            }
            state.last_error = Some(NavPreviewError::NoGeometry.code());
        }
        Err(err) => {
            tracing::warn!(target: "regia_editor", code = err.code(), "navigation rebuild: {err:?}");
            state.last_error = Some(err.code());
        }
    }
}

/// The outlines of the dirty tiles and of the tiles the running rebuild covers, as world segments
/// lifted 0.1 m above the lowest footprint that marked each tile; empty while rebuilding
/// is off. At most four segments per tile.
#[must_use]
pub fn tile_outlines(world: &World) -> Vec<(Vec3, Vec3)> {
    let Some(state) = world.get_resource::<NavAutoRebuild>() else {
        return Vec::new();
    };
    if !is_active(world) {
        return Vec::new();
    }
    let side = state.side;
    let mut tiles: BTreeMap<Tile, f32> = state.dirty.clone();
    if let Some((_, covered)) = &state.rebuilding {
        for (tile, y) in covered {
            let height = tiles.entry(*tile).or_insert(*y);
            *height = height.min(*y);
        }
    }
    let mut out = Vec::with_capacity(tiles.len() * 4);
    for ([x, z], y) in tiles {
        let y = y + OUTLINE_LIFT;
        let (x0, z0) = (x as f32 * side, z as f32 * side);
        let (x1, z1) = (x0 + side, z0 + side);
        let corners = [
            Vec3::new(x0, y, z0),
            Vec3::new(x1, y, z0),
            Vec3::new(x1, y, z1),
            Vec3::new(x0, y, z1),
        ];
        for i in 0..4 {
            out.push((corners[i], corners[(i + 1) % 4]));
        }
    }
    out
}

/// The Show menu's rebuild-while-editing toggle (the `nav.auto_rebuild` preference, a setting off
/// the undo stack) and, while tiles wait or rebuild, how many.
pub fn show_menu_items(ui: &mut egui::Ui, world: &mut World) {
    let mut prefs = world
        .get_resource::<EditorPreferences>()
        .cloned()
        .unwrap_or_default();
    let mut on = prefs.bool(PREF_AUTO_REBUILD);
    if crate::agent_parity::action_toggle(ui, &crate::agent_parity::VIEW_NAV_AUTO_REBUILD, &mut on)
        .on_hover_text(tr!(
            "ed-nav-auto-rebuild-hover",
            "Rebuild the navigation preview after edits to collision, terrain or nav area volumes"
        ))
        .changed()
    {
        match prefs.set(PREF_AUTO_REBUILD, &crate::editor_prefs::PrefValue::Bool(on)) {
            Ok(_) => world.insert_resource(prefs),
            Err(err) => tracing::warn!(target: "regia_editor", "navigation rebuild setting: {err}"),
        }
    }
    let Some(state) = world.get_resource::<NavAutoRebuild>() else {
        return;
    };
    if let Some((_, tiles)) = &state.rebuilding {
        ui.label(tr!(
            "ed-nav-auto-rebuild-rebuilding",
            "Rebuilding navigation ({ $tiles } tiles)",
            tiles = tiles.len()
        ));
    } else if state.pending {
        ui.label(tr!(
            "ed-nav-auto-rebuild-pending",
            "Navigation out of date ({ $tiles } tiles)",
            tiles = state.dirty.len()
        ));
    }
}

fn tiles_json(tiles: impl Iterator<Item = Tile>) -> Value {
    Value::Array(tiles.map(|[x, z]| json!([x, z])).collect())
}

/// The state `editor.nav_auto_rebuild` reports.
#[must_use]
pub fn state_json(world: &World) -> Value {
    let (enabled, delay) = settings(world);
    let state = world.get_resource::<NavAutoRebuild>();
    json!({
        "enabled": enabled,
        "delay_ms": (delay * 1000.0).round() as i64,
        "active": is_active(world),
        "tile_size_m": tile_side(world),
        "pending": state.is_some_and(NavAutoRebuild::pending),
        "dirty_tiles": state.map_or(json!([]), |s| tiles_json(s.dirty_tiles())),
        "dirty_overflow": state.is_some_and(|s| s.overflow),
        "rebuilding": state.and_then(NavAutoRebuild::rebuilding),
        "rebuilding_tiles": state
            .and_then(|s| s.rebuilding.as_ref())
            .map_or(json!([]), |(_, tiles)| tiles_json(tiles.keys().copied())),
        "rebuilds": state.map_or(0, NavAutoRebuild::rebuilds),
        "last_error": state.and_then(|s| s.last_error),
    })
}

/// `editor.nav_auto_rebuild { flush? }`: the state; `flush: true` starts the pending rebuild now
/// instead of after the delay.
fn nav_auto_rebuild_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let flush = match params.get("flush") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(RpcError::new(
                regia_agent::protocol::INVALID_PARAMS,
                "nav_auto_rebuild_bad_params",
                "flush must be a boolean",
                "pass flush: true to rebuild the pending edits now",
            ));
        }
    };
    nav_preview::tick_job(world);
    tick(world);
    if flush {
        if !is_active(world) {
            return Err(RpcError::new(
                regia_agent::protocol::INVALID_PARAMS,
                "nav_auto_rebuild_inactive",
                "rebuilding while editing is off or has no navigation preview to rebuild",
                "turn nav.auto_rebuild on (editor.prefs_set) and build the preview (editor.nav_preview { action: \"build\" })",
            ));
        }
        if world.contains_resource::<NavPreviewJob>() {
            return Err(RpcError::new(
                regia_agent::protocol::INVALID_PARAMS,
                "nav_auto_rebuild_busy",
                "a navigation preview bake is running",
                "wait for it (agent.job_status) and flush again",
            ));
        }
        let mut state = world.remove_resource::<NavAutoRebuild>().unwrap_or_default();
        if state.pending {
            start_rebuild(world, &mut state);
        }
        world.insert_resource(state);
    }
    Ok(state_json(world))
}

/// The rebuild-while-editing agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.nav_auto_rebuild",
            tool: "nav_auto_rebuild",
            description: "Navigation that rebuilds itself while editing (ADR-13247). While the navigation preview of the open level is shown (or Show ▸ Navigation is on) and the nav.auto_rebuild preference is on, an edit that moves, adds, deletes or reshapes a static collider, a terrain or a nav area volume marks the nav tiles its old and new footprints cover dirty; once the level stays unedited for nav.rebuild_delay_ms the preview rebuilds as job nav_preview:<n>. Reads the state; flush: true starts the pending rebuild now. Change the settings with editor.prefs_set. Refusals: nav_auto_rebuild_bad_params, nav_auto_rebuild_inactive, nav_auto_rebuild_busy.",
            params: &[ParamSchema {
                name: "flush",
                kind: "boolean",
                required: false,
                description: "true starts the pending rebuild now instead of after the delay.",
            }],
            result: "{ enabled, delay_ms, active, tile_size_m, pending, dirty_tiles, dirty_overflow, rebuilding, rebuilding_tiles, rebuilds, last_error }",
            // Rebuilding the preview is editor view state, like editor.nav_preview.
            mutating: true,
            permission: Permission::Read,
        },
        nav_auto_rebuild_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{EditorCommand, SetTransform};
    use crate::editor_prefs::PrefValue;
    use crate::nav_preview::NavBaker;
    use regia_nav::{NavMesh, NavMeshBuildParams};
    use regia_scene::GlobalTransform;
    use regia_scene::prelude::Transform;
    use std::sync::{Arc, Mutex, mpsc};

    fn static_box(world: &mut World, center: Vec3, half: Vec3) -> Entity {
        let transform = Transform::from_translation(center);
        world
            .spawn((
                transform,
                GlobalTransform(transform.compute_affine()),
                regia_physics::RigidBody::static_body(),
                regia_physics::Collider {
                    shape: regia_physics::ColliderShape::Box { half_extents: half },
                    ..regia_physics::Collider::default()
                },
            ))
            .id()
    }

    /// A floor with a wall across it, the preview built and shown, an undo stack.
    fn walled_level() -> (World, Entity) {
        let mut world = World::new();
        static_box(&mut world, Vec3::new(0.0, -0.1, 0.0), Vec3::new(8.0, 0.1, 8.0));
        let wall = static_box(&mut world, Vec3::new(-4.0, 1.0, 0.0), Vec3::new(0.25, 1.0, 8.0));
        world.insert_resource(UndoStack::new());
        nav_preview::build_and_show(&mut world).expect("the preview bakes");
        (world, wall)
    }

    /// Drags `entity` to `to` as the gizmo does: the edit is one `SetTransform` on the stack.
    fn drag(world: &mut World, entity: Entity, to: Vec3) {
        let mut command = SetTransform::capture(world, entity, Transform::from_translation(to));
        command.apply(world);
        world.resource_mut::<UndoStack>().push(Box::new(command));
    }

    /// An edit that is not a transform (a spawn or a delete made outside a command in the test):
    /// moves the undo revision as the editor's spawn and delete commands do.
    struct Bump;

    impl EditorCommand for Bump {
        fn apply(&mut self, _world: &mut World) {}
        fn revert(&mut self, _world: &mut World) {}
        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            false
        }
        fn description(&self) -> String {
            "bump".into()
        }
    }

    fn bump(world: &mut World) {
        world.resource_mut::<UndoStack>().push(Box::new(Bump));
    }

    fn mesh_vertices(world: &World) -> Vec<[u32; 3]> {
        let mut out: Vec<[u32; 3]> = world
            .resource::<NavMesh>()
            .polys
            .iter()
            .flat_map(|p| {
                p.vertices
                    .iter()
                    .map(|v| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()])
            })
            .collect();
        out.sort_unstable();
        out
    }

    /// WLD-02: dragging a wall in the edit world rebuilds the nav preview once the delay passes,
    /// without Bake. Before the delay nothing rebuilds and the dirty tiles cover the wall's old
    /// and new place; after it the rebuild runs as a nav_preview job, its tiles are outlined while
    /// it runs, and its end puts a different mesh in place and clears them.
    #[test]
    fn dragging_a_wall_rebuilds_the_nav_preview_after_the_delay() {
        let (mut world, wall) = walled_level();
        let before = mesh_vertices(&world);
        tick_at(&mut world, 10.0);
        assert!(
            !world.resource::<NavAutoRebuild>().pending(),
            "the baseline marks nothing"
        );

        drag(&mut world, wall, Vec3::new(4.0, 1.0, 0.0));
        tick_at(&mut world, 10.2);
        let state = world.resource::<NavAutoRebuild>();
        assert!(state.pending(), "the drag is seen");
        let side = tile_side(&world);
        let tiles: Vec<Tile> = state.dirty_tiles().collect();
        let old_tile = (-4.0 / side).floor() as i32;
        let new_tile = (4.0 / side).floor() as i32;
        assert!(tiles.iter().any(|t| t[0] == old_tile), "{tiles:?}");
        assert!(tiles.iter().any(|t| t[0] == new_tile), "{tiles:?}");
        assert!(
            !world.contains_resource::<NavPreviewJob>(),
            "nothing before the delay"
        );
        assert!(!tile_outlines(&world).is_empty(), "the dirty tiles are outlined");

        tick_at(&mut world, 10.5);
        assert!(
            !world.contains_resource::<NavPreviewJob>(),
            "still inside the 500 ms delay"
        );
        tick_at(&mut world, 10.75);
        let job = world
            .resource::<NavAutoRebuild>()
            .rebuilding()
            .map(str::to_owned)
            .expect("the rebuild started");
        assert!(job.starts_with("nav_preview:"), "{job}");
        assert!(
            !tile_outlines(&world).is_empty(),
            "the rebuilding tiles are outlined"
        );

        nav_preview::finish_now(&mut world);
        tick_at(&mut world, 10.8);
        let state = world.resource::<NavAutoRebuild>();
        assert_eq!(state.rebuilding(), None);
        assert_eq!(state.rebuilds(), 1);
        assert!(
            tile_outlines(&world).is_empty(),
            "the outline clears when it ends"
        );
        assert_ne!(mesh_vertices(&world), before, "the preview follows the wall");
    }

    /// WLD-02: with nav.auto_rebuild off an edit never rebuilds, and the setting survives the
    /// preferences file round trip.
    #[test]
    fn the_preference_turns_rebuilding_off_and_persists() {
        let (mut world, wall) = walled_level();
        let mut prefs = EditorPreferences::default();
        assert!(prefs.bool(PREF_AUTO_REBUILD), "on by default");
        prefs
            .set(PREF_AUTO_REBUILD, &PrefValue::Bool(false))
            .expect("bool pref");
        prefs
            .set(PREF_REBUILD_DELAY_MS, &PrefValue::Int(1200))
            .expect("int pref");
        let (read, _) = EditorPreferences::from_text(&prefs.to_text()).expect("round trip");
        assert!(!read.bool(PREF_AUTO_REBUILD));
        assert_eq!(read.int(PREF_REBUILD_DELAY_MS), 1200);
        world.insert_resource(read);

        tick_at(&mut world, 1.0);
        drag(&mut world, wall, Vec3::new(4.0, 1.0, 0.0));
        for step in 2..40 {
            tick_at(&mut world, f64::from(step));
        }
        assert!(!world.contains_resource::<NavPreviewJob>());
        assert_eq!(state_json(&world)["active"], false);
        assert_eq!(state_json(&world)["rebuilds"], 0);
    }

    /// Each edit restarts the wait: a drag that keeps going never rebuilds mid-drag.
    #[test]
    fn a_continuing_drag_waits_for_the_last_edit() {
        let (mut world, wall) = walled_level();
        tick_at(&mut world, 0.0);
        let mut t = 0.0;
        for step in 1..20 {
            t = f64::from(step) * 0.2;
            drag(&mut world, wall, Vec3::new(-4.0 + step as f32 * 0.3, 1.0, 0.0));
            tick_at(&mut world, t);
            assert!(!world.contains_resource::<NavPreviewJob>(), "mid-drag at {t}");
        }
        tick_at(&mut world, t + 0.6);
        assert!(world.contains_resource::<NavPreviewJob>(), "after the drag ends");
    }

    /// Adding and deleting an area volume, and deleting the last source, all count; with no source
    /// left the preview goes instead of showing ground that is gone.
    #[test]
    fn area_volumes_and_deletes_mark_tiles_and_an_empty_level_clears_the_preview() {
        let (mut world, _wall) = walled_level();
        tick_at(&mut world, 0.0);
        let zone = world
            .spawn((
                Transform::from_translation(Vec3::new(20.0, 0.0, 20.0)),
                NavAreaZone::default(),
            ))
            .id();
        bump(&mut world);
        tick_at(&mut world, 0.2);
        let side = tile_side(&world);
        let zone_tile = [(20.0 / side).floor() as i32, (20.0 / side).floor() as i32];
        assert!(
            world
                .resource::<NavAutoRebuild>()
                .dirty_tiles()
                .any(|t| t == zone_tile),
            "the new volume's tile"
        );
        world.despawn(zone);
        let floors: Vec<Entity> = world
            .query_filtered::<Entity, With<regia_physics::Collider>>()
            .iter(&world)
            .collect();
        for entity in floors {
            world.despawn(entity);
        }
        bump(&mut world);
        tick_at(&mut world, 0.4);
        tick_at(&mut world, 1.0);
        assert!(!world.contains_resource::<NavPreviewJob>());
        assert!(!world.contains_resource::<NavPreview>(), "no ground, no preview");
        assert_eq!(state_json(&world)["last_error"], json!("nav_preview_no_geometry"));
    }

    /// Makes every later bake of `world` wait on its worker until the returned sender sends (or
    /// drops), then runs the real build.
    fn hold_bakes(world: &mut World) -> mpsc::Sender<()> {
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let build = NavBaker::default().0;
        world.insert_resource(NavBaker(Arc::new(
            move |params: &NavMeshBuildParams, triangles: &[[Vec3; 3]]| {
                gate.lock().map_err(|_| "gate".to_string())?.recv().ok();
                build(params, triangles)
            },
        )));
        release
    }

    /// The method reports the state, flushes a pending rebuild, refuses a flush while the bake
    /// runs but not once it has ended, and refuses a bad flush. The bake is held on its worker, so
    /// "running" and "ended" are states the test sets, not a race with the build.
    #[test]
    fn the_method_flushes_and_reports() {
        let (mut world, wall) = walled_level();
        let release = hold_bakes(&mut world);
        nav_auto_rebuild_method(&mut world, &json!({})).expect("state");
        drag(&mut world, wall, Vec3::new(4.0, 1.0, 0.0));
        // The method ticks on the real clock. An edit noted a day ahead of it stays inside the
        // delay however slowly the test runs, so only the flush can start the rebuild.
        tick_at(&mut world, now_secs() + 86_400.0);
        let state = nav_auto_rebuild_method(&mut world, &json!({})).expect("state");
        assert_eq!(state["pending"], true, "{state}");
        assert_eq!(state["rebuilding"], Value::Null, "a read starts nothing: {state}");
        assert_eq!(state["rebuilds"], 0, "{state}");
        let state = nav_auto_rebuild_method(&mut world, &json!({ "flush": true })).expect("flush");
        assert!(
            state["rebuilding"]
                .as_str()
                .is_some_and(|job| job.starts_with("nav_preview:")),
            "{state}"
        );
        assert_eq!(state["pending"], false, "{state}");
        assert_eq!(state["rebuilds"], 1, "{state}");
        let err = nav_auto_rebuild_method(&mut world, &json!({ "flush": true })).expect_err("busy");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("nav_auto_rebuild_busy")
        );

        // The bake ends before the next call: the method collects it and has nothing to flush.
        release.send(()).expect("the bake waits");
        world.resource_mut::<NavPreviewJob>().job.wait();
        let state = nav_auto_rebuild_method(&mut world, &json!({ "flush": true })).expect("ended");
        assert_eq!(state["rebuilding"], Value::Null, "{state}");
        assert_eq!(state["rebuilds"], 1, "nothing was pending: {state}");
        assert!(!world.contains_resource::<NavPreviewJob>());

        let err = nav_auto_rebuild_method(&mut world, &json!({ "flush": 1 })).expect_err("bad");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("nav_auto_rebuild_bad_params")
        );
        world.remove_resource::<NavPreview>();
        world.remove_resource::<NavMesh>();
        world
            .resource_mut::<ViewportLayout>()
            .active_display_mut()
            .show
            .navigation = false;
        let err = nav_auto_rebuild_method(&mut world, &json!({ "flush": true })).expect_err("off");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("nav_auto_rebuild_inactive")
        );
    }
}
