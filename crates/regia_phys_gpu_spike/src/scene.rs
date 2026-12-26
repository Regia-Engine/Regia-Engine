// SPDX-License-Identifier: MPL-2.0
//! Debris bodies for the spike. A sphere uses `extent[0]` as its radius. A box uses `extent`
//! as per-axis half extents.

use crate::aabb::Aabb;

/// One moving sphere or box.
///
/// `kind` 0 is a sphere. `kind` 1 is a box. Other values are treated as a box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisBody {
    /// Center before this step.
    pub center: [f32; 3],
    /// Sphere radius in `x`, or box half extents.
    pub extent: [f32; 3],
    /// Units of center per unit `dt`.
    pub velocity: [f32; 3],
    /// 0 sphere, 1 box.
    pub kind: u32,
}

/// Axis-aligned bounds of `body` at its current center.
///
/// A sphere expands `extent[0]` on every axis. A box expands `extent` per axis.
#[must_use]
pub fn bounds_of(body: &DebrisBody) -> Aabb {
    if body.kind == 0 {
        Aabb::from_sphere(body.center, body.extent[0])
    } else {
        Aabb::from_box(body.center, body.extent)
    }
}

/// Move each center by `velocity * dt`, x then y then z.
///
/// The operation on axis `k` is `center[k] = center[k] + velocity[k] * dt`.
pub fn integrate_centers(bodies: &mut [DebrisBody], dt: f32) {
    for body in bodies {
        let velocity = body.velocity;
        for (center, speed) in body.center.iter_mut().zip(velocity) {
            *center += speed * dt;
        }
    }
}

/// Domain of the centers. An empty list returns `[0, 1]` on each axis.
///
/// The low and high of an axis are the min and max of that component. Equal centers stay
/// equal; the Morton quantizer widens a zero span itself.
#[must_use]
pub fn center_bounds(bodies: &[DebrisBody]) -> ([f32; 3], [f32; 3]) {
    let Some(first) = bodies.first() else {
        return ([0.0; 3], [1.0; 3]);
    };
    let mut lo = first.center;
    let mut hi = first.center;
    for body in bodies.iter().skip(1) {
        for ((low, high), center) in lo.iter_mut().zip(hi.iter_mut()).zip(body.center) {
            *low = low.min(center);
            *high = high.max(center);
        }
    }
    (lo, hi)
}

/// `n` spheres and boxes in a cube whose volume is about `0.55 * n`.
///
/// Positions and velocities come from a fixed xorshift, so the same `(n, seed)` is the same
/// scene. Even indices are spheres of radius 0.45. Odd indices are boxes with half extents
/// `(0.38, 0.36, 0.40)`. The cube side is `max(cbrt(0.55 * n), 1)`, which keeps a body near
/// a handful of neighbors instead of overlapping the whole set.
#[must_use]
pub fn scattered(n: usize, seed: u32) -> Vec<DebrisBody> {
    let side = (0.55 * n as f32).cbrt().max(1.0);
    let mut state = seed.max(1);
    let mut bodies = Vec::with_capacity(n);
    for i in 0..n {
        let center = [
            unit(&mut state) * side,
            unit(&mut state) * side,
            unit(&mut state) * side,
        ];
        let velocity = [
            (unit(&mut state) - 0.5) * 0.2,
            (unit(&mut state) - 0.5) * 0.2,
            (unit(&mut state) - 0.5) * 0.2,
        ];
        let (kind, extent) = if i.is_multiple_of(2) {
            (0, [0.45, 0.0, 0.0])
        } else {
            (1, [0.38, 0.36, 0.40])
        };
        bodies.push(DebrisBody {
            center,
            extent,
            velocity,
            kind,
        });
    }
    bodies
}

/// Unit float from the top 24 bits, which are exact in f32.
fn unit(state: &mut u32) -> f32 {
    let bits = xorshift(state) >> 8;
    (bits as f32) / 16_777_216.0
}

fn xorshift(state: &mut u32) -> u32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    x
}
