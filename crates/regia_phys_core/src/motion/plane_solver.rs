// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d), src/mover.c (b3SolvePlanes, b3ClipVector) and
// include/box3d/collision.h (b3CollisionPlane, b3PlaneSolverResult), MIT licence. The iteration
// count, the slop and the convergence tolerance are parameters here instead of constants.
//! The character mover's plane solver: find the translation closest to a target that keeps the mover
//! in front of every plane it touches, then clip a velocity against the planes that pushed.
//!
//! Planes live in translation space: plane `i` asks that `normal . delta - offset >= -slop`, where
//! `offset` is how deep the mover already is behind the plane (positive when overlapping) and `slop`
//! is the depth the mover may rest at without being pushed (the skin width).

use crate::float::{det_clamp, det_min};
use crate::linalg::Vec3;

/// One plane the mover touches, with the solver's accumulated push (`b3CollisionPlane`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CollisionPlane {
    /// Unit normal, pointing from the obstacle toward the mover.
    pub normal: Vec3,
    /// Current depth behind the plane, metres: the plane is `normal . delta = offset` in translation
    /// space.
    pub offset: f32,
    /// The largest total push this plane may apply, metres (`f32::MAX` for a rigid obstacle; a soft
    /// obstacle the mover can shove sets a finite limit).
    pub push_limit: f32,
    /// The push the solver applied, metres; written by [`solve_planes`].
    pub push: f32,
    /// Whether [`clip_vector`] removes the velocity into this plane.
    pub clip_velocity: bool,
}

impl CollisionPlane {
    /// A rigid plane: unlimited push, clips velocity.
    pub fn rigid(normal: Vec3, offset: f32) -> Self {
        Self {
            normal,
            offset,
            push_limit: f32::MAX,
            push: 0.0,
            clip_velocity: true,
        }
    }

    /// `normal . delta - offset`: the mover's signed distance from the plane after translating by
    /// `delta` (`b3PlaneSeparation`).
    pub fn separation(&self, delta: Vec3) -> f32 {
        self.normal.dot(delta) - self.offset
    }
}

/// What [`solve_planes`] found (`b3PlaneSolverResult`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaneSolverResult {
    /// The translation that best satisfies the planes.
    pub translation: Vec3,
    /// Iterations run (equal to the cap when the planes did not converge).
    pub iterations: u32,
}

/// Iterate the planes toward a translation near `target` that keeps the mover no deeper than `slop`
/// behind any of them (`b3SolvePlanes`).
///
/// Every plane's `push` is reset to `0`. Each iteration visits the planes in slice order and, for
/// plane `p`:
///
/// 1. `separation = p.normal . delta - p.offset + slop`;
/// 2. `push = -separation`;
/// 3. `accumulated = p.push`; `p.push = det_clamp(p.push + push, 0, p.push_limit)`;
///    `push = p.push - accumulated`;
/// 4. `delta = delta + push * p.normal` (component-wise `delta.x + push * normal.x`, no fused
///    multiply-add);
/// 5. `total += |push|`.
///
/// The loop stops after `max_iterations` iterations or when an iteration's `total < tolerance`.
pub fn solve_planes(
    target: Vec3,
    planes: &mut [CollisionPlane],
    max_iterations: u32,
    slop: f32,
    tolerance: f32,
) -> PlaneSolverResult {
    for plane in planes.iter_mut() {
        plane.push = 0.0;
    }

    let mut delta = target;
    let mut iteration = 0u32;
    while iteration < max_iterations {
        let mut total_push = 0.0f32;
        for plane in planes.iter_mut() {
            // The slop lets the mover rest slightly inside a plane without jitter.
            let separation = plane.separation(delta) + slop;
            let mut push = -separation;

            // Accumulate and clamp so a plane only ever pushes outward, up to its limit.
            let accumulated = plane.push;
            plane.push = det_clamp(plane.push + push, 0.0, plane.push_limit);
            push = plane.push - accumulated;
            delta += push * plane.normal;

            total_push += push.abs();
        }
        if total_push < tolerance {
            break;
        }
        iteration += 1;
    }

    PlaneSolverResult {
        translation: delta,
        iterations: iteration,
    }
}

/// Remove the part of `vector` that points into each plane that pushed and clips velocity
/// (`b3ClipVector`): in slice order, for every plane with `push != 0` and `clip_velocity`,
/// `v = v - det_min(0, v . normal) * normal`.
pub fn clip_vector(vector: Vec3, planes: &[CollisionPlane]) -> Vec3 {
    let mut v = vector;
    for plane in planes {
        if plane.push == 0.0 || !plane.clip_velocity {
            continue;
        }
        v = v - det_min(0.0, v.dot(plane.normal)) * plane.normal;
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_plane_stops_downward_target() {
        let mut planes = [CollisionPlane::rigid(Vec3::Y, 0.0)];
        let r = solve_planes(Vec3::new(1.0, -1.0, 0.0), &mut planes, 20, 0.0, 1e-6);
        assert_eq!(r.translation, Vec3::new(1.0, 0.0, 0.0));
        assert_eq!(planes[0].push, 1.0);
        let v = clip_vector(Vec3::new(2.0, -3.0, 0.0), &planes);
        assert_eq!(v, Vec3::new(2.0, 0.0, 0.0));
    }

    #[test]
    fn plane_never_pulls() {
        let mut planes = [CollisionPlane::rigid(Vec3::Y, 0.0)];
        let r = solve_planes(Vec3::new(0.0, 2.0, 0.0), &mut planes, 20, 0.0, 1e-6);
        assert_eq!(r.translation, Vec3::new(0.0, 2.0, 0.0));
        assert_eq!(planes[0].push, 0.0);
        assert_eq!(
            clip_vector(Vec3::new(0.0, -1.0, 0.0), &planes),
            Vec3::new(0.0, -1.0, 0.0)
        );
    }

    #[test]
    fn overlap_is_pushed_out_to_the_slop() {
        let mut planes = [CollisionPlane::rigid(Vec3::X, 0.25)];
        let r = solve_planes(Vec3::ZERO, &mut planes, 20, 0.01, 1e-6);
        assert!((r.translation.x - 0.24).abs() < 1e-6);
    }

    #[test]
    fn push_limit_caps_the_push() {
        let mut planes = [CollisionPlane {
            push_limit: 0.5,
            ..CollisionPlane::rigid(Vec3::Y, 0.0)
        }];
        let r = solve_planes(Vec3::new(0.0, -2.0, 0.0), &mut planes, 20, 0.0, 1e-6);
        assert_eq!(r.translation.y, -1.5);
    }

    #[test]
    fn corner_converges_onto_both_planes() {
        let mut planes = [
            CollisionPlane::rigid(Vec3::X, 0.0),
            CollisionPlane::rigid(Vec3::new(0.0, 0.0, 1.0), 0.0),
        ];
        let r = solve_planes(Vec3::new(-1.0, 0.5, -1.0), &mut planes, 20, 0.0, 1e-6);
        assert_eq!(r.translation, Vec3::new(0.0, 0.5, 0.0));
        assert!(r.iterations < 20);
    }
}
