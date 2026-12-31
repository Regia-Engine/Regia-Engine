// SPDX-License-Identifier: MPL-2.0
//! Viewport gizmos for physics joints (`JointKind::{Gear, RackAndPinion, Pulley, Path}` and
//! anchor links for selected joints).
//!
//! Geometry is built as world-space line segments (`Segment`) so both the live egui viewport and
//! headless captures paint identical overlays via [`crate::overlays::build_overlays_with_depth`].

use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_physics::{Joint, JointKind, closest_point_on_path, evaluate_path};
use regia_scene::prelude::{GlobalTransform, Transform};

use crate::audio_gizmo::Segment;

/// Gear wheel and mesh-link colour.
pub const GEAR_GIZMO: egui::Color32 = egui::Color32::from_rgb(100, 195, 255);
/// Rack-and-pinion gizmo colour.
pub const RACK_GIZMO: egui::Color32 = egui::Color32::from_rgb(255, 185, 75);
/// Pulley rope and sheave colour.
pub const PULLEY_GIZMO: egui::Color32 = egui::Color32::from_rgb(245, 210, 60);
/// Hermite path spline curve and control-point colour.
pub const PATH_GIZMO: egui::Color32 = egui::Color32::from_rgb(75, 235, 165);
/// Path normal/tangent tick and tether colour.
pub const PATH_FRAME_GIZMO: egui::Color32 = egui::Color32::from_rgb(180, 255, 220);
/// Anchor link colour for standard joints.
pub const JOINT_LINK_GIZMO: egui::Color32 = egui::Color32::from_rgb(140, 185, 240);

/// Segments per gear/pinion/sheave circle.
const CIRCLE_STEPS: usize = 24;
/// Curve samples per Hermite segment.
const PATH_SUBDIVS: usize = 12;

/// World position and rotation of `entity`. An identity [`GlobalTransform`] beside a [`Transform`] that is
/// not the identity has not been propagated yet, so the local transform is used then.
pub(crate) fn pose(world: &World, entity: Entity) -> Option<(Vec3, Quat)> {
    let local = world.get::<Transform>(entity);
    match world.get::<GlobalTransform>(entity) {
        Some(global)
            if *global != GlobalTransform::IDENTITY || local.is_none_or(|l| *l == Transform::IDENTITY) =>
        {
            let (_, rotation, translation) = global.0.to_scale_rotation_translation();
            Some((translation, rotation.normalize()))
        }
        _ => local.map(|l| (l.translation, l.rotation)),
    }
}

fn orthonormal_plane(axis: Vec3) -> (Vec3, Vec3, Vec3) {
    let a = axis.try_normalize().unwrap_or(Vec3::X);
    let u = a.any_orthonormal_vector();
    let v = a.cross(u).normalize();
    (a, u, v)
}

fn push_circle(
    out: &mut Vec<Segment>,
    center: Vec3,
    axis: Vec3,
    radius: f32,
    teeth: usize,
    color: egui::Color32,
) {
    let (a, u, v) = orthonormal_plane(axis);
    let pt = |i: usize| {
        let ang = std::f32::consts::TAU * i as f32 / CIRCLE_STEPS as f32;
        center + (u * ang.cos() + v * ang.sin()) * radius
    };
    for i in 0..CIRCLE_STEPS {
        out.push((pt(i), pt(i + 1), color));
    }
    if teeth > 0 {
        let tooth_len = (radius * 0.22).clamp(0.03, 0.12);
        for i in 0..teeth {
            let ang = std::f32::consts::TAU * i as f32 / teeth as f32;
            let radial = u * ang.cos() + v * ang.sin();
            out.push((
                center + radial * radius,
                center + radial * (radius + tooth_len),
                color,
            ));
        }
    }
    // Axis arrow line through center.
    let half_axis = (radius * 1.1).clamp(0.2, 0.6);
    out.push((center - a * half_axis, center + a * half_axis, color));
}

fn push_cross(out: &mut Vec<Segment>, center: Vec3, half: f32, color: egui::Color32) {
    for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
        out.push((center - axis * half, center + axis * half, color));
    }
}

/// World-space gizmo line segments for every [`Joint`] in `world` that is either selected (on
/// itself or its connected body) or drawn globally when `show_all` is true.
#[must_use]
pub fn joint_gizmo_segments(world: &World, selected: &[Entity], show_all: bool) -> Vec<Segment> {
    let mut out = Vec::new();
    let joints: Vec<(Entity, Joint)> = world
        .try_query::<(Entity, &Joint)>()
        .map(|mut q| q.iter(world).map(|(e, j)| (e, j.clone())).collect())
        .unwrap_or_default();

    for (entity, joint) in joints {
        let is_selected = selected.contains(&entity) || selected.contains(&joint.connected);
        if !show_all && !is_selected {
            continue;
        }
        let Some((pos_a, rot_a)) = pose(world, entity) else {
            continue;
        };
        let anchor_a = pos_a + rot_a * joint.anchor;
        let connected_pose = pose(world, joint.connected);
        let anchor_b = connected_pose.map(|(pb, rb)| pb + rb * joint.connected_anchor);

        match &joint.kind {
            JointKind::Gear {
                axis_a,
                axis_b,
                ratio,
            } => {
                let wa = (rot_a * *axis_a).try_normalize().unwrap_or(Vec3::X);
                let r_scale = if ratio.is_finite() && ratio.abs() > 1.0e-4 {
                    ratio.abs()
                } else {
                    1.0
                };
                let r_a = 0.35;
                let r_b = (r_a * r_scale).clamp(0.14, 1.25);
                push_circle(&mut out, anchor_a, wa, r_a, 8, GEAR_GIZMO);
                if let (Some((_, rot_b)), Some(ab)) = (connected_pose, anchor_b) {
                    let wb = (rot_b * *axis_b).try_normalize().unwrap_or(Vec3::X);
                    push_circle(&mut out, ab, wb, r_b, 8, GEAR_GIZMO);
                    out.push((anchor_a, ab, GEAR_GIZMO));
                }
            }
            JointKind::RackAndPinion {
                hinge_axis,
                slider_axis,
                ratio,
            } => {
                let wa = (rot_a * *hinge_axis).try_normalize().unwrap_or(Vec3::X);
                let pinion_r = if ratio.is_finite() && ratio.abs() > 1.0e-4 {
                    (1.0 / ratio.abs()).clamp(0.15, 0.85)
                } else {
                    0.35
                };
                push_circle(&mut out, anchor_a, wa, pinion_r, 8, RACK_GIZMO);
                if let (Some((_, rot_b)), Some(ab)) = (connected_pose, anchor_b) {
                    let wb = (rot_b * *slider_axis).try_normalize().unwrap_or(Vec3::X);
                    let (_, perp, _) = orthonormal_plane(wb);
                    let half_rail = 0.85;
                    out.push((ab - wb * half_rail, ab + wb * half_rail, RACK_GIZMO));
                    for i in -2..=2 {
                        let p = ab + wb * (i as f32 * 0.3);
                        out.push((p, p + perp * 0.14, RACK_GIZMO));
                    }
                    out.push((anchor_a, ab, RACK_GIZMO));
                }
            }
            JointKind::Pulley {
                fixed_point_a,
                fixed_point_b,
                ..
            } => {
                if fixed_point_a.is_finite() && fixed_point_b.is_finite() {
                    out.push((anchor_a, *fixed_point_a, PULLEY_GIZMO));
                    out.push((*fixed_point_a, *fixed_point_b, PULLEY_GIZMO));
                    push_cross(&mut out, *fixed_point_a, 0.18, PULLEY_GIZMO);
                    push_cross(&mut out, *fixed_point_b, 0.18, PULLEY_GIZMO);
                    push_cross(&mut out, anchor_a, 0.10, PULLEY_GIZMO);
                    if let Some(ab) = anchor_b {
                        out.push((*fixed_point_b, ab, PULLEY_GIZMO));
                        push_cross(&mut out, ab, 0.10, PULLEY_GIZMO);
                    }
                }
            }
            JointKind::Path { points, looped, .. } => {
                let segs = if points.len() < 2 {
                    0
                } else if *looped {
                    points.len()
                } else {
                    points.len() - 1
                };
                if segs > 0 {
                    let total_steps = segs * PATH_SUBDIVS;
                    let mut prev = None;
                    for i in 0..=total_steps {
                        let t = i as f32 / PATH_SUBDIVS as f32;
                        if let Some(s) = evaluate_path(points, *looped, t) {
                            let wp = anchor_a + rot_a * s.position;
                            if let Some(p) = prev {
                                out.push((p, wp, PATH_GIZMO));
                            }
                            prev = Some(wp);
                        }
                    }
                    // Control point markers and tangent/normal ticks.
                    for pt in points {
                        if !pt.position.is_finite() {
                            continue;
                        }
                        let wp = anchor_a + rot_a * pt.position;
                        push_cross(&mut out, wp, 0.10, PATH_GIZMO);
                        if let Some(n) = (rot_a * pt.normal).try_normalize() {
                            out.push((wp, wp + n * 0.25, PATH_FRAME_GIZMO));
                        }
                    }
                    if let Some(ab) = anchor_b {
                        let local_b = rot_a.inverse() * (ab - anchor_a);
                        if let Some((_, closest_local)) =
                            closest_point_on_path(points, *looped, local_b, -1.0)
                        {
                            let closest_world = anchor_a + rot_a * closest_local;
                            out.push((ab, closest_world, PATH_FRAME_GIZMO));
                            push_cross(&mut out, closest_world, 0.12, PATH_FRAME_GIZMO);
                        }
                    }
                }
            }
            _ => {
                if let Some(ab) = anchor_b {
                    out.push((anchor_a, ab, JOINT_LINK_GIZMO));
                    push_cross(&mut out, anchor_a, 0.08, JOINT_LINK_GIZMO);
                    push_cross(&mut out, ab, 0.08, JOINT_LINK_GIZMO);
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_physics::{PathControlPoint, PathMotorMode, PathRotationMode};

    fn count_color(segs: &[Segment], color: egui::Color32) -> usize {
        segs.iter().filter(|(_, _, c)| *c == color).count()
    }

    #[test]
    fn gear_rack_pulley_and_path_joints_emit_finite_gizmo_segments() {
        let mut world = World::new();
        let b = world
            .spawn(Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)))
            .id();

        let gear = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
                Joint {
                    kind: JointKind::Gear {
                        axis_a: Vec3::Z,
                        axis_b: Vec3::Z,
                        ratio: 2.0,
                    },
                    connected: b,
                    anchor: Vec3::ZERO,
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
            ))
            .id();
        let rack = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
                Joint {
                    kind: JointKind::RackAndPinion {
                        hinge_axis: Vec3::Z,
                        slider_axis: Vec3::X,
                        ratio: 1.5,
                    },
                    connected: b,
                    anchor: Vec3::ZERO,
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
            ))
            .id();
        let pulley = world
            .spawn((
                Transform::from_translation(Vec3::new(-2.0, 2.0, 0.0)),
                Joint {
                    kind: JointKind::Pulley {
                        fixed_point_a: Vec3::new(-2.0, 6.0, 0.0),
                        fixed_point_b: Vec3::new(2.0, 6.0, 0.0),
                        ratio: 2.0,
                        min_length: 0.0,
                        max_length: -1.0,
                    },
                    connected: b,
                    anchor: Vec3::ZERO,
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
            ))
            .id();
        let path = world
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.0, 4.0)),
                Joint {
                    kind: JointKind::Path {
                        points: PathControlPoint::catmull_rom(
                            &[Vec3::ZERO, Vec3::new(2.0, 1.0, 0.0), Vec3::new(4.0, 0.0, 2.0)],
                            Vec3::Y,
                            false,
                        ),
                        looped: false,
                        rotation_mode: PathRotationMode::ToPath,
                        motor_mode: PathMotorMode::Velocity,
                        motor_target: 2.0,
                        motor_stiffness: 4.0,
                        motor_damping: 1.0,
                        max_force: 100.0,
                        max_friction: 0.0,
                    },
                    connected: b,
                    anchor: Vec3::ZERO,
                    connected_anchor: Vec3::ZERO,
                    break_force: 0.0,
                },
            ))
            .id();

        assert!(
            joint_gizmo_segments(&world, &[], false).is_empty(),
            "unselected joints stay hidden when show_all is false"
        );

        let all = joint_gizmo_segments(&world, &[], true);
        assert!(count_color(&all, GEAR_GIZMO) > 40, "gear gizmo drawn");
        assert!(count_color(&all, RACK_GIZMO) > 30, "rack gizmo drawn");
        assert!(count_color(&all, PULLEY_GIZMO) >= 15, "pulley gizmo drawn");
        assert!(count_color(&all, PATH_GIZMO) >= 24, "path spline drawn");
        assert!(
            all.iter().all(|(a, b, _)| a.is_finite() && b.is_finite()),
            "all gizmo endpoints must be finite"
        );

        // Selecting a single joint entity shows only that joint.
        let gear_only = joint_gizmo_segments(&world, &[gear], false);
        assert!(count_color(&gear_only, GEAR_GIZMO) > 0);
        assert_eq!(count_color(&gear_only, PULLEY_GIZMO), 0);

        let _ = (rack, pulley, path);
    }
}
