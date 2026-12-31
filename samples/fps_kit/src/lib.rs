// SPDX-License-Identifier: MIT-0
//! First-person weapon feel kit sample (ADR-16614).
//!
//! Spawns a shooting range built from engine primitives (floor, side walls, target wall with
//! bullseye targets) and a placeholder first-person weapon mesh tagged with [`ViewModel`], wired
//! to [`FpsWeaponRig`], [`FpsWeaponRecoil`] (loaded from `assets/range_carbine.recoil.ron`),
//! [`WalkBob`], [`FpsWeaponAnimLayer`] hand IK, and [`FpsWeaponMontages`].
//!
//! Controls:
//! - `WASD` / left stick: move
//! - Mouse / right stick: look (scaled by ADS sensitivity)
//! - `Left Mouse` / `Space` / right trigger: fire
//! - `Right Mouse` / left trigger: aim down sights (ADS)
//! - `R` / `E`: reload / equip montage hooks

use std::collections::HashSet;
use std::sync::Arc;

use regia::prelude::*;
use regia_animation::clip::{AnimationClip, JointTrack, TrackCurve};
use regia_animation::montage::Montage;
use regia_animation::pose::translated;
use regia_animation::skeleton::LocalBind;
use regia_animation::{
    AnimationPlugin, Animator, ClipLibrary, FpsWeaponAnimLayer, MontagePlayer, Skeleton, SlotDef,
};
use regia_core::math::{Quat, Vec2, Vec3, det_quat_from_yaw_pitch_roll};
use regia_framework::camera::walk_bob::WalkBob;
use regia_framework::camera::{CameraMode, CameraPlugin, CameraRig, ChaseCamera, FirstPerson};
use regia_framework::fps_kit::{
    FpsHandIkConfig, FpsWeaponInput, FpsWeaponMontages, FpsWeaponPlugin, FpsWeaponRecoil, FpsWeaponRig,
    FpsWeaponState, RecoilPattern,
};
use regia_input::Gamepads;
use regia_platform::{
    ButtonState, GamepadAxis, GamepadButton, KeyboardInput, MouseButton, MouseButtonInput, MouseMotion,
};
use regia_render::{
    Camera, ClearMode, CpuMaterial, CpuMesh, DirectionalLight, LabVertex, MeshRenderer, ViewModel,
    ViewModelSettings, box_mesh, translate_mesh,
};
use regia_scene::{ScenePlugin, Transform};

/// Embedded fallback copy of `assets/range_carbine.recoil.ron` so Android and headless tests
/// load the exact same pattern asset from any working directory.
pub const DEFAULT_RECOIL_PATTERN_RON: &str = include_str!("../assets/range_carbine.recoil.ron");

/// Marker on the player body entity driven by the first-person controller.
#[derive(Component, Reflect, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct RangePlayer;

/// Marker on the primary shooting-range camera entity.
#[derive(Component, Reflect, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct RangeCamera;

/// Marker on the placeholder weapon view-model entity.
#[derive(Component, Reflect, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[reflect(Component, Default)]
pub struct RangeWeapon;

/// Held keyboard/mouse state and message cursors for the sample's input controller.
#[derive(Resource, Default)]
struct SampleInputState {
    held_keys: HashSet<String>,
    mouse_right_held: bool,
    pad_fire_was_held: bool,
    device_ads_was_held: bool,
    device_was_moving: bool,
    key_cursor: regia_ecs::ecs::message::MessageCursor<KeyboardInput>,
    mouse_btn_cursor: regia_ecs::ecs::message::MessageCursor<MouseButtonInput>,
    mouse_move_cursor: regia_ecs::ecs::message::MessageCursor<MouseMotion>,
}

/// First-person weapon feel kit sample plugin.
#[derive(Default)]
pub struct FpsKitSample;

impl Plugin for FpsKitSample {
    fn build(&self, app: &mut App) {
        app.add_plugins((ScenePlugin, AnimationPlugin, CameraPlugin, FpsWeaponPlugin))
            .register_type::<RangePlayer>()
            .register_type::<RangeCamera>()
            .register_type::<RangeWeapon>()
            .init_resource::<SampleInputState>()
            .insert_resource(ViewModelSettings {
                fov_y: 60.0_f32.to_radians(),
                near: 0.03,
                enabled_layers: 1,
            })
            .add_systems(Startup, setup_range)
            .add_systems(Update, drive_player_input);
    }
}

/// Load the sample's `.recoil.ron` asset from disk when present, falling back to the embedded copy.
#[must_use]
pub fn load_range_recoil_pattern() -> RecoilPattern {
    regia_core::manifest_dir::sample_manifest_path("fps_kit", "assets/range_carbine.recoil.ron")
        .and_then(|path| RecoilPattern::load(&path).ok())
        .or_else(|| RecoilPattern::from_ron(DEFAULT_RECOIL_PATTERN_RON).ok())
        .unwrap_or_default()
}

/// Append a colored axis-aligned box into a composite [`CpuMesh`] builder.
fn push_colored_box(
    vertices: &mut Vec<LabVertex>,
    indices: &mut Vec<u32>,
    half: [f32; 3],
    offset: [f32; 3],
    color: [f32; 4],
) {
    let (raw_verts, raw_idx) = box_mesh(half);
    let mut moved = translate_mesh(&raw_verts, offset);
    for v in &mut moved {
        v.color = color;
    }
    let base = vertices.len() as u32;
    vertices.extend(moved);
    indices.extend(raw_idx.into_iter().map(|i| base + i));
}

/// Build the placeholder carbine weapon mesh from engine box primitives (no external art).
///
/// The front sight bead sits at `(0.0, 0.08, -0.36)` and the rear sight aperture sits at
/// `(0.0, 0.08, -0.06)`, so `sight_socket = (0.0, 0.08, -0.06)` aligns directly along `-Z`
/// through the rear notch and onto the front sight post at screen center during ADS.
#[must_use]
pub fn build_placeholder_weapon_mesh() -> Arc<CpuMesh> {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();

    let gunmetal = [0.22, 0.24, 0.27, 1.0];
    let handguard = [0.46, 0.40, 0.31, 1.0];
    let barrel = [0.15, 0.16, 0.18, 1.0];
    let rail = [0.30, 0.32, 0.35, 1.0];
    let sight_tip = [0.95, 0.35, 0.10, 1.0];
    let grip = [0.18, 0.17, 0.16, 1.0];

    // Receiver body
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.026, 0.036, 0.14],
        [0.0, 0.0, -0.06],
        gunmetal,
    );
    // Top rail
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.015, 0.008, 0.22],
        [0.0, 0.042, -0.14],
        rail,
    );
    // Handguard
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.022, 0.026, 0.14],
        [0.0, 0.004, -0.28],
        handguard,
    );
    // Barrel
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.010, 0.010, 0.12],
        [0.0, 0.008, -0.46],
        barrel,
    );
    // Stock
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.020, 0.042, 0.10],
        [0.0, -0.012, 0.16],
        gunmetal,
    );
    // Pistol grip
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.016, 0.055, 0.022],
        [0.0, -0.065, 0.04],
        grip,
    );
    // Magazine
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.014, 0.070, 0.028],
        [0.0, -0.085, -0.11],
        barrel,
    );
    // Rear sight left and right protective ears around the aperture at y = 0.08
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.005, 0.022, 0.012],
        [-0.016, 0.070, -0.06],
        gunmetal,
    );
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.005, 0.022, 0.012],
        [0.016, 0.070, -0.06],
        gunmetal,
    );
    // Front sight post base + high-contrast orange bead centered at (0, 0.08, -0.36)
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.004, 0.018, 0.006],
        [0.0, 0.062, -0.36],
        gunmetal,
    );
    push_colored_box(
        &mut vertices,
        &mut indices,
        [0.004, 0.006, 0.006],
        [0.0, 0.080, -0.36],
        sight_tip,
    );

    Arc::new(CpuMesh { vertices, indices })
}

fn spawn_range_box(world: &mut World, center: Vec3, half: Vec3, color: [f32; 4], roughness: f32) -> Entity {
    let (vertices, indices) = box_mesh(half.to_array());
    let mesh = Arc::new(CpuMesh { vertices, indices });
    let mat = Arc::new(CpuMaterial {
        base_color: color,
        metallic: 0.05,
        roughness,
        ..Default::default()
    });
    world
        .spawn((
            Transform {
                translation: center,
                ..Default::default()
            },
            MeshRenderer::new(mesh, mat),
        ))
        .id()
}

fn spawn_target_board(world: &mut World, x: f32, y: f32, z: f32) {
    // Backing panel
    spawn_range_box(
        world,
        Vec3::new(x, y, z),
        Vec3::new(0.65, 0.85, 0.05),
        [0.92, 0.90, 0.85, 1.0],
        0.85,
    );
    // Outer ring
    spawn_range_box(
        world,
        Vec3::new(x, y, z + 0.06),
        Vec3::new(0.42, 0.42, 0.02),
        [0.18, 0.22, 0.28, 1.0],
        0.75,
    );
    // Mid ring
    spawn_range_box(
        world,
        Vec3::new(x, y, z + 0.09),
        Vec3::new(0.24, 0.24, 0.02),
        [0.92, 0.90, 0.85, 1.0],
        0.75,
    );
    // Bullseye
    spawn_range_box(
        world,
        Vec3::new(x, y, z + 0.12),
        Vec3::new(0.10, 0.10, 0.02),
        [0.88, 0.14, 0.14, 1.0],
        0.55,
    );
}

fn spawn_arms_rig(world: &mut World) -> Entity {
    let skeleton = Arc::new(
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
        .unwrap_or_else(|_| Skeleton::default()),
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

    let arms = world
        .spawn(Transform {
            translation: Vec3::new(0.0, 1.6, 0.0),
            ..Default::default()
        })
        .id();
    let binding = regia_animation::components::spawn_skeleton(world, skeleton);
    let player = MontagePlayer::new(vec![SlotDef::full_body("upper", "weapon")], clips);
    world.entity_mut(arms).insert((
        binding,
        Animator::single(idle_clip, true),
        player,
        FpsWeaponAnimLayer {
            enabled: true,
            weapon_joint: Some(1),
            ..FpsWeaponAnimLayer::default()
        },
    ));
    arms
}

fn setup_range(world: &mut World) {
    // Directional sunlight for crisp contrast on the target wall and weapon silhouette.
    world.spawn((
        DirectionalLight {
            direction: [-0.35, -0.85, -0.40],
            color: [1.0, 0.97, 0.92],
            illuminance: 26_000.0,
            cast_shadows: true,
            static_shadow: false,
        },
        Transform::default(),
    ));

    // Range floor, side walls, backstop target wall, and overhead distance markers.
    spawn_range_box(
        world,
        Vec3::new(0.0, -0.25, -10.0),
        Vec3::new(10.0, 0.25, 16.0),
        [0.32, 0.34, 0.36, 1.0],
        0.90,
    );
    // Left and right range walls
    spawn_range_box(
        world,
        Vec3::new(-8.0, 2.5, -10.0),
        Vec3::new(0.3, 2.5, 16.0),
        [0.45, 0.47, 0.50, 1.0],
        0.85,
    );
    spawn_range_box(
        world,
        Vec3::new(8.0, 2.5, -10.0),
        Vec3::new(0.3, 2.5, 16.0),
        [0.45, 0.47, 0.50, 1.0],
        0.85,
    );
    // Target wall at z = -18 m
    spawn_range_box(
        world,
        Vec3::new(0.0, 2.5, -18.5),
        Vec3::new(8.0, 2.5, 0.4),
        [0.28, 0.31, 0.35, 1.0],
        0.88,
    );
    // Distance markers on the floor (5 m, 10 m, 15 m)
    for z in [-5.0, -10.0, -15.0] {
        spawn_range_box(
            world,
            Vec3::new(0.0, 0.01, z),
            Vec3::new(7.5, 0.01, 0.08),
            [0.82, 0.78, 0.28, 1.0],
            0.80,
        );
    }
    // Three targets along the wall, center bullseye exactly at eye height (0, 1.6, -18.0)
    spawn_target_board(world, 0.0, 1.6, -18.0);
    spawn_target_board(world, -3.2, 1.6, -18.0);
    spawn_target_board(world, 3.2, 1.6, -18.0);

    // Player body
    let player = world
        .spawn((
            RangePlayer,
            Transform {
                translation: Vec3::new(0.0, 0.0, 0.0),
                ..Default::default()
            },
        ))
        .id();

    // First-person camera with WalkBob
    let camera = world
        .spawn((
            RangeCamera,
            Camera {
                fov_y: 75.0_f32.to_radians(),
                near: 0.1,
                far: 200.0,
                clear: ClearMode::Color([0.42, 0.58, 0.78, 1.0]),
                ..Camera::default()
            },
            Transform {
                translation: Vec3::new(0.0, 1.6, 0.0),
                ..Default::default()
            },
            CameraRig {
                mode: CameraMode::FirstPerson(FirstPerson {
                    eye_offset: Vec3::new(0.0, 1.6, 0.0),
                    bob: 0.012,
                }),
                yaw: 0.0,
                pitch: 0.0,
                ..CameraRig::default()
            },
            ChaseCamera { target: player },
            WalkBob::default(),
        ))
        .id();

    let arms = spawn_arms_rig(world);

    // Placeholder weapon view model
    let weapon_mesh = build_placeholder_weapon_mesh();
    let weapon_mat = Arc::new(CpuMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        metallic: 0.25,
        roughness: 0.55,
        ..Default::default()
    });
    let pattern = load_range_recoil_pattern();
    let fire_montage = Arc::new(Montage::single("fire", "upper", "idle"));
    let reload_montage = Arc::new(Montage::single("reload", "upper", "idle"));
    let equip_montage = Arc::new(Montage::single("equip", "upper", "idle"));

    world.spawn((
        RangeWeapon,
        Transform::default(),
        MeshRenderer::new(weapon_mesh, weapon_mat),
        ViewModel {
            layer: 0,
            cast_shadows: false,
        },
        FpsWeaponRig {
            camera,
            arms_rig: Some(arms),
            hip_pose: Transform {
                translation: Vec3::new(0.20, -0.18, -0.42),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            sight_socket: Transform {
                translation: Vec3::new(0.0, 0.08, -0.06),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            eye_relief_m: 0.24,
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
        FpsWeaponRecoil::with_pattern_and_seed(pattern, 0x5245_434f_494c_0001),
        FpsWeaponInput::default(),
        FpsWeaponState::default(),
        FpsWeaponMontages {
            fire: Some(fire_montage),
            reload: Some(reload_montage),
            equip: Some(equip_montage),
            ..FpsWeaponMontages::default()
        },
    ));
}

/// First-person player controller: reads keyboard, mouse, and gamepad (right mouse / left trigger
/// for ADS), updates player movement, camera look (scaled by ADS sensitivity), and weapon inputs.
#[tracing::instrument(skip_all, target = "fps_kit", name = "drive_player_input")]
fn drive_player_input(world: &mut World) {
    let dt = world.resource::<Time>().delta_secs();
    let mut input_state = world.remove_resource::<SampleInputState>().unwrap_or_default();

    let mut fire_pressed = false;
    let mut reload_pressed = false;
    let mut equip_pressed = false;
    let mut mouse_delta = Vec2::ZERO;

    if let Some(messages) = world.get_resource::<Messages<KeyboardInput>>() {
        for ev in input_state.key_cursor.read(messages) {
            if ev.repeat {
                continue;
            }
            match ev.state {
                ButtonState::Pressed => {
                    input_state.held_keys.insert(ev.physical_key.clone());
                    match ev.physical_key.as_str() {
                        "Space" => fire_pressed = true,
                        "KeyR" => reload_pressed = true,
                        "KeyE" => equip_pressed = true,
                        _ => {}
                    }
                }
                ButtonState::Released => {
                    input_state.held_keys.remove(&ev.physical_key);
                }
            }
        }
    }

    if let Some(messages) = world.get_resource::<Messages<MouseButtonInput>>() {
        for ev in input_state.mouse_btn_cursor.read(messages) {
            match (ev.button, ev.state) {
                (MouseButton::Left, ButtonState::Pressed) => fire_pressed = true,
                (MouseButton::Right, ButtonState::Pressed) => input_state.mouse_right_held = true,
                (MouseButton::Right, ButtonState::Released) => input_state.mouse_right_held = false,
                _ => {}
            }
        }
    }

    if let Some(messages) = world.get_resource::<Messages<MouseMotion>>() {
        for ev in input_state.mouse_move_cursor.read(messages) {
            mouse_delta.x += ev.delta.0 as f32;
            mouse_delta.y += ev.delta.1 as f32;
        }
    }

    // Gamepad axes and triggers (left trigger -> ADS, right trigger -> fire).
    let mut pad_move = Vec2::ZERO;
    let mut pad_look = Vec2::ZERO;
    let mut pad_ads = false;
    let mut pad_fire_now = false;
    if let Some(gamepads) = world.get_resource::<Gamepads>()
        && let Some(dev) = gamepads.first()
    {
        pad_move.x = gamepads.axis(dev, GamepadAxis::LeftStickX);
        pad_move.y = gamepads.axis(dev, GamepadAxis::LeftStickY);
        pad_look.x = gamepads.axis(dev, GamepadAxis::RightStickX);
        pad_look.y = gamepads.axis(dev, GamepadAxis::RightStickY);
        pad_ads = gamepads.pressed(dev, GamepadButton::LeftTrigger)
            || gamepads.axis(dev, GamepadAxis::LeftTrigger) > 0.25;
        pad_fire_now = gamepads.pressed(dev, GamepadButton::RightTrigger)
            || gamepads.axis(dev, GamepadAxis::RightTrigger) > 0.5;
    }
    if pad_fire_now && !input_state.pad_fire_was_held {
        fire_pressed = true;
    }
    input_state.pad_fire_was_held = pad_fire_now;

    let key_x = (input_state.held_keys.contains("KeyD") as i32
        - input_state.held_keys.contains("KeyA") as i32) as f32;
    let key_y = (input_state.held_keys.contains("KeyW") as i32
        - input_state.held_keys.contains("KeyS") as i32) as f32;
    let move_local = Vec2::new(
        (key_x + pad_move.x).clamp(-1.0, 1.0),
        (key_y + pad_move.y).clamp(-1.0, 1.0),
    );
    let device_ads = input_state.mouse_right_held || pad_ads;
    // Write the falling edge even when the last active control was released.
    let update_ads = device_ads || input_state.device_ads_was_held;
    let update_move = move_local != Vec2::ZERO || input_state.device_was_moving;
    input_state.device_ads_was_held = device_ads;
    input_state.device_was_moving = move_local != Vec2::ZERO;
    let has_device_input = mouse_delta != Vec2::ZERO
        || pad_look != Vec2::ZERO
        || update_move
        || fire_pressed
        || update_ads
        || reload_pressed
        || equip_pressed;

    world.insert_resource(input_state);

    // Read ADS sensitivity scale from the active weapon state.
    let weapon_entity = {
        let mut q = world.query_filtered::<Entity, With<RangeWeapon>>();
        q.iter(world).next()
    };
    let Some(weapon_entity) = weapon_entity else {
        return;
    };
    let sensitivity_scale = world
        .get::<FpsWeaponState>(weapon_entity)
        .map_or(1.0, |s| s.effective_look_delta(Vec2::ONE).x);

    // Raw look delta: positive yaw turns left, positive pitch looks up.
    let raw_yaw = (-mouse_delta.x * 0.003 - pad_look.x * 2.2 * dt) * sensitivity_scale;
    let raw_pitch = (-mouse_delta.y * 0.003 + pad_look.y * 1.8 * dt) * sensitivity_scale;

    // Apply look to CameraRig and move player along heading.
    let mut heading_yaw = 0.0_f32;
    let cam_entity = {
        let mut q = world.query_filtered::<Entity, With<RangeCamera>>();
        q.iter(world).next()
    };
    if let Some(cam_entity) = cam_entity
        && let Some(mut rig) = world.get_mut::<CameraRig>(cam_entity)
    {
        if raw_yaw != 0.0 || raw_pitch != 0.0 {
            rig.yaw += raw_yaw;
            rig.pitch = (rig.pitch + raw_pitch).clamp(-1.45, 1.45);
        }
        heading_yaw = rig.yaw;
    }

    if move_local.length_squared() > 1e-4 {
        let move_speed = 3.2_f32;
        let heading = det_quat_from_yaw_pitch_roll(heading_yaw, 0.0, 0.0);
        let forward = heading * Vec3::NEG_Z;
        let right = heading * Vec3::X;
        let dir = (right * move_local.x + forward * move_local.y).normalize_or_zero();
        let mut q = world.query_filtered::<&mut Transform, With<RangePlayer>>();
        if let Some(mut tf) = q.iter_mut(world).next() {
            tf.translation += dir * move_speed * dt;
            tf.translation.x = tf.translation.x.clamp(-6.5, 6.5);
            tf.translation.z = tf.translation.z.clamp(-14.0, 4.0);
        }
    }

    // Write live device inputs onto FpsWeaponInput only when device input is active so agent
    // protocol calls (`fps_kit.action`) are not clobbered on headless frames.
    if has_device_input {
        if let Some(mut weapon_in) = world.get_mut::<FpsWeaponInput>(weapon_entity) {
            weapon_in.look_delta += Vec2::new(raw_yaw, raw_pitch);
            weapon_in.recoil_counter_delta += Vec2::new(raw_yaw, raw_pitch);
            if update_move {
                weapon_in.move_local = move_local;
            }
            if update_ads {
                weapon_in.aiming = device_ads;
            }
            if fire_pressed {
                weapon_in.pending_shots = weapon_in.pending_shots.saturating_add(1);
            }
        }
        if let Some(mut montages) = world.get_mut::<FpsWeaponMontages>(weapon_entity) {
            if reload_pressed {
                montages.trigger_reload();
            } else if equip_pressed {
                montages.trigger_equip();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_release_clears_controls_once_and_preserves_later_agent_input() {
        let mut world = World::new();
        world.init_resource::<Time>();
        let mut devices = SampleInputState {
            mouse_right_held: true,
            ..Default::default()
        };
        devices.held_keys.insert("KeyW".into());
        world.insert_resource(devices);
        let weapon = world.spawn((RangeWeapon, FpsWeaponInput::default())).id();
        drive_player_input(&mut world);
        assert!(world.get::<FpsWeaponInput>(weapon).expect("weapon input").aiming);
        world.resource_mut::<SampleInputState>().mouse_right_held = false;
        world.resource_mut::<SampleInputState>().held_keys.clear();
        drive_player_input(&mut world);
        let mut input = world.get_mut::<FpsWeaponInput>(weapon).expect("weapon input");
        assert!(!input.aiming);
        assert_eq!(input.move_local, Vec2::ZERO);
        input.aiming = true;
        drive_player_input(&mut world);
        assert!(world.get::<FpsWeaponInput>(weapon).expect("weapon input").aiming);
    }
}
