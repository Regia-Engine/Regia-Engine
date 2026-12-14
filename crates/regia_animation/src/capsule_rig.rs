// SPDX-License-Identifier: MPL-2.0
//! Body capsules posed from a character's skeleton every frame (ADR-11270).
//!
//! A [`CapsuleRig`] on a rig entity (one with [`JointGlobals`]) lists which joints each body
//! capsule spans and its radius. After transform propagation, [`pose_character_capsules`]
//! writes the capsules in world space into the entity's
//! [`regia_scene::character_capsules::CharacterCapsules`]: the set the renderer's capsule
//! occlusion and the foliage contact work read.
//!
//! [`CapsuleRig::humanoid`] fits 13 capsules to any skeleton the humanoid role guesser
//! understands ([`crate::retarget::RetargetProfile::guess_humanoid`]): pelvis, torso, head,
//! both upper arms, forearms, thighs, shins and feet. Radii are a fixed table for a body whose
//! hips-to-head distance is 0.6 m, scaled by the skeleton's own hips-to-head distance. Nothing
//! is authored and nothing is saved: the rig is code over the skeleton the character already
//! has.

use regia_core::math::{Mat4, Vec3};
use regia_ecs::prelude::*;
use regia_scene::GlobalTransform;
use regia_scene::character_capsules::{BodyCapsule, CharacterCapsules};

use crate::components::JointGlobals;
use crate::retarget::{HumanoidBone, RetargetProfile};
use crate::skeleton::Skeleton;

/// Where a capsule's far end sits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CapsuleTip {
    /// At another joint's origin.
    Joint(u32),
    /// Past the start joint, along the direction from `from_parent` to the start joint, by
    /// `length` metres (the head: neck to head, extended upward).
    Extend {
        /// The joint whose origin gives the direction's start.
        from_parent: u32,
        /// Distance past the start joint in rig-space metres.
        length: f32,
    },
}

/// One capsule of a [`CapsuleRig`]: from joint `start`'s origin to `tip`, swept by `radius`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CapsuleBone {
    /// The joint at the capsule's first end.
    pub start: u32,
    /// The capsule's far end.
    pub tip: CapsuleTip,
    /// Radius, metres.
    pub radius: f32,
}

/// Which joints each body capsule spans (module docs).
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct CapsuleRig {
    /// The capsules, in the order they are written.
    pub bones: Vec<CapsuleBone>,
}

/// A body's radii at a hips-to-head distance of 0.6 m: pelvis, torso, head, upper arm, forearm,
/// thigh, shin, foot (metres).
const HUMANOID_RADII: [f32; 8] = [0.11, 0.15, 0.10, 0.05, 0.04, 0.08, 0.055, 0.045];

/// The hips-to-head distance [`HUMANOID_RADII`] is for, metres.
const HUMANOID_TORSO: f32 = 0.6;

/// Head capsule length past the head joint, as a fraction of the hips-to-head distance.
const HEAD_LENGTH: f32 = 0.2;

impl CapsuleRig {
    /// The 13-capsule body for a humanoid skeleton (module docs); `None` when the role guesser
    /// finds no hips or head (a limb it cannot find has no capsule).
    #[must_use]
    pub fn humanoid(skeleton: &Skeleton) -> Option<Self> {
        let profile = RetargetProfile::guess_humanoid(skeleton);
        let joint = |role: HumanoidBone| -> Option<u32> {
            profile
                .roles
                .get(role.name())
                .and_then(|name| skeleton.joint_index(name))
        };
        let globals = skeleton.bind_globals();
        let pos = |j: u32| globals.get(j as usize).map(|m| m.w_axis.truncate());
        let hips = joint(HumanoidBone::Hips)?;
        let head = joint(HumanoidBone::Head)?;
        let torso = pos(hips)?.distance(pos(head)?);
        if !(torso.is_finite() && torso > 1e-4) {
            return None;
        }
        let s = torso / HUMANOID_TORSO;
        let [
            r_pelvis,
            r_torso,
            r_head,
            r_upper_arm,
            r_forearm,
            r_thigh,
            r_shin,
            r_foot,
        ] = HUMANOID_RADII.map(|r| r * s);
        let mut bones = Vec::with_capacity(13);
        let mut span = |a: Option<u32>, b: Option<u32>, radius: f32| {
            if let (Some(start), Some(end)) = (a, b) {
                bones.push(CapsuleBone {
                    start,
                    tip: CapsuleTip::Joint(end),
                    radius,
                });
            }
        };
        // Pelvis across the hip joints, torso from the hips (or spine) to the neck.
        span(
            joint(HumanoidBone::LeftUpperLeg),
            joint(HumanoidBone::RightUpperLeg),
            r_pelvis,
        );
        let torso_top = joint(HumanoidBone::Neck)
            .or(joint(HumanoidBone::UpperChest))
            .or(joint(HumanoidBone::Chest));
        span(joint(HumanoidBone::Spine).or(Some(hips)), torso_top, r_torso);
        for (upper, lower, end) in [
            (
                HumanoidBone::LeftUpperArm,
                HumanoidBone::LeftLowerArm,
                HumanoidBone::LeftHand,
            ),
            (
                HumanoidBone::RightUpperArm,
                HumanoidBone::RightLowerArm,
                HumanoidBone::RightHand,
            ),
        ] {
            span(joint(upper), joint(lower), r_upper_arm);
            span(joint(lower), joint(end), r_forearm);
        }
        for (upper, lower, foot, toes) in [
            (
                HumanoidBone::LeftUpperLeg,
                HumanoidBone::LeftLowerLeg,
                HumanoidBone::LeftFoot,
                HumanoidBone::LeftToes,
            ),
            (
                HumanoidBone::RightUpperLeg,
                HumanoidBone::RightLowerLeg,
                HumanoidBone::RightFoot,
                HumanoidBone::RightToes,
            ),
        ] {
            span(joint(upper), joint(lower), r_thigh);
            span(joint(lower), joint(foot), r_shin);
            span(joint(foot), joint(toes), r_foot);
        }
        let neck = torso_top.unwrap_or(hips);
        bones.push(CapsuleBone {
            start: head,
            tip: CapsuleTip::Extend {
                from_parent: neck,
                length: HEAD_LENGTH * torso,
            },
            radius: r_head,
        });
        Some(Self { bones })
    }

    /// The capsules at the joint matrices `globals` (rig space) under the rig's world matrix
    /// `world`, written into `out` (cleared first). A bone that names a missing joint is
    /// skipped.
    pub fn pose_into(&self, globals: &[Mat4], world: Mat4, out: &mut CharacterCapsules) {
        out.capsules.clear();
        let at = |j: u32| globals.get(j as usize).map(|m| m.w_axis.truncate());
        // A uniform world scale scales the radii too.
        let scale = world.x_axis.truncate().length();
        for (bone, (a, b)) in self
            .bones
            .iter()
            .filter_map(|bone| Some((bone, self.ends(bone, &at)?)))
        {
            out.push(BodyCapsule::new(
                world.transform_point3(a),
                world.transform_point3(b),
                bone.radius * scale,
            ));
        }
    }

    /// The capsule's segment for joint world positions `at`.
    fn ends(&self, bone: &CapsuleBone, at: &impl Fn(u32) -> Option<Vec3>) -> Option<(Vec3, Vec3)> {
        let a = at(bone.start)?;
        let b = match bone.tip {
            CapsuleTip::Joint(j) => at(j)?,
            CapsuleTip::Extend { from_parent, length } => {
                let dir = (a - at(from_parent)?).normalize_or_zero();
                a + dir * length
            }
        };
        Some((a, b))
    }

    /// The segment each capsule spans at `globals` under `world`, in [`Self::bones`] order (a
    /// missing joint gives `None`): the reference [`Self::pose_into`] follows.
    #[must_use]
    pub fn segments(&self, globals: &[Mat4], world: Mat4) -> Vec<Option<(Vec3, Vec3)>> {
        let at = |j: u32| globals.get(j as usize).map(|m| m.w_axis.truncate());
        self.bones
            .iter()
            .map(|bone| {
                self.ends(bone, &at)
                    .map(|(a, b)| (world.transform_point3(a), world.transform_point3(b)))
            })
            .collect()
    }
}

/// What [`pose_character_capsules`] reads and writes per rig.
pub type CapsuleRigItem<'a> = (
    Entity,
    &'a CapsuleRig,
    &'a JointGlobals,
    &'a GlobalTransform,
    Option<&'a mut CharacterCapsules>,
);

/// Writes every [`CapsuleRig`]'s capsules into its entity's [`CharacterCapsules`] (inserted on
/// first use), after transform propagation so the rig's world matrix is this frame's.
pub fn pose_character_capsules(mut commands: Commands, mut rigs: Query<CapsuleRigItem<'_>>) {
    let _span = tracing::trace_span!(target: "regia_animation", "pose_character_capsules").entered();
    for (entity, rig, joints, world, capsules) in &mut rigs {
        let world = Mat4::from(world.0);
        match capsules {
            Some(mut capsules) => rig.pose_into(&joints.globals, world, &mut capsules),
            None => {
                let mut fresh = CharacterCapsules::default();
                rig.pose_into(&joints.globals, world, &mut fresh);
                commands.entity(entity).insert(fresh);
            }
        }
    }
}

pub(crate) fn register(app: &mut regia_app::App) {
    use regia_app::prelude::*;
    app.add_systems(
        regia_app::PostUpdate,
        pose_character_capsules.after(regia_app::PostUpdateSet::TransformPropagate),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};

    fn rig() -> Option<(Skeleton, CapsuleRig)> {
        let skeleton = demo_humanoid(&DemoRig::default())?;
        let capsules = CapsuleRig::humanoid(&skeleton)?;
        Some((skeleton, capsules))
    }

    #[test]
    fn humanoid_fits_thirteen_capsules() {
        let Some((_, capsules)) = rig() else {
            panic!("demo humanoid");
        };
        assert_eq!(capsules.bones.len(), 13);
        assert!(
            capsules
                .bones
                .iter()
                .all(|b| b.radius > 0.0 && b.radius.is_finite())
        );
    }

    fn point_segment_distance(p: Vec3, a: Vec3, b: Vec3) -> f32 {
        let ab = b - a;
        let t = if ab.length_squared() > 1e-12 {
            ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (a + ab * t).distance(p)
    }

    /// Acceptance (ADR-11270): the capsules track the skeleton across 30 fixed animation steps;
    /// every capsule end lies within 1 mm of its bone segment, under a moving, turning rig.
    #[test]
    fn capsule_set_follows_pose() {
        let Some((skeleton, capsules)) = rig() else {
            panic!("demo humanoid");
        };
        let clips = demo_locomotion(&skeleton, &DemoGait::standard());
        let Some(clip) = clips.iter().find(|c| c.duration > 0.0) else {
            panic!("a locomotion clip");
        };
        let mut pose = skeleton.bind_pose_pose();
        let mut out = CharacterCapsules::default();
        let mut moved = 0.0f32;
        let mut previous: Option<Vec<BodyCapsule>> = None;
        for step in 0..30u32 {
            let t = clip.duration * step as f32 / 30.0;
            clip.sample_pose(t, &mut pose);
            let globals = skeleton.globals(&pose, None);
            let world = Mat4::from_rotation_translation(
                regia_core::math::Quat::from_rotation_y(0.1 * step as f32),
                Vec3::new(0.05 * step as f32, 0.0, -0.02 * step as f32),
            );
            capsules.pose_into(&globals, world, &mut out);
            let segments = capsules.segments(&globals, world);
            assert_eq!(out.capsules.len(), 13, "step {step}");
            for (cap, seg) in out.capsules.iter().zip(&segments) {
                let Some((a, b)) = *seg else {
                    panic!("step {step}: a bone lost its joints");
                };
                for end in [cap.a, cap.b] {
                    let d = point_segment_distance(end, a, b);
                    assert!(
                        d <= 1e-3,
                        "step {step}: capsule end {end:?} is {d} m off its bone {a:?}-{b:?}"
                    );
                }
                // The far end also sits at the bone's far end (no drift along the bone).
                assert!(
                    cap.b.distance(b) <= 1e-3 && cap.a.distance(a) <= 1e-3,
                    "step {step}"
                );
            }
            if let Some(prev) = &previous {
                moved += prev
                    .iter()
                    .zip(&out.capsules)
                    .map(|(p, c)| p.a.distance(c.a))
                    .fold(0.0, f32::max);
            }
            previous = Some(out.capsules.clone());
        }
        assert!(
            moved > 0.1,
            "the capsules moved with the pose and the rig: {moved} m"
        );
    }

    #[test]
    fn a_skeleton_without_legs_has_no_humanoid_rig() {
        let skeleton = Skeleton {
            joint_names: vec!["root".into()],
            parents: vec![None],
            bind_pose: vec![crate::skeleton::LocalBind::default()],
            inverse_bind_matrices: vec![Mat4::IDENTITY],
            sockets: Vec::new(),
        };
        assert!(CapsuleRig::humanoid(&skeleton).is_none());
    }

    #[test]
    fn posing_a_scaled_rig_transforms_the_whole_capsule() {
        let Some((skeleton, rig)) = rig() else {
            panic!("demo humanoid");
        };
        let globals = skeleton.bind_globals();
        let mut original = CharacterCapsules::default();
        let mut transformed = CharacterCapsules::default();
        let world = Mat4::from_scale_rotation_translation(
            Vec3::splat(2.0),
            regia_core::math::Quat::from_rotation_y(0.7),
            Vec3::new(3.0, 1.0, -2.0),
        );
        rig.pose_into(&globals, Mat4::IDENTITY, &mut original);
        rig.pose_into(&globals, world, &mut transformed);
        assert_eq!(original.capsules.len(), 13);
        assert_eq!(transformed.capsules.len(), original.capsules.len());
        for (before, after) in original.capsules.iter().zip(&transformed.capsules) {
            assert!(after.a.distance(world.transform_point3(before.a)) < 1e-5);
            assert!(
                after.b.distance(world.transform_point3(before.b)) < 1e-5,
                "the head extension must scale with its rig: {before:?} -> {after:?}"
            );
            assert!((after.radius - 2.0 * before.radius).abs() < 1e-5);
        }
    }
}
