// SPDX-License-Identifier: MPL-2.0
//! `terrain.scatter_colliders`: bakes the gameplay colliders of a `.scatter.ron` over the world's
//! terrain, edge- or world-anchored (book/agents/terrain-scatter-colliders.md, Q-08, ADR-8029).
//!
//! Read-only: it places the set on the CPU exactly as the drawn field would with the same
//! origin, the instances painted by hand on the terrain (its [`TerrainScatterPaint`]) included,
//! and reports the colliders, their digest and whether the anchor sits on the map's sample
//! lattice (the condition for rocks that do not move when the map grows). A mesh whose cooked glTF
//! carries `collision_*` proxies answers with those, in `authored`, and with no sphere (ADR-17161).

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_asset::AssetServer;
use regia_physics::authored_collision::load_authored_collision;
use regia_physics::mesh_collider::load_mesh_collider;
use regia_terrain::{
    MeshExtent, MeshSeat, PlacementInputs, PlacementOrigin, ScatterError, ScatterSet, SceneryBake,
    SceneryCollider, SceneryColliderSettings, SceneryProxy, Terrain, TerrainScatterPaint, WorldAnchor,
    bake_scenery,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};
use crate::terrain_heights::target_terrain;

/// Most colliders one reply lists (the digest and count always cover all of them).
#[doc(hidden)]
pub const MAX_LISTED: u64 = 4096;
/// Colliders listed when `limit` is absent.
const DEFAULT_LISTED: u64 = 64;

const HINT: &str = "see book/agents/terrain-scatter-colliders.md";

fn coded(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, HINT)
}

fn pair(params: &Value, key: &str) -> Result<Option<[f32; 2]>, RpcError> {
    let Some(v) = params.get(key) else {
        return Ok(None);
    };
    let bad = || RpcError::invalid_params(format!("`{key}` must be [x, z], two finite numbers"));
    let a = v.as_array().filter(|a| a.len() == 2).ok_or_else(bad)?;
    let n = |i: usize| {
        a[i].as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite())
            .ok_or_else(bad)
    };
    Ok(Some([n(0)?, n(1)?]))
}

fn number(params: &Value, key: &str, default: f32, min: f32, max: f32) -> Result<f32, RpcError> {
    match params.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite() && (min..=max).contains(f))
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a number in {min}..={max}"))),
    }
}

/// `{ footprint: [dx, dz], height }`, every value finite and not negative.
fn extent(v: &Value, what: &str) -> Result<MeshExtent, RpcError> {
    let bad = || {
        RpcError::invalid_params(format!(
            "{what} must be {{ footprint: [dx, dz], height }} with finite values >= 0"
        ))
    };
    let footprint = pair(v, "footprint")?.ok_or_else(bad)?;
    let height = v
        .get("height")
        .and_then(Value::as_f64)
        .map(|f| f as f32)
        .ok_or_else(bad)?;
    if !height.is_finite() || height < 0.0 || footprint.iter().any(|f| *f < 0.0) {
        return Err(bad());
    }
    Ok(MeshExtent { footprint, height })
}

/// FNV-1a 64 over `bytes`, continued from `h`.
fn fnv(h: u64, bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(h, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64 over every collider's four millimetre values, little-endian.
fn digest(colliders: &[SceneryCollider]) -> u64 {
    colliders
        .iter()
        .flat_map(|c| [c.x_mm, c.z_mm, c.y_mm, c.r_mm])
        .fold(FNV_START, |h, v| fnv(h, &v.to_le_bytes()))
}

/// The authored collision of every mesh of `set` that has any, by mesh path. A path that is no
/// cooked asset (a mesh the host builds itself) has none.
fn authored_proxies(
    server: &mut AssetServer,
    set: &ScatterSet,
) -> Result<BTreeMap<String, SceneryProxy>, RpcError> {
    let mut proxies = BTreeMap::new();
    for mesh in set.classes.iter().flat_map(|c| &c.meshes).map(|m| &m.mesh) {
        if proxies.contains_key(mesh) {
            continue;
        }
        let failed = |(code, message): (&'static str, String)| {
            coded(
                protocol::INVALID_PARAMS,
                "scatter_colliders_authored",
                format!("{mesh}: {code}: {message}; cook it again or pass `authored: false`"),
            )
        };
        let proxies_of_mesh = match load_authored_collision(server, mesh) {
            Ok(Some(proxies_of_mesh)) if !proxies_of_mesh.shapes.is_empty() => proxies_of_mesh,
            Ok(_) | Err(("unknown_mesh", _)) => continue,
            Err(e) => return Err(failed(e)),
        };
        let drawn = load_mesh_collider(server, mesh).map_err(failed)?;
        let points: Vec<[f32; 3]> = drawn.vertices.iter().map(|v| v.to_array()).collect();
        let seat = MeshSeat::from_points(&points)
            .ok_or_else(|| failed(("mesh_no_triangles", "nothing is drawn".into())))?;
        proxies.insert(
            mesh.clone(),
            SceneryProxy {
                seat,
                set: proxies_of_mesh,
            },
        );
    }
    Ok(proxies)
}

/// The `authored` result: the instances that collide as their mesh's own proxies.
fn authored_json(baked: &SceneryBake, limit: usize) -> Value {
    let hash = baked.meshes.iter().fold(FNV_START, |h, m| {
        // A set that came out of a cook always serializes.
        fnv(
            fnv(h, m.mesh.as_bytes()),
            &m.set.to_postcard().unwrap_or_default(),
        )
    });
    let hash = baked.instances.iter().fold(hash, |h, i| {
        let [x, y, z] = i.translation;
        let [a, b, c, d] = i.rotation;
        [x, y, z, a, b, c, d, i.scale]
            .iter()
            .fold(fnv(h, &i.mesh.to_le_bytes()), |h, v| {
                fnv(h, &v.to_bits().to_le_bytes())
            })
    });
    let meshes: Vec<Value> = baked
        .meshes
        .iter()
        .map(|m| json!({ "mesh": m.mesh, "shapes": m.set.shapes.len() }))
        .collect();
    let listed: Vec<Value> = baked
        .instances
        .iter()
        .take(limit)
        .map(|i| {
            json!({
                "mesh": i.mesh,
                "translation": i.translation,
                "rotation": i.rotation,
                "scale": i.scale,
            })
        })
        .collect();
    json!({
        "count": baked.instances.len(),
        "shapes": baked.shape_count(),
        "digest": format!("{hash:#018x}"),
        "meshes": meshes,
        "truncated": baked.instances.len() > listed.len(),
        "instances": listed,
    })
}

/// `terrain.scatter_colliders`.
pub fn scatter_colliders(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params.get("path").and_then(Value::as_str).ok_or_else(|| {
        RpcError::invalid_params("`path` (a .scatter.ron under the project root) is required")
    })?;
    // Every parameter is checked before the terrain is touched.
    let anchor = pair(params, "anchor")?;
    let pin_altitude = match params.get("pin_altitude") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`pin_altitude` must be a boolean"))?,
    };
    if pin_altitude && anchor.is_none() {
        return Err(RpcError::invalid_params("`pin_altitude` needs `anchor`"));
    }
    let defaults = SceneryColliderSettings::default();
    let settings = SceneryColliderSettings {
        threshold_m: number(params, "threshold_m", defaults.threshold_m, 0.0, 1000.0)?,
        radius_per_scale: number(params, "radius_per_scale", defaults.radius_per_scale, 0.0, 100.0)?,
        clip_half_extent: pair(params, "clip_half_extent")?,
        mirror_x: match params.get("mirror_x") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("`mirror_x` must be a boolean"))?,
        },
    };
    if settings
        .clip_half_extent
        .is_some_and(|c| c.iter().any(|v| *v < 0.0))
    {
        return Err(RpcError::invalid_params(
            "`clip_half_extent` must not be negative",
        ));
    }
    let mut extents = BTreeMap::new();
    if let Some(v) = params.get("extents") {
        let map = v
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("`extents` must be an object of mesh path -> extent"))?;
        for (mesh, e) in map {
            extents.insert(mesh.clone(), extent(e, &format!("`extents.{mesh}`"))?);
        }
    }
    let default_extent = params
        .get("default_extent")
        .map(|v| extent(v, "`default_extent`"))
        .transpose()?;
    let with_painted = match params.get("painted") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`painted` must be a boolean"))?,
    };
    let with_authored = match params.get("authored") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| RpcError::invalid_params("`authored` must be a boolean"))?,
    };
    let limit = match params.get("limit") {
        None => DEFAULT_LISTED,
        Some(v) => v.as_u64().filter(|n| *n <= MAX_LISTED).ok_or_else(|| {
            RpcError::invalid_params(format!("`limit` must be an integer 0..={MAX_LISTED}"))
        })?,
    };
    let set = crate::terrain_level::read_scatter(world, path)?;
    let entity = target_terrain(world, params)?;
    let proxies = match world.get_resource_mut::<AssetServer>() {
        Some(mut server) if with_authored => authored_proxies(&mut server, &set)?,
        _ => BTreeMap::new(),
    };
    let terrain = world
        .get::<Terrain>(entity)
        .ok_or_else(|| RpcError::internal("terrain vanished"))?;
    let map = &terrain.map;
    // No `anchor`: the set's stored origin (`.scatter.ron` v3, ADR-10530; `MapEdge` before v3).
    let (origin, origin_source) = match anchor {
        None => (PlacementOrigin::from(set.placement_origin), "set"),
        Some(origin) if pin_altitude => (
            PlacementOrigin::World(WorldAnchor::pinned_to(origin, map)),
            "params",
        ),
        Some(origin) => (PlacementOrigin::World(WorldAnchor::at(origin)), "params"),
    };
    let inputs = PlacementInputs {
        map,
        holes: terrain.holes.as_ref(),
        layers: Some(&terrain.layers),
        density_maps: None,
    };
    // The terrain's painted instances, as the field draws them over the seeded ones.
    let painted = world
        .get::<TerrainScatterPaint>(entity)
        .map(|p| &p.0)
        .filter(|p| with_painted && !p.is_empty());
    let painted_instances: usize = painted.map_or(0, |store| {
        set.classes
            .iter()
            .map(|class| {
                store
                    .instances(&class.name)
                    .filter(|inst| {
                        store
                            .mesh_path(&class.name, inst)
                            .is_some_and(|path| class.meshes.iter().any(|m| m.mesh == path))
                    })
                    .count()
            })
            .sum()
    });
    let extent_of = |mesh: &str| extents.get(mesh).copied().or(default_extent);
    let proxy_of = |mesh: &str| proxies.get(mesh).cloned();
    let baked = bake_scenery(&set, inputs, &origin, painted, extent_of, proxy_of, &settings);
    let baked = baked.map_err(|e| match e {
        ScatterError::Asset { path: mesh, reason } if reason.starts_with("no mesh extent") => coded(
            protocol::INVALID_PARAMS,
            "scatter_colliders_extent",
            format!("{mesh}: {reason}; list it in `extents` or pass `default_extent`"),
        ),
        other => coded(
            protocol::INVALID_PARAMS,
            "scatter_colliders_place",
            format!("{path}: {other}"),
        ),
    })?;
    let (origin_name, anchor, aligned, altitude_range) = match origin {
        PlacementOrigin::MapEdge => ("map_edge", Value::Null, Value::Null, Value::Null),
        PlacementOrigin::World(a) => (
            "world",
            json!(a.origin),
            a.lattice_aligned(map).map_or(Value::Null, |k| json!(k)),
            a.altitude_range.map_or(Value::Null, |r| json!(r)),
        ),
    };
    let colliders = &baked.spheres;
    let listed: Vec<[i64; 4]> = colliders
        .iter()
        .take(limit as usize)
        .map(|c| [c.x_mm, c.z_mm, c.y_mm, c.r_mm])
        .collect();
    Ok(json!({
        "path": path,
        "entity": entity.to_bits(),
        "origin": origin_name,
        "origin_source": origin_source,
        "anchor": anchor,
        "aligned": aligned,
        "altitude_range": altitude_range,
        "threshold_m": settings.threshold_m,
        "painted": painted_instances,
        "count": colliders.len(),
        "digest": format!("{:#018x}", digest(colliders)),
        "colliders": listed,
        "truncated": colliders.len() > listed.len(),
        "authored": authored_json(&baked, limit as usize),
    }))
}

#[cfg(test)]
#[path = "../../regia_asset_pipeline/tests/support/plant_glb.rs"]
#[allow(dead_code)]
mod plant_glb;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use regia_terrain::{CdlodConfig, TerrainLayers, TerrainMap};

    use super::*;

    fn reason(e: &RpcError) -> Option<&str> {
        e.data.as_ref().and_then(|d| d["code"].as_str())
    }

    const SET: &str = r#"(
        version: 2,
        seed: 2591,
        classes: [
            (
                name: "boulders",
                meshes: [(mesh: "rocks/boulder.glb", weight: 1.0, min_scale: 0.6, max_scale: 2.0)],
                cell_size: 4.0,
                density: 1.5,
            ),
            (
                name: "pebbles",
                meshes: [(mesh: "rocks/pebble.glb", weight: 1.0, min_scale: 0.2, max_scale: 0.5)],
                cell_size: 2.0,
                density: 1.0,
            ),
        ],
    )"#;

    /// A world with an asset server on `root` (holding the set) and a 64 m terrain of `n`
    /// samples, `offset` samples of which lie before the shared 64 m interior.
    fn world_with(root: &Path, n: u32, width: f32, offset: i64) -> World {
        world_with_set(root, SET, n, width, offset)
    }

    /// [`world_with`] holding `set` as `maps/arena.scatter.ron`.
    fn world_with_set(root: &Path, set: &str, n: u32, width: f32, offset: i64) -> World {
        let mut world = World::new();
        std::fs::create_dir_all(root.join("maps")).expect("root");
        std::fs::write(root.join("maps/arena.scatter.ron"), set).expect("set");
        let server = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: root.to_path_buf(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("asset server");
        world.insert_resource(server);
        let mut heights = Vec::new();
        for row in 0..n {
            for col in 0..n {
                let (c, r) = (i64::from(col) - offset, i64::from(row) - offset);
                heights.push(0.25 + (c * 3 + r * 5).rem_euclid(11) as f32 * 0.01);
            }
        }
        let map = TerrainMap::from_heights(n, n, heights, width, 10.0, 0.0).expect("map");
        let terrain = Terrain::new(
            &map.to_heightfield(),
            width,
            10.0,
            0.0,
            CdlodConfig::default(),
            1,
            TerrainLayers::default(),
        )
        .expect("terrain");
        world.spawn(terrain);
        world
    }

    fn params(extra: Value) -> Value {
        let mut p = json!({
            "path": "maps/arena.scatter.ron",
            "extents": {
                "rocks/boulder.glb": { "footprint": [1.6, 1.2], "height": 1.4 },
                "rocks/pebble.glb": { "footprint": [0.4, 0.4], "height": 0.3 },
            },
            "limit": 4096,
        });
        if let (Some(p), Some(extra)) = (p.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                p.insert(k.clone(), v.clone());
            }
        }
        p
    }

    #[test]
    fn world_anchored_colliders_do_not_move_when_the_terrain_grows() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_grow");
        // 64 m inner terrain at 1 m spacing, and the same samples inside a 96 m terrain.
        let mut inner = world_with(&root.join("a"), 65, 64.0, 0);
        let mut grown = world_with(&root.join("b"), 97, 96.0, 16);
        let call = |world: &mut World, extra: Value| scatter_colliders(world, &params(extra)).expect("bake");
        let world_anchor = json!({ "anchor": [0.0, 0.0], "clip_half_extent": [31.0, 31.0] });
        let a = call(&mut inner, world_anchor.clone());
        let b = call(&mut grown, world_anchor);
        assert_eq!(a["origin"], "world");
        assert_eq!(a["aligned"], json!([32, 32]));
        assert_eq!(b["aligned"], json!([48, 48]));
        assert!(a["count"].as_u64().unwrap_or(0) > 20, "{a}");
        assert_eq!(a["digest"], b["digest"]);
        assert_eq!(a["colliders"], b["colliders"]);
        // Edge-anchored, the grown terrain renumbers the cells.
        let edge = json!({ "clip_half_extent": [31.0, 31.0] });
        let (c, d) = (call(&mut inner, edge.clone()), call(&mut grown, edge));
        assert_eq!(c["origin"], "map_edge");
        assert_eq!(c["aligned"], Value::Null);
        assert_ne!(c["digest"], d["digest"]);
        // Pebbles never reach the 0.7 m threshold: every collider is a boulder (r >= 0.4 · 0.6 · 1.39).
        assert!(
            a["colliders"]
                .as_array()
                .is_some_and(|l| l.iter().all(|c| c[3].as_i64().unwrap_or(0) >= 330))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// ADR-10530: with no `anchor`, the method places under the set's stored origin
    /// (`.scatter.ron` v3), the origin the field and the HLOD cook read; a v2 set stays map-edge.
    #[test]
    fn the_sets_stored_origin_is_the_default() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_stored");
        let stored = SET.replacen(
            "version: 2,",
            "version: 3,\n        placement_origin: World(origin: (0.0, 0.0)),",
            1,
        );
        assert_ne!(stored, SET);
        let mut from_file = world_with_set(&root.join("a"), &stored, 65, 64.0, 0);
        let mut plain = world_with(&root.join("b"), 65, 64.0, 0);
        let call = |world: &mut World, extra: Value| scatter_colliders(world, &params(extra)).expect("bake");
        let a = call(&mut from_file, json!({}));
        assert_eq!(a["origin"], "world");
        assert_eq!(a["origin_source"], "set");
        assert_eq!(a["anchor"], json!([0.0, 0.0]));
        assert_eq!(a["aligned"], json!([32, 32]));
        let b = call(&mut plain, json!({ "anchor": [0.0, 0.0] }));
        assert_eq!(b["origin_source"], "params");
        assert_eq!(a["digest"], b["digest"]);
        assert_eq!(a["colliders"], b["colliders"]);
        let c = call(&mut plain, json!({}));
        assert_eq!(
            (c["origin"].as_str(), c["origin_source"].as_str()),
            (Some("map_edge"), Some("set"))
        );
        assert_eq!(c["anchor"], Value::Null);
        assert_ne!(c["digest"], a["digest"]);
        // An explicit anchor overrides the stored one.
        let d = call(&mut from_file, json!({ "anchor": [2.0, 2.0] }));
        assert_eq!(
            (d["anchor"].clone(), d["origin_source"].as_str()),
            (json!([2.0, 2.0]), Some("params"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rocks painted by hand on the terrain (`terrain.scatter_stroke`, its `TerrainScatterPaint`)
    /// become colliders like seeded ones, as the field draws them; `painted: false` bakes the seeded
    /// set alone, bit for bit what the method answered before anything was painted.
    #[test]
    fn painted_rocks_become_colliders() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_painted");
        // Boulders seed nothing and pebbles never reach the threshold: every collider is painted.
        let set = SET.replacen("density: 1.5", "density: 0.0", 1);
        assert_ne!(set, SET);
        let mut world = world_with_set(&root, &set, 65, 64.0, 0);
        let call = |world: &mut World, extra: Value| scatter_colliders(world, &params(extra)).expect("bake");
        let anchor = json!({ "anchor": [0.0, 0.0] });
        let before = call(&mut world, anchor.clone());
        assert_eq!(
            (before["count"].as_u64(), before["painted"].as_u64()),
            (Some(0), Some(0)),
            "{before}"
        );
        let parsed = crate::terrain_level::read_scatter(&world, "maps/arena.scatter.ron").expect("set");
        world.insert_resource(regia_terrain::ScatterPaintSet(std::sync::Arc::new(parsed)));
        let stroke = crate::terrain_scatter_paint::stroke(
            &mut world,
            &json!({ "class": "boulders", "center": [10.0, -5.0], "radius": 8.0, "density": 0.5,
                     "scale_min": 1.5, "scale_max": 1.5 }),
        )
        .expect("stroke");
        let instances = stroke["instances"].as_u64().unwrap_or(0);
        assert!(instances > 10, "{stroke}");
        let after = call(&mut world, anchor.clone());
        assert_eq!(after["painted"].as_u64(), Some(instances), "{after}");
        let colliders = after["colliders"].as_array().cloned().unwrap_or_default();
        assert!(
            !colliders.is_empty(),
            "no collider for {instances} painted boulders: {after}"
        );
        assert_eq!(after["count"].as_u64(), Some(colliders.len() as u64));
        for c in &colliders {
            let (x, z) = (
                c[0].as_i64().unwrap_or(i64::MAX) as f32 / 1000.0,
                c[1].as_i64().unwrap_or(i64::MAX) as f32 / 1000.0,
            );
            assert!(
                (x - 10.0).hypot(z + 5.0) <= 8.5,
                "({x}, {z}) is outside the brush"
            );
        }
        let seeded = call(&mut world, json!({ "anchor": [0.0, 0.0], "painted": false }));
        assert_eq!(seeded["painted"].as_u64(), Some(0));
        assert_eq!(seeded["digest"], before["digest"]);
        assert_eq!(seeded["count"], before["count"]);
        let e = scatter_colliders(&mut world, &params(json!({ "painted": 1 }))).expect_err("refused");
        assert_eq!(e.code, protocol::INVALID_PARAMS, "{e:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Re-painting the same stroke must not double-insert colliders, erasing must not leak them,
    /// tall painted instances of a short seeded class must collide, and painted instances whose
    /// mesh was removed from the set must not be counted in `painted`.
    #[test]
    fn painted_rocks_repaint_does_not_double_insert_and_erase_does_not_leak() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_repaint_erase");
        let set = SET.replacen("density: 1.5", "density: 0.0", 1);
        let mut world = world_with_set(&root, &set, 65, 64.0, 0);
        let call = |world: &mut World, extra: Value| scatter_colliders(world, &params(extra)).expect("bake");
        let anchor = json!({ "anchor": [0.0, 0.0] });
        let before = call(&mut world, anchor.clone());
        let parsed = crate::terrain_level::read_scatter(&world, "maps/arena.scatter.ron").expect("set");
        world.insert_resource(regia_terrain::ScatterPaintSet(std::sync::Arc::new(parsed)));

        let paint_args = json!({
            "class": "boulders", "center": [10.0, -5.0], "radius": 8.0, "density": 0.5,
            "scale_min": 1.5, "scale_max": 1.5
        });
        crate::terrain_scatter_paint::stroke(&mut world, &paint_args).expect("first paint");
        let once = call(&mut world, anchor.clone());
        assert!(once["count"].as_u64().unwrap_or(0) > 0, "{once}");

        // Re-painting the exact same stroke must not double-insert instances or colliders.
        crate::terrain_scatter_paint::stroke(&mut world, &paint_args).expect("repeat paint");
        let twice = call(&mut world, anchor.clone());
        assert_eq!(twice["painted"], once["painted"]);
        assert_eq!(twice["count"], once["count"]);
        assert_eq!(twice["digest"], once["digest"]);
        assert_eq!(twice["colliders"], once["colliders"]);

        // Erasing the painted rocks must remove their colliders with no leak.
        crate::terrain_scatter_paint::stroke(
            &mut world,
            &json!({ "mode": "erase", "class": "boulders", "center": [10.0, -5.0], "radius": 10.0, "hardness": 1.0 }),
        )
        .expect("erase");
        let erased = call(&mut world, anchor.clone());
        assert_eq!(erased["painted"].as_u64(), Some(0), "{erased}");
        assert_eq!(erased["count"].as_u64(), Some(0), "{erased}");
        assert_eq!(erased["digest"], before["digest"]);

        // Painting a short seeded class (`pebbles`, height 0.3 * max_scale 0.5 = 0.15 m < 0.7 m)
        // with brush scale 10x produces tall rocks that must collide.
        crate::terrain_scatter_paint::stroke(
            &mut world,
            &json!({
                "class": "pebbles", "center": [0.0, 0.0], "radius": 8.0, "density": 0.5,
                "scale_min": 10.0, "scale_max": 10.0
            }),
        )
        .expect("tall pebbles");
        let tall_pebbles = call(&mut world, anchor.clone());
        assert!(
            tall_pebbles["count"].as_u64().unwrap_or(0) > 0,
            "tall painted pebbles must collide: {tall_pebbles}"
        );

        // If the scatter set replaces the pebble mesh path, previously painted pebble instances are
        // dropped by the bake and must not be counted in `painted`.
        let swapped = set.replace("rocks/pebble.glb", "rocks/pebble_v2.glb");
        std::fs::write(root.join("maps/arena.scatter.ron"), swapped).expect("swapped set");
        let mut swapped_params = params(anchor);
        swapped_params["extents"]["rocks/pebble_v2.glb"] = json!({ "footprint": [0.4, 0.4], "height": 0.3 });
        let after_swap = scatter_colliders(&mut world, &swapped_params).expect("bake swapped");
        assert_eq!(after_swap["painted"].as_u64(), Some(0), "{after_swap}");
        assert_eq!(after_swap["count"].as_u64(), Some(0), "{after_swap}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// ADR-17161: a cooked glTF tree with ten branch capsules answers with those and no sphere;
    /// `authored: false` answers the fitted spheres, and the pebbles beside it keep theirs.
    #[test]
    fn a_cooked_trees_capsules_replace_its_spheres() {
        const TREE: &str = "assets/plants/tree.glb";
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_authored");
        std::fs::create_dir_all(root.join("assets/plants")).expect("dirs");
        std::fs::write(root.join(TREE), plant_glb::plant_glb(&plant_glb::plant())).expect("tree");
        let report =
            regia_asset_pipeline::cook_project(regia_asset_pipeline::CookOptions::for_host(root.clone()))
                .expect("cook");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let set = SET.replace("rocks/pebble.glb", TREE);
        let mut world = world_with_set(&root, &set, 65, 64.0, 0);
        world.insert_resource(
            AssetServer::open(regia_asset::AssetServerSettings {
                project_root: root.clone(),
                platform: regia_asset_pipeline::host_platform().to_string(),
                content_dir: None,
            })
            .expect("asset server"),
        );
        let mut p = params(json!({ "anchor": [0.0, 0.0] }));
        p["extents"][TREE] = json!({ "footprint": [3.0, 3.0], "height": 5.0 });
        let with = |extra: (&str, Value)| {
            let mut p = p.clone();
            p[extra.0] = extra.1;
            p
        };
        let a = scatter_colliders(&mut world, &p).expect("bake");
        let trees = a["authored"]["count"].as_u64().unwrap_or(0);
        assert!(trees > 20, "{a}");
        assert_eq!(a["authored"]["shapes"].as_u64(), Some(trees * 10));
        assert_eq!(a["authored"]["meshes"], json!([{ "mesh": TREE, "shapes": 10 }]));
        let first = &a["authored"]["instances"][0];
        assert_eq!(first["mesh"], 0);
        assert!(
            first["scale"].as_f64().is_some_and(|s| (0.2..=0.5).contains(&s)),
            "{first}"
        );

        // The spheres left are the boulders'; without the proxies the trees add theirs.
        let b = scatter_colliders(&mut world, &with(("authored", json!(false)))).expect("bake");
        assert_eq!(b["authored"]["count"], 0);
        assert_eq!(b["authored"]["meshes"], json!([]));
        let spheres = |v: &Value| v["count"].as_u64().unwrap_or(0);
        assert_eq!(spheres(&b), spheres(&a) + trees);

        let few = scatter_colliders(&mut world, &with(("limit", json!(2)))).expect("bake");
        assert_eq!(few["authored"]["instances"].as_array().map(Vec::len), Some(2));
        assert_eq!(few["authored"]["truncated"], true);
        assert_eq!(few["authored"]["count"], a["authored"]["count"]);
        assert_eq!(few["authored"]["digest"], a["authored"]["digest"]);

        let e = scatter_colliders(&mut world, &with(("authored", json!(1)))).expect_err("refused");
        assert_eq!(e.code, protocol::INVALID_PARAMS, "{e:?}");

        // A set that no longer reads is an error, not a quiet return to spheres.
        let id = {
            let server = world.resource::<AssetServer>();
            let gltf = server.id_for_path(TREE).expect("cooked tree");
            regia_asset::AssetId::sub_asset(gltf, regia_asset::COLLISION_SET_SUB_PATH)
        };
        let cooked = find_cooked(&root, &id.to_string()).expect("cooked collision file");
        std::fs::write(&cooked, b"not an asset").expect("corrupt");
        world.insert_resource(
            AssetServer::open(regia_asset::AssetServerSettings {
                project_root: root.clone(),
                platform: regia_asset_pipeline::host_platform().to_string(),
                content_dir: None,
            })
            .expect("asset server"),
        );
        let e = scatter_colliders(&mut world, &p).expect_err("corrupt set");
        assert_eq!(reason(&e), Some("scatter_colliders_authored"), "{e:?}");
        assert!(scatter_colliders(&mut world, &with(("authored", json!(false)))).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cooked file under `dir` named after asset `id`.
    fn find_cooked(dir: &Path, id: &str) -> Option<std::path::PathBuf> {
        std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return find_cooked(&path, id);
            }
            (path.file_stem()?.to_str()? == id).then_some(path)
        })
    }

    #[test]
    fn limit_truncates_the_list_not_the_digest() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_limit");
        let mut world = world_with(&root, 65, 64.0, 0);
        let all = scatter_colliders(&mut world, &params(json!({ "anchor": [0.0, 0.0] }))).expect("bake");
        let few = scatter_colliders(&mut world, &params(json!({ "anchor": [0.0, 0.0], "limit": 3 })))
            .expect("bake");
        assert_eq!(few["colliders"].as_array().map(Vec::len), Some(3));
        assert_eq!(few["truncated"], true);
        assert_eq!(all["truncated"], false);
        assert_eq!(few["digest"], all["digest"]);
        assert_eq!(few["count"], all["count"]);
        let pinned = scatter_colliders(
            &mut world,
            &params(json!({ "anchor": [0.0, 0.0], "pin_altitude": true })),
        )
        .expect("bake");
        assert!(pinned["altitude_range"].is_array());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn refusals_have_codes_and_change_nothing() {
        let root = regia_test_utils::unique_temp_dir("scatter_colliders_refuse");
        let mut world = world_with(&root, 65, 64.0, 0);
        let mut no_extents = params(json!({}));
        if let Some(p) = no_extents.as_object_mut() {
            p.remove("extents");
        }
        let e = scatter_colliders(&mut world, &no_extents).expect_err("no extents");
        assert_eq!(reason(&e), Some("scatter_colliders_extent"), "{e:?}");
        // A default extent covers every mesh.
        let mut with_default = no_extents.clone();
        if let Some(p) = with_default.as_object_mut() {
            p.insert(
                "default_extent".into(),
                json!({ "footprint": [1.0, 1.0], "height": 2.0 }),
            );
        }
        assert!(scatter_colliders(&mut world, &with_default).is_ok());
        for bad in [
            json!({ "anchor": [0.0] }),
            json!({ "anchor": [0.0, "x"] }),
            json!({ "pin_altitude": true }),
            json!({ "threshold_m": -1.0 }),
            json!({ "clip_half_extent": [-1.0, 4.0] }),
            json!({ "mirror_x": 1 }),
            json!({ "limit": 5000 }),
            json!({ "extents": { "rocks/boulder.glb": { "footprint": [1.0, 1.0], "height": -2.0 } } }),
        ] {
            let e = scatter_colliders(&mut world, &params(bad.clone())).expect_err("refused");
            assert_eq!(e.code, protocol::INVALID_PARAMS, "{bad}: {e:?}");
        }
        let missing = scatter_colliders(&mut world, &params(json!({ "path": "maps/none.scatter.ron" })))
            .expect_err("missing file");
        assert_eq!(reason(&missing), Some("scatter_rules_read"), "{missing:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
