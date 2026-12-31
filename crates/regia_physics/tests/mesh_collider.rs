// SPDX-License-Identifier: MPL-2.0
//! Triangle-mesh colliders cooked from mesh assets (spec 15 § 2, ADR-10569): a `MeshCollider`
//! naming a cooked glTF (its model's parts) or one cooked mesh gets a `ColliderShape::TriMesh`
//! that collides in a scene. Fixed steps only; temp projects from `unique_temp_dir`.

use std::time::Duration;

use regia_app::prelude::*;
use regia_asset::{
    AssetId, AssetManifest, AssetServer, AssetServerSettings, AssetTypeTag, COOKED_FORMAT_VERSION,
    CookedHeader, CookedIndexWidth, CookedMesh, CookedModel, CookedModelPart, ManifestEntry,
};
use regia_core::math::Vec3;
use regia_physics::{
    Collider, ColliderHandle, ColliderShape, MeshCollider, MeshColliderStatus, PhysicsPlugin, RigidBody,
    Velocity,
};
use regia_scene::Transform;

const DT: f64 = 1.0 / 60.0;

fn physics_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(DT)));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

/// A cooked mesh: a square `2 * half` meters wide at height `y`, two triangles facing up.
fn ground_mesh(half: f32, y: f32) -> CookedMesh {
    let positions: [[f32; 3]; 4] = [
        [-half, y, -half],
        [half, y, -half],
        [half, y, half],
        [-half, y, half],
    ];
    let indices: [u32; 6] = [0, 2, 1, 0, 3, 2];
    CookedMesh {
        aabb_min: [-half, y, -half],
        aabb_max: [half, y, half],
        bounding_sphere: [0.0, y, 0.0, half * std::f32::consts::SQRT_2],
        stream_positions: positions.iter().flatten().flat_map(|v| v.to_le_bytes()).collect(),
        stream_normals_tangents: vec![0; positions.len() * 8],
        stream_uv0: vec![0; positions.len() * 4],
        indices: indices.iter().flat_map(|i| i.to_le_bytes()).collect(),
        index_width: CookedIndexWidth::U32,
        vertex_count: positions.len() as u32,
        lods: Vec::new(),
        submeshes: Vec::new(),
        lod_metric: regia_asset::LOD_METRIC_ERROR,
        format_version: regia_asset::COOKED_MESH_FORMAT_VERSION,
        skin: None,
        stream_color0: Vec::new(),
        morph_targets: Vec::new(),
        skin_influences: regia_asset::DEFAULT_SKIN_INFLUENCES,
        stream_uv1: Vec::new(),
        deform_weights: Vec::new(),
        stream_curvature: Vec::new(),
    }
}

fn write_cooked(cache: &std::path::Path, id: AssetId, tag: AssetTypeTag, payload: &[u8]) {
    let header = CookedHeader {
        format_version: COOKED_FORMAT_VERSION,
        type_tag: tag.0,
        asset_id: id,
        importer_version: 1,
        dependencies: Vec::new(),
        payload_len: payload.len() as u64,
    };
    let file = regia_asset::encode_cooked_file(&header, payload).expect("cooked file");
    std::fs::write(cache.join(regia_asset::cooked_file_name(id)), file).expect("cooked file write");
}

/// A temp project with `assets/level/floor.glb` cooked: its model has two parts, a 10 m floor at
/// y = 0 and a 1 m step at y = 3 off to the side. Returns the root and the floor part's mesh id.
fn project() -> (std::path::PathBuf, AssetId) {
    let root = regia_test_utils::unique_temp_dir("physics-mesh-collider");
    let cache = regia_asset::cooked_cache_dir(&root, &regia_asset::current_platform());
    std::fs::create_dir_all(&cache).expect("cache dir");
    let gltf = AssetId::sub_asset(AssetId::default(), "mesh-collider-fixture");
    let floor = AssetId::sub_asset(gltf, "mesh/floor/primitive_0");
    let ledge = AssetId::sub_asset(gltf, "mesh/ledge/primitive_0");
    write_cooked(
        &cache,
        floor,
        AssetTypeTag::mesh(),
        &ground_mesh(5.0, 0.0).to_postcard().expect("mesh"),
    );
    let mut high = ground_mesh(0.5, 3.0);
    // Move the ledge 20 m along +X.
    for v in high.stream_positions.as_chunks_mut::<12>().0 {
        let x = f32::from_le_bytes([v[0], v[1], v[2], v[3]]) + 20.0;
        v[..4].copy_from_slice(&x.to_le_bytes());
    }
    write_cooked(
        &cache,
        ledge,
        AssetTypeTag::mesh(),
        &high.to_postcard().expect("mesh"),
    );
    let model = CookedModel {
        version: regia_asset::COOKED_MODEL_VERSION,
        nodes: Vec::new(),
        parts: [("floor", floor), ("ledge", ledge)]
            .into_iter()
            .map(|(node, mesh)| CookedModelPart {
                mesh,
                material: None,
                node: node.into(),
                node_index: None,
            })
            .collect(),
    };
    write_cooked(
        &cache,
        AssetId::sub_asset(gltf, "model"),
        AssetTypeTag::model(),
        &model.to_postcard().expect("model"),
    );
    AssetManifest {
        entries: vec![ManifestEntry {
            path: "assets/level/floor.glb".into(),
            id: gltf,
            type_path: "regia_asset::CookedModel".into(),
        }],
    }
    .write_to_cache(&cache)
    .expect("manifest write");
    (root, floor)
}

fn app_with_server(root: &std::path::Path) -> App {
    let mut app = physics_app();
    let server = AssetServer::open(AssetServerSettings {
        project_root: root.to_path_buf(),
        platform: regia_asset::current_platform(),
        content_dir: None,
    })
    .expect("asset server");
    app.insert_resource(server);
    app
}

fn ball(app: &mut App, at: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.25 },
                ..Collider::default()
            },
            Velocity::default(),
        ))
        .id()
}

fn height(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<Transform>(entity)
        .expect("transform")
        .translation
        .y
}

/// The acceptance: a static body whose collider is cooked from a glTF's meshes holds a ball dropped
/// on its floor part and on its ledge part; a ball beside the mesh falls past it.
#[test]
fn a_trimesh_cooked_from_a_mesh_asset_collides_in_a_scene() {
    let (root, _) = project();
    let mut app = app_with_server(&root);
    let level = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            MeshCollider::new("assets/level/floor.glb"),
        ))
        .id();
    let on_floor = ball(&mut app, Vec3::new(1.0, 2.0, 1.0));
    let on_ledge = ball(&mut app, Vec3::new(20.0, 5.0, 0.0));
    let beside = ball(&mut app, Vec3::new(10.0, 2.0, 0.0));
    for _ in 0..120 {
        app.update();
    }
    assert_eq!(
        app.world().get::<MeshColliderStatus>(level),
        Some(&MeshColliderStatus::Attached {
            parts: 2,
            vertices: 8,
            triangles: 4,
            as_hull: false
        })
    );
    let shape = &app.world().get::<Collider>(level).expect("collider").shape;
    assert!(matches!(shape, ColliderShape::TriMesh { .. }), "{shape:?}");
    assert!(
        app.world().get::<ColliderHandle>(level).is_some(),
        "rapier has the mesh"
    );
    let floor_y = height(&app, on_floor);
    assert!(
        (floor_y - 0.25).abs() < 0.02,
        "the ball rests on the floor part: y {floor_y}"
    );
    let ledge_y = height(&app, on_ledge);
    assert!(
        (ledge_y - 3.25).abs() < 0.02,
        "the ball rests on the ledge part: y {ledge_y}"
    );
    assert!(
        height(&app, beside) < -5.0,
        "nothing holds a ball beside the mesh"
    );
    std::fs::remove_dir_all(&root).ok();
}

/// One cooked mesh sub-asset, named by its id, collides alone; a dynamic body gets a hull when the
/// mesh encloses a volume and keeps a flat mesh as triangles; an unknown path fails with its code.
#[test]
fn a_mesh_id_attaches_alone_and_failures_carry_codes() {
    let (root, floor) = project();
    let mut app = app_with_server(&root);
    let only_floor = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            MeshCollider::new(floor.to_string()),
        ))
        .id();
    let flat_dynamic = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 50.0, 0.0)),
            RigidBody::dynamic(),
            MeshCollider::new(floor.to_string()),
        ))
        .id();
    let missing = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            MeshCollider::new("assets/level/missing.glb"),
        ))
        .id();
    let explicit = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::static_body(),
            Collider::default(),
            MeshCollider::new("assets/level/floor.glb"),
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(
        app.world().get::<MeshColliderStatus>(only_floor),
        Some(&MeshColliderStatus::Attached {
            parts: 1,
            vertices: 4,
            triangles: 2,
            as_hull: false
        })
    );
    assert_eq!(
        app.world().get::<MeshColliderStatus>(flat_dynamic),
        Some(&MeshColliderStatus::Attached {
            parts: 1,
            vertices: 4,
            triangles: 2,
            as_hull: false
        }),
        "a flat mesh has no hull and stays triangles (the step skips it for a dynamic body)"
    );
    match app.world().get::<MeshColliderStatus>(missing) {
        Some(MeshColliderStatus::Failed { code, .. }) => assert_eq!(code, "unknown_mesh"),
        other => panic!("expected unknown_mesh, got {other:?}"),
    }
    assert!(app.world().get::<Collider>(missing).is_none());
    assert!(
        app.world().get::<MeshColliderStatus>(explicit).is_none(),
        "an explicit Collider wins"
    );
    assert_eq!(app.world().get::<Collider>(explicit), Some(&Collider::default()));
    std::fs::remove_dir_all(&root).ok();
}

/// A dynamic body whose mesh encloses a volume (the glTF's two parts: floor and ledge) collides as
/// the hull of the vertices.
#[test]
fn a_dynamic_body_collides_as_the_hull_of_the_mesh() {
    let (root, _) = project();
    let mut app = app_with_server(&root);
    let body = app
        .world_mut()
        .spawn((
            Transform::IDENTITY,
            RigidBody::dynamic(),
            MeshCollider::new("assets/level/floor.glb"),
        ))
        .id();
    app.update();
    app.update();
    assert!(matches!(
        app.world().get::<MeshColliderStatus>(body),
        Some(MeshColliderStatus::Attached { as_hull: true, .. })
    ));
    let shape = &app.world().get::<Collider>(body).expect("collider").shape;
    assert!(matches!(shape, ColliderShape::ConvexHull { .. }), "{shape:?}");
    std::fs::remove_dir_all(&root).ok();
}
