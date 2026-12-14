// SPDX-License-Identifier: MPL-2.0
//! Ragdoll modes and validation through the agent's parameter and permission dispatch path.

use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::World;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Value {
    match call_local(world, method, params, Some("ragdoll-test")) {
        LocalReply::Done(Ok(value)) => value,
        reply => panic!("{method}: {reply:?}"),
    }
}

fn spawn(world: &mut World) -> Value {
    call(
        world,
        "ragdoll.spawn_from_skeleton",
        json!({
            "bones": [
                { "name": "root", "translation": [0.0, 3.0, 0.0] },
                { "name": "tip", "parent": "root", "translation": [0.0, 0.3, 0.0] }
            ],
            "position": [0.0, 0.0, 0.0]
        }),
    )
}

#[test]
fn ragdoll_modes_drive_real_parts_and_zero_strength_matches_full_through_dispatch() {
    let mut world = World::new();
    let created = spawn(&mut world);
    let id = created["id"].as_u64().expect("id");
    let initial = call(&mut world, "ragdoll.part_poses", json!({ "id": id }));
    let held = call(
        &mut world,
        "ragdoll.set_strength",
        json!({ "id": id, "mode": "kinematic", "steps": 60 }),
    );
    assert_eq!(held["mode"], "kinematic");
    let poses = call(&mut world, "ragdoll.part_poses", json!({ "id": id }));
    assert_eq!(poses["parts"][0]["position"], initial["parts"][0]["position"]);
    call(
        &mut world,
        "ragdoll.set_strength",
        json!({ "id": id, "mode": "full", "steps": 60 }),
    );
    let fallen = call(&mut world, "ragdoll.part_poses", json!({ "id": id }));
    assert!(fallen["parts"][0]["position"][1].as_f64().expect("fallen y") < 2.0);
    call(
        &mut world,
        "ragdoll.set_strength",
        json!({ "id": id, "mode": "get_up", "steps": 60 }),
    );
    let standing = call(&mut world, "ragdoll.part_poses", json!({ "id": id }));
    assert!((standing["parts"][0]["position"][1].as_f64().expect("standing y") - 3.0).abs() < 1e-4);

    let mut full_world = World::new();
    let mut zero_world = World::new();
    spawn(&mut full_world);
    spawn(&mut zero_world);
    let full = call(
        &mut full_world,
        "ragdoll.set_strength",
        json!({ "id": 1, "mode": "full", "steps": 60 }),
    );
    let zero = call(
        &mut zero_world,
        "ragdoll.set_strength",
        json!({ "id": 1, "strength": 0.0, "steps": 60 }),
    );
    assert_eq!(full["state_hash"], zero["state_hash"]);
}

#[test]
fn invalid_quaternion_is_a_documented_error_without_spawning() {
    let mut world = World::new();
    let reply = call_local(
        &mut world,
        "ragdoll.spawn_from_skeleton",
        json!({
            "bones": [{ "name": "root", "rotation": [1e38, 1e38, 1e38, 1e38] }]
        }),
        None,
    );
    match reply {
        LocalReply::Done(Err(error)) => assert_eq!(
            error.data.expect("error data")["error_code"],
            "ragdoll_v2_bad_skeleton"
        ),
        other => panic!("invalid quaternion must fail: {other:?}"),
    }
    let result = spawn(&mut world);
    assert_eq!(result["id"], 1);
}

#[test]
fn inline_quaternions_match_direct_strict_bridge_inputs() {
    use regia_animation::Skeleton;
    use regia_animation::skeleton::LocalBind;
    use regia_core::math::{Mat4, Quat, Vec3};
    use regia_physics::ragdoll_v2::{RagdollV2Asset, RagdollV2World};

    for rotation in [
        [0.31, 0.17, -0.28, 0.74],
        [1.0, 2.0, 3.0, 4.0],
        [0.1, -0.3, 0.7, 0.9],
    ] {
        let skeleton = Skeleton {
            joint_names: vec!["root".into(), "tip".into()],
            parents: vec![None, Some(0)],
            bind_pose: vec![
                LocalBind {
                    translation: Vec3::new(0.0, 3.0, 0.0),
                    rotation: Quat::from_array(rotation),
                    scale: Vec3::ONE,
                },
                LocalBind {
                    translation: Vec3::new(0.0, 0.3, 0.0),
                    ..LocalBind::default()
                },
            ],
            inverse_bind_matrices: vec![Mat4::IDENTITY; 2],
            sockets: Vec::new(),
        };
        let asset = RagdollV2Asset::from_skeleton_defaults(&skeleton);
        let mut direct = RagdollV2World::default();
        direct
            .spawn_from_skeleton(&skeleton, &asset, Vec3::ZERO)
            .expect("direct bridge");
        let mut world = World::new();
        let spawned = call(
            &mut world,
            "ragdoll.spawn_from_skeleton",
            json!({
                "bones": [
                    { "name": "root", "translation": [0.0, 3.0, 0.0], "rotation": rotation },
                    { "name": "tip", "parent": "root", "translation": [0.0, 0.3, 0.0] }
                ],
                "position": [0.0, 0.0, 0.0]
            }),
        );
        assert_eq!(
            spawned["state_hash"],
            format!("{:#018x}", direct.state_hash()),
            "quaternion preparation must use the same Strict path: {rotation:?}"
        );
    }
}
