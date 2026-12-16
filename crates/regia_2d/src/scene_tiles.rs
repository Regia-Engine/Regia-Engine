// SPDX-License-Identifier: MPL-2.0
//! Runtime spawning of prefab/scene tiles (`TileDef::scene`, ADR-12509, ADR-14153).
//!
//! When a [`TileMap`] entity's loaded map contains painted cells whose tile definition names a
//! `scene` (a relative `.prefab.ron` path), [`sync_scene_tiles`] instantiates that prefab as a
//! child of the `TileMap` entity at each cell's map-local center, rotated and mirrored from the
//! cell's flip bits ([`scene_tile_transform`]).
//!
//! Prefab paths resolve relative to the map's asset path ([`resolve_scene_tile_path`]) and look up
//! their template id in [`SceneTilePrefabs`] first, then [`AssetServer::id_for_path`], instantiating
//! through [`PrefabLibrary`]. When the map is edited, reloaded, hidden, or despawned, spawned
//! instances reconcile automatically. A template whose nesting is still loading is picked up when
//! the last prefab it nests is registered; a template that fails to instantiate is reported once
//! per pass and tried again only when the map, its assets or the prefab table changes.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use regia_asset::AssetServer;
use regia_core::id::Guid;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::components::EntityGuid;
use regia_scene::format::{PrefabInstanceData, SceneAssetRef};
use regia_scene::prefab::{PrefabLibrary, derived_guid, instantiate_prefab};
use regia_scene::spawn::SpawnOptions;
use regia_scene::{GlobalTransform, Transform};

use crate::sprite::{SpriteAssets, TileMap};
use crate::tilemap::{SceneTilePlacement, TileOrientation};

/// Maximum scene-tile instances spawned for a single [`TileMap`] entity.
pub const MAX_SCENE_TILE_INSTANCES: usize = 4_096;

/// Marker component placed on the root entity spawned for a painted scene tile.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct SceneTileInstance {
    /// The owning [`TileMap`] entity.
    pub tilemap: Entity,
    /// The layer index in the tile map.
    pub layer: usize,
    /// Cell column.
    pub x: u32,
    /// Cell row (0 = top).
    pub y: u32,
    /// Raw GID of the painted cell (flip bits included).
    pub raw_gid: u32,
    /// Resolved asset path of the scene/prefab.
    pub scene: String,
    /// Orientation derived from the cell's flip bits.
    pub orientation: TileOrientation,
}

/// Direct path-to-prefab-id table for [`sync_scene_tiles`] (optional).
///
/// Games and tests without an [`AssetServer`] manifest can register resolved or map-relative prefab
/// paths here so [`sync_scene_tiles`] finds templates in [`PrefabLibrary`]. When an [`AssetServer`]
/// is present, paths not listed here fall back to [`AssetServer::id_for_path`].
#[derive(Resource, Default, Debug)]
pub struct SceneTilePrefabs {
    by_path: HashMap<String, Guid>,
    revision: u64,
}

impl SceneTilePrefabs {
    /// Registers a prefab `Guid` for `path` (normalized with `/` separators).
    pub fn insert(&mut self, path: impl Into<String>, prefab: Guid) {
        let normalized = path.into().replace('\\', "/");
        self.by_path.insert(normalized, prefab);
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Removes `path`; returns `true` when it was registered.
    pub fn remove(&mut self, path: &str) -> bool {
        let normalized = path.replace('\\', "/");
        let removed = self.by_path.remove(&normalized).is_some();
        if removed {
            self.revision = self.revision.wrapping_add(1).max(1);
        }
        removed
    }

    /// Looks up a registered prefab id by path.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<Guid> {
        self.by_path.get(path).copied()
    }
}

/// Resolves a map-relative `scene` path against `map_path`, normalizing `.` and `..`.
///
/// Returns `None` when `scene` is empty, absolute, contains a drive/scheme separator `:`, or steps
/// above the asset root with `..`.
#[must_use]
pub fn resolve_scene_tile_path(map_path: &str, scene: &str) -> Option<String> {
    if scene.is_empty() || scene.starts_with('/') || scene.starts_with('\\') || scene.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    let map_norm = map_path.replace('\\', "/");
    if let Some((dir, _)) = map_norm.rsplit_once('/') {
        for segment in dir.split('/') {
            match segment {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                other => parts.push(other),
            }
        }
    }
    let scene_norm = scene.replace('\\', "/");
    for segment in scene_norm.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Map-local [`Transform`] for a [`SceneTilePlacement`].
///
/// Mirrors left-to-right first (`scale.x = -1.0` when `mirrored`), then rotates around +Z by
/// [`TileOrientation::world_rotation`], then translates to the cell center at depth `z`. A
/// mirrored tile is a negative `scale.x` on the instance root: sprites of the prefab flip, and a
/// 3D mesh renders with reversed winding.
#[must_use]
pub fn scene_tile_transform(placement: &SceneTilePlacement, z: f32) -> Transform {
    Transform {
        translation: Vec3::new(placement.center[0], placement.center[1], z),
        rotation: Quat::from_rotation_z(placement.orientation.world_rotation()),
        scale: if placement.orientation.mirrored {
            Vec3::new(-1.0, 1.0, 1.0)
        } else {
            Vec3::ONE
        },
    }
}

/// A scene tile that waits for a prefab that is not registered yet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UnresolvedScene {
    /// The scene path resolved against the map's asset path.
    resolved: String,
    /// The tile's `scene` path as the tileset names it (map-relative): a [`SceneTilePrefabs`]
    /// entry may be registered under this key alone, so the readiness check needs it too.
    raw: String,
}

impl UnresolvedScene {
    fn new(resolved: &str, raw: &str) -> Self {
        Self {
            resolved: resolved.to_owned(),
            raw: raw.to_owned(),
        }
    }
}

/// Cached reconciliation state for one [`TileMap`] entity.
#[derive(Debug, Default)]
struct MapSyncEntry {
    map_path: String,
    visible: bool,
    assets_revision: u64,
    prefabs_revision: u64,
    /// `(layer, x, y)` -> `(raw_gid, resolved_scene_path, spawned_root_entity)`.
    spawned: BTreeMap<(usize, u32, u32), (u32, String, Entity)>,
    /// Scene tiles whose template, or a prefab it nests, is not registered yet. Each one is
    /// checked against the library every frame and the map syncs again when its nesting is
    /// complete.
    unresolved: BTreeSet<UnresolvedScene>,
}

/// Per-world bookkeeping for [`sync_scene_tiles`].
#[derive(Resource, Default, Debug)]
pub(crate) struct SceneTileSyncState {
    maps: HashMap<Entity, MapSyncEntry>,
}

fn resolve_prefab_guid(world: &World, resolved: &str, raw_scene: &str) -> Option<Guid> {
    if let Some(prefabs) = world.get_resource::<SceneTilePrefabs>()
        && let Some(id) = prefabs.get(resolved).or_else(|| prefabs.get(raw_scene))
    {
        return Some(id);
    }
    if let Some(server) = world.get_resource::<AssetServer>() {
        if let Some(id) = server.id_for_path(resolved) {
            return Some(id.0);
        }
        if let Some(id) = server.id_for_path(&format!("assets/{resolved}")) {
            return Some(id.0);
        }
        if let Some(id) = server.id_for_path(raw_scene) {
            return Some(id.0);
        }
    }
    None
}

/// Whether any scene tile in `unresolved` can now be instantiated: its template (found through
/// the same resolved and map-relative paths as the first pass) and every prefab it nests are
/// registered. A root that is registered while an inner prefab is still missing is not ready, so
/// the map is not rescanned for it.
fn any_unresolved_now_ready(world: &World, unresolved: &BTreeSet<UnresolvedScene>) -> bool {
    unresolved.iter().any(|scene| unresolved_now_ready(world, scene))
}

/// Whether the prefab nesting of one waiting scene tile is registered.
fn unresolved_now_ready(world: &World, scene: &UnresolvedScene) -> bool {
    let Some(library) = world.get_resource::<PrefabLibrary>() else {
        return false;
    };
    resolve_prefab_guid(world, &scene.resolved, &scene.raw)
        .is_some_and(|guid| library.first_missing(guid).is_none())
}

fn cell_guid(map_guid: Guid, layer: usize, x: u32, y: u32, raw_gid: u32) -> Guid {
    let key = ((layer as u128) << 96) | (u128::from(x) << 64) | (u128::from(y) << 32) | u128::from(raw_gid);
    derived_guid(map_guid, key)
}

/// `PostUpdate`: reconciles spawned prefab instances for every [`TileMap`] entity whose loaded map
/// contains scene tiles (`TileDef::scene`).
///
/// Runs in O(active tilemaps) when nothing changed. When a tilemap loads, edits, toggles
/// visibility, or despawns, this spawns new scene-tile prefabs as children of the `TileMap` entity
/// and despawns stale ones. A pass also runs for a map when one of its not-yet-instantiable
/// scene tiles becomes ready (its whole prefab nesting is registered); a tile whose template
/// failed to instantiate waits for the next pass that an edit or reload starts.
#[tracing::instrument(skip_all)]
pub fn sync_scene_tiles(world: &mut World) {
    let assets_revision = world
        .get_resource::<SpriteAssets>()
        .map_or(0, |assets| assets.revision);
    let prefabs_revision = world
        .get_resource::<SceneTilePrefabs>()
        .map_or(0, |prefabs| prefabs.revision);

    let live_maps: Vec<(Entity, String, bool, Option<GlobalTransform>, Guid)> = {
        let mut query = world.query::<(Entity, &TileMap, Option<&GlobalTransform>, Option<&EntityGuid>)>();
        query
            .iter(world)
            .map(|(entity, map, global, guid)| {
                let map_guid = guid
                    .map(|g| g.0)
                    .filter(|g| !g.is_nil())
                    .unwrap_or_else(|| Guid::from_u128(entity.to_bits() as u128 | 1));
                (entity, map.map.clone(), map.visible, global.copied(), map_guid)
            })
            .collect()
    };
    let live_set: BTreeSet<Entity> = live_maps.iter().map(|(e, ..)| *e).collect();

    let mut state = world.remove_resource::<SceneTileSyncState>().unwrap_or_default();

    // Despawn instances belonging to despawned TileMap entities.
    let stale_maps: Vec<Entity> = state
        .maps
        .keys()
        .copied()
        .filter(|entity| !live_set.contains(entity))
        .collect();
    for map_entity in stale_maps {
        if let Some(entry) = state.maps.remove(&map_entity) {
            for (_, _, child) in entry.spawned.into_values() {
                if world.get_entity(child).is_ok() {
                    world.despawn(child);
                }
            }
        }
    }

    for (map_entity, map_path, visible, map_global, map_guid) in live_maps {
        let needs_sync = match state.maps.get(&map_entity) {
            None => true,
            Some(entry) => {
                entry.map_path != map_path
                    || entry.visible != visible
                    || entry.assets_revision != assets_revision
                    || entry.prefabs_revision != prefabs_revision
                    || any_unresolved_now_ready(world, &entry.unresolved)
            }
        };
        if !needs_sync {
            continue;
        }

        let placements: Vec<SceneTilePlacement> = if visible && !map_path.is_empty() {
            world
                .get_resource::<SpriteAssets>()
                .and_then(|assets| assets.tilemap(&map_path))
                .map(|loaded| loaded.map.scene_tiles())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let entry = state.maps.entry(map_entity).or_default();
        entry.map_path.clone_from(&map_path);
        entry.visible = visible;
        entry.assets_revision = assets_revision;
        entry.prefabs_revision = prefabs_revision;
        entry.unresolved.clear();

        if placements.len() > MAX_SCENE_TILE_INSTANCES {
            tracing::warn!(
                target: "regia_2d",
                map = %map_path,
                count = placements.len(),
                cap = MAX_SCENE_TILE_INSTANCES,
                "tilemap scene tile count exceeds cap; extra placements skipped"
            );
        }

        let mut desired: BTreeMap<(usize, u32, u32), (SceneTilePlacement, String)> = BTreeMap::new();
        for placement in placements.into_iter().take(MAX_SCENE_TILE_INSTANCES) {
            let Some(resolved) = resolve_scene_tile_path(&map_path, &placement.scene) else {
                tracing::warn!(
                    target: "regia_2d",
                    map = %map_path,
                    scene = %placement.scene,
                    "scene tile path could not be resolved safely"
                );
                continue;
            };
            desired.insert((placement.layer, placement.x, placement.y), (placement, resolved));
        }

        // Remove cells that disappeared, changed GID/scene, or whose entity was despawned externally.
        let mut to_remove = Vec::new();
        for (&key, (old_gid, old_scene, child)) in &entry.spawned {
            let alive = world.get_entity(*child).is_ok();
            let matches = desired
                .get(&key)
                .is_some_and(|(p, r)| p.raw_gid == *old_gid && r == old_scene);
            if !alive || !matches {
                to_remove.push(key);
            }
        }
        for key in to_remove {
            if let Some((_, _, child)) = entry.spawned.remove(&key)
                && world.get_entity(child).is_ok()
            {
                world.despawn(child);
            }
        }

        // Spawn missing cells when their prefab template is loaded.
        let has_library = world.get_resource::<PrefabLibrary>().is_some();
        if !has_library {
            for (placement, resolved) in desired.values() {
                entry
                    .unresolved
                    .insert(UnresolvedScene::new(resolved, &placement.scene));
            }
            continue;
        }

        for (key, (placement, resolved)) in desired {
            if entry.spawned.contains_key(&key) {
                continue;
            }
            let Some(prefab_guid) = resolve_prefab_guid(world, &resolved, &placement.scene) else {
                entry
                    .unresolved
                    .insert(UnresolvedScene::new(&resolved, &placement.scene));
                continue;
            };
            let ready = world
                .resource::<PrefabLibrary>()
                .first_missing(prefab_guid)
                .is_none();
            if !ready {
                entry
                    .unresolved
                    .insert(UnresolvedScene::new(&resolved, &placement.scene));
                continue;
            }
            let local_tf = scene_tile_transform(&placement, 0.0);
            let global_tf = map_global.map_or_else(
                || GlobalTransform(local_tf.compute_affine()),
                |parent| parent.mul_transform(&local_tf),
            );
            let root_guid = cell_guid(
                map_guid,
                placement.layer,
                placement.x,
                placement.y,
                placement.raw_gid,
            );
            let child = world
                .spawn((
                    EntityGuid(root_guid),
                    ChildOf(map_entity),
                    local_tf,
                    global_tf,
                    SceneTileInstance {
                        tilemap: map_entity,
                        layer: placement.layer,
                        x: placement.x,
                        y: placement.y,
                        raw_gid: placement.raw_gid,
                        scene: resolved.clone(),
                        orientation: placement.orientation,
                    },
                ))
                .id();
            let instance_data = PrefabInstanceData::plain(SceneAssetRef::new(prefab_guid));
            match instantiate_prefab(world, &instance_data, child, &SpawnOptions::default(), 0) {
                Ok(_) => {
                    // Keep the cell's oriented transform authoritative over any root Transform
                    // authored inside the prefab template.
                    if let Ok(mut entity_mut) = world.get_entity_mut(child) {
                        entity_mut.insert((local_tf, global_tf));
                    }
                    entry.spawned.insert(key, (placement.raw_gid, resolved, child));
                }
                Err(err) => {
                    // Not retried until the map, its assets or the prefab table changes (each
                    // starts a new pass): a template that fails once, such as a nesting cycle,
                    // would otherwise spawn, fail and warn again every frame.
                    tracing::warn!(
                        target: "regia_2d",
                        map = %map_path,
                        scene = %resolved,
                        error = %err,
                        "failed to instantiate scene tile prefab"
                    );
                    if world.get_entity(child).is_ok() {
                        world.despawn(child);
                    }
                }
            }
        }
    }

    world.insert_resource(state);
}

#[cfg(test)]
mod tests {
    use regia_ecs::reflect::TypeRegistry;
    use regia_scene::format::{PrefabInstanceData, SceneAssetRef, SceneEntity, SceneFile};
    use regia_scene::prefab::PrefabTemplate;

    use super::*;

    #[test]
    fn resolves_relative_scene_tile_paths_and_rejects_escapes() {
        assert_eq!(
            resolve_scene_tile_path("assets/maps/level.tilemap.ron", "props/door.prefab.ron").as_deref(),
            Some("assets/maps/props/door.prefab.ron")
        );
        assert_eq!(
            resolve_scene_tile_path("assets/maps/level.tilemap.ron", "../prefabs/torch.prefab.ron")
                .as_deref(),
            Some("assets/prefabs/torch.prefab.ron")
        );
        assert_eq!(
            resolve_scene_tile_path("level.tilemap.ron", "door.prefab.ron").as_deref(),
            Some("door.prefab.ron")
        );
        assert_eq!(resolve_scene_tile_path("maps/level.tilemap.ron", ""), None);
        assert_eq!(
            resolve_scene_tile_path("maps/level.tilemap.ron", "/abs/door.prefab.ron"),
            None
        );
        assert_eq!(
            resolve_scene_tile_path("maps/level.tilemap.ron", "../../outside.prefab.ron"),
            None
        );
        assert_eq!(
            resolve_scene_tile_path("maps/level.tilemap.ron", "C:/door.prefab.ron"),
            None
        );
    }

    #[test]
    fn scene_tile_transform_applies_center_rotation_and_mirror() {
        let placement = SceneTilePlacement {
            layer: 0,
            x: 1,
            y: 2,
            raw_gid: 1,
            scene: "door.prefab.ron".into(),
            orientation: TileOrientation {
                quarter_turns: 1,
                mirrored: true,
            },
            center: [24.0, 40.0],
        };
        let tf = scene_tile_transform(&placement, 3.0);
        assert_eq!(tf.translation, Vec3::new(24.0, 40.0, 3.0));
        assert_eq!(tf.scale, Vec3::new(-1.0, 1.0, 1.0));
        // Point (1, 0) mirrored -> (-1, 0), rotated -90 deg (CW) -> (0, 1), translated -> (24, 41).
        let mapped = tf.compute_affine().transform_point3(Vec3::new(1.0, 0.0, 0.0));
        assert!((mapped.x - 24.0).abs() < 1e-4, "mapped = {mapped:?}");
        assert!((mapped.y - 41.0).abs() < 1e-4, "mapped = {mapped:?}");
    }

    /// Bakes a one-entity prefab whose root nests `nested` (nothing when `None`).
    fn nesting_template(asset: Guid, nested: Option<Guid>) -> PrefabTemplate {
        let mut file = SceneFile::new();
        file.entities.push(SceneEntity {
            guid: Guid::from_u128(asset.as_u128() + 1),
            name: Some("Root".into()),
            parent: None,
            components: BTreeMap::new(),
            prefab_instance: nested.map(|id| PrefabInstanceData::plain(SceneAssetRef::new(id))),
        });
        let registry = TypeRegistry::new();
        PrefabTemplate::from_scene_file(asset, &file, &registry).expect("bakes")
    }

    #[test]
    fn an_unresolved_scene_tile_is_ready_once_its_whole_nesting_is_registered() {
        let (root, inner) = (Guid::from_u128(0x5101), Guid::from_u128(0x5102));
        let mut world = World::new();
        world.init_resource::<PrefabLibrary>();
        world.init_resource::<SceneTilePrefabs>();
        world
            .resource_mut::<PrefabLibrary>()
            .insert(nesting_template(root, Some(inner)));
        world
            .resource_mut::<SceneTilePrefabs>()
            .insert("maps/props/nest.prefab.ron", root);
        let unresolved = BTreeSet::from([UnresolvedScene::new(
            "maps/props/nest.prefab.ron",
            "props/nest.prefab.ron",
        )]);

        assert!(
            !any_unresolved_now_ready(&world, &unresolved),
            "the root is registered but the prefab it nests is not: no rescan"
        );

        world
            .resource_mut::<PrefabLibrary>()
            .insert(nesting_template(inner, None));
        assert!(
            any_unresolved_now_ready(&world, &unresolved),
            "the nesting is complete: the map syncs again"
        );
    }

    /// The table may list a prefab under the map-relative path the tileset names and nothing
    /// else: the readiness check has to find it through that key, not only through the resolved
    /// path the first pass queued.
    #[test]
    fn an_unresolved_scene_tile_registered_by_its_map_relative_path_becomes_ready() {
        let (root, inner) = (Guid::from_u128(0x5201), Guid::from_u128(0x5202));
        let mut world = World::new();
        world.init_resource::<PrefabLibrary>();
        world.init_resource::<SceneTilePrefabs>();
        world
            .resource_mut::<PrefabLibrary>()
            .insert(nesting_template(root, Some(inner)));
        world
            .resource_mut::<SceneTilePrefabs>()
            .insert("props/nest.prefab.ron", root);
        let unresolved = BTreeSet::from([UnresolvedScene::new(
            "maps/props/nest.prefab.ron",
            "props/nest.prefab.ron",
        )]);

        assert!(
            !any_unresolved_now_ready(&world, &unresolved),
            "the root is found through its map-relative key, but the prefab it nests is missing"
        );

        world
            .resource_mut::<PrefabLibrary>()
            .insert(nesting_template(inner, None));
        assert!(
            any_unresolved_now_ready(&world, &unresolved),
            "the nesting is complete: the map syncs again"
        );
    }
}
