// SPDX-License-Identifier: MPL-2.0
//! 3D ORCA (Optimal Reciprocal Collision Avoidance) for flying crowds (ADR-17305).
//!
//! Provenance: van den Berg, Guy, Lin, Manocha, "Reciprocal n-Body Collision Avoidance",
//! ISRR 2011 — re-derived in 3D from the paper's reciprocal velocity-obstacle half-space
//! construction and iterative 3D linear program (`linear_program_3d`, `linear_program_2d`,
//! `linear_program_1d`, plus the least-violating infeasible fallback `linear_program_4d`).
//!
//! All scratch storage lives in [`Orca3dScratch`] so steady-state per-frame solves for hundreds
//! of flyers perform zero heap allocations.

use regia_core::math::Vec3;

/// Geometric epsilon for parallel-plane and line-intersection guards.
const ORCA_EPSILON: f32 = 1e-5;

/// A 3D half-space constraint `(v - point) · normal >= 0` on a flyer's new velocity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Orca3dPlane {
    /// A point lying on the boundary plane.
    pub point: Vec3,
    /// Unit outward normal pointing into the allowed velocity half-space.
    pub normal: Vec3,
}

/// A 3D line `point + t * direction` formed by intersecting two ORCA planes.
#[derive(Debug, Clone, Copy)]
struct Line3d {
    point: Vec3,
    direction: Vec3,
}

/// Reusable half-space buffers for zero-allocation 3D ORCA solves.
#[derive(Debug, Default, Clone)]
pub struct Orca3dScratch {
    planes: Vec<Orca3dPlane>,
    projected: Vec<Orca3dPlane>,
}

impl Orca3dScratch {
    /// Preallocates buffers for `plane_capacity` planes.
    pub fn with_capacity(plane_capacity: usize) -> Self {
        Self {
            planes: Vec::with_capacity(plane_capacity),
            projected: Vec::with_capacity(plane_capacity),
        }
    }
}

/// Computes the 3D ORCA collision-free velocity for one flying agent given its neighbors
/// `(position, velocity, radius)` and optional static obstacle/boundary half-space planes.
#[allow(clippy::too_many_arguments)]
pub fn orca_velocity_3d(
    position: Vec3,
    velocity: Vec3,
    preferred: Vec3,
    radius: f32,
    max_speed: f32,
    time_horizon: f32,
    time_step: f32,
    neighbors: &[(Vec3, Vec3, f32)],
    extra_planes: &[Orca3dPlane],
) -> Vec3 {
    let mut scratch = Orca3dScratch::with_capacity(neighbors.len() + extra_planes.len());
    orca_velocity_3d_with_scratch(
        &mut scratch,
        position,
        velocity,
        preferred,
        radius,
        max_speed,
        time_horizon,
        time_step,
        neighbors,
        extra_planes,
    )
}

/// [`orca_velocity_3d`] reusing `scratch` (cleared in place; zero allocations once warm).
#[allow(clippy::too_many_arguments)]
pub fn orca_velocity_3d_with_scratch(
    scratch: &mut Orca3dScratch,
    position: Vec3,
    velocity: Vec3,
    preferred: Vec3,
    radius: f32,
    max_speed: f32,
    time_horizon: f32,
    time_step: f32,
    neighbors: &[(Vec3, Vec3, f32)],
    extra_planes: &[Orca3dPlane],
) -> Vec3 {
    if !(position.is_finite()
        && velocity.is_finite()
        && preferred.is_finite()
        && radius.is_finite()
        && max_speed.is_finite()
        && time_horizon.is_finite()
        && time_step.is_finite())
    {
        return Vec3::ZERO;
    }

    let max_speed = max_speed.max(0.0);
    if max_speed <= 0.0 {
        return Vec3::ZERO;
    }
    let radius = radius.max(0.0);
    let inv_time_horizon = 1.0 / time_horizon.max(1e-3);
    let inv_time_step = 1.0 / time_step.max(1e-4);

    scratch.planes.clear();

    // Static obstacle / boundary planes go first so agent-agent constraints yield to walls when
    // the combined set is infeasible.
    for &p in extra_planes {
        if p.point.is_finite() && p.normal.is_finite() {
            let n_len = p.normal.length();
            if n_len > ORCA_EPSILON {
                scratch.planes.push(Orca3dPlane {
                    point: p.point,
                    normal: p.normal / n_len,
                });
            }
        }
    }
    let num_static = scratch.planes.len();

    for &(npos, nvel, nradius) in neighbors {
        if !(npos.is_finite() && nvel.is_finite() && nradius.is_finite()) {
            continue;
        }
        if let Some(plane) = orca_plane_3d(
            position,
            velocity,
            npos,
            nvel,
            radius,
            nradius.max(0.0),
            inv_time_horizon,
            inv_time_step,
        ) && plane.point.is_finite()
            && plane.normal.is_finite()
        {
            scratch.planes.push(plane);
        }
    }

    let mut result = Vec3::ZERO;
    let failed = linear_program_3d(&scratch.planes, max_speed, preferred, false, &mut result);
    if failed < scratch.planes.len() {
        linear_program_4d(
            &scratch.planes,
            num_static,
            failed,
            max_speed,
            &mut result,
            &mut scratch.projected,
        );
    }
    if result.is_finite() { result } else { Vec3::ZERO }
}

/// Deterministic fallback unit vector orthogonal to `v`.
#[inline]
fn deterministic_perp(v: Vec3) -> Vec3 {
    let up = if v.y.abs() < 0.9 * v.length() {
        Vec3::Y
    } else {
        Vec3::X
    };
    let c = v.cross(up);
    let len = c.length();
    if len > ORCA_EPSILON { c / len } else { Vec3::Z }
}

/// Builds the 3D ORCA half-space induced by one neighboring flyer.
#[allow(clippy::too_many_arguments)]
fn orca_plane_3d(
    position: Vec3,
    velocity: Vec3,
    other_position: Vec3,
    other_velocity: Vec3,
    radius: f32,
    other_radius: f32,
    inv_time_horizon: f32,
    inv_time_step: f32,
) -> Option<Orca3dPlane> {
    let rel_pos = other_position - position;
    let rel_vel = velocity - other_velocity;
    let dist_sq = rel_pos.length_squared();
    let combined_r = radius + other_radius;
    let combined_r_sq = combined_r * combined_r;

    let (normal, u) = if dist_sq > combined_r_sq {
        // Non-colliding: project relative velocity onto the 3D truncated velocity-obstacle cone.
        let w = rel_vel - rel_pos * inv_time_horizon;
        let w_len_sq = w.length_squared();
        let dot = w.dot(rel_pos);

        if dot < 0.0 && dot * dot > combined_r_sq * w_len_sq {
            // Project onto the spherical cutoff cap at `rel_pos * inv_time_horizon`.
            let w_len = w_len_sq.sqrt();
            if w_len < 1e-6 {
                let dir = (-rel_pos).normalize_or(Vec3::X);
                (dir, dir * (combined_r * inv_time_horizon))
            } else {
                let unit_w = w / w_len;
                (unit_w, unit_w * (combined_r * inv_time_horizon - w_len))
            }
        } else {
            // Project onto the lateral cone surface along the plane spanned by `rel_pos` and `w`.
            let dist = dist_sq.sqrt();
            let leg = (dist_sq - combined_r_sq).max(0.0).sqrt();
            let axis = rel_pos / dist;
            let perp_raw = w - axis * w.dot(axis);
            let perp_len = perp_raw.length();
            let unit_perp = if perp_len > 1e-6 {
                perp_raw / perp_len
            } else {
                deterministic_perp(axis)
            };
            // Outward unit normal to the 3D cone along the generator in the `(axis, unit_perp)`
            // half-plane: `normal · generator == 0` and `normal · unit_perp > 0`.
            let normal = (unit_perp * leg - axis * combined_r) / dist;
            let normal_len = normal.length();
            if normal_len < 1e-6 {
                return None;
            }
            let normal = normal / normal_len;
            // Shortest vector from `rel_vel` to the tangent plane `{ x : x · normal == 0 }`.
            let u = normal * (-rel_vel.dot(normal));
            (normal, u)
        }
    } else {
        // Already overlapping: separate within one fixed step (`inv_time_step`).
        let w = rel_vel - rel_pos * inv_time_step;
        let w_len = w.length();
        if w_len < 1e-6 {
            let sep = if dist_sq > 1e-10 {
                -rel_pos / dist_sq.sqrt()
            } else {
                return None;
            };
            (sep, sep * (combined_r * inv_time_step))
        } else {
            let unit_w = w / w_len;
            (unit_w, unit_w * (combined_r * inv_time_step - w_len))
        }
    };

    Some(Orca3dPlane {
        point: velocity + u * 0.5,
        normal,
    })
}

/// 1D linear program along `line` bounded by sphere `radius` and `planes[0..plane_no]`.
fn linear_program_1d(
    planes: &[Orca3dPlane],
    plane_no: usize,
    line: Line3d,
    radius: f32,
    opt_velocity: Vec3,
    direction_opt: bool,
    result: &mut Vec3,
) -> bool {
    let dot_product = line.point.dot(line.direction);
    let discriminant = dot_product * dot_product + radius * radius - line.point.length_squared();
    if discriminant < 0.0 {
        return false;
    }
    let sqrt_disc = discriminant.sqrt();
    let mut t_left = -dot_product - sqrt_disc;
    let mut t_right = -dot_product + sqrt_disc;

    for other in &planes[..plane_no] {
        let numerator = (other.point - line.point).dot(other.normal);
        let denominator = line.direction.dot(other.normal);
        if denominator * denominator <= ORCA_EPSILON * ORCA_EPSILON {
            if numerator > 0.0 {
                return false;
            }
            continue;
        }
        let t = numerator / denominator;
        if denominator >= 0.0 {
            t_left = t_left.max(t);
        } else {
            t_right = t_right.min(t);
        }
        if t_left > t_right {
            return false;
        }
    }

    if direction_opt {
        if opt_velocity.dot(line.direction) > 0.0 {
            *result = line.point + line.direction * t_right;
        } else {
            *result = line.point + line.direction * t_left;
        }
    } else {
        let t = line.direction.dot(opt_velocity - line.point);
        *result = line.point + line.direction * t.clamp(t_left, t_right);
    }
    true
}

/// 2D linear program on `planes[plane_no]`, bounded by sphere `radius` and `planes[0..plane_no]`.
fn linear_program_2d(
    planes: &[Orca3dPlane],
    plane_no: usize,
    radius: f32,
    opt_velocity: Vec3,
    direction_opt: bool,
    result: &mut Vec3,
) -> bool {
    let plane = planes[plane_no];
    let plane_dist = plane.point.dot(plane.normal);
    let plane_dist_sq = plane_dist * plane_dist;
    let radius_sq = radius * radius;
    if plane_dist_sq > radius_sq {
        return false;
    }

    let plane_radius_sq = (radius_sq - plane_dist_sq).max(0.0);
    let plane_center = plane.normal * plane_dist;

    if direction_opt {
        let proj_opt = opt_velocity - plane.normal * opt_velocity.dot(plane.normal);
        let proj_len_sq = proj_opt.length_squared();
        if proj_len_sq <= ORCA_EPSILON * ORCA_EPSILON {
            *result = plane_center;
        } else {
            *result = plane_center + proj_opt * (plane_radius_sq / proj_len_sq).sqrt();
        }
    } else {
        let proj_opt = opt_velocity + plane.normal * (plane.point - opt_velocity).dot(plane.normal);
        let diff = proj_opt - plane_center;
        let diff_sq = diff.length_squared();
        if diff_sq > plane_radius_sq {
            *result = plane_center + diff * (plane_radius_sq / diff_sq).sqrt();
        } else {
            *result = proj_opt;
        }
    }

    for i in 0..plane_no {
        let other = planes[i];
        if other.normal.dot(other.point - *result) > 0.0 {
            let cross = other.normal.cross(plane.normal);
            let cross_sq = cross.length_squared();
            if cross_sq <= ORCA_EPSILON * ORCA_EPSILON {
                // Planes are parallel and `result` violates `other`: infeasible on this plane.
                return false;
            }
            let direction = cross / cross_sq.sqrt();
            let line_normal = direction.cross(plane.normal);
            let denom = line_normal.dot(other.normal);
            if denom.abs() <= ORCA_EPSILON {
                return false;
            }
            let point = plane.point + line_normal * ((other.point - plane.point).dot(other.normal) / denom);
            let line = Line3d { point, direction };
            let saved = *result;
            if !linear_program_1d(planes, i, line, radius, opt_velocity, direction_opt, result) {
                *result = saved;
                return false;
            }
        }
    }
    true
}

/// 3D linear program inside sphere `radius` subject to all half-spaces in `planes`.
/// Returns the index of the first unsatisfied plane, or `planes.len()` on success.
fn linear_program_3d(
    planes: &[Orca3dPlane],
    radius: f32,
    opt_velocity: Vec3,
    direction_opt: bool,
    result: &mut Vec3,
) -> usize {
    if direction_opt || opt_velocity.length_squared() > radius * radius {
        *result = opt_velocity.normalize_or_zero() * radius;
    } else {
        *result = opt_velocity;
    }

    for (i, plane) in planes.iter().enumerate() {
        if plane.normal.dot(plane.point - *result) > 0.0 {
            let saved = *result;
            if !linear_program_2d(planes, i, radius, opt_velocity, direction_opt, result) {
                *result = saved;
                return i;
            }
        }
    }
    planes.len()
}

/// Infeasible fallback (`linearProgram4` in 3D ORCA): minimizes the largest violation across all
/// agent half-spaces while keeping static wall half-spaces (`0..num_static`) satisfied where
/// possible.
fn linear_program_4d(
    planes: &[Orca3dPlane],
    num_static: usize,
    begin_plane: usize,
    radius: f32,
    result: &mut Vec3,
    projected: &mut Vec<Orca3dPlane>,
) {
    let mut distance = 0.0f32;
    for i in begin_plane..planes.len() {
        let violation = planes[i].normal.dot(planes[i].point - *result);
        if violation <= distance {
            continue;
        }
        projected.clear();
        // Keep static obstacle planes exact if present before begin_plane.
        let static_end = num_static.min(i);
        projected.extend_from_slice(&planes[..static_end]);

        for j in static_end..i {
            let cross = planes[i].normal.cross(planes[j].normal);
            let point = if cross.length_squared() <= ORCA_EPSILON * ORCA_EPSILON {
                if planes[i].normal.dot(planes[j].normal) > 0.0 {
                    // Same direction: plane j is redundant relative to plane i.
                    continue;
                }
                // Opposite normals: midpoint plane.
                (planes[i].point + planes[j].point) * 0.5
            } else {
                let line_normal = cross.cross(planes[i].normal);
                let denom = line_normal.dot(planes[j].normal);
                if denom.abs() <= ORCA_EPSILON {
                    (planes[i].point + planes[j].point) * 0.5
                } else {
                    planes[i].point
                        + line_normal * ((planes[j].point - planes[i].point).dot(planes[j].normal) / denom)
                }
            };
            let normal = (planes[j].normal - planes[i].normal).normalize_or_zero();
            if normal.length_squared() > ORCA_EPSILON {
                projected.push(Orca3dPlane { point, normal });
            }
        }

        let saved = *result;
        if linear_program_3d(projected, radius, planes[i].normal, true, result) < projected.len() {
            *result = saved;
        }
        distance = planes[i].normal.dot(planes[i].point - *result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worst_violation(planes: &[Orca3dPlane], v: Vec3) -> f32 {
        planes
            .iter()
            .map(|p| p.normal.dot(p.point - v))
            .fold(0.0f32, f32::max)
    }

    #[test]
    fn direction_objective_uses_the_speed_limit_even_for_a_short_vector() {
        let mut result = Vec3::ZERO;
        for (speed, direction, expected) in [(1.0, true, 2.0), (1.0, false, 1.0), (4.0, false, 2.0)] {
            assert_eq!(
                linear_program_3d(&[], 2.0, Vec3::Y * speed, direction, &mut result),
                0
            );
            assert_eq!(result, Vec3::Y * expected);
        }
    }

    #[test]
    fn lone_flyer_keeps_3d_preferred_velocity() {
        let pref = Vec3::new(3.0, 2.0, -1.5);
        let v = orca_velocity_3d(Vec3::ZERO, Vec3::ZERO, pref, 0.5, 10.0, 2.0, 1.0 / 60.0, &[], &[]);
        assert!((v - pref).length() < 1e-4, "expected {pref:?}, got {v:?}");
    }

    #[test]
    fn head_on_3d_flyers_deflect_and_remain_separated() {
        let pa = Vec3::new(0.0, 10.0, 0.0);
        let pb = Vec3::new(3.0, 10.0, 0.0);
        let va0 = Vec3::new(2.0, 0.0, 0.0);
        let vb0 = Vec3::new(-2.0, 0.0, 0.0);
        let r = 0.6;
        let va = orca_velocity_3d(pa, va0, va0, r, 5.0, 2.0, 1.0 / 60.0, &[(pb, vb0, r)], &[]);
        let vb = orca_velocity_3d(pb, vb0, vb0, r, 5.0, 2.0, 1.0 / 60.0, &[(pa, va0, r)], &[]);
        assert!(va.length() <= 5.0 + 1e-3 && vb.length() <= 5.0 + 1e-3);
        // Check trajectory stays clear over the horizon.
        for step in 0..=20 {
            let t = step as f32 * 0.1;
            let gap = ((pb + vb * t) - (pa + va * t)).length();
            assert!(
                gap >= 2.0 * r - 0.02,
                "3D flyers collided at t={t}: gap={gap}, va={va:?}, vb={vb:?}"
            );
        }
    }

    #[test]
    fn vertical_collision_course_deflects_in_3d() {
        let pa = Vec3::new(0.0, 0.0, 0.0);
        let pb = Vec3::new(0.0, 3.0, 0.0);
        let va0 = Vec3::new(0.0, 2.0, 0.0);
        let vb0 = Vec3::new(0.0, -2.0, 0.0);
        let r = 0.5;
        let va = orca_velocity_3d(pa, va0, va0, r, 4.0, 2.0, 1.0 / 60.0, &[(pb, vb0, r)], &[]);
        assert!(
            va.x.hypot(va.z) > 0.1 || va.y < 1.0,
            "vertical head-on must deflect or slow: {va:?}"
        );
    }

    #[test]
    fn infeasible_6_way_3d_squeeze_finds_least_violating_velocity() {
        let neighbors = [
            (Vec3::new(1.5, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0), 0.5),
            (Vec3::new(-1.5, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0), 0.5),
            (Vec3::new(0.0, 1.5, 0.0), Vec3::new(0.0, -3.0, 0.0), 0.5),
            (Vec3::new(0.0, -1.5, 0.0), Vec3::new(0.0, 3.0, 0.0), 0.5),
            (Vec3::new(0.0, 0.0, 1.5), Vec3::new(0.0, 0.0, -3.0), 0.5),
            (Vec3::new(0.0, 0.0, -1.5), Vec3::new(0.0, 0.0, 3.0), 0.5),
        ];
        let v = orca_velocity_3d(
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::new(1.0, 0.5, 0.0),
            0.5,
            1.0,
            2.0,
            1.0 / 60.0,
            &neighbors,
            &[],
        );
        assert!(v.is_finite() && v.length() <= 1.0 + 1e-4, "{v:?}");
        let planes: Vec<Orca3dPlane> = neighbors
            .iter()
            .filter_map(|&(p, nv, r)| orca_plane_3d(Vec3::ZERO, Vec3::ZERO, p, nv, 0.5, r, 0.5, 60.0))
            .collect();
        let got = worst_violation(&planes, v);
        // In a symmetric 6-way squeeze around the origin, zero velocity has the smallest violation.
        let origin_v = worst_violation(&planes, Vec3::ZERO);
        assert!(
            got <= origin_v + 0.05,
            "expected near-optimal least violation: got={got}, origin={origin_v}, v={v:?}"
        );
    }

    #[test]
    fn static_ceiling_plane_keeps_velocity_below_ceiling() {
        let ceiling = Orca3dPlane {
            point: Vec3::ZERO,
            normal: Vec3::NEG_Y,
        };
        let v = orca_velocity_3d(
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::new(3.0, 4.0, 0.0),
            0.5,
            5.0,
            2.0,
            1.0 / 60.0,
            &[],
            &[ceiling],
        );
        assert!(v.y <= 1e-4, "ceiling plane must prevent upward velocity: {v:?}");
        assert!(v.x > 2.5, "horizontal component preserved: {v:?}");
    }

    #[test]
    fn overlapping_flyers_separate_within_step() {
        let v = orca_velocity_3d(
            Vec3::ZERO,
            Vec3::ZERO,
            Vec3::ZERO,
            0.5,
            6.0,
            2.0,
            1.0 / 60.0,
            &[(Vec3::new(0.2, 0.0, 0.0), Vec3::ZERO, 0.5)],
            &[],
        );
        assert!(v.x < -5.5, "overlapping flyer separates at speed limit: {v:?}");
    }
}
