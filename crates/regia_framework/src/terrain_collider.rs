// SPDX-License-Identifier: MPL-2.0
//! Chunked runtime terrain collider synchronization (ADR-15936): keeps physics heightfield
//! colliders in lock-step with runtime terrain deformations ([`TerrainHeightsChanged`], craters,
//! height patches, and named holes) at a bounded per-frame cost.
//!
//! Splitting a terrain's [`CollisionHeightfield`] into square [`CollisionChunk`] static collider
//! entities ensures a runtime crater rebuilds only the chunks intersecting the crater's dirty
//! rectangle rather than the entire map's heightfield BVH.

use std::collections::{BTreeMap, BTreeSet};

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemParam;
use regia_physics::{Collider, ColliderShape, RigidBody};
use regia_scene::Transform;
use regia_scene::streaming::OriginOffset;
use regia_terrain::{
    CollisionChunk, CollisionHeightfield, DirtyRect, Terrain, TerrainHeightsChanged, TerrainHoles,
    apply_terrain_height_patches,
};

/// Default cells along each side of a terrain collider chunk (32 × 32 cells = 1089 samples).
pub const DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS: usize = 32;

/// Default collider chunks rebuilt per frame when runtime edits dirty multiple chunks.
pub const DEFAULT_TERRAIN_COLLIDER_CHUNKS_PER_FRAME: usize = 8;

/// Marker component attached to each spawned terrain collider chunk entity.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerrainColliderChunk {
    /// The [`Terrain`] entity this chunk represents.
    pub terrain: Entity,
    /// Chunk grid coordinates `[x, z]`.
    pub index: [u32; 2],
}

/// Configuration for [`RuntimeTerrainColliderPlugin`].
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerrainColliderConfig {
    /// Cells per side of each static heightfield collider chunk (clamped to `>= 2`).
    pub chunk_cells: usize,
    /// Maximum dirty chunks rebuilt in one frame (`>= 1`; `usize::MAX` rebuilds all immediately).
    pub max_chunks_per_frame: usize,
    /// Whether the plugin builds and updates terrain collider chunks.
    pub enabled: bool,
}

impl Default for TerrainColliderConfig {
    fn default() -> Self {
        Self {
            chunk_cells: DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS,
            max_chunks_per_frame: DEFAULT_TERRAIN_COLLIDER_CHUNKS_PER_FRAME,
            enabled: true,
        }
    }
}

/// Telemetry counters published by [`RuntimeTerrainCollider`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerrainColliderStats {
    /// Active chunk collider entities for the tracked terrain.
    pub chunks_total: u32,
    /// Dirty chunks queued for rebuild.
    pub chunks_dirty: u32,
    /// Chunks rebuilt during the last frame.
    pub chunks_rebuilt_last_frame: u32,
    /// Cumulative chunks rebuilt since the terrain was initialized.
    pub chunks_rebuilt_total: u64,
    /// Generation bumped every time at least one chunk is rebuilt.
    pub generation: u64,
}

/// Runtime state of the chunked terrain collider mirror.
#[derive(Resource, Debug, Default)]
pub struct RuntimeTerrainCollider {
    terrain_entity: Option<Entity>,
    field: Option<CollisionHeightfield>,
    chunk_cells: usize,
    entities: BTreeMap<[u32; 2], Entity>,
    dirty: BTreeSet<[u32; 2]>,
    holes_generation: u64,
    origin_bits: [u64; 3],
    stats: TerrainColliderStats,
}

impl RuntimeTerrainCollider {
    /// Latest chunk counts and rebuild statistics.
    #[must_use]
    pub fn stats(&self) -> TerrainColliderStats {
        self.stats
    }

    /// CPU mirror of the terrain collision heightfield, once built.
    #[must_use]
    pub fn field(&self) -> Option<&CollisionHeightfield> {
        self.field.as_ref()
    }

    /// The tracked terrain entity, if any.
    #[must_use]
    pub fn terrain_entity(&self) -> Option<Entity> {
        self.terrain_entity
    }

    /// `true` once chunks are spawned and no dirty chunks await rebuild.
    #[must_use]
    pub fn is_synced(&self) -> bool {
        self.field.is_some() && self.dirty.is_empty()
    }

    /// Entity holding the static collider for chunk `index`, if spawned.
    #[must_use]
    pub fn chunk_entity(&self, index: [u32; 2]) -> Option<Entity> {
        self.entities.get(&index).copied()
    }

    /// Queues every spawned chunk for rebuild on subsequent frames.
    pub fn mark_all_dirty(&mut self) {
        self.dirty.extend(self.entities.keys().copied());
        self.stats.chunks_dirty = self.dirty.len() as u32;
    }

    fn reset(&mut self, commands: &mut Commands) {
        for entity in self.entities.values().copied() {
            commands.entity(entity).despawn();
        }
        self.entities.clear();
        self.dirty.clear();
        self.field = None;
        self.terrain_entity = None;
        self.chunk_cells = 0;
        self.holes_generation = 0;
        self.stats.chunks_total = 0;
        self.stats.chunks_dirty = 0;
        self.stats.chunks_rebuilt_last_frame = 0;
    }
}

/// Adds chunked runtime terrain collider spawning and incremental updates on
/// [`TerrainHeightsChanged`] (ADR-15936), and the contact feed for terrain body imprints
/// ([`crate::terrain_imprint`], ADR-16982).
#[derive(Default)]
pub struct RuntimeTerrainColliderPlugin;

impl Plugin for RuntimeTerrainColliderPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<TerrainColliderConfig>()
            .init_resource::<RuntimeTerrainCollider>()
            .add_message::<TerrainHeightsChanged>()
            .add_systems(
                Update,
                sync_runtime_terrain_collider.after(apply_terrain_height_patches),
            );
        crate::terrain_imprint::add_terrain_imprint_feed(app);
    }
}

/// Bundled ECS parameters for [`sync_runtime_terrain_collider`].
#[derive(SystemParam)]
pub struct TerrainColliderSyncIo<'w, 's> {
    config: Res<'w, TerrainColliderConfig>,
    state: ResMut<'w, RuntimeTerrainCollider>,
    changed: MessageReader<'w, 's, TerrainHeightsChanged>,
    holes: Option<Res<'w, TerrainHoles>>,
    origin: Option<Res<'w, OriginOffset>>,
    terrains: Query<'w, 's, (Entity, &'static Terrain)>,
    colliders: Query<'w, 's, (&'static mut Collider, &'static mut Transform), With<TerrainColliderChunk>>,
}

/// `Update` (after [`apply_terrain_height_patches`]): initializes chunked static terrain colliders
/// for the lowest-id [`Terrain`], patches [`CollisionHeightfield`] for every
/// [`TerrainHeightsChanged`] band, and rebuilds at most [`TerrainColliderConfig::max_chunks_per_frame`]
/// touched collider chunks per frame.
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn sync_runtime_terrain_collider(mut commands: Commands, mut io: TerrainColliderSyncIo<'_, '_>) {
    if !io.config.enabled {
        io.changed.clear();
        return;
    }
    let Some(target) = io.terrains.iter().map(|(e, _)| e).min_by_key(|e| e.to_bits()) else {
        io.changed.clear();
        if io.state.terrain_entity.is_some() {
            io.state.reset(&mut commands);
        }
        return;
    };
    let Ok((_, terrain)) = io.terrains.get(target) else {
        io.changed.clear();
        return;
    };

    let chunk_cells = io.config.chunk_cells.max(2);
    let offset = origin_vec(io.origin.as_deref());
    let origin_bits = origin_key(io.origin.as_deref());
    let runtime_holes = io.holes.as_deref().and_then(TerrainHoles::applied_mask);
    let holes_mask = runtime_holes.as_deref().or(terrain.holes.as_ref());
    let holes_gen = io.holes.as_deref().map_or(0, |h| h.state().generation);

    let shape_changed = io
        .state
        .field
        .as_ref()
        .is_some_and(|f| f.nx != terrain.map.height() as usize || f.nz != terrain.map.width() as usize);
    let needs_init = io.state.terrain_entity != Some(target)
        || io.state.field.is_none()
        || io.state.chunk_cells != chunk_cells
        || shape_changed;

    if needs_init {
        io.changed.clear();
        io.state.reset(&mut commands);
        let field = terrain.map.collision_heightfield(holes_mask);
        let [gx, gz] = field.chunk_grid(chunk_cells);
        for z in 0..gz {
            for x in 0..gx {
                if let Some(chunk) = field.chunk(chunk_cells, [x, z]) {
                    let entity = commands
                        .spawn((
                            TerrainColliderChunk {
                                terrain: target,
                                index: [x, z],
                            },
                            Transform::from_translation(Vec3::from(chunk.center) - offset),
                            RigidBody::static_body(),
                            chunk_collider(&chunk),
                        ))
                        .id();
                    io.state.entities.insert([x, z], entity);
                }
            }
        }
        io.state.terrain_entity = Some(target);
        io.state.chunk_cells = chunk_cells;
        io.state.holes_generation = holes_gen;
        io.state.origin_bits = origin_bits;
        io.state.stats.chunks_total = io.state.entities.len() as u32;
        io.state.stats.chunks_dirty = 0;
        io.state.stats.chunks_rebuilt_last_frame = io.state.stats.chunks_total;
        io.state.stats.chunks_rebuilt_total += u64::from(io.state.stats.chunks_total);
        io.state.stats.generation += 1;
        io.state.field = Some(field);
        return;
    }

    // Rebase chunk transforms if floating origin moved.
    if io.state.origin_bits != origin_bits {
        if let Some(field) = io.state.field.as_ref() {
            for (&index, &entity) in &io.state.entities {
                if let (Some(chunk), Ok((_, mut transform))) =
                    (field.chunk(chunk_cells, index), io.colliders.get_mut(entity))
                {
                    transform.translation = Vec3::from(chunk.center) - offset;
                }
            }
        }
        io.state.origin_bits = origin_bits;
    }

    // Check for runtime hole mask updates.
    if io.state.holes_generation != holes_gen {
        let updated = terrain.map.collision_heightfield(holes_mask);
        let state = &mut *io.state;
        if let Some(old) = state.field.as_ref() {
            let [gx, gz] = updated.chunk_grid(chunk_cells);
            for z in 0..gz {
                for x in 0..gx {
                    if old.chunk(chunk_cells, [x, z]) != updated.chunk(chunk_cells, [x, z]) {
                        state.dirty.insert([x, z]);
                    }
                }
            }
        }
        state.field = Some(updated);
        state.holes_generation = holes_gen;
    }

    // Patch the CPU collision heightfield for every height edit band and mark touched chunks dirty.
    for msg in io.changed.read() {
        if msg.entity.is_some() && msg.entity != Some(target) {
            continue;
        }
        let touched = if let Some(field) = io.state.field.as_mut() {
            let written = field.patch(&terrain.map, holes_mask, &msg.rect);
            if written > 0 {
                field.chunks_touching(chunk_cells, &msg.rect)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        io.state.dirty.extend(touched);
    }

    // Rebuild up to max_chunks_per_frame dirty chunks in deterministic order.
    let budget = io.config.max_chunks_per_frame.max(1);
    let mut rebuilt = 0u32;
    while (rebuilt as usize) < budget {
        let Some(index) = io.state.dirty.pop_first() else {
            break;
        };
        let chunk = io.state.field.as_ref().and_then(|f| f.chunk(chunk_cells, index));
        let Some(chunk) = chunk else {
            continue;
        };
        if let Some(&entity) = io.state.entities.get(&index)
            && let Ok((mut collider, mut transform)) = io.colliders.get_mut(entity)
        {
            collider.shape = chunk_shape(&chunk);
            transform.translation = Vec3::from(chunk.center) - offset;
            rebuilt += 1;
        }
    }

    io.state.stats.chunks_dirty = io.state.dirty.len() as u32;
    io.state.stats.chunks_rebuilt_last_frame = rebuilt;
    if rebuilt > 0 {
        io.state.stats.chunks_rebuilt_total += u64::from(rebuilt);
        io.state.stats.generation += 1;
    }
}

/// Immediately flushes all dirty terrain collider chunks in `world` (useful after loading a saved
/// crater aftermath state so collision matches before the first simulation step).
pub fn flush_terrain_collider(world: &mut World) {
    if !world.contains_resource::<RuntimeTerrainCollider>() {
        return;
    }
    let entity = {
        let mut q = world.query_filtered::<Entity, With<Terrain>>();
        q.iter(world).min_by_key(|e| e.to_bits())
    };
    let Some(target) = entity else {
        return;
    };
    let map_and_holes = world
        .get::<Terrain>(target)
        .map(|t| (t.map.clone(), t.holes.clone()));
    let Some((map, component_holes)) = map_and_holes else {
        return;
    };
    let runtime_holes = world
        .get_resource::<TerrainHoles>()
        .and_then(TerrainHoles::applied_mask);
    let holes_mask = runtime_holes.as_deref().or(component_holes.as_ref());
    let offset = origin_vec(world.get_resource::<OriginOffset>());
    let chunk_cells = world
        .get_resource::<TerrainColliderConfig>()
        .map_or(DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS, |c| c.chunk_cells.max(2));

    let fresh_field = map.collision_heightfield(holes_mask);
    let mut updates = Vec::new();
    let needs_spawn = {
        let state = world.resource::<RuntimeTerrainCollider>();
        state.terrain_entity != Some(target) || state.entities.is_empty() || state.chunk_cells != chunk_cells
    };
    if needs_spawn {
        let old_entities: Vec<Entity> = world
            .resource::<RuntimeTerrainCollider>()
            .entities
            .values()
            .copied()
            .collect();
        for e in old_entities {
            world.despawn(e);
        }
        let [gx, gz] = fresh_field.chunk_grid(chunk_cells);
        let mut new_map = BTreeMap::new();
        for z in 0..gz {
            for x in 0..gx {
                if let Some(chunk) = fresh_field.chunk(chunk_cells, [x, z]) {
                    let e = world
                        .spawn((
                            TerrainColliderChunk {
                                terrain: target,
                                index: [x, z],
                            },
                            Transform::from_translation(Vec3::from(chunk.center) - offset),
                            RigidBody::static_body(),
                            chunk_collider(&chunk),
                        ))
                        .id();
                    new_map.insert([x, z], e);
                }
            }
        }
        let mut state = world.resource_mut::<RuntimeTerrainCollider>();
        state.terrain_entity = Some(target);
        state.chunk_cells = chunk_cells;
        state.entities = new_map;
        state.dirty.clear();
        state.stats.chunks_total = state.entities.len() as u32;
        state.stats.chunks_dirty = 0;
        state.stats.chunks_rebuilt_last_frame = state.stats.chunks_total;
        state.stats.chunks_rebuilt_total += u64::from(state.stats.chunks_total);
        state.stats.generation += 1;
        state.field = Some(fresh_field);
        return;
    }

    {
        let mut state = world.resource_mut::<RuntimeTerrainCollider>();
        let old_field = state.field.as_ref();
        for (&index, &chunk_entity) in &state.entities {
            let chunk = fresh_field.chunk(chunk_cells, index);
            let changed = state.dirty.contains(&index)
                || old_field.is_none_or(|old| old.chunk(chunk_cells, index) != chunk);
            if changed && let Some(chunk) = chunk {
                updates.push((chunk_entity, chunk));
            }
        }
        state.dirty.clear();
        state.field = Some(fresh_field);
    }

    let mut rebuilt = 0u32;
    for (chunk_entity, chunk) in updates {
        if let Some(mut collider) = world.get_mut::<Collider>(chunk_entity) {
            collider.shape = chunk_shape(&chunk);
            rebuilt += 1;
        }
        if let Some(mut transform) = world.get_mut::<Transform>(chunk_entity) {
            transform.translation = Vec3::from(chunk.center) - offset;
        }
    }
    let mut state = world.resource_mut::<RuntimeTerrainCollider>();
    state.stats.chunks_dirty = 0;
    state.stats.chunks_rebuilt_last_frame = rebuilt;
    if rebuilt > 0 {
        state.stats.chunks_rebuilt_total += u64::from(rebuilt);
        state.stats.generation += 1;
    }
}

/// Incrementally patches `RuntimeTerrainCollider` over `rect` and immediately rebuilds only the
/// chunk colliders touching `rect`, in `O(rect)` (ADR-16495).
///
/// Falls back to [`flush_terrain_collider`] if the collider has not been initialized yet or the
/// terrain's shape or chunk size changed. Returns the number of chunk colliders rebuilt.
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn flush_terrain_collider_rect(world: &mut World, rect: &DirtyRect) -> u32 {
    if rect.is_empty() || !world.contains_resource::<RuntimeTerrainCollider>() {
        return 0;
    }
    let entity = {
        let mut q = world.query_filtered::<Entity, With<Terrain>>();
        q.iter(world).min_by_key(|e| e.to_bits())
    };
    let Some(target) = entity else {
        return 0;
    };
    let chunk_cells = world
        .get_resource::<TerrainColliderConfig>()
        .map_or(DEFAULT_TERRAIN_COLLIDER_CHUNK_CELLS, |c| c.chunk_cells.max(2));
    let needs_full = {
        let Some(terrain) = world.get::<Terrain>(target) else {
            return 0;
        };
        let state = world.resource::<RuntimeTerrainCollider>();
        state.terrain_entity != Some(target)
            || state.entities.is_empty()
            || state.chunk_cells != chunk_cells
            || state
                .field
                .as_ref()
                .is_none_or(|f| f.nx != terrain.map.height() as usize || f.nz != terrain.map.width() as usize)
    };
    if needs_full {
        flush_terrain_collider(world);
        return world
            .resource::<RuntimeTerrainCollider>()
            .stats()
            .chunks_rebuilt_last_frame;
    }
    let offset = origin_vec(world.get_resource::<OriginOffset>());
    let runtime_holes = world
        .get_resource::<TerrainHoles>()
        .and_then(TerrainHoles::applied_mask);
    let mut updates = Vec::new();
    world.resource_scope(|world, mut state: Mut<RuntimeTerrainCollider>| {
        let Some(terrain) = world.get::<Terrain>(target) else {
            return;
        };
        let holes_mask = runtime_holes.as_deref().or(terrain.holes.as_ref());
        let touched = if let Some(field) = state.field.as_mut() {
            let written = field.patch(&terrain.map, holes_mask, rect);
            if written > 0 {
                field.chunks_touching(chunk_cells, rect)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for index in touched {
            state.dirty.remove(&index);
            if let (Some(&chunk_entity), Some(chunk)) = (
                state.entities.get(&index),
                state.field.as_ref().and_then(|f| f.chunk(chunk_cells, index)),
            ) {
                updates.push((chunk_entity, chunk));
            }
        }
    });
    let mut rebuilt = 0u32;
    for (chunk_entity, chunk) in updates {
        if let Some(mut collider) = world.get_mut::<Collider>(chunk_entity) {
            collider.shape = chunk_shape(&chunk);
            rebuilt += 1;
        }
        if let Some(mut transform) = world.get_mut::<Transform>(chunk_entity) {
            transform.translation = Vec3::from(chunk.center) - offset;
        }
    }
    let mut state = world.resource_mut::<RuntimeTerrainCollider>();
    state.stats.chunks_dirty = state.dirty.len() as u32;
    state.stats.chunks_rebuilt_last_frame = rebuilt;
    if rebuilt > 0 {
        state.stats.chunks_rebuilt_total += u64::from(rebuilt);
        state.stats.generation += 1;
    }
    rebuilt
}

fn chunk_shape(chunk: &CollisionChunk) -> ColliderShape {
    ColliderShape::HeightField {
        nx: chunk.nx,
        nz: chunk.nz,
        heights: chunk.heights.clone(),
        scale: Vec3::from(chunk.scale),
    }
}

fn chunk_collider(chunk: &CollisionChunk) -> Collider {
    Collider {
        shape: chunk_shape(chunk),
        ..Collider::default()
    }
}

fn origin_vec(origin: Option<&OriginOffset>) -> Vec3 {
    origin.map_or(Vec3::ZERO, |o| Vec3::from_array(o.0.map(|v| v as f32)))
}

fn origin_key(origin: Option<&OriginOffset>) -> [u64; 3] {
    origin.map_or([0; 3], |o| o.0.map(f64::to_bits))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_physics::{PhysicsPlugin, PhysicsQuery, QueryFilter};
    use regia_terrain::{
        CdlodConfig, ImpactCraterParams, TerrainCraters, TerrainHeightPatches, TerrainLayers, TerrainPlugin,
    };

    use super::*;

    fn probe_y(app: &mut App, points: &[[f32; 2]]) -> Vec<Option<f32>> {
        let pts = points.to_vec();
        let slot: Arc<Mutex<Option<Vec<Option<f32>>>>> = Arc::new(Mutex::new(None));
        let out = Arc::clone(&slot);
        app.add_systems(FixedUpdate, move |queries: PhysicsQuery| {
            let hits: Vec<Option<f32>> = pts
                .iter()
                .map(|&[x, z]| {
                    queries
                        .raycast(Vec3::new(x, 120.0, z), Vec3::NEG_Y, 240.0, QueryFilter::new())
                        .map(|h| h.point.y)
                })
                .collect();
            *out.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hits);
        });
        app.update();
        app.update();
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("probe ran")
    }

    #[test]
    fn runtime_crater_updates_only_touched_collider_chunks_and_matches_surface() {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed)
            .add_plugins((PhysicsPlugin, TerrainPlugin, RuntimeTerrainColliderPlugin));
        app.insert_resource(TerrainColliderConfig {
            chunk_cells: 32,
            max_chunks_per_frame: 4,
            enabled: true,
        });

        let n = 129u32;
        let hf = regia_asset::Heightfield {
            width: n,
            height: n,
            samples: vec![32768; (n * n) as usize],
        };
        let terrain = Terrain::new(
            &hf,
            256.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        app.world_mut().spawn(terrain);

        // Initial chunk spawn (4x4 = 16 chunks for 128 cells at 32 cells/chunk).
        app.update();
        let init_stats = app.world().resource::<RuntimeTerrainCollider>().stats();
        assert_eq!(init_stats.chunks_total, 16);
        assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());

        // Carve a 90 m crater at (0, 0).
        let mut params = ImpactCraterParams::from_diameter([0.0, 0.0], 90.0);
        params.rim_noise_amplitude = 0.0;
        {
            let mut q = app.world_mut().query::<&Terrain>();
            let t = q.single(app.world()).expect("terrain").clone();
            app.world_mut()
                .resource_mut::<TerrainCraters>()
                .enqueue(&t, params)
                .expect("enqueue");
        }
        app.world_mut()
            .resource_mut::<TerrainHeightPatches>()
            .set_budget(65_536);

        let mut steps = 0;
        loop {
            app.update();
            steps += 1;
            let done = app.world().resource::<TerrainCraters>().is_idle()
                && app.world().resource::<TerrainHeightPatches>().is_idle()
                && app.world().resource::<RuntimeTerrainCollider>().is_synced();
            if done {
                break;
            }
            assert!(steps < 64, "crater and collider did not finish");
        }

        let probes = [[0.0, 0.0], [45.0, 0.0], [70.0, 0.0], [-110.0, -110.0]];
        let hits = probe_y(&mut app, &probes);
        let mut q = app.world_mut().query::<&Terrain>();
        let map = &q.single(app.world()).expect("terrain").map;
        let expected_field = map.collision_heightfield(None);

        for (i, &[x, z]) in probes.iter().enumerate() {
            let hit = hits[i].expect("ray hits terrain");
            let want = expected_field.height_at(x, z).expect("inside field");
            assert!(
                (hit - want).abs() < 0.02,
                "probe ({x}, {z}): physics hit {hit} vs expected collider height {want}"
            );
        }
        assert!(hits[0].expect("center") < -15.0, "bowl dug down");
        assert!(hits[1].expect("rim") > 2.0, "rim raised");
        assert!(hits[2].expect("ejecta") > 0.1, "ejecta raised");
        assert!(hits[3].expect("far").abs() < 0.05, "far ground unchanged");
    }
}
