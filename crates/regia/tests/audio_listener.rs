// SPDX-License-Identifier: MPL-2.0
//! The ears follow the active camera (spec 16 § 3), end to end with the real camera component and
//! transform propagation. No device: the headless mixer, fixed frame steps.

use std::time::Duration;

use regia::audio_listener::CameraAudioListenerPlugin;
use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{Audio, AudioListener, AudioListenerFollow, AudioPlugin, AudioSettings};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_render::{Camera, RenderTarget};
use regia_scene::{ScenePlugin, Transform};

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(AudioSettings {
        headless: true,
        ..Default::default()
    });
    app.add_plugins((ScenePlugin, AudioPlugin, CameraAudioListenerPlugin));
    app
}

fn listeners(app: &App) -> Vec<(Option<Entity>, Vec3, Vec3)> {
    app.world()
        .resource::<Audio>()
        .listeners()
        .iter()
        .map(|(entity, frame)| (*entity, frame.position, frame.forward))
        .collect()
}

fn assert_vec3(actual: Vec3, expected: Vec3) {
    assert!((actual - expected).length() < 1e-5, "{actual} vs {expected}");
}

#[test]
fn the_listener_matches_the_camera_after_one_update() {
    let mut app = app();
    let rotation = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            Transform {
                translation: Vec3::new(3.0, 1.5, -7.0),
                rotation,
                ..Transform::IDENTITY
            },
        ))
        .id();
    app.update();
    let heard = listeners(&app);
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].0, Some(camera));
    assert_vec3(heard[0].1, Vec3::new(3.0, 1.5, -7.0));
    assert_vec3(heard[0].2, rotation * Vec3::NEG_Z);
}

#[test]
fn the_listener_keeps_following_and_takes_its_velocity_from_the_motion() {
    let mut app = app();
    let camera = app
        .world_mut()
        .spawn((Camera::default(), Transform::IDENTITY))
        .id();
    app.update();
    // One metre per 1/60 s frame, for a second: the tracker smooths velocity, so it needs a moment.
    for frame in 1..=60 {
        let at = Vec3::new(frame as f32, 0.0, 0.0);
        app.world_mut()
            .entity_mut(camera)
            .insert(Transform::from_translation(at));
        app.update();
        assert_vec3(listeners(&app)[0].1, at);
    }
    let velocity = app.world().resource::<Audio>().listeners()[0].1.velocity;
    assert!((velocity.x - 60.0).abs() < 1.0, "{velocity}");
}

#[test]
fn a_parented_camera_is_heard_where_it_is_drawn() {
    let mut app = app();
    let rig = app
        .world_mut()
        .spawn(Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)))
        .id();
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
        ChildOf(rig),
    ));
    app.update();
    assert_vec3(listeners(&app)[0].1, Vec3::new(10.0, 2.0, 0.0));
}

#[test]
fn an_explicit_listener_takes_over_from_the_camera() {
    let mut app = app();
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(3.0, 0.0, 0.0)),
    ));
    let ears = app
        .world_mut()
        .spawn((
            AudioListener::default(),
            Transform::from_translation(Vec3::new(0.0, 9.0, 0.0)),
        ))
        .id();
    app.update();
    let heard = listeners(&app);
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].0, Some(ears));
    assert_vec3(heard[0].1, Vec3::new(0.0, 9.0, 0.0));
}

#[test]
fn the_setting_turns_the_follow_off() {
    let mut app = app();
    app.insert_resource(AudioListenerFollow::Off);
    app.world_mut().spawn((
        Camera::default(),
        Transform::from_translation(Vec3::new(3.0, 0.0, 0.0)),
    ));
    app.update();
    let heard = listeners(&app);
    assert_vec3(heard.first().map_or(Vec3::ZERO, |l| l.1), Vec3::ZERO);
    assert_eq!(heard.first().and_then(|l| l.0), None);
}

#[test]
fn the_active_camera_is_the_first_window_camera() {
    let mut app = app();
    let camera = |order: i32| Camera {
        order,
        ..Camera::default()
    };
    let texture_target = Camera {
        target: RenderTarget::Texture { asset_id: 1 },
        ..camera(-5)
    };
    app.world_mut().spawn((
        texture_target,
        Transform::from_translation(Vec3::new(100.0, 0.0, 0.0)),
    ));
    app.world_mut()
        .spawn((camera(2), Transform::from_translation(Vec3::new(2.0, 0.0, 0.0))));
    let chosen = app
        .world_mut()
        .spawn((camera(1), Transform::from_translation(Vec3::new(1.0, 0.0, 0.0))))
        .id();
    app.update();
    let heard = listeners(&app);
    assert_eq!(heard[0].0, Some(chosen));
    assert_vec3(heard[0].1, Vec3::new(1.0, 0.0, 0.0));
}

/// Spec 16 § 3: a camera that does not draw to a window never moves the listener.
#[test]
fn a_texture_only_camera_leaves_the_ears_at_the_origin() {
    let mut app = app();
    app.world_mut().spawn((
        Camera {
            target: RenderTarget::Texture { asset_id: 7 },
            ..Camera::default()
        },
        Transform::from_translation(Vec3::new(100.0, 0.0, 0.0)),
    ));
    app.update();
    let heard = listeners(&app);
    assert_vec3(heard.first().map_or(Vec3::ZERO, |l| l.1), Vec3::ZERO);
    assert_eq!(heard.first().and_then(|l| l.0), None);
}

/// A window camera whose scale has collapsed still has a place and a facing. Glam's
/// `to_scale_rotation_translation` reciprocates a zero scale into a non-finite rotation
/// (`glam_assert` is off in this workspace), which poisons the listener basis.
#[test]
fn a_degenerate_camera_scale_is_still_heard_at_its_position() {
    for scale in [Vec3::ZERO, Vec3::new(1.0, 0.0, 1.0)] {
        let mut app = app();
        let at = Vec3::new(4.0, 2.0, -1.0);
        let camera = app
            .world_mut()
            .spawn((
                Camera::default(),
                Transform {
                    translation: at,
                    scale,
                    ..Transform::IDENTITY
                },
            ))
            .id();
        app.update();
        let heard = listeners(&app);
        assert_eq!(heard.len(), 1, "scale {scale:?}");
        assert_eq!(heard[0].0, Some(camera), "scale {scale:?}");
        assert_vec3(heard[0].1, at);
        assert!(
            heard[0].2.is_finite(),
            "forward must stay finite for scale {scale:?}: {}",
            heard[0].2
        );
        assert_vec3(heard[0].2, Vec3::NEG_Z);
    }
}

/// A non-finite camera translation must not be published. With no other window camera the ears
/// stay at the origin.
#[test]
fn a_non_finite_camera_translation_does_not_move_the_ears() {
    let mut app = app();
    app.world_mut().spawn((
        Camera::default(),
        Transform {
            translation: Vec3::new(f32::NAN, 1.0, 2.0),
            ..Transform::IDENTITY
        },
    ));
    app.update();
    let heard = listeners(&app);
    assert_vec3(heard.first().map_or(Vec3::ZERO, |l| l.1), Vec3::ZERO);
    assert_eq!(heard.first().and_then(|l| l.0), None);
    assert!(
        heard.first().is_none_or(|l| l.2.is_finite()),
        "forward must stay finite"
    );
}

/// The poisoned window camera is skipped, so a later finite window camera is heard.
#[test]
fn a_non_finite_camera_is_skipped_for_a_finite_window_camera() {
    let mut app = app();
    app.world_mut().spawn((
        Camera {
            order: 0,
            ..Camera::default()
        },
        Transform {
            translation: Vec3::new(f32::NAN, 0.0, 0.0),
            ..Transform::IDENTITY
        },
    ));
    let good = app
        .world_mut()
        .spawn((
            Camera {
                order: 1,
                ..Camera::default()
            },
            Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)),
        ))
        .id();
    app.update();
    let heard = listeners(&app);
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].0, Some(good));
    assert_vec3(heard[0].1, Vec3::new(2.0, 0.0, 0.0));
    assert!(heard[0].2.is_finite(), "{}", heard[0].2);
}

#[test]
fn removing_the_camera_returns_the_ears_to_the_origin() {
    let mut app = app();
    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            Transform::from_translation(Vec3::new(3.0, 0.0, 0.0)),
        ))
        .id();
    app.update();
    assert_eq!(listeners(&app).len(), 1);
    app.world_mut().despawn(camera);
    app.update();
    let heard = listeners(&app);
    assert_vec3(heard.first().map_or(Vec3::ZERO, |l| l.1), Vec3::ZERO);
    assert_eq!(heard.first().and_then(|l| l.0), None);
}

#[test]
fn changing_the_hull_camera_mode_changes_the_pose_and_contact_together() {
    use regia_audio::{ListenerContact, ListenerCoupling};
    use regia_framework::camera::{CameraMode, CameraRig, ChaseCamera};
    use regia_framework::det_hover::DetHoverHull;

    let mut app = app();
    let hull = app
        .world_mut()
        .spawn((DetHoverHull::DEFAULT, Transform::IDENTITY))
        .id();
    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            ChaseCamera { target: hull },
            CameraRig {
                mode: CameraMode::FirstPerson(Default::default()),
                ..Default::default()
            },
            Transform::from_translation(Vec3::Y),
        ))
        .id();
    app.update();
    let audio = app.world().resource::<Audio>();
    assert_eq!(audio.listener_coupling().vehicle, Some(hull));
    assert_eq!(audio.listeners()[0].0, Some(camera));
    let seat = ListenerCoupling {
        contact: ListenerContact::Vehicle,
        vehicle: Some(hull),
        ..Default::default()
    };
    let ears = app
        .world_mut()
        .spawn((AudioListener::default(), seat.clone(), Transform::IDENTITY))
        .id();
    app.world_mut().get_mut::<CameraRig>(camera).expect("rig").mode =
        CameraMode::ThirdPerson(Default::default());
    app.world_mut()
        .get_mut::<Transform>(camera)
        .expect("pose")
        .translation = Vec3::Z * 10.0;
    app.update();
    assert_eq!(listeners(&app)[0].0, Some(camera));
    assert_eq!(listeners(&app)[0].1, Vec3::Z * 10.0);
    assert_eq!(
        app.world().resource::<Audio>().listeners()[0].1.velocity,
        Vec3::ZERO
    );
    app.world_mut()
        .get_mut::<Transform>(camera)
        .expect("pose")
        .translation
        .z += 1.0;
    app.update();
    assert!(app.world().resource::<Audio>().listeners()[0].1.velocity.z > 0.0);
    let coupling = app.world().resource::<Audio>().listener_coupling();
    assert_eq!(
        (coupling.vehicle, coupling.contact),
        (None, ListenerContact::None)
    );
    app.world_mut().get_mut::<CameraRig>(camera).expect("rig").mode =
        CameraMode::FirstPerson(Default::default());
    app.update();
    assert_eq!(listeners(&app)[0].0, Some(ears));
    assert_eq!(app.world().resource::<Audio>().listener_coupling(), &seat);
}

/// An app with a hull that carries the hover-drive patch, seen by a camera in `mode`.
fn app_with_drive(mode: regia_framework::camera::CameraMode) -> (App, Entity, Entity) {
    use regia_framework::camera::{CameraRig, ChaseCamera};
    use regia_framework::det_hover::DetHoverHull;
    use regia_framework::hover_drive_audio::HoverDriveAudioPlugin;

    let mut app = app();
    app.add_plugins(HoverDriveAudioPlugin {
        assets: Some(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../regia_framework/tests/fixtures/hover-drive/assets"),
        ),
    });
    regia_app::enable_fixed_step(&mut app, 60.0);
    let hull = app
        .world_mut()
        .spawn((DetHoverHull::DEFAULT, Transform::IDENTITY))
        .id();
    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            ChaseCamera { target: hull },
            CameraRig {
                mode,
                ..Default::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    (app, hull, camera)
}

/// Moves each entity in a straight line for `frames` updates. A hull's sound comes from its sim
/// state, not from its [`Transform`], so a hull moves in both.
fn fly(app: &mut App, moves: &[(Entity, Vec3, Vec3)], frames: u32) {
    use regia_framework::det_hover::DetHoverState;

    for frame in 1..=frames {
        for &(entity, from, velocity) in moves {
            let at = from + velocity * (frame as f32 / 60.0);
            let mut entity = app.world_mut().entity_mut(entity);
            entity.get_mut::<Transform>().expect("pose").translation = at;
            if let Some(mut body) = entity.get_mut::<DetHoverState>() {
                body.0.pos = at.to_array();
                body.0.state.velocity = velocity.to_array();
            }
        }
        app.update();
    }
}

/// How the listener hears the one patch in the app.
fn drive_hearing(app: &App) -> regia_audio::PatchHearing {
    let patches = app.world().resource::<Audio>().patch_state();
    assert_eq!(patches.len(), 1);
    patches[0].hearing.expect("a hull patch has a position")
}

#[test]
fn a_seated_pilot_hears_the_hull_directly_without_doppler() {
    use regia_framework::camera::CameraMode;

    let (mut app, hull, camera) = app_with_drive(CameraMode::FirstPerson(Default::default()));
    let velocity = Vec3::Z * 60.0;
    // The seat lags the hull by a changing offset, which would shift a sound heard in space.
    fly(
        &mut app,
        &[(hull, Vec3::ZERO, velocity), (camera, Vec3::Y, velocity * 0.8)],
        30,
    );
    let hearing = drive_hearing(&app);
    assert!(hearing.direct, "{hearing:?}");
    assert_eq!((hearing.doppler, hearing.pan), (1.0, 0.0), "{hearing:?}");
    assert!(hearing.gain > 0.0, "{hearing:?}");
}

#[test]
fn a_chase_camera_hears_the_hull_in_space_with_doppler() {
    use regia_framework::camera::CameraMode;

    for (velocity, approaching) in [(60.0, true), (-60.0, false)] {
        let (mut app, hull, _) = app_with_drive(CameraMode::ThirdPerson(Default::default()));
        fly(&mut app, &[(hull, Vec3::Z * -60.0, Vec3::Z * velocity)], 30);
        let hearing = drive_hearing(&app);
        assert!(!hearing.direct, "{hearing:?}");
        assert!(hearing.gain > 0.0, "{hearing:?}");
        assert_eq!(hearing.doppler > 1.02, approaching, "{hearing:?}");
        assert_eq!(hearing.doppler < 0.98, !approaching, "{hearing:?}");
    }
}

#[test]
fn a_camera_cut_resets_the_listener_velocity() {
    use regia_framework::camera::{CameraMode, CameraRig};

    let (mut app, hull, camera) = app_with_drive(CameraMode::FirstPerson(Default::default()));
    let velocity = Vec3::Z * 60.0;
    fly(
        &mut app,
        &[(hull, Vec3::ZERO, velocity), (camera, Vec3::Y, velocity)],
        30,
    );
    let speed = |app: &App| app.world().resource::<Audio>().listeners()[0].1.velocity;
    assert!((speed(&app).z - 60.0).abs() < 1.0, "{}", speed(&app));
    // Ten meters in one frame is 600 m/s: below the jump that resets a listener by itself, so only
    // the cut explains the zero.
    app.world_mut().get_mut::<CameraRig>(camera).expect("rig").mode =
        CameraMode::ThirdPerson(Default::default());
    app.world_mut()
        .get_mut::<Transform>(camera)
        .expect("pose")
        .translation -= Vec3::Z * 10.0;
    app.update();
    assert_eq!(speed(&app), Vec3::ZERO);
    assert!(!drive_hearing(&app).direct);
}
