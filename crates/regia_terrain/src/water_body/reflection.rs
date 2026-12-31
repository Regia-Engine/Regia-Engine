// SPDX-License-Identifier: MPL-2.0
//! Off-screen water reflection configuration, per-body opt-in and reflection-plane derivation
//! (ADR-15932).
//!
//! Derives a reflection plane and frame-space bounds for any non-lava [`WaterBody`] — level
//! planes, outline lakes, level or gently sloped streams (`WaterShape::Ribbon`) and imported
//! triangle meshes (`WaterShape::Mesh`) — so [`crate::WaterPlugin`] can feed
//! [`regia_render::WaterReflectionQueue`] on every tier, including Steam Deck and Android.

use regia_app::prelude::*;
use regia_core::glam::Vec3;
use regia_render::{
    PlanarReflectionRequest, PlanarReflectionSettings, ReflectionPlane, WaterReflectionOverrides,
};

use super::{WaterBody, WaterShape};

/// Minimum upward normal `y` accepted for a sloped stream or mesh reflection plane (60 degrees).
/// Steeper waterfalls are not planar mirrors and keep screen-space / sky reflections.
pub const MIN_REFLECTION_PLANE_NORMAL_Y: f32 = 0.5;

/// Vertical span (m) over a nearby stream reach below which the stream is treated as strictly
/// horizontal to avoid numerical tilt jitter.
const FLAT_RIBBON_SPAN_M: f32 = 0.15;

/// Radius (m) around the camera-nearest point on a ribbon used to measure local stream flatness.
const RIBBON_LOCAL_REACH_M: f32 = 25.0;

/// Radius (m) around the camera used to weight nearby mesh triangles when fitting a mesh plane.
const MESH_LOCAL_REACH_M: f32 = 60.0;

/// Scene-wide opt-in and overrides for off-screen water reflections (ADR-15932).
///
/// Initialized by [`crate::WaterPlugin`] with `enabled: false` so existing scenes and benchmarks
/// remain unchanged until opted in via this resource, per-body [`WaterReflector`], or
/// `water.set_reflections`. Scenes without any [`WaterBody`] do zero work even when enabled.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct WaterOffscreenReflection {
    /// Enables off-screen planar reflections for every visible non-lava [`WaterBody`] using the
    /// active render preset's [`regia_render::WaterReflectionPolicy`].
    pub enabled: bool,
    /// Optional overrides applied over the active tier's policy.
    pub overrides: WaterReflectionOverrides,
}

impl WaterOffscreenReflection {
    /// Creates the resource with scene-wide off-screen water reflections turned on using the
    /// active preset's defaults.
    #[must_use]
    pub fn enabled() -> Self {
        Self {
            enabled: true,
            overrides: WaterReflectionOverrides::default(),
        }
    }
}

/// Per-body opt-in for off-screen water reflections on a single [`WaterBody`] entity (ADR-15932).
///
/// Works even when [`WaterOffscreenReflection::enabled`] is `false`, allowing a single hero stream
/// or pond to reflect off-screen objects on every tier (including Steam Deck and Android) under
/// that tier's [`regia_render::WaterReflectionPolicy`].
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
pub struct WaterReflector {
    /// Optional per-body resolution scale override (`None` uses the tier policy).
    pub resolution_scale: Option<f32>,
    /// Optional per-body max distance override in meters (`None` uses the tier policy).
    pub max_distance: Option<f32>,
    /// Optional per-body oblique clip-plane bias override in meters (`None` uses the tier policy).
    pub clip_plane_bias: Option<f32>,
}

impl WaterReflector {
    /// Applies any per-body overrides on top of `base` and sanitizes the result.
    #[must_use]
    pub fn settings_over(&self, mut base: PlanarReflectionSettings) -> PlanarReflectionSettings {
        if let Some(scale) = self.resolution_scale {
            base.resolution_scale = scale;
        }
        if let Some(distance) = self.max_distance {
            base.max_distance = distance;
        }
        if let Some(bias) = self.clip_plane_bias {
            base.clip_plane_bias = bias;
        }
        base.sanitized()
    }
}

/// Stable lower-case shape label for water reflection telemetry and agent reports.
#[must_use]
pub const fn water_shape_name(shape: &WaterShape) -> &'static str {
    match shape {
        WaterShape::Plane { .. } => "plane",
        WaterShape::Outline { .. } => "outline",
        WaterShape::Ribbon { .. } => "ribbon",
        WaterShape::Mesh { .. } => "mesh",
    }
}

/// Derives a reflection plane in frame world space for `body` as viewed from `eye` (frame world
/// space) with floating-origin offset `origin_offset` (body space minus frame space).
///
/// Returns `None` for lava bodies, degenerate shapes, or surfaces steeper than 60 degrees.
#[must_use]
pub fn water_reflection_plane(
    body: &WaterBody,
    eye: [f32; 3],
    origin_offset: [f32; 3],
) -> Option<ReflectionPlane> {
    if body.look.is_lava() {
        return None;
    }
    let origin = Vec3::from_array(origin_offset);
    let eye_body = Vec3::from_array(eye) + origin;
    match &body.shape {
        WaterShape::Plane { center, .. } => {
            let y = center[1] - origin.y;
            y.is_finite().then_some(ReflectionPlane::horizontal(y))
        }
        WaterShape::Outline { level, .. } => {
            let y = *level - origin.y;
            y.is_finite().then_some(ReflectionPlane::horizontal(y))
        }
        WaterShape::Ribbon { points } => ribbon_reflection_plane(points, eye_body, origin),
        WaterShape::Mesh { vertices, indices } => mesh_reflection_plane(vertices, indices, eye_body, origin),
    }
}

/// Derives a complete [`PlanarReflectionRequest`] in frame world space for `body`.
#[must_use]
pub fn water_reflection_request(
    body: &WaterBody,
    id: u64,
    eye: [f32; 3],
    origin_offset: [f32; 3],
    settings: PlanarReflectionSettings,
) -> Option<PlanarReflectionRequest> {
    let plane = water_reflection_plane(body, eye, origin_offset)?;
    let (bmin, bmax) = body.bounds();
    let origin = Vec3::from_array(origin_offset);
    // Small vertical pad keeps flat water AABBs non-degenerate in frustum tests.
    let pad = Vec3::new(0.0, 0.25, 0.0);
    let bounds_min = Vec3::from_array(bmin) - origin - pad;
    let bounds_max = Vec3::from_array(bmax) - origin + pad;
    if !bounds_min.is_finite() || !bounds_max.is_finite() {
        return None;
    }
    Some(PlanarReflectionRequest {
        id,
        plane,
        bounds_min,
        bounds_max,
        settings: settings.sanitized(),
    })
}

fn ribbon_reflection_plane(
    points: &[super::RibbonPoint],
    eye_body: Vec3,
    origin: Vec3,
) -> Option<ReflectionPlane> {
    if points.len() < 2 {
        return None;
    }
    let mut best_d2 = f32::INFINITY;
    let mut best_idx = 0_usize;
    let mut best_pt = Vec3::ZERO;
    for i in 0..points.len() - 1 {
        let a = Vec3::from_array(points[i].position);
        let b = Vec3::from_array(points[i + 1].position);
        let ab = b - a;
        let ab_len2 = ab.length_squared();
        let t = if ab_len2 > 1.0e-8 {
            ((eye_body - a).dot(ab) / ab_len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let q = a + ab * t;
        let d2 = eye_body.distance_squared(q);
        if d2 < best_d2 {
            best_d2 = d2;
            best_idx = i;
            best_pt = q;
        }
    }
    if !best_pt.is_finite() {
        return None;
    }
    let reach2 = RIBBON_LOCAL_REACH_M * RIBBON_LOCAL_REACH_M;
    let mut min_y = best_pt.y;
    let mut max_y = best_pt.y;
    for pt in points {
        let p = Vec3::from_array(pt.position);
        if p.distance_squared(best_pt) <= reach2 {
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
    }
    if max_y - min_y <= FLAT_RIBBON_SPAN_M {
        let y = best_pt.y - origin.y;
        return y.is_finite().then_some(ReflectionPlane::horizontal(y));
    }
    let a = points[best_idx].position;
    let b = points[best_idx + 1].position;
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    let len2 = dx * dx + dz * dz;
    let normal = Vec3::from_array(super::segment_normal(dx, dy, dz, len2));
    if normal.y < MIN_REFLECTION_PLANE_NORMAL_Y {
        return None;
    }
    ReflectionPlane::through(best_pt - origin, normal)
}

fn mesh_reflection_plane(
    vertices: &[super::WaterMeshVertex],
    indices: &[u32],
    eye_body: Vec3,
    origin: Vec3,
) -> Option<ReflectionPlane> {
    if vertices.len() < 3 || indices.len() < 3 {
        return None;
    }
    let reach2 = MESH_LOCAL_REACH_M * MESH_LOCAL_REACH_M;
    let accumulate = |only_near: bool| -> (Vec3, Vec3, f32) {
        let mut normal_sum = Vec3::ZERO;
        let mut centroid_sum = Vec3::ZERO;
        let mut area_sum = 0.0_f32;
        for tri in indices.as_chunks::<3>().0 {
            let (Some(va), Some(vb), Some(vc)) = (
                vertices.get(tri[0] as usize),
                vertices.get(tri[1] as usize),
                vertices.get(tri[2] as usize),
            ) else {
                continue;
            };
            let a = Vec3::from_array(va.position);
            let b = Vec3::from_array(vb.position);
            let c = Vec3::from_array(vc.position);
            let center = (a + b + c) / 3.0;
            if only_near && center.distance_squared(eye_body) > reach2 {
                continue;
            }
            let mut cross = (b - a).cross(c - a);
            if cross.y < 0.0 {
                cross = -cross;
            }
            let double_area = cross.length();
            if double_area <= 1.0e-8 || !double_area.is_finite() {
                continue;
            }
            normal_sum += cross;
            centroid_sum += center * double_area;
            area_sum += double_area;
        }
        (normal_sum, centroid_sum, area_sum)
    };
    let (mut normal_sum, mut centroid_sum, mut area_sum) = accumulate(true);
    if area_sum <= 1.0e-8 {
        (normal_sum, centroid_sum, area_sum) = accumulate(false);
    }
    if area_sum <= 1.0e-8 {
        return None;
    }
    let normal = normal_sum.try_normalize()?;
    if normal.y < MIN_REFLECTION_PLANE_NORMAL_Y {
        return None;
    }
    let centroid = centroid_sum / area_sum;
    ReflectionPlane::through(centroid - origin, normal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::{LavaLook, RibbonPoint, WaterLook, WaterMeshVertex};

    #[test]
    fn plane_and_outline_derive_horizontal_planes_with_origin_shift() {
        let pond = WaterBody::plane([0.0, 2.5, 0.0], [10.0, 10.0], WaterLook::lake());
        let plane = water_reflection_plane(&pond, [0.0, 5.0, 0.0], [0.0, 0.5, 0.0]).expect("pond");
        assert_eq!(plane, ReflectionPlane::horizontal(2.0));

        let lake = WaterBody::outline(4.0, vec![[0.0, 0.0], [10.0, 0.0], [5.0, 8.0]], WaterLook::lake());
        let plane = water_reflection_plane(&lake, [5.0, 8.0, 4.0], [0.0; 3]).expect("outline");
        assert_eq!(plane, ReflectionPlane::horizontal(4.0));
    }

    #[test]
    fn ribbon_handles_level_sloped_and_steep_waterfall_streams() {
        let pt = |z: f32, y: f32| RibbonPoint {
            position: [0.0, y, z],
            width: 4.0,
            depth: 1.0,
            speed: Some(1.0),
        };
        // Level stream -> strictly horizontal plane.
        let flat = WaterBody::ribbon(vec![pt(0.0, 1.5), pt(-10.0, 1.5)], WaterLook::clear_stream());
        let p_flat = water_reflection_plane(&flat, [0.0, 4.0, -5.0], [0.0; 3]).expect("flat stream");
        assert_eq!(p_flat, ReflectionPlane::horizontal(1.5));

        // Gently sloped stream (drop 1 m over 10 m) -> tilted plane matching segment normal.
        let sloped = WaterBody::ribbon(vec![pt(0.0, 2.0), pt(-10.0, 1.0)], WaterLook::clear_stream());
        let p_sloped = water_reflection_plane(&sloped, [0.0, 5.0, -5.0], [0.0; 3]).expect("sloped stream");
        assert!(p_sloped.normal.y > 0.99 && p_sloped.normal.y < 1.0);
        // The stream's midpoint lies exactly on the derived plane.
        assert!(p_sloped.signed_distance(Vec3::new(0.0, 1.5, -5.0)).abs() < 1.0e-4);

        // Near-vertical waterfall (> 60 deg slope) -> no planar reflection.
        let waterfall = WaterBody::ribbon(vec![pt(0.0, 20.0), pt(-1.0, 0.0)], WaterLook::clear_stream());
        assert!(water_reflection_plane(&waterfall, [0.0, 10.0, 0.0], [0.0; 3]).is_none());
    }

    #[test]
    fn mesh_water_and_lava_behave_correctly() {
        let verts = vec![
            WaterMeshVertex::at([-5.0, 3.0, -5.0]),
            WaterMeshVertex::at([5.0, 3.0, -5.0]),
            WaterMeshVertex::at([5.0, 3.0, 5.0]),
            WaterMeshVertex::at([-5.0, 3.0, 5.0]),
        ];
        let mesh = WaterBody::mesh(
            verts,
            vec![0, 1, 2, 0, 2, 3],
            regia_core::glam::Mat4::IDENTITY,
            WaterLook::lake(),
        )
        .expect("mesh water");
        let plane = water_reflection_plane(&mesh, [0.0, 6.0, 0.0], [0.0; 3]).expect("mesh plane");
        assert!((plane.normal - Vec3::Y).length() < 1.0e-5);
        assert!((plane.offset - 3.0).abs() < 1.0e-5);

        let lava = WaterBody::plane(
            [0.0, 0.0, 0.0],
            [10.0, 10.0],
            WaterLook::lava(LavaLook::default()),
        );
        assert!(water_reflection_plane(&lava, [0.0, 5.0, 0.0], [0.0; 3]).is_none());
    }
}
