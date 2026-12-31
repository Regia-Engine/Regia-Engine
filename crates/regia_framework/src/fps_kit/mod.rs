// SPDX-License-Identifier: MPL-2.0
//! First-person weapon feel kit (ADR-16614).
//!
//! Combines frame-rate independent weapon sway ([`sway`]), deterministic fixed-tick recoil with
//! data-driven `.recoil.ron` patterns ([`recoil`]), sight-aligned aim-down-sights with FOV and
//! sensitivity scaling ([`ads`]), view-model transform driving, two-bone hand IK wiring into
//! `regia_animation::FpsWeaponAnimLayer`, and montage hooks over `regia_animation::MontagePlayer`.

pub mod ads;
pub mod recoil;
pub mod sway;

#[cfg(feature = "client")]
use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

use regia_animation::ik::IkChain;
use regia_animation::{FpsHandIkTarget, FpsWeaponAnimLayer, Montage, MontagePlayer, PlayOptions};
use regia_app::prelude::*;
use regia_core::math::{Mat4, Quat, Vec2, Vec3};
use regia_ecs::ecs::system::SystemParam;
use regia_scene::{GlobalTransform, Transform};
use serde::{Deserialize, Serialize};

pub use ads::{AdsParams, AdsState, ads_align_weapon_pose, smoothstep};
pub use recoil::{
    FpsWeaponRecoil, RECOIL_PATTERN_FORMAT_VERSION, RecoilAimState, RecoilAimStep, RecoilPattern,
    RecoilPatternError, RecoilShot, RecoilVisualParams, RecoilVisualState,
};
pub use sway::{CriticallyDampedSpring, SwaySample, SwayStepInput, WeaponSwayParams, WeaponSwayState};

/// System set for first-person weapon presentation updates in [`PostUpdate`].
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FpsWeaponSet {
    /// Computes ADS blend, weapon sway, visual recoil, view-model transform, FOVs, and IK targets.
    Presentation,
}

/// Montage action triggered through [`FpsWeaponMontages`].
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum FpsMontageAction {
    /// No montage triggered.
    #[default]
    None,
    /// Weapon fire animation montage.
    Fire,
    /// Weapon reload animation montage.
    Reload,
    /// Weapon equip/draw animation montage.
    Equip,
}

impl FpsMontageAction {
    /// Stable lowercase name for diagnostics and the agent protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Fire => "fire",
            Self::Reload => "reload",
            Self::Equip => "equip",
        }
    }
}

/// Optional left/right arm IK chains used when wiring weapon hand sockets into
/// [`FpsWeaponAnimLayer`].
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq)]
pub struct FpsHandIkConfig {
    /// Left arm three-joint chain (`[root, mid, tip]`).
    pub left_chain: Option<[u32; 3]>,
    /// Optional left elbow pole vector in arms-rig object space.
    pub left_pole: Option<Vec3>,
    /// Left hand IK blend weight in `0..=1`.
    pub left_weight: f32,
    /// Right arm three-joint chain (`[root, mid, tip]`).
    pub right_chain: Option<[u32; 3]>,
    /// Optional right elbow pole vector in arms-rig object space.
    pub right_pole: Option<Vec3>,
    /// Right hand IK blend weight in `0..=1`.
    pub right_weight: f32,
}

/// Primary first-person weapon rig component (ADR-16614).
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct FpsWeaponRig {
    /// Whether this weapon kit is active.
    pub enabled: bool,
    /// First-person camera entity providing eye transform, `CameraRig`, `WalkBobState`, and `Camera`.
    pub camera: Entity,
    /// Entity whose `Transform` is driven as the view model (`None` drives the rig entity itself).
    pub view_model: Option<Entity>,
    /// Optional animated arms entity carrying `FpsWeaponAnimLayer` and/or `MontagePlayer`.
    pub arms_rig: Option<Entity>,
    /// Hip pose in camera space (`+X` right, `+Y` up, `-Z` forward).
    pub hip_pose: Transform,
    /// Sight aperture/reticle socket in weapon-local space (its `-Z` looks along the sight line).
    pub sight_socket: Transform,
    /// Camera-space distance from the eye along `-Z` where the sight socket sits at full ADS.
    pub eye_relief_m: f32,
    /// Optional left-hand grip socket in weapon-local space (for two-bone hand IK).
    pub left_hand_socket: Option<Transform>,
    /// Optional right-hand grip socket in weapon-local space (for two-bone hand IK).
    pub right_hand_socket: Option<Transform>,
    /// Arm IK chains and pole hints used when `arms_rig` carries [`FpsWeaponAnimLayer`].
    pub hand_ik: FpsHandIkConfig,
    /// Weapon sway parameters.
    pub sway: WeaponSwayParams,
    /// Aim-down-sights parameters.
    pub ads: AdsParams,
}

impl Default for FpsWeaponRig {
    fn default() -> Self {
        Self {
            enabled: true,
            camera: Entity::PLACEHOLDER,
            view_model: None,
            arms_rig: None,
            hip_pose: Transform {
                translation: Vec3::new(0.20, -0.18, -0.45),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            sight_socket: Transform {
                translation: Vec3::new(0.0, 0.08, -0.10),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            },
            eye_relief_m: 0.24,
            left_hand_socket: Some(Transform {
                translation: Vec3::new(-0.02, -0.04, -0.22),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            }),
            right_hand_socket: Some(Transform {
                translation: Vec3::new(0.0, -0.06, 0.04),
                rotation: Quat::IDENTITY,
                scale: Vec3::ONE,
            }),
            hand_ik: FpsHandIkConfig {
                left_weight: 1.0,
                right_weight: 1.0,
                ..FpsHandIkConfig::default()
            },
            sway: WeaponSwayParams::default(),
            ads: AdsParams::default(),
        }
    }
}

/// Per-frame and per-tick gameplay inputs consumed by [`FpsWeaponPlugin`].
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct FpsWeaponInput {
    /// Look angular delta this frame `(yaw_rad, pitch_rad)`. Cleared after presentation reads it.
    pub look_delta: Vec2,
    /// Player look delta for the current fixed tick `(yaw_rad, pitch_rad)` used for counter-recoil.
    pub recoil_counter_delta: Vec2,
    /// Normalized local movement axes `(strafe_x, forward_y)` in `[-1, 1]`.
    pub move_local: Vec2,
    /// Fallback ground speed (m/s) used when the camera has no `WalkBobState` or `use_walk_bob_gait` is false.
    pub move_speed: f32,
    /// Fallback gait phase in `[0, 1)` used when `WalkBobState` is absent or disabled.
    pub gait_phase: f32,
    /// Read gait phase and speed from the camera's `WalkBobState` when present.
    pub use_walk_bob_gait: bool,
    /// Whether aim-down-sights is currently held.
    pub aiming: bool,
    /// Shots queued to fire (one shot consumed per fixed tick).
    pub pending_shots: u32,
}

impl Default for FpsWeaponInput {
    fn default() -> Self {
        Self {
            look_delta: Vec2::ZERO,
            recoil_counter_delta: Vec2::ZERO,
            move_local: Vec2::ZERO,
            move_speed: 0.0,
            gait_phase: 0.0,
            use_walk_bob_gait: true,
            aiming: false,
            pending_shots: 0,
        }
    }
}

/// Live observable state written each tick/frame by [`FpsWeaponPlugin`].
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct FpsWeaponState {
    /// Stateful sway springs and breathing clock.
    pub sway_state: WeaponSwayState,
    /// Stateful ADS blend progress and derived multipliers.
    pub ads_state: AdsState,
    /// Current weapon sway translation offset (meters).
    pub sway_translation: Vec3,
    /// Current weapon sway Euler rotation `(pitch, yaw, roll)` (radians).
    pub sway_rotation_euler: Vec3,
    /// Accumulated deterministic aim recoil pitch (radians).
    pub recoil_aim_pitch: f32,
    /// Accumulated deterministic aim recoil yaw (radians).
    pub recoil_aim_yaw: f32,
    /// Current shot index in the recoil pattern.
    pub recoil_shot_index: u32,
    /// Total shots fired on this weapon rig.
    pub recoil_total_shots: u64,
    /// Current visual recoil view-model translation (meters).
    pub recoil_visual_translation: Vec3,
    /// Current visual recoil view-model Euler rotation `(pitch, yaw, roll)` (radians).
    pub recoil_visual_rotation_euler: Vec3,
    /// Linear ADS progress in `[0, 1]`.
    pub ads_raw_alpha: f32,
    /// Smoothed ADS blend factor in `[0, 1]`.
    pub ads_alpha: f32,
    /// Active input sensitivity multiplier (`1.0` at hip, `ads.sensitivity_scale` at full ADS).
    pub sensitivity_scale: f32,
    /// Active world camera vertical FOV (radians).
    pub world_fov_y: f32,
    /// Active view-model overlay vertical FOV (radians).
    pub view_model_fov_y: f32,
    /// Final camera-space weapon translation (meters).
    pub weapon_local_translation: Vec3,
    /// Final camera-space weapon rotation.
    pub weapon_local_rotation: Quat,
    /// Computed left-hand IK target in world space (meters).
    pub left_hand_target_world: Vec3,
    /// Computed right-hand IK target in world space (meters).
    pub right_hand_target_world: Vec3,
    /// Most recent montage action dispatched through [`FpsWeaponMontages`].
    pub last_montage_action: FpsMontageAction,
    /// Count of montages triggered on this rig.
    pub montage_trigger_count: u64,
}

impl FpsWeaponState {
    /// Scale a raw mouse/stick look delta by the current ADS sensitivity factor.
    #[must_use]
    pub fn effective_look_delta(&self, raw_delta: Vec2) -> Vec2 {
        let scale = if self.sensitivity_scale.is_finite() && self.sensitivity_scale > 0.0 {
            self.sensitivity_scale
        } else {
            1.0
        };
        raw_delta * scale
    }
}

/// Optional montage hooks for fire, reload, and equip actions played through the existing
/// [`MontagePlayer`] (no new animation system; ADR-16614).
#[derive(Component, Clone, Debug, Default)]
pub struct FpsWeaponMontages {
    /// Optional montage played when a shot fires.
    pub fire: Option<Arc<Montage>>,
    /// Playback options for [`Self::fire`].
    pub fire_options: PlayOptions,
    /// Optional montage played on reload.
    pub reload: Option<Arc<Montage>>,
    /// Playback options for [`Self::reload`].
    pub reload_options: PlayOptions,
    /// Optional montage played on equip/draw.
    pub equip: Option<Arc<Montage>>,
    /// Playback options for [`Self::equip`].
    pub equip_options: PlayOptions,
    /// Queued explicit montage action consumed on the next presentation update.
    pub pending_action: Option<FpsMontageAction>,
}

impl FpsWeaponMontages {
    /// Queue a fire montage to play on the linked [`MontagePlayer`].
    pub fn trigger_fire(&mut self) {
        self.pending_action = Some(FpsMontageAction::Fire);
    }

    /// Queue a reload montage to play on the linked [`MontagePlayer`].
    pub fn trigger_reload(&mut self) {
        self.pending_action = Some(FpsMontageAction::Reload);
    }

    /// Queue an equip montage to play on the linked [`MontagePlayer`].
    pub fn trigger_equip(&mut self) {
        self.pending_action = Some(FpsMontageAction::Equip);
    }

    /// Play `action` immediately on `player`, returning whether a montage started.
    pub fn play_action(&self, action: FpsMontageAction, player: &mut MontagePlayer) -> bool {
        let pick = match action {
            FpsMontageAction::None => None,
            FpsMontageAction::Fire => self.fire.as_ref().map(|m| (m, &self.fire_options)),
            FpsMontageAction::Reload => self.reload.as_ref().map(|m| (m, &self.reload_options)),
            FpsMontageAction::Equip => self.equip.as_ref().map(|m| (m, &self.equip_options)),
        };
        if let Some((montage, options)) = pick {
            let _id = player.play(Arc::clone(montage), options.clone());
            true
        } else {
            false
        }
    }
}

/// Registers the first-person weapon feel kit systems and reflected types (ADR-16614).
#[derive(Default)]
pub struct FpsWeaponPlugin;

impl Plugin for FpsWeaponPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<CriticallyDampedSpring>()
            .register_type::<WeaponSwayParams>()
            .register_type::<SwaySample>()
            .register_type::<WeaponSwayState>()
            .register_type::<RecoilShot>()
            .register_type::<RecoilPattern>()
            .register_type::<RecoilAimState>()
            .register_type::<RecoilVisualParams>()
            .register_type::<RecoilVisualState>()
            .register_type::<FpsWeaponRecoil>()
            .register_type::<AdsParams>()
            .register_type::<AdsState>()
            .register_type::<FpsMontageAction>()
            .register_type::<FpsHandIkConfig>()
            .register_type::<FpsWeaponRig>()
            .register_type::<FpsWeaponInput>()
            .register_type::<FpsWeaponState>();

        app.add_systems(FixedUpdate, step_fps_weapon_recoil);

        #[cfg(feature = "client")]
        {
            app.add_systems(
                PostUpdate,
                update_fps_weapon_presentation
                    .in_set(FpsWeaponSet::Presentation)
                    .after(crate::camera::CameraSet::Director)
                    .before(PostUpdateSet::AnimationApply)
                    .before(PostUpdateSet::TransformPropagate),
            );
        }
        #[cfg(not(feature = "client"))]
        {
            app.add_systems(
                PostUpdate,
                update_fps_weapon_presentation
                    .in_set(FpsWeaponSet::Presentation)
                    .before(PostUpdateSet::AnimationApply)
                    .before(PostUpdateSet::TransformPropagate),
            );
        }
    }
}

/// Deterministic fixed-tick recoil step (`FixedUpdate`).
///
/// Never reads variable frame delta time: given the same seed, pattern, and fixed-tick inputs,
/// aim recoil deltas and RNG state match bit-for-bit regardless of render frame rate.
#[tracing::instrument(skip_all, target = "regia_framework", name = "fps_weapon_recoil_tick")]
fn step_fps_weapon_recoil(
    mut rigs: Query<(
        &FpsWeaponRig,
        &mut FpsWeaponInput,
        &mut FpsWeaponRecoil,
        &mut FpsWeaponState,
        Option<&mut FpsWeaponMontages>,
    )>,
    #[cfg(feature = "client")] mut camera_rigs: Query<&mut crate::camera::CameraRig>,
) {
    for (rig, mut input, mut recoil, mut state, mut montages) in &mut rigs {
        if !rig.enabled {
            continue;
        }
        if input.recoil_counter_delta != Vec2::ZERO {
            recoil
                .aim
                .apply_player_counter(input.recoil_counter_delta.y, input.recoil_counter_delta.x);
            input.recoil_counter_delta = Vec2::ZERO;
        }
        let fire = if input.pending_shots > 0 {
            input.pending_shots -= 1;
            true
        } else {
            false
        };
        let ads_recoil_scale =
            if state.ads_state.recoil_scale.is_finite() && state.ads_state.recoil_scale >= 0.0 {
                state.ads_state.recoil_scale
            } else {
                1.0
            };
        let tick_hz = recoil.tick_hz;
        let FpsWeaponRecoil {
            pattern,
            aim,
            visual_params,
            visual,
            ..
        } = &mut *recoil;
        let step = aim.step_tick(pattern, tick_hz, fire, ads_recoil_scale);

        #[cfg(feature = "client")]
        if (step.delta_pitch != 0.0 || step.delta_yaw != 0.0)
            && let Ok(mut cam_rig) = camera_rigs.get_mut(rig.camera)
        {
            cam_rig.pitch = (cam_rig.pitch + step.delta_pitch).clamp(-FRAC_PI_2, FRAC_PI_2);
            cam_rig.yaw += step.delta_yaw;
        }

        if let Some(shot) = step.fired_visual {
            visual.add_impulse(&shot, visual_params, ads_recoil_scale);
            if let Some(ref mut montages) = montages
                && montages.pending_action.is_none()
            {
                montages.pending_action = Some(FpsMontageAction::Fire);
            }
        }

        state.recoil_aim_pitch = aim.accumulated_pitch;
        state.recoil_aim_yaw = aim.accumulated_yaw;
        state.recoil_shot_index = aim.shot_index;
        state.recoil_total_shots = aim.total_shots;
    }
}

/// World-space placement of an entity using its current `Transform` when root or propagated
/// `GlobalTransform` when parented.
fn entity_world_transform(
    transform: &Transform,
    global: Option<&GlobalTransform>,
    is_child: bool,
) -> Transform {
    match global.filter(|_| is_child) {
        Some(global) => {
            let (scale, rotation, translation) = global.0.to_scale_rotation_translation();
            Transform {
                translation,
                rotation: rotation.normalize(),
                scale,
            }
        }
        None => *transform,
    }
}

type RigPresentationRow<'a> = (
    Entity,
    &'a FpsWeaponRig,
    &'a mut FpsWeaponInput,
    &'a mut FpsWeaponState,
    Option<&'a mut FpsWeaponRecoil>,
    Option<&'a mut FpsWeaponMontages>,
);

#[derive(SystemParam)]
struct FpsPresentationContext<'w, 's> {
    transforms: Query<
        'w,
        's,
        (
            &'static mut Transform,
            Option<&'static GlobalTransform>,
            Option<&'static ChildOf>,
        ),
    >,
    anim_layers: Query<'w, 's, &'static mut FpsWeaponAnimLayer>,
    montage_players: Query<'w, 's, &'static mut MontagePlayer>,
    #[cfg(feature = "client")]
    walk_bobs: Query<'w, 's, &'static crate::camera::walk_bob::WalkBobState>,
    #[cfg(feature = "client")]
    cameras: Query<'w, 's, &'static mut regia_render::Camera>,
    #[cfg(feature = "client")]
    vm_settings: Option<ResMut<'w, regia_render::ViewModelSettings>>,
}

/// Presentation update (`PostUpdate`, [`FpsWeaponSet::Presentation`]): advances ADS, sway, and
/// visual recoil springs; drives view-model transforms, FOVs, `FpsWeaponAnimLayer` additive +
/// two-bone hand IK targets, and `MontagePlayer` hooks.
#[tracing::instrument(skip_all, target = "regia_framework", name = "fps_weapon_presentation")]
fn update_fps_weapon_presentation(
    time: Res<Time>,
    mut rigs: Query<RigPresentationRow<'_>>,
    mut ctx: FpsPresentationContext<'_, '_>,
) {
    let dt = time.delta_secs();
    for (entity, rig, mut input, mut state, mut recoil, mut montages) in &mut rigs {
        if !rig.enabled {
            continue;
        }

        // 1. ADS blend and derived multipliers/FOVs.
        let _alpha = state.ads_state.step(&rig.ads, input.aiming, dt);
        state.ads_raw_alpha = state.ads_state.raw_alpha;
        state.ads_alpha = state.ads_state.alpha;
        state.sensitivity_scale = state.ads_state.sensitivity_scale;
        state.world_fov_y = state.ads_state.world_fov_y;
        state.view_model_fov_y = state.ads_state.view_model_fov_y;

        #[cfg(feature = "client")]
        {
            if let Ok(mut cam) = ctx.cameras.get_mut(rig.camera) {
                cam.fov_y = state.ads_state.world_fov_y;
            }
            if let Some(ref mut settings) = ctx.vm_settings {
                settings.fov_y = state.ads_state.view_model_fov_y;
            }
        }

        // 2. Gait phase/speed from the camera's WalkBobState when enabled and present.
        #[cfg(feature = "client")]
        let (gait_phase, move_speed) = if input.use_walk_bob_gait
            && let Ok(bob) = ctx.walk_bobs.get(rig.camera)
        {
            (bob.phase, bob.speed)
        } else {
            (input.gait_phase, input.move_speed)
        };
        #[cfg(not(feature = "client"))]
        let (gait_phase, move_speed) = (input.gait_phase, input.move_speed);

        // 3. Weapon sway (frame-rate independent springs + gait + breathing).
        let look_rate = if dt.is_finite() && dt > 1e-6 {
            input.look_delta / dt
        } else {
            Vec2::ZERO
        };
        input.look_delta = Vec2::ZERO;
        let sway_scale = state.ads_state.sway_scale;
        let sway = state.sway_state.step(
            &rig.sway,
            SwayStepInput {
                look_rate,
                move_local: input.move_local,
                gait_phase,
                move_speed,
                scale: sway_scale,
            },
            dt,
        );
        state.sway_translation = sway.translation;
        state.sway_rotation_euler = sway.rotation_euler;

        // 4. Visual recoil kick spring recovery (additive layer).
        let (visual_t, visual_r, visual_euler) = if let Some(ref mut recoil) = recoil {
            let FpsWeaponRecoil {
                visual_params,
                visual,
                ..
            } = &mut **recoil;
            visual.step(visual_params, dt);
            (visual.translation, visual.rotation, visual.rotation_euler)
        } else {
            (Vec3::ZERO, Quat::IDENTITY, Vec3::ZERO)
        };
        state.recoil_visual_translation = visual_t;
        state.recoil_visual_rotation_euler = visual_euler;

        // 5. Final camera-space weapon transform.
        let base_pose = state
            .ads_state
            .weapon_pose(rig.hip_pose, rig.sight_socket, rig.eye_relief_m);
        let local_t = base_pose.translation + sway.translation + visual_t;
        let local_r = (base_pose.rotation * sway.rotation * visual_r).normalize();
        state.weapon_local_translation = local_t;
        state.weapon_local_rotation = local_r;

        let cam_world = ctx
            .transforms
            .get(rig.camera)
            .ok()
            .map(|(tf, glob, parent)| entity_world_transform(tf, glob, parent.is_some()))
            .unwrap_or_default();

        let weapon_world_t = cam_world.translation + cam_world.rotation * local_t;
        let weapon_world_r = (cam_world.rotation * local_r).normalize();
        let weapon_world = Transform {
            translation: weapon_world_t,
            rotation: weapon_world_r,
            scale: base_pose.scale,
        };

        // Write the ViewModel entity transform (camera-local if parented to camera, world otherwise).
        let vm_entity = rig.view_model.unwrap_or(entity);
        if let Ok((mut vm_tf, _, vm_parent)) = ctx.transforms.get_mut(vm_entity) {
            if vm_parent.is_some_and(|p| p.parent() == rig.camera) {
                vm_tf.translation = local_t;
                vm_tf.rotation = local_r;
                vm_tf.scale = base_pose.scale;
            } else {
                *vm_tf = weapon_world;
            }
        }

        // 6. Compute world-space hand targets from weapon sockets.
        let weapon_mat = Mat4::from_scale_rotation_translation(
            weapon_world.scale,
            weapon_world.rotation,
            weapon_world.translation,
        );
        let left_world = rig
            .left_hand_socket
            .map(|s| weapon_mat.transform_point3(s.translation))
            .unwrap_or(weapon_world.translation);
        let right_world = rig
            .right_hand_socket
            .map(|s| weapon_mat.transform_point3(s.translation))
            .unwrap_or(weapon_world.translation);
        state.left_hand_target_world = left_world;
        state.right_hand_target_world = right_world;

        // 7. Drive FpsWeaponAnimLayer (additive offset + two-bone hand IK) on arms_rig.
        if let Some(arms_entity) = rig.arms_rig {
            let arms_world = ctx
                .transforms
                .get(arms_entity)
                .ok()
                .map(|(tf, glob, parent)| entity_world_transform(tf, glob, parent.is_some()))
                .unwrap_or_default();
            let arms_inv = Mat4::from_scale_rotation_translation(
                arms_world.scale,
                arms_world.rotation,
                arms_world.translation,
            )
            .inverse();

            if let Ok(mut layer) = ctx.anim_layers.get_mut(arms_entity) {
                layer.additive_translation = sway.translation + visual_t;
                layer.additive_rotation = (sway.rotation * visual_r).normalize();
                layer.left_hand =
                    rig.hand_ik
                        .left_chain
                        .zip(rig.left_hand_socket)
                        .map(|([root, mid, tip], _)| FpsHandIkTarget {
                            chain: IkChain { root, mid, tip },
                            target: arms_inv.transform_point3(left_world),
                            pole: rig.hand_ik.left_pole,
                            weight: rig.hand_ik.left_weight,
                        });
                layer.right_hand =
                    rig.hand_ik
                        .right_chain
                        .zip(rig.right_hand_socket)
                        .map(|([root, mid, tip], _)| FpsHandIkTarget {
                            chain: IkChain { root, mid, tip },
                            target: arms_inv.transform_point3(right_world),
                            pole: rig.hand_ik.right_pole,
                            weight: rig.hand_ik.right_weight,
                        });
            }
        }

        // 8. Dispatch fire/reload/equip montage hooks through the existing MontagePlayer.
        if let Some(ref mut montages) = montages
            && let Some(action) = montages.pending_action.take()
        {
            let target_entity = rig.arms_rig.unwrap_or(entity);
            if let Ok(mut player) = ctx.montage_players.get_mut(target_entity)
                && montages.play_action(action, &mut player)
            {
                state.last_montage_action = action;
                state.montage_trigger_count = state.montage_trigger_count.saturating_add(1);
            }
        }
    }
}
