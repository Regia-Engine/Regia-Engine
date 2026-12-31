// SPDX-License-Identifier: MPL-2.0
//! Physics debug draw of contacts, joints, centers of mass and aerodynamic shapes (spec 15 § 3, ADR-2424,
//! ADR-16987).
//!
//! [`PhysicsDebugDraw`] is a resource with a switch and a set of [`PhysicsDebugKinds`]. While it is
//! `on`, [`collect_physics_debug`] (a `PostUpdate` system, read-only on the rapier world) rebuilds a
//! list of [`PhysicsDebugLine`]s each frame. While it is off the system does not run at all, so the
//! feature costs one resource lookup in the run condition and nothing else
//! ([`PhysicsDebugStats::collections`] stays 0, which the tests count). `regia_framework`'s
//! `physics_debug_gizmos` draws the lines through the gizmo buffer, because the physics crate does not
//! know the renderer (`docs/02-architecture.md` § 1). Collider outlines are the separate
//! `PhysicsGizmos` overlay.
//!
//! Provenance: reads rapier3d's public contact manifolds, joint anchors and center of mass
//! (Apache-2.0); the drawing is original.

use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use tracing::debug_span;

use crate::aero::AircraftController;
use crate::aero::shell::AeroShell;
use crate::aero::shell_body::{AeroShellState, ShellReport};
use crate::components::BodyHandle;
use crate::world::PhysicsWorld;

/// Line color of a contact normal (linear RGB).
pub const CONTACT_COLOR: [f32; 3] = [1.0, 0.25, 0.1];
/// Line color of a joint (body to anchor and the gap between the two anchors).
pub const JOINT_COLOR: [f32; 3] = [0.2, 0.6, 1.0];
/// Line color of pulley ropes and sheaves.
pub const PULLEY_COLOR: [f32; 3] = [0.95, 0.75, 0.15];
/// Line color of Hermite path splines.
pub const PATH_COLOR: [f32; 3] = [0.25, 0.95, 0.65];
/// Line color of a center-of-mass cross.
pub const COM_COLOR: [f32; 3] = [1.0, 0.9, 0.2];
/// Line color of an aerodynamic patch without a load: its normal.
pub const AERO_PATCH_COLOR: [f32; 3] = [0.35, 0.75, 0.75];
/// Line color of the force on an aerodynamic patch.
pub const AERO_FORCE_COLOR: [f32; 3] = [0.2, 1.0, 0.4];
/// Line color of the outline of a thin section.
pub const AERO_SECTION_COLOR: [f32; 3] = [0.7, 0.5, 1.0];
/// Line color of the center-of-lift cross.
pub const LIFT_COLOR: [f32; 3] = [0.1, 0.9, 1.0];

/// Length of a drawn patch normal and of the largest patch force of a body, meters.
pub const AERO_LINE_LENGTH: f32 = 0.5;
/// Length of a drawn contact normal, meters.
pub const CONTACT_NORMAL_LENGTH: f32 = 0.25;
/// Half-length of each arm of a center-of-mass cross, meters.
pub const COM_CROSS_HALF: f32 = 0.08;
/// Most lines one frame collects; the rest are counted in [`PhysicsDebugStats::dropped`].
pub const MAX_DEBUG_LINES: usize = 50_000;

/// What the physics debug draw shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicsDebugKinds {
    /// Contact points with their normals.
    pub contacts: bool,
    /// Joints: body to anchor on both sides, and the gap between the anchors.
    pub joints: bool,
    /// Centers of mass of dynamic bodies.
    pub centers_of_mass: bool,
    /// Aerodynamic shapes: patches with their forces, thin sections, the center of lift and the center
    /// of mass.
    pub aero: bool,
}

impl Default for PhysicsDebugKinds {
    /// Everything on.
    fn default() -> Self {
        Self::ALL
    }
}

impl PhysicsDebugKinds {
    /// Every kind.
    pub const ALL: Self = Self {
        contacts: true,
        joints: true,
        centers_of_mass: true,
        aero: true,
    };

    /// No kind.
    pub const NONE: Self = Self {
        contacts: false,
        joints: false,
        centers_of_mass: false,
        aero: false,
    };

    /// Parses a kind name: `contacts`, `joints`, `com` (alias `centers_of_mass`) or `aero`; sets it on
    /// `self`. Returns false for an unknown name.
    pub fn enable(&mut self, name: &str) -> bool {
        match name {
            "contacts" => self.contacts = true,
            "joints" => self.joints = true,
            "com" | "centers_of_mass" => self.centers_of_mass = true,
            "aero" => self.aero = true,
            _ => return false,
        }
        true
    }

    /// The enabled kinds' names, in a fixed order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.contacts {
            out.push("contacts");
        }
        if self.joints {
            out.push("joints");
        }
        if self.centers_of_mass {
            out.push("com");
        }
        if self.aero {
            out.push("aero");
        }
        out
    }
}

/// One debug line segment in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhysicsDebugLine {
    /// Start.
    pub from: Vec3,
    /// End.
    pub to: Vec3,
    /// Linear RGB.
    pub color: [f32; 3],
}

/// Counters of the debug draw (tests and the agent read these).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhysicsDebugStats {
    /// Times the collection ran. Stays 0 while the draw is off.
    pub collections: u64,
    /// Lines collected over all runs.
    pub lines_emitted: u64,
    /// Lines left out because a frame hit [`MAX_DEBUG_LINES`].
    pub dropped: u64,
}

/// The physics debug draw switch and its last collected lines.
#[derive(Resource, Debug, Default, Clone)]
pub struct PhysicsDebugDraw {
    on: bool,
    kinds: PhysicsDebugKinds,
    lines: Vec<PhysicsDebugLine>,
    stats: PhysicsDebugStats,
}

impl PhysicsDebugDraw {
    /// Turns the draw on or off; turning it off drops the collected lines.
    pub fn set_on(&mut self, on: bool) {
        self.on = on;
        if !on {
            self.lines.clear();
        }
    }

    /// Whether the draw is on.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Chooses what is drawn.
    pub fn set_kinds(&mut self, kinds: PhysicsDebugKinds) {
        self.kinds = kinds;
    }

    /// What is drawn.
    #[must_use]
    pub fn kinds(&self) -> PhysicsDebugKinds {
        self.kinds
    }

    /// The lines of the last collection.
    #[must_use]
    pub fn lines(&self) -> &[PhysicsDebugLine] {
        &self.lines
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> PhysicsDebugStats {
        self.stats
    }
}

/// Run condition: the debug draw is on.
#[must_use]
pub fn physics_debug_on(draw: Option<Res<PhysicsDebugDraw>>) -> bool {
    draw.is_some_and(|d| d.on)
}

/// Pushes `line` unless the frame is full.
fn push(lines: &mut Vec<PhysicsDebugLine>, dropped: &mut u64, from: Vec3, to: Vec3, color: [f32; 3]) {
    if lines.len() >= MAX_DEBUG_LINES {
        *dropped += 1;
    } else {
        lines.push(PhysicsDebugLine { from, to, color });
    }
}

/// Collects the lines of `kinds` for `world` into `lines` (cleared first); returns how many were
/// dropped at the cap. Pure over the rapier world: nothing is stepped or written.
pub fn collect_lines(
    world: &PhysicsWorld,
    kinds: PhysicsDebugKinds,
    lines: &mut Vec<PhysicsDebugLine>,
) -> u64 {
    lines.clear();
    let mut dropped = 0;
    let to_vec = crate::convert::from_rapier_vec3;
    if kinds.contacts {
        let v2 = world.backend.v2.read();
        for pair in world.contact_pair_views() {
            let Some((t, r)) = v2.collider_world_pose_own(world, pair.collider1) else {
                continue;
            };
            for manifold in &pair.manifolds {
                let normal = manifold.normal;
                for point in &manifold.points {
                    if point.dist > 0.0 {
                        continue; // predicted, not touching
                    }
                    let at = t + r * point.local_p1;
                    push(
                        lines,
                        &mut dropped,
                        at,
                        at + normal * CONTACT_NORMAL_LENGTH,
                        CONTACT_COLOR,
                    );
                }
            }
        }
    }
    if kinds.joints {
        let v2 = world.backend.v2.read();
        for (handle, joint) in world.impulse_joints.iter() {
            let (Some((ta, ra)), Some((tb, rb))) =
                (v2.body_pose_own(joint.body1()), v2.body_pose_own(joint.body2()))
            else {
                continue;
            };
            let anchor_a = ta + quat_rotate(ra, to_vec(joint.data.local_anchor1()));
            let anchor_b = tb + quat_rotate(rb, to_vec(joint.data.local_anchor2()));
            if let Some(ext) = world.extended_joints.get(&handle) {
                match ext {
                    crate::backend::ExtendedJointSpec::Gear { axis_a, axis_b, .. } => {
                        let wa = quat_rotate(ra, *axis_a);
                        let wb = quat_rotate(rb, *axis_b);
                        push(
                            lines,
                            &mut dropped,
                            anchor_a - wa * 0.4,
                            anchor_a + wa * 0.4,
                            JOINT_COLOR,
                        );
                        push(
                            lines,
                            &mut dropped,
                            anchor_b - wb * 0.4,
                            anchor_b + wb * 0.4,
                            JOINT_COLOR,
                        );
                        push(lines, &mut dropped, anchor_a, anchor_b, JOINT_COLOR);
                    }
                    crate::backend::ExtendedJointSpec::RackAndPinion {
                        hinge_axis,
                        slider_axis,
                        ..
                    } => {
                        let wa = quat_rotate(ra, *hinge_axis);
                        let wb = quat_rotate(rb, *slider_axis);
                        push(
                            lines,
                            &mut dropped,
                            anchor_a - wa * 0.4,
                            anchor_a + wa * 0.4,
                            JOINT_COLOR,
                        );
                        push(
                            lines,
                            &mut dropped,
                            anchor_b - wb * 0.8,
                            anchor_b + wb * 0.8,
                            JOINT_COLOR,
                        );
                        push(lines, &mut dropped, anchor_a, anchor_b, JOINT_COLOR);
                    }
                    crate::backend::ExtendedJointSpec::Pulley {
                        fixed_point_a,
                        fixed_point_b,
                        ..
                    } => {
                        push(lines, &mut dropped, anchor_a, *fixed_point_a, PULLEY_COLOR);
                        push(lines, &mut dropped, *fixed_point_a, *fixed_point_b, PULLEY_COLOR);
                        push(lines, &mut dropped, *fixed_point_b, anchor_b, PULLEY_COLOR);
                    }
                    crate::backend::ExtendedJointSpec::Path { points, looped, .. } => {
                        let core_pts: Vec<regia_phys_core::joint::PathPoint> = points
                            .iter()
                            .map(|pt| regia_phys_core::joint::PathPoint {
                                position: regia_phys_core::Vec3::new(
                                    pt.position.x,
                                    pt.position.y,
                                    pt.position.z,
                                ),
                                tangent: regia_phys_core::Vec3::new(pt.tangent.x, pt.tangent.y, pt.tangent.z),
                                normal: regia_phys_core::Vec3::new(pt.normal.x, pt.normal.y, pt.normal.z),
                            })
                            .collect();
                        if let Ok(path) = regia_phys_core::joint::HermitePath::new(core_pts, *looped) {
                            let segs = path.segment_count();
                            let steps_per_seg = 8usize;
                            let mut prev = None;
                            for i in 0..=(segs * steps_per_seg) {
                                let t = i as f32 / steps_per_seg as f32;
                                let s = path.evaluate(t);
                                let wp = anchor_a
                                    + quat_rotate(ra, Vec3::new(s.position.x, s.position.y, s.position.z));
                                if let Some(p) = prev {
                                    push(lines, &mut dropped, p, wp, PATH_COLOR);
                                }
                                prev = Some(wp);
                            }
                        }
                        push(lines, &mut dropped, tb, anchor_b, PATH_COLOR);
                    }
                }
            } else {
                push(lines, &mut dropped, ta, anchor_a, JOINT_COLOR);
                push(lines, &mut dropped, tb, anchor_b, JOINT_COLOR);
                push(lines, &mut dropped, anchor_a, anchor_b, JOINT_COLOR);
            }
        }
    }
    if kinds.centers_of_mass {
        {
            let mut coms = Vec::new();
            world.backend.v2.read().dynamic_body_coms(&mut coms);
            for c in coms {
                push_cross(lines, &mut dropped, c, COM_CROSS_HALF, COM_COLOR);
            }
        }
    }
    dropped
}

/// Pushes a cross of three axis-aligned arms.
fn push_cross(lines: &mut Vec<PhysicsDebugLine>, dropped: &mut u64, at: Vec3, half: f32, color: [f32; 3]) {
    for axis in Vec3::AXES {
        push(lines, dropped, at - axis * half, at + axis * half, color);
    }
}

/// Adds the lines of one aerodynamic shape: per patch its force, or its normal without a load; the outline
/// of each thin section; a cross at the center of lift and one at the center of mass, twice the size of the
/// other center-of-mass crosses. Forces are scaled so that the largest is [`AERO_LINE_LENGTH`] long. `pose`
/// is the body's, `center_of_mass` in its frame. Returns how many lines were dropped at the cap.
pub fn collect_shell_lines(
    shell: &AeroShell,
    report: Option<&ShellReport>,
    pose: (Vec3, Quat),
    center_of_mass: Vec3,
    lines: &mut Vec<PhysicsDebugLine>,
) -> u64 {
    let mut dropped = 0;
    let place = |point: Vec3| pose.0 + quat_rotate(pose.1, point);
    let forces = report.map_or(&[][..], |report| &report.patch_forces);
    let largest = forces.iter().map(|force| force.length()).fold(0.0, f32::max);
    for (index, patch) in shell.patches().iter().enumerate() {
        let force = forces.get(index).copied().unwrap_or_default();
        let (line, color) = if largest > 0.0 && force != Vec3::ZERO {
            (force * (AERO_LINE_LENGTH / largest), AERO_FORCE_COLOR)
        } else {
            (patch.normal * (0.25 * AERO_LINE_LENGTH), AERO_PATCH_COLOR)
        };
        push(
            lines,
            &mut dropped,
            place(patch.center),
            place(patch.center + line),
            color,
        );
    }
    for section in shell.sections() {
        let corners = section.corners().map(place);
        for (index, from) in corners.iter().enumerate() {
            push(
                lines,
                &mut dropped,
                *from,
                corners[(index + 1) % 4],
                AERO_SECTION_COLOR,
            );
        }
    }
    if let Some(at) = report.and_then(|report| report.center_of_lift) {
        push_cross(lines, &mut dropped, place(at), 2.0 * COM_CROSS_HALF, LIFT_COLOR);
    }
    push_cross(
        lines,
        &mut dropped,
        place(center_of_mass),
        2.0 * COM_CROSS_HALF,
        COM_COLOR,
    );
    dropped
}

/// Rebuilds [`PhysicsDebugDraw`]'s lines (`PostUpdate`). Returns before any write when the draw
/// resource is absent or off (`physics_debug_on`). The check is in the body so `PostUpdate` is
/// not gated by a run condition.
pub fn collect_physics_debug(
    world: Res<PhysicsWorld>,
    draw: Option<ResMut<PhysicsDebugDraw>>,
    aircraft: Query<&AircraftController>,
    shells: Query<(&BodyHandle, &AeroShellState), Without<AircraftController>>,
) {
    let Some(mut draw) = draw else {
        return;
    };
    if !draw.on {
        return;
    }
    let _span = debug_span!(target: "regia_physics", "physics_debug_collect").entered();
    let draw = &mut *draw;
    let mut dropped = collect_lines(&world, draw.kinds, &mut draw.lines);
    if draw.kinds.aero {
        for AircraftController { aircraft, .. } in &aircraft {
            if let Some(model) = aircraft.shell()
                && let Some(pose) = world.body_pose(aircraft.chassis())
            {
                let report = aircraft.shell_report();
                let com = aircraft.config().center_of_mass;
                dropped += collect_shell_lines(model.shell(), report.as_ref(), pose, com, &mut draw.lines);
            }
        }
        for (body, state) in &shells {
            if let Some(model) = state.model()
                && let Some(air) = state.air()
                && let Some(pose) = world.body_pose(*body)
            {
                let report = state.report();
                let com = air.center_of_mass;
                dropped += collect_shell_lines(model.shell(), report.as_ref(), pose, com, &mut draw.lines);
            }
        }
    }
    draw.stats.collections += 1;
    draw.stats.lines_emitted += draw.lines.len() as u64;
    draw.stats.dropped += dropped;
}
