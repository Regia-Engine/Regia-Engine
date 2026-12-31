// SPDX-License-Identifier: MPL-2.0
//! Which detected contacts of a step get a response: the last-accepted-contact rule, the candidate
//! list a game hook may edit, and the pose a hook restores before detection runs again.

use crate::collide::CollideBody;
use crate::collide::pair::PairContact;
use crate::linalg::Vec3;

use super::hooks::ContactHooks;
use super::solver::PairResponse;

/// Which contacts [`crate::collide::step::step_contacts`] keeps between detection and response.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ContactRetention {
    /// Every contact gets its response.
    #[default]
    All,
    /// A body that [`ContactHooks::single_contact`] flags responds to one contact only.
    ///
    /// The pairs are visited in ascending [`ContactHooks::retention_key`] order (ties in pair
    /// order). A pair is *accepted* when it has a flagged body and a contact, and at least one of
    /// its two bodies has a velocity component of magnitude `>= rest_speed`. Each accepted pair
    /// replaces the pair stored for each of its flagged bodies, so the last one stays. A pair then
    /// moves a flagged body only when it is that body's stored pair; the other body of the pair is
    /// judged by its own flag. A pair that moves neither body is dropped.
    LastAccepted {
        /// Speed (m/s, per velocity component) below which a body counts as still. A pair of two
        /// still bodies is not accepted.
        rest_speed: f32,
    },
}

/// One detected pair between detection and response, passed to [`ContactHooks::select_contacts`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactCandidate {
    /// Index of the pair's first body in the step's slice.
    pub a: usize,
    /// Index of the second body.
    pub b: usize,
    /// The swept contact when its remaining crossing exceeds
    /// [`super::ResponseParams::slop`], else the overlap at the bodies' current positions. `None`
    /// when the pair does not touch, or when no rule asked for the contact of this pair.
    pub contact: Option<PairContact>,
    /// Normal impulse (kg·m/s) that stops the approach without bounce: `closing / (wa + wb)`, with
    /// `wa`, `wb` the inverse masses. `0` when the bodies do not approach or neither can move.
    pub impulse: f32,
    /// Approach speed `(va - vb) · dir` (m/s), `0` under the same conditions as
    /// [`Self::impulse`].
    pub closing: f32,
    /// Whether the pair counts as a contact. An accepted pair whose response ends up disabled is
    /// reported as dropped, with [`Self::impulse`] and [`Self::closing`].
    pub accepted: bool,
    /// The response the pair gets. Clearing [`PairResponse::enabled`] drops the contact; clearing
    /// one side of [`PairResponse::share`] holds that body.
    pub response: PairResponse,
}

/// The pose and velocity [`ContactHooks::restore_held`] puts a body back to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeldRestore {
    /// World position the body returns to.
    pub position: Vec3,
    /// World velocity the body continues with.
    pub velocity: Vec3,
}

/// Score `candidate` from the bodies' current velocities.
pub(crate) fn score<U>(bodies: &[CollideBody<U>], candidate: &mut ContactCandidate) {
    let (a, b) = (&bodies[candidate.a], &bodies[candidate.b]);
    let total = a.inv_mass + b.inv_mass;
    (candidate.impulse, candidate.closing) = match candidate.contact {
        Some(c) => {
            let closing = (a.velocity - b.velocity).dot(c.dir);
            if closing > 0.0 && total > 0.0 {
                (closing / total, closing)
            } else {
                (0.0, 0.0)
            }
        }
        None => (0.0, 0.0),
    };
}

/// Reusable buffers of [`retain_last_accepted`].
#[derive(Debug, Default)]
pub(crate) struct RetentionScratch {
    order: Vec<([u64; 3], usize)>,
    stored: Vec<Option<usize>>,
}

/// Apply [`ContactRetention::LastAccepted`] to `candidates`: sets `accepted`, clears the share of
/// each flagged body whose stored pair is another one, and disables the pairs kept by neither.
///
/// A pair already disabled by [`ContactHooks::pair_response`] is not accepted, so it never takes
/// the place of a contact that gets a response.
pub(crate) fn retain_last_accepted<U, H: ContactHooks<U> + ?Sized>(
    bodies: &[CollideBody<U>],
    candidates: &mut [ContactCandidate],
    rest_speed: f32,
    hooks: &H,
    scratch: &mut RetentionScratch,
) {
    let still = |v: Vec3| v.x.abs() < rest_speed && v.y.abs() < rest_speed && v.z.abs() < rest_speed;
    let RetentionScratch { order, stored } = scratch;
    order.clear();
    order.extend(candidates.iter().enumerate().map(|(k, c)| {
        let key = hooks.retention_key(&bodies[c.a], &bodies[c.b], (c.a, c.b));
        (key, k)
    }));
    order.sort_unstable();
    stored.clear();
    stored.resize(bodies.len(), None);
    for &(_, k) in order.iter() {
        let c = &mut candidates[k];
        let sides = [c.a, c.b];
        let single = sides.map(|i| hooks.single_contact(&bodies[i]));
        c.accepted = c.response.enabled
            && single != [false, false]
            && c.contact.is_some()
            && !sides.iter().all(|&i| still(bodies[i].velocity));
        if c.accepted {
            for (i, flagged) in sides.into_iter().zip(single) {
                if flagged {
                    stored[i] = Some(k);
                }
            }
        }
    }
    for (k, c) in candidates.iter_mut().enumerate() {
        let kept = [c.a, c.b].map(|i| !hooks.single_contact(&bodies[i]) || stored[i] == Some(k));
        for (share, kept) in c.response.share.iter_mut().zip(kept) {
            *share &= kept;
        }
        c.response.enabled &= kept != [false, false];
    }
}
