// SPDX-License-Identifier: MPL-2.0
//! End-to-end tests of the navmesh player driver (`playtest.drive`, `playtest.drive_status`,
//! `playtest.drive_cancel`) on a `third_person`-template world (spec 41 §§ 14.2–14.3, ADR-16452).
//!
//! Every drive here moves the character strictly through real input bindings (`InputPlugin`,
//! `Actions::axis2d("Move")` / `Actions::pressed("Jump")` or four-button actions) — never
//! `character.move_to` or direct `CharacterInput` teleporting.

use std::time::Duration;

use regia::agent::{AgentPlugin, AgentSettings, LocalReply, call_local};
use regia::physics::{CharacterBody, Collider, ColliderShape, PhysicsPlugin, RigidBody};
use regia::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::camera::{CameraMode, CameraPlugin, CameraRig, ChaseCamera, ThirdPerson};
use regia_framework::character::{
    Character, CharacterInput, CharacterMovement, CharacterPlugin, CharacterState,
    use_physics_character_controller,
};
use regia_framework::character_control::MoveTo;
use regia_framework::tags::TagContainer;
use regia_input::prelude::*;
use regia_nav::{NavMesh, NavMeshBuilder};
use regia_scene::{GlobalTransform, Transform, components::Name};
use serde_json::{Value, json};

/// Builds a box's twelve triangles (counter-clockwise outward normals) for navmesh baking.
fn box_triangles(center: Vec3, half: Vec3) -> Vec<[Vec3; 3]> {
    let corners = [
        center + Vec3::new(-half.x, -half.y, -half.z),
        center + Vec3::new(half.x, -half.y, -half.z),
        center + Vec3::new(half.x, half.y, -half.z),
        center + Vec3::new(-half.x, half.y, -half.z),
        center + Vec3::new(-half.x, -half.y, half.z),
        center + Vec3::new(half.x, -half.y, half.z),
        center + Vec3::new(half.x, half.y, half.z),
        center + Vec3::new(-half.x, half.y, half.z),
    ];
    let faces = [
        [0, 1, 2, 3], // -Z
        [5, 4, 7, 6], // +Z
        [4, 0, 3, 7], // -X
        [1, 5, 6, 2], // +X
        [3, 2, 6, 7], // +Y
        [4, 5, 1, 0], // -Y
    ];
    let mut tris = Vec::with_capacity(12);
    for [a, b, c, d] in faces {
        tris.push([corners[a], corners[b], corners[c]]);
        tris.push([corners[a], corners[c], corners[d]]);
    }
    tris
}

/// Template-style `third_person` input map: `Move` (Axis2D), `Look`, `Jump`, and an `Interact`
/// action bound to `KeyE` whose gameplay handler is deliberately omitted.
fn third_person_input_config() -> InputConfig {
    InputConfig::new()
        .action("Move", ActionKind::Axis2D)
        .action("Look", ActionKind::Axis2D)
        .action("Jump", ActionKind::Button)
        .action("Interact", ActionKind::Button)
        .binding(Binding::new(
            "Move",
            InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
        ))
        .binding(Binding::new("Move", InputSource::gamepad_stick(Stick::Left)))
        .binding(Binding::new("Look", InputSource::MouseDelta))
        .binding(Binding::new("Jump", InputSource::key("Space")))
        .binding(Binding::new("Interact", InputSource::key("KeyE")))
}

/// Exact `third_person` template movement system: reads `Actions::axis2d("Move")` and
/// `Actions::pressed("Jump")` relative to the active `CameraRig::yaw`.
fn write_template_character_input(
    actions: Res<Actions>,
    rigs: Query<&CameraRig>,
    characters: Query<Entity, With<Character>>,
    mut inputs: Query<&mut CharacterInput>,
) {
    let axes = actions.axis2d("Move");
    let yaw = rigs.iter().next().map_or(0.0, |rig| rig.yaw);
    let forward = (Quat::from_rotation_y(yaw) * -Vec3::Z)
        .with_y(0.0)
        .normalize_or_zero();
    let right = (Quat::from_rotation_y(yaw) * Vec3::X)
        .with_y(0.0)
        .normalize_or_zero();
    for entity in &characters {
        let Ok(mut input) = inputs.get_mut(entity) else {
            continue;
        };
        input.move_dir = (forward * axes.y + right * axes.x).clamp_length_max(1.0);
        input.jump = actions.pressed("Jump");
    }
}

/// Four-button digital movement system (no `Axis2D` action at all).
fn write_digital4_character_input(
    actions: Res<Actions>,
    rigs: Query<&CameraRig>,
    characters: Query<Entity, With<Character>>,
    mut inputs: Query<&mut CharacterInput>,
) {
    let x = f32::from(u8::from(actions.pressed("StrafeRight")))
        - f32::from(u8::from(actions.pressed("StrafeLeft")));
    let y = f32::from(u8::from(actions.pressed("WalkForward")))
        - f32::from(u8::from(actions.pressed("WalkBack")));
    let yaw = rigs.iter().next().map_or(0.0, |rig| rig.yaw);
    let forward = (Quat::from_rotation_y(yaw) * -Vec3::Z)
        .with_y(0.0)
        .normalize_or_zero();
    let right = (Quat::from_rotation_y(yaw) * Vec3::X)
        .with_y(0.0)
        .normalize_or_zero();
    for entity in &characters {
        let Ok(mut input) = inputs.get_mut(entity) else {
            continue;
        };
        input.move_dir = (forward * y + right * x).clamp_length_max(1.0);
        input.jump = actions.pressed("Hop");
    }
}

fn spawn_static_box(world: &mut World, name: &str, center: Vec3, half: Vec3) {
    let tf = Transform::from_translation(center);
    world.spawn((
        Name::new(name),
        tf,
        GlobalTransform(tf.compute_affine()),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box { half_extents: half },
            ..Collider::default()
        },
    ));
}

struct TemplateWorld {
    app: App,
    player: Entity,
    project_dir: std::path::PathBuf,
}

impl Drop for TemplateWorld {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.project_dir);
    }
}

fn build_template_app(
    label: &str,
    with_navmesh: bool,
    with_middle_obstacle: bool,
    with_full_wall: bool,
    carve_full_wall_in_navmesh: bool,
    camera_yaw: f32,
) -> TemplateWorld {
    let project_dir = regia_test_utils::unique_temp_dir(label);
    let agent_cfg = project_dir.join(".regia");
    std::fs::create_dir_all(&agent_cfg).expect("agent dir");
    std::fs::write(agent_cfg.join("agent.toml"), "rate_limit_per_second = 10000\n").expect("agent.toml");

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_scene::ScenePlugin,
        PhysicsPlugin,
        CharacterPlugin,
        CameraPlugin,
        InputPlugin::new(third_person_input_config()).without_os_keymap(),
        AgentPlugin,
    ))
    .insert_resource(AgentSettings {
        project_dir: Some(project_dir.clone()),
    })
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    let mut fixed = FixedTime::default();
    fixed.hz = 62.5;
    app.insert_resource(fixed);
    use_physics_character_controller(&mut app);
    app.add_systems(
        FixedUpdate,
        write_template_character_input.after(regia_input::InputSet::Evaluation),
    );

    // Level geometry: 20x20 ground plate + optional central obstacle or full dividing wall.
    let ground_center = Vec3::new(0.0, -0.5, 0.0);
    let ground_half = Vec3::new(12.0, 0.5, 12.0);
    spawn_static_box(app.world_mut(), "Ground", ground_center, ground_half);

    let mut nav_tris = box_triangles(ground_center, ground_half);

    if with_middle_obstacle {
        // Sits directly between player (0, 0.9, 1) and goal (0, 0.9, -7), so walking straight fails.
        let center = Vec3::new(0.0, 1.0, -3.0);
        let half = Vec3::new(1.5, 1.0, 1.0);
        spawn_static_box(app.world_mut(), "Obstacle", center, half);
        nav_tris.extend(box_triangles(center, half));
    }

    if with_full_wall {
        let center = Vec3::new(0.0, 2.0, -3.0);
        let half = Vec3::new(12.0, 2.0, 0.6);
        spawn_static_box(app.world_mut(), "DividingWall", center, half);
        if carve_full_wall_in_navmesh {
            nav_tris.extend(box_triangles(center, half));
        }
    }

    if with_navmesh {
        let mesh: NavMesh = NavMeshBuilder::default()
            .build(&nav_tris)
            .expect("bake template navmesh");
        app.insert_resource(mesh);
    }

    // Spawn player character (same components as templates/third_person/game/src/character.rs).
    let start = Transform::from_translation(Vec3::new(0.0, 0.95, 1.0));
    let player = app
        .world_mut()
        .spawn((
            Name::new("Player1"),
            start,
            GlobalTransform(start.compute_affine()),
            Character,
            CharacterMovement::default(),
            CharacterInput::default(),
            CharacterState::default(),
            CharacterBody::default(),
        ))
        .id();

    app.world_mut().spawn((
        Name::new("Player1Camera"),
        Transform::default(),
        CameraRig {
            yaw: camera_yaw,
            mode: CameraMode::ThirdPerson(ThirdPerson::default()),
            ..CameraRig::default()
        },
        ChaseCamera { target: player },
    ));

    // Spawn tagged goal entity `spawn_b` on the far side of the obstacle.
    let goal_tf = Transform::from_translation(Vec3::new(0.0, 0.0, -7.0));
    app.world_mut().spawn((
        Name::new("SpawnB"),
        goal_tf,
        GlobalTransform(goal_tf.compute_affine()),
        TagContainer::from_names(["spawn_b"]).expect("spawn_b tag"),
    ));

    // Prime physics and settle the character onto the ground before tests call playtest.drive.
    for _ in 0..10 {
        app.update();
    }

    TemplateWorld {
        app,
        player,
        project_dir,
    }
}

fn call_done(
    world: &mut World,
    method: &str,
    params: Value,
) -> Result<Value, regia::agent::protocol::RpcError> {
    match call_local(world, method, params, Some("test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} unexpectedly returned Pending"),
    }
}

fn drive_to_completion(
    app: &mut App,
    params: Value,
    max_updates: usize,
) -> Result<Value, regia::agent::protocol::RpcError> {
    let rx = match call_local(app.world_mut(), "playtest.drive", params, Some("test")) {
        LocalReply::Done(result) => return result,
        LocalReply::Pending(rx) => rx,
    };
    for _ in 0..max_updates {
        app.update();
        if let Ok(resp) = rx.try_recv() {
            return match (resp.result, resp.error) {
                (Some(val), _) => Ok(val),
                (_, Some(err)) => Err(err),
                _ => panic!("empty RPC response"),
            };
        }
    }
    panic!("playtest.drive did not finish within {max_updates} app updates");
}

#[test]
fn template_driver_reaches_tagged_goal_through_bindings_and_detects_dead_control() {
    let mut tw = build_template_app("pd-template-arrive", true, true, false, false, 0.0);

    // Arm dead_control and soft_lock detectors.
    let armed = call_done(
        tw.app.world_mut(),
        "playtest.detect",
        json!({
            "enable": ["dead_control", "soft_lock"],
            "params": { "window_frames": 20, "stall_frames": 600 }
        }),
    )
    .expect("arm detectors");
    assert_eq!(armed["armed"], true);

    let track_path = tw.project_dir.join("drive.track.ron");
    let result = drive_to_completion(
        &mut tw.app,
        json!({
            "goal": { "tag": "spawn_b" },
            "timeout_frames": 600,
            "record": track_path.display().to_string(),
            "then": "interact",
        }),
        700,
    )
    .expect("drive should arrive");

    assert_eq!(result["arrived"], true, "result: {result}");
    assert_eq!(result["cancelled"], false);
    assert!(result["frames"].as_u64().unwrap_or(0) > 10);
    assert!(
        result["distance_m"].as_f64().unwrap_or(0.0) > 6.5,
        "should route around obstacle: {result}"
    );
    assert_eq!(
        result["track"].as_str(),
        Some(track_path.to_string_lossy().as_ref())
    );

    // Verify no MoveTo component was ever used.
    assert!(tw.app.world().get::<MoveTo>(tw.player).is_none());

    let final_pos = tw
        .app
        .world()
        .get::<Transform>(tw.player)
        .expect("player tf")
        .translation;
    let miss = Vec3::new(final_pos.x, 0.0, final_pos.z - (-7.0)).length();
    assert!(miss < 1.2, "ended {miss} m from spawn_b at {final_pos:?}");

    // Verify key-track v1 contents on disk.
    let ron = std::fs::read_to_string(&track_path).expect("read recorded track");
    assert!(ron.contains("format_version: 1"), "{ron}");
    assert!(ron.contains("Section(name: \"spawn_b\")"), "{ron}");
    assert!(ron.contains("Press(target: \"input.Move."), "{ron}");
    assert!(ron.contains("Press(target: \"input.Interact\")"), "{ron}");
    assert!(ron.contains("Release(target: \"input.Interact\")"), "{ron}");

    // Step past the dead_control window so Interact (bound to KeyE with no gameplay handler)
    // fires a dead_control finding with the recorded track offset.
    for _ in 0..35 {
        tw.app.update();
    }
    let findings =
        call_done(tw.app.world_mut(), "playtest.findings", json!({ "since_seq": 0 })).expect("findings");
    let rows = findings["findings"].as_array().expect("findings array");
    let dead_interact = rows
        .iter()
        .find(|row| row["kind"] == "dead_control" && row["subject"]["action"] == "Interact");
    let dead_interact = dead_interact.unwrap_or_else(|| {
        panic!("expected dead_control finding for Interact, got: {findings}");
    });
    assert!(
        dead_interact["evidence"]["track_offset_ms"].is_u64(),
        "dead_control finding should carry track_offset_ms from recording: {dead_interact}"
    );
    // Movement actually moved the character, so Move must not be flagged as a dead control.
    assert!(
        !rows
            .iter()
            .any(|row| row["kind"] == "dead_control" && row["subject"]["action"] == "Move"),
        "Move changed character state and should not fire dead_control: {findings}"
    );
}

#[test]
fn template_driver_refuses_without_navmesh() {
    let mut tw = build_template_app("pd-no-nav", false, false, false, false, 0.0);
    let err = drive_to_completion(&mut tw.app, json!({ "goal": { "tag": "spawn_b" } }), 50)
        .expect_err("must refuse without navmesh");
    assert_eq!(
        err.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("drive_no_navmesh"),
        "{err:?}"
    );
}

#[test]
fn template_driver_walled_off_navmesh_returns_drive_stuck_with_soft_lock_finding() {
    let mut tw = build_template_app("pd-walled-nav", true, false, true, true, 0.0);
    call_done(
        tw.app.world_mut(),
        "playtest.detect",
        json!({ "enable": ["soft_lock"] }),
    )
    .expect("arm soft_lock");

    let err = drive_to_completion(
        &mut tw.app,
        json!({ "goal": { "tag": "spawn_b" }, "timeout_frames": 300 }),
        350,
    )
    .expect_err("walled-off goal must fail with drive_stuck");
    let data = err.data.as_ref().expect("error data");
    assert_eq!(data["code"], "drive_stuck", "{err:?}");
    assert!(data["last_position"].is_array(), "{data}");
    assert_eq!(data["finding"]["kind"], "soft_lock", "{data}");

    let findings = call_done(tw.app.world_mut(), "playtest.findings", json!({})).expect("findings");
    assert!(
        findings["findings"]
            .as_array()
            .expect("list")
            .iter()
            .any(|row| row["kind"] == "soft_lock"),
        "soft_lock finding must be recorded in PlayDetect: {findings}"
    );
}

#[test]
fn template_driver_physical_wall_jumps_then_fails_with_drive_stuck() {
    // Wall collider exists in physics, but was NOT carved from the navmesh: the driver walks into
    // it, jumps once after 30 blocked frames, then fails 3 re-plans -> drive_stuck.
    let mut tw = build_template_app("pd-walled-phys", true, false, true, false, 0.0);
    call_done(
        tw.app.world_mut(),
        "playtest.detect",
        json!({ "enable": ["soft_lock"] }),
    )
    .expect("arm soft_lock");

    let err = drive_to_completion(
        &mut tw.app,
        json!({ "goal": { "tag": "spawn_b" }, "timeout_frames": 400 }),
        450,
    )
    .expect_err("physically blocked goal must fail with drive_stuck");
    let data = err.data.as_ref().expect("error data");
    assert_eq!(data["code"], "drive_stuck", "{err:?}");
    assert!(
        data["jumps"].as_u64().unwrap_or(0) >= 1,
        "expected jump attempt: {data}"
    );
    assert!(data["last_position"].is_array(), "{data}");
    assert_eq!(data["finding"]["kind"], "soft_lock", "{data}");
}

#[test]
fn template_driver_is_deterministic_across_runs() {
    let run_once = |label: &str| {
        let mut tw = build_template_app(label, true, true, false, false, 0.0);
        call_done(
            tw.app.world_mut(),
            "playtest.detect",
            json!({ "enable": ["dead_control"], "params": { "window_frames": 20 } }),
        )
        .expect("arm");
        let track_path = tw.project_dir.join("det.track.ron");
        let res = drive_to_completion(
            &mut tw.app,
            json!({
                "goal": { "tag": "spawn_b" },
                "timeout_frames": 600,
                "record": track_path.display().to_string(),
                "then": "interact",
            }),
            700,
        )
        .expect("arrive");
        for _ in 0..30 {
            tw.app.update();
        }
        let findings = call_done(tw.app.world_mut(), "playtest.findings", json!({})).expect("findings");
        let ron = std::fs::read_to_string(&track_path).expect("track text");
        (res, ron, findings)
    };

    let (res_a, ron_a, find_a) = run_once("pd-det-a");
    let (res_b, ron_b, find_b) = run_once("pd-det-b");
    assert_eq!(res_a["frames"], res_b["frames"]);
    assert_eq!(res_a["replans"], res_b["replans"]);
    assert_eq!(res_a["jumps"], res_b["jumps"]);
    assert_eq!(res_a["distance_m"], res_b["distance_m"]);
    assert_eq!(ron_a, ron_b, "recorded key tracks must match byte for byte");
    assert_eq!(find_a, find_b, "findings must match identically");
}

#[test]
fn camera_yaw_rotated_steering_reaches_goal() {
    let mut tw = build_template_app("pd-yaw", true, false, false, false, std::f32::consts::FRAC_PI_2);
    let res = drive_to_completion(
        &mut tw.app,
        json!({ "goal": { "tag": "spawn_b" }, "timeout_frames": 400 }),
        450,
    )
    .expect("arrive with rotated camera");
    assert_eq!(res["arrived"], true, "{res}");
}

#[test]
fn digital_four_button_input_map_drives_to_goal_and_supports_timeout_and_cancel() {
    let project_dir = regia_test_utils::unique_temp_dir("pd-digital4");
    let agent_cfg = project_dir.join(".regia");
    std::fs::create_dir_all(&agent_cfg).expect("agent dir");
    std::fs::write(agent_cfg.join("agent.toml"), "rate_limit_per_second = 10000\n").expect("agent.toml");

    let config = InputConfig::new()
        .action("WalkForward", ActionKind::Button)
        .action("WalkBack", ActionKind::Button)
        .action("StrafeLeft", ActionKind::Button)
        .action("StrafeRight", ActionKind::Button)
        .action("Hop", ActionKind::Button)
        .binding(Binding::new("WalkForward", InputSource::key("KeyW")))
        .binding(Binding::new("WalkBack", InputSource::key("KeyS")))
        .binding(Binding::new("StrafeLeft", InputSource::key("KeyA")))
        .binding(Binding::new("StrafeRight", InputSource::key("KeyD")))
        .binding(Binding::new("Hop", InputSource::key("Space")));

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        regia_scene::ScenePlugin,
        PhysicsPlugin,
        CharacterPlugin,
        CameraPlugin,
        InputPlugin::new(config).without_os_keymap(),
        AgentPlugin,
    ))
    .insert_resource(AgentSettings {
        project_dir: Some(project_dir.clone()),
    })
    .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    let mut fixed = FixedTime::default();
    fixed.hz = 62.5;
    app.insert_resource(fixed);
    use_physics_character_controller(&mut app);
    app.add_systems(
        FixedUpdate,
        write_digital4_character_input.after(regia_input::InputSet::Evaluation),
    );

    let ground_center = Vec3::new(0.0, -0.5, 0.0);
    let ground_half = Vec3::new(12.0, 0.5, 12.0);
    spawn_static_box(app.world_mut(), "Ground", ground_center, ground_half);
    let mesh = NavMeshBuilder::default()
        .build(&box_triangles(ground_center, ground_half))
        .expect("navmesh");
    app.insert_resource(mesh);

    let start = Transform::from_translation(Vec3::new(0.0, 0.95, 0.0));
    app.world_mut().spawn((
        Name::new("Player1"),
        start,
        GlobalTransform(start.compute_affine()),
        Character,
        CharacterMovement::default(),
        CharacterInput::default(),
        CharacterState::default(),
        CharacterBody::default(),
    ));
    for _ in 0..10 {
        app.update();
    }

    // 1. Short timeout fails with drive_timeout.
    let timeout_err = drive_to_completion(
        &mut app,
        json!({ "goal": { "position": [6.0, 0.0, -6.0] }, "timeout_frames": 5 }),
        50,
    )
    .expect_err("short timeout");
    assert_eq!(
        timeout_err.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("drive_timeout"),
        "{timeout_err:?}"
    );

    // 2. Drive to diagonal goal using auto-discovered four-button bindings.
    let arrived = drive_to_completion(
        &mut app,
        json!({ "goal": { "position": [4.0, 0.0, -4.0] }, "timeout_frames": 400 }),
        450,
    )
    .expect("digital4 arrive");
    assert_eq!(arrived["arrived"], true, "{arrived}");

    // 3. Start a new drive, verify status/busy, cancel, and confirm actions release.
    let rx = match call_local(
        app.world_mut(),
        "playtest.drive",
        json!({ "goal": { "position": [-4.0, 0.0, 4.0] }, "timeout_frames": 400 }),
        Some("test"),
    ) {
        LocalReply::Pending(rx) => rx,
        other => panic!("expected Pending, got {other:?}"),
    };
    app.update();
    let status = call_done(app.world_mut(), "playtest.drive_status", json!({})).expect("status");
    assert_eq!(status["active"], true);

    let busy = call_done(
        app.world_mut(),
        "playtest.drive",
        json!({ "goal": { "position": [0.0, 0.0, 0.0] } }),
    )
    .expect_err("busy");
    assert_eq!(
        busy.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("drive_busy")
    );

    let cancel = call_done(app.world_mut(), "playtest.drive_cancel", json!({})).expect("cancel");
    assert_eq!(cancel["cancelled"], true);
    let resp = rx.try_recv().expect("cancelled reply");
    assert_eq!(resp.result.expect("ok")["cancelled"], true);

    // After one step, movement buttons must all be released.
    app.update();
    let actions = app.world().resource::<Actions>();
    for name in ["WalkForward", "WalkBack", "StrafeLeft", "StrafeRight", "Hop"] {
        assert!(!actions.pressed(name), "{name} should be released after cancel");
    }

    let _ = std::fs::remove_dir_all(&project_dir);
}
