// SPDX-License-Identifier: MPL-2.0
//! Contact reports of the contact step.

use crate::arena::EntityId;
use crate::linalg::Vec3;

/// One contact of a step, reported in `(a, b)` id order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactRecord {
    /// The body with the lower id.
    pub a: EntityId,
    /// The body with the higher id.
    pub b: EntityId,
    /// Unit direction from `a` towards `b` along which the pair was first pushed apart this step.
    pub normal: Vec3,
    /// Midpoint of the two bodies' reference points when the contact was first found this step.
    pub point: Vec3,
    /// Separation (m) along `normal` the pair needed when first found (before slop and caps).
    pub penetration: f32,
    /// Normal approach speed (m/s, `>= 0`) from the velocities at the start of the step, before any
    /// response: `max((va - vb) · normal_ab, 0)`.
    pub closing_speed: f32,
    /// Total normal impulse (kg·m/s) the pair exchanged over the step.
    pub normal_impulse: f32,
}

/// One pair that exchanged an impulse with a start-of-step relative speed above
/// [`crate::collide::ContactParams::collided_speed2`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactImpact {
    /// First body of the pair (pair order).
    pub a: EntityId,
    /// Second body of the pair.
    pub b: EntityId,
    /// Squared relative speed (m²/s²) at the start of the step.
    pub speed2: f32,
}

/// Sort `records` by `(a, b)`; equal keys keep their order.
pub fn sort_records(records: &mut [ContactRecord]) {
    records.sort_by_key(|r| (r.a, r.b));
}
