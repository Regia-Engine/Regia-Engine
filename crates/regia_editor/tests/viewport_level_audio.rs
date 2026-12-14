// SPDX-License-Identifier: MPL-2.0
//! Level audio in edit mode through the agent surface (ADR-12904, `book/agents/viewport-tools.md`):
//! `editor.set_viewport { level_audio, level_doppler }` turns a pane's camera into the listener of
//! the level's sound emitters, `editor.level_audio` reports what plays and how it is heard. No GPU:
//! the audio output is headless.
//!
//! - VPD-11: the pane toggle starts a positional voice that follows the editor camera (pan and
//!   gain), and the toggle is view state (never dirty, never on the undo stack).
//! - SEQ-11: with the pane's Doppler on, camera motion shifts the voice's pitch; a collider between
//!   the camera and the emitter occludes it like the game.

use regia_app::prelude::*;
use regia_audio::{Audio, AudioEmitter, AudioSettings, SoundAsset, SoundAssets, SoundClip};
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use regia_editor::selection::Selection;
use regia_editor::viewport::EditorCamera;
use regia_scene::prelude::{GlobalTransform, Transform};
use serde_json::{Value, json};

/// An editor camera whose eye is at `eye`, looking down -Z.
fn camera_at(eye: Vec3) -> EditorCamera {
    let camera = EditorCamera {
        yaw: 0.0,
        pitch: 0.0,
        distance: 10.0,
        ..EditorCamera::default()
    };
    let offset = camera.eye() - camera.target;
    EditorCamera {
        target: eye - offset,
        ..camera
    }
}

/// An edit world with one looping emitter 5 m ahead and 5 m right of the camera.
fn edit_app() -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>();
    regia_editor::mesh_source::register_level_types(app.world_mut());
    app.world_mut().insert_resource(camera_at(Vec3::ZERO));
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    let world = app.world_mut();
    world.insert_resource(Audio::new(&AudioSettings {
        headless: true,
        ..AudioSettings::default()
    }));
    let mut sounds = SoundAssets::default();
    let clip = SoundClip::new(vec![0.1; 48_000 * 2], 48_000).expect("clip");
    sounds.add("hum", SoundAsset::from_clip(&clip));
    world.insert_resource(sounds);
    let at = Transform::from_translation(Vec3::new(5.0, 0.0, -5.0));
    let emitter = world
        .spawn((
            at,
            GlobalTransform::IDENTITY.mul_transform(&at),
            AudioEmitter {
                sound_name: "hum".into(),
                doppler_factor: 1.0,
                ..AudioEmitter::default()
            },
        ))
        .id();
    app.update();
    app.world_mut().resource_mut::<UndoStack>().mark_saved();
    (app, emitter)
}

fn call(app: &mut App, name: &str, params: Value) -> Value {
    let Some((_, handler)) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method(name)
    else {
        panic!("{name} is not registered");
    };
    handler(app.world_mut(), &params).unwrap_or_else(|e| panic!("{name}: {}", e.message))
}

fn try_call(app: &mut App, name: &str, params: Value) -> Result<Value, String> {
    let Some((_, handler)) = app
        .world()
        .resource::<regia_agent::extension::AgentExtension>()
        .method(name)
    else {
        return Err(format!("{name} is not registered"));
    };
    handler(app.world_mut(), &params).map_err(|e| e.message)
}

/// VPD-11: `editor.set_viewport { level_audio }` makes the pane's camera the listener: a voice
/// starts, pans and fades with the camera, and stops when the toggle goes off. The toggle never
/// dirties the level or lands on the undo stack.
#[test]
fn pane_toggle_makes_the_camera_the_listener() {
    let (mut app, _) = edit_app();
    let off = call(
        &mut app,
        "editor.level_audio",
        json!({ "clock": "manual", "step": 0 }),
    );
    assert_eq!(off["pane"], Value::Null, "{off}");
    assert_eq!(off["voices"], json!(0), "{off}");

    let set = call(
        &mut app,
        "editor.set_viewport",
        json!({ "pane": 0, "level_audio": true }),
    );
    assert_eq!(set["level_audio"], json!(true), "{set}");
    assert_eq!(set["level_doppler"], json!(false), "{set}");
    let on = call(&mut app, "editor.level_audio", json!({ "step": 0 }));
    assert_eq!(on["pane"], json!(0), "{on}");
    assert_eq!(on["voices"], json!(1), "{on}");
    let voice = &on["emitters"][0];
    assert_eq!(voice["playing"], json!(true), "{on}");
    assert_eq!(voice["sound"], json!("hum"), "{on}");
    let near_pan = voice["pan"].as_f64().expect("pan");
    let near_gain = voice["gain"].as_f64().expect("gain");
    assert!(near_pan > 0.2, "ahead-right pans right: {on}");

    // Turn the camera around (look down +Z): the emitter is now on the left and behind.
    let mut camera = app.world().resource::<EditorCamera>().clone();
    camera.yaw = std::f32::consts::PI;
    let eye = app.world().resource::<EditorCamera>().eye();
    let offset = camera.eye() - camera.target;
    camera.target = eye - offset;
    app.world_mut().insert_resource(camera);
    let turned = call(&mut app, "editor.level_audio", json!({ "step": 0 }));
    assert!(
        turned["emitters"][0]["pan"].as_f64().expect("pan") < -0.2,
        "the pan follows the camera's facing: {turned}"
    );
    app.world_mut()
        .insert_resource(camera_at(Vec3::new(5.0, 0.0, 25.0)));
    let far = call(&mut app, "editor.level_audio", json!({ "step": 0 }));
    assert!(
        far["emitters"][0]["gain"].as_f64().expect("gain") < near_gain,
        "the gain follows the camera's distance: {far}"
    );

    call(
        &mut app,
        "editor.set_viewport",
        json!({ "pane": 0, "level_audio": false }),
    );
    let stopped = call(&mut app, "editor.level_audio", json!({ "step": 0 }));
    assert_eq!(stopped["voices"], json!(0), "{stopped}");
    assert_eq!(stopped["started"], stopped["stopped"], "{stopped}");

    let undo = app.world().resource::<UndoStack>();
    assert!(
        !undo.is_dirty() && undo.undo_descriptions().is_empty(),
        "the toggle is view state"
    );
    assert!(
        try_call(&mut app, "editor.set_viewport", json!({ "level_audio": "yes" })).is_err(),
        "a non-bool toggle is invalid"
    );
    assert!(try_call(&mut app, "editor.level_audio", json!({ "clock": "wall" })).is_err());
    assert!(try_call(&mut app, "editor.level_audio", json!({ "step": -1 })).is_err());
}

/// SEQ-11: with the pane's Doppler on, the camera closing on the emitter raises the voice's pitch
/// and pulling away lowers it; a wall between them occludes the voice (quieter, low-passed).
#[test]
fn pane_doppler_and_occlusion_match_the_game() {
    let (mut app, emitter) = edit_app();
    call(
        &mut app,
        "editor.set_viewport",
        json!({ "pane": 0, "level_audio": true, "level_doppler": true }),
    );
    let at = Transform::from_translation(Vec3::new(0.0, 0.0, -40.0));
    app.world_mut()
        .entity_mut(emitter)
        .insert((at, GlobalTransform::IDENTITY.mul_transform(&at)));
    call(
        &mut app,
        "editor.level_audio",
        json!({ "clock": "manual", "step": 0.1 }),
    );
    app.world_mut()
        .insert_resource(camera_at(Vec3::new(0.0, 0.0, -2.0)));
    let closing = call(&mut app, "editor.level_audio", json!({ "step": 0.1 }));
    assert_eq!(closing["doppler"], json!(true), "{closing}");
    assert!(
        closing["emitters"][0]["pitch"].as_f64().expect("pitch") > 1.03,
        "closing at 20 m/s raises the pitch: {closing}"
    );
    app.world_mut().insert_resource(camera_at(Vec3::ZERO));
    let opening = call(&mut app, "editor.level_audio", json!({ "step": 0.1 }));
    assert!(
        opening["emitters"][0]["pitch"].as_f64().expect("pitch") < 0.97,
        "pulling away lowers it: {opening}"
    );
    let still = call(&mut app, "editor.level_audio", json!({ "step": 0.1 }));
    let clear = &still["emitters"][0];
    assert!(
        (clear["pitch"].as_f64().expect("pitch") - 1.0).abs() < 1e-6,
        "{still}"
    );
    assert_eq!(clear["occlusion"], json!(0.0), "{still}");

    let wall = Transform::from_translation(Vec3::new(0.0, 0.0, -20.0));
    app.world_mut().spawn((
        wall,
        GlobalTransform::IDENTITY.mul_transform(&wall),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(5.0, 5.0, 0.5),
            },
            ..regia_physics::Collider::default()
        },
    ));
    let behind = call(&mut app, "editor.level_audio", json!({ "step": 0 }));
    let occluded = &behind["emitters"][0];
    assert!(
        occluded["occlusion"].as_f64().expect("occlusion") > 0.0,
        "{behind}"
    );
    assert!(
        occluded["volume_db"].as_f64().expect("db") < clear["volume_db"].as_f64().expect("db"),
        "{behind}"
    );
    assert!(
        occluded["cutoff_hz"].as_f64().expect("hz") < clear["cutoff_hz"].as_f64().expect("hz"),
        "{behind}"
    );
}
