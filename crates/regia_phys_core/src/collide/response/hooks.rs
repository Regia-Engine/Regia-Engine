// SPDX-License-Identifier: MPL-2.0
//! The game seam of the contact step: the pair filter, the contact direction policy and the
//! per-pair response hooks. Game rules (damage, spawn grace, a game's own contact model) live in a
//! [`ContactHooks`] implementation; the step itself holds none.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::collide::CollideBody;
use crate::collide::pair::PairContact;
use crate::collide::pool::Geom;
use crate::collide::sat::PairMemo;
use crate::float::det_max;
use crate::geom::CollisionModel;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::retention::{ContactCandidate, ContactRetention, HeldRestore};
use super::solver::{ContactQuery, DirectionFlags, PairResponse, StepParams, planar_direction};

/// A body's collision layers: the layers it is in and the layers it meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BodyLayers {
    /// Layers the body belongs to (one bit each).
    pub member: u32,
    /// Layers the body collides with.
    pub collides: u32,
}

impl BodyLayers {
    /// In every layer, meeting every layer.
    pub const ALL: Self = Self {
        member: u32::MAX,
        collides: u32::MAX,
    };
}

impl Default for BodyLayers {
    fn default() -> Self {
        Self::ALL
    }
}

/// The step's built-in pair filter, run on every broad-phase pair before
/// [`ContactHooks::allow_pair`].
///
/// A pair `(a, b)` passes when `a.member & b.collides & layer_mask != 0`,
/// `b.member & a.collides & layer_mask != 0`, and both bodies are at least `min_age_ticks` old
/// ([`ContactHooks::age_ticks`]). [`Default`] passes every pair (`layer_mask = u32::MAX`,
/// `min_age_ticks = 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PairFilter {
    /// Layers that take part in collisions at all.
    pub layer_mask: u32,
    /// Minimum age (ticks) of both bodies before they collide.
    pub min_age_ticks: u64,
}

impl Default for PairFilter {
    fn default() -> Self {
        Self {
            layer_mask: u32::MAX,
            min_age_ticks: 0,
        }
    }
}

impl PairFilter {
    /// Whether bodies with layers `la`, `lb` and ages `age_a`, `age_b` pass the filter.
    #[must_use]
    pub fn passes(&self, la: BodyLayers, lb: BodyLayers, age_a: u64, age_b: u64) -> bool {
        la.member & lb.collides & self.layer_mask != 0
            && lb.member & la.collides & self.layer_mask != 0
            && age_a >= self.min_age_ticks
            && age_b >= self.min_age_ticks
    }
}

impl StateHash for PairFilter {
    fn hash_into(&self, mix: &mut Mix) {
        self.layer_mask.hash_into(mix);
        self.min_age_ticks.hash_into(mix);
    }
}

impl DetState for PairFilter {
    const STATE_TAG: [u8; 8] = *b"RGCOLFLT";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.layer_mask);
        w.u64(self.min_age_ticks);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            layer_mask: r.u32()?,
            min_age_ticks: r.u64()?,
        })
    }
}

/// Chooses the direction and depth along which an overlapping pair is pushed apart.
///
/// The default [`ContactPolicy::direction`] is [`planar_direction`] with the flags from
/// [`ContactPolicy::slippery`] and [`ContactPolicy::aloft`] (both `false` by default).
pub trait ContactPolicy<U> {
    /// Whether the pair must never be classified as a landing.
    fn slippery(&self, a: &CollideBody<U>, b: &CollideBody<U>) -> bool {
        let _ = (a, b);
        false
    }

    /// Whether `body` is airborne (a moving pair with an airborne body lands).
    fn aloft(&self, body: &CollideBody<U>) -> bool {
        let _ = body;
        false
    }

    /// The contact of the overlapping pair `q`.
    fn direction(&self, q: &ContactQuery<'_, U>, params: &StepParams) -> PairContact {
        let flags = DirectionFlags {
            slippery: self.slippery(q.a.0, q.b.0),
            aloft: [self.aloft(q.a.0), self.aloft(q.b.0)],
        };
        planar_direction(q, flags, params)
    }
}

/// What one pair did over a whole step, passed to [`ContactHooks::on_pair`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairOutcome {
    /// Index of the first body in the step's slice.
    pub a: usize,
    /// Index of the second body.
    pub b: usize,
    /// Whether the pair touched in the swept response or the first solver pass.
    pub touching: bool,
    /// Normal impulse over the step (kg·m/s), combined by [`super::solver::add_impulse`].
    pub impulse: f32,
    /// Largest closing speed (m/s) one response removed.
    pub removed_speed: f32,
    /// The pair's response numbers this step.
    pub response: PairResponse,
}

impl PairOutcome {
    /// Whether the pair touched but got no response because contact retention or
    /// [`ContactHooks::select_contacts`] dropped it. [`Self::impulse`] and [`Self::removed_speed`]
    /// are then the scores of [`ContactCandidate`]: what the contact would have exchanged without
    /// bounce, not what the bodies received.
    #[must_use]
    pub fn dropped(&self) -> bool {
        self.touching && !self.response.enabled
    }
}

/// The game's hooks into [`crate::collide::step::step_contacts`]. Every method has a neutral
/// default; [`NoHooks`] uses them all.
pub trait ContactHooks<U>: ContactPolicy<U> {
    /// The collision model of a [`crate::collide::shape::ColliderShape::Hull`] body, or `None` to
    /// use its bounding sphere.
    fn hull(&self, body: &CollideBody<U>) -> Option<Arc<CollisionModel>> {
        let _ = body;
        None
    }

    /// The layers of `body` for [`PairFilter`].
    fn layers(&self, body: &CollideBody<U>) -> BodyLayers {
        let _ = body;
        BodyLayers::ALL
    }

    /// The age of `body` in ticks for [`PairFilter::min_age_ticks`].
    fn age_ticks(&self, body: &CollideBody<U>) -> u64 {
        let _ = body;
        u64::MAX
    }

    /// The game's own pair filter, after [`PairFilter`]: `false` drops the pair for this step.
    fn allow_pair(&mut self, a: &CollideBody<U>, b: &CollideBody<U>) -> bool {
        let _ = (a, b);
        true
    }

    /// The pair's response numbers this step, from `base` ([`super::ResponseParams::base_response`]).
    fn pair_response(&mut self, a: &CollideBody<U>, b: &CollideBody<U>, base: PairResponse) -> PairResponse {
        let _ = (a, b);
        base
    }

    /// The overlap `(normal, depth)` of the pair's motion over the step (from each body's `start`
    /// to its `position`), or `None` for no swept contact. The default sweeps nothing.
    fn swept_overlap(
        &mut self,
        a: (&CollideBody<U>, &Geom),
        b: (&CollideBody<U>, &Geom),
        memo: &mut PairMemo,
        params: &StepParams,
    ) -> Option<(Vec3, f32)> {
        let _ = (a, b, memo, params);
        None
    }

    /// The velocity response of a [`PairResponse::custom`] pair after its push-out: returns
    /// `(impulse, removed closing speed)`. The default changes no velocity.
    ///
    /// Only the pair's two bodies are reachable (`a` is the pair's first body), so the hook cannot
    /// reorder the step's slice or touch a body of another pair. The step's records and impacts
    /// name the ids the bodies had when the step began, whatever the hook writes to `id`.
    fn custom_response(
        &mut self,
        a: &mut CollideBody<U>,
        b: &mut CollideBody<U>,
        contact: PairContact,
        closing: f32,
    ) -> (f32, f32) {
        let _ = (a, b, contact);
        (0.0, det_max(closing, 0.0))
    }

    /// [`Self::custom_response`] with the pair's [`PairResponse::share`] flags: `share[0]` is
    /// `false` when `a` must not move. The step calls this method; the default forwards to
    /// [`Self::custom_response`] without the flags.
    fn custom_response_shared(
        &mut self,
        a: &mut CollideBody<U>,
        b: &mut CollideBody<U>,
        contact: PairContact,
        closing: f32,
        share: [bool; 2],
    ) -> (f32, f32) {
        let _ = share;
        self.custom_response(a, b, contact, closing)
    }

    /// Put `body` (index `index` of the step's slice) back to a contact the game held during its
    /// motion, such as a terrain contact, before pairs respond.
    ///
    /// Asked once per moving body of a pair, in body order, after the first detection. `swept`
    /// says whether any pair of the body had a swept contact. When a body is restored, detection
    /// runs once more over the same pairs from the restored positions; pairs that only the
    /// restored positions would form are not searched for. A non-finite answer is ignored. The
    /// default restores nothing.
    fn restore_held(&mut self, index: usize, body: &CollideBody<U>, swept: bool) -> Option<HeldRestore> {
        let _ = (index, body, swept);
        None
    }

    /// The step's contact retention, read once per step. The default keeps every contact.
    fn retention(&self) -> ContactRetention {
        ContactRetention::All
    }

    /// Whether [`ContactRetention::LastAccepted`] keeps only one contact of `body`.
    fn single_contact(&self, body: &CollideBody<U>) -> bool {
        let _ = body;
        false
    }

    /// Sort key of a pair in [`ContactRetention::LastAccepted`]: lower keys are visited first, so
    /// the highest accepted key of a body wins. It must depend only on simulation state. The
    /// default is the pair order `[index of a, index of b, 0]`.
    fn retention_key(&self, a: &CollideBody<U>, b: &CollideBody<U>, pair: (usize, usize)) -> [u64; 3] {
        let _ = (a, b);
        [pair.0 as u64, pair.1 as u64, 0]
    }

    /// Whether the step calls [`Self::select_contacts`], which makes it detect the contact of
    /// every pair before the first response.
    fn wants_candidates(&self) -> bool {
        false
    }

    /// Edit the whole candidate list between detection and response, after the step's own
    /// [`ContactRetention`]. Candidates are in pair order; only
    /// [`ContactCandidate::accepted`], [`ContactCandidate::impulse`],
    /// [`ContactCandidate::closing`] and [`ContactCandidate::response`] are read back.
    fn select_contacts(&mut self, bodies: &[CollideBody<U>], candidates: &mut [ContactCandidate]) {
        let _ = (bodies, candidates);
    }

    /// Called once per pair after the solver, in pair order, before the ground pass.
    fn on_pair(&mut self, bodies: &[CollideBody<U>], outcome: &PairOutcome) {
        let _ = (bodies, outcome);
    }
}

/// Hooks with every default: no hulls, every pair, the base response, no sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoHooks;

impl<U> ContactPolicy<U> for NoHooks {}
impl<U> ContactHooks<U> for NoHooks {}
