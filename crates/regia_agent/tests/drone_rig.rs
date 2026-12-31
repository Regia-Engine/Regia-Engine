// SPDX-License-Identifier: MPL-2.0
//! The authored drone model contract (ADR-16992, `book/agents/film-contracts.md`), from a glTF file
//! through the real cook and loader to a flying multirotor: rotor nodes bind by name and turn in
//! the direction of their rotor, a wrong set of rotor nodes is an error that names the node, the
//! arm clips fold and deploy the arms, and the procedural model stays the default.

use std::f32::consts::{FRAC_PI_2, PI};
use std::time::Duration;

use regia::prelude::*;
use regia_animation::AnimationClip;
use regia_asset::{AssetServer, AssetServerSettings, current_platform};
use regia_asset_pipeline::gltf_anim::{GltfAnimSettings, import_gltf_animation_with_base};
use regia_asset_pipeline::{CookOptions, cook_project};
use regia_core::math::{Quat, Vec3};
use regia_framework::drone::model::{SpawnedPlayableDrone, spawn_playable_drone};
use regia_framework::drone::rig::{DroneArmState, DroneRig, pose_drone_arms};
use regia_framework::drone::rig_model::attach_drone_rig;
use regia_framework::drone::{DronePlugin, DroneRotorVisual, DroneViewMode, DroneVisualModel};
use regia_physics::PhysicsPlugin;
use regia_physics::multirotor::{MultirotorConfig, MultirotorTelemetry};
use regia_render::cooked_model::{CookedModelLods, CookedModelLodsOptions, load_cooked_models_all_lods_with};
use regia_render::{MeshLodChain, MeshRenderer};
use regia_scene::{ScenePlugin, Transform};
use regia_test_utils::TempDir;
use serde_json::{Value, json};

/// Frame time: at 14 000 rpm a rotor turns 0.23 of a revolution in it, so the signed angle between
/// two frames is unambiguous.
const FRAME: Duration = Duration::from_millis(1);

/// A quadcopter model: a root with a two-level hull and four arms, each arm with one of `rotors`
/// at the position of the quad-X rotor with the same index. A rotor's blade is a quad along +X.
/// With `clips` the file has the animations `folded` and `deployed`, which turn every arm by 90
/// degrees about +Y and back.
fn drone_glb(rotors: &[&str], clips: bool) -> Vec<u8> {
    let config = MultirotorConfig::quad_x();
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let mut bin: Vec<u8> = Vec::new();
    let mut views = Vec::new();
    let mut accessors = Vec::new();
    let mut push = |bytes: Vec<u8>, mut accessor: Value| {
        views.push(json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": bytes.len()}));
        accessor["bufferView"] = json!(views.len() - 1);
        accessors.push(accessor);
        bin.extend_from_slice(&bytes);
    };
    let floats = |values: &[f32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    let words = |values: &[u32]| values.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
    push(
        floats(&[0.0, 0.0, 0.01, 0.1, 0.0, 0.01, 0.1, 0.0, -0.01, 0.0, 0.0, -0.01]),
        json!({"componentType": 5126, "count": 4, "type": "VEC3", "min": [0.0, 0.0, -0.01], "max": [0.1, 0.0, 0.01]}),
    );
    push(
        words(&[0, 1, 2, 0, 2, 3]),
        json!({"componentType": 5125, "count": 6, "type": "SCALAR"}),
    );
    push(
        words(&[0, 1, 2]),
        json!({"componentType": 5125, "count": 3, "type": "SCALAR"}),
    );
    push(
        floats(&[0.0, 1.0]),
        json!({"componentType": 5126, "count": 2, "type": "SCALAR", "min": [0.0], "max": [1.0]}),
    );
    let (rest, folded) = ([0.0, 0.0, 0.0, 1.0], [0.0, half, 0.0, half]);
    for keys in [[rest, folded], [folded, rest]] {
        push(
            floats(&keys.concat()),
            json!({"componentType": 5126, "count": 2, "type": "VEC4"}),
        );
    }

    let mesh = |indices: u32| json!({"primitives": [{"attributes": {"POSITION": 0}, "indices": indices, "material": 0}]});
    // Node 0 is the root, 1 and 2 the hull levels, then one arm and one rotor per entry.
    let arms: Vec<usize> = (0..rotors.len()).map(|i| 3 + 2 * i).collect();
    let children = [vec![1, 2], arms.clone()].concat();
    let mut nodes = vec![
        json!({"name": "body", "children": children}),
        json!({"name": "hull_LOD0", "mesh": 0}),
        json!({"name": "hull_LOD1", "mesh": 1}),
    ];
    for (i, name) in rotors.iter().enumerate() {
        let p = config.rotors[i % config.rotors.len()].position;
        nodes.push(json!({"name": format!("arm_{i}"), "children": [arms[i] + 1]}));
        // The importer turns glTF's +Z forward to -Z: a half turn about +Y.
        nodes.push(json!({"name": name, "mesh": 2, "translation": [-p.x, p.y, -p.z]}));
    }
    let mut source = json!({
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": bin.len()}],
        "bufferViews": views,
        "accessors": accessors,
        "materials": [{"name": "Paint"}],
        "meshes": [mesh(1), mesh(2), mesh(1)],
        "nodes": nodes,
        "scenes": [{"nodes": [0]}],
        "scene": 0
    });
    if clips {
        let clip = |name: &str, output: u32| {
            json!({
                "name": name,
                "samplers": [{"input": 3, "output": output, "interpolation": "LINEAR"}],
                "channels": arms.iter()
                    .map(|arm| json!({"sampler": 0, "target": {"node": arm, "path": "rotation"}}))
                    .collect::<Vec<_>>()
            })
        };
        source["animations"] = json!([clip("folded", 4), clip("deployed", 5)]);
    }

    let mut text = serde_json::to_vec(&source).expect("json");
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let total = 12 + 8 + text.len() + 8 + bin.len();
    let mut glb = Vec::new();
    for word in [0x4654_6C67u32, 2, total as u32, text.len() as u32] {
        glb.extend_from_slice(&word.to_le_bytes());
    }
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&text);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"BIN\0");
    glb.extend_from_slice(&bin);
    glb
}

/// Cooks a [`drone_glb`] and loads it as [`attach_drone_rig`] asks for, with its clips.
fn load_drone(rotors: &[&str], clips: bool) -> (CookedModelLods, Vec<AnimationClip>) {
    let root = TempDir::new("drone-rig");
    let glb = drone_glb(rotors, clips);
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    std::fs::write(root.join("assets").join("drone.glb"), &glb).expect("glb");
    let report = cook_project(CookOptions::for_host(root.to_path_buf())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let mut server = AssetServer::open(AssetServerSettings {
        project_root: root.to_path_buf(),
        platform: current_platform(),
        content_dir: None,
    })
    .expect("server");
    let id = server.id_for_path("assets/drone.glb").expect("id");
    let options = CookedModelLodsOptions {
        node_local: true,
        ..CookedModelLodsOptions::default()
    };
    let model = load_cooked_models_all_lods_with(&mut server, &[id], options)
        .expect("load")
        .remove(0);
    let clips = import_gltf_animation_with_base(&glb, None, &GltfAnimSettings::default())
        .expect("clips")
        .node_clips;
    (model, clips)
}

fn drone_app() -> (App, SpawnedPlayableDrone) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, PhysicsPlugin, DronePlugin));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME));
    let spawned = spawn_playable_drone(
        app.world_mut(),
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 20.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
        DroneViewMode::ThirdPersonChase,
    )
    .expect("a playable drone");
    (app, spawned)
}

/// Position and rotation of `entity` relative to `ancestor`.
fn relative(world: &World, entity: Entity, ancestor: Entity) -> (Vec3, Quat) {
    let (mut position, mut rotation) = (Vec3::ZERO, Quat::IDENTITY);
    let mut at = entity;
    while at != ancestor {
        let local = world.get::<Transform>(at).expect("a transform");
        position = local.translation + local.rotation * position;
        rotation = local.rotation * rotation;
        at = world.get::<ChildOf>(at).expect("below the ancestor").parent();
    }
    (position, rotation)
}

/// The rotor visuals of `drone` as `(rotor index, entity)`, by index.
fn rotor_visuals(world: &mut World, drone: Entity) -> Vec<(usize, Entity)> {
    let mut found: Vec<(usize, Entity)> = world
        .query::<(Entity, &DroneRotorVisual)>()
        .iter(world)
        .filter(|(_, visual)| visual.drone == drone)
        .map(|(entity, visual)| (visual.rotor_index, entity))
        .collect();
    found.sort_unstable();
    found
}

/// The visual models of `drone`.
fn models(world: &mut World, drone: Entity) -> Vec<Entity> {
    world
        .query::<(Entity, &DroneVisualModel)>()
        .iter(world)
        .filter(|(_, visual)| visual.drone == drone)
        .map(|(entity, _)| entity)
        .collect()
}

/// Checks that each rotor sits at its configured position and turns about the drone's +Y with the
/// sign of its spin direction, by the angle its telemetry gives.
fn assert_rotors_turn_as_documented(app: &mut App, drone: Entity) {
    let config = MultirotorConfig::quad_x();
    let rotors = rotor_visuals(app.world_mut(), drone);
    assert_eq!(rotors.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [0, 1, 2, 3]);
    for (index, entity) in &rotors {
        let (position, _) = relative(app.world(), *entity, drone);
        let wanted = config.rotors[*index].position;
        assert!(
            position.distance(wanted) < 0.05,
            "rotor_{index} at {position}, configured at {wanted}"
        );
    }
    // The first fixed step gives the rotors their speed.
    let turning = |app: &App| {
        app.world()
            .get::<MultirotorTelemetry>(drone)
            .is_some_and(|t| t.rotors.iter().all(|r| r.rpm > 100.0))
    };
    for _ in 0..200 {
        if turning(app) {
            break;
        }
        app.update();
    }
    assert!(turning(app), "the rotors never turn");
    let blade = |app: &App, entity: Entity| relative(app.world(), entity, drone).1 * Vec3::X;
    for _ in 0..5 {
        let before: Vec<Vec3> = rotors.iter().map(|(_, e)| blade(app, *e)).collect();
        app.update();
        let telemetry = app
            .world()
            .get::<MultirotorTelemetry>(drone)
            .expect("telemetry")
            .clone();
        for ((index, entity), before) in rotors.iter().zip(before) {
            let after = blade(app, *entity);
            // Signed about +Y: X turns towards -Z for a positive angle.
            let angle = before.cross(after).y.atan2(before.dot(after));
            let sign = config.rotors[*index].spin.sign();
            let wanted = sign * telemetry.rotors[*index].rpm / 60.0 * 2.0 * PI * FRAME.as_secs_f32();
            assert!(
                (angle - wanted).abs() < 1.0e-3 && angle * sign > 0.0,
                "rotor_{index} turned {angle} rad, documented {wanted}"
            );
        }
    }
}

#[test]
fn four_named_rotor_nodes_bind_and_turn_in_their_spin_direction() {
    let (mut app, spawned) = drone_app();
    let (model, clips) = load_drone(&["rotor_0", "rotor_1", "rotor_2", "rotor_3"], false);
    let attached = attach_drone_rig(app.world_mut(), spawned.drone, &model, &clips).expect("attach");
    assert_eq!(attached.rotors.len(), 4);
    assert_eq!(
        models(app.world_mut(), spawned.drone),
        [attached.model],
        "the procedural model is replaced"
    );
    assert_rotors_turn_as_documented(&mut app, spawned.drone);

    // `hull_LOD0` and `hull_LOD1` are one mesh with two levels; each rotor has its own mesh.
    let world = app.world_mut();
    let chains: Vec<usize> = world
        .query::<(&MeshRenderer, &MeshLodChain)>()
        .iter(world)
        .map(|(_, chain)| chain.levels.len())
        .collect();
    assert_eq!(chains, [2]);
    assert_eq!(world.query::<&MeshRenderer>().iter(world).count(), 5);
}

#[test]
fn a_wrong_set_of_rotor_nodes_is_an_error_that_names_the_node() {
    let (mut app, spawned) = drone_app();
    for (rotors, code, node) in [
        (
            &["rotor_0", "rotor_1", "rotor_2"][..],
            "drone_rig_missing_rotor",
            "rotor_3",
        ),
        (
            &["rotor_0", "rotor_1", "rotor_3"][..],
            "drone_rig_missing_rotor",
            "rotor_2",
        ),
        (
            &["rotor_0", "rotor_1", "rotor_2", "rotor_3", "rotor_4"][..],
            "drone_rig_extra_rotor",
            "rotor_4",
        ),
    ] {
        let (model, clips) = load_drone(rotors, false);
        let error = attach_drone_rig(app.world_mut(), spawned.drone, &model, &clips).expect_err(node);
        assert_eq!(error.code(), code, "{rotors:?}: {error}");
        assert!(error.to_string().contains(node), "{error}");
        assert_eq!(
            models(app.world_mut(), spawned.drone),
            [spawned.model],
            "the previous model stays after an error"
        );
    }
    assert_rotors_turn_as_documented(&mut app, spawned.drone);
}

#[test]
fn arm_clips_fold_and_deploy_and_their_absence_keeps_the_bind_pose() {
    let names = ["rotor_0", "rotor_1", "rotor_2", "rotor_3"];
    let config = MultirotorConfig::quad_x();
    let near = |app: &App, entity: Entity, model: Entity, wanted: Vec3| {
        let (position, _) = relative(app.world(), entity, model);
        assert!(
            position.distance(wanted) < 1.0e-3,
            "at {position}, documented {wanted}"
        );
    };
    for with_clips in [true, false] {
        let (mut app, spawned) = drone_app();
        let (model, clips) = load_drone(&names, with_clips);
        assert_eq!(clips.len(), if with_clips { 2 } else { 0 });
        let rig = attach_drone_rig(app.world_mut(), spawned.drone, &model, &clips).expect("attach");
        for (rotor, config) in rig.rotors.iter().zip(&config.rotors) {
            near(&app, *rotor, rig.model, config.position);
        }
        let folded = pose_drone_arms(app.world_mut(), rig.model, DroneArmState::Folded, 1.0).expect("fold");
        assert_eq!(folded, with_clips, "a model without the clip cannot fold");
        let turn = Quat::from_rotation_y(if with_clips { FRAC_PI_2 } else { 0.0 });
        for (rotor, config) in rig.rotors.iter().zip(&config.rotors) {
            near(&app, *rotor, rig.model, turn * config.position);
        }
        let state = app.world().get::<DroneRig>(rig.model).expect("a rig").arm_state();
        assert_eq!(state == DroneArmState::Folded, with_clips);
        assert!(pose_drone_arms(app.world_mut(), rig.model, DroneArmState::Deployed, 1.0).expect("deploy"));
        for (rotor, config) in rig.rotors.iter().zip(&config.rotors) {
            near(&app, *rotor, rig.model, config.position);
        }
    }
}

#[test]
fn the_procedural_model_stays_the_default() {
    let (mut app, spawned) = drone_app();
    assert_eq!(models(app.world_mut(), spawned.drone), [spawned.model]);
    assert!(app.world().get::<DroneRig>(spawned.model).is_none());
    assert_eq!(
        rotor_visuals(app.world_mut(), spawned.drone)
            .iter()
            .map(|(_, e)| *e)
            .collect::<Vec<_>>(),
        spawned.rotors
    );
    assert_rotors_turn_as_documented(&mut app, spawned.drone);
}
