// SPDX-License-Identifier: MPL-2.0
//! The generic impulse response of the hookable contact step: contact direction, push-out,
//! restitution and capped friction, and the [`ContactSolver`] seam shared with the other response
//! variants of the same pipeline.
//!
//! Every function here is plain `f32` arithmetic in a fixed operation order (no fused multiply-add,
//! no transcendental; the one square root is [`crate::linalg::sqrt`], which is correctly rounded on
//! every target), with `min`, `max` and `clamp` through [`crate::float`] so the zero sign of a
//! result is the same on every host.

use crate::collide::pair::{PairContact, stack_dir};
use crate::collide::pool::{Geom, reference_point};
use crate::collide::{CollideBody, ContactParams};
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, sqrt};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::hooks::{ContactHooks, PairFilter};

/// Which velocity response a pair gets from its [`PairResponse`] numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ResponseRule {
    /// The numbers are used exactly as given. Restitution above `1`, a negative friction, or a
    /// tangent `keep` outside `[0, 1]` can add kinetic energy.
    Legacy,
    /// The numbers are first limited so that no contact adds kinetic energy: restitution to
    /// `[0, 1]`, `keep` to `[0, 1]`, friction to `>= 0`, and a NaN number to `0`. For numbers already
    /// in range the result is bit-identical to [`ResponseRule::Legacy`].
    #[default]
    EnergySafe,
}

impl ResponseRule {
    fn tag(self) -> u8 {
        match self {
            Self::Legacy => 0,
            Self::EnergySafe => 1,
        }
    }

    /// Apply the rule to `r`: [`ResponseRule::Legacy`] returns it unchanged.
    #[must_use]
    pub fn apply(self, r: PairResponse) -> PairResponse {
        match self {
            Self::Legacy => r,
            Self::EnergySafe => {
                let unit = |x: f32| if x.is_nan() { 0.0 } else { det_clamp(x, 0.0, 1.0) };
                PairResponse {
                    restitution: unit(r.restitution),
                    friction: if r.friction.is_nan() {
                        0.0
                    } else {
                        det_max(r.friction, 0.0)
                    },
                    keep: unit(r.keep),
                    ..r
                }
            }
        }
    }
}

/// The numbers one pair's contact uses this step, built from [`ResponseParams`] and then offered to
/// [`ContactHooks::pair_response`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairResponse {
    /// Restitution `e` applied when the closing speed exceeds [`Self::rest_speed`].
    pub restitution: f32,
    /// Coulomb friction coefficient of a side (non-vertical) contact.
    pub friction: f32,
    /// Fraction of the tangential relative speed friction can never remove (`0` lets friction stop
    /// the sliding entirely, `1` disables friction).
    pub keep: f32,
    /// Closing speed (m/s) at or below which the contact does not bounce.
    pub rest_speed: f32,
    /// Whether each body (`[a, b]`) takes its share of the push and the impulse. A body with
    /// `false` stays where it is and keeps its velocity, while its inverse mass still counts in
    /// the pair's total; the pair's impulses over the step then combine by maximum instead of sum.
    pub share: [bool; 2],
    /// Whether the pair is resolved at all this step (`false` skips every phase).
    pub enabled: bool,
    /// Replace the velocity response with [`ContactHooks::custom_response`] (the push-out still
    /// runs first).
    pub custom: bool,
}

/// Persistent settings of the response half of the contact step.
///
/// [`Default`] gives Regia's neutral values: 8 solver passes, no restitution
/// (`restitution = 0`), `friction = 0.5`, `keep = 0`, `rest_speed = 0.5` m/s, `slop = 0.005` m,
/// `max_push = 1` m per pass, `vertical_normal = 0.75`, `min_horizontal = 0.25`,
/// `fixed_body_mass = 1000` kg, 1024 pairs with a separating-axis cache, and
/// [`ResponseRule::EnergySafe`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResponseParams {
    /// Solver passes over every pair after the swept response.
    pub solver_passes: u32,
    /// Default [`PairResponse::restitution`].
    pub restitution: f32,
    /// Default [`PairResponse::friction`].
    pub friction: f32,
    /// Default [`PairResponse::keep`].
    pub keep: f32,
    /// Default [`PairResponse::rest_speed`], m/s.
    pub rest_speed: f32,
    /// Overlap (m) left in place by every push, so resting contacts stay touching.
    pub slop: f32,
    /// Largest push (m) one solver pass applies to one pair. The swept bounds of a body cover its
    /// motion only while `|travel| <= max_push * solver_passes`; a longer move is tested at its end
    /// point alone.
    pub max_push: f32,
    /// A contact normal whose `|n · up|` exceeds this is a landing candidate (resolved along `up`).
    pub vertical_normal: f32,
    /// Smallest horizontal normal length used to scale a side push; shorter horizontal normals use
    /// the deterministic [`stack_dir`] direction.
    pub min_horizontal: f32,
    /// Mass (kg) a fixed body counts as in [`speed_change`].
    pub fixed_body_mass: f32,
    /// Pairs (in pair order) that get a separating-axis cache; later pairs run uncached.
    pub max_separator_pairs: u32,
    /// Velocity response rule applied to every pair's numbers.
    pub rule: ResponseRule,
    /// Built-in pair filter (layers and minimum age) run before the game's own filter.
    pub filter: PairFilter,
}

impl Default for ResponseParams {
    fn default() -> Self {
        Self {
            solver_passes: 8,
            restitution: 0.0,
            friction: 0.5,
            keep: 0.0,
            rest_speed: 0.5,
            slop: 0.005,
            max_push: 1.0,
            vertical_normal: 0.75,
            min_horizontal: 0.25,
            fixed_body_mass: 1000.0,
            max_separator_pairs: 1024,
            rule: ResponseRule::EnergySafe,
            filter: PairFilter::default(),
        }
    }
}

impl ResponseParams {
    /// The pair numbers before any hook: these settings' restitution, friction, keep and rest speed,
    /// both bodies sharing, enabled, not custom.
    #[must_use]
    pub fn base_response(&self) -> PairResponse {
        PairResponse {
            restitution: self.restitution,
            friction: self.friction,
            keep: self.keep,
            rest_speed: self.rest_speed,
            share: [true, true],
            enabled: true,
            custom: false,
        }
    }
}

impl StateHash for ResponseParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.solver_passes.hash_into(mix);
        self.restitution.hash_into(mix);
        self.friction.hash_into(mix);
        self.keep.hash_into(mix);
        self.rest_speed.hash_into(mix);
        self.slop.hash_into(mix);
        self.max_push.hash_into(mix);
        self.vertical_normal.hash_into(mix);
        self.min_horizontal.hash_into(mix);
        self.fixed_body_mass.hash_into(mix);
        self.max_separator_pairs.hash_into(mix);
        self.rule.tag().hash_into(mix);
        self.filter.hash_into(mix);
    }
}

impl DetState for ResponseParams {
    const STATE_TAG: [u8; 8] = *b"RGCOLRSP";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.solver_passes);
        w.f32(self.restitution);
        w.f32(self.friction);
        w.f32(self.keep);
        w.f32(self.rest_speed);
        w.f32(self.slop);
        w.f32(self.max_push);
        w.f32(self.vertical_normal);
        w.f32(self.min_horizontal);
        w.f32(self.fixed_body_mass);
        w.u32(self.max_separator_pairs);
        w.u8(self.rule.tag());
        self.filter.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            solver_passes: r.u32()?,
            restitution: r.f32()?,
            friction: r.f32()?,
            keep: r.f32()?,
            rest_speed: r.f32()?,
            slop: r.f32()?,
            max_push: r.f32()?,
            vertical_normal: r.f32()?,
            min_horizontal: r.f32()?,
            fixed_body_mass: r.f32()?,
            max_separator_pairs: r.u32()?,
            rule: match r.u8()? {
                0 => ResponseRule::Legacy,
                1 => ResponseRule::EnergySafe,
                _ => return Err(DetStateError::bad_value("response rule tag out of range")),
            },
            filter: PairFilter::load(r)?,
        })
    }
}

/// Every setting of one contact step: the geometry half ([`ContactParams`]) and the response half
/// ([`ResponseParams`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepParams {
    /// Broad phase, narrow phase, `up` axis and the impact report threshold.
    pub contact: ContactParams,
    /// Solver passes, push limits, response numbers, rule and filter.
    pub response: ResponseParams,
}

impl StateHash for StepParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.contact.hash_into(mix);
        self.response.hash_into(mix);
    }
}

impl DetState for StepParams {
    const STATE_TAG: [u8; 8] = *b"RGCOLSTP";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.contact.save(w);
        self.response.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            contact: ContactParams::load(r)?,
            response: ResponseParams::load(r)?,
        })
    }
}

/// One overlapping pair handed to a [`super::hooks::ContactPolicy`]: both bodies with their
/// narrow-phase volumes, the pair salt, and the overlap normal (from `a` towards `b`) and depth.
#[derive(Clone, Copy, Debug)]
pub struct ContactQuery<'q, U> {
    /// First body of the pair and its volume.
    pub a: (&'q CollideBody<U>, &'q Geom),
    /// Second body of the pair and its volume.
    pub b: (&'q CollideBody<U>, &'q Geom),
    /// Pair salt (the sum of the two body indices) for the tie-break direction.
    pub salt: usize,
    /// Overlap normal from `a` towards `b`.
    pub normal: Vec3,
    /// Overlap depth along `normal`, m.
    pub depth: f32,
}

/// Per-pair switches of [`planar_direction`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectionFlags {
    /// Never classify the contact as a landing (a body that should slide off the other).
    pub slippery: bool,
    /// Whether each body (`[a, b]`) is airborne: a moving pair with an airborne body lands rather
    /// than being pushed apart sideways.
    pub aloft: [bool; 2],
}

/// The vertical component and the in-plane part of `v` relative to the unit `up` axis.
fn split(v: Vec3, up: Vec3) -> (f32, Vec3) {
    let y = v.dot(up);
    (y, v - up.scale(y))
}

/// The default contact direction: a landing along `up`, or a push apart in the plane normal to
/// `up`.
///
/// With `ny = n · up`, `h` the in-plane part of `n` and `hl = |h|`, in this order:
///
/// 1. If `|ny| > vertical_normal` and not `flags.slippery`: with `ra`, `rb` the two reference points
///    ([`reference_point`]), `off = rb - ra`, `oy = off · up` and `across` the in-plane length of
///    `off`:
///    - if either body is fixed, either is aloft, or `|oy| > across`, the contact is a landing:
///      `dir = sign(ny) · up`, `push = depth / |ny|`, `vertical = true`;
///    - else `dir = off_in_plane / across` (or [`stack_dir`]`(salt, up)` when `across <= 1e-3`),
///      `push = depth / min_horizontal`.
/// 2. Else if `hl < min_horizontal`: `dir = stack_dir(salt, up)`, `push = depth / min_horizontal`.
/// 3. Else `dir = h / hl`, `push = depth / max(hl, min_horizontal)`.
///
/// For `up = +Y` every value is computed from the `x`, `y`, `z` components directly
/// (`across = sqrt(x² + z²)`), with no projection rounding.
#[must_use]
pub fn planar_direction<U>(
    q: &ContactQuery<'_, U>,
    flags: DirectionFlags,
    params: &StepParams,
) -> PairContact {
    let rp = &params.response;
    let up = params.contact.up;
    let (a, ga) = q.a;
    let (b, gb) = q.b;
    let (n, depth, salt) = (q.normal, q.depth, q.salt);
    if up == Vec3::Y {
        if n.y.abs() > rp.vertical_normal && !flags.slippery {
            let (ra, rb) = (reference_point(a, ga), reference_point(b, gb));
            let off = rb - ra;
            let across = sqrt(off.x * off.x + off.z * off.z);
            if !(a.moving && b.moving) || flags.aloft[0] || flags.aloft[1] || off.y.abs() > across {
                let dir = Vec3::new(0.0, if n.y > 0.0 { 1.0 } else { -1.0 }, 0.0);
                return PairContact {
                    dir,
                    push: depth / n.y.abs(),
                    vertical: true,
                };
            }
            let dir = if across > 1e-3 {
                Vec3::new(off.x / across, 0.0, off.z / across)
            } else {
                stack_dir(salt, up)
            };
            return PairContact {
                dir,
                push: depth / rp.min_horizontal,
                vertical: false,
            };
        }
        let hl = sqrt(n.x * n.x + n.z * n.z);
        if hl < rp.min_horizontal {
            return PairContact {
                dir: stack_dir(salt, up),
                push: depth / rp.min_horizontal,
                vertical: false,
            };
        }
        return PairContact {
            dir: Vec3::new(n.x / hl, 0.0, n.z / hl),
            push: depth / det_max(hl, rp.min_horizontal),
            vertical: false,
        };
    }
    let up = up.normalize();
    let (ny, h) = split(n, up);
    if ny.abs() > rp.vertical_normal && !flags.slippery {
        let (ra, rb) = (reference_point(a, ga), reference_point(b, gb));
        let (oy, off) = split(rb - ra, up);
        let across = sqrt(off.dot(off));
        if !(a.moving && b.moving) || flags.aloft[0] || flags.aloft[1] || oy.abs() > across {
            let dir = if ny > 0.0 { up } else { -up };
            return PairContact {
                dir,
                push: depth / ny.abs(),
                vertical: true,
            };
        }
        let dir = if across > 1e-3 {
            off.scale(1.0 / across)
        } else {
            stack_dir(salt, up)
        };
        return PairContact {
            dir,
            push: depth / rp.min_horizontal,
            vertical: false,
        };
    }
    let hl = sqrt(h.dot(h));
    if hl < rp.min_horizontal {
        return PairContact {
            dir: stack_dir(salt, up),
            push: depth / rp.min_horizontal,
            vertical: false,
        };
    }
    PairContact {
        dir: h.scale(1.0 / hl),
        push: depth / det_max(hl, rp.min_horizontal),
        vertical: false,
    }
}

/// Push a touching pair apart along `c.dir` and exchange a normal impulse with capped friction.
///
/// Returns `(impulse, removed)`: the normal impulse exchanged (kg·m/s, `0` when the bodies were not
/// closing) and the closing speed it removed (`max(closing, 0)`). In this order, with
/// `wa`, `wb` the inverse masses and `total = wa + wb`:
///
/// 1. `total <= 0` returns `(0, 0)` and changes nothing.
/// 2. A body whose [`PairResponse::share`] is `false` uses `w = 0` from here on (`total` is kept).
/// 3. `push = clamp(c.push - slop, 0, max_push)`; `pa -= dir · (push·wa / total)`,
///    `pb += dir · (push·wb / total)`.
/// 4. `rel = va - vb`, `closing = rel · dir`. A [`PairResponse::custom`] pair returns
///    [`ContactHooks::custom_response_shared`] of its two bodies here (`(0, max(closing, 0))`
///    when `ia == ib`).
/// 5. If `closing > 0`: `e = restitution` when `closing > rest_speed` else `0`;
///    `j = (1 + e)·closing / total`; `va -= dir · (j·wa)`, `vb += dir · (j·wb)`.
/// 6. Then, for a side contact (`!c.vertical`): `t` = the in-plane part of `rel - dir·closing`,
///    `speed = |t|`; if `speed > 1e-6`: `jt = min(friction·j, (1 - keep)·speed / total)`,
///    `t' = t · (jt / speed)`, `va -= t' · wa`, `vb += t' · wb`.
///
/// The response numbers pass through `params.response.rule` first.
pub fn resolve_contact<U, H: ContactHooks<U> + ?Sized>(
    bodies: &mut [CollideBody<U>],
    pair: (usize, usize),
    c: PairContact,
    max_push: f32,
    response: PairResponse,
    params: &StepParams,
    hooks: &mut H,
) -> (f32, f32) {
    let (ia, ib) = pair;
    let (wa, wb) = (bodies[ia].inv_mass, bodies[ib].inv_mass);
    let total = wa + wb;
    if total <= 0.0 {
        return (0.0, 0.0);
    }
    let wa = if response.share[0] { wa } else { 0.0 };
    let wb = if response.share[1] { wb } else { 0.0 };
    let push = det_clamp(c.push - params.response.slop, 0.0, max_push);
    bodies[ia].position -= c.dir.scale(push * wa / total);
    bodies[ib].position += c.dir.scale(push * wb / total);
    let rel = bodies[ia].velocity - bodies[ib].velocity;
    let closing = rel.dot(c.dir);
    if response.custom {
        // A pair of one body (`ia == ib`) has no relative motion to respond to.
        return match bodies.get_disjoint_mut([ia, ib]) {
            Ok([a, b]) => hooks.custom_response_shared(a, b, c, closing, response.share),
            Err(_) => (0.0, det_max(closing, 0.0)),
        };
    }
    let r = params.response.rule.apply(response);
    let mut impulse = 0.0;
    if closing > 0.0 {
        let e = if closing > r.rest_speed {
            r.restitution
        } else {
            0.0
        };
        let j = (1.0 + e) * closing / total;
        impulse = j;
        bodies[ia].velocity -= c.dir.scale(j * wa);
        bodies[ib].velocity += c.dir.scale(j * wb);
        if !c.vertical {
            let up = params.contact.up;
            let tangent = if up == Vec3::Y {
                Vec3::new(rel.x - c.dir.x * closing, 0.0, rel.z - c.dir.z * closing)
            } else {
                split(rel - c.dir.scale(closing), up.normalize()).1
            };
            let speed = sqrt(tangent.dot(tangent));
            if speed > 1e-6 {
                let jt = det_min(r.friction * j, (1.0 - r.keep) * speed / total);
                let t = tangent.scale(jt / speed);
                bodies[ia].velocity -= t.scale(wa);
                bodies[ib].velocity += t.scale(wb);
            }
        }
    }
    (impulse, det_max(closing, 0.0))
}

/// Combine a pair's running impulse `sum` with a new impulse `j`: the sum when both bodies share,
/// else the maximum (a body that takes no share is not struck again by each solver pass).
#[must_use]
pub fn add_impulse(share: [bool; 2], sum: f32, j: f32) -> f32 {
    if share == [true, true] {
        sum + j
    } else {
        det_max(sum, j)
    }
}

/// The speed change an impulse gives `body`: `impulse · inv_mass` for a moving body, else
/// `impulse / fixed_body_mass` (a fixed body counts as a body of that mass).
#[must_use]
pub fn speed_change<U>(body: &CollideBody<U>, impulse: f32, fixed_body_mass: f32) -> f32 {
    if body.moving {
        impulse * body.inv_mass
    } else {
        impulse / fixed_body_mass
    }
}

/// One response variant of the collision pipeline: it moves a set of bodies out of contact and
/// reports its contact events.
///
/// The impulse response of [`crate::collide::step::step_contacts`] is [`crate::collide::step::ImpulseSolver`]; the disc
/// push of `regia_detsim::contact::resolve_all` implements it in that crate. Each keeps its own
/// arithmetic, so neither one's results move. The Soft Step world (`crate::solver`) is a different
/// pipeline and does not implement it.
pub trait ContactSolver {
    /// The bodies (and whatever else one solve borrows) the solver works on.
    type World<'w>
    where
        Self: 'w;
    /// Settings of one solve.
    type Settings;
    /// One reported contact.
    type Event;
    /// Counters returned by a solve.
    type Stats;
    /// Why a solve refused its input.
    type Error;

    /// Resolve every contact of `world` once with `settings`, appending events to `events`.
    ///
    /// # Errors
    ///
    /// When the variant rejects its input (it then changes nothing).
    fn solve<'w>(
        &mut self,
        world: Self::World<'w>,
        settings: &Self::Settings,
        events: &mut Vec<Self::Event>,
    ) -> Result<Self::Stats, Self::Error>;
}
