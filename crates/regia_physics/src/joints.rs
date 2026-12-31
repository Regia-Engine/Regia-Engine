// SPDX-License-Identifier: MPL-2.0
//! Joints (specs/15 § 2 `Joint`): creating backend joints from the `Joint` component,
//! removing them, and `break_force` checking after each step. The joints themselves live
//! behind `JointOps` (`backend::rapier_joints` builds them on rapier).
//!
//! Break force reads the constraint impulses of the last solver substep and divides by the
//! substep dt (the same time base the torque path uses). The sum-of-magnitudes is an upper
//! bound when several constraints are active at once; for a single constraint (e.g. a rope)
//! it is exact.

use regia_app::FixedTime;
use regia_ecs::prelude::*;
use tracing::{debug_span, instrument};

use crate::backend::JointOps;
use crate::components::{
    BodyHandle, Joint, JointBreakTorque, JointHandle, JointNoContacts, PathControlPoint,
};
use crate::events::RawEvent;
use crate::world::PhysicsWorld;
use regia_core::math::Vec3;

/// Sampled frame on a cubic Hermite spline path (`JointKind::Path`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathSample {
    /// Position in the path owner's local joint frame (meters).
    pub position: Vec3,
    /// Unit tangent along increasing path fraction.
    pub tangent: Vec3,
    /// Unit normal perpendicular to `tangent`.
    pub normal: Vec3,
    /// Unit binormal `tangent × normal`.
    pub binormal: Vec3,
    /// Parametric derivative magnitude `|dP/dt|` (meters per unit fraction).
    pub speed: f32,
}

fn core_hermite_path(
    points: &[PathControlPoint],
    looped: bool,
) -> Option<regia_phys_core::joint::HermitePath> {
    let core_pts: Vec<regia_phys_core::joint::PathPoint> = points
        .iter()
        .map(|pt| regia_phys_core::joint::PathPoint {
            position: regia_phys_core::Vec3::new(pt.position.x, pt.position.y, pt.position.z),
            tangent: regia_phys_core::Vec3::new(pt.tangent.x, pt.tangent.y, pt.tangent.z),
            normal: regia_phys_core::Vec3::new(pt.normal.x, pt.normal.y, pt.normal.z),
        })
        .collect();
    regia_phys_core::joint::HermitePath::new(core_pts, looped).ok()
}

/// Evaluates a cubic Hermite path at `fraction`, returning `None` when fewer than 2 finite control
/// points are provided.
#[must_use]
pub fn evaluate_path(points: &[PathControlPoint], looped: bool, fraction: f32) -> Option<PathSample> {
    let path = core_hermite_path(points, looped)?;
    let s = path.evaluate(fraction);
    Some(PathSample {
        position: Vec3::new(s.position.x, s.position.y, s.position.z),
        tangent: Vec3::new(s.tangent.x, s.tangent.y, s.tangent.z),
        normal: Vec3::new(s.normal.x, s.normal.y, s.normal.z),
        binormal: Vec3::new(s.binormal.x, s.binormal.y, s.binormal.z),
        speed: s.speed,
    })
}

/// Finds `(fraction, closest_local_position)` on a cubic Hermite path for `local_point`, seeded by
/// `hint`. Returns `None` when the path is invalid or `local_point` is non-finite.
#[must_use]
pub fn closest_point_on_path(
    points: &[PathControlPoint],
    looped: bool,
    local_point: Vec3,
    hint: f32,
) -> Option<(f32, Vec3)> {
    if !local_point.is_finite() {
        return None;
    }
    let path = core_hermite_path(points, looped)?;
    let core_pt = regia_phys_core::Vec3::new(local_point.x, local_point.y, local_point.z);
    let frac = path.closest_point(core_pt, hint);
    let s = path.evaluate(frac);
    Some((frac, Vec3::new(s.position.x, s.position.y, s.position.z)))
}

/// Approximate arc length (meters) of a cubic Hermite path sampled at `samples_per_segment`.
#[must_use]
pub fn approx_path_length(points: &[PathControlPoint], looped: bool, samples_per_segment: usize) -> f32 {
    core_hermite_path(points, looped).map_or(0.0, |p| p.approx_length(samples_per_segment))
}

/// Query for every joint (`sync_joints` re-creates missing joints, not only changed ones).
type JointsQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, Joint>,
        Option<&'static BodyHandle>,
        Option<&'static JointHandle>,
        Has<JointNoContacts>,
    ),
>;

/// The seconds one constraint substep covers: rapier solves `solver_iterations` substeps per
/// step and writes back the last substep's impulses. The count is clamped like the step clamps
/// it ([`crate::world::MAX_SOLVER_ITERATIONS`]): above it, dividing by the raw setting would
/// overstate the force and break joints early.
fn substep_dt(step_dt: f32, solver_iterations: usize) -> f32 {
    step_dt / solver_iterations.clamp(1, crate::world::MAX_SOLVER_ITERATIONS) as f32
}

/// Creates rapier joints for new and changed `Joint` components, and re-creates joints
/// that lost their rapier object (spec 15 § 2). Runs before the step.
///
/// A joint exists in rapier while both its entity and `connected` carry a rigid body. When
/// either body goes away (component removed, entity despawned) rapier drops the joint, and
/// this system builds it again as soon as both bodies exist; a joint whose `connected`
/// entity gets its body later is created on that step. A joint broken by `break_force`
/// stays broken until its `Joint` component changes. A joint connecting a body to itself
/// is skipped (rapier needs two distinct bodies).
#[instrument(skip_all, target = "regia_physics")]
pub fn sync_joints(
    mut physics: ResMut<PhysicsWorld>,
    joints: JointsQuery,
    handles: Query<&'static BodyHandle>,
    marker_added: Query<&'static JointHandle, Added<JointNoContacts>>,
    order: Option<Res<regia_ecs::spawn_order::SpawnOrder<Joint>>>,
    live_joints: Query<(&'static JointHandle, Has<JointNoContacts>)>,
    mut commands: Commands,
) {
    let _span = debug_span!("sync_joints").entered();

    // The marker toggled on a live joint: flip contacts on the existing rapier joint (no
    // rebuild needed). Joints (re)built below read the marker themselves.
    for handle in &marker_added {
        physics.set_joint_contacts_enabled(*handle, false);
    }
    // Removals come from the plugin's observer: `RemovedComponents` is cleared every frame and
    // loses a removal made on a frame without a fixed step (ADR-2396).
    let marker_removed = std::mem::take(&mut physics.pending_removals.joint_no_contacts);
    for entity in marker_removed {
        if let Ok((handle, false)) = live_joints.get(entity) {
            physics.set_joint_contacts_enabled(*handle, true);
        }
    }

    // Only joints that need work: changed ones, and live-less ones not held broken.
    let mut pending: Vec<_> = joints
        .iter()
        .filter(|(entity, joint, ..)| {
            joint.is_changed() || (!physics.broken_joints.contains(entity) && !physics.joint_is_live(*entity))
        })
        .collect();
    // Spawn order (see `step::sync_added_bodies`): joint handles follow insertion order.
    pending.sort_by_cached_key(|row| crate::step::spawn_key(order.as_deref(), row.0));
    for (entity, joint, own_handle, existing, no_contacts) in pending {
        let changed = joint.is_changed();
        if changed {
            // A property change rebuilds (impulse joints have no incremental update) and
            // lifts a break.
            physics.broken_joints.remove(&entity);
            physics.remove_joint_of(entity);
        }
        let bodies = own_handle
            .copied()
            .zip(handles.get(joint.connected).ok().copied());
        let Some((body_a, body_b)) = bodies.filter(|(a, b)| a.to_handle() != b.to_handle()) else {
            if changed {
                tracing::debug!(
                    target: "regia_physics",
                    "joint on {entity:?} waits for rigid bodies on itself and {connected:?} \
                     (a joint needs two distinct bodies)",
                    connected = joint.connected
                );
            }
            // No backend joint now: drop a stale handle component (a body went away).
            if existing.is_some() {
                physics.forget_joint(entity);
                commands.entity(entity).remove::<JointHandle>();
            }
            continue;
        };
        // `None`: a handle component outlived its body; the removal sync catches up.
        let Some((handle, non_finite)) = physics.insert_joint(entity, body_a, body_b, &joint, no_contacts)
        else {
            continue;
        };
        physics.non_finite_inputs += non_finite;
        commands.entity(entity).insert(handle);
    }
}

/// Removes joints whose `break_force` (or [`JointBreakTorque`]) was exceeded on the last step
/// (spec 15 § 2 `break_force`). Raises [`JointBroken`](crate::events::JointBroken) through the event
/// buffer (flushed the same step). A broken joint stays broken until its `Joint` changes.
#[instrument(skip_all, target = "regia_physics")]
pub fn check_joint_breaks(
    fixed: Res<FixedTime>,
    settings: Res<crate::world::PhysicsSettings>,
    mut physics: ResMut<PhysicsWorld>,
    joints: Query<(Entity, &'static Joint, Option<&'static JointBreakTorque>)>,
    mut commands: Commands,
) {
    let _span = debug_span!("check_joint_breaks").entered();
    let dt = fixed.step().as_secs_f32();
    let mut broken = Vec::new();
    for (entity, joint, break_torque) in &joints {
        let max_torque = break_torque.map_or(0.0, |t| t.0);
        let by_force = joint.break_force > 0.0;
        let by_torque = max_torque > 0.0;
        if !by_force && !by_torque {
            continue;
        }
        if !physics.joint_is_live(entity) {
            continue;
        }
        let substep = substep_dt(dt, settings.solver_iterations);
        if (by_force
            && physics
                .joint_linear_force(entity, substep)
                .is_some_and(|force| force > joint.break_force))
            || (by_torque
                && physics
                    .joint_torque(entity, substep)
                    .is_some_and(|torque| torque > max_torque))
        {
            let order = physics.joint_order(entity);
            broken.push((order, entity, joint.connected));
        }
    }
    // Neither archetype nor entity-id order (thread timing under parallel spawns): removal
    // order decides which joint slots rapier reuses next, and so the solve order of later
    // joints. Handle order is insertion order, which follows spawn order (ADR-2396).
    broken.sort_by_key(|(order, entity, _)| (*order, crate::step::entity_order(*entity)));
    for (_, entity, connected) in broken {
        physics.remove_joint_of(entity);
        physics.broken_joints.insert(entity);
        commands.entity(entity).remove::<JointHandle>();
        physics
            .event_buffer
            .push(RawEvent::BrokenJoint { entity, connected });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pair written high-then-low spans the same range as the ordered pair: the solver reads
    /// `[low, high]`, and an inverted range has no position that satisfies it.
    #[test]
    fn swapped_limit_pairs_are_ordered() {
        use rapier3d::dynamics::JointAxis;
        let limits = |kind: JointKind, axis: JointAxis| {
            let joint = Joint {
                kind,
                ..Joint::default()
            };
            let (data, non_finite) = build_joint_data(&joint, None);
            assert_eq!(non_finite, 0);
            data.limits(axis).map(|l| (l.min, l.max))
        };
        let distance = JointKind::Distance { min: 3.0, max: 1.0 };
        assert_eq!(limits(distance, JointAxis::LinX), Some((1.0, 3.0)));
        let hinge = JointKind::Revolute {
            axis: Vec3::X,
            limits: Some((1.0, -1.0)),
            motor: None,
        };
        assert_eq!(limits(hinge, JointAxis::AngX), Some((-1.0, 1.0)));
        let slider = JointKind::Prismatic {
            axis: Vec3::X,
            limits: Some((2.0, -2.0)),
            motor: None,
        };
        assert_eq!(limits(slider, JointAxis::LinX), Some((-2.0, 2.0)));
    }
    use crate::backend::rapier_joints::{build_joint_data, joint_linear_force, swing_twist_basis, unit_axis};
    use crate::components::{JointKind, JointMotorConfig};
    use rapier3d::dynamics::{FixedJoint, RigidBodyBuilder};
    use regia_core::math::{Quat, Vec3};

    #[test]
    fn the_break_substep_follows_the_clamped_solver_iterations() {
        let dt = 1.0 / 60.0;
        let max = crate::world::MAX_SOLVER_ITERATIONS;
        assert_eq!(substep_dt(dt, 4), dt / 4.0);
        assert_eq!(substep_dt(dt, 0), dt);
        assert_eq!(substep_dt(dt, max * 2), dt / max as f32);
        assert_eq!(substep_dt(dt, usize::MAX), dt / max as f32);
    }

    #[test]
    fn fixed_joint_data_has_anchors() {
        let joint = Joint {
            kind: JointKind::Fixed,
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::new(1.0, 0.0, 0.0),
            connected_anchor: Vec3::new(0.0, 2.0, 0.0),
            break_force: 0.0,
        };
        let (data, non_finite) = build_joint_data(&joint, None);
        assert_eq!(non_finite, 0);
        assert!((data.local_anchor1().x - 1.0).abs() < 1e-6);
        assert!((data.local_anchor2().y - 2.0).abs() < 1e-6);
    }

    #[test]
    fn non_unit_and_zero_axes_are_normalized() {
        for axis in [
            Vec3::new(0.0, 2.0, 0.0),
            Vec3::ZERO,
            Vec3::new(f32::NAN, 0.0, 0.0),
        ] {
            let joint = Joint {
                kind: JointKind::Revolute {
                    axis,
                    limits: None,
                    motor: None,
                },
                connected: Entity::PLACEHOLDER,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            };
            let (data, _) = build_joint_data(&joint, None);
            let got = data.local_axis1();
            assert!((got.length() - 1.0).abs() < 1e-5, "axis {axis:?} -> {got:?}");
        }
        assert_eq!(unit_axis(Vec3::new(0.0, 2.0, 0.0)), Vec3::Y);
    }

    /// Audit v033b (Med): `rest: Some(zero quaternion)` normalized to NaN and went into the
    /// joint's second frame. A zero rest counts as absent; the frame stays finite.
    #[test]
    fn a_zero_swing_twist_rest_never_reaches_the_joint_frame() {
        for rest in [
            Some(Quat::from_xyzw(0.0, 0.0, 0.0, 0.0)),
            Some(Quat::from_xyzw(f32::NAN, 0.0, 0.0, 1.0)),
        ] {
            let joint = Joint {
                kind: JointKind::SwingTwist {
                    twist_axis: Vec3::X,
                    bend_axis: Vec3::Y,
                    bend: (-0.5, 0.5),
                    side: (-0.5, 0.5),
                    twist: (-0.5, 0.5),
                    rest,
                },
                connected: Entity::PLACEHOLDER,
                anchor: Vec3::ZERO,
                connected_anchor: Vec3::ZERO,
                break_force: 0.0,
            };
            let (data, _) = build_joint_data(&joint, None);
            let (_, r2) = crate::convert::from_rapier_pose(&data.local_frame2);
            let (_, r1) = crate::convert::from_rapier_pose(&data.local_frame1);
            assert!(r2.is_finite(), "{rest:?} -> {r2:?}");
            assert!(
                r2.angle_between(r1) < 1e-5,
                "an absent rest is the identity: {r2:?} vs {r1:?}"
            );
        }
    }

    #[test]
    fn spherical_cone_limit_bounds_swing_and_leaves_twist_free() {
        let joint = Joint {
            kind: JointKind::Spherical {
                cone_limit: Some(0.4),
            },
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        };
        let (data, _) = build_joint_data(&joint, None);
        for axis in [
            rapier3d::dynamics::JointAxis::AngX,
            rapier3d::dynamics::JointAxis::AngZ,
        ] {
            let limits = data.limits(axis).expect("swing limit set");
            assert!((limits.min + 0.4).abs() < 1e-6 && (limits.max - 0.4).abs() < 1e-6);
        }
        assert!(
            data.limits(rapier3d::dynamics::JointAxis::AngY).is_none(),
            "twist stays free"
        );
    }

    #[test]
    fn swing_twist_frames_meet_at_rest_and_limits_are_mirrored() {
        use rapier3d::dynamics::JointAxis;
        let rest = Quat::from_rotation_y(0.7);
        let joint = Joint {
            kind: JointKind::SwingTwist {
                twist_axis: Vec3::NEG_Y,
                bend_axis: Vec3::new(1.0, 0.3, 0.0),
                bend: (0.0, 2.0),
                side: (-0.2, 0.1),
                twist: (0.4, -0.3),
                rest: Some(rest),
            },
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::new(0.0, -0.4, 0.0),
            break_force: 0.0,
        };
        let (data, _) = build_joint_data(&joint, Some(Quat::IDENTITY));
        let (_, r1) = crate::convert::from_rapier_pose(&data.local_frame1);
        let (a2, r2) = crate::convert::from_rapier_pose(&data.local_frame2);
        assert!((a2 - Vec3::new(0.0, -0.4, 0.0)).length() < 1e-6);
        // Frame X is the twist axis, Y the bend axis made perpendicular to it.
        assert!((r1 * Vec3::X - Vec3::NEG_Y).length() < 1e-5);
        assert!((r1 * Vec3::Y - Vec3::X).length() < 1e-5);
        // At rest (this = connected · rest) both frames coincide in world space.
        assert!((rest * r1).dot(r2).abs() > 1.0 - 1e-5);
        let limits = |axis| {
            let l = data.limits(axis).expect("limited");
            (l.min, l.max)
        };
        // Rapier measures the inverse rotation: [min, max] becomes [-max, -min]; a swapped
        // pair is ordered first.
        assert_eq!(limits(JointAxis::AngY), (-2.0, 0.0));
        assert_eq!(limits(JointAxis::AngZ), (-0.1, 0.2));
        assert_eq!(limits(JointAxis::AngX), (-0.4, 0.3));
    }

    #[test]
    fn swing_twist_basis_survives_a_parallel_bend_axis() {
        let q = swing_twist_basis(Vec3::Y, Vec3::Y * 3.0);
        assert!((q * Vec3::X - Vec3::Y).length() < 1e-5);
        assert!(
            (q * Vec3::Y).dot(Vec3::Y).abs() < 1e-5,
            "bend axis made perpendicular"
        );
        assert!((q.length() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn distance_joint_limits_the_coupled_linear_dofs() {
        let joint = Joint {
            kind: JointKind::Distance { min: 1.0, max: 3.0 },
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        };
        let (data, _) = build_joint_data(&joint, None);
        assert!(
            data.coupled_axes
                .contains(rapier3d::dynamics::JointAxesMask::LIN_AXES)
        );
        let limits = data
            .limits(rapier3d::dynamics::JointAxis::LinX)
            .expect("linear limit set");
        assert!((limits.min - 1.0).abs() < 1e-6);
        assert!((limits.max - 3.0).abs() < 1e-6);
    }

    #[test]
    fn spherical_cone_limit_bounds_the_swing_axes_symmetrically() {
        use rapier3d::dynamics::JointAxis;
        let joint = Joint {
            kind: JointKind::Spherical {
                cone_limit: Some(0.5),
            },
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        };
        let (data, _) = build_joint_data(&joint, None);
        for axis in [JointAxis::AngX, JointAxis::AngZ] {
            let limits = data.limits(axis).expect("swing axis limited");
            assert!((limits.min + 0.5).abs() < 1e-6, "{axis:?} min {}", limits.min);
            assert!((limits.max - 0.5).abs() < 1e-6, "{axis:?} max {}", limits.max);
        }
        assert!(
            data.limits(JointAxis::AngY).is_none(),
            "the twist about Y stays free"
        );
    }

    #[test]
    fn joint_force_sums_locked_and_limit_impulses() {
        let mut pw = PhysicsWorld::default();
        let b1 = pw.bodies.insert(RigidBodyBuilder::dynamic().build());
        let b2 = pw.bodies.insert(RigidBodyBuilder::dynamic().build());
        let jh = pw.impulse_joints.insert(b1, b2, FixedJoint::new(), true);
        // Zero movement → zero impulse → zero force.
        let joint = pw.impulse_joints.get(jh).expect("joint exists");
        assert_eq!(joint_linear_force(joint, 1.0 / 60.0), 0.0);
    }

    /// Audit k28-physics-1: non-finite joint inputs (NaN anchors, motor fields, limit bounds,
    /// cone limit) must be dropped at the rapier seam — never flow into the solver and spread
    /// NaN through the joint's bodies — and each dropped input must be counted so the count
    /// threads up through `sync_joints` into `physics.non_finite_inputs`.
    #[test]
    fn non_finite_joint_inputs_are_dropped_and_counted() {
        let base = Joint {
            kind: JointKind::Fixed,
            connected: Entity::PLACEHOLDER,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::ZERO,
            break_force: 0.0,
        };
        let count = |joint: &Joint| build_joint_data(joint, None).1;

        // NaN anchors are clamped to the origin and counted (one each).
        let j = Joint {
            anchor: Vec3::new(f32::NAN, 0.0, 0.0),
            connected_anchor: Vec3::new(0.0, f32::NAN, 0.0),
            ..base.clone()
        };
        assert_eq!(count(&j), 2, "NaN anchors counted");

        // NaN revolute limits: the axis stays free and the pair counts once.
        let j = Joint {
            kind: JointKind::Revolute {
                axis: Vec3::X,
                limits: Some((f32::NAN, 1.0)),
                motor: None,
            },
            ..base.clone()
        };
        let (data, n) = build_joint_data(&j, None);
        assert_eq!(n, 1, "NaN revolute limit counted");
        assert!(data.limits(rapier3d::dynamics::JointAxis::AngX).is_none());

        // NaN prismatic limits: the axis stays free and the pair counts once.
        let j = Joint {
            kind: JointKind::Prismatic {
                axis: Vec3::X,
                limits: Some((0.0, f32::NAN)),
                motor: None,
            },
            ..base.clone()
        };
        let (data, n) = build_joint_data(&j, None);
        assert_eq!(n, 1, "NaN prismatic limit counted");
        assert!(data.limits(rapier3d::dynamics::JointAxis::LinX).is_none());

        // NaN motor: the motor is dropped and counted once.
        let j = Joint {
            kind: JointKind::Revolute {
                axis: Vec3::X,
                limits: None,
                motor: Some(JointMotorConfig {
                    target_position: 0.0,
                    target_velocity: 0.0,
                    stiffness: f32::NAN,
                    damping: 0.0,
                    max_force: 0.0,
                }),
            },
            ..base.clone()
        };
        assert_eq!(count(&j), 1, "NaN motor counted");

        // NaN cone limit: the swing stays free and it counts once.
        let j = Joint {
            kind: JointKind::Spherical {
                cone_limit: Some(f32::NAN),
            },
            ..base.clone()
        };
        let (data, n) = build_joint_data(&j, None);
        assert_eq!(n, 1, "NaN cone limit counted");
        assert!(data.limits(rapier3d::dynamics::JointAxis::AngX).is_none());
        assert!(data.limits(rapier3d::dynamics::JointAxis::AngZ).is_none());

        // NaN distance bounds: the rope limit is dropped and it counts once.
        let j = Joint {
            kind: JointKind::Distance {
                min: 1.0,
                max: f32::NAN,
            },
            ..base.clone()
        };
        let (data, n) = build_joint_data(&j, None);
        assert_eq!(n, 1, "NaN distance bound counted");
        assert!(data.limits(rapier3d::dynamics::JointAxis::LinX).is_none());

        // NaN swing-twist bounds: each dropped axis counts once.
        let j = Joint {
            kind: JointKind::SwingTwist {
                twist_axis: Vec3::X,
                bend_axis: Vec3::Y,
                bend: (-0.5, 0.5),
                side: (f32::NAN, 0.5),
                twist: (-0.5, f32::NAN),
                rest: None,
            },
            ..base.clone()
        };
        let (data, n) = build_joint_data(&j, None);
        assert_eq!(n, 2, "each NaN swing-twist bound counted");
        assert!(data.limits(rapier3d::dynamics::JointAxis::AngZ).is_none());
        assert!(data.limits(rapier3d::dynamics::JointAxis::AngX).is_none());

        // NaN swing-twist anchors are clamped in both joint frames, not only counted: frames
        // built from the raw anchors would carry the NaN into the solver.
        for (anchor, connected_anchor) in [
            (Vec3::new(f32::NAN, 0.0, 0.0), Vec3::new(0.0, -0.4, 0.0)),
            (Vec3::new(0.0, 0.4, 0.0), Vec3::new(0.0, f32::INFINITY, 0.0)),
        ] {
            let j = Joint {
                kind: JointKind::SwingTwist {
                    twist_axis: Vec3::X,
                    bend_axis: Vec3::Y,
                    bend: (-0.5, 0.5),
                    side: (-0.5, 0.5),
                    twist: (-0.5, 0.5),
                    rest: None,
                },
                anchor,
                connected_anchor,
                ..base.clone()
            };
            let (data, n) = build_joint_data(&j, Some(Quat::IDENTITY));
            assert_eq!(n, 1, "the non-finite swing-twist anchor counted");
            let (t1, r1) = crate::convert::from_rapier_pose(&data.local_frame1);
            let (t2, r2) = crate::convert::from_rapier_pose(&data.local_frame2);
            assert!(
                t1.is_finite() && t2.is_finite() && r1.is_finite() && r2.is_finite(),
                "{anchor:?} / {connected_anchor:?} -> frame 1 {t1:?}, frame 2 {t2:?}"
            );
            // The finite anchor is kept; the non-finite one sits at the origin.
            let expect = |a: Vec3| if a.is_finite() { a } else { Vec3::ZERO };
            assert_eq!(t1, expect(anchor));
            assert_eq!(t2, expect(connected_anchor));
        }
    }

    /// Regression: `sync_joints` rebuilt a weld's frame 2 from the raw
    /// `connected_anchor` after `build_joint_data` had clamped and counted it, so a NaN anchor
    /// reached the solver and spread NaN into both bodies.
    #[test]
    fn a_fixed_joint_with_a_non_finite_connected_anchor_stays_finite_in_rapier() {
        use crate::components::{Collider, RigidBody};
        use regia_app::{App, TimeUpdateStrategy};
        use regia_scene::Transform;

        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed).add_plugins(crate::PhysicsPlugin);
        let body = |app: &mut App, at: Vec3, rotation: Quat| {
            let mut transform = Transform::from_translation(at);
            transform.rotation = rotation;
            app.world_mut()
                .spawn((transform, RigidBody::dynamic(), Collider::default()))
                .id()
        };
        // A rotated connected body, so the weld takes the relative-rotation branch.
        let a = body(&mut app, Vec3::new(0.0, 5.0, 0.0), Quat::IDENTITY);
        let b = body(&mut app, Vec3::new(2.0, 5.0, 0.0), Quat::from_rotation_y(0.5));
        app.world_mut().entity_mut(a).insert(Joint {
            kind: JointKind::Fixed,
            connected: b,
            anchor: Vec3::ZERO,
            connected_anchor: Vec3::new(f32::NAN, 0.0, 0.0),
            break_force: 0.0,
        });
        for _ in 0..10 {
            app.update();
        }
        let physics = app.world().resource::<PhysicsWorld>();
        let handle = *physics.joint_handles.get(&a).expect("the weld exists in rapier");
        let joint = physics.impulse_joints.get(handle).expect("live joint");
        let (t2, r2) = crate::convert::from_rapier_pose(&joint.data.local_frame2);
        assert!(t2.is_finite() && r2.is_finite(), "frame 2 {t2:?} {r2:?}");
        assert_eq!(t2, Vec3::ZERO, "the NaN anchor is clamped to the origin");
        assert!(physics.non_finite_inputs >= 1, "the clamp is counted");
        for entity in [a, b] {
            let h = physics.body_handles[&entity];
            let (t, r) = crate::convert::from_rapier_pose(physics.bodies[h].position());
            assert!(t.is_finite() && r.is_finite(), "{entity:?} pose {t:?} {r:?}");
        }
    }
}
