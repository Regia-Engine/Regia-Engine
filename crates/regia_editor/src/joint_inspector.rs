// SPDX-License-Identifier: MPL-2.0
//! Inspector helper section for `regia_physics::Joint` components, providing live mechanical
//! summaries and authoring helpers for `Gear`, `RackAndPinion`, `Pulley` and `Path` joints.

use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_physics::{Joint, JointKind, PathControlPoint, PhysicsWorld, approx_path_length};

/// Computed mechanical summary of a [`Joint`], rendered in the Inspector and covered by unit tests.
#[derive(Debug, Clone, PartialEq)]
pub enum JointSummary {
    /// Gear speed and torque ratio summary.
    Gear {
        /// Gear ratio (`w_a = -ratio * w_b`).
        ratio: f32,
        /// Driven speed multiplier (`-1 / ratio`).
        driven_speed_factor: f32,
    },
    /// Rack-and-pinion travel-per-revolution summary.
    RackAndPinion {
        /// Ratio in rad/m.
        ratio: f32,
        /// Linear travel per full pinion revolution (meters).
        meters_per_rev: f32,
    },
    /// Pulley live rope length and mechanical advantage summary.
    Pulley {
        /// Effective mechanical advantage ratio.
        ratio: f32,
        /// Current measured `len_a + ratio * len_b`, when both poses exist.
        current_effective_length: Option<f32>,
        /// Minimum effective length (`< 0` = auto).
        min_length: f32,
        /// Maximum effective length (`< 0` = auto).
        max_length: f32,
    },
    /// Hermite path waypoint count, arc length and live fraction summary.
    Path {
        /// Control point count.
        point_count: usize,
        /// Whether the spline closes into a loop.
        looped: bool,
        /// Approximate spline arc length (meters).
        approx_length: f32,
        /// Live path fraction from [`PhysicsWorld`], when simulating.
        live_fraction: Option<f32>,
    },
    /// Other joint kinds use the generic reflected inspector alone.
    Standard,
}

fn entity_world_anchor(world: &World, entity: Entity, local_anchor: Vec3) -> Option<Vec3> {
    crate::joint_gizmo::pose(world, entity).map(|(position, rotation)| position + rotation * local_anchor)
}

/// Computes the mechanical [`JointSummary`] of `entity`'s [`Joint`] component.
#[must_use]
pub fn summarize_joint(world: &World, entity: Entity) -> Option<JointSummary> {
    let joint = world.get::<Joint>(entity)?;
    Some(match &joint.kind {
        JointKind::Gear { ratio, .. } => {
            let driven_speed_factor = if ratio.is_finite() && ratio.abs() > 1.0e-6 {
                -1.0 / *ratio
            } else {
                0.0
            };
            JointSummary::Gear {
                ratio: *ratio,
                driven_speed_factor,
            }
        }
        JointKind::RackAndPinion { ratio, .. } => {
            let meters_per_rev = if ratio.is_finite() && ratio.abs() > 1.0e-6 {
                std::f32::consts::TAU / ratio.abs()
            } else {
                0.0
            };
            JointSummary::RackAndPinion {
                ratio: *ratio,
                meters_per_rev,
            }
        }
        JointKind::Pulley {
            fixed_point_a,
            fixed_point_b,
            ratio,
            min_length,
            max_length,
        } => {
            let current = match (
                entity_world_anchor(world, entity, joint.anchor),
                entity_world_anchor(world, joint.connected, joint.connected_anchor),
            ) {
                (Some(pa), Some(pb)) => {
                    let la = (pa - *fixed_point_a).length();
                    let lb = (pb - *fixed_point_b).length();
                    Some(la + *ratio * lb)
                }
                _ => None,
            };
            JointSummary::Pulley {
                ratio: *ratio,
                current_effective_length: current,
                min_length: *min_length,
                max_length: *max_length,
            }
        }
        JointKind::Path { points, looped, .. } => {
            let approx_length = approx_path_length(points, *looped, 8);
            let live_fraction = world
                .get_resource::<PhysicsWorld>()
                .and_then(|pw| pw.path_joint_fraction(entity));
            JointSummary::Path {
                point_count: points.len(),
                looped: *looped,
                approx_length,
                live_fraction,
            }
        }
        _ => JointSummary::Standard,
    })
}

/// Computes `teeth_b / teeth_a` for a gear joint; returns `None` when either tooth count is zero.
#[must_use]
pub fn gear_ratio_from_teeth(teeth_a: u32, teeth_b: u32) -> Option<f32> {
    if teeth_a == 0 || teeth_b == 0 {
        return None;
    }
    Some(teeth_b as f32 / teeth_a as f32)
}

/// Appends one waypoint at the end of a `JointKind::Path` joint and returns the new point count.
pub fn append_path_waypoint(world: &mut World, entity: Entity) -> Option<usize> {
    let mut joint = world.get_mut::<Joint>(entity)?;
    let JointKind::Path { points, .. } = &mut joint.kind else {
        return None;
    };
    let next = match points.last().copied() {
        Some(last) => {
            let step = last.tangent.try_normalize().unwrap_or(Vec3::X);
            PathControlPoint {
                position: last.position + step,
                tangent: last.tangent,
                normal: last.normal,
            }
        }
        None => PathControlPoint::default(),
    };
    points.push(next);
    Some(points.len())
}

/// Recomputes smooth Catmull-Rom tangents across all control points of a `JointKind::Path` joint.
pub fn recompute_catmull_rom_tangents(world: &mut World, entity: Entity) -> bool {
    let Some(mut joint) = world.get_mut::<Joint>(entity) else {
        return false;
    };
    let JointKind::Path { points, looped, .. } = &mut joint.kind else {
        return false;
    };
    if points.len() < 2 {
        return false;
    }
    let positions: Vec<Vec3> = points.iter().map(|p| p.position).collect();
    let normals: Vec<Vec3> = points.iter().map(|p| p.normal).collect();
    let mut rebuilt = PathControlPoint::catmull_rom(&positions, Vec3::Y, *looped);
    for (pt, n) in rebuilt.iter_mut().zip(normals) {
        if n.is_finite() && n.length_squared() > 1.0e-6 {
            pt.normal = n.normalize();
        }
    }
    *points = rebuilt;
    true
}

/// Renders the custom Inspector mechanical summary and helpers below the reflected `Joint` fields.
pub fn joint_section(ui: &mut egui::Ui, world: &mut World, entity: Entity) {
    let Some(summary) = summarize_joint(world, entity) else {
        return;
    };
    match summary {
        JointSummary::Standard => {}
        JointSummary::Gear {
            ratio,
            driven_speed_factor,
        } => {
            ui.strong(tr!("ed-joint-inspector-gear-summary", "Gear summary"));
            ui.label(tr!(
                "ed-joint-inspector-gear-values",
                "Ratio: { $ratio }  |  Driven speed: { $speed }x  |  Torque: { $torque }x",
                ratio = format!("{ratio:.3}"),
                speed = format!("{driven_speed_factor:.3}"),
                torque = format!("{:.3}", ratio.abs()),
            ));
            ui.horizontal(|ui| {
                if ui.button("1:2").clicked()
                    && let Some(mut j) = world.get_mut::<Joint>(entity)
                    && let JointKind::Gear { ratio: r, .. } = &mut j.kind
                {
                    *r = 2.0;
                }
                if ui.button("1:3").clicked()
                    && let Some(mut j) = world.get_mut::<Joint>(entity)
                    && let JointKind::Gear { ratio: r, .. } = &mut j.kind
                {
                    *r = 3.0;
                }
                if ui.button(tr!("ed-joint-inspector-invert", "Invert")).clicked()
                    && let Some(mut j) = world.get_mut::<Joint>(entity)
                    && let JointKind::Gear { ratio: r, .. } = &mut j.kind
                {
                    *r = -*r;
                }
            });
        }
        JointSummary::RackAndPinion {
            ratio,
            meters_per_rev,
        } => {
            ui.strong(tr!("ed-joint-inspector-rack-summary", "Rack-and-pinion summary"));
            ui.label(tr!(
                "ed-joint-inspector-rack-values",
                "Ratio: { $ratio } rad/m  |  Travel per rev: { $travel } m",
                ratio = format!("{ratio:.3}"),
                travel = format!("{meters_per_rev:.3}"),
            ));
        }
        JointSummary::Pulley {
            ratio,
            current_effective_length,
            min_length,
            max_length,
        } => {
            ui.strong(tr!("ed-joint-inspector-pulley-summary", "Pulley summary"));
            let current_text = match current_effective_length {
                Some(len) => format!("{len:.3} m"),
                None => "n/a".to_owned(),
            };
            let max_text = if max_length < 0.0 {
                "auto".to_owned()
            } else {
                format!("{max_length:.3} m")
            };
            ui.label(tr!(
                "ed-joint-inspector-pulley-values",
                "Advantage: { $ratio }x  |  Effective length: { $current }  |  Range: [{ $min }, { $max }]",
                ratio = format!("{ratio:.2}"),
                current = current_text,
                min = format!("{min_length:.2}"),
                max = max_text,
            ));
            if let Some(len) = current_effective_length
                && ui
                    .button(tr!(
                        "ed-joint-inspector-match-max-length",
                        "Match current max length"
                    ))
                    .clicked()
                && let Some(mut j) = world.get_mut::<Joint>(entity)
                && let JointKind::Pulley {
                    max_length: max_l, ..
                } = &mut j.kind
            {
                *max_l = len;
            }
        }
        JointSummary::Path {
            point_count,
            looped,
            approx_length,
            live_fraction,
        } => {
            ui.strong(tr!("ed-joint-inspector-path-summary", "Path spline summary"));
            let frac_text = match live_fraction {
                Some(f) => format!("{f:.3}"),
                None => "idle".to_owned(),
            };
            let length = format!("{approx_length:.2}");
            ui.label(if looped {
                tr!(
                    "ed-joint-inspector-path-values-looped",
                    "Points: { $count } (looped)  |  Length: { $length } m  |  Fraction: { $fraction }",
                    count = point_count,
                    length = length,
                    fraction = frac_text,
                )
            } else {
                tr!(
                    "ed-joint-inspector-path-values-open",
                    "Points: { $count } (open)  |  Length: { $length } m  |  Fraction: { $fraction }",
                    count = point_count,
                    length = length,
                    fraction = frac_text,
                )
            });
            ui.horizontal(|ui| {
                if ui
                    .button(tr!("ed-joint-inspector-add-waypoint", "+ Add waypoint"))
                    .clicked()
                {
                    let _ = append_path_waypoint(world, entity);
                }
                if ui
                    .button(tr!("ed-joint-inspector-smooth-tangents", "Smooth tangents"))
                    .clicked()
                {
                    let _ = recompute_catmull_rom_tangents(world, entity);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_physics::{PathMotorMode, PathRotationMode};
    use regia_scene::prelude::Transform;

    #[test]
    fn summaries_and_helpers_cover_gear_rack_pulley_and_path() {
        let mut world = World::new();
        let connected = world
            .spawn(Transform::from_translation(Vec3::new(2.0, 4.0, 0.0)))
            .id();

        let gear = world
            .spawn((
                Transform::IDENTITY,
                Joint {
                    kind: JointKind::Gear {
                        axis_a: Vec3::Z,
                        axis_b: Vec3::Z,
                        ratio: 4.0,
                    },
                    connected,
                    ..Joint::default()
                },
            ))
            .id();
        assert_eq!(
            summarize_joint(&world, gear),
            Some(JointSummary::Gear {
                ratio: 4.0,
                driven_speed_factor: -0.25,
            })
        );
        assert_eq!(gear_ratio_from_teeth(10, 30), Some(3.0));
        assert_eq!(gear_ratio_from_teeth(0, 30), None);

        let rack = world
            .spawn((
                Transform::IDENTITY,
                Joint {
                    kind: JointKind::RackAndPinion {
                        hinge_axis: Vec3::Z,
                        slider_axis: Vec3::X,
                        ratio: std::f32::consts::TAU,
                    },
                    connected,
                    ..Joint::default()
                },
            ))
            .id();
        match summarize_joint(&world, rack) {
            Some(JointSummary::RackAndPinion { meters_per_rev, .. }) => {
                assert!((meters_per_rev - 1.0).abs() < 1.0e-5);
            }
            other => panic!("expected RackAndPinion summary, got {other:?}"),
        }

        let pulley = world
            .spawn((
                Transform::from_translation(Vec3::new(-2.0, 4.0, 0.0)),
                Joint {
                    kind: JointKind::Pulley {
                        fixed_point_a: Vec3::new(-2.0, 8.0, 0.0),
                        fixed_point_b: Vec3::new(2.0, 8.0, 0.0),
                        ratio: 2.0,
                        min_length: 0.0,
                        max_length: -1.0,
                    },
                    connected,
                    ..Joint::default()
                },
            ))
            .id();
        match summarize_joint(&world, pulley) {
            Some(JointSummary::Pulley {
                current_effective_length: Some(len),
                ..
            }) => {
                // len_a = 4, len_b = 4, ratio = 2 => 4 + 2*4 = 12
                assert!((len - 12.0).abs() < 1.0e-4, "len={len}");
            }
            other => panic!("expected Pulley summary, got {other:?}"),
        }

        let path = world
            .spawn((
                Transform::IDENTITY,
                Joint {
                    kind: JointKind::Path {
                        points: PathControlPoint::catmull_rom(
                            &[Vec3::ZERO, Vec3::new(3.0, 0.0, 0.0)],
                            Vec3::Y,
                            false,
                        ),
                        looped: false,
                        rotation_mode: PathRotationMode::ToPath,
                        motor_mode: PathMotorMode::Off,
                        motor_target: 0.0,
                        motor_stiffness: 0.0,
                        motor_damping: 0.0,
                        max_force: 0.0,
                        max_friction: 0.0,
                    },
                    connected,
                    ..Joint::default()
                },
            ))
            .id();
        match summarize_joint(&world, path) {
            Some(JointSummary::Path {
                point_count,
                approx_length,
                ..
            }) => {
                assert_eq!(point_count, 2);
                assert!((approx_length - 3.0).abs() < 0.05);
            }
            other => panic!("expected Path summary, got {other:?}"),
        }
        assert_eq!(append_path_waypoint(&mut world, path), Some(3));
        assert!(recompute_catmull_rom_tangents(&mut world, path));
    }
}
