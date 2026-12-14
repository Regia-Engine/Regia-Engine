// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::collide::step::step_contacts` (ADR-14454).
//!
//! Module `source` holds a verbatim test-only copy of the response half of the reference collision
//! pass: `contact_direction`, `memo_contact`, `with_kept`, `resolve`, `resolve_contact`,
//! `add_impulse`, `speed_change` and the `collide` skeleton (gather, broad phase, volumes, memos,
//! sweeps, swept response, solver passes, fixed-body pass, collided reports, `max_depth`, ground).
//! Game branches are stubbed out: the stock model, persons, airborne bodies, held terrain contacts,
//! pair exemptions, contact memory, damage and boarding. The spawn grace stays, set per body by
//! the test.
//!
//! The copy calls the geometry port (`overlap`, `geom_of`, `GeomPool`, `body_cells`, `cell_of`,
//! `cell_key`), which `oracle_partner_collide_geometry.rs` already proves bit-identical to the
//! reference geometry. The reference's swept contact is not part of the base, so both sides use
//! the same stand-in sweep ([`stand_in_sweep`]: the overlap at the bodies' start positions). The
//! collided-report threshold is one value chosen here and passed to both sides.
//!
//! [`Generic`] is the test hook that reproduces the generic path through `ContactHooks`: the
//! moving/fixed response numbers, the spawn grace as `PairResponse::share`, hull models and the
//! stand-in sweep. Every case (at least 10 000 seeded crowds from `tests/support/rng.rs`) runs
//! three ticks on both sides and compares every position, velocity, per-pair touching flag,
//! impulse and removed speed, stats counter and collided report by `to_bits`. One documented
//! exception: where a float `min`/`max`/`clamp` returns a zero, std picks a host-dependent zero
//! sign while `regia_phys_core::float` returns `+0.0`, so zeros compare equal regardless of sign.

#[path = "support/rng.rs"]
mod rng;

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::pool::Geom;
use regia_phys_core::collide::response::{
    ContactHooks, ContactPolicy, PairOutcome, PairResponse, ResponseParams, ResponseRule, StepParams,
};
use regia_phys_core::collide::sat::{PairMemo, overlap};
use regia_phys_core::collide::shape::ColliderShape;
use regia_phys_core::collide::step::{ContactScratch, ContactStatics, step_contacts};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use rng::Rng;

/// The collided-report threshold (m²/s²) both sides use.
const COLLIDED_SPEED2: f32 = 9.0;

/// Moving-pair response numbers `(restitution, friction, keep)` both sides use.
const MOVING: (f32, f32, f32) = (0.35, 0.3, 0.0);
/// Fixed-pair response numbers `(restitution, friction, keep)` both sides use.
const FIXED: (f32, f32, f32) = (0.2, 0.45, 0.25);
/// Rest speed (m/s) both sides use.
const REST_SPEED: f32 = 1.0;
/// Tick length (s) between the oracle's ticks.
const DT: f32 = 1.0 / 30.0;

/// Geometry parameters reproducing the reference geometry bit for bit.
fn partner_fixture() -> ContactParams {
    ContactParams {
        cell: 16.0,
        separator_cache: true,
        edge_axes: false,
        up: Vec3::Y,
        collided_speed2: COLLIDED_SPEED2,
        limits: ContactLimits {
            max_body_cells: 4096,
            max_grid_cells: 1 << 20,
            max_candidate_pairs: 1 << 20,
            max_separators: 16,
            max_support_pairs: 64,
        },
        // The reference geometry classifies sphere-part feet with a `1e-4 * (1 + radius)` face
        // tolerance.
        sphere_face_slack: 1e-4,
    }
}

/// Response parameters reproducing the reference solver constants.
fn partner_response() -> ResponseParams {
    ResponseParams {
        solver_passes: 4,
        restitution: 0.2,
        friction: 0.3,
        keep: 0.0,
        rest_speed: 1.0,
        slop: 0.01,
        max_push: 2.0,
        vertical_normal: 0.7,
        min_horizontal: 0.25,
        fixed_body_mass: 1500.0,
        max_separator_pairs: 4096,
        rule: ResponseRule::Legacy,
        filter: Default::default(),
    }
}

fn partner_step() -> StepParams {
    StepParams {
        contact: partner_fixture(),
        response: partner_response(),
    }
}

/// Per-body test payload: the spawn grace flag and the hull model of a hull body.
#[derive(Clone, Debug)]
struct Extra {
    graced: bool,
    model: Option<Arc<CollisionModel>>,
}

/// A static test world: optional bounds and a sloped floor; `None` is the reference's "no ground"
/// (floor at `0`).
#[derive(Clone, Copy, Debug)]
struct Ground {
    bounds: [f32; 4],
    slope: (f32, f32),
    base: f32,
}

impl Ground {
    fn floor_after_motion(&self, from: Vec3, to: Vec3) -> f32 {
        let lift = if from.y > to.y { 0.02 } else { 0.0 };
        self.base + self.slope.0 * to.x + self.slope.1 * to.z + lift
    }
}

/// The statics of one case for the port.
struct Statics(Option<Ground>);

impl ContactStatics for Statics {
    fn bounds(&self) -> Option<[f32; 4]> {
        self.0.map(|g| g.bounds)
    }

    fn floor_after_motion(&self, from: Vec3, to: Vec3) -> f32 {
        self.0.map_or(0.0, |g| g.floor_after_motion(from, to))
    }
}

/// The sweep both sides use in place of the reference's swept contact: the overlap of the pair at
/// both bodies' start positions.
fn stand_in_sweep(
    a: &CollideBody<Extra>,
    ga: &Geom,
    b: &CollideBody<Extra>,
    gb: &Geom,
    memo: &mut PairMemo,
) -> Option<(Vec3, f32)> {
    let mut a0 = a.clone();
    let mut b0 = b.clone();
    a0.position = a.start;
    b0.position = b.start;
    let mut scratch = CollisionStats::default();
    overlap((&a0, ga), (&b0, gb), 0, &partner_fixture(), memo, &mut scratch)
}

/// The test hook reproducing the generic path through [`ContactHooks`].
#[derive(Default)]
struct Generic {
    outcomes: Vec<PairOutcome>,
}

impl ContactPolicy<Extra> for Generic {}

impl ContactHooks<Extra> for Generic {
    fn hull(&self, body: &CollideBody<Extra>) -> Option<Arc<CollisionModel>> {
        match body.shape {
            ColliderShape::Hull { .. } => body.user.model.clone(),
            _ => None,
        }
    }

    fn pair_response(
        &mut self,
        a: &CollideBody<Extra>,
        b: &CollideBody<Extra>,
        _base: PairResponse,
    ) -> PairResponse {
        let (e, friction, keep) = if a.moving && b.moving { MOVING } else { FIXED };
        let relief = 0.0f32;
        PairResponse {
            restitution: 1.0 - (1.0 - e) * (1.0 - relief),
            friction,
            keep,
            rest_speed: REST_SPEED,
            share: [!a.user.graced, !b.user.graced],
            enabled: true,
            custom: false,
        }
    }

    fn swept_overlap(
        &mut self,
        a: (&CollideBody<Extra>, &Geom),
        b: (&CollideBody<Extra>, &Geom),
        memo: &mut PairMemo,
        _params: &StepParams,
    ) -> Option<(Vec3, f32)> {
        stand_in_sweep(a.0, a.1, b.0, b.1, memo)
    }

    fn on_pair(&mut self, _bodies: &[CollideBody<Extra>], outcome: &PairOutcome) {
        self.outcomes.push(*outcome);
    }
}

#[allow(
    dead_code,
    clippy::all,
    clippy::disallowed_methods,
    reason = "verbatim reference copy under differential comparison (ADR-14454)"
)]
#[rustfmt::skip]
mod source {
    use std::sync::Arc;

    use regia_phys_core::arena::EntityId;
    use regia_phys_core::collide::broad::{body_cells as port_body_cells, cell_key, cell_of};
    use regia_phys_core::collide::pool::{Geom, GeomPool, geom_of, reference_point};
    use regia_phys_core::collide::sat::{OverlapMemo, PairMemo, overlap as port_overlap, position_bits};
    use regia_phys_core::collide::shape::{ColliderShape as Shape, bounds_of};
    use regia_phys_core::collide::{CollideBody, CollisionStats};
    use regia_phys_core::geom::CollisionModel;
    use regia_phys_core::linalg::Vec3;

    use super::{Extra, Ground, COLLIDED_SPEED2, FIXED, MOVING, REST_SPEED, partner_fixture, stand_in_sweep};

    pub const SOLVER_PASSES: usize = 4;
    pub const SLOP: f32 = 0.01;
    pub const MAX_PUSH: f32 = 2.0;
    pub const VERTICAL_NORMAL: f32 = 0.7;
    pub const MIN_HORIZONTAL: f32 = 0.25;
    pub const DEFAULT_MASS: f32 = 1500.0;
    pub const MAX_SEPARATOR_PAIRS: usize = 4096;
    pub const MAX_GRID_CELLS: usize = 1 << 20;
    pub const MAX_CANDIDATE_PAIRS: usize = 1 << 20;
    pub const STACK_DIRS: [(f32, f32); 8] = [
        (1.0, 0.0),
        (0.0, 1.0),
        (-1.0, 0.0),
        (0.0, -1.0),
        (0.70710677, 0.70710677),
        (-0.70710677, 0.70710677),
        (-0.70710677, -0.70710677),
        (0.70710677, -0.70710677),
    ];

    pub type Body = CollideBody<Extra>;

    fn sub(a: Vec3, b: Vec3) -> Vec3 { Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z) }
    fn add(a: Vec3, b: Vec3) -> Vec3 { Vec3::new(a.x + b.x, a.y + b.y, a.z + b.z) }
    fn scale(a: Vec3, s: f32) -> Vec3 { Vec3::new(a.x * s, a.y * s, a.z * s) }
    fn dot(a: Vec3, b: Vec3) -> f32 { a.x * b.x + a.y * b.y + a.z * b.z }
    fn body_cells(lo: [f32; 3], hi: [f32; 3]) -> Option<usize> {
        port_body_cells(lo, hi, 16.0, Vec3::Y, 4096)
    }
    fn separator_cache_enabled() -> bool { true }
    fn report_broadphase_limit() {}

    #[derive(Clone, Copy, Debug)]
    pub struct Contact {
        pub dir: Vec3,
        pub push: f32,
        pub vertical: bool,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct PairResponse {
        pub restitution: f32,
        pub friction: f32,
        pub keep: f32,
        pub rest_speed: f32,
    }

    /// The reference pass's results the oracle compares.
    #[derive(Debug, Default)]
    pub struct Outcome {
        pub stats: CollisionStats,
        pub touching: Vec<bool>,
        pub impulses: Vec<f32>,
        pub closings: Vec<f32>,
        pub events: Vec<(EntityId, EntityId, f32)>,
    }

    fn memo_contact(
        bodies: &[Body],
        geoms: &[Option<Geom>],
        ia: usize,
        ib: usize,
        memo: &mut PairMemo,
        stats: &mut CollisionStats,
    ) -> Option<Contact> {
        let (Some(ga), Some(gb)) = (&geoms[ia], &geoms[ib]) else { return None };
        let (a, b) = (&bodies[ia], &bodies[ib]);
        let at = position_bits(a.position, b.position);
        stats.narrow_tests += 1;
        let found = match memo.overlap {
            Some(m) if m.at == at => {
                stats.narrow_reused += 1;
                m.found
            }
            _ => {
                let found = port_overlap((a, ga), (b, gb), ia + ib, &partner_fixture(), memo, stats);
                memo.overlap = Some(OverlapMemo { at, found });
                found
            }
        };
        let (n, depth) = found?;
        Some(contact_direction(a, ga, b, gb, ia + ib, n, depth))
    }

    fn motion_contact(
        a: &Body,
        ga: &Geom,
        b: &Body,
        gb: &Geom,
        salt: usize,
        memo: &mut PairMemo,
    ) -> Option<Contact> {
        // Stand-in for the reference swept contact (shared with the port side).
        let (n, depth) = stand_in_sweep(a, ga, b, gb, memo)?;
        Some(contact_direction(a, ga, b, gb, salt, n, depth))
    }

    fn contact_direction(a: &Body, ga: &Geom, b: &Body, gb: &Geom, salt: usize, n: Vec3, depth: f32) -> Contact {
        // Stock branch and person rules stubbed: no stock model, no persons, nothing aloft.
        let (a_aloft, b_aloft) = (false, false);
        let slippery = false;
        if n.y.abs() > VERTICAL_NORMAL && !slippery {
            let (ra, rb) = (reference_point(a, ga), reference_point(b, gb));
            let off = sub(rb, ra);
            let across = (off.x * off.x + off.z * off.z).sqrt();
            if !(a.moving && b.moving) || a_aloft || b_aloft || off.y.abs() > across {
                let dir = Vec3::new(0.0, if n.y > 0.0 { 1.0 } else { -1.0 }, 0.0);
                return Contact { dir, push: depth / n.y.abs(), vertical: true };
            }
            let dir = if across > 1e-3 {
                Vec3::new(off.x / across, 0.0, off.z / across)
            } else {
                let (x, z) = STACK_DIRS[salt % STACK_DIRS.len()];
                Vec3::new(x, 0.0, z)
            };
            return Contact { dir, push: depth / MIN_HORIZONTAL, vertical: false };
        }
        let hl = (n.x * n.x + n.z * n.z).sqrt();
        if hl < MIN_HORIZONTAL {
            let (x, z) = STACK_DIRS[salt % STACK_DIRS.len()];
            return Contact { dir: Vec3::new(x, 0.0, z), push: depth / MIN_HORIZONTAL, vertical: false };
        }
        let dir = Vec3::new(n.x / hl, 0.0, n.z / hl);
        // Head-on path adjustment stubbed (persons only).
        Contact { dir, push: depth / hl.max(MIN_HORIZONTAL), vertical: false }
    }

    fn with_kept<R>(
        bodies: &mut [Body],
        a: usize,
        b: usize,
        keep: [bool; 2],
        f: impl FnOnce(&mut [Body]) -> R,
    ) -> R {
        if keep == [true, true] {
            return f(bodies);
        }
        let graced = [bodies[a].user.graced, bodies[b].user.graced];
        bodies[a].user.graced |= !keep[0];
        bodies[b].user.graced |= !keep[1];
        let out = f(bodies);
        [bodies[a].user.graced, bodies[b].user.graced] = graced;
        out
    }

    fn resolve(
        bodies: &mut [Body],
        geoms: &[Option<Geom>],
        ia: usize,
        ib: usize,
        response: PairResponse,
        memo: &mut PairMemo,
        stats: &mut CollisionStats,
    ) -> Option<(f32, f32)> {
        let c = memo_contact(bodies, geoms, ia, ib, memo, stats)?;
        Some(resolve_contact(bodies, ia, ib, c, MAX_PUSH, response))
    }

    fn resolve_contact(
        bodies: &mut [Body],
        ia: usize,
        ib: usize,
        c: Contact,
        max_push: f32,
        response: PairResponse,
    ) -> (f32, f32) {
        let (wa, wb) = (bodies[ia].inv_mass, bodies[ib].inv_mass);
        let total = wa + wb;
        if total <= 0.0 {
            return (0.0, 0.0);
        }
        let wa = if bodies[ia].user.graced { 0.0 } else { wa };
        let wb = if bodies[ib].user.graced { 0.0 } else { wb };
        let push = (c.push - SLOP).clamp(0.0, max_push);
        bodies[ia].position = sub(bodies[ia].position, scale(c.dir, push * wa / total));
        bodies[ib].position = add(bodies[ib].position, scale(c.dir, push * wb / total));
        let rel = sub(bodies[ia].velocity, bodies[ib].velocity);
        let closing = dot(rel, c.dir);
        // Stock velocity response stubbed (stock model only).
        let mut impulse = 0.0;
        if closing > 0.0 {
            let e = if closing > response.rest_speed { response.restitution } else { 0.0 };
            let j = (1.0 + e) * closing / total;
            impulse = j;
            bodies[ia].velocity = sub(bodies[ia].velocity, scale(c.dir, j * wa));
            bodies[ib].velocity = add(bodies[ib].velocity, scale(c.dir, j * wb));
            if !c.vertical {
                let tangent = Vec3::new(rel.x - c.dir.x * closing, 0.0, rel.z - c.dir.z * closing);
                let speed = dot(tangent, tangent).sqrt();
                if speed > 1e-6 {
                    let jt = (response.friction * j).min((1.0 - response.keep) * speed / total);
                    let t = scale(tangent, jt / speed);
                    bodies[ia].velocity = sub(bodies[ia].velocity, scale(t, wa));
                    bodies[ib].velocity = add(bodies[ib].velocity, scale(t, wb));
                }
            }
        }
        (impulse, closing.max(0.0))
    }

    fn add_impulse(bodies: &[Body], a: usize, b: usize, sum: f32, j: f32) -> f32 {
        if bodies[a].user.graced || bodies[b].user.graced { sum.max(j) } else { sum + j }
    }

    pub fn speed_change(body: &Body, impulse: f32) -> f32 {
        if body.moving { impulse * body.inv_mass } else { impulse / DEFAULT_MASS }
    }

    /// One reference collision pass over `entities` (the world's bodies in id order), writing the
    /// moving bodies' positions and velocities back.
    pub fn collide(entities: &mut [Body], ground: Option<&Ground>, pool: &mut GeomPool) -> Outcome {
        let mut out = Outcome::default();
        let mut bodies: Vec<Body> = Vec::new();
        let mut slot: Vec<usize> = Vec::new();
        for (index, e) in entities.iter().enumerate() {
            if matches!(e.shape, Shape::None) {
                continue;
            }
            let p = e.position;
            if !(p.x.is_finite() && p.y.is_finite() && p.z.is_finite()) {
                continue;
            }
            let start = e.start;
            let travel = sub(p, start);
            let sweep_budget = MAX_PUSH * SOLVER_PASSES as f32;
            let swept = |start: Vec3| {
                let (mut lo, mut hi) = bounds_of(p, &e.rotation, e.shape);
                let (old_lo, old_hi) = bounds_of(start, &e.rotation, e.shape);
                for k in 0..3 {
                    lo[k] = lo[k].min(old_lo[k]);
                    hi[k] = hi[k].max(old_hi[k]);
                }
                (lo, hi)
            };
            let start = if dot(travel, travel) <= sweep_budget * sweep_budget { start } else { p };
            let (lo, hi) = swept(start);
            if body_cells(lo, hi).is_none() {
                report_broadphase_limit();
                continue;
            }
            let mut body = e.clone();
            body.start = start;
            body.lo = lo;
            body.hi = hi;
            bodies.push(body);
            slot.push(index);
        }
        let mut stats = CollisionStats { bodies: bodies.len(), ..CollisionStats::default() };
        if !bodies.iter().any(|b| b.moving) {
            out.stats = stats;
            return out;
        }

        let mut cells: Vec<(u64, u32)> = Vec::new();
        for (i, b) in bodies.iter().enumerate() {
            let count = body_cells(b.lo, b.hi).unwrap_or(0);
            if cells.len().saturating_add(count) > MAX_GRID_CELLS {
                report_broadphase_limit();
                break;
            }
            let (x0, x1, z0, z1) = (cell_of(b.lo[0], 16.0), cell_of(b.hi[0], 16.0), cell_of(b.lo[2], 16.0), cell_of(b.hi[2], 16.0));
            for x in x0..=x1 {
                for z in z0..=z1 {
                    cells.push((cell_key(x, z), i as u32));
                }
            }
        }
        cells.sort_unstable();
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        'candidates: for (i, b) in bodies.iter().enumerate().filter(|(_, b)| b.moving) {
            let (x0, x1, z0, z1) = (cell_of(b.lo[0], 16.0), cell_of(b.hi[0], 16.0), cell_of(b.lo[2], 16.0), cell_of(b.hi[2], 16.0));
            for x in x0..=x1 {
                for z in z0..=z1 {
                    let key = cell_key(x, z);
                    let from = cells.partition_point(|c| c.0 < key);
                    for &(_, j) in cells[from..].iter().take_while(|c| c.0 == key) {
                        let j = j as usize;
                        let o = &bodies[j];
                        let overlap = (0..3).all(|a| b.lo[a] <= o.hi[a] && o.lo[a] <= b.hi[a]);
                        if j != i && overlap && (!o.moving || j > i) {
                            if pairs.len() >= MAX_CANDIDATE_PAIRS {
                                report_broadphase_limit();
                                break 'candidates;
                            }
                            pairs.push((i.min(j) as u32, i.max(j) as u32));
                        }
                    }
                }
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        // Pair exemptions stubbed (game rules).
        stats.pairs = pairs.len();

        let hull_of = |b: &Body| -> Option<Arc<CollisionModel>> {
            match b.shape {
                Shape::Hull { .. } => b.user.model.clone(),
                _ => None,
            }
        };
        let mut geoms = pool.take_slots(bodies.len());
        for &(a, b) in &pairs {
            for i in [a as usize, b as usize] {
                if geoms[i].is_none() {
                    let body = &bodies[i];
                    geoms[i] = Some(match (body.shape, hull_of(body)) {
                        (Shape::Hull { .. }, Some(model)) => {
                            Geom::parts(pool.hull(i, body.id, &model, &body.rotation, &mut stats))
                        }
                        (_, model) => geom_of(body, model.as_deref(), pool),
                    });
                }
            }
        }
        let mut memos = pool.take_memos();
        if memos.len() < pairs.len() {
            memos.resize_with(pairs.len(), PairMemo::default);
        }
        let cached = partner_fixture();
        let uncached = regia_phys_core::collide::ContactParams { separator_cache: false, ..cached };
        for (i, m) in memos[..pairs.len()].iter_mut().enumerate() {
            m.reset(if i < MAX_SEPARATOR_PAIRS && separator_cache_enabled() { &cached } else { &uncached });
        }

        let sweep_of = |bodies: &[Body], (a, b): (u32, u32), memo: &mut PairMemo| {
            let (a, b) = (a as usize, b as usize);
            let (Some(ga), Some(gb)) = (&geoms[a], &geoms[b]) else { return None };
            let c = motion_contact(&bodies[a], ga, &bodies[b], gb, a + b, memo)?;
            let separation = dot(sub(bodies[b].position, bodies[a].position), c.dir) + c.push;
            Some((c, separation))
        };
        let sweeps: Vec<_> =
            pairs.iter().zip(memos.iter_mut()).map(|(&pair, memo)| sweep_of(&bodies, pair, memo)).collect();
        let pair_response: Vec<PairResponse> = pairs
            .iter()
            .map(|&(a, b)| {
                let (ba, bb) = (&bodies[a as usize], &bodies[b as usize]);
                // Stock and person responses stubbed; contact-memory relief is zero.
                let (e, friction, keep) = if ba.moving && bb.moving { MOVING } else { FIXED };
                let relief = 0.0f32;
                PairResponse {
                    restitution: 1.0 - (1.0 - e) * (1.0 - relief),
                    friction,
                    keep,
                    rest_speed: REST_SPEED,
                }
            })
            .collect();
        let mut touching = vec![false; pairs.len()];
        let mut impulses = vec![0.0f32; pairs.len()];
        let mut closings = vec![0.0f32; pairs.len()];
        // Stock single-contact pass stubbed.
        let kept = vec![[true, true]; pairs.len()];
        let before: Vec<Vec3> = bodies.iter().map(|b| b.velocity).collect();
        for (k, (&(a, b), sweep)) in pairs.iter().zip(sweeps).enumerate() {
            let (a, b) = (a as usize, b as usize);
            if kept[k] == [false, false] {
                continue;
            }
            let Some((mut c, separation)) = sweep else { continue };
            c.push = separation - dot(sub(bodies[b].position, bodies[a].position), c.dir);
            if c.push > SLOP {
                let rewind = c.push;
                let (j, u) = with_kept(&mut bodies, a, b, kept[k], |bodies| {
                    resolve_contact(bodies, a, b, c, rewind, pair_response[k])
                });
                let sum = impulses[k];
                impulses[k] =
                    with_kept(&mut bodies, a, b, kept[k], |bodies| add_impulse(bodies, a, b, sum, j));
                closings[k] = closings[k].max(u);
                touching[k] = true;
            }
        }
        for pass in 0..SOLVER_PASSES {
            for (k, &(a, b)) in pairs.iter().enumerate() {
                let (a, b) = (a as usize, b as usize);
                if kept[k] == [false, false] {
                    continue;
                }
                let touched = with_kept(&mut bodies, a, b, kept[k], |bodies| {
                    resolve(bodies, &geoms, a, b, pair_response[k], &mut memos[k], &mut stats)
                });
                if pass == 0 && touched.is_some() {
                    touching[k] = true;
                }
                let (j, u) = touched.unwrap_or((0.0, 0.0));
                let sum = impulses[k];
                impulses[k] =
                    with_kept(&mut bodies, a, b, kept[k], |bodies| add_impulse(bodies, a, b, sum, j));
                closings[k] = closings[k].max(u);
            }
        }
        for (k, &(a, b)) in pairs.iter().enumerate() {
            let (a, b) = (a as usize, b as usize);
            if kept[k] != [false, false] && !(bodies[a].moving && bodies[b].moving) {
                let (j, u) = with_kept(&mut bodies, a, b, kept[k], |bodies| {
                    resolve(bodies, &geoms, a, b, pair_response[k], &mut memos[k], &mut stats)
                })
                .unwrap_or((0.0, 0.0));
                let sum = impulses[k];
                impulses[k] =
                    with_kept(&mut bodies, a, b, kept[k], |bodies| add_impulse(bodies, a, b, sum, j));
                closings[k] = closings[k].max(u);
            }
        }
        // Contact memory stubbed (game rule).
        stats.contacts = touching.iter().filter(|&&t| t).count();
        // Dying hulls, boarding and damage stubbed (game rules).
        for (k, &(a, b)) in pairs.iter().enumerate() {
            if impulses[k] <= 0.0 {
                continue;
            }
            let rel = sub(before[a as usize], before[b as usize]);
            let speed2 = dot(rel, rel);
            if speed2.is_finite() && speed2 > COLLIDED_SPEED2 {
                out.events.push((bodies[a as usize].id, bodies[b as usize].id, speed2));
            }
        }
        for (k, &(a, b)) in pairs.iter().enumerate() {
            if let Some(c) = memo_contact(&bodies, &geoms, a as usize, b as usize, &mut memos[k], &mut stats)
            {
                stats.max_depth = stats.max_depth.max(c.push);
            }
        }
        pool.recycle(&mut geoms);
        pool.put_slots(geoms);
        pool.put_memos(memos);

        for (i, body) in bodies.iter().enumerate().filter(|(_, b)| b.moving) {
            let e = &mut entities[slot[i]];
            let mut p = body.position;
            let mut v = body.velocity;
            if let Some(g) = ground {
                let [x0, x1, z0, z1] = g.bounds;
                if p.x < x0 || p.x > x1 {
                    p.x = p.x.clamp(x0, x1);
                    v.x = 0.0;
                }
                if p.z < z0 || p.z > z1 {
                    p.z = p.z.clamp(z0, z1);
                    v.z = 0.0;
                }
            }
            let floor = ground.map_or(0.0, |g| g.floor_after_motion(e.position, p));
            if p.y < floor {
                p.y = floor;
                v.y = v.y.max(0.0);
            }
            e.position = p;
            e.velocity = v;
        }
        out.stats = stats;
        out.touching = touching;
        out.impulses = impulses;
        out.closings = closings;
        out
    }
}

fn zero_safe(port: f32, orig: f32) -> bool {
    port.to_bits() == orig.to_bits() || (port == 0.0 && orig == 0.0) || (port.is_nan() && orig.is_nan())
}

fn vec_eq(port: Vec3, orig: Vec3) -> bool {
    zero_safe(port.x, orig.x) && zero_safe(port.y, orig.y) && zero_safe(port.z, orig.z)
}

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let (sy, cy) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.7);
    let (sp, cp) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.4);
    Basis3 {
        right: Vec3::new(cy, 0.0, -sy),
        up: Vec3::new(-sy * sp, cp, -cy * sp),
        front: Vec3::new(sy * cp, sp, cy * cp),
    }
}

fn make_model(rng: &mut Rng, n_parts: usize) -> CollisionModel {
    let params = HullParams::default();
    let mut parts = Vec::with_capacity(n_parts);
    for idx in 0..n_parts {
        let o = [
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 0.6,
            (rng.f32() * 2.0 - 1.0) * 1.5,
        ];
        let h = [
            0.3 + rng.f32() * 0.9,
            0.3 + rng.f32() * 0.6,
            0.3 + rng.f32() * 0.9,
        ];
        let mut pts = Vec::with_capacity(8);
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0f32, 1.0] {
                for sz in [-1.0f32, 1.0] {
                    pts.push([
                        o[0] + sx * h[0] + (rng.f32() - 0.5) * 0.1,
                        o[1] + sy * h[1] + (rng.f32() - 0.5) * 0.1,
                        o[2] + sz * h[2] + (rng.f32() - 0.5) * 0.1,
                    ]);
                }
            }
        }
        parts.push(ConvexPart::from_points(&format!("p{idx}"), &pts, &params).expect("convex part"));
    }
    CollisionModel::from_parts(parts).expect("model")
}

/// One seeded crowd: bodies in slice order (ids shuffled so id order differs from slice order),
/// and an optional ground.
fn crowd(rng: &mut Rng, models: &[Arc<CollisionModel>]) -> (Vec<CollideBody<Extra>>, Option<Ground>) {
    let n = rng.range(2..13usize);
    let span = 1.5 + rng.f32() * 4.0;
    let mut ids: Vec<u32> = (0..n as u32).map(|i| i * 3 + 1).collect();
    for i in (1..ids.len()).rev() {
        let j = rng.range(0..i + 1);
        ids.swap(i, j);
    }
    let mut bodies = Vec::with_capacity(n + 1);
    for (k, &index) in ids.iter().enumerate() {
        let rotation = rand_basis(rng);
        let mut model = None;
        let shape = match rng.range(0..4u32) {
            0 => ColliderShape::Sphere {
                radius: 0.4 + rng.f32() * 1.2,
            },
            1 => ColliderShape::Box {
                centre: [(rng.f32() - 0.5) * 0.4, rng.f32() * 0.3, (rng.f32() - 0.5) * 0.4],
                half: [
                    0.3 + rng.f32() * 1.2,
                    0.3 + rng.f32() * 0.8,
                    0.3 + rng.f32() * 1.2,
                ],
            },
            _ => {
                if rng.chance(0.8) {
                    model = Some(Arc::clone(&models[rng.range(0..models.len())]));
                }
                ColliderShape::Hull {
                    centre: [0.0, 0.0, 0.0],
                    radius: 4.2,
                    wall: 1.0,
                }
            }
        };
        let moving = k == 0 || rng.chance(0.75);
        let mass = 400.0 + rng.f32() * 4000.0;
        let position = Vec3::new(
            (rng.f32() * 2.0 - 1.0) * span,
            rng.f32() * 2.5,
            (rng.f32() * 2.0 - 1.0) * span,
        );
        let mut body = CollideBody::new(
            EntityId {
                index,
                generation: rng.range(0..3u32),
            },
            position,
            rotation,
            shape,
            mass,
            moving,
            Extra {
                graced: moving && rng.chance(0.12),
                model,
            },
        );
        if moving {
            let fast = if rng.chance(0.05) { 60.0 } else { 12.0 };
            body.velocity = Vec3::new(
                (rng.f32() * 2.0 - 1.0) * fast,
                (rng.f32() * 2.0 - 1.0) * 4.0,
                (rng.f32() * 2.0 - 1.0) * fast,
            );
        }
        bodies.push(body);
    }
    // A body that takes no part, last so both sides number the others the same way.
    match rng.range(0..10u32) {
        0 => {
            let mut b = bodies[0].clone();
            b.id = EntityId {
                index: 999,
                generation: 0,
            };
            b.position = Vec3::new(f32::NAN, 0.0, 0.0);
            bodies.push(b);
        }
        1 => {
            let mut b = bodies[0].clone();
            b.id = EntityId {
                index: 998,
                generation: 0,
            };
            b.shape = ColliderShape::None;
            bodies.push(b);
        }
        _ => {}
    }
    let ground = rng.chance(0.7).then(|| {
        let half = 3.0 + rng.f32() * 6.0;
        Ground {
            bounds: [-half, half, -half * 0.8, half * 1.1],
            slope: ((rng.f32() - 0.5) * 0.2, (rng.f32() - 0.5) * 0.2),
            base: rng.f32() * 0.5 - 0.25,
        }
    });
    (bodies, ground)
}

/// Move every moving body by its velocity for one tick (`start` = the old position), as the
/// caller of a collision pass does.
fn integrate(bodies: &mut [CollideBody<Extra>]) {
    for b in bodies.iter_mut().filter(|b| b.moving) {
        b.start = b.position;
        b.position += b.velocity.scale(DT);
        b.velocity -= Vec3::new(0.0, 9.81 * DT, 0.0);
    }
}

#[test]
fn oracle_step_contacts_matches_reference_on_seeded_crowds() {
    const CASES: u32 = 10_240;
    const TICKS: usize = 3;
    let mut model_rng = Rng::new(0x5011_7E40);
    let models: Vec<Arc<CollisionModel>> = (0..6)
        .map(|i| Arc::new(make_model(&mut model_rng, 1 + i % 3)))
        .collect();
    let params = partner_step();
    let mut totals = [0usize; 4];
    for case in 0..CASES {
        let mut rng = Rng::with_stream(0x0D6_5011_0000 + u64::from(case), 7);
        let (mut port, ground) = crowd(&mut rng, &models);
        let mut orig = port.clone();
        let statics = Statics(ground);
        let mut scratch = ContactScratch::new();
        let mut pool = regia_phys_core::collide::GeomPool::new();
        for tick in 0..TICKS {
            integrate(&mut port);
            integrate(&mut orig);
            let mut hooks = Generic::default();
            let stats = step_contacts(&mut port, &statics, &params, &mut hooks, &mut scratch);
            let src = source::collide(&mut orig, ground.as_ref(), &mut pool);
            let ctx = format!("case {case} tick {tick}");
            assert_eq!(stats.bodies, src.stats.bodies, "{ctx}: bodies");
            assert_eq!(stats.pairs, src.stats.pairs, "{ctx}: pairs");
            assert_eq!(stats.contacts, src.stats.contacts, "{ctx}: contacts");
            assert_eq!(stats.narrow_tests, src.stats.narrow_tests, "{ctx}: narrow_tests");
            assert_eq!(
                stats.narrow_reused, src.stats.narrow_reused,
                "{ctx}: narrow_reused"
            );
            assert_eq!(stats.axis_tests, src.stats.axis_tests, "{ctx}: axis_tests");
            assert_eq!(stats.axis_reused, src.stats.axis_reused, "{ctx}: axis_reused");
            assert_eq!(stats.hulls, src.stats.hulls, "{ctx}: hulls");
            assert_eq!(stats.hulls_kept, src.stats.hulls_kept, "{ctx}: hulls_kept");
            assert_eq!(
                stats.broadphase_limited, src.stats.broadphase_limited,
                "{ctx}: limited"
            );
            assert!(
                zero_safe(stats.max_depth, src.stats.max_depth),
                "{ctx}: max_depth"
            );
            assert_eq!(hooks.outcomes.len(), src.touching.len(), "{ctx}: pair count");
            for (k, o) in hooks.outcomes.iter().enumerate() {
                assert_eq!(o.touching, src.touching[k], "{ctx}: touching {k}");
                assert!(zero_safe(o.impulse, src.impulses[k]), "{ctx}: impulse {k}");
                assert!(zero_safe(o.removed_speed, src.closings[k]), "{ctx}: closing {k}");
            }
            let impacts: Vec<_> = scratch
                .impacts()
                .iter()
                .map(|i| (i.a, i.b, i.speed2.to_bits()))
                .collect();
            let events: Vec<_> = src.events.iter().map(|&(a, b, s)| (a, b, s.to_bits())).collect();
            assert_eq!(impacts, events, "{ctx}: collided reports");
            for (i, (p, o)) in port.iter().zip(&orig).enumerate() {
                if !o.position.x.is_finite() {
                    continue;
                }
                assert!(
                    vec_eq(p.position, o.position),
                    "{ctx}: body {i} position {:?} vs {:?}",
                    p.position,
                    o.position
                );
                assert!(
                    vec_eq(p.velocity, o.velocity),
                    "{ctx}: body {i} velocity {:?} vs {:?}",
                    p.velocity,
                    o.velocity
                );
            }
            totals[0] += stats.pairs;
            totals[1] += stats.contacts;
            totals[2] += scratch.impacts().len();
            totals[3] += stats.hulls_kept;
        }
    }
    // The crowds must exercise the paths under comparison.
    println!(
        "oracle step_contacts: {CASES} cases, pairs {} contacts {} impacts {} hulls kept {}",
        totals[0], totals[1], totals[2], totals[3]
    );
    assert!(totals[1] > CASES as usize, "too few contacts: {totals:?}");
    assert!(totals[2] > 100, "too few impacts: {totals:?}");
    assert!(totals[3] > 100, "too few kept hulls: {totals:?}");
}
