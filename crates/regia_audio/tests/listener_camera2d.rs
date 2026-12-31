// SPDX-License-Identifier: MPL-2.0
//! The 2D listener mode end to end through the audio sync (spec 86 § 15.4): with
//! `AudioListener2d` on, the ears sit at the active camera's XY, a sound left of the camera
//! plays in the left channel and one to the right in the right channel, gain follows the XY
//! distance to silence at the audio range, z is ignored, and with the mode off the 3D rules are
//! unchanged.

use std::time::Duration;

use regia_app::{App, TimeUpdateStrategy};
use regia_audio::{
    Audio, AudioActiveCamera, AudioCameraPose, AudioEmitter, AudioListener2d, AudioPlugin, AudioSettings,
    EmitterFrame, Listener2dRange, RolloffCurve, SoundAsset, SoundAssets, SoundClip, spatialize,
};
use regia_core::math::{Quat, Vec3};
use regia_scene::Transform;

const CAMERA: Vec3 = Vec3::new(1000.0, 200.0, 50.0);
const RANGE: Listener2dRange = Listener2dRange {
    view_half_width: 160.0,
    audio_range: 200.0,
};

fn app(mode: Option<Listener2dRange>) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins(AudioPlugin);
    app.insert_resource(AudioListener2d(mode));
    let clip = SoundClip::new(vec![0.25; 48_000], 48_000).expect("clip");
    app.world_mut()
        .resource_mut::<SoundAssets>()
        .add("hum", SoundAsset::from_clip(&clip));
    let camera = app.world_mut().spawn_empty().id();
    // A camera turned away from the screen plane: the 2D mode ignores its rotation.
    app.insert_resource(AudioActiveCamera(Some(AudioCameraPose {
        entity: camera,
        position: CAMERA,
        rotation: Quat::from_rotation_y(2.0),
    })));
    app
}

fn emitter() -> AudioEmitter {
    AudioEmitter {
        sound_name: "hum".into(),
        rolloff: RolloffCurve::Linear,
        min_distance: 0.0,
        max_distance: 30.0,
        occlusion: false,
        doppler_factor: 0.0,
        ..AudioEmitter::default()
    }
}

/// Left and right RMS levels of one emitter at `offset` from the camera, over the blocks after
/// the voice has started: the first blocks still carry the voice's start (centered, before the
/// first pan reaches the mixer), which would mask the steady channel balance.
fn levels(mode: Option<Listener2dRange>, offset: Vec3) -> (f32, f32) {
    let mut app = app(mode);
    app.world_mut()
        .spawn((emitter(), Transform::from_translation(CAMERA + offset)));
    let (mut left, mut right, mut frames) = (0.0f64, 0.0f64, 0usize);
    for update in 0..15 {
        app.update();
        let mut audio = app.world_mut().resource_mut::<Audio>();
        let block = audio.render_offline(800).expect("the offline backend");
        if update < 5 {
            continue;
        }
        for [l, r] in block.as_chunks::<2>().0 {
            left += f64::from(*l) * f64::from(*l);
            right += f64::from(*r) * f64::from(*r);
            frames += 1;
        }
    }
    let rms = |sum: f64| (sum / frames.max(1) as f64).sqrt() as f32;
    (rms(left), rms(right))
}

/// The gain and pan the mixer gets for one emitter at `offset`, from the synced placement.
fn spatial(mode: Option<Listener2dRange>, offset: Vec3) -> (f32, f32) {
    let mut app = app(mode);
    app.world_mut()
        .spawn((emitter(), Transform::from_translation(CAMERA + offset)));
    app.update();
    let audio = app.world().resource::<Audio>();
    let (_, listener) = audio.listeners().first().copied().expect("the camera listener");
    let status = audio.emitter_status();
    let position = status.first().expect("the emitter is synced").position;
    let frame = EmitterFrame {
        position,
        velocity: Vec3::ZERO,
        forward: Vec3::ZERO,
    };
    let out = spatialize(&listener, &frame, &emitter());
    (out.gain, out.pan)
}

#[test]
fn audio_listener_camera2d_pans_left_and_right_of_the_camera() {
    let (gain, pan) = spatial(Some(RANGE), Vec3::new(-80.0, 0.0, 0.0));
    assert!((pan + 0.5).abs() < 1e-3, "pan {pan}");
    assert!((gain - 0.6).abs() < 1e-3, "linear over 0..200 at 80: {gain}");
    let (gain, pan) = spatial(Some(RANGE), Vec3::new(120.0, 90.0, -400.0));
    assert!((pan - 0.75).abs() < 1e-3, "pan {pan}");
    assert!((gain - 0.25).abs() < 1e-3, "XY distance 150, z ignored: {gain}");

    let (left, right) = levels(Some(RANGE), Vec3::new(-100.0, 0.0, 0.0));
    assert!(left > 0.01 && left > right * 1.5, "left {left} right {right}");
    let (left, right) = levels(Some(RANGE), Vec3::new(100.0, 0.0, 0.0));
    assert!(right > 0.01 && right > left * 1.5, "left {left} right {right}");
}

#[test]
fn audio_listener_camera2d_is_silent_at_the_audio_range() {
    let (gain, _) = spatial(Some(RANGE), Vec3::new(0.0, -200.0, 0.0));
    assert_eq!(gain, 0.0);
    let (left, right) = levels(Some(RANGE), Vec3::new(150.0, 150.0, 0.0));
    assert!(
        left.max(right) < 1e-3,
        "XY distance 212 is past the range: {left} {right}"
    );
}

#[test]
fn audio_listener_camera2d_off_keeps_the_3d_rules() {
    // 25 m away in 3D on a 30 m linear curve: the 3D distance decides, not the 2D range.
    let offset = Vec3::new(0.0, 0.0, 25.0);
    let mut app = app(None);
    app.world_mut()
        .spawn((emitter(), Transform::from_translation(CAMERA + offset)));
    app.update();
    let audio = app.world().resource::<Audio>();
    let (_, listener) = audio.listeners().first().copied().expect("the camera listener");
    assert_eq!(listener.position, CAMERA);
    let position = audio.emitter_status().first().expect("synced").position;
    assert_eq!(position, CAMERA + offset, "the 3D mode does not move emitters");
    let (gain, _) = spatial(None, offset);
    assert!((gain - 1.0 / 6.0).abs() < 1e-3, "3D linear 25 of 30: {gain}");
}
