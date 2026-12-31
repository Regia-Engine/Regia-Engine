// SPDX-License-Identifier: MPL-2.0
//! `spawn_model` and `scene.spawn_model` on cooked glTF files, from the loose cook cache and from
//! a pak: hierarchy, materials, morph targets, skins, clips, failures, cancelling and sharing.

use std::collections::BTreeMap;
use std::f32::consts::FRAC_PI_4;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use regia_agent::protocol::{Request, Response};
use regia_agent::server::Inbound;
use regia_agent::{AgentConfig, AgentInbox, AgentPermissions, AgentPlugin, AgentSettings};
use regia_animation::{AnimationPlugin, Animator, SkinnedMesh};
use regia_app::prelude::*;
use regia_asset::{AssetServer, AssetServerSettings};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform, pack_cooked_directory_with};
use regia_core::math::{Mat4, Quat, Vec3};
use regia_framework::model_spawn::{
    ModelAnimations, ModelFailed, ModelLoads, ModelReady, ModelSpawnPlugin, ModelStatus, SpawnModelExt,
    SpawnedModel,
};
use regia_framework::skinning::SkinnedMeshPlugin;
use regia_render::{
    CpuMesh, DirectionalLightUniform, FrameMesh, FrameRenderer, FrameScene, JointMatrix, LabMaterial,
    LabMesh, LabScene, LabVertex, MaterialLabel, MeshMorphTargets, MeshRenderer, RenderDevice, SkinJoints,
    mesh_key,
};
use regia_scene::components::{MorphWeights, Name};
use regia_scene::{GlobalTransform, Transform};
use regia_test_utils::TempDir;
use serde_json::{Value, json};

const TANK: &str = "models/tank.glb";

fn f32s(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn glb(json: &Value, bin: &[u8]) -> Vec<u8> {
    let mut json_bytes = serde_json::to_vec(json).expect("json");
    while !json_bytes.len().is_multiple_of(4) {
        json_bytes.push(b' ');
    }
    assert!(bin.len().is_multiple_of(4), "the fixture's buffer is aligned");
    let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend(b"glTF");
    out.extend(2u32.to_le_bytes());
    out.extend((total as u32).to_le_bytes());
    out.extend((json_bytes.len() as u32).to_le_bytes());
    out.extend(b"JSON");
    out.extend(&json_bytes);
    out.extend((bin.len() as u32).to_le_bytes());
    out.extend(b"BIN\0");
    out.extend(bin);
    out
}

/// ```text
/// Base ─ Turret (y 1, yaw 90°) ─ Barrel (z 1, two materials) ─ socket_muzzle (z 0.5)
/// Rig (x 3) ─ Hip (y 0.5) ─ Hand (y 1)       Skinny (skin Hip, Hand)
/// Face (x -2, one morph target)              clip Wave: Hand turns 90° about z in 1 s
/// ```
fn tank_glb() -> Vec<u8> {
    let hip_bind = Mat4::from_translation(Vec3::new(-3.0, -0.5, 0.0));
    let hand_bind = Mat4::from_translation(Vec3::new(-3.0, -1.5, 0.0));
    let quarter = [0.0, 0.0, FRAC_PI_4.sin(), FRAC_PI_4.cos()];
    let mut bin = Vec::new();
    let mut views = Vec::new();
    let mut view = |bytes: &[u8]| {
        views.push(json!({ "buffer": 0, "byteOffset": bin.len(), "byteLength": bytes.len() }));
        bin.extend_from_slice(bytes);
    };
    view(&f32s(&[-0.4, -0.4, 0.0, 0.4, -0.4, 0.0, 0.0, 0.4, 0.0]));
    view(&f32s(&[-0.4, -0.4, 0.2, 0.4, -0.4, 0.2, 0.0, 0.4, 0.2]));
    view(&f32s(&[2.6, 0.5, 0.0, 3.4, 0.5, 0.0, 3.0, 1.3, 0.0]));
    view(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
    view(&f32s(&[
        1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
    ]));
    view(&f32s(
        &[hip_bind.to_cols_array(), hand_bind.to_cols_array()].concat(),
    ));
    view(&f32s(&[0.0, 0.0, 0.1, 0.0, 0.0, 0.2, 0.0, 0.0, 0.3]));
    view(&f32s(&[0.0, 1.0]));
    view(&f32s(&[[0.0, 0.0, 0.0, 1.0], quarter].concat()));
    let vec3 = |view: usize, min: [f32; 3], max: [f32; 3]| json!({ "bufferView": view, "componentType": 5126, "count": 3, "type": "VEC3", "min": min, "max": max });
    let paint = |name: &str, color: [f32; 4]| json!({ "name": name, "pbrMetallicRoughness": { "baseColorFactor": color, "metallicFactor": 0.0 } });
    let source = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0, 4, 7, 8] }],
        "nodes": [
            { "name": "Base", "children": [1] },
            { "name": "Turret", "translation": [0.0, 1.0, 0.0],
              "rotation": [0.0, FRAC_PI_4.sin(), 0.0, FRAC_PI_4.cos()], "children": [2] },
            { "name": "Barrel", "translation": [0.0, 0.0, 1.0], "mesh": 0, "children": [3] },
            { "name": "socket_muzzle", "translation": [0.0, 0.0, 0.5] },
            { "name": "Rig", "translation": [3.0, 0.0, 0.0], "children": [5] },
            { "name": "Hip", "translation": [0.0, 0.5, 0.0], "children": [6] },
            { "name": "Hand", "translation": [0.0, 1.0, 0.0] },
            { "name": "Skinny", "mesh": 1, "skin": 0 },
            { "name": "Face", "translation": [-2.0, 0.0, 0.0], "mesh": 2 }
        ],
        "meshes": [
            { "primitives": [
                { "attributes": { "POSITION": 0 }, "material": 0 },
                { "attributes": { "POSITION": 1 }, "material": 1 }
            ] },
            { "primitives": [
                { "attributes": { "POSITION": 2, "JOINTS_0": 3, "WEIGHTS_0": 4 }, "material": 1 }
            ] },
            { "primitives": [
                { "attributes": { "POSITION": 0 }, "material": 0, "targets": [{ "POSITION": 6 }] }
            ] }
        ],
        "materials": [paint("RedMetal", [0.9, 0.05, 0.05, 1.0]), paint("WhitePaint", [0.9, 0.9, 0.9, 1.0])],
        "skins": [{ "joints": [5, 6], "inverseBindMatrices": 5 }],
        "animations": [{
            "name": "Wave",
            "samplers": [{ "input": 7, "output": 8 }],
            "channels": [{ "sampler": 0, "target": { "node": 6, "path": "rotation" } }]
        }],
        "buffers": [{ "byteLength": bin.len() }],
        "bufferViews": views,
        "accessors": [
            vec3(0, [-0.4, -0.4, 0.0], [0.4, 0.4, 0.0]),
            vec3(1, [-0.4, -0.4, 0.2], [0.4, 0.4, 0.2]),
            vec3(2, [2.6, 0.5, 0.0], [3.4, 1.3, 0.0]),
            { "bufferView": 3, "componentType": 5121, "count": 3, "type": "VEC4" },
            { "bufferView": 4, "componentType": 5126, "count": 3, "type": "VEC4" },
            { "bufferView": 5, "componentType": 5126, "count": 2, "type": "MAT4" },
            vec3(6, [0.0, 0.0, 0.1], [0.0, 0.0, 0.3]),
            { "bufferView": 7, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.0], "max": [1.0] },
            { "bufferView": 8, "componentType": 5126, "count": 2, "type": "VEC4" }
        ]
    });
    glb(&source, &bin)
}

/// A cooked project holding `assets/models/tank.glb`.
fn project(name: &str) -> TempDir {
    let root = TempDir::new(name);
    std::fs::create_dir_all(root.join("assets/models")).expect("assets");
    std::fs::write(root.join("assets").join(TANK), tank_glb()).expect("glb");
    let report = cook_project(CookOptions::for_host(root.to_path_buf())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    root
}

fn open(root: &Path, content_dir: Option<&Path>) -> AssetServer {
    AssetServer::open(AssetServerSettings {
        project_root: root.to_path_buf(),
        platform: host_platform().to_string(),
        content_dir: content_dir.map(Path::to_path_buf),
    })
    .expect("server")
}

/// The project's assets as loose cooked files, then as a pak.
fn loose_and_packed(root: &Path) -> [(&'static str, AssetServer); 2] {
    let cache = regia_asset::cooked_cache_dir(root, host_platform());
    let content = root.join("content");
    pack_cooked_directory_with(&cache, &content, &BTreeMap::new(), true, true).expect("pak");
    let packed = open(root, Some(&content));
    assert!(packed.has_paks());
    [("loose", open(root, None)), ("packed", packed)]
}

/// A game app that spawns models from `server` and steps 1/4 s per update.
fn game(server: Option<AssetServer>) -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins(regia_scene::ScenePlugin)
        .add_plugins(AnimationPlugin)
        .add_plugins(SkinnedMeshPlugin)
        .add_plugins(ModelSpawnPlugin)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(250)));
    if let Some(server) = server {
        app.insert_resource(server);
    }
    app
}

/// Runs frames until every requested model is spawned or failed.
fn settle(app: &mut App) {
    app.update();
    while app.world().resource::<ModelLoads>().in_flight() > 0 {
        std::thread::yield_now();
        app.update();
    }
}

fn drain<M: Message>(app: &mut App) -> Vec<M> {
    app.world_mut().resource_mut::<Messages<M>>().drain().collect()
}

/// The root's descendant called `name`.
fn find(world: &World, root: Entity, name: &str) -> Entity {
    let mut open = vec![root];
    while let Some(entity) = open.pop() {
        if entity != root && world.get::<Name>(entity).is_some_and(|n| n.as_str() == name) {
            return entity;
        }
        open.extend(world.get::<Children>(entity).into_iter().flat_map(|c| c.iter()));
    }
    panic!("no `{name}` under the root")
}

fn parent(world: &World, entity: Entity) -> Entity {
    world.get::<ChildOf>(entity).expect("a child").parent()
}

fn local(world: &World, entity: Entity) -> Transform {
    *world.get::<Transform>(entity).expect("a transform")
}

/// `point` under a palette entry.
fn moved(joint: &JointMatrix, point: Vec3) -> Vec3 {
    Vec3::from_array(joint.m.map(|[x, y, z, w]| Vec3::new(x, y, z).dot(point) + w))
}

#[track_caller]
fn assert_near(a: Vec3, b: Vec3, what: &str) {
    assert!(a.distance(b) < 1e-4, "{what}: {a} is not {b}");
}

#[test]
fn spawn_model_builds_the_node_hierarchy() {
    let root_dir = project("spawn-model-hierarchy");
    for (form, server) in loose_and_packed(&root_dir) {
        let mut app = game(Some(server));
        let at = Transform::from_translation(Vec3::new(10.0, 0.0, 0.0));
        let root = app.world_mut().spawn_model(TANK, at);
        assert_eq!(local(app.world(), root), at, "{form}: the root is usable at once");
        assert_eq!(app.world().get::<ModelStatus>(root), Some(&ModelStatus::Loading));
        assert!(app.world().get::<Children>(root).is_none(), "{form}");

        settle(&mut app);
        let ready = drain::<ModelReady>(&mut app);
        assert_eq!(
            ready,
            [ModelReady {
                root,
                path: TANK.to_string(),
                has_nodes: true,
                nodes: 9,
                parts: 4,
                clips: 1,
                warnings: Vec::new(),
            }],
            "{form}"
        );
        assert!(drain::<ModelFailed>(&mut app).is_empty(), "{form}");

        let world = app.world();
        assert_eq!(world.get::<ModelStatus>(root), Some(&ModelStatus::Ready));
        assert_eq!(local(world, root), at, "{form}: the root keeps its transform");
        let [base, turret, barrel, muzzle, face] =
            ["Base", "Turret", "Barrel", "socket_muzzle", "Face"].map(|name| find(world, root, name));
        assert_eq!(parent(world, base), root, "{form}");
        assert_eq!(parent(world, turret), base, "{form}");
        assert_eq!(parent(world, barrel), turret, "{form}");
        assert_eq!(parent(world, muzzle), barrel, "{form}");
        assert_eq!(parent(world, face), root, "{form}");
        assert_near(local(world, turret).translation, Vec3::Y, "turret");
        assert!(
            local(world, turret)
                .rotation
                .angle_between(Quat::from_rotation_y(2.0 * FRAC_PI_4))
                < 1e-3,
            "{form}: the turret keeps its yaw"
        );
        assert_near(local(world, barrel).translation, Vec3::Z, "barrel");
        assert_near(local(world, muzzle).translation, Vec3::Z * 0.5, "muzzle");

        // Both primitives draw, each with its material, the second on a child of the node.
        let second = find(world, root, "Barrel#WhitePaint");
        assert_eq!(parent(world, second), barrel, "{form}");
        assert_eq!(local(world, second), Transform::IDENTITY, "{form}");
        for (entity, label) in [(barrel, "RedMetal"), (second, "WhitePaint")] {
            let renderer = world.get::<MeshRenderer>(entity).expect("a drawn part");
            assert_eq!(
                world.get::<MaterialLabel>(entity).map(|l| l.0.as_str()),
                Some(label)
            );
            // Node space: the triangle stays around the node's own origin.
            assert!(
                renderer
                    .mesh
                    .vertices
                    .iter()
                    .all(|v| Vec3::from(v.position).length() < 0.7),
                "{form}: {label} is in node space"
            );
        }

        let targets = world.get::<MeshMorphTargets>(face).expect("morph targets");
        assert_eq!(targets.targets.len(), 1, "{form}");
        assert_eq!(
            world.get::<MorphWeights>(face).map(|w| w.0.clone()),
            Some(vec![0.0])
        );
        let spawned = world.get::<SpawnedModel>(root).expect("the entity table");
        assert_eq!(spawned.node("Turret"), Some(turret), "{form}");
    }
}

/// Rewrites the cooked tank as model version 1: parts without a node index, and no node table.
fn downgrade_to_version_1(root: &Path) {
    let gltf = open(root, None)
        .id_for_path(TANK)
        .or_else(|| open(root, None).id_for_path(&format!("assets/{TANK}")));
    let id = regia_render::cooked_model::model_id(gltf.expect("the tank is cooked"));
    let file = regia_asset::cooked_cache_dir(root, host_platform()).join(regia_asset::cooked_file_name(id));
    let bytes = std::fs::read(&file).expect("the cooked model");
    let (mut header, model) = regia_asset::load_model_bytes(&bytes).expect("a cooked model");
    let parts: Vec<_> = model
        .parts
        .iter()
        .map(|part| (part.mesh, part.material, &part.node))
        .collect();
    let payload = postcard::to_allocvec(&(1_u32, parts)).expect("encode");
    header.payload_len = payload.len() as u64;
    let bytes = regia_asset::encode_cooked_file(&header, &payload).expect("a cooked file");
    std::fs::write(&file, bytes).expect("write the cooked model");
}

/// A version 1 model says that it has no nodes. Its parts are under the root in model space, and
/// its skeleton still gets joints.
#[test]
fn a_version_1_model_spawns_its_parts_under_the_root() {
    let root_dir = project("spawn-model-version-1");
    downgrade_to_version_1(&root_dir);
    for (form, server) in loose_and_packed(&root_dir) {
        let mut app = game(Some(server));
        let root = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
        settle(&mut app);
        let ready = drain::<ModelReady>(&mut app);
        assert_eq!(
            ready,
            [ModelReady {
                root,
                path: TANK.to_string(),
                has_nodes: false,
                nodes: 0,
                parts: 4,
                clips: 1,
                warnings: Vec::new(),
            }],
            "{form}"
        );

        let world = app.world();
        for name in ["Barrel", "Barrel#WhitePaint", "Skinny", "Face"] {
            let part = find(world, root, name);
            assert_eq!(parent(world, part), root, "{form}: {name}");
            assert_eq!(local(world, part), Transform::IDENTITY, "{form}: {name}");
            assert!(world.get::<MeshRenderer>(part).is_some(), "{form}: {name} draws");
        }
        // Model space: the barrel's triangle is where Base, Turret and Barrel put it, after the cook's
        // half turn about +Y from glTF's +Z front to the engine's -Z forward (gltf-conventions.md).
        let barrel = find(world, root, "Barrel");
        let mesh = &world.get::<MeshRenderer>(barrel).expect("a drawn part").mesh;
        let at = Quat::from_rotation_y(4.0 * FRAC_PI_4) * Vec3::new(1.0, 1.0, 0.0);
        assert!(
            mesh.vertices
                .iter()
                .all(|v| Vec3::from(v.position).distance(at) < 0.7),
            "{form}: the barrel is in model space"
        );
        let skin = world
            .get::<SkinnedMesh>(find(world, root, "Skinny"))
            .expect("a skinned part");
        let [hip, hand] = ["Hip", "Hand"].map(|name| find(world, root, name));
        assert_eq!(skin.joints, [hip, hand], "{form}");
        assert_eq!(parent(world, hip), root, "{form}");
        assert_eq!(parent(world, hand), hip, "{form}");
    }
}

#[test]
fn spawn_model_binds_skins_and_animations() {
    let root_dir = project("spawn-model-skins");
    for (form, server) in loose_and_packed(&root_dir) {
        let mut app = game(Some(server));
        let at = Transform::from_translation(Vec3::new(10.0, 2.0, 0.0));
        let root = app.world_mut().spawn_model(TANK, at);
        settle(&mut app);
        app.update();

        let world = app.world();
        let [skinny, hip, hand] = ["Skinny#WhitePaint", "Hip", "Hand"].map(|name| find(world, root, name));
        let skin = world.get::<SkinnedMesh>(skinny).expect("a skinned part").clone();
        assert_eq!(
            skin.joints,
            [hip, hand],
            "{form}: the joints are the model's node entities"
        );
        assert_eq!(parent(world, hand), hip, "{form}");
        let bind = world.get::<SkinJoints>(skinny).expect("a palette");
        for joint in &bind.palette {
            let offset = moved(joint, Vec3::ONE);
            assert_near(offset, Vec3::ONE, "the bind pose leaves vertices in place");
        }
        // The joints stand where the skeleton puts them, under the root's transform.
        let globals = skin.skeleton.bind_globals();
        for (&joint, global) in skin.joints.iter().zip(&globals) {
            let want = at.compute_affine().transform_point3(global.w_axis.truncate());
            let have = world
                .get::<GlobalTransform>(joint)
                .expect("a global")
                .translation();
            assert_near(have, want, "joint position");
        }

        let animations = world.get::<ModelAnimations>(root).expect("the clips");
        assert_eq!(animations.clips.len(), 1, "{form}");
        assert_eq!(animations.skeletons.len(), 1, "{form}");
        let wave = animations
            .clip("Wave")
            .expect("the clip by its source name")
            .clone();
        assert_eq!(wave.skeleton, Some(0), "{form}");
        assert!(wave.path.ends_with("#clip/Wave"), "{form}: {}", wave.path);
        let rest = local(world, hand);

        app.world_mut()
            .entity_mut(skinny)
            .insert(Animator::single((*wave.clip).clone(), true));
        for _ in 0..3 {
            app.update();
        }
        let world = app.world();
        let turned = local(world, hand).rotation.angle_between(rest.rotation);
        assert!(turned > 0.2, "{form}: the clip turns the hand ({turned} rad)");
        assert_near(local(world, hand).translation, rest.translation, "hand offset");
        let palette = &world.get::<SkinJoints>(skinny).expect("a palette").palette;
        assert!(
            moved(&palette[1], Vec3::ONE).distance(Vec3::ONE) > 0.05,
            "{form}: the mesh follows the hand"
        );
    }
}

#[test]
fn spawn_model_reports_a_missing_file() {
    // No such asset.
    let root_dir = project("spawn-model-missing");
    let mut app = game(Some(open(&root_dir, None)));
    let root = app
        .world_mut()
        .spawn_model("models/gone.glb", Transform::IDENTITY);
    settle(&mut app);
    let failed = drain::<ModelFailed>(&mut app);
    assert_eq!(failed.len(), 1);
    assert_eq!(
        (failed[0].root, failed[0].path.as_str()),
        (root, "models/gone.glb")
    );
    assert_eq!(failed[0].code, "model_not_found");
    assert!(
        failed[0].reason.contains("models/gone.glb"),
        "{}",
        failed[0].reason
    );
    let world = app.world();
    assert_eq!(
        world.get::<ModelStatus>(root),
        Some(&ModelStatus::Failed {
            code: "model_not_found".to_string(),
            reason: failed[0].reason.clone(),
        })
    );
    assert!(world.get::<Children>(root).is_none());

    // The manifest names the model, but its cooked file is gone.
    let mut app = game(Some(open(&root_dir, None)));
    let cache = regia_asset::cooked_cache_dir(&root_dir, host_platform());
    std::fs::remove_dir_all(&cache).expect("remove the cooked files");
    let root = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    settle(&mut app);
    let failed = drain::<ModelFailed>(&mut app);
    assert_eq!(failed.len(), 1);
    assert_eq!((failed[0].root, failed[0].code), (root, "model_load_failed"));
    assert!(!failed[0].reason.is_empty());
    assert!(drain::<ModelReady>(&mut app).is_empty());

    // No asset server at all.
    let mut app = game(None);
    app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    settle(&mut app);
    assert_eq!(drain::<ModelFailed>(&mut app)[0].code, "asset_server_missing");
}

#[test]
fn despawn_while_loading_leaves_nothing() {
    let root_dir = project("spawn-model-cancel");
    let mut app = game(Some(open(&root_dir, None)));
    // Before the request is seen, and while the file is read.
    for updates in [0, 1] {
        let root = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
        for _ in 0..updates {
            app.world_mut().run_schedule(PreUpdate);
        }
        if app.world().get::<ModelStatus>(root) == Some(&ModelStatus::Ready) {
            // The read ended inside the first frame: nothing is loading any more.
            drain::<ModelReady>(&mut app);
        }
        app.world_mut().despawn(root);
        settle(&mut app);
        assert_eq!(app.world().resource::<ModelLoads>().in_flight(), 0);
        let world = app.world_mut();
        assert_eq!(world.query::<&MeshRenderer>().iter(world).count(), 0);
        assert_eq!(world.query::<&ChildOf>().iter(world).count(), 0);
        assert_eq!(world.query::<&Name>().iter(world).count(), 0);
        assert!(drain::<ModelReady>(&mut app).is_empty());
        assert!(drain::<ModelFailed>(&mut app).is_empty());
    }

    // A second root waiting for the same file still gets it.
    let gone = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    let kept = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    app.world_mut().run_schedule(PreUpdate);
    app.world_mut().despawn(gone);
    settle(&mut app);
    assert_eq!(app.world().get::<ModelStatus>(kept), Some(&ModelStatus::Ready));
    let world = app.world_mut();
    assert_eq!(world.query::<&MeshRenderer>().iter(world).count(), 4);
}

/// The root's drawn parts, by entity name.
fn renderers(world: &World, root: Entity) -> BTreeMap<String, MeshRenderer> {
    let spawned = world.get::<SpawnedModel>(root).expect("spawned");
    spawned
        .parts
        .iter()
        .map(|&part| {
            let name = world.get::<Name>(part).expect("a name").as_str().to_string();
            (name, world.get::<MeshRenderer>(part).expect("a renderer").clone())
        })
        .collect()
}

#[test]
fn two_spawns_share_gpu_meshes() {
    let root_dir = project("spawn-model-share");
    let mut app = game(Some(open(&root_dir, None)));
    // Two requests in one frame join one read; a third finds the model in memory.
    let first = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    let second = app
        .world_mut()
        .spawn_model(format!("assets/{TANK}"), Transform::from_translation(Vec3::X));
    app.world_mut().run_schedule(PreUpdate);
    assert!(app.world().resource::<ModelLoads>().in_flight() <= 1, "one read");
    settle(&mut app);
    let third = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    app.world_mut().run_schedule(PreUpdate);
    assert_eq!(
        app.world().resource::<ModelLoads>().in_flight(),
        0,
        "no second read"
    );
    let [a, b, c] = [first, second, third].map(|root| renderers(app.world(), root));
    assert_eq!(a.len(), 4);
    for (name, part) in &a {
        for other in [&b[name], &c[name]] {
            assert!(Arc::ptr_eq(&part.mesh, &other.mesh), "{name}: one mesh");
            assert!(
                Arc::ptr_eq(&part.material, &other.material),
                "{name}: one material"
            );
        }
    }

    // The renderer uploads the meshes for the first root and nothing for the others.
    let device = RenderDevice::headless().expect("a headless adapter (Mesa lavapipe or WARP)");
    let mut renderer = FrameRenderer::new();
    let lab = lab();
    let base = lab.as_frame_scene();
    let mut draw = |roots: &[&BTreeMap<String, MeshRenderer>]| {
        let meshes: Vec<Arc<CpuMesh>> = roots
            .iter()
            .flat_map(|parts| parts.values().map(|part| Arc::clone(&part.mesh)))
            .collect();
        renderer
            .render_offscreen(&device, &frame(&base, &meshes))
            .expect("frame");
        renderer.cache_stats().mesh_uploads
    };
    let one = draw(&[&a]);
    assert!(one >= 4, "the first root uploads its meshes ({one})");
    assert_eq!(draw(&[&a, &b, &c]), one, "the others draw the same buffers");

    // The last root frees the model; the next spawn reads it again.
    for root in [first, second, third] {
        app.world_mut().despawn(root);
    }
    drop((a, b, c));
    let again = app.world_mut().spawn_model(TANK, Transform::IDENTITY);
    settle(&mut app);
    assert_eq!(app.world().get::<ModelStatus>(again), Some(&ModelStatus::Ready));
}

fn lab() -> LabScene {
    let vertices: Vec<LabVertex> = [[-0.2, -0.2, 0.0], [0.2, -0.2, 0.0], [0.0, 0.2, 0.0]]
        .map(|p| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], [0.0, 0.0]))
        .to_vec();
    LabScene {
        width: 32,
        height: 32,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.1,
        far: 10.0,
        depth_prepass: false,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 5_000.0,
        double_sided: false,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -0.3, -1.0], [1.0; 3], 20_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial::default()],
        meshes: vec![LabMesh {
            vertices,
            indices: vec![0, 1, 2],
            ..LabMesh::unskinned()
        }],
    }
}

/// `base` drawing `meshes`, one object each, under their [`mesh_key`]s as the runtime does.
fn frame<'a>(base: &FrameScene<'a>, meshes: &'a [Arc<CpuMesh>]) -> FrameScene<'a> {
    let template = base.meshes[0];
    FrameScene {
        meshes: meshes
            .iter()
            .enumerate()
            .map(|(i, mesh)| FrameMesh {
                mesh_key: mesh_key(mesh),
                object_key: 0x0B1E_C700 + i as u64,
                vertices: &mesh.vertices,
                indices: &mesh.indices,
                ..template
            })
            .collect(),
        ..base.clone()
    }
}

#[test]
fn scene_spawn_model_e2e() {
    let root_dir = project("spawn-model-agent");
    let mut app = game(Some(open(&root_dir, None)));
    app.insert_resource(AgentSettings {
        project_dir: Some(root_dir.to_path_buf()),
    })
    .add_plugins(AgentPlugin);
    app.finish_plugins();
    let (inbox, inbox_rx) = crossbeam_channel::unbounded();
    app.insert_resource(AgentInbox(inbox_rx));
    app.insert_resource(AgentPermissions {
        config: AgentConfig {
            rate_limit_per_second: u32::MAX,
            ..AgentConfig::default()
        },
        source: None,
    });
    let call = |app: &mut App, method: &str, params: Value| -> Response {
        let (reply, replies) = crossbeam_channel::bounded(1);
        inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(1)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("queued");
        app.update();
        replies.try_recv().expect("the method answers in one frame")
    };

    let refused = call(
        &mut app,
        "scene.spawn_model",
        json!({ "path": "models/gone.glb" }),
    );
    let error = refused.error.expect("refused");
    assert_eq!(
        error.data.as_ref().and_then(|data| data["reason"].as_str()),
        Some("model_not_found")
    );
    let world = app.world_mut();
    assert_eq!(
        world.query::<&ModelStatus>().iter(world).count(),
        0,
        "nothing spawned"
    );

    let spawned = call(
        &mut app,
        "scene.spawn_model",
        json!({ "path": TANK, "transform": { "translation": [1.0, 2.0, 3.0] } }),
    );
    assert!(spawned.error.is_none(), "{:?}", spawned.error);
    let result = spawned.result.expect("a result");
    assert_eq!(result["path"], json!(TANK));
    assert_eq!(result["state"], json!("loading"));
    let root = result["entity"]
        .as_u64()
        .and_then(Entity::try_from_bits)
        .expect("an entity id");
    assert_near(
        local(app.world(), root).translation,
        Vec3::new(1.0, 2.0, 3.0),
        "root",
    );

    settle(&mut app);
    let read = call(&mut app, "scene.get_entity", json!({ "entity": root.to_bits() }));
    let text = read.result.expect("the root").to_string();
    assert!(text.contains("ModelStatus") && text.contains("Ready"), "{text}");
    let found = call(
        &mut app,
        "scene.query_entities",
        json!({ "name": "socket_muzzle" }),
    );
    assert!(
        found
            .result
            .expect("a result")
            .to_string()
            .contains("socket_muzzle"),
        "the hierarchy is in the scene"
    );
}
