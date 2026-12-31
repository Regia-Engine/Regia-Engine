// SPDX-License-Identifier: MPL-2.0
//! First-person weapon feel kit tests (ADR-16614).
//!
//! Covers:
//! - weapon sway frame-rate independence across 30, 60, and 144 Hz;
//! - look sway clamping, strafe tilt, walk-sway gait-phase coupling, and idle breathing;
//! - deterministic fixed-tick recoil (bit-exact given seed + inputs, independent of render FPS);
//! - player counter-recoil cancellation and recovery without overshoot;
//! - `.recoil.ron` pattern asset round-trip and validation;
//! - spring-recovered visual view-model kick;
//! - ADS sight-socket alignment projecting to screen center within 0.5 px at alpha = 1;
//! - ADS mid-blend interrupt and reverse continuity;
//! - ADS world/view-model FOV blending and sway/recoil/sensitivity scaling;
//! - ECS glue driving `ViewModel` transform, `FpsWeaponAnimLayer` additive + two-bone hand IK,
//!   and fire/reload/equip montage hooks via `MontagePlayer`.

use std::sync::Arc;
use std::time::Duration;

use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::montage::Montage;
use regia_animation::pose::translated;
use regia_animation::skeleton::LocalBind;
use regia_animation::{
    AnimationPlugin, Animator, ClipLibrary, FpsWeaponAnimLayer, JointGlobals, MontagePlayer, Skeleton,
    SlotDef,
};
use regia_app::prelude::*;
use regia_core::math::{Quat, Vec2, Vec3};
use regia_framework::fps_kit::{
    AdsParams, AdsState, FpsHandIkConfig, FpsMontageAction, FpsWeaponInput, FpsWeaponMontages,
    FpsWeaponPlugin, FpsWeaponRecoil, FpsWeaponRig, FpsWeaponState, RecoilAimState, RecoilPattern,
    RecoilShot, RecoilVisualParams, RecoilVisualState, SwaySample, SwayStepInput, WeaponSwayParams,
    WeaponSwayState, ads_align_weapon_pose,
};
use regia_scene::{ScenePlugin, Transform};

/// Run the sway model over a scripted 1.5 s maneuver at `hz` frames per second:
/// 0.0..0.5 s: steady yaw + pitch turn and strafe right while walking
/// 0.5..1.0 s: stop turning, keep walking straight
/// 1.0..1.5 s: come to rest (idle breathing + spring settle)
///
/// The transition boundaries (0.5 s, 1.0 s, 1.5 s) are exact multiples of 1/30, 1/60, and 1/144 s
/// so all three rates experience identical physical input intervals.
fn run_sway_at_hz(hz: u32) -> (SwaySample, SwaySample, SwaySample) {
    let params = WeaponSwayParams::default();
    let mut state = WeaponSwayState::default();
    let dt = 1.0 / (hz as f32);
    let t1_step = hz / 2;
    let t2_step = hz;
    let total_steps = hz + hz / 2;
    let mut s1 = SwaySample::default();
    let mut s2 = SwaySample::default();
    let mut s3 = SwaySample::default();
    let mut gait_phase = 0.0_f32;
    let stride_m = 1.4_f32;
    for step in 1..=total_steps {
        let (look_rate, move_local, speed) = if step <= t1_step {
            (Vec2::new(1.8, -0.7), Vec2::new(1.0, 0.5), 2.1)
        } else if step <= t2_step {
            (Vec2::ZERO, Vec2::new(0.0, 1.0), 2.1)
        } else {
            (Vec2::ZERO, Vec2::ZERO, 0.0)
        };
        gait_phase = (gait_phase + (speed * dt) / stride_m).rem_euclid(1.0);
        let sample = state.step(
            &params,
            SwayStepInput {
                look_rate,
                move_local,
                gait_phase,
                move_speed: speed,
                scale: 1.0,
            },
            dt,
        );
        if step == t1_step {
            s1 = sample;
        }
        if step == t2_step {
            s2 = sample;
        }
        if step == total_steps {
            s3 = sample;
        }
    }
    (s1, s2, s3)
}

#[test]
fn sway_is_frame_rate_independent_across_30_60_and_144_hz() {
    let (a30, b30, c30) = run_sway_at_hz(30);
    let (a60, b60, c60) = run_sway_at_hz(60);
    let (a144, b144, c144) = run_sway_at_hz(144);

    // Ensure sway actually responded to input (guards against trivial zero-returning stubs).
    assert!(
        a60.translation.length() > 1e-3,
        "look + move sway must displace the weapon during turn, got {:?}",
        a60.translation
    );
    assert!(
        a60.rotation_euler.length() > 1e-3,
        "look + strafe sway must rotate the weapon during turn, got {:?}",
        a60.rotation_euler
    );
    assert!(
        c60.translation.length() > 1e-5 || c60.rotation_euler.length() > 1e-5,
        "idle breathing must keep subtle motion at rest, got {:?} / {:?}",
        c60.translation,
        c60.rotation_euler
    );

    // Stated frame-rate independence tolerances across 30, 60, and 144 Hz:
    // <= 1.0e-4 m translation and <= 1.0e-4 rad Euler rotation at every checkpoint.
    let pos_tol = 1.0e-4;
    let rot_tol = 1.0e-4;
    for (label, s30, s60, s144) in [
        ("t=0.5s (active turn+strafe)", a30, a60, a144),
        ("t=1.0s (walk settle)", b30, b60, b144),
        ("t=1.5s (idle breathing)", c30, c60, c144),
    ] {
        let d30_60 = (s30.translation - s60.translation).length();
        let d144_60 = (s144.translation - s60.translation).length();
        let r30_60 = (s30.rotation_euler - s60.rotation_euler).length();
        let r144_60 = (s144.rotation_euler - s60.rotation_euler).length();
        assert!(
            d30_60 <= pos_tol && d144_60 <= pos_tol,
            "{label}: translation mismatch 30v60={d30_60:.6}, 144v60={d144_60:.6} (tol {pos_tol})"
        );
        assert!(
            r30_60 <= rot_tol && r144_60 <= rot_tol,
            "{label}: rotation mismatch 30v60={r30_60:.6}, 144v60={r144_60:.6} (tol {rot_tol})"
        );
    }
}

#[test]
fn sway_look_lag_clamps_large_flicks() {
    let params = WeaponSwayParams {
        breath_amplitude_x: 0.0,
        breath_amplitude_y: 0.0,
        breath_amplitude_pitch: 0.0,
        ..WeaponSwayParams::default()
    };
    let mut state = WeaponSwayState::default();
    for _ in 0..60 {
        let s = state.step(
            &params,
            SwayStepInput {
                look_rate: Vec2::new(500.0, -500.0),
                move_local: Vec2::ZERO,
                gait_phase: 0.0,
                move_speed: 0.0,
                scale: 1.0,
            },
            1.0 / 60.0,
        );
        assert!(
            s.translation.x.abs() <= params.look_max_translation + 1e-5
                && s.translation.y.abs() <= params.look_max_translation + 1e-5,
            "translation exceeded clamp: {:?} > {}",
            s.translation,
            params.look_max_translation
        );
        assert!(
            s.rotation_euler.x.abs() <= params.look_max_rotation + 1e-5
                && s.rotation_euler.y.abs() <= params.look_max_rotation + 1e-5,
            "rotation exceeded clamp: {:?} > {}",
            s.rotation_euler,
            params.look_max_rotation
        );
    }
    assert!(
        state.last.translation.x.abs() > params.look_max_translation * 0.8,
        "sustained flick should approach clamp, got {:?}",
        state.last.translation
    );
}

#[test]
fn sway_walk_tracks_gait_phase_and_strafe_tilts() {
    let params = WeaponSwayParams {
        breath_amplitude_x: 0.0,
        breath_amplitude_y: 0.0,
        breath_amplitude_pitch: 0.0,
        ..WeaponSwayParams::default()
    };
    let mut left_phase = WeaponSwayState::default();
    let s_left = left_phase.step(
        &params,
        SwayStepInput {
            look_rate: Vec2::ZERO,
            move_local: Vec2::ZERO,
            gait_phase: 0.25,
            move_speed: 1.4,
            scale: 1.0,
        },
        1.0 / 60.0,
    );
    let mut right_phase = WeaponSwayState::default();
    let s_right = right_phase.step(
        &params,
        SwayStepInput {
            look_rate: Vec2::ZERO,
            move_local: Vec2::ZERO,
            gait_phase: 0.75,
            move_speed: 1.4,
            scale: 1.0,
        },
        1.0 / 60.0,
    );
    assert!(
        (s_left.translation.x + s_right.translation.x).abs() < 1e-5 && s_left.translation.x.abs() > 1e-3,
        "opposite gait phases (0.25 vs 0.75) should sway symmetrically: {:?} vs {:?}",
        s_left.translation,
        s_right.translation
    );

    let mut strafe_right = WeaponSwayState::default();
    let mut strafe_left = WeaponSwayState::default();
    for _ in 0..45 {
        strafe_right.step(
            &params,
            SwayStepInput {
                look_rate: Vec2::ZERO,
                move_local: Vec2::new(1.0, 0.0),
                gait_phase: 0.0,
                move_speed: 0.0,
                scale: 1.0,
            },
            1.0 / 60.0,
        );
        strafe_left.step(
            &params,
            SwayStepInput {
                look_rate: Vec2::ZERO,
                move_local: Vec2::new(-1.0, 0.0),
                gait_phase: 0.0,
                move_speed: 0.0,
                scale: 1.0,
            },
            1.0 / 60.0,
        );
    }
    assert!(
        strafe_right.last.rotation_euler.z.abs() > 0.01,
        "strafing should tilt weapon roll, got {:?}",
        strafe_right.last.rotation_euler
    );
    assert!(
        (strafe_right.last.rotation_euler.z + strafe_left.last.rotation_euler.z).abs() < 1e-4,
        "left and right strafe tilt should be antisymmetric: {} vs {}",
        strafe_right.last.rotation_euler.z,
        strafe_left.last.rotation_euler.z
    );
}

#[test]
fn recoil_aim_is_bit_deterministic_given_seed_and_inputs() {
    let pattern = RecoilPattern::default();
    let run = |seed: u64| {
        let mut st = RecoilAimState::new(seed);
        let mut trace = Vec::new();
        for tick in 0..40_u32 {
            let fire = tick < 10 && tick.is_multiple_of(2);
            if tick == 4 {
                st.apply_player_counter(-0.015, 0.002);
            }
            let step = st.step_tick(&pattern, 60, fire, 1.0);
            trace.push((
                step.delta_pitch.to_bits(),
                step.delta_yaw.to_bits(),
                st.accumulated_pitch.to_bits(),
                st.accumulated_yaw.to_bits(),
                st.rng_state,
                st.rng_inc,
            ));
        }
        trace
    };
    let a = run(0xDEAD_BEEF_1234_5678);
    let b = run(0xDEAD_BEEF_1234_5678);
    let c = run(0xCAFE_BABE_0000_0001);
    assert_eq!(a, b, "same seed and inputs must produce identical bits");
    assert_ne!(a, c, "different seeds must diverge via jitter RNG");
    assert!(
        a.iter().any(|row| f32::from_bits(row.0) > 0.01),
        "firing must produce positive pitch kick"
    );
}

#[test]
fn recoil_player_counter_and_recovery_return_without_overshoot() {
    let pattern = RecoilPattern {
        shots: vec![RecoilShot {
            pitch_rad: 0.10,
            yaw_rad: 0.04,
            pitch_jitter_rad: 0.0,
            yaw_jitter_rad: 0.0,
            ..RecoilShot::default()
        }],
        recovery_delay_ticks: 2,
        recovery_rate_rad_per_sec: 1.2,
        ..RecoilPattern::default()
    };
    let mut state = RecoilAimState::new(42);
    let mut camera_pitch = 0.0_f32;
    let mut camera_yaw = 0.0_f32;

    // Fire 2 shots: camera climbs +0.20 pitch, +0.08 yaw.
    for _ in 0..2 {
        let step = state.step_tick(&pattern, 60, true, 1.0);
        camera_pitch += step.delta_pitch;
        camera_yaw += step.delta_yaw;
    }
    assert!((camera_pitch - 0.20).abs() < 1e-5, "got {camera_pitch}");
    assert!((state.accumulated_pitch - 0.20).abs() < 1e-5);

    // Player pulls down by -0.12 rad to counter recoil (leaving camera at +0.08, pool at +0.08).
    let counter_pitch = -0.12;
    camera_pitch += counter_pitch;
    state.apply_player_counter(counter_pitch, 0.0);
    assert!(
        (state.accumulated_pitch - 0.08).abs() < 1e-5,
        "counter must reduce recovery pool to 0.08, got {}",
        state.accumulated_pitch
    );

    // Let recovery finish completely.
    for _ in 0..120 {
        let step = state.step_tick(&pattern, 60, false, 1.0);
        camera_pitch += step.delta_pitch;
        camera_yaw += step.delta_yaw;
    }
    assert!(
        state.accumulated_pitch.abs() < 1e-6 && state.accumulated_yaw.abs() < 1e-6,
        "recoil pool must recover to zero, got ({}, {})",
        state.accumulated_pitch,
        state.accumulated_yaw
    );
    assert!(
        camera_pitch.abs() < 1e-5 && camera_yaw.abs() < 1e-5,
        "recovery must return to original aim without overshooting below 0: pitch={camera_pitch}, yaw={camera_yaw}"
    );
    assert_eq!(
        state.shot_index, 0,
        "shot_index must reset to 0 after full recovery"
    );
}

#[test]
fn recoil_pattern_ron_round_trip_and_validation() {
    let pattern = RecoilPattern::default();
    pattern.validate().expect("default pattern must validate");
    let ron_text = pattern.to_ron().expect("serialize pattern");
    let parsed = RecoilPattern::from_ron(&ron_text).expect("parse pattern");
    assert_eq!(parsed, pattern);

    let mut bad = pattern.clone();
    bad.shots.clear();
    assert!(bad.validate().is_err(), "empty shot list must be rejected");

    let mut bad_ver = pattern;
    bad_ver.version = 99;
    assert!(bad_ver.validate().is_err(), "bad version must be rejected");
}

#[test]
fn recoil_visual_kick_recovers_via_spring() {
    let params = RecoilVisualParams::default();
    let shot = RecoilShot::default();
    let mut visual = RecoilVisualState::default();
    visual.add_impulse(&shot, &params, 1.0);
    visual.step(&params, 1.0 / 60.0);
    assert!(
        visual.translation.z > 0.005 && visual.rotation_euler.x > 0.01,
        "visual kick must displace backward and pitch muzzle up, got {:?} / {:?}",
        visual.translation,
        visual.rotation_euler
    );
    for _ in 0..180 {
        visual.step(&params, 1.0 / 60.0);
    }
    assert!(
        visual.translation.length() < 1e-4 && visual.rotation_euler.length() < 1e-4,
        "visual kick spring must recover to rest, got {:?} / {:?}",
        visual.translation,
        visual.rotation_euler
    );
}

#[cfg(feature = "client")]
#[test]
fn ads_sight_socket_projects_to_screen_center_within_half_pixel() {
    use regia_core::math::Mat4;
    use regia_render::{clip_to_pixel, overlay_matrices, project_model_point};

    let width = 1280.0_f32;
    let height = 720.0_f32;
    let aspect = width / height;

    let sight_socket = Transform {
        translation: Vec3::new(0.015, 0.095, -0.14),
        rotation: Quat::from_euler(regia_core::math::EulerRot::YXZ, 0.03, -0.02, 0.04),
        scale: Vec3::ONE,
    };
    let eye_relief = 0.25_f32;
    let ads_local = ads_align_weapon_pose(sight_socket, eye_relief);

    // Check across several world camera poses (origin, translated, yawed, pitched).
    for (eye, yaw, pitch) in [
        (Vec3::ZERO, 0.0_f32, 0.0_f32),
        (Vec3::new(12.0, 3.5, -8.0), 0.75, -0.35),
        (Vec3::new(-4.0, 1.7, 20.0), -2.1, 0.45),
    ] {
        let cam_rot = regia_core::math::det_quat_from_yaw_pitch_roll(yaw, pitch, 0.0);
        let cam_world = Mat4::from_rotation_translation(cam_rot, eye);
        let view = cam_world.inverse();
        let weapon_local_mat =
            Mat4::from_scale_rotation_translation(ads_local.scale, ads_local.rotation, ads_local.translation);
        let weapon_world = cam_world * weapon_local_mat;
        let mats = overlay_matrices(view, 42.0_f32.to_radians(), 0.05, 100.0, aspect, [0.0, 0.0], None);
        let vp = Mat4::from_cols_array_2d(&mats.unjittered_view_proj);
        let clip = project_model_point(vp, weapon_world, sight_socket.translation);
        let pixel = clip_to_pixel(clip, width, height).expect("sight must project in front");
        let dx = (pixel[0] - width * 0.5).abs();
        let dy = (pixel[1] - height * 0.5).abs();
        assert!(
            dx <= 0.5 && dy <= 0.5,
            "sight socket must project to screen center within 0.5 px (got {pixel:?}, err=({dx:.4}, {dy:.4}))"
        );
    }
}

#[test]
fn ads_mid_blend_interrupt_and_reverse_is_continuous() {
    let params = AdsParams {
        ads_in_secs: 0.20,
        ads_out_secs: 0.16,
        ..AdsParams::default()
    };
    let mut state = AdsState::default();
    let dt = 1.0 / 60.0;
    let mut prev = 0.0_f32;
    let max_step_delta = 0.16_f32;

    // Blend halfway in (0.10 s = 6 frames).
    for _ in 0..6 {
        let a = state.step(&params, true, dt);
        assert!(a > prev, "ADS in must increase monotonically: {prev} -> {a}");
        assert!(a - prev < max_step_delta, "jump during ADS in: {prev} -> {a}");
        prev = a;
    }
    let peak = prev;
    assert!(
        (peak - 0.5).abs() < 0.08,
        "halfway through ads_in_secs should be near 0.5, got {peak}"
    );

    // Interrupt and reverse immediately without discontinuity.
    let first_rev = state.step(&params, false, dt);
    assert!(
        first_rev < peak && (peak - first_rev) < max_step_delta,
        "mid-blend reverse must be continuous without jump: {peak} -> {first_rev}"
    );
    prev = first_rev;

    // Reverse partway back, then interrupt again back toward ADS.
    for _ in 0..3 {
        let a = state.step(&params, false, dt);
        assert!(a < prev, "ADS out must decrease monotonically: {prev} -> {a}");
        assert!(prev - a < max_step_delta, "jump during ADS out: {prev} -> {a}");
        prev = a;
    }
    let trough = prev;
    let re_aim = state.step(&params, true, dt);
    assert!(
        re_aim > trough && (re_aim - trough) < max_step_delta,
        "second reversal must be continuous without jump: {trough} -> {re_aim}"
    );

    // Finish blending all the way to 1.0.
    for _ in 0..30 {
        state.step(&params, true, dt);
    }
    assert!((state.alpha - 1.0).abs() < 1e-6);
}

#[test]
fn ads_blends_fovs_and_scales_sway_recoil_and_sensitivity() {
    let params = AdsParams::default();
    let mut state = AdsState::default();
    state.step(&params, false, 1.0 / 60.0);
    assert!((state.world_fov_y - params.hip_world_fov_y).abs() < 1e-5);
    assert!((state.view_model_fov_y - params.hip_view_model_fov_y).abs() < 1e-5);
    assert!((state.sway_scale - 1.0).abs() < 1e-5);
    assert!((state.recoil_scale - 1.0).abs() < 1e-5);
    assert!((state.sensitivity_scale - 1.0).abs() < 1e-5);

    for _ in 0..30 {
        state.step(&params, true, 1.0 / 60.0);
    }
    assert!((state.world_fov_y - params.ads_world_fov_y).abs() < 1e-5);
    assert!((state.view_model_fov_y - params.ads_view_model_fov_y).abs() < 1e-5);
    assert!((state.sway_scale - params.sway_scale).abs() < 1e-5);
    assert!((state.recoil_scale - params.recoil_scale).abs() < 1e-5);
    assert!((state.sensitivity_scale - params.sensitivity_scale).abs() < 1e-5);
}

#[test]
fn recoil_aim_has_no_frame_time_dependence() {
    let run_with_render_dt = |render_dt_ms: u64, frames: usize| -> (u32, u32, u64) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, ScenePlugin, FpsWeaponPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(
                render_dt_ms,
            )));
        // FixedUpdate runs at 60 Hz (`FixedTime::default()`) in both runs.
        app.insert_resource(FixedTime::default());
        let cam = app.world_mut().spawn(Transform::default()).id();
        let weapon = app
            .world_mut()
            .spawn((
                Transform::default(),
                FpsWeaponRig {
                    camera: cam,
                    ..FpsWeaponRig::default()
                },
                FpsWeaponRecoil::with_pattern_and_seed(RecoilPattern::default(), 9001),
                FpsWeaponInput {
                    pending_shots: 5,
                    ..FpsWeaponInput::default()
                },
                FpsWeaponState::default(),
            ))
            .id();
        for _ in 0..frames {
            app.update();
        }
        let st = app.world().get::<FpsWeaponState>(weapon).expect("state");
        let rec = app.world().get::<FpsWeaponRecoil>(weapon).expect("recoil");
        assert_eq!(st.recoil_total_shots, 5, "all 5 shots must have fired");
        (
            st.recoil_aim_pitch.to_bits(),
            st.recoil_aim_yaw.to_bits(),
            rec.aim.rng_state,
        )
    };
    // Both runs cover 0.50 s of simulation time (30 fixed ticks):
    // 25 frames @ 20 ms (50 Hz) vs 50 frames @ 10 ms (100 Hz).
    let a = run_with_render_dt(20, 25);
    let b = run_with_render_dt(10, 50);
    assert_eq!(
        a, b,
        "aim kick bits must not depend on render frame time: 50Hz={a:?} vs 100Hz={b:?}"
    );
}

#[test]
fn fps_weapon_rig_drives_view_model_and_hand_ik_and_montage_hooks() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, AnimationPlugin, FpsWeaponPlugin))
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)))
        .insert_resource(FixedTime::default());

    let skel = Arc::new(
        Skeleton::from_local_bind(
            vec![
                "root".into(),
                "weapon_root".into(),
                "l_shoulder".into(),
                "l_elbow".into(),
                "l_hand".into(),
                "r_shoulder".into(),
                "r_elbow".into(),
                "r_hand".into(),
            ],
            vec![
                None,
                Some(0),
                Some(0),
                Some(2),
                Some(3),
                Some(0),
                Some(5),
                Some(6),
            ],
            vec![
                LocalBind::default(),
                translated(Vec3::new(0.0, 0.0, -0.4)),
                translated(Vec3::new(-0.2, -0.1, 0.0)),
                translated(Vec3::new(0.0, 0.0, -0.3)),
                translated(Vec3::new(0.0, 0.0, -0.3)),
                translated(Vec3::new(0.2, -0.1, 0.0)),
                translated(Vec3::new(0.0, 0.0, -0.3)),
                translated(Vec3::new(0.0, 0.0, -0.3)),
            ],
        )
        .expect("arms skeleton"),
    );

    let mut idle_clip = AnimationClip::empty("idle", 1.0);
    idle_clip.tracks.push(JointTrack {
        joint: 1,
        translations: TrackCurve::Static(Vec3::new(0.0, 0.0, -0.4)),
        rotations: TrackCurve::Static(Quat::IDENTITY),
        scales: TrackCurve::Static(Vec3::ONE),
    });

    let mut clips = ClipLibrary::new();
    clips.insert(idle_clip.clone());
    let fire_montage = Arc::new(Montage::single("fire", "upper", "idle"));
    let reload_montage = Arc::new(Montage::single("reload", "upper", "idle"));
    let equip_montage = Arc::new(Montage::single("equip", "upper", "idle"));

    let cam = app
        .world_mut()
        .spawn(Transform {
            translation: Vec3::new(0.0, 1.6, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .id();

    let arms = app
        .world_mut()
        .spawn(Transform {
            translation: Vec3::new(0.0, 1.6, 0.0),
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .id();
    let binding = regia_animation::components::spawn_skeleton(app.world_mut(), skel.clone());
    let player = MontagePlayer::new(vec![SlotDef::full_body("upper", "weapon")], clips);
    app.world_mut().entity_mut(arms).insert((
        binding,
        Animator::single(idle_clip, true),
        player,
        FpsWeaponAnimLayer {
            enabled: true,
            weapon_joint: Some(1),
            ..FpsWeaponAnimLayer::default()
        },
    ));

    let weapon = app
        .world_mut()
        .spawn((
            Transform::default(),
            FpsWeaponRig {
                camera: cam,
                arms_rig: Some(arms),
                hand_ik: FpsHandIkConfig {
                    left_chain: Some([2, 3, 4]),
                    left_pole: Some(Vec3::new(-0.35, -0.4, -0.2)),
                    left_weight: 1.0,
                    right_chain: Some([5, 6, 7]),
                    right_pole: Some(Vec3::new(0.35, -0.4, -0.2)),
                    right_weight: 1.0,
                },
                ..FpsWeaponRig::default()
            },
            FpsWeaponRecoil::with_pattern_and_seed(RecoilPattern::default(), 77),
            FpsWeaponInput {
                aiming: true,
                pending_shots: 1,
                ..FpsWeaponInput::default()
            },
            FpsWeaponState::default(),
            FpsWeaponMontages {
                fire: Some(fire_montage),
                reload: Some(reload_montage),
                equip: Some(equip_montage),
                ..FpsWeaponMontages::default()
            },
        ))
        .id();

    for _ in 0..20 {
        app.update();
    }

    let state = app.world().get::<FpsWeaponState>(weapon).expect("state");
    assert!(
        state.ads_alpha > 0.9,
        "ADS should blend toward 1.0, got {}",
        state.ads_alpha
    );
    assert_eq!(state.recoil_total_shots, 1, "fire shot must execute");
    assert_eq!(
        state.last_montage_action,
        FpsMontageAction::Fire,
        "firing must trigger the fire montage hook"
    );
    assert!(
        state.montage_trigger_count >= 1,
        "montage trigger count must advance"
    );

    // Verify hand IK actually moved the left/right hand joints onto the weapon's sockets.
    let globals = app.world().get::<JointGlobals>(arms).expect("joint globals");
    let arms_tf = app.world().get::<Transform>(arms).expect("arms transform");
    let l_hand_world = arms_tf.translation + globals.globals[4].w_axis.truncate();
    let r_hand_world = arms_tf.translation + globals.globals[7].w_axis.truncate();
    assert!(
        (l_hand_world - state.left_hand_target_world).length() < 0.02,
        "left hand IK must reach weapon socket: joint={l_hand_world:?}, target={:?}",
        state.left_hand_target_world
    );
    assert!(
        (r_hand_world - state.right_hand_target_world).length() < 0.02,
        "right hand IK must reach weapon socket: joint={r_hand_world:?}, target={:?}",
        state.right_hand_target_world
    );

    // Trigger reload montage explicitly.
    app.world_mut()
        .get_mut::<FpsWeaponMontages>(weapon)
        .expect("montages")
        .trigger_reload();
    app.update();
    let state = app.world().get::<FpsWeaponState>(weapon).expect("state");
    assert_eq!(state.last_montage_action, FpsMontageAction::Reload);
}

#[test]
fn zero_ads_recoil_scale_consumes_shot_without_aim_kick() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, ScenePlugin, FpsWeaponPlugin));
    let mut state = FpsWeaponState::default();
    state.ads_state.recoil_scale = 0.0;
    let weapon = app
        .world_mut()
        .spawn((
            FpsWeaponRig::default(),
            FpsWeaponRecoil::with_pattern_and_seed(RecoilPattern::default(), 9001),
            FpsWeaponInput {
                pending_shots: 1,
                ..Default::default()
            },
            state,
        ))
        .id();
    app.world_mut().run_schedule(FixedUpdate);
    let state = app.world().get::<FpsWeaponState>(weapon).expect("state");
    assert_eq!(state.recoil_total_shots, 1);
    assert_eq!(state.recoil_aim_pitch, 0.0);
    assert_eq!(state.recoil_aim_yaw, 0.0);
}
