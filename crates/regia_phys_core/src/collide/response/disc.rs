// SPDX-License-Identifier: MPL-2.0
//! The disc push response: flat body-vs-body contact on the ground plane for controller bodies.
//!
//! Every body is a vertical disc (a circle on the `x`/`z` plane) with a role ([`DiscRole`]). One
//! pass visits each pair `(i, j)`, `i < j`, in slice order, once. A pair whose discs overlap and
//! that passes the role rules, the floor rule ([`DiscFloorRule`]), the [`PairFilter`] and the game's
//! own callback (in that order; none of them has a side effect, so the order changes only the cost)
//! is pushed apart along the line between the centers and, when it was closing, has its closing
//! motion removed:
//!
//! - **Push.** `overlap = r_a + r_b - dist`. A fixed side never moves; otherwise each side moves
//!   `overlap * push_share`. The later pairs of the pass see the moved centers.
//! - **Two moving hulls** trade speed along the normal as equal masses with
//!   [`DiscPushParams::exchange_restitution`]; each then turns [`DiscPushParams::slide_keep`] of
//!   the speed it was driving into the other into a slide along the contact, and leaves the pair no
//!   faster than [`DiscPushParams::pair_speed_ceiling_m_s`].
//! - **Any other pair:** each moving side loses its own speed towards the other, with no slide. A
//!   hull against a fixed side (a parked hull is one, unless the other side is a mobile anchor)
//!   rebounds with [`DiscPushParams::static_restitution`] above [`DiscPushParams::bounce_min_m_s`].
//!
//! Each pushed pair writes one [`ContactRecord`] with the closing speed from the velocities before
//! the response; [`DiscPushSolver::crush`] writes one record per foot character that a moving hull
//! runs over. Damage, wear and crush rules are the game's: it reads the records.
//!
//! # Response rules
//!
//! [`ResponseRule::Legacy`] uses the numbers as given. The slide is driven by each hull's own speed
//! towards the other, not by the pair's closing speed, so two hulls moving the same way with a small
//! closing speed gain sideways speed on every contact: a convoy or a stack in contact can pump energy
//! up to the speed ceiling. [`ResponseRule::EnergySafe`] (the default) first limits every number to
//! `[0, 1]` (a NaN to `0`), then checks each pair: when the response left the pair with more kinetic
//! energy (per unit mass, `x` and `z`) than it started with, the response is replaced by the plain
//! inelastic one (moving hulls share their normal speed, any other moving side loses its speed
//! towards the other; no slide, no rebound), which never adds energy.
//!
//! # Order and determinism
//!
//! Plain `f32` arithmetic in source order, no fused multiply-add, square roots through the
//! [`DetMath`] provider the solver holds. The pass order is the slice order: callers pass bodies in
//! ascending [`EntityId`] order. Records are sorted by `(a, b)` ([`sort_records`]) before they are
//! appended.

use crate::arena::EntityId;
use crate::det_math::{DetMath, PinnedLibm};
use crate::float::det_clamp;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;

use super::hooks::{BodyLayers, PairFilter};
use super::record::{ContactRecord, sort_records};
use super::solver::{ContactSolver, ResponseRule};

/// What a disc body is, for the role rules of the pair pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiscRole {
    /// A moving vehicle (a hover hull): pushed, trades speed with other hulls.
    #[default]
    Hull,
    /// A character on foot. It never meets a building's disc or a mobile anchor's disc here (its
    /// own collision handles those), and it passes over hulls while airborne.
    Foot,
    /// A building: fixed.
    Building,
    /// A settled wreck or chunk: fixed.
    Wreck,
}

/// One body of the disc push.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiscBody {
    /// The body's id. Pairs are reported with the lower id as `a`.
    pub id: EntityId,
    /// Center (m). The pass reads and moves `x` and `z`; `y` is read by the floor and airborne rules.
    pub pos: [f32; 3],
    /// Velocity (m/s). The pass reads and changes `x` and `z`; `y` is never touched.
    pub vel: [f32; 3],
    /// Disc radius (m).
    pub radius: f32,
    /// Role for the role rules.
    pub role: DiscRole,
    /// A hull waiting for its driver: anchored like a wreck against everything but a mobile anchor.
    pub parked: bool,
    /// A mobile anchor (a large hull that holds its ground): fixed against moving bodies, yields to
    /// buildings and wrecks; two anchors never meet.
    pub anchor: bool,
    /// The body is in the air (a jump, an ejection arc): a foot character then passes over bodies
    /// far enough below or above it.
    pub airborne: bool,
    /// Whether the body fills the tall band of [`DiscFloorRule::Bands`] (a building, or a wreck that
    /// came from one).
    pub tall: bool,
    /// The body's floor layer: [`crate::query::floor::FloorQuery::layer_of_point`] at its center
    /// (`0` on open ground, `1..` under cover). [`DiscPushSolver::step`] and
    /// [`DiscPushSolver::crush`] read it as given and never write it, also when a push moves the
    /// body in or out of a covered passage: refresh it from the current position before every pass,
    /// or later passes judge the body by a floor it has left.
    pub layer: u32,
    /// Collision layers for [`PairFilter`].
    pub layers: BodyLayers,
    /// Ticks since the body spawned, for [`PairFilter::min_age_ticks`].
    pub age_ticks: u64,
}

impl DiscBody {
    /// A hull with id `id` at `pos`, velocity `vel` and radius `radius`; every flag off, layer 0,
    /// every collision layer, age `u64::MAX`.
    #[must_use]
    pub fn new(id: EntityId, pos: [f32; 3], vel: [f32; 3], radius: f32) -> Self {
        Self {
            id,
            pos,
            vel,
            radius,
            role: DiscRole::Hull,
            parked: false,
            anchor: false,
            airborne: false,
            tall: false,
            layer: 0,
            layers: BodyLayers::ALL,
            age_ticks: u64::MAX,
        }
    }

    /// The same body with role `role`.
    #[must_use]
    pub fn with_role(self, role: DiscRole) -> Self {
        Self { role, ..self }
    }

    fn structure(&self) -> bool {
        matches!(self.role, DiscRole::Building | DiscRole::Wreck)
    }
}

/// Which bodies stand on different floors and never meet.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiscFloorRule {
    /// Height-blind: every pair may meet.
    Flat,
    /// Bodies on different [`DiscBody::layer`] values never meet.
    SameLayer,
    /// Two bodies are on different floors when either is under cover (`layer != 0`) and their
    /// vertical bands do not overlap. A body fills `[y - below_m, y + above_m]`, or
    /// `[y - below_m, y + tall_above_m]` when [`DiscBody::tall`]. Bodies both on open ground always
    /// meet.
    Bands {
        /// Band below the center (m).
        below_m: f32,
        /// Band above the center of a body that is not tall (m).
        above_m: f32,
        /// Band above the center of a tall body (m).
        tall_above_m: f32,
    },
}

impl DiscFloorRule {
    fn band(below_m: f32, above_m: f32, tall_above_m: f32, b: &DiscBody) -> [f32; 2] {
        let y = b.pos[1];
        let above = if b.tall { tall_above_m } else { above_m };
        [y - below_m, y + above]
    }

    /// Whether `a` and `b` stand on different floors.
    #[must_use]
    pub fn apart(&self, a: &DiscBody, b: &DiscBody) -> bool {
        match *self {
            Self::Flat => false,
            Self::SameLayer => a.layer != b.layer,
            Self::Bands {
                below_m,
                above_m,
                tall_above_m,
            } => {
                let ba = Self::band(below_m, above_m, tall_above_m, a);
                let bb = Self::band(below_m, above_m, tall_above_m, b);
                (a.layer != 0 || b.layer != 0) && (ba[1] < bb[0] || bb[1] < ba[0])
            }
        }
    }
}

/// The numbers of the disc push. [`Default`] is Regia's own tuning; [`DiscPushParams::compat_fixture`]
/// holds a partner game's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiscPushParams {
    /// Share of the overlap each side moves when neither is fixed.
    pub push_share: f32,
    /// At or below this center distance (m) the pair counts as coincident and separates along `+x`.
    pub degenerate_dist_m: f32,
    /// Restitution of the equal-mass speed exchange between two moving hulls.
    pub exchange_restitution: f32,
    /// Share of a hull's blocked speed that becomes a slide along the contact.
    pub slide_keep: f32,
    /// Below this sideways speed (m/s) a head-on hull slides to the side the pair's ids pick.
    pub slide_sign_min_m_s: f32,
    /// Share of its closing speed a hull gives back when it hits a fixed side.
    pub static_restitution: f32,
    /// At or below this closing speed (m/s) a hull just stops against a fixed side.
    pub bounce_min_m_s: f32,
    /// Fastest horizontal speed (m/s) a hull leaves a hull-hull exchange with.
    pub pair_speed_ceiling_m_s: f32,
    /// Height difference (m) past which an airborne foot character passes a moving body.
    pub airborne_clear_mover_m: f32,
    /// Height difference (m) past which an airborne foot character passes a fixed body.
    pub airborne_clear_fixed_m: f32,
    /// Which bodies stand on different floors.
    pub floor: DiscFloorRule,
    /// A hull must move faster than this (m/s, horizontal) to crush a foot character.
    pub crush_speed_m_s: f32,
    /// A hull crushes only a foot character within this height (m) of its center.
    pub crush_layer_gap_m: f32,
    /// Added to the hull's radius for the crush reach (m): the foot character's own radius.
    pub crush_foot_reach_m: f32,
    /// How the response numbers are applied.
    pub rule: ResponseRule,
    /// The built-in pair filter (layers and spawn grace).
    pub filter: PairFilter,
}

impl Default for DiscPushParams {
    /// Regia's own tuning: half-and-half push, a soft hull exchange (restitution 0.3) with half the
    /// blocked speed kept as slide, a small rebound off fixed sides (0.2 above 1 m/s), a 60 m/s pair
    /// ceiling, layer-exact floors, crush above 2.5 m/s within 4 m of height, and
    /// [`ResponseRule::EnergySafe`].
    fn default() -> Self {
        Self {
            push_share: 0.5,
            degenerate_dist_m: 1.0e-4,
            exchange_restitution: 0.3,
            slide_keep: 0.5,
            slide_sign_min_m_s: 0.05,
            static_restitution: 0.2,
            bounce_min_m_s: 1.0,
            pair_speed_ceiling_m_s: 60.0,
            airborne_clear_mover_m: 3.0,
            airborne_clear_fixed_m: 10.0,
            floor: DiscFloorRule::SameLayer,
            crush_speed_m_s: 2.5,
            crush_layer_gap_m: 4.0,
            crush_foot_reach_m: 0.4,
            rule: ResponseRule::EnergySafe,
            filter: PairFilter::default(),
        }
    }
}

impl DiscPushParams {
    /// Fixture values: a partner game's tuning, used by the compat contract tests and by that game's
    /// adapter. [`ResponseRule::Legacy`], the band floor rule, and a filter that passes every pair
    /// (`min_age_ticks = 0` keeps the game's results). Regia's own defaults are [`Default`].
    #[must_use]
    pub fn compat_fixture() -> Self {
        Self {
            push_share: 0.5,
            degenerate_dist_m: 1.0e-4,
            exchange_restitution: 0.5,
            slide_keep: 0.6,
            slide_sign_min_m_s: 0.05,
            static_restitution: 0.25,
            bounce_min_m_s: 3.0,
            pair_speed_ceiling_m_s: 100.0,
            airborne_clear_mover_m: 3.5,
            airborne_clear_fixed_m: 12.0,
            floor: DiscFloorRule::Bands {
                below_m: 4.0,
                above_m: 6.0,
                tall_above_m: 40.0,
            },
            crush_speed_m_s: 2.0,
            crush_layer_gap_m: 6.0,
            crush_foot_reach_m: 0.35,
            rule: ResponseRule::Legacy,
            filter: PairFilter::default(),
        }
    }

    /// The response numbers after [`Self::rule`]: unchanged under [`ResponseRule::Legacy`]; under
    /// [`ResponseRule::EnergySafe`] each of restitution, keep and static restitution limited to
    /// `[0, 1]`, a NaN to `0`.
    #[must_use]
    pub fn ruled(&self) -> Self {
        match self.rule {
            ResponseRule::Legacy => *self,
            ResponseRule::EnergySafe => {
                let unit = |x: f32| if x.is_nan() { 0.0 } else { det_clamp(x, 0.0, 1.0) };
                Self {
                    exchange_restitution: unit(self.exchange_restitution),
                    slide_keep: unit(self.slide_keep),
                    static_restitution: unit(self.static_restitution),
                    ..*self
                }
            }
        }
    }
}

impl StateHash for DiscPushParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.push_share.hash_into(mix);
        self.degenerate_dist_m.hash_into(mix);
        self.exchange_restitution.hash_into(mix);
        self.slide_keep.hash_into(mix);
        self.slide_sign_min_m_s.hash_into(mix);
        self.static_restitution.hash_into(mix);
        self.bounce_min_m_s.hash_into(mix);
        self.pair_speed_ceiling_m_s.hash_into(mix);
        self.airborne_clear_mover_m.hash_into(mix);
        self.airborne_clear_fixed_m.hash_into(mix);
        match self.floor {
            DiscFloorRule::Flat => 0u8.hash_into(mix),
            DiscFloorRule::SameLayer => 1u8.hash_into(mix),
            DiscFloorRule::Bands {
                below_m,
                above_m,
                tall_above_m,
            } => {
                2u8.hash_into(mix);
                below_m.hash_into(mix);
                above_m.hash_into(mix);
                tall_above_m.hash_into(mix);
            }
        }
        self.crush_speed_m_s.hash_into(mix);
        self.crush_layer_gap_m.hash_into(mix);
        self.crush_foot_reach_m.hash_into(mix);
        match self.rule {
            ResponseRule::Legacy => 0u8.hash_into(mix),
            ResponseRule::EnergySafe => 1u8.hash_into(mix),
        }
        self.filter.hash_into(mix);
    }
}

/// Counters of one [`DiscPushSolver`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscPushStats {
    /// Pairs whose discs overlapped.
    pub overlapping: u32,
    /// Pairs pushed apart (passed every rule and filter).
    pub pushed: u32,
    /// Pairs whose response [`ResponseRule::EnergySafe`] replaced with the inelastic one.
    pub energy_limited: u32,
}

/// The game's last say on a pair: `true` lets the pair collide. [`DiscPushSolver::step`] passes the
/// two bodies in slice order; [`DiscPushSolver::crush`] passes `(hull, foot)` whatever their order.
pub type DiscAllow<'w> = dyn FnMut(&DiscBody, &DiscBody) -> bool + 'w;

/// The bodies and game callback of one [`ContactSolver::solve`] of a [`DiscPushSolver`].
pub struct DiscWorld<'w> {
    /// The bodies, in ascending id order.
    pub bodies: &'w mut [DiscBody],
    /// The game callback, run last on every pair that passes the built-in rules.
    pub allow: &'w mut DiscAllow<'w>,
}

/// The disc push response variant (see the [module docs](self)), with its square-root provider.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscPushSolver<M: DetMath = PinnedLibm> {
    /// The [`DetMath`] provider of the pass's square roots.
    pub math: M,
}

/// The pair velocities before and after a response, for the energy check.
fn pair_energy(va: [f32; 3], vb: [f32; 3]) -> f32 {
    va[0] * va[0] + va[2] * va[2] + vb[0] * vb[0] + vb[2] * vb[2]
}

impl<M: DetMath> DiscPushSolver<M> {
    /// A solver that takes its square roots from `math`.
    pub fn new(math: M) -> Self {
        Self { math }
    }

    fn slide(&self, p: &DiscPushParams, v: &mut [f32; 3], nx: f32, nz: f32, blocked: f32, bias: f32) {
        let (tx, tz) = (-nz, nx);
        let along = v[0] * tx + v[2] * tz;
        let sign = if along.abs() > p.slide_sign_min_m_s {
            if along > 0.0 { 1.0 } else { -1.0 }
        } else {
            bias
        };
        let kept = p.slide_keep * blocked;
        // det-scan: allow(std_float_fn): DetMath::sqrt on the solver's provider, not f32::sqrt.
        let target = sign * self.math.sqrt(along * along + kept * kept);
        let delta = target - along;
        v[0] += tx * delta;
        v[2] += tz * delta;
    }

    /// Whether the role, floor and airborne rules keep `a` and `b` apart, and the two fixed flags.
    fn role_rules(p: &DiscPushParams, a: &DiscBody, b: &DiscBody) -> Option<(bool, bool)> {
        let (a_structure, b_structure) = (a.structure(), b.structure());
        if (a_structure || a.parked) && (b_structure || b.parked) {
            return None;
        }
        if a.anchor && b.anchor {
            return None;
        }
        let a_static = a_structure || (a.parked && !b.anchor) || (a.anchor && !b_structure);
        let b_static = b_structure || (b.parked && !a.anchor) || (b.anchor && !a_structure);
        if a_static && b_static {
            return None;
        }
        if p.floor.apart(a, b) {
            return None;
        }
        let (a_foot, b_foot) = (a.role == DiscRole::Foot, b.role == DiscRole::Foot);
        if (a_foot || b_foot) && (a.airborne || b.airborne) {
            let dy = (a.pos[1] - b.pos[1]).abs();
            let clear = if a_static || b_static {
                p.airborne_clear_fixed_m
            } else {
                p.airborne_clear_mover_m
            };
            if dy > clear {
                return None;
            }
        }
        if (a_foot && b.role == DiscRole::Building) || (b_foot && a.role == DiscRole::Building) {
            return None;
        }
        if (a_foot && b.anchor) || (b_foot && a.anchor) {
            return None;
        }
        Some((a_static, b_static))
    }

    /// One pass over `bodies` with `params`: push every colliding pair apart, remove its closing
    /// motion, and append one record per pushed pair to `records` (sorted by `(a, b)`). `allow` is
    /// the game's last say on each pair.
    pub fn step(
        &self,
        params: &DiscPushParams,
        bodies: &mut [DiscBody],
        allow: &mut DiscAllow<'_>,
        records: &mut Vec<ContactRecord>,
    ) -> DiscPushStats {
        let _span = tracing::trace_span!("disc_push_step", bodies = bodies.len()).entered();
        let p = params.ruled();
        let mut stats = DiscPushStats::default();
        let first = records.len();
        for i in 0..bodies.len() {
            for j in (i + 1)..bodies.len() {
                let (lo, hi) = bodies.split_at_mut(j);
                let (a, b) = (&mut lo[i], &mut hi[0]);
                let (dx, dz) = (b.pos[0] - a.pos[0], b.pos[2] - a.pos[2]);
                let dist_sq = dx * dx + dz * dz;
                let min_dist = a.radius + b.radius;
                if dist_sq >= min_dist * min_dist {
                    continue;
                }
                stats.overlapping += 1;
                let Some((a_static, b_static)) = Self::role_rules(&p, a, b) else {
                    continue;
                };
                if !p.filter.passes(a.layers, b.layers, a.age_ticks, b.age_ticks) {
                    continue;
                }
                if !allow(a, b) {
                    continue;
                }
                stats.pushed += 1;
                let record = self.resolve(
                    &p, a, b, a_static, b_static, dx, dz, dist_sq, min_dist, &mut stats,
                );
                records.push(record);
            }
        }
        sort_records(&mut records[first..]);
        stats
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the pair's numbers from the overlap test are passed on, not recomputed"
    )]
    fn resolve(
        &self,
        p: &DiscPushParams,
        a: &mut DiscBody,
        b: &mut DiscBody,
        a_static: bool,
        b_static: bool,
        dx: f32,
        dz: f32,
        dist_sq: f32,
        min_dist: f32,
        stats: &mut DiscPushStats,
    ) -> ContactRecord {
        // det-scan: allow(std_float_fn): DetMath::sqrt on the solver's provider, not f32::sqrt.
        let dist = self.math.sqrt(dist_sq);
        let (nx, nz) = if dist > p.degenerate_dist_m {
            (dx / dist, dz / dist)
        } else {
            (1.0, 0.0)
        };
        let overlap = min_dist - dist;
        let (va, vb) = (a.vel, b.vel);
        let closing = (va[0] - vb[0]) * nx + (va[2] - vb[2]) * nz;
        let point = [
            (a.pos[0] + b.pos[0]) * 0.5,
            (a.pos[1] + b.pos[1]) * 0.5,
            (a.pos[2] + b.pos[2]) * 0.5,
        ];
        let (a_foot, b_foot) = (a.role == DiscRole::Foot, b.role == DiscRole::Foot);
        let a_hull = !a_static && !a_foot && a.role == DiscRole::Hull;
        let b_hull = !b_static && !b_foot && b.role == DiscRole::Hull;

        let (push_a, push_b) = match (a_static, b_static) {
            (true, false) => (0.0, overlap),
            (false, true) => (overlap, 0.0),
            _ => (overlap * p.push_share, overlap * p.push_share),
        };
        if push_a > 0.0 {
            a.pos[0] -= nx * push_a;
            a.pos[2] -= nz * push_a;
        }
        if push_b > 0.0 {
            b.pos[0] += nx * push_b;
            b.pos[2] += nz * push_b;
        }

        if closing > 0.0 {
            // `a_hull` and `b_hull` already exclude fixed sides, so a hull pair is always two moving
            // hulls: it takes the exchange, and the other branch never sees one.
            let exchange = a_hull && b_hull;
            let bias = if (a.id.index ^ b.id.index) & 1 == 0 {
                1.0
            } else {
                -1.0
            };
            let toward_a = {
                let t = va[0] * nx + va[2] * nz;
                if t > 0.0 { t } else { 0.0 }
            };
            let toward_b = {
                let t = -(vb[0] * nx + vb[2] * nz);
                if t > 0.0 { t } else { 0.0 }
            };
            if exchange {
                let jn = 0.5 * (1.0 + p.exchange_restitution) * closing;
                a.vel[0] -= nx * jn;
                a.vel[2] -= nz * jn;
                if toward_a > 0.0 {
                    self.slide(p, &mut a.vel, nx, nz, toward_a, bias);
                }
                b.vel[0] += nx * jn;
                b.vel[2] += nz * jn;
                if toward_b > 0.0 {
                    self.slide(p, &mut b.vel, nx, nz, toward_b, -bias);
                }
                for v in [&mut a.vel, &mut b.vel] {
                    // det-scan: allow(std_float_fn): DetMath::sqrt on the solver's provider, not f32::sqrt.
                    let sp = self.math.sqrt(v[0] * v[0] + v[2] * v[2]);
                    if sp > p.pair_speed_ceiling_m_s {
                        let f = p.pair_speed_ceiling_m_s / sp;
                        v[0] *= f;
                        v[2] *= f;
                    }
                }
            } else {
                if !a_static {
                    let v = &mut a.vel;
                    let toward = v[0] * nx + v[2] * nz;
                    if toward > 0.0 {
                        v[0] -= nx * toward;
                        v[2] -= nz * toward;
                        if a_hull && b_static && toward > p.bounce_min_m_s {
                            v[0] -= nx * toward * p.static_restitution;
                            v[2] -= nz * toward * p.static_restitution;
                        }
                    }
                }
                if !b_static {
                    let v = &mut b.vel;
                    let toward = v[0] * nx + v[2] * nz;
                    if toward < 0.0 {
                        v[0] -= nx * toward;
                        v[2] -= nz * toward;
                        if b_hull && a_static && -toward > p.bounce_min_m_s {
                            v[0] += nx * -toward * p.static_restitution;
                            v[2] += nz * -toward * p.static_restitution;
                        }
                    }
                }
            }
            if p.rule == ResponseRule::EnergySafe && pair_energy(a.vel, b.vel) > pair_energy(va, vb) {
                stats.energy_limited += 1;
                a.vel = va;
                b.vel = vb;
                if exchange {
                    let jn = 0.5 * closing;
                    a.vel[0] -= nx * jn;
                    a.vel[2] -= nz * jn;
                    b.vel[0] += nx * jn;
                    b.vel[2] += nz * jn;
                } else {
                    if !a_static && toward_a > 0.0 {
                        a.vel[0] -= nx * toward_a;
                        a.vel[2] -= nz * toward_a;
                    }
                    if !b_static && toward_b > 0.0 {
                        b.vel[0] += nx * toward_b;
                        b.vel[2] += nz * toward_b;
                    }
                }
            }
        }

        let normal = Vec3::new(nx, 0.0, nz);
        let (lo, hi, normal) = if a.id <= b.id {
            (a.id, b.id, normal)
        } else {
            (b.id, a.id, Vec3::new(-nx, 0.0, -nz))
        };
        ContactRecord {
            a: lo,
            b: hi,
            normal,
            point: Vec3::new(point[0], point[1], point[2]),
            penetration: overlap,
            closing_speed: if closing > 0.0 { closing } else { 0.0 },
            normal_impulse: 0.0,
        }
    }

    /// Append one record per foot character a moving hull runs over, sorted by `(a, b)`.
    ///
    /// A hull crushes when its horizontal speed is above [`DiscPushParams::crush_speed_m_s`]; a foot
    /// character is crushed by the first such hull (slice order) that `allow(hull, foot)` accepts,
    /// whose center is within [`DiscPushParams::crush_layer_gap_m`] in height, and within the hull's
    /// radius plus [`DiscPushParams::crush_foot_reach_m`] on the ground plane. A foot character with
    /// id index `0` is never crushed. The record's `closing_speed` is the hull's speed and `point`
    /// the foot character's center; `normal`, `penetration` and `normal_impulse` are `0`.
    pub fn crush(
        &self,
        params: &DiscPushParams,
        bodies: &[DiscBody],
        allow: &mut DiscAllow<'_>,
        records: &mut Vec<ContactRecord>,
    ) {
        let _span = tracing::trace_span!("disc_push_crush", bodies = bodies.len()).entered();
        let first = records.len();
        for foot in bodies.iter().filter(|b| b.role == DiscRole::Foot) {
            for hull in bodies.iter().filter(|b| b.role == DiscRole::Hull) {
                let (vx, vz) = (hull.vel[0], hull.vel[2]);
                // det-scan: allow(std_float_fn): DetMath::sqrt on the solver's provider, not f32::sqrt.
                let speed = self.math.sqrt(vx * vx + vz * vz);
                if speed <= params.crush_speed_m_s {
                    continue;
                }
                if !allow(hull, foot) {
                    continue;
                }
                let dx = foot.pos[0] - hull.pos[0];
                let dz = foot.pos[2] - hull.pos[2];
                let reach = hull.radius + params.crush_foot_reach_m;
                if (foot.pos[1] - hull.pos[1]).abs() <= params.crush_layer_gap_m
                    && dx * dx + dz * dz <= reach * reach
                    && foot.id.index != 0
                {
                    let (lo, hi) = if hull.id <= foot.id {
                        (hull.id, foot.id)
                    } else {
                        (foot.id, hull.id)
                    };
                    records.push(ContactRecord {
                        a: lo,
                        b: hi,
                        normal: Vec3::ZERO,
                        point: Vec3::new(foot.pos[0], foot.pos[1], foot.pos[2]),
                        penetration: 0.0,
                        closing_speed: speed,
                        normal_impulse: 0.0,
                    });
                    break;
                }
            }
        }
        sort_records(&mut records[first..]);
    }
}

impl<M: DetMath> ContactSolver for DiscPushSolver<M> {
    type World<'w>
        = DiscWorld<'w>
    where
        Self: 'w;
    type Settings = DiscPushParams;
    type Event = ContactRecord;
    type Stats = DiscPushStats;
    type Error = core::convert::Infallible;

    fn solve<'w>(
        &mut self,
        world: DiscWorld<'w>,
        settings: &DiscPushParams,
        events: &mut Vec<ContactRecord>,
    ) -> Result<DiscPushStats, Self::Error> {
        Ok(self.step(settings, world.bodies, world.allow, events))
    }
}

/// [`crate::event::TickEvent::feature`] of a disc push contact.
pub const DISC_FEATURE_PUSH: u64 = 0;
/// [`crate::event::TickEvent::feature`] of a crush record from [`DiscPushSolver::crush`].
pub const DISC_FEATURE_CRUSH: u64 = 1;

/// Push the disc records into the tick's one event stream as [`crate::event::EventKind::Hit`] from
/// [`crate::event::EventSource::Disc`]: every pushed pair with a positive closing speed (feature
/// [`DISC_FEATURE_PUSH`]) and every crush (feature [`DISC_FEATURE_CRUSH`]).
pub fn push_disc_events(
    events: &mut crate::event::TickEvents,
    pushed: &[ContactRecord],
    crushed: &[ContactRecord],
) {
    use crate::event::{EventKind, EventSource};
    for r in pushed.iter().filter(|r| r.closing_speed > 0.0) {
        events.push_pair(EventKind::Hit, EventSource::Disc, DISC_FEATURE_PUSH, *r);
    }
    for r in crushed {
        events.push_pair(EventKind::Hit, EventSource::Disc, DISC_FEATURE_CRUSH, *r);
    }
}
