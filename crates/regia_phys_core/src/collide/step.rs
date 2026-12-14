// SPDX-License-Identifier: MPL-2.0
//! The hookable contact step: one entry point, [`step_contacts`], that gathers swept bounds, runs
//! the broad and narrow phases, resolves every contact with the generic impulse response, applies
//! the static world bounds and floor, and reports every contact as a
//! [`ContactRecord`].
//!
//! Game rules reach the step only through [`ContactHooks`]. All state the step keeps between calls
//! is in [`ContactScratch`], which is derived scratch: it is never hashed or snapshotted, and a
//! fresh scratch gives bit-identical results to a reused one.

use std::convert::Infallible;
use std::marker::PhantomData;

use crate::arena::EntityId;
use crate::collide::broad::{SortedCellBroadphase, body_cells};
use crate::collide::pair::PairContact;
use crate::collide::pool::{Geom, GeomPool, geom_of, reference_point};
use crate::collide::response::hooks::{ContactHooks, PairOutcome};
use crate::collide::response::record::{ContactImpact, ContactRecord, sort_records};
use crate::collide::response::solver::{
    ContactQuery, ContactSolver, PairResponse, StepParams, add_impulse, resolve_contact,
};
use crate::collide::sat::{PairMemo, memo_overlap};
use crate::collide::shape::{ColliderShape, bounds_of};
use crate::collide::{CollideBody, CollisionStats, ContactParams};
use crate::float::{det_clamp, det_max, det_min};
use crate::linalg::Vec3;

/// The static world a step clamps moving bodies to: horizontal bounds and a floor.
///
/// Both use the world `x`/`z` plane and the `y` height, whatever [`ContactParams::up`] is.
pub trait ContactStatics {
    /// The world's horizontal bounds `[x0, x1, z0, z1]`, or `None` for an unbounded world.
    fn bounds(&self) -> Option<[f32; 4]> {
        None
    }

    /// The floor height under `to` for a body that moved from `from` to `to` this step.
    fn floor_after_motion(&self, from: Vec3, to: Vec3) -> f32 {
        let _ = (from, to);
        f32::NEG_INFINITY
    }
}

/// No static world: no bounds and no floor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoStatics;

impl ContactStatics for NoStatics {}

/// The first contact one pair had this step, for its [`ContactRecord`].
#[derive(Clone, Copy, Debug)]
struct FirstContact {
    contact: PairContact,
    point: Vec3,
}

/// Reusable buffers of [`step_contacts`] and the last step's reports. Never hashed or
/// snapshotted.
#[derive(Debug, Default)]
pub struct ContactScratch {
    pool: GeomPool,
    broad: Option<SortedCellBroadphase>,
    pairs: Vec<(u32, u32)>,
    sweeps: Vec<Option<(PairContact, f32)>>,
    responses: Vec<PairResponse>,
    touching: Vec<bool>,
    impulses: Vec<f32>,
    closings: Vec<f32>,
    first: Vec<Option<FirstContact>>,
    before: Vec<Vec3>,
    ids: Vec<EntityId>,
    entry: Vec<Vec3>,
    active: Vec<bool>,
    records: Vec<ContactRecord>,
    impacts: Vec<ContactImpact>,
}

impl ContactScratch {
    /// Empty scratch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The last step's contacts, sorted by `(a, b)` id.
    #[must_use]
    pub fn records(&self) -> &[ContactRecord] {
        &self.records
    }

    /// The last step's impacts above [`ContactParams::collided_speed2`], in pair order.
    #[must_use]
    pub fn impacts(&self) -> &[ContactImpact] {
        &self.impacts
    }

    /// The last step's broad-phase pairs that passed the filters, as body index pairs.
    #[must_use]
    pub fn pairs(&self) -> &[(u32, u32)] {
        &self.pairs
    }

    fn broadphase(&mut self, params: &ContactParams) -> &mut SortedCellBroadphase {
        let fresh = SortedCellBroadphase::from_params(params);
        let same = self.broad.as_ref().is_some_and(|b| {
            b.cell_size().to_bits() == fresh.cell_size().to_bits()
                && b.up_axis() == fresh.up_axis()
                && b.limits() == fresh.limits()
        });
        if !same {
            self.broad = Some(fresh);
        }
        self.broad
            .get_or_insert_with(|| SortedCellBroadphase::from_params(params))
    }
}

/// The contact of an overlapping pair `(ia, ib)` at the bodies' current positions, from the
/// pair's memoised narrow phase and the hooks' direction policy.
#[allow(
    clippy::too_many_arguments,
    reason = "the narrow phase needs the bodies, volumes, pair, memo, settings, counters and policy"
)]
fn memo_contact<U, H: ContactHooks<U> + ?Sized>(
    bodies: &[CollideBody<U>],
    geoms: &[Option<Geom>],
    ia: usize,
    ib: usize,
    params: &StepParams,
    memo: &mut PairMemo,
    stats: &mut CollisionStats,
    hooks: &H,
) -> Option<PairContact> {
    let (normal, depth) = memo_overlap(bodies, geoms, ia, ib, &params.contact, memo, stats)?;
    let (Some(ga), Some(gb)) = (&geoms[ia], &geoms[ib]) else {
        return None;
    };
    let q = ContactQuery {
        a: (&bodies[ia], ga),
        b: (&bodies[ib], gb),
        salt: ia + ib,
        normal,
        depth,
    };
    Some(hooks.direction(&q, params))
}

/// The midpoint of the pair's reference points.
fn contact_point<U>(bodies: &[CollideBody<U>], geoms: &[Option<Geom>], ia: usize, ib: usize) -> Vec3 {
    match (&geoms[ia], &geoms[ib]) {
        (Some(ga), Some(gb)) => {
            (reference_point(&bodies[ia], ga) + reference_point(&bodies[ib], gb)).scale(0.5)
        }
        _ => (bodies[ia].position + bodies[ib].position).scale(0.5),
    }
}

/// Resolve every contact among `bodies` once, in place.
///
/// Each body's `position` is where its motion this step left it and `start` where the step began.
/// The step runs, in this order:
///
/// 1. **Gather.** A body with [`ColliderShape::None`] or a non-finite position takes no part.
///    Every other body's `lo`/`hi` become the union of its bounds at `position` and at `start`;
///    when `|position - start| > max_push · solver_passes` the move is longer than the solver
///    can correct and `start` is reset to `position` first. A body whose box spans too many grid
///    cells takes no part either. A body that takes no part gets an empty box (`lo = +inf`,
///    `hi = -inf`) and keeps its velocity and position. With no moving body taking part the step
///    returns at once.
/// 2. **Pairs.** The [`SortedCellBroadphase`] pairs, then [`PairFilter`] and
///    [`ContactHooks::allow_pair`].
/// 3. **Volumes and memos.** One narrow-phase [`Geom`] per paired body (a hull from
///    [`ContactHooks::hull`]); one [`PairMemo`] per pair, with a separating-axis cache for the
///    first `max_separator_pairs` pairs.
/// 4. **Sweeps.** [`ContactHooks::swept_overlap`] per pair, turned into a contact by
///    [`ContactPolicy::direction`]; then [`ContactHooks::pair_response`] per pair.
/// 5. **Swept response.** Each pair with a sweep whose remaining crossing exceeds `slop` is pushed
///    back by the whole crossing ([`resolve_contact`] with `max_push` = the crossing).
/// 6. **Solver.** `solver_passes` passes over every pair, then one more over the pairs with a
///    fixed body, each resolving the current overlap with `max_push`.
/// 7. **Finish.** [`ContactHooks::on_pair`] per pair; the impacts; [`CollisionStats::max_depth`]
///    from the final overlaps; the records.
/// 8. **Statics.** Each moving body taking part is clamped into [`ContactStatics::bounds`] (its
///    velocity along a clamped axis set to `0`) and lifted to
///    [`ContactStatics::floor_after_motion`] (its downward velocity removed).
///
/// Pairs are `(lower index, higher index)` and the tie-break salt of a pair is the sum of its two
/// body indices in `bodies`.
///
/// [`PairFilter`]: crate::collide::response::PairFilter
/// [`ContactPolicy::direction`]: crate::collide::response::ContactPolicy::direction
pub fn step_contacts<U, S, H>(
    bodies: &mut [CollideBody<U>],
    statics: &S,
    params: &StepParams,
    hooks: &mut H,
    scratch: &mut ContactScratch,
) -> CollisionStats
where
    S: ContactStatics + ?Sized,
    H: ContactHooks<U> + ?Sized,
{
    let _span = tracing::trace_span!("collide_step_contacts", bodies = bodies.len()).entered();
    let rp = &params.response;
    let cp = &params.contact;
    scratch.records.clear();
    scratch.impacts.clear();
    scratch.pairs.clear();

    // Gather.
    let budget = rp.max_push * rp.solver_passes as f32;
    scratch.active.clear();
    scratch.entry.clear();
    let mut stats = CollisionStats::default();
    let mut any_moving = false;
    // A finite body too large for the grid is skipped like the broad phase skips it, and still
    // reports the limit; a body without a shape or position simply takes no part.
    let mut oversized = false;
    for body in bodies.iter_mut() {
        let p = body.position;
        scratch.entry.push(p);
        let finite = p.x.is_finite() && p.y.is_finite() && p.z.is_finite();
        let mut active = finite && !matches!(body.shape, ColliderShape::None);
        if active {
            let travel = p - body.start;
            if travel.dot(travel) > budget * budget {
                body.start = p;
            }
            let (mut lo, mut hi) = bounds_of(p, &body.rotation, body.shape);
            let (old_lo, old_hi) = bounds_of(body.start, &body.rotation, body.shape);
            for k in 0..3 {
                lo[k] = det_min(lo[k], old_lo[k]);
                hi[k] = det_max(hi[k], old_hi[k]);
            }
            active = body_cells(lo, hi, cp.cell, cp.up, cp.limits.max_body_cells).is_some();
            oversized |= !active;
            (body.lo, body.hi) = (lo, hi);
        }
        if !active {
            body.lo = [f32::INFINITY; 3];
            body.hi = [f32::NEG_INFINITY; 3];
        }
        scratch.active.push(active);
        if active {
            stats.bodies += 1;
            any_moving |= body.moving;
        }
    }
    if !any_moving {
        stats.broadphase_limited = oversized;
        return stats;
    }

    // Pairs. Inactive bodies carry inverted bounds, which the broad phase would count as rejected
    // input; they are passed as absent instead.
    let mut pairs = std::mem::take(&mut scratch.pairs);
    let active = std::mem::take(&mut scratch.active);
    scratch.broadphase(cp).collect_with(
        bodies.len(),
        |i| active[i].then(|| (bodies[i].lo, bodies[i].hi, bodies[i].moving)),
        &mut pairs,
        &mut stats,
    );
    scratch.active = active;
    stats.broadphase_limited |= oversized;
    let filter = rp.filter;
    pairs.retain(|&(a, b)| {
        let (ba, bb) = (&bodies[a as usize], &bodies[b as usize]);
        filter.passes(
            hooks.layers(ba),
            hooks.layers(bb),
            hooks.age_ticks(ba),
            hooks.age_ticks(bb),
        ) && hooks.allow_pair(ba, bb)
    });
    stats.pairs = pairs.len();
    let count = pairs.len();

    // Volumes and memos.
    let pool = &mut scratch.pool;
    let mut geoms = pool.take_slots(bodies.len());
    for &(a, b) in &pairs {
        for i in [a as usize, b as usize] {
            if geoms[i].is_none() {
                let body = &bodies[i];
                let model = hooks.hull(body);
                geoms[i] = Some(match (body.shape, model) {
                    (ColliderShape::Hull { .. }, Some(model)) => {
                        Geom::parts(pool.hull(i, body.id, &model, &body.rotation, &mut stats))
                    }
                    (_, model) => geom_of(body, model.as_deref(), pool),
                });
            }
        }
    }
    let mut memos = pool.take_memos();
    if memos.len() < count {
        memos.resize_with(count, PairMemo::default);
    }
    let uncached = ContactParams {
        separator_cache: false,
        ..*cp
    };
    for (i, m) in memos[..count].iter_mut().enumerate() {
        m.reset(if i < rp.max_separator_pairs as usize {
            cp
        } else {
            &uncached
        });
    }

    // Sweeps and pair responses.
    scratch.sweeps.clear();
    for (k, &(a, b)) in pairs.iter().enumerate() {
        let (a, b) = (a as usize, b as usize);
        let sweep = match (&geoms[a], &geoms[b]) {
            (Some(ga), Some(gb)) => hooks
                .swept_overlap((&bodies[a], ga), (&bodies[b], gb), &mut memos[k], params)
                .map(|(normal, depth)| {
                    let q = ContactQuery {
                        a: (&bodies[a], ga),
                        b: (&bodies[b], gb),
                        salt: a + b,
                        normal,
                        depth,
                    };
                    let c = hooks.direction(&q, params);
                    let separation = (bodies[b].position - bodies[a].position).dot(c.dir) + c.push;
                    (c, separation)
                }),
            _ => None,
        };
        scratch.sweeps.push(sweep);
    }
    let base = rp.base_response();
    scratch.responses.clear();
    for &(a, b) in &pairs {
        let r = hooks.pair_response(&bodies[a as usize], &bodies[b as usize], base);
        scratch.responses.push(r);
    }
    scratch.touching.clear();
    scratch.touching.resize(count, false);
    scratch.impulses.clear();
    scratch.impulses.resize(count, 0.0);
    scratch.closings.clear();
    scratch.closings.resize(count, 0.0);
    scratch.first.clear();
    scratch.first.resize(count, None);
    scratch.before.clear();
    scratch.before.extend(bodies.iter().map(|b| b.velocity));
    // The reports name the ids the step paired, even if a custom response rewrites `id`.
    scratch.ids.clear();
    scratch.ids.extend(bodies.iter().map(|b| b.id));

    // Swept response.
    for (k, &(a, b)) in pairs.iter().enumerate() {
        let (a, b) = (a as usize, b as usize);
        let response = scratch.responses[k];
        if !response.enabled {
            continue;
        }
        let Some((mut c, separation)) = scratch.sweeps[k] else {
            continue;
        };
        c.push = separation - (bodies[b].position - bodies[a].position).dot(c.dir);
        if c.push > rp.slop {
            if scratch.first[k].is_none() {
                scratch.first[k] = Some(FirstContact {
                    contact: c,
                    point: contact_point(bodies, &geoms, a, b),
                });
            }
            let rewind = c.push;
            let (j, u) = resolve_contact(bodies, (a, b), c, rewind, response, params, hooks);
            scratch.impulses[k] = add_impulse(response.share, scratch.impulses[k], j);
            scratch.closings[k] = det_max(scratch.closings[k], u);
            scratch.touching[k] = true;
        }
    }

    // Solver passes, then the pairs with a fixed body once more.
    let mut solve = |k: usize, bodies: &mut [CollideBody<U>], stats: &mut CollisionStats, hooks: &mut H| {
        let (a, b) = (pairs[k].0 as usize, pairs[k].1 as usize);
        let response = scratch.responses[k];
        let c = memo_contact(bodies, &geoms, a, b, params, &mut memos[k], stats, hooks)?;
        if scratch.first[k].is_none() {
            scratch.first[k] = Some(FirstContact {
                contact: c,
                point: contact_point(bodies, &geoms, a, b),
            });
        }
        let (j, u) = resolve_contact(bodies, (a, b), c, rp.max_push, response, params, hooks);
        scratch.impulses[k] = add_impulse(response.share, scratch.impulses[k], j);
        scratch.closings[k] = det_max(scratch.closings[k], u);
        Some(())
    };
    for pass in 0..rp.solver_passes {
        for k in 0..count {
            if !scratch.responses[k].enabled {
                continue;
            }
            let touched = solve(k, bodies, &mut stats, hooks).is_some();
            if pass == 0 && touched {
                scratch.touching[k] = true;
            }
        }
    }
    for (k, &(a, b)) in pairs.iter().enumerate() {
        let (a, b) = (a as usize, b as usize);
        if scratch.responses[k].enabled && !(bodies[a].moving && bodies[b].moving) {
            let _ = solve(k, bodies, &mut stats, hooks);
        }
    }

    // Finish.
    for (k, &(a, b)) in pairs.iter().enumerate() {
        let (a, b) = (a as usize, b as usize);
        let outcome = PairOutcome {
            a,
            b,
            touching: scratch.touching[k],
            impulse: scratch.impulses[k],
            removed_speed: scratch.closings[k],
            response: scratch.responses[k],
        };
        hooks.on_pair(bodies, &outcome);
    }
    stats.contacts = scratch.touching.iter().filter(|&&t| t).count();
    for (k, &(a, b)) in pairs.iter().enumerate() {
        if scratch.impulses[k] <= 0.0 {
            continue;
        }
        let (a, b) = (a as usize, b as usize);
        let rel = scratch.before[a] - scratch.before[b];
        let speed2 = rel.dot(rel);
        if speed2.is_finite() && speed2 > cp.collided_speed2 {
            scratch.impacts.push(ContactImpact {
                a: scratch.ids[a],
                b: scratch.ids[b],
                speed2,
            });
        }
    }
    for k in 0..count {
        let (a, b) = (pairs[k].0 as usize, pairs[k].1 as usize);
        if let Some(c) = memo_contact(bodies, &geoms, a, b, params, &mut memos[k], &mut stats, hooks) {
            stats.max_depth = det_max(stats.max_depth, c.push);
        }
    }
    for (k, &(a, b)) in pairs.iter().enumerate() {
        if !(scratch.touching[k] || scratch.impulses[k] > 0.0) {
            continue;
        }
        let Some(first) = scratch.first[k] else {
            continue;
        };
        let (a, b) = (a as usize, b as usize);
        let dir = first.contact.dir;
        let rel = scratch.before[a] - scratch.before[b];
        let closing_speed = det_max(rel.dot(dir), 0.0);
        let (ida, idb) = (scratch.ids[a], scratch.ids[b]);
        let (a_id, b_id, normal) = if ida <= idb {
            (ida, idb, dir)
        } else {
            (idb, ida, -dir)
        };
        scratch.records.push(ContactRecord {
            a: a_id,
            b: b_id,
            normal,
            point: first.point,
            penetration: first.contact.push,
            closing_speed,
            normal_impulse: scratch.impulses[k],
        });
    }
    sort_records(&mut scratch.records);
    let pool = &mut scratch.pool;
    pool.recycle(&mut geoms);
    pool.put_slots(geoms);
    pool.put_memos(memos);
    scratch.pairs = pairs;

    // Statics.
    let bounds = statics.bounds();
    for (i, body) in bodies.iter_mut().enumerate() {
        if !(body.moving && scratch.active[i]) {
            continue;
        }
        let mut p = body.position;
        let mut v = body.velocity;
        if let Some([x0, x1, z0, z1]) = bounds {
            if p.x < x0 || p.x > x1 {
                p.x = det_clamp(p.x, x0, x1);
                v.x = 0.0;
            }
            if p.z < z0 || p.z > z1 {
                p.z = det_clamp(p.z, z0, z1);
                v.z = 0.0;
            }
        }
        let floor = statics.floor_after_motion(scratch.entry[i], p);
        if p.y < floor {
            p.y = floor;
            v.y = det_max(v.y, 0.0);
        }
        body.position = p;
        body.velocity = v;
    }
    stats
}

/// The bodies, static world and hooks of one [`ImpulseSolver`] solve.
pub struct ImpulseWorld<'w, U> {
    /// Bodies resolved in place.
    pub bodies: &'w mut [CollideBody<U>],
    /// The static world.
    pub statics: &'w dyn ContactStatics,
    /// The game's hooks.
    pub hooks: &'w mut dyn ContactHooks<U>,
}

/// [`step_contacts`] as a [`ContactSolver`]: its events are the step's [`ContactRecord`]s.
#[derive(Debug)]
pub struct ImpulseSolver<U> {
    /// Reusable buffers of the step.
    pub scratch: ContactScratch,
    marker: PhantomData<fn(U)>,
}

impl<U> Default for ImpulseSolver<U> {
    fn default() -> Self {
        Self {
            scratch: ContactScratch::default(),
            marker: PhantomData,
        }
    }
}

impl<U> ImpulseSolver<U> {
    /// A solver with empty scratch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl<U> ContactSolver for ImpulseSolver<U> {
    type World<'w>
        = ImpulseWorld<'w, U>
    where
        Self: 'w;
    type Settings = StepParams;
    type Event = ContactRecord;
    type Stats = CollisionStats;
    type Error = Infallible;

    fn solve<'w>(
        &mut self,
        world: Self::World<'w>,
        settings: &Self::Settings,
        events: &mut Vec<Self::Event>,
    ) -> Result<Self::Stats, Self::Error> {
        let stats = step_contacts(
            world.bodies,
            world.statics,
            settings,
            world.hooks,
            &mut self.scratch,
        );
        events.extend_from_slice(self.scratch.records());
        Ok(stats)
    }
}
