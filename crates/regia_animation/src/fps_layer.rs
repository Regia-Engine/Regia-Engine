// SPDX-License-Identifier: MPL-2.0
//! First-person weapon additive animation layer and two-bone hand IK (ADR-16614).
//!
//! [`FpsWeaponAnimLayer`] attaches to a first-person arms/weapon rig alongside [`crate::Animator`]
//! and [`crate::SkinnedMesh`]. During `PostUpdateSet::AnimationApply` (`apply_animation`), it:
//! 1. composes an additive translation and rotation delta onto a weapon root joint (carrying
//!    procedural sway, ADS offset, and visual recoil kick over idle/fire/reload/equip montages);
//! 2. solves optional left-hand and right-hand two-bone IK chains onto weapon grip sockets via
//!    [`crate::ik::solve_two_bone_into`].
//!
//! When absent or disabled, the layer incurs zero evaluation cost.

use regia_core::math::{Mat4, Quat, Vec3};
use regia_ecs::prelude::*;

use crate::ik::IkChain;
use crate::pose::Pose;
use crate::skeleton::Skeleton;

/// Two-bone IK target for placing a hand onto a weapon grip socket in rig object space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FpsHandIkTarget {
    /// Three-joint arm chain (`shoulder`, `elbow`, `hand`).
    pub chain: IkChain,
    /// Target hand position in rig object space (meters).
    pub target: Vec3,
    /// Optional elbow pole vector in rig object space.
    pub pole: Option<Vec3>,
    /// Blend weight in `0.0..=1.0`.
    pub weight: f32,
}

/// Procedural additive weapon offset and hand IK targets applied in `apply_animation` (ADR-16614).
#[derive(Component, Clone, Debug, PartialEq)]
pub struct FpsWeaponAnimLayer {
    /// Whether this layer is active. Disabled layers perform no work.
    pub enabled: bool,
    /// Optional joint index receiving the additive weapon offset. Overrides `weapon_joint_name`.
    pub weapon_joint: Option<u32>,
    /// Optional joint name receiving the additive weapon offset when `weapon_joint` is `None`.
    pub weapon_joint_name: Option<String>,
    /// Additive local translation delta applied to the weapon joint (meters).
    pub additive_translation: Vec3,
    /// Additive local rotation delta applied to the weapon joint (unit quaternion).
    pub additive_rotation: Quat,
    /// Weight in `0.0..=1.0` scaling the additive translation and rotation delta.
    pub additive_weight: f32,
    /// Optional left-hand two-bone IK target in rig object space.
    pub left_hand: Option<FpsHandIkTarget>,
    /// Optional right-hand two-bone IK target in rig object space.
    pub right_hand: Option<FpsHandIkTarget>,
}

impl Default for FpsWeaponAnimLayer {
    fn default() -> Self {
        Self {
            enabled: true,
            weapon_joint: None,
            weapon_joint_name: None,
            additive_translation: Vec3::ZERO,
            additive_rotation: Quat::IDENTITY,
            additive_weight: 1.0,
            left_hand: None,
            right_hand: None,
        }
    }
}

impl FpsWeaponAnimLayer {
    /// True when the layer is enabled and has a weapon joint or at least one active hand IK target.
    #[must_use]
    pub fn is_active(&self) -> bool {
        if !self.enabled {
            return false;
        }
        let has_weapon = (self.weapon_joint.is_some() || self.weapon_joint_name.is_some())
            && self.additive_weight.is_finite()
            && self.additive_weight > 0.0;
        let has_hand = self
            .left_hand
            .is_some_and(|h| h.weight.is_finite() && h.weight > 0.0)
            || self
                .right_hand
                .is_some_and(|h| h.weight.is_finite() && h.weight > 0.0);
        has_weapon || has_hand
    }
}

/// Apply [`FpsWeaponAnimLayer`] onto `pose` in place using `globals` as scratch storage for FK.
#[tracing::instrument(skip_all, target = "regia_animation", name = "fps_weapon_layer")]
pub fn apply_fps_weapon_layer(
    skeleton: &Skeleton,
    pose: &mut Pose,
    layer: &FpsWeaponAnimLayer,
    globals: &mut Vec<Mat4>,
) {
    if !layer.enabled {
        return;
    }

    let weapon_idx = layer.weapon_joint.or_else(|| {
        layer
            .weapon_joint_name
            .as_deref()
            .and_then(|name| skeleton.joint_index(name))
    });
    if let Some(idx) = weapon_idx {
        let i = idx as usize;
        let w = crate::num::unit_weight(layer.additive_weight);
        if i < pose.len() && w > 0.0 {
            if layer.additive_translation.is_finite() {
                pose.translations[i] += layer.additive_translation * w;
            }
            if layer.additive_rotation.is_finite() && layer.additive_rotation.length_squared() > 1e-8 {
                let delta = Quat::IDENTITY.lerp(layer.additive_rotation.normalize(), w);
                pose.rotations[i] = (pose.rotations[i] * delta).normalize();
            }
        }
    }

    for hand in [layer.left_hand, layer.right_hand].into_iter().flatten() {
        let w = crate::num::unit_weight(hand.weight);
        if w > 0.0 && hand.target.is_finite() {
            crate::ik::solve_two_bone_into(skeleton, pose, &hand.chain, hand.target, hand.pole, w, globals);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pose::translated;
    use crate::skeleton::LocalBind;

    fn arms_and_weapon_skeleton() -> Skeleton {
        // 0: root
        // 1: weapon_root (child of 0)
        // 2: l_shoulder -> 3: l_elbow -> 4: l_hand
        // 5: r_shoulder -> 6: r_elbow -> 7: r_hand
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
        .expect("valid arms+weapon skeleton")
    }

    #[test]
    fn additive_weapon_offset_composes_onto_weapon_joint() {
        let skel = arms_and_weapon_skeleton();
        let mut pose = skel.bind_pose_pose();
        let base_t = pose.translations[1];
        let delta_t = Vec3::new(0.02, -0.01, 0.04);
        let delta_r = Quat::from_rotation_x(0.15);
        let layer = FpsWeaponAnimLayer {
            enabled: true,
            weapon_joint: None,
            weapon_joint_name: Some("weapon_root".into()),
            additive_translation: delta_t,
            additive_rotation: delta_r,
            additive_weight: 0.5,
            left_hand: None,
            right_hand: None,
        };
        let mut globals = Vec::new();
        apply_fps_weapon_layer(&skel, &mut pose, &layer, &mut globals);
        let expected_t = base_t + delta_t * 0.5;
        assert!(
            (pose.translations[1] - expected_t).length() < 1e-5,
            "expected additive translation {expected_t:?}, got {:?}",
            pose.translations[1]
        );
        let expected_r = Quat::IDENTITY.lerp(delta_r, 0.5).normalize();
        assert!(
            pose.rotations[1].dot(expected_r).abs() > 0.9999,
            "expected additive rotation {expected_r:?}, got {:?}",
            pose.rotations[1]
        );
    }

    #[test]
    fn two_bone_hand_ik_places_hands_on_weapon_sockets() {
        let skel = arms_and_weapon_skeleton();
        let mut pose = skel.bind_pose_pose();
        let left_target = Vec3::new(-0.05, -0.08, -0.48);
        let right_target = Vec3::new(0.06, -0.10, -0.36);
        let layer = FpsWeaponAnimLayer {
            enabled: true,
            weapon_joint: Some(1),
            weapon_joint_name: None,
            additive_translation: Vec3::ZERO,
            additive_rotation: Quat::IDENTITY,
            additive_weight: 1.0,
            left_hand: Some(FpsHandIkTarget {
                chain: IkChain {
                    root: 2,
                    mid: 3,
                    tip: 4,
                },
                target: left_target,
                pole: Some(Vec3::new(-0.35, -0.4, -0.2)),
                weight: 1.0,
            }),
            right_hand: Some(FpsHandIkTarget {
                chain: IkChain {
                    root: 5,
                    mid: 6,
                    tip: 7,
                },
                target: right_target,
                pole: Some(Vec3::new(0.35, -0.4, -0.2)),
                weight: 1.0,
            }),
        };
        let mut globals = Vec::new();
        apply_fps_weapon_layer(&skel, &mut pose, &layer, &mut globals);
        let after = skel.globals(&pose, None);
        let l_pos = after[4].w_axis.truncate();
        let r_pos = after[7].w_axis.truncate();
        assert!(
            (l_pos - left_target).length() < 1e-3,
            "left hand missed socket: got {l_pos:?}, expected {left_target:?}"
        );
        assert!(
            (r_pos - right_target).length() < 1e-3,
            "right hand missed socket: got {r_pos:?}, expected {right_target:?}"
        );
    }
}
