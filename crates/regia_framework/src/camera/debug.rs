// SPDX-License-Identifier: MPL-2.0
//! The `camera_rig` gizmo overlay (`docs/specs/35-camera-framework.md` § 9): each active rig's
//! pose frustum tinted by weight, the boom line from the pivot to the camera, the collision probe
//! (red when blocked), the aim point, each `Frame` node's dead and soft zones (ADR-7235), and one
//! marker per layer stacked above the camera.
//!
//! Off by default; `debug.set_gizmos { "group": "camera_rig", "enabled": true }` turns it on. The
//! group's system does not run while it is disabled.

use regia_app::prelude::*;
use regia_core::math::{Color, Isometry, Quat, Vec3};
use regia_render::gizmos::{CameraRigGizmos, GizmoBuffer, GizmoConfigGroup, Gizmos, gizmo_group_enabled};

use super::driver::CameraDriver;
use super::nodes::{FrameReport, FrameZone};
use super::runtime::{LayerInfo, RigInfo};

/// A rig at full weight.
pub const RIG_COLOR: Color = Color::rgb(0.2, 0.85, 1.0);
/// A rig at zero weight.
pub const RIG_FADED_COLOR: Color = Color::rgb(0.25, 0.28, 0.3);
/// The boom line.
pub const BOOM_COLOR: Color = Color::rgb(1.0, 0.85, 0.2);
/// A collision probe that reached the full distance.
pub const PROBE_FREE_COLOR: Color = Color::rgb(0.3, 1.0, 0.4);
/// A collision probe that was blocked.
pub const PROBE_BLOCKED_COLOR: Color = Color::rgb(1.0, 0.2, 0.15);
/// The aim point.
pub const AIM_COLOR: Color = Color::rgb(1.0, 0.4, 0.9);
/// Layer markers.
pub const LAYER_COLOR: Color = Color::rgb(0.9, 0.9, 0.3);
/// A `Frame` node's dead zone outline.
pub const DEAD_ZONE_COLOR: Color = Color::rgb(0.35, 0.9, 0.55);
/// A `Frame` node's soft zone outline.
pub const SOFT_ZONE_COLOR: Color = Color::rgb(1.0, 0.65, 0.2);
/// The line to a framed target past the soft zone.
pub const FRAME_OUTSIDE_COLOR: Color = Color::rgb(1.0, 0.25, 0.25);

/// Width over height assumed for the drawn frustum.
const ASPECT: f32 = 16.0 / 9.0;
/// Depth of the drawn frustum (metres).
const FRUSTUM_DEPTH: f32 = 1.0;

/// Draws the overlay for every driver.
#[derive(Default)]
pub struct CameraDebugPlugin;

impl Plugin for CameraDebugPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            PostUpdate,
            draw_camera_rigs
                .run_if(gizmo_group_enabled::<CameraRigGizmos>)
                .after(super::CameraSet::Director),
        );
    }
}

fn tint(weight: f32) -> Color {
    let t = weight.clamp(0.0, 1.0);
    let mix = |a: f32, b: f32| a + (b - a) * t;
    Color::rgb(
        mix(RIG_FADED_COLOR.r, RIG_COLOR.r),
        mix(RIG_FADED_COLOR.g, RIG_COLOR.g),
        mix(RIG_FADED_COLOR.b, RIG_COLOR.b),
    )
}

#[tracing::instrument(skip_all, target = "regia_framework", name = "camera_rig_gizmos")]
fn draw_camera_rigs(drivers: Query<&CameraDriver>, mut gizmos: Gizmos<CameraRigGizmos>) {
    for driver in &drivers {
        let Some(core) = driver.core() else {
            continue;
        };
        let rigs = core.rig_infos();
        for rig in &rigs {
            draw_rig(&mut gizmos, rig);
        }
        if let Some(base) = core.pose() {
            draw_layers(&mut gizmos, base.position, &core.layer_infos());
        }
    }
}

/// Draws one rig: frustum, boom line, probe, aim point.
pub fn draw_rig<G: GizmoConfigGroup>(gizmos: &mut GizmoBuffer<G>, rig: &RigInfo) {
    let pose = &rig.pose;
    let color = tint(rig.weight);
    let half_h = (pose.fov_deg.to_radians() * 0.5).tan() * FRUSTUM_DEPTH;
    let half_w = half_h * ASPECT;
    let rotation = pose.rotation();
    let corner =
        |x: f32, y: f32| pose.position + rotation * Vec3::new(x * half_w, y * half_h, -FRUSTUM_DEPTH);
    let corners = [
        corner(-1.0, -1.0),
        corner(1.0, -1.0),
        corner(1.0, 1.0),
        corner(-1.0, 1.0),
    ];
    for (i, c) in corners.iter().enumerate() {
        gizmos.line(pose.position, *c, color);
        gizmos.line(*c, corners[(i + 1) % 4], color);
    }
    if let Some(pivot) = rig.pivot {
        gizmos.line(pivot, pose.position, BOOM_COLOR);
    }
    if let Some(probe) = rig.probe {
        let color = if probe.blocked {
            PROBE_BLOCKED_COLOR
        } else {
            PROBE_FREE_COLOR
        };
        gizmos.sphere(
            Isometry::new(Quat::IDENTITY, probe.placed),
            probe.radius.max(0.02),
            color,
        );
        if probe.blocked {
            gizmos.line(probe.placed, probe.wanted, PROBE_BLOCKED_COLOR);
        }
    }
    if let Some(aim) = pose.aim {
        gizmos.sphere(Isometry::new(Quat::IDENTITY, aim), 0.1, AIM_COLOR);
    }
    for frame in &rig.frames {
        draw_frame_zones(gizmos, pose.position, rotation, frame);
    }
}

/// A screen-zone rectangle on the drawn frustum's far plane: half-angles `(h, v)` in degrees
/// around the view axis, clamped below 89 degrees so the tangent stays finite.
fn zone_corners(position: Vec3, rotation: Quat, half_deg: (f32, f32)) -> [Vec3; 4] {
    let limit = 89.0f32;
    let w = half_deg.0.abs().min(limit).to_radians().tan() * FRUSTUM_DEPTH;
    let h = half_deg.1.abs().min(limit).to_radians().tan() * FRUSTUM_DEPTH;
    let corner = |x: f32, y: f32| position + rotation * Vec3::new(x * w, y * h, -FRUSTUM_DEPTH);
    [
        corner(-1.0, -1.0),
        corner(1.0, -1.0),
        corner(1.0, 1.0),
        corner(-1.0, 1.0),
    ]
}

/// Draws one `Frame` node's zones (spec 35 § 9): the dead zone and the soft zone as rectangles on
/// the frustum's far plane, and a line from the camera toward the framed target, colored by the
/// zone the target was in (dead, soft or outside).
pub fn draw_frame_zones<G: GizmoConfigGroup>(
    gizmos: &mut GizmoBuffer<G>,
    position: Vec3,
    rotation: Quat,
    frame: &FrameReport,
) {
    for (half, color) in [
        (frame.dead_zone_deg, DEAD_ZONE_COLOR),
        (frame.soft_zone_deg, SOFT_ZONE_COLOR),
    ] {
        let corners = zone_corners(position, rotation, half);
        for (i, c) in corners.iter().enumerate() {
            gizmos.line(*c, corners[(i + 1) % 4], color);
        }
    }
    let color = match frame.zone {
        FrameZone::Dead => DEAD_ZONE_COLOR,
        FrameZone::Soft => SOFT_ZONE_COLOR,
        FrameZone::Outside => FRAME_OUTSIDE_COLOR,
    };
    let to_target = frame.target - position;
    if to_target.length_squared() > 1.0e-8 {
        gizmos.line(
            position,
            position + to_target.normalize() * FRUSTUM_DEPTH * 1.5,
            color,
        );
    }
}

/// Draws one small marker per layer, stacked above `anchor` (the gizmo buffer has no text
/// primitive, so the layer list is a column of markers, lowest layer at the bottom).
pub fn draw_layers<G: GizmoConfigGroup>(gizmos: &mut GizmoBuffer<G>, anchor: Vec3, layers: &[LayerInfo]) {
    for (i, layer) in layers.iter().enumerate() {
        let size = 0.04 + 0.06 * layer.weight.clamp(0.0, 1.0);
        let center = anchor + Vec3::Y * (0.3 + 0.15 * i as f32);
        gizmos.cuboid(
            Isometry::new(Quat::IDENTITY, center),
            Vec3::splat(size),
            LAYER_COLOR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::nodes::{CameraPose, Probe};
    use regia_render::gizmos::DefaultGizmoConfigGroup;

    fn rig(weight: f32, probe: Option<Probe>) -> RigInfo {
        RigInfo {
            name: "r".into(),
            weight,
            elapsed: 0.0,
            skipped: 0,
            trace: vec![],
            pose: CameraPose {
                aim: Some(Vec3::new(0.0, 0.0, -5.0)),
                ..CameraPose::default()
            },
            pivot: Some(Vec3::new(0.0, 0.0, -4.0)),
            probe,
            rails: vec![],
            cranes: vec![],
            frames: vec![],
        }
    }

    fn has_color<G: GizmoConfigGroup>(b: &GizmoBuffer<G>, color: Color) -> bool {
        b.list_colors
            .iter()
            .chain(b.strip_colors.iter())
            .any(|c| *c == color)
    }

    fn segments<G: GizmoConfigGroup>(b: &GizmoBuffer<G>) -> usize {
        let strips: usize = b
            .strip_positions
            .split(|p| p.is_nan())
            .map(|r| r.len().saturating_sub(1))
            .sum();
        b.list_positions.len() / 2 + strips
    }

    #[test]
    fn a_rig_draws_a_frustum_a_boom_line_and_an_aim_point() {
        let mut b = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut b, &rig(1.0, None));
        // Eight frustum lines, one boom line, an aim sphere (three circles).
        assert!(segments(&b) >= 9 + 3, "drew {} segments", segments(&b));
    }

    #[test]
    fn a_blocked_probe_is_drawn_red_and_a_free_one_green() {
        let probe = |blocked| Probe {
            from: Vec3::ZERO,
            wanted: Vec3::new(0.0, 0.0, 4.0),
            placed: Vec3::new(0.0, 0.0, 2.0),
            radius: 0.25,
            blocked,
        };
        let mut blocked = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut blocked, &rig(1.0, Some(probe(true))));
        let mut free = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut free, &rig(1.0, Some(probe(false))));
        assert!(
            segments(&blocked) > segments(&free),
            "the blocked probe adds its wanted line"
        );
        assert!(has_color(&blocked, PROBE_BLOCKED_COLOR));
        assert!(has_color(&free, PROBE_FREE_COLOR));
        assert!(!has_color(&free, PROBE_BLOCKED_COLOR));
    }

    #[test]
    fn weight_tints_the_frustum() {
        let mut full = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut full, &rig(1.0, None));
        let mut faded = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut faded, &rig(0.0, None));
        assert!(has_color(&full, RIG_COLOR));
        assert!(has_color(&faded, RIG_FADED_COLOR));
    }

    /// Spec 35 § 9: the overlay draws each `Frame` node's dead and soft zones (ADR-7235).
    #[test]
    fn a_frame_node_draws_its_dead_and_soft_zones() {
        let frame = |zone| FrameReport {
            target: Vec3::new(1.0, 0.0, -10.0),
            offset_deg: (5.7, 0.0),
            dead_zone_deg: (2.0, 2.0),
            soft_zone_deg: (20.0, 10.0),
            zone,
        };
        let mut plain = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_rig(&mut plain, &rig(1.0, None));
        let mut framed = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        let mut with_frame = rig(1.0, None);
        with_frame.frames.push(frame(FrameZone::Soft));
        draw_rig(&mut framed, &with_frame);
        // Two rectangles (four lines each) and the line to the target.
        assert_eq!(segments(&framed), segments(&plain) + 9);
        assert!(has_color(&framed, DEAD_ZONE_COLOR));
        assert!(has_color(&framed, SOFT_ZONE_COLOR));
        assert!(!has_color(&plain, DEAD_ZONE_COLOR));
        // The soft rectangle is wider than the dead one, and both are centred on the view axis.
        let corners_dead = zone_corners(Vec3::ZERO, Quat::IDENTITY, (2.0, 2.0));
        let corners_soft = zone_corners(Vec3::ZERO, Quat::IDENTITY, (20.0, 10.0));
        assert!(corners_soft[1].x > corners_dead[1].x);
        assert!((corners_soft[1].x - 20f32.to_radians().tan()).abs() < 1e-5);
        assert!((corners_soft[2].y - 10f32.to_radians().tan()).abs() < 1e-5);
        // A target past the soft zone is drawn in the outside color.
        let mut outside = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_frame_zones(
            &mut outside,
            Vec3::ZERO,
            Quat::IDENTITY,
            &frame(FrameZone::Outside),
        );
        assert!(has_color(&outside, FRAME_OUTSIDE_COLOR));
    }

    #[test]
    fn layers_draw_one_marker_each() {
        let layer = |id| LayerInfo {
            id: crate::camera::runtime::LayerId(id),
            rig: "x".into(),
            kind: "overlay",
            order: 0,
            phase: "settled",
            weight: 1.0,
            held: false,
        };
        let mut one = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_layers(&mut one, Vec3::ZERO, &[layer(1)]);
        let mut two = GizmoBuffer::<DefaultGizmoConfigGroup>::new();
        draw_layers(&mut two, Vec3::ZERO, &[layer(1), layer(2)]);
        assert_eq!(segments(&two), segments(&one) * 2);
    }
}
