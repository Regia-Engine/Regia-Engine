// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration test exercising all five high-speed camera capabilities together
//! (ADR-15937):
//! 1. Stabilized gimbal (`CameraGimbal`) mounted on a fast banking drone tracking a 150 m/s target
//!    with horizon lock and mechanical roll limits (`CameraFullOrientation` attached automatically).
//! 2. Multi-second optical zoom (`LensZoom`: 24 mm -> 300 mm) with invariant EV100 exposure across
//!    a variable-aperture ramp and continuous target-tracked depth of field.
//! 3. Flash lens effects (`LensEffects::FLASH` + `LensGlare::FLASH`) extracted and gated properly.
//! 4. High-speed motion blur clamp (`MotionBlurSettings`) extracted onto `ExtractedFrame`.
//! 5. Deterministic shock-wave shake event (`ShockWaveEvent`) arriving at acoustic speed (343 m/s),
//!    driving a sharp-onset multi-axis tumble past 30° and recovering cleanly to rest.

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3, det_quat_from_yaw_pitch_roll};
use regia_framework::camera::CameraPlugin;
use regia_framework::camera::gimbal::{
    CameraGimbal, GimbalAimMode, GimbalLimits, HorizonLockMode, measure_world_roll_rad,
};
use regia_framework::camera::sensor::{ShakeReceiver, ShakeSensor};
use regia_framework::camera::shock_wave::{ShockWaveEvent, ShockWaveProfile};
use regia_framework::camera::zoom::{LensZoom, ZoomCurve, ZoomEasing, ZoomExposurePolicy, ZoomFocusMode};
use regia_render::{
    Camera, CameraExposureMode, CameraFullOrientation, DepthOfFieldMode, ExtractedFrame, LensEffects,
    LensGlare, MotionBlurSettings, PhysicalCamera, RenderProfilePreset, RenderSettings, extract_frame,
};
use regia_scene::{GlobalTransform, Transform};

const STEP: Duration = Duration::from_nanos(16_666_667); // ~60 Hz fixed step

#[derive(Clone, Copy, PartialEq, Debug)]
struct FrameSnapshot {
    pos_bits: [u32; 3],
    rot_bits: [u32; 4],
    focal_bits: u32,
    ev100_bits: u32,
    focus_bits: u32,
}

fn run_highspeed_drone_sequence() -> (Vec<FrameSnapshot>, f32, f32, f32, bool) {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, CameraPlugin))
        .insert_resource(TimeUpdateStrategy::ManualDuration(STEP))
        .insert_resource(ExtractedFrame::default())
        .insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));

    // Propagate GlobalTransform and extract_frame after CameraPlugin's PostUpdate systems so we
    // verify the full ECS -> render extraction pipeline every frame.
    app.add_systems(
        PostUpdate,
        (sync_global_transforms, extract_frame)
            .chain()
            .after(regia_framework::camera::CameraSet::Director),
    );

    let drone = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(0.0, 40.0, 0.0)),
            GlobalTransform::default(),
        ))
        .id();
    let target_pod = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(35.0, 55.0, -140.0)),
            GlobalTransform::default(),
        ))
        .id();

    let mut zoom = LensZoom::default();
    zoom.curve = ZoomCurve::Optical;
    zoom.easing = ZoomEasing::SmoothStep;
    zoom.focus = ZoomFocusMode::TrackTarget {
        target: target_pod,
        offset: Vec3::ZERO,
    };
    zoom.exposure = ZoomExposurePolicy::CompensateIso { target_ev100: None };
    zoom.aperture_ramp = Some((2.8, 5.6));
    zoom.dof_mode = Some(DepthOfFieldMode::Bokeh);
    assert!(zoom.start(0.024, 0.300, 3.0));

    let physical = PhysicalCamera {
        exposure: CameraExposureMode::Physical,
        aperture_f_stops: 2.8,
        shutter_seconds: 1.0 / 240.0,
        shutter_reference_fps: 60.0,
        iso: 200.0,
        focal_length: Some(0.024),
        focal_distance: 140.0,
        depth_of_field: Some(DepthOfFieldMode::Bokeh),
        motion_blur_samples: 4,
        ..PhysicalCamera::default()
    };
    let baseline_ev100 = physical.ev100();

    let mut gimbal = CameraGimbal::default();
    gimbal.carrier = Some(drone);
    gimbal.mount_offset = Vec3::new(0.0, -0.35, -0.5);
    gimbal.aim = GimbalAimMode::TrackEntity {
        target: target_pod,
        offset: Vec3::ZERO,
    };
    gimbal.horizon = HorizonLockMode::Locked;
    gimbal.limits = GimbalLimits {
        yaw_rad: None,
        pitch_rad: (-80.0_f32.to_radians(), 50.0_f32.to_radians()),
        roll_rad: (-45.0_f32.to_radians(), 45.0_f32.to_radians()),
        soft_stop_rad: 0.05,
    };
    gimbal.stabilization_speed = 32.0;
    gimbal.max_slew_rate_rad_s = 16.0;

    let camera = app
        .world_mut()
        .spawn((
            Camera::default(),
            Transform::from_translation(Vec3::new(0.0, 40.0, 0.0)),
            GlobalTransform::default(),
            physical,
            zoom,
            MotionBlurSettings {
                max_blur_fraction: 0.18,
            },
            LensEffects::FLASH,
            LensGlare::FLASH,
            ShakeSensor::default(),
            gimbal,
        ))
        .id();

    let dt = STEP.as_secs_f32();
    let mut snapshots = Vec::new();
    let mut max_ev_drift = 0.0f32;
    let mut max_horizon_err_cruise = 0.0f32;
    let mut max_tumble_roll = 0.0f32;
    let mut saw_roll_limit = false;

    // 420 frames (~7 seconds):
    // - frames 0..180: 150 m/s chase flight with 25° banking while zooming 24mm -> 300mm.
    // - frames 180..210: aggressive 72° roll bank to exercise mechanical gimbal stop.
    // - frame 210: crater impact shock-wave event 171.5 m ahead (arrives ~30 frames later at 343 m/s).
    // - frames 240..420: multi-axis decaying shock-wave tumble + recovery.
    for frame in 0..420u32 {
        let t = frame as f32 * dt;
        let bank_deg = if frame < 180 {
            25.0 * (t * 2.0).sin()
        } else if frame < 210 {
            72.0
        } else {
            0.0
        };
        let drone_pos = Vec3::new(0.0, 40.0, -150.0 * t);
        let drone_rot = det_quat_from_yaw_pitch_roll(0.0, -0.05, bank_deg.to_radians());
        *app.world_mut().get_mut::<Transform>(drone).expect("drone") = Transform {
            translation: drone_pos,
            rotation: drone_rot,
            scale: Vec3::ONE,
        };
        *app.world_mut().get_mut::<Transform>(target_pod).expect("pod") =
            Transform::from_translation(Vec3::new(35.0, (55.0 - 4.0 * t).max(5.0), -140.0 - 148.0 * t));

        if frame == 210 {
            // Blast 171.5 m ahead of the drone -> arrives in 0.5 s (~30 frames).
            app.world_mut().write_message(
                ShockWaveEvent::at(
                    drone_pos + Vec3::new(15.0, -10.0, -171.5),
                    ShockWaveProfile::crater_blast(),
                )
                .with_seed(2027),
            );
        }

        app.update();

        let tf = *app.world().get::<Transform>(camera).expect("cam tf");
        let phys = *app.world().get::<PhysicalCamera>(camera).expect("phys");
        let gimbal = app.world().get::<CameraGimbal>(camera).expect("gimbal");
        let extracted = app.world().resource::<ExtractedFrame>();

        assert!(
            app.world().get::<CameraFullOrientation>(camera).is_some(),
            "gimbal must keep CameraFullOrientation installed"
        );
        assert_eq!(extracted.views.len(), 1);
        let view = &extracted.views[0];
        // Motion blur clamp, lens effects, and optical veiling glare all reach the renderer.
        assert!(
            (view
                .post
                .motion_blur
                .expect("motion blur active on DesktopHigh")
                .max_blur_fraction
                - 0.18)
                .abs()
                < 1e-6
        );
        assert!(view.post.lens_effects.is_active());
        assert!(view.post.lens_glare.is_active());
        // Full camera orientation up vector extracted cleanly (non-zero).
        let up = extracted.camera_up_for(0);
        assert!(
            Vec3::from_array(up).length() > 0.99,
            "extracted view_up must be unit length: {up:?}"
        );

        max_ev_drift = max_ev_drift.max((phys.ev100() - baseline_ev100).abs());
        if (15..180).contains(&frame) {
            max_horizon_err_cruise = max_horizon_err_cruise.max(gimbal.telemetry().world_roll_rad.abs());
        }
        if (185..210).contains(&frame) && gimbal.telemetry().roll_limited {
            saw_roll_limit = true;
        }
        if frame >= 240 {
            max_tumble_roll = max_tumble_roll.max(measure_world_roll_rad(tf.rotation).abs());
        }

        snapshots.push(FrameSnapshot {
            pos_bits: [
                tf.translation.x.to_bits(),
                tf.translation.y.to_bits(),
                tf.translation.z.to_bits(),
            ],
            rot_bits: [
                tf.rotation.x.to_bits(),
                tf.rotation.y.to_bits(),
                tf.rotation.z.to_bits(),
                tf.rotation.w.to_bits(),
            ],
            focal_bits: phys.focal_length.unwrap_or(0.0).to_bits(),
            ev100_bits: phys.ev100().to_bits(),
            focus_bits: phys.focal_distance.to_bits(),
        });
    }

    // Verify shock wave fired and is well past its peak decay by frame 419.
    let receiver = app.world().get::<ShakeReceiver>(camera).expect("receiver");
    assert_eq!(receiver.fired(), 1);
    assert!(
        receiver.pose().roll.abs() < 0.25,
        "shock wave should have decayed substantially after 3 s: roll={}",
        receiver.pose().roll
    );

    (
        snapshots,
        max_ev_drift,
        max_horizon_err_cruise,
        max_tumble_roll,
        saw_roll_limit,
    )
}

fn sync_global_transforms(mut query: Query<(&Transform, &mut GlobalTransform)>) {
    for (tf, mut global) in &mut query {
        global.0 = tf.compute_affine();
    }
}

#[test]
fn highspeed_drone_sequence_end_to_end_and_deterministic() {
    let (run_a, ev_drift, horizon_err, tumble_roll, hit_limit) = run_highspeed_drone_sequence();
    let (run_b, _, _, _, _) = run_highspeed_drone_sequence();

    assert_eq!(
        run_a, run_b,
        "full high-speed drone sequence (gimbal + zoom + shock wave) must be bit-deterministic"
    );
    assert!(
        ev_drift < 1e-3,
        "exposure drifted across 24->300mm variable-aperture zoom: {ev_drift} EV"
    );
    assert!(
        horizon_err < 0.03,
        "horizon lock drifted during 25° banked cruise: {} deg",
        horizon_err.to_degrees()
    );
    assert!(
        hit_limit,
        "72° roll bank must engage the ±45° gimbal mechanical roll limit"
    );
    assert!(
        tumble_roll > 0.55,
        "crater shock wave must drive multi-axis tumble > 31°: got {} deg",
        tumble_roll.to_degrees()
    );
    // Final focal length reached 300 mm.
    let end_focal_m = f32::from_bits(run_a.last().expect("snap").focal_bits);
    assert!(
        (end_focal_m - 0.300).abs() < 1e-4,
        "expected 0.300 m final focal length, got {end_focal_m}"
    );
    // All rotations stayed finite unit quaternions throughout the entire 7 s take.
    for (i, snap) in run_a.iter().enumerate() {
        let q = Quat::from_xyzw(
            f32::from_bits(snap.rot_bits[0]),
            f32::from_bits(snap.rot_bits[1]),
            f32::from_bits(snap.rot_bits[2]),
            f32::from_bits(snap.rot_bits[3]),
        );
        assert!(
            q.is_finite() && (q.length() - 1.0).abs() < 1e-4,
            "frame {i}: {q:?}"
        );
    }
}

/// Reports per-step CPU cost (µs/frame) for gimbal stabilization, optical zoom, and shock-wave
/// shake evaluation (no wall-clock budget assertions).
#[test]
fn report_highspeed_camera_cpu_costs() {
    let iters = 10_000u32;
    let dt = 1.0 / 60.0;

    let mut gimbal = CameraGimbal::default();
    gimbal.aim = GimbalAimMode::TrackPoint(Vec3::new(30.0, 10.0, -200.0));
    gimbal.horizon = HorizonLockMode::Locked;
    gimbal.limits = GimbalLimits {
        soft_stop_rad: 0.08,
        ..GimbalLimits::default()
    };
    let t0 = std::time::Instant::now();
    let mut sink = 0.0f32;
    for i in 0..iters {
        let a = i as f32 * 0.01;
        let rot = det_quat_from_yaw_pitch_roll(a * 0.1, a.sin() * 0.3, a.cos() * 0.7);
        let (_, q) = gimbal.step(dt, Vec3::new(0.0, 40.0, -(i as f32) * 0.1), rot, None);
        sink += q.w;
    }
    let gimbal_us = t0.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let mut phys = PhysicalCamera {
        exposure: CameraExposureMode::Physical,
        aperture_f_stops: 2.8,
        shutter_seconds: 1.0 / 240.0,
        iso: 200.0,
        ..PhysicalCamera::default()
    };
    let mut zoom = LensZoom::default();
    zoom.curve = ZoomCurve::Optical;
    zoom.easing = ZoomEasing::SmootherStep;
    zoom.exposure = ZoomExposurePolicy::CompensateIso { target_ev100: None };
    zoom.aperture_ramp = Some((2.8, 5.6));
    zoom.start(0.024, 0.300, 1000.0);
    let t1 = std::time::Instant::now();
    for _ in 0..iters {
        let s = zoom.step(dt, Vec3::ZERO, Some(Vec3::new(0.0, 0.0, -50.0)), &mut phys, None);
        sink += s.focal_length_m;
    }
    let zoom_us = t1.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    let shake = ShockWaveProfile::crater_blast()
        .to_shake(120.0, 1.0, Some(Vec3::new(0.7, 0.3, -0.6)), 77)
        .expect("shake");
    let t2 = std::time::Instant::now();
    for i in 0..iters {
        let p = shake.pose((i % 300) as f32 * dt);
        sink += p.roll;
    }
    let shock_us = t2.elapsed().as_secs_f64() * 1e6 / f64::from(iters);

    assert!(sink.is_finite());
    eprintln!(
        "CPU_COST_US gimbal={gimbal_us:.3} us/step, lens_zoom={zoom_us:.3} us/step, shock_wave={shock_us:.3} us/step"
    );
}
