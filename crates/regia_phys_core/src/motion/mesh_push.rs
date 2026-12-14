// SPDX-License-Identifier: MPL-2.0
//! Static mesh push-out and roof sweep: keeping a body out of a [`StaticTriSet`]'s walls and under its
//! roofs (ADR-14467).
//!
//! - [`push_out`] moves a body of radius `r` sideways out of wall triangles it overlaps (only the part
//!   of each wall between the body's foot and head counts, so a low kerb or a high lintel does not
//!   push), and lowers it under a walkable ceiling it has risen into.
//! - [`sweep_roofs`] stops a rising move at the first roof the body's head would pass, so a fast
//!   climb cannot end above a thin roof, and slides the rest of the move along the roof.
//!
//! The tuning is the set's own [`LayeredGroundParams`] (`step_up`, `head_clearance`, `wall_foot`,
//! `head_slop`, `roof_normal_epsilon`, `wall_passes`), so the queries that place a body on a floor
//! and the push that keeps it off a wall agree on what a step and a ceiling are. Candidates come from
//! [`StaticTriSet::within`] in ascending triangle order.
//!
//! [`LayeredGroundParams`]: crate::geom::tris::LayeredGroundParams

use crate::float::{det_clamp, det_max, det_min};
use crate::geom::poly2::{clip_slab, closest_xz};
use crate::geom::tris::StaticTriSet;
use crate::linalg::{Vec3, sqrt};

/// A wall whose top is at most this far (metres) above the body's step height is a step the body
/// walks onto, not a wall it is pushed away from.
pub const WALL_TOP_SLACK: f32 = 1e-3;

/// Below this horizontal distance (metres) from a wall the push direction comes from the wall's
/// normal instead of the direction to its nearest point.
pub const PUSH_DIR_MIN: f32 = 1e-5;

fn v3(a: [f32; 3]) -> Vec3 {
    Vec3::new(a[0], a[1], a[2])
}

/// Push a body at `p` (its foot point) with horizontal radius `r` out of the walls of `set`, and
/// lower it under walkable ceilings it overlaps; velocity `v` loses its part into each wall and its
/// upward part under a ceiling.
///
/// `floor_y` is the floor under the body: walls whose top is within a step of it are walked onto,
/// and a ceiling never pushes the body below it. Runs `wall_passes` passes over the candidates
/// within `r` of the start so a body wedged between two walls settles between them. `scratch` is
/// reused for the candidate list.
pub fn push_out(
    set: &StaticTriSet,
    p: &mut Vec3,
    v: &mut Vec3,
    r: f32,
    floor_y: f32,
    scratch: &mut Vec<u32>,
) {
    let params = set.params();
    set.within(p.x - r, p.z - r, p.x + r, p.z + r, scratch);
    for _ in 0..params.wall_passes {
        for &i in scratch.iter() {
            let Some(t) = set.triangle(i) else {
                continue;
            };
            if t.is_walkable() {
                let low = if t.is_floor() { p.y + params.step_up } else { p.y };
                if let Some(h) = set.height_on(t, p.x, p.z)
                    && h > low
                    && h < p.y + params.head_clearance
                {
                    p.y = det_max(h - params.head_clearance, floor_y);
                    v.y = det_min(v.y, 0.0);
                }
                continue;
            }
            if t.hi()[1] <= floor_y + params.step_up + WALL_TOP_SLACK {
                continue;
            }
            let (y0, y1) = (p.y - params.wall_foot, p.y + params.head_clearance);
            if t.hi()[1] < y0 || t.lo()[1] >= y1 - params.head_slop {
                continue;
            }
            let poly = clip_slab(&t.corners(), y0, y1);
            if poly.len() < 2 {
                continue;
            }
            let (dist, q) = closest_xz(&poly, p.x, p.z);
            if dist >= r {
                continue;
            }
            let (dx, dz) = if dist > PUSH_DIR_MIN {
                ((p.x - q.0) / dist, (p.z - q.1) / dist)
            } else {
                let n = v3(t.normal());
                let side = if n.dot(*p - v3(t.a())) < 0.0 { -1.0 } else { 1.0 };
                let (hx, hz) = (n.x * side, n.z * side);
                let hl = sqrt(hx * hx + hz * hz);
                if hl < 1e-6 {
                    continue;
                }
                (hx / hl, hz / hl)
            };
            let push = r - dist;
            p.x += dx * push;
            p.z += dz * push;
            let into = v.x * dx + v.z * dz;
            if into < 0.0 {
                v.x -= dx * into;
                v.z -= dz * into;
            }
        }
    }
}

/// Stop a move from `from` to `p` at the first roof of `set` the body's head (`head_clearance` above
/// its foot) would rise through, then slide the rest of the move along that roof; `v` loses its
/// part into the roof.
///
/// Roofs are down-facing triangles and walkable floors more than a step above the body. The move is
/// cut at the time the head reaches the roof plane, and only when that point lies over the
/// triangle; the earliest roof wins and the first of equal times is kept. A body that starts above
/// a roof, or moves away from it, is never pulled through it.
pub fn sweep_roofs(set: &StaticTriSet, from: Vec3, p: &mut Vec3, v: &mut Vec3, scratch: &mut Vec<u32>) {
    let params = set.params();
    set.within(
        det_min(from.x, p.x),
        det_min(from.z, p.z),
        det_max(from.x, p.x),
        det_max(from.z, p.z),
        scratch,
    );
    let d = *p - from;
    let mut first: Option<(f32, Vec3)> = None;
    for &i in scratch.iter() {
        let Some(t) = set.triangle(i) else {
            continue;
        };
        let n = v3(t.normal());
        if !t.is_floor() && n.y >= -params.roof_normal_epsilon {
            continue;
        }
        let gap = n.dot(v3(t.a()) - from) / n.y;
        if gap <= if t.is_floor() { params.step_up } else { 0.0 } {
            continue;
        }
        let rise = n.dot(d) / n.y;
        if rise <= 0.0 {
            continue;
        }
        let time = det_clamp(det_max(gap - params.head_clearance, 0.0) / rise, 0.0, 1.0);
        let contact = from + d.scale(time);
        if rise < gap - params.head_clearance
            || set.height_on(t, contact.x, contact.z).is_none()
            || first.is_some_and(|(at, _)| time >= at)
        {
            continue;
        }
        let up = if n.y < 0.0 { n.scale(-1.0) } else { n };
        first = Some((time, up));
    }
    if let Some((time, up)) = first {
        let contact = from + d.scale(time);
        let remaining = d.scale(1.0 - time);
        *p = contact + (remaining - up.scale(det_max(remaining.dot(up), 0.0)));
        let into = det_max(v.dot(up), 0.0);
        *v -= up.scale(into);
    }
}
