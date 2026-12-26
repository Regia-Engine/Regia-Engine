// SPDX-License-Identifier: MPL-2.0
//! A glTF tree with trunk and branch capsules (`collision_capsule_*`) keeps them all the way from
//! the file to the physics world (ADR-2341, ADR-17161): the cook writes every capsule in its pose
//! under tilted, nested and scaled branch nodes and draws none; a placed tree and a scattered tree
//! stop a ray and a sphere at a branch and let both through the air between two branches.
//!
//! Expected capsules come from the fixture's own node tree (`support/plant_glb.rs`), in `f64`.

use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_asset::collision_set::CollisionAxis;
use regia_asset::{
    AssetId, AssetServer, AssetServerSettings, CollisionProxyKind, CookedCollisionGeometry,
    CookedCollisionSet, CookedModel,
};
use regia_asset_pipeline::{
    CookOptions, Forward, TextureCookQuality, cook_project, host_platform, import_gltf_glb_bytes,
};
use regia_core::math::{Quat, Vec3};
use regia_physics::authored_collision::{collider_from_set_scaled, load_authored_collision};
use regia_physics::mesh_collider::load_mesh_collider;
use regia_physics::{
    AuthoredCollision, AuthoredCollisionStatus, Collider, ColliderShape, PhysicsPlugin, PhysicsWorld,
    QueryFilter, RigidBody, WorldQueries,
};
use regia_scene::Transform;
use regia_terrain::{
    MeshExtent, MeshSeat, PlacementInputs, PlacementOrigin, ScatterClass, ScatterMeshRef, ScatterSet,
    SceneryBake, SceneryColliderSettings, SceneryProxy, TerrainMap, bake_scenery,
};

#[path = "support/plant_glb.rs"]
mod plant_glb;
use plant_glb::{
    WorldCapsule, dot, mul, plant, plant_glb as glb, rotate, segment_distance, sub, turn, world_capsules,
};

const TREE: &str = "assets/plants/tree.glb";
/// Radius of the swept sphere (a small drone), metres.
const DRONE: f64 = 0.12;

fn along(p: [f64; 3], d: [f64; 3], t: f64) -> [f64; 3] {
    [0, 1, 2].map(|k| p[k] + d[k] * t)
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let l = dot(v, v).sqrt();
    v.map(|c| c / l)
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn vec3(v: [f64; 3]) -> Vec3 {
    Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32)
}

/// The project default turns glTF's +Z front to the engine's −Z: half a turn about Y.
fn forward_turn(p: [f64; 3]) -> [f64; 3] {
    [-p[0], p[1], -p[2]]
}

/// The two ends and the radius of a cooked capsule, from its stored pose.
fn cooked_capsules(set: &CookedCollisionSet) -> Vec<(String, [f64; 3], [f64; 3], f64)> {
    set.shapes
        .iter()
        .map(|s| {
            let CookedCollisionGeometry::Capsule(c) = &s.geometry else {
                panic!("{}: {:?}", s.node, s.geometry)
            };
            let mut end = [0.0; 3];
            end[match c.axis {
                CollisionAxis::X => 0,
                CollisionAxis::Y => 1,
                CollisionAxis::Z => 2,
            }] = f64::from(c.half_height);
            let arm = rotate(s.rotation.map(f64::from), end);
            let centre = s.translation.map(f64::from);
            (
                s.node.clone(),
                along(centre, arm, -1.0),
                along(centre, arm, 1.0),
                f64::from(c.radius),
            )
        })
        .collect()
}

fn assert_same_capsules(set: &CookedCollisionSet, want: &[WorldCapsule]) {
    let got = cooked_capsules(set);
    assert_eq!(got.len(), want.len());
    let near = |a: [f64; 3], b: [f64; 3]| dot(sub(a, b), sub(a, b)).sqrt() < 1e-5;
    for w in want {
        let (_, a, b, radius) = got
            .iter()
            .find(|g| g.0 == w.node)
            .unwrap_or_else(|| panic!("{} did not cook", w.node));
        assert!(
            (near(*a, w.a) && near(*b, w.b)) || (near(*a, w.b) && near(*b, w.a)),
            "{}: cooked {a:?}..{b:?}, want {:?}..{:?}",
            w.node,
            w.a,
            w.b
        );
        assert!(
            (radius - w.radius).abs() < 1e-5,
            "{}: radius {radius}, want {}",
            w.node,
            w.radius
        );
    }
}

#[test]
fn every_branch_capsule_cooks_in_its_pose_and_none_is_drawn() {
    let root = plant();
    let want = world_capsules(&root);
    assert_eq!(want.len(), 10);
    // The fixture is about tilt: no capsule stands upright or lies along a world axis.
    for w in &want {
        assert!(
            w.direction().iter().all(|c| c.abs() < 0.9999),
            "{} is not tilted",
            w.node
        );
    }
    let bytes = glb(&root);
    assert!(bytes.len() < 12 * 1024, "{} bytes", bytes.len());

    for (forward, turned) in [(Forward::Keep, false), (Forward::Convert, true)] {
        let imported = import_gltf_glb_bytes(
            &bytes,
            AssetId::sub_asset(AssetId::default(), "plant-capsules"),
            forward,
            "linux",
            TextureCookQuality::Low,
        )
        .expect("import");
        let set = imported.collision.as_ref().expect("a collision set");
        assert_eq!(set.count(CollisionProxyKind::Capsule), 10);
        assert!(
            set.shapes
                .iter()
                .all(|s| s.requested == CollisionProxyKind::Capsule)
        );
        let want: Vec<WorldCapsule> = want
            .iter()
            .map(|w| if turned { w.mapped(forward_turn, 1.0) } else { *w })
            .collect();
        assert_same_capsules(set, &want);

        // Drawn: the wood, and no proxy.
        let model = imported
            .sub_assets
            .iter()
            .find(|s| s.type_path == "regia_asset::CookedModel")
            .expect("model");
        let model = CookedModel::from_postcard(&model.payload).expect("model decodes");
        let mut drawn: Vec<&str> = model.parts.iter().map(|p| p.node.as_str()).collect();
        drawn.sort_unstable();
        assert_eq!(drawn, ["Branch_low", "Trunk", "Twig_high"]);
        assert!(imported.sub_assets.iter().all(|s| !s.path.contains("collision_")));
    }
}

/// A project on disk whose only asset is the fixture tree, cooked, and an app with physics on it.
struct Scene {
    root: std::path::PathBuf,
    app: App,
}

impl Scene {
    fn new(tag: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(tag);
        let file = root.join(TREE);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        std::fs::write(&file, glb(&plant())).expect("write");
        let report = cook_project(CookOptions::for_host(root.clone())).expect("cook");
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let server = AssetServer::open(AssetServerSettings {
            project_root: root.clone(),
            platform: host_platform().to_string(),
            content_dir: None,
        })
        .expect("asset server");
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed)
            .insert_resource(server)
            .add_plugins(PhysicsPlugin);
        Self { root, app }
    }

    fn settle(&mut self) {
        for _ in 0..6 {
            self.app.update();
        }
    }

    fn queries(&self) -> WorldQueries<'_> {
        WorldQueries {
            world: self.app.world().resource::<PhysicsWorld>(),
            layers: None,
        }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Smallest gap between the segment `p..q` and the surfaces of `capsules`.
fn clearance<'a>(p: [f64; 3], q: [f64; 3], capsules: impl Iterator<Item = &'a WorldCapsule>) -> f64 {
    capsules
        .map(|c| segment_distance(p, q, c.a, c.b) - c.radius)
        .fold(f64::INFINITY, f64::min)
}

/// Every capsule of `tree` stops a ray and a swept sphere aimed square at its middle, at its own
/// surface; a ray and a sphere through the air between the low and the high branch hit nothing.
fn assert_limbs_stop_and_gaps_pass(
    queries: &WorldQueries<'_>,
    tree: &[WorldCapsule],
    entity: regia_ecs::prelude::Entity,
) {
    let sphere = ColliderShape::Sphere { radius: DRONE as f32 };
    for limb in tree {
        let (middle, axis) = (limb.middle(), limb.direction());
        let side = unit(cross(
            axis,
            if axis[1].abs() < 0.8 {
                [0.0, 1.0, 0.0]
            } else {
                [1.0, 0.0, 0.0]
            },
        ));
        let other = cross(axis, side);
        // A side from which no other limb is in the way.
        let from = (0..24)
            .map(|i| f64::from(i) * std::f64::consts::TAU / 24.0)
            .map(|t| [0, 1, 2].map(|k| side[k] * t.cos() + other[k] * t.sin()))
            .map(|d| along(middle, d, 2.0))
            .find(|p| clearance(*p, middle, tree.iter().filter(|c| c.node != limb.node)) > DRONE + 0.02)
            .unwrap_or_else(|| panic!("{} is boxed in", limb.node));
        let dir = unit(sub(middle, from));
        let hit = queries
            .raycast(vec3(from), vec3(dir), 4.0, QueryFilter::new())
            .unwrap_or_else(|| panic!("the ray missed {}", limb.node));
        assert_eq!(hit.entity, entity, "{}", limb.node);
        assert!(
            (f64::from(hit.distance) - (2.0 - limb.radius)).abs() < 2e-3,
            "{}: ray hit at {}, want {}",
            limb.node,
            hit.distance,
            2.0 - limb.radius
        );
        let swept = queries
            .shapecast(
                &sphere,
                Transform::from_translation(vec3(from)),
                vec3(dir),
                4.0,
                QueryFilter::new(),
            )
            .unwrap_or_else(|| panic!("the sphere missed {}", limb.node));
        assert_eq!(swept.entity, entity, "{}", limb.node);
        assert!(
            (f64::from(swept.time_of_impact) - (2.0 - limb.radius - DRONE)).abs() < 5e-3,
            "{}: sphere hit at {}, want {}",
            limb.node,
            swept.time_of_impact,
            2.0 - limb.radius - DRONE
        );
    }

    let find = |name: &str| {
        tree.iter()
            .find(|c| c.node == name)
            .unwrap_or_else(|| panic!("no {name}"))
    };
    let (low, high) = (
        find("collision_capsule_low_1").middle(),
        find("collision_capsule_high_1").middle(),
    );
    let gap = [0, 1, 2].map(|k| 0.5 * (low[k] + high[k]));
    // The point is between the two branches: a ray from it reaches each of them.
    for limb in [low, high] {
        let dir = unit(sub(limb, gap));
        assert!(
            queries
                .raycast(vec3(gap), vec3(dir), 3.0, QueryFilter::new())
                .is_some()
        );
    }
    // Across both branches, through that point.
    let dir = unit(cross(sub(high, low), find("collision_capsule_low_1").direction()));
    let (start, end) = (along(gap, dir, -4.0), along(gap, dir, 4.0));
    assert!(
        clearance(start, end, tree.iter()) > DRONE + 0.1,
        "the fixture has no gap here"
    );
    let ray = queries.raycast(vec3(start), vec3(dir), 8.0, QueryFilter::new());
    assert!(ray.is_none(), "{ray:?}");
    let swept = queries.shapecast(
        &sphere,
        Transform::from_translation(vec3(start)),
        vec3(dir),
        8.0,
        QueryFilter::new(),
    );
    assert!(swept.is_none(), "{swept:?}");
}

#[test]
fn a_placed_tree_stops_a_ray_and_a_sphere_at_its_limbs_and_not_between_them() {
    let mut scene = Scene::new("plant-capsules-placed");
    // Turned and leaning, away from the origin.
    let (position, rotation) = ([20.0, 1.5, -7.0], mul(turn(1, 30.0), turn(0, 8.0)));
    let [x, y, z, w] = rotation.map(|c| c as f32);
    let tree = scene
        .app
        .world_mut()
        .spawn((
            Transform {
                translation: vec3(position),
                rotation: Quat::from_xyzw(x, y, z, w),
                ..Transform::IDENTITY
            },
            RigidBody::static_body(),
            AuthoredCollision::new(TREE),
        ))
        .id();
    scene.settle();
    assert_eq!(
        scene.app.world().get::<AuthoredCollisionStatus>(tree),
        Some(&AuthoredCollisionStatus::Attached {
            shapes: 10,
            trimesh_as_hull: 0
        })
    );
    let shape = &scene.app.world().get::<Collider>(tree).expect("collider").shape;
    assert!(
        matches!(shape, ColliderShape::Compound { shapes } if shapes.len() == 10),
        "{shape:?}"
    );
    let limbs: Vec<WorldCapsule> = world_capsules(&plant())
        .iter()
        .map(|c| c.mapped(|p| along(position, rotate(rotation, forward_turn(p)), 1.0), 1.0))
        .collect();
    assert_limbs_stop_and_gaps_pass(&scene.queries(), &limbs, tree);
}

/// The fixture tree's collision set and seat, read from the cook as a host does.
fn cooked_proxy(server: &mut AssetServer) -> SceneryProxy {
    let drawn: Vec<[f32; 3]> = load_mesh_collider(server, TREE)
        .expect("drawn mesh")
        .vertices
        .iter()
        .map(|v| v.to_array())
        .collect();
    SceneryProxy {
        seat: MeshSeat::from_points(&drawn).expect("seat"),
        set: load_authored_collision(server, TREE)
            .expect("collision set")
            .expect("proxies"),
    }
}

/// Trees of every size, turned and leaning, over a sloped `width` metre map with one tree per
/// `cell` metres.
fn scattered(proxy: &SceneryProxy, width: f32, cell: f32) -> SceneryBake {
    let n = 65u32;
    let heights = (0..n * n)
        .map(|i| 0.2 + 0.5 * (i % n) as f32 / n as f32 + 0.2 * (i / n) as f32 / n as f32)
        .collect();
    let map = TerrainMap::from_heights(n, n, heights, width, width * 0.4, 0.0).expect("map");
    let set = ScatterSet {
        seed: 77,
        classes: vec![ScatterClass {
            name: "trees".into(),
            meshes: vec![ScatterMeshRef {
                mesh: TREE.into(),
                weight: 1.0,
                min_scale: 0.8,
                max_scale: 1.3,
                scale_bias: 1.0,
            }],
            cell_size: cell,
            density: 1.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    bake_scenery(
        &set,
        PlacementInputs {
            map: &map,
            holes: None,
            layers: None,
            density_maps: None,
        },
        &PlacementOrigin::MapEdge,
        None,
        |_| {
            Some(MeshExtent {
                footprint: [3.0, 3.0],
                height: proxy.seat.height,
            })
        },
        |path| (path == TREE).then(|| proxy.clone()),
        &SceneryColliderSettings::default(),
    )
    .expect("bake")
}

#[test]
fn a_scattered_tree_stops_a_ray_and_a_sphere_at_its_limbs_and_not_between_them() {
    let mut scene = Scene::new("plant-capsules-scattered");
    let proxy = cooked_proxy(&mut scene.app.world_mut().resource_mut::<AssetServer>());
    let baked = scattered(&proxy, 256.0, 40.0);
    assert!(baked.spheres.is_empty(), "a tree with capsules also got a sphere");
    assert_eq!(baked.meshes.len(), 1);
    assert_eq!(baked.shape_count(), 10 * baked.instances.len());

    let entities: Vec<regia_ecs::prelude::Entity> = baked
        .instances
        .iter()
        .map(|i| {
            let set = &baked.meshes[i.mesh as usize].set;
            let (collider, _) = collider_from_set_scaled(set, false, i.scale).expect("collider");
            scene
                .app
                .world_mut()
                .spawn((i.transform(), RigidBody::static_body(), collider))
                .id()
        })
        .collect();
    scene.settle();
    let queries = scene.queries();
    let mut checked = 0;
    for (i, tree) in baked.instances.iter().enumerate() {
        let position = tree.translation.map(f64::from);
        // Another tree within reach of the rays would answer for this one.
        let alone = baked.instances.iter().enumerate().all(|(k, other)| {
            let d = sub(other.translation.map(f64::from), position);
            k == i || dot(d, d) > 16.0 * 16.0
        });
        if !alone {
            continue;
        }
        let (rotation, scale) = (tree.rotation.map(f64::from), f64::from(tree.scale));
        let limbs: Vec<WorldCapsule> = world_capsules(&plant())
            .iter()
            .map(|c| {
                c.mapped(
                    |p| along(position, rotate(rotation, forward_turn(p)), scale),
                    scale,
                )
            })
            .collect();
        assert_limbs_stop_and_gaps_pass(&queries, &limbs, entities[i]);
        checked += 1;
    }
    assert!(checked >= 5, "{checked} trees stand alone");
}

/// The cost ADR-17161 states: 5000 trees of ten capsules bake to one set and 36 bytes an instance.
/// Prints the times of this machine (`--nocapture`); asserts only what does not depend on it.
#[test]
fn five_thousand_trees_share_one_set() {
    let mut scene = Scene::new("plant-capsules-forest");
    let proxy = cooked_proxy(&mut scene.app.world_mut().resource_mut::<AssetServer>());
    let start = std::time::Instant::now();
    // 71 × 71 cells.
    let baked = scattered(&proxy, 1136.0, 16.0);
    let bake_time = start.elapsed();
    let trees = baked.instances.len();
    assert!((4000..=5041).contains(&trees), "{trees} trees");
    assert_eq!(baked.meshes.len(), 1);
    assert_eq!(baked.shape_count(), 10 * trees);
    assert_eq!(size_of_val(&baked.instances[0]), 36);
    let start = std::time::Instant::now();
    for i in &baked.instances {
        let set = &baked.meshes[i.mesh as usize].set;
        let (collider, _) = collider_from_set_scaled(set, false, i.scale).expect("collider");
        scene
            .app
            .world_mut()
            .spawn((i.transform(), RigidBody::static_body(), collider));
    }
    let spawn_time = start.elapsed();
    let start = std::time::Instant::now();
    scene.settle();
    println!(
        "{trees} trees, {} capsules: bake {bake_time:?}, spawn {spawn_time:?}, first 6 frames {:?}, instances {} bytes, colliders {} bytes",
        baked.shape_count(),
        start.elapsed(),
        trees * size_of_val(&baked.instances[0]),
        trees * 10 * size_of::<(Transform, ColliderShape)>(),
    );
    let start = std::time::Instant::now();
    for _ in 0..60 {
        scene.app.update();
    }
    println!("60 idle frames {:?}", start.elapsed());
    let queries = scene.queries();
    let start = std::time::Instant::now();
    let mut hits = 0;
    for i in &baked.instances {
        // Square at the axis of the lowest trunk capsule, which spans this height at every scale.
        let from = i.transform().transform_point(Vec3::new(2.0, 1.0, 0.0));
        let dir = i.transform().rotation * Vec3::NEG_X;
        hits += u32::from(queries.raycast(from, dir, 10.0, QueryFilter::new()).is_some());
    }
    println!("{trees} rays {:?}, {hits} hits", start.elapsed());
    assert_eq!(hits as usize, trees, "a ray missed its tree's trunk");
}
