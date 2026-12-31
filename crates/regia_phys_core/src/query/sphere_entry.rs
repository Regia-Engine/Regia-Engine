// SPDX-License-Identifier: MPL-2.0
//! Swept-sphere entry against a convex solid given as outward planes.
//!
//! The test is the ray-slab walk in Christer Ericson, *Real-Time Collision Detection* (2005),
//! §5.3.3 and §5.3.8: each plane is offset by the sphere radius along its outward normal, then the
//! segment enters the first plane it crosses and leaves at the earliest later plane. Offsetting a
//! plane by a radius squares the edges and corners (the exact Minkowski sum with a sphere is
//! rounded there), the same square-corner approximation a radius-offset box slab uses. Arithmetic is
//! IEEE `f32` `+ - * /` in source order with no square root, so the bits do not depend on libm.
//!
//! A bounding sphere is not this test. Callers may reject a segment that misses a part's bounding
//! sphere ([`swept_sphere_misses_bound`]); a segment that only reaches the sphere still has to
//! pass the planes.

use crate::linalg::{Transform, Vec3};

/// Metres added to a reject radius so a segment that merely grazes the hull is not discarded.
///
/// The reject is one-sided: [`swept_sphere_misses_bound`] returns true only when the segment is
/// farther than `bound_radius + radius +` this slack from the bound centre.
pub const BOUND_REJECT_SLACK_M: f32 = 1.0e-3;

/// The first time a swept sphere meets a convex plane solid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SphereEntry {
    /// Fraction of the segment, in `[0, 1]`. `0` when the sphere already overlaps and moves deeper.
    pub t: f32,
    /// Outward unit normal of the plane that was entered, in the same frame as the planes.
    pub normal: Vec3,
    /// Index of that plane. Equal entry times keep the lower index.
    pub plane: u32,
}

/// First contact of a sphere of `radius` whose centre moves from `origin` by `translation`.
///
/// `planes` are `[nx, ny, nz, w]` with unit outward normals. The solid is `n · p <= w`. The sphere
/// meets the solid when its centre meets the planes offset to `w + radius`.
///
/// Returns `None` when `planes` is empty, any input is non-finite, or `radius` is negative. A
/// sphere that already overlaps reports `t = 0` and the nearest face (largest signed distance;
/// equal distances keep the lower index) only when `translation` points into that face
/// (`n · translation < 0`). Moving out, or not moving, is a miss: a shot that has just left a
/// surface is not stopped by it again. A sphere that starts outside reports the entry only when
/// `0 <= t <= 1` and the motion enters the face.
///
/// At radius `0` an outside segment matches the plane-slab ray used by hull ray casts (entry
/// fraction, face, outward normal). A ray that starts inside does not: that cast reports `t = 0`
/// with a zero normal, and this function applies the moving-deeper rule above.
#[must_use]
pub fn swept_sphere_planes(
    origin: Vec3,
    translation: Vec3,
    radius: f32,
    planes: &[[f32; 4]],
) -> Option<SphereEntry> {
    if planes.is_empty()
        || !origin.is_finite()
        || !translation.is_finite()
        || !radius.is_finite()
        || radius < 0.0
    {
        return None;
    }
    let mut t_enter = 0.0f32;
    let mut t_exit = 1.0f32;
    let mut enter_face: Option<usize> = None;
    let mut inside = true;
    let mut nearest = 0usize;
    let mut nearest_dist = f32::NEG_INFINITY;

    for (i, plane) in planes.iter().enumerate() {
        let normal = Vec3::new(plane[0], plane[1], plane[2]);
        let offset = plane[3];
        if !normal.is_finite() || !offset.is_finite() {
            return None;
        }
        let dist = normal.dot(origin) - (offset + radius);
        let denom = normal.dot(translation);
        if !dist.is_finite() || !denom.is_finite() {
            return None;
        }
        if dist > 0.0 {
            inside = false;
        }
        if dist > nearest_dist {
            nearest_dist = dist;
            nearest = i;
        }
        if denom == 0.0 {
            if dist > 0.0 {
                return None;
            }
            continue;
        }
        let t = -dist / denom;
        if denom < 0.0 {
            if t > t_enter {
                t_enter = t;
                enter_face = Some(i);
            }
        } else if t < t_exit {
            t_exit = t;
        }
        if t_enter > t_exit {
            return None;
        }
    }

    if inside {
        let normal = Vec3::new(planes[nearest][0], planes[nearest][1], planes[nearest][2]);
        if normal.dot(translation) >= 0.0 {
            return None;
        }
        return Some(SphereEntry {
            t: 0.0,
            normal,
            plane: nearest as u32,
        });
    }

    let face = enter_face?;
    if !(0.0..=1.0).contains(&t_enter) {
        return None;
    }
    let normal = Vec3::new(planes[face][0], planes[face][1], planes[face][2]);
    if normal.dot(translation) >= 0.0 {
        return None;
    }
    Some(SphereEntry {
        t: t_enter,
        normal,
        plane: face as u32,
    })
}

/// [`swept_sphere_planes`] with `local_planes` in `pose`'s frame.
///
/// The centre and the translation are taken into that frame (`pose`'s inverse). The returned
/// normal is rotated back to the caller's frame. `t` and `plane` are unchanged.
#[must_use]
pub fn swept_sphere_planes_posed(
    pose: Transform,
    origin_world: Vec3,
    translation_world: Vec3,
    radius: f32,
    local_planes: &[[f32; 4]],
) -> Option<SphereEntry> {
    let origin = pose.inv_apply(origin_world);
    let translation = pose.q.inv_rotate(translation_world);
    let mut hit = swept_sphere_planes(origin, translation, radius, local_planes)?;
    hit.normal = pose.q.rotate(hit.normal);
    Some(hit)
}

/// Whether the swept sphere definitely misses a sphere at `centre` of radius `bound_radius`.
///
/// True means the closest point of the segment is farther than
/// `bound_radius + radius + `[`BOUND_REJECT_SLACK_M`] from `centre`, compared with squared
/// distances (no square root). False means the caller must still test the planes: a negative or
/// non-finite bound, a non-finite input, or a segment that comes close enough. Touching the
/// expanded sphere is not a miss.
#[must_use]
pub fn swept_sphere_misses_bound(
    origin: Vec3,
    translation: Vec3,
    radius: f32,
    centre: Vec3,
    bound_radius: f32,
) -> bool {
    if bound_radius < 0.0 || !bound_radius.is_finite() {
        return false;
    }
    if !origin.is_finite()
        || !translation.is_finite()
        || !radius.is_finite()
        || radius < 0.0
        || !centre.is_finite()
    {
        return false;
    }
    let reach = bound_radius + radius + BOUND_REJECT_SLACK_M;
    let reach2 = reach * reach;
    if !reach2.is_finite() {
        return false;
    }
    let along = translation.length_squared();
    if !along.is_finite() {
        return false;
    }
    let rel = centre - origin;
    let u = if along > 0.0 {
        let raw = rel.dot(translation) / along;
        crate::float::det_clamp(raw, 0.0, 1.0)
    } else {
        0.0
    };
    let closest = origin + translation.scale(u);
    let delta = closest - centre;
    delta.length_squared() > reach2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrow::hull::Hull;

    fn planes_of(hull: &Hull) -> Vec<[f32; 4]> {
        hull.planes
            .iter()
            .map(|p| [p.normal.x, p.normal.y, p.normal.z, p.offset])
            .collect()
    }

    /// Radius-0 slab, copied from the hull ray cast so an outside shot can be compared bit for bit.
    /// Inside rays are not compared: that cast returns a zero normal at `t = 0`.
    fn oracle_outside(origin: Vec3, translation: Vec3, planes: &[[f32; 4]]) -> Option<SphereEntry> {
        let mut t_min = 0.0f32;
        let mut t_max = 1.0f32;
        let mut enter_face: Option<usize> = None;
        let mut inside = true;
        for (i, plane) in planes.iter().enumerate() {
            let normal = Vec3::new(plane[0], plane[1], plane[2]);
            let dist = normal.dot(origin) - plane[3];
            let denom = normal.dot(translation);
            if dist > 0.0 {
                inside = false;
            }
            if denom == 0.0 {
                if dist > 0.0 {
                    return None;
                }
                continue;
            }
            let t = -dist / denom;
            if denom < 0.0 {
                if t > t_min {
                    t_min = t;
                    enter_face = Some(i);
                }
            } else if t < t_max {
                t_max = t;
            }
            if t_min > t_max {
                return None;
            }
        }
        if inside {
            return None;
        }
        let face = enter_face?;
        if t_min < 0.0 || t_min > 1.0 {
            return None;
        }
        Some(SphereEntry {
            t: t_min,
            normal: Vec3::new(planes[face][0], planes[face][1], planes[face][2]),
            plane: face as u32,
        })
    }

    fn assert_same_bits(hit: SphereEntry, oracle: SphereEntry) {
        assert_eq!(hit.t.to_bits(), oracle.t.to_bits());
        assert_eq!(hit.normal.x.to_bits(), oracle.normal.x.to_bits());
        assert_eq!(hit.normal.y.to_bits(), oracle.normal.y.to_bits());
        assert_eq!(hit.normal.z.to_bits(), oracle.normal.z.to_bits());
        assert_eq!(hit.plane, oracle.plane);
    }

    #[test]
    fn radius_zero_outside_matches_the_hull_ray_slab() {
        let hull = Hull::make_box(1.0, 2.0, 3.0);
        let planes = planes_of(&hull);
        let shots = [
            (Vec3::new(0.0, 0.0, 10.0), Vec3::new(0.0, 0.0, -20.0)),
            (Vec3::new(-8.0, 0.5, 0.0), Vec3::new(16.0, 0.0, 0.0)),
            (Vec3::new(4.0, 5.0, 6.0), Vec3::new(-8.0, -10.0, -12.0)),
            (Vec3::new(0.2, -9.0, -0.4), Vec3::new(0.0, 18.0, 0.0)),
            (Vec3::new(0.0, 0.0, 5.0), Vec3::new(1.0, 0.0, 0.0)),
            (Vec3::new(0.0, 0.0, 4.0), Vec3::new(0.0, 0.0, 3.0)),
        ];
        for (origin, translation) in shots {
            let hit = swept_sphere_planes(origin, translation, 0.0, &planes);
            let oracle = oracle_outside(origin, translation, &planes);
            match (hit, oracle) {
                (Some(hit), Some(oracle)) => assert_same_bits(hit, oracle),
                (None, None) => {}
                (hit, oracle) => panic!("slab mismatch: {hit:?} vs {oracle:?}"),
            }
        }
    }

    #[test]
    fn radius_grows_the_plane_and_reports_the_centre() {
        let hull = Hull::make_box(1.0, 1.0, 1.0);
        let planes = planes_of(&hull);
        let origin = Vec3::new(0.0, 0.0, 5.0);
        let translation = Vec3::new(0.0, 0.0, -10.0);
        let hit = swept_sphere_planes(origin, translation, 0.5, &planes).expect("expanded face");
        assert_eq!(hit.t.to_bits(), (0.35f32).to_bits());
        assert_eq!(hit.normal, Vec3::Z);
        let centre = origin + translation.scale(hit.t);
        assert_eq!(centre.z.to_bits(), (1.5f32).to_bits());
    }

    #[test]
    fn overlap_hits_only_when_the_centre_moves_deeper() {
        let hull = Hull::make_box(1.0, 1.0, 1.0);
        let planes = planes_of(&hull);
        let origin = Vec3::new(0.0, 0.0, 0.5);
        let out = swept_sphere_planes(origin, Vec3::new(0.0, 0.0, 1.0), 0.0, &planes);
        assert!(out.is_none(), "moving out of the nearest face is a miss");
        let into =
            swept_sphere_planes(origin, Vec3::new(0.0, 0.0, -1.0), 0.0, &planes).expect("moving deeper");
        assert_eq!(into.t, 0.0);
        assert_eq!(into.normal, Vec3::Z);
        assert!(swept_sphere_planes(origin, Vec3::ZERO, 0.0, &planes).is_none());
    }

    #[test]
    fn bound_reject_is_conservative() {
        let origin = Vec3::new(0.0, 0.0, 5.0);
        let translation = Vec3::new(0.0, 0.0, -10.0);
        assert!(!swept_sphere_misses_bound(
            origin,
            translation,
            0.25,
            Vec3::ZERO,
            1.0
        ));
        assert!(swept_sphere_misses_bound(origin, Vec3::X, 0.25, Vec3::ZERO, 1.0));
        assert!(!swept_sphere_misses_bound(
            origin,
            translation,
            0.25,
            Vec3::ZERO,
            -1.0
        ));
    }

    #[test]
    fn empty_and_bad_inputs_miss() {
        let origin = Vec3::ZERO;
        let translation = Vec3::Z;
        assert!(swept_sphere_planes(origin, translation, 0.0, &[]).is_none());
        assert!(swept_sphere_planes(origin, translation, -0.1, &[[0.0, 0.0, 1.0, 0.0]]).is_none());
        assert!(
            swept_sphere_planes(
                Vec3::new(f32::NAN, 0.0, 0.0),
                translation,
                0.0,
                &[[0.0, 0.0, 1.0, 0.0]]
            )
            .is_none()
        );
    }
}
