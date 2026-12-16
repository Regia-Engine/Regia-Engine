// SPDX-License-Identifier: MPL-2.0
//! Swept contact: the first time in a tick at which two bodies moving in straight lines touch
//! (ADR-14467).
//!
//! A discrete overlap test misses a fast body that starts on one side of a thin one and ends on the
//! other. [`swept_contact`] works in the frame of the second body: the first body's shape moves by the
//! relative travel `(a.position - a.start) - (b.position - b.start)` from its start, and the test
//! returns the entry normal and how deep the end of the move is past the entry point.
//!
//! - Sphere against sphere: the moving centre against a sphere of the summed radius
//!   ([`sphere_entry`]).
//! - Sphere against hull pieces: per piece, the earliest of the face planes pushed out by the radius,
//!   the vertex spheres and the edge cylinders ([`sphere_piece`]).
//! - Hull pieces against hull pieces: per piece pair, the separating-axis interval clipped over both
//!   pieces' face normals ([`pieces`]), with the face supports cached per pair in [`Supports`].
//!
//! A piece that already contains a body's `skip_in` point is skipped, so a body resting inside a
//! piece (a shot fired from within a hull, a craft parked in a bay) is not caught by it. Ties keep the
//! earlier piece in iteration order; every comparison is on `f32` in a fixed order.

use crate::collide::CollideBody;
use crate::collide::pair::sphere_part_with_face_slack;
use crate::collide::pool::{Apart, Geom, Skips, WorldPart, balls_meet_along, segment_part};
use crate::collide::sat::{Supports, least, support};
use crate::float::det_min;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, sqrt};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Tuning for [`swept_contact`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepParams {
    /// Metres a face contact's foot point may lie outside the piece's other face planes and still
    /// count as on the face (absorbs rounding at face edges, where the edge test takes over).
    pub face_slack: f32,
    /// A relative travel with squared length below this (square metres) is not swept: the discrete
    /// test handles a body that did not move.
    pub min_travel2: f32,
}

impl SweepParams {
    /// Neutral engine defaults: the face slack the discrete sphere-hull test uses for a unit piece,
    /// and a travel floor of a micrometre.
    pub const REGIA: SweepParams = SweepParams {
        face_slack: 1e-4,
        min_travel2: 1e-12,
    };
}

impl Default for SweepParams {
    #[inline]
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for SweepParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.face_slack.hash_into(mix);
        self.min_travel2.hash_into(mix);
    }
}

impl DetState for SweepParams {
    const STATE_TAG: [u8; 8] = *b"sweepp\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.face_slack);
        w.f32(self.min_travel2);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            face_slack: r.f32()?,
            min_travel2: r.f32()?,
        })
    }
}

/// One side of a swept pair: where the body started and ended the tick, its world-axis geometry, and
/// an optional world point whose containing pieces are skipped.
#[derive(Clone, Copy, Debug)]
pub struct Swept<'g> {
    /// Position at the start of the tick.
    pub start: Vec3,
    /// Position at the end of the tick.
    pub position: Vec3,
    /// Collision volume in world axes, relative to the body's position.
    pub geom: &'g Geom,
    /// Pieces of this body that contain this world point (taken relative to `position`) are not
    /// tested.
    pub skip_in: Option<Vec3>,
}

impl<'g> Swept<'g> {
    /// The swept side of `body` with geometry `geom` (as built for the body's current rotation).
    #[must_use]
    pub fn of<U>(body: &CollideBody<U>, geom: &'g Geom, skip_in: Option<Vec3>) -> Self {
        Self {
            start: body.start,
            position: body.position,
            geom,
            skip_in,
        }
    }
}

/// When a point at `q` moving by `d` (over `t` in `[0, 1]`) first enters the sphere of `radius`
/// about the origin, and the unit normal at entry pointing from the point into the sphere
/// (`-at / |at|`, the direction the point was moving into).
///
/// `None` when the point starts inside or on the sphere, does not move, moves away, misses, or
/// enters after `t = 1`. The entry time uses the cancellation-free root `c / (-b + sqrt(b^2 - a c))`.
#[must_use]
pub fn sphere_entry(q: Vec3, d: Vec3, radius: f32) -> Option<(f32, Vec3)> {
    let c = q.dot(q) - radius * radius;
    let a = d.dot(d);
    let b = q.dot(d);
    if c <= 0.0 || a <= 1e-12 || b >= 0.0 {
        return None;
    }
    let disc = b * b - a * c;
    if disc < 0.0 {
        return None;
    }
    let t = c / (-b + sqrt(disc));
    if !(0.0..=1.0).contains(&t) {
        return None;
    }
    let at = q + d.scale(t);
    let len = sqrt(at.dot(at));
    (len > 1e-6).then(|| (t, at.scale(-1.0 / len)))
}

/// Replace `best` with `hit` when `hit` is strictly earlier (the first of equal times is kept).
fn earlier(best: &mut Option<(f32, Vec3)>, hit: Option<(f32, Vec3)>) {
    if let Some(hit) = hit
        && best.is_none_or(|b| hit.0 < b.0)
    {
        *best = Some(hit);
    }
}

/// When a sphere of radius `r` whose centre starts at `q` and moves by `d` first touches convex
/// `part` (all relative to the part's body), with the unit contact normal pointing from the sphere
/// into the part (a face's inward normal at a face contact).
///
/// `None` when the padded segment misses the part, the sphere already overlaps it at the start, or
/// no face, vertex or edge is reached within the move. A face counts when the sphere's contact foot
/// lies within `face_slack` of every other face plane.
#[must_use]
pub fn sphere_piece(q: Vec3, d: Vec3, r: f32, part: &WorldPart, face_slack: f32) -> Option<(f32, Vec3)> {
    sphere_piece_with_sphere_face_slack(q, d, r, part, face_slack, 0.0)
}

/// [`sphere_piece`] with an explicit relative face-foot tolerance `sphere_face_slack` for the
/// initial-overlap check (`sphere_part_with_face_slack`). Passing `0.0` matches [`sphere_piece`]
/// bit for bit.
#[must_use]
pub fn sphere_piece_with_sphere_face_slack(
    q: Vec3,
    d: Vec3,
    r: f32,
    part: &WorldPart,
    face_slack: f32,
    sphere_face_slack: f32,
) -> Option<(f32, Vec3)> {
    segment_part(q, d, Vec3::ZERO, part, r)?;
    if sphere_part_with_face_slack(q, r, part, sphere_face_slack).is_some() {
        return None;
    }
    let mut best = None;
    for &(n, w) in &part.planes {
        let rate = n.dot(d);
        if rate >= 0.0 {
            continue;
        }
        let t = (w + r - n.dot(q)) / rate;
        if !(0.0..=1.0).contains(&t) {
            continue;
        }
        let foot = (q + d.scale(t)) - n.scale(r);
        if part.planes.iter().all(|&(m, u)| m.dot(foot) <= u + face_slack) {
            earlier(&mut best, Some((t, n.scale(-1.0))));
        }
    }
    for &v in &part.verts {
        earlier(&mut best, sphere_entry(q - v, d, r));
    }
    for &[i, j] in &part.edges {
        let (Some(&a), Some(&b)) = (part.verts.get(usize::from(i)), part.verts.get(usize::from(j))) else {
            continue;
        };
        let edge = b - a;
        let len2 = edge.dot(edge);
        if len2 <= 1e-12 {
            continue;
        }
        let aq = q - a;
        let perpendicular = |v: Vec3| v - edge.scale(v.dot(edge) / len2);
        if let Some((t, n)) = sphere_entry(perpendicular(aq), perpendicular(d), r) {
            let along = (aq + d.scale(t)).dot(edge) / len2;
            if (0.0..=1.0).contains(&along) {
                earlier(&mut best, Some((t, n)));
            }
        }
    }
    best
}

/// Clip the overlap interval `[enter, exit]` by one separating axis whose gap is `gap` at `t = 0`
/// and changes at `rate` per unit `t`; `false` when the interval is empty.
fn clip(gap: f32, rate: f32, n: Vec3, enter: &mut (f32, Vec3), exit: &mut f32) -> bool {
    if rate == 0.0 {
        return gap >= 0.0;
    }
    let t = -gap / rate;
    if rate > 0.0 {
        if t > enter.0 {
            *enter = (t, n);
        }
    } else {
        *exit = det_min(*exit, t);
    }
    enter.0 <= *exit
}

/// When convex piece `y` (its body at offset `rel` from `x`'s, moving by `d` over `t` in `[0, 1]`)
/// first touches convex piece `x`, by clipping the overlap interval over every face normal of both
/// pieces, with the face normal that entered last (pointing out of `x` toward `y`, or into `y`).
///
/// `sup` caches each axis's minimum projection (one entry per face of `x`, then one per face of
/// `y`, `NaN` = not yet computed; an empty slice computes every support). `None` when the pieces are
/// apart over the whole move, already overlap at `t = 0`, or meet after `t = 1`.
#[must_use]
pub fn pieces(x: &WorldPart, y: &WorldPart, rel: Vec3, d: Vec3, sup: &mut [f32]) -> Option<(f32, Vec3)> {
    let (mut enter, mut exit) = ((0.0f32, Vec3::ZERO), 1.0f32);
    for (axis, &(n, w)) in x.planes.iter().enumerate() {
        let min_y = support(sup, axis, || least(n, &y.verts));
        if !clip(w - n.dot(rel) - min_y, -n.dot(d), n, &mut enter, &mut exit) {
            return None;
        }
    }
    for (axis, &(n, w)) in y.planes.iter().enumerate() {
        let min_x = support(sup, x.planes.len() + axis, || least(n, &x.verts));
        if !clip(
            n.dot(rel) + w - min_x,
            n.dot(d),
            n.scale(-1.0),
            &mut enter,
            &mut exit,
        ) {
            return None;
        }
    }
    (enter.0 > 0.0 && enter.0 <= 1.0).then_some(enter)
}

/// The first contact between `a` and `b` over the tick: the unit normal at entry (pointing from `a`
/// into `b`, along the relative travel, so `a.position - normal * depth` backs `a` out to the
/// entry plane) and the depth `(1 - t) * (travel . normal)` by which the end of the relative
/// move lies past the entry point.
///
/// `None` when the relative travel is shorter than `sqrt(params.min_travel2)`, nothing is touched
/// during the move, or the move ends no deeper than the entry point. `supports` caches hull-hull
/// face supports per piece pair and must be cleared between body pairs.
#[must_use]
pub fn swept_contact(
    a: &Swept<'_>,
    b: &Swept<'_>,
    supports: &mut Supports,
    params: &SweepParams,
) -> Option<(Vec3, f32)> {
    swept_contact_with_face_slack(a, b, supports, params, 0.0)
}

/// [`swept_contact`] with an explicit `sphere_face_slack` forwarded to
/// [`sphere_piece_with_sphere_face_slack`] for the initial sphere-vs-part overlap guard. Passing
/// `0.0` matches [`swept_contact`] bit for bit.
#[must_use]
pub fn swept_contact_with_face_slack(
    a: &Swept<'_>,
    b: &Swept<'_>,
    supports: &mut Supports,
    params: &SweepParams,
    sphere_face_slack: f32,
) -> Option<(Vec3, f32)> {
    let da = a.position - a.start;
    let db = b.position - b.start;
    let travel = da - db;
    if travel.dot(travel) < params.min_travel2 {
        return None;
    }
    let hit = match (a.geom, b.geom) {
        (
            Geom::Sphere {
                offset: oa,
                radius: ra,
            },
            Geom::Sphere {
                offset: ob,
                radius: rb,
            },
        ) => sphere_entry((a.start + *oa) - (b.start + *ob), travel, ra + rb),
        (Geom::Sphere { offset, radius }, Geom::Parts(parts, _)) => {
            let q = (a.start + *offset) - b.start;
            let mut best = None;
            for p in parts {
                if b.skip_in.is_some_and(|s| p.contains(s - b.position)) {
                    continue;
                }
                earlier(
                    &mut best,
                    sphere_piece_with_sphere_face_slack(
                        q,
                        travel,
                        *radius,
                        p,
                        params.face_slack,
                        sphere_face_slack,
                    ),
                );
            }
            best
        }
        (Geom::Parts(..), Geom::Sphere { .. }) => {
            return swept_contact_with_face_slack(b, a, supports, params, sphere_face_slack)
                .map(|(n, depth)| (n.scale(-1.0), depth));
        }
        (Geom::Parts(pa, ball_a), Geom::Parts(pb, ball_b)) => {
            let rel = b.start - a.start;
            let d = travel.scale(-1.0);
            let apart = Apart::new(*ball_a, *ball_b, rel, d);
            if apart.as_ref().is_some_and(Apart::bodies) {
                return None;
            }
            let mut best = None;
            let skip_b = Skips::new(pb, b.skip_in, b.position);
            for (ix, x) in pa.iter().enumerate() {
                if apart.as_ref().is_some_and(|f| f.piece(x)) {
                    continue;
                }
                if a.skip_in.is_some_and(|s| x.contains(s - a.position)) {
                    continue;
                }
                for (iy, y) in pb.iter().enumerate() {
                    if balls_meet_along(x, y, rel, d) && !skip_b.has(iy) {
                        let sup = supports.of((ix, iy), x.planes.len() + y.planes.len());
                        earlier(&mut best, pieces(x, y, rel, d, sup));
                    }
                }
            }
            best
        }
    }?;
    let depth = (1.0 - hit.0) * travel.dot(hit.1);
    (depth > 0.0).then_some((hit.1, depth))
}
