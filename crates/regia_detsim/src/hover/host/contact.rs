// SPDX-License-Identifier: MPL-2.0
//! Hull-hull and hull-obstacle contact for a [`HoverFleet`] (ADR-10747).
//!
//! [`HoverFleet::step_all`] moves every hull and leaves them free to overlap. A host that wants the
//! hulls to collide calls [`HoverFleet::resolve_contacts`] right after it, every tick, with a
//! [`HullContactSetup`]: each hull type's [`HullCollider`] (its height and mass), the static
//! obstacles ([`StaticBox`], the ground vehicles' obstacle type) and the [`HullContactConfig`].
//!
//! Each hull is an oriented box in XZ, `half_length` along the nose and `half_width` across (the
//! footprint its [`FleetHull`] already has for the ground attitude), with a vertical extent of
//! `±half_height_m` around its position: a hull hopping over another does not touch it. The contact
//! is the one of the dynamic ground vehicles (`ground_vehicle::dynamic::contact`, ADR-10567), the
//! same box test shared with them:
//!
//! 1. **Separating axes** (Gottschalk, Lin and Manocha, "OBBTree", SIGGRAPH 1996; C. Ericson,
//!    *Real-Time Collision Detection*, 2005, § 4.4): the axis of least overlap is the normal, the
//!    incident box's deepest vertex (or the midpoint of an edge lying flat) the contact point.
//! 2. **Impulse** (the sequential-impulse response: D. Baraff, *Physically Based Modeling*, SIGGRAPH
//!    1997; E. Catto, "Iterative Dynamics with Temporal Coherence", GDC 2005): a closing pair takes
//!    `j = -(1 + e) vn / K`, `K = 1/ma + 1/mb + (ra x n)^2 / Ia + (rb x n)^2 / Ib`, with the yaw
//!    inertia of a uniform box `I = m (a^2 + b^2) / 3` (half extents `a`, `b`), then a Coulomb-capped
//!    tangential impulse.
//! 3. **Push:** the overlap past [`SLOP_M`] times `push_fraction`, split by inverse mass.
//!
//! Only the horizontal velocity (`velocity[0]`, `velocity[2]`), the yaw rate and the XZ position
//! change; the hover step answers them on the next tick. One pass visits the hull pairs `(i, j)`,
//! `i < j`, in slot order, then every hull against every obstacle in slice order; each pair sees the
//! corrections of the pairs before it. `O(n^2)` with a bounding-circle reject: meant for the tens of
//! hulls of a match, not thousands. Lockstep arithmetic throughout (`+ - * /`, `sqrt`, `sin`, `cos`
//! through [`crate::math`]), no allocation (reserve `contacts`).

use core::fmt;

use crate::float::{det_max, det_min};
use crate::ground_vehicle::dynamic::contact::{Manifold, Obb, StaticBox, overlap};
use crate::math;

use crate::ground_vehicle::dynamic::contact::SLOP_M;

use super::{FleetHull, HoverBody, HoverFleet};

/// A hull type's collision numbers (one per [`FleetHull`], same index).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HullCollider {
    /// Half the hull's height, meters: its box spans `pos[1] ± half_height_m`. Valid: above 0, at
    /// most 100.
    pub half_height_m: f32,
    /// Mass, kg (only the ratio between two hulls matters). Valid: 1e-6 to 1e7.
    pub mass_kg: f32,
}

impl HullCollider {
    /// 0.75 m half height, 1000 kg.
    pub const DEFAULT: HullCollider = HullCollider {
        half_height_m: 0.75,
        mass_kg: 1000.0,
    };

    fn validate(&self, hull_type: u32) -> Result<(), HullContactError> {
        // The contacts divide by the mass: far enough below 1e-6 kg its inverse is infinite.
        for (field, value, min, max) in [
            ("half_height_m", self.half_height_m, f32::from_bits(1), 100.0),
            ("mass_kg", self.mass_kg, 1.0e-6, 1.0e7),
        ] {
            if !(min..=max).contains(&value) {
                return Err(HullContactError::BadCollider {
                    hull_type,
                    field,
                    value,
                });
            }
        }
        Ok(())
    }
}

impl Default for HullCollider {
    fn default() -> Self {
        HullCollider::DEFAULT
    }
}

/// The contact settings of a hover fleet.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HullContactConfig {
    /// Contact passes per tick. Valid: 1 to 8.
    pub iterations: u32,
    /// Restitution of every contact. Valid: 0 to 1.
    pub restitution: f32,
    /// Coulomb friction coefficient of every contact. Valid: 0 to 3.
    pub friction: f32,
    /// The share of the overlap (past [`SLOP_M`]) pushed out per pass. Valid: above 0, at most 1.
    pub push_fraction: f32,
}

impl HullContactConfig {
    /// Two passes, restitution 0.3, friction 0.3, push 0.8.
    pub const DEFAULT: HullContactConfig = HullContactConfig {
        iterations: 2,
        restitution: 0.3,
        friction: 0.3,
        push_fraction: 0.8,
    };

    /// `Ok` when every field is finite and valid; otherwise [`HullContactError::BadConfig`].
    pub fn validate(&self) -> Result<(), HullContactError> {
        let bad = |field: &'static str, value: f32| HullContactError::BadConfig { field, value };
        if self.iterations == 0 || self.iterations > 8 {
            return Err(bad("iterations", self.iterations as f32));
        }
        for (field, value, lo_open, max) in [
            ("restitution", self.restitution, false, 1.0),
            ("friction", self.friction, false, 3.0),
            ("push_fraction", self.push_fraction, true, 1.0),
        ] {
            let low_ok = if lo_open { value > 0.0 } else { value >= 0.0 };
            if !(value.is_finite() && low_ok && value <= max) {
                return Err(bad(field, value));
            }
        }
        Ok(())
    }
}

impl Default for HullContactConfig {
    fn default() -> Self {
        HullContactConfig::DEFAULT
    }
}

/// Everything [`HoverFleet::resolve_contacts`] reads besides the fleet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullContactSetup<'a> {
    /// One collider per hull type, by the type's index; a type past the end reads the last entry,
    /// and an empty slice reads [`HullCollider::DEFAULT`] for every type.
    pub colliders: &'a [HullCollider],
    /// Static obstacles; one that fails [`StaticBox::validate`] is skipped.
    pub obstacles: &'a [StaticBox],
    /// The contact settings.
    pub config: HullContactConfig,
}

impl Default for HullContactSetup<'_> {
    fn default() -> Self {
        HullContactSetup {
            colliders: &[],
            obstacles: &[],
            config: HullContactConfig::DEFAULT,
        }
    }
}

/// What a hull touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum HullContactOther {
    /// Another hull, by slot.
    Hull(u32),
    /// A static obstacle, by its index in [`HullContactSetup::obstacles`].
    Obstacle(u32),
}

/// One resolved contact (for the game's damage and sound rules).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HullContact {
    /// The pass that found it (0-based).
    pub pass: u32,
    /// The hull's slot (the lower one of a hull pair).
    pub hull: u32,
    /// The other body.
    pub other: HullContactOther,
    /// Overlap before the push, meters.
    pub depth: f32,
    /// Contact normal `[x, z]` from `hull` to `other`.
    pub normal: [f32; 2],
    /// Contact point `[x, z]`.
    pub point: [f32; 2],
    /// Normal impulse, N·s (0 when the pair was already separating).
    pub impulse: f32,
    /// Closing speed along the normal before the impulse, m/s (0 when separating).
    pub closing_m_s: f32,
}

/// Why [`HoverFleet::resolve_contacts`] refused a call. [`HullContactError::code`] is the protocol
/// code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HullContactError {
    /// A [`HullContactConfig`] field is out of range (`bad_config`).
    BadConfig {
        /// The field.
        field: &'static str,
        /// Its value.
        value: f32,
    },
    /// A [`HullCollider`] field is out of range (`bad_collider`).
    BadCollider {
        /// The hull type's index.
        hull_type: u32,
        /// The field.
        field: &'static str,
        /// Its value.
        value: f32,
    },
}

impl HullContactError {
    /// The error code: lowercase ascii.
    pub const fn code(&self) -> &'static str {
        match self {
            HullContactError::BadConfig { .. } => "bad_config",
            HullContactError::BadCollider { .. } => "bad_collider",
        }
    }

    /// The field at fault.
    pub const fn field(&self) -> &'static str {
        match self {
            HullContactError::BadConfig { field, .. } | HullContactError::BadCollider { field, .. } => field,
        }
    }
}

impl fmt::Display for HullContactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HullContactError::BadConfig { field, value } => {
                write!(f, "bad_config: hull contact `{field}` = {value} is out of range")
            }
            HullContactError::BadCollider {
                hull_type,
                field,
                value,
            } => write!(
                f,
                "bad_collider: hull type {hull_type} `{field}` = {value} is out of range"
            ),
        }
    }
}

impl std::error::Error for HullContactError {}

fn collider_of(colliders: &[HullCollider], hull_type: u32) -> &HullCollider {
    colliders
        .get(hull_type as usize)
        .or(colliders.last())
        .unwrap_or(&HullCollider::DEFAULT)
}

fn obb_of(hull: &FleetHull, collider: &HullCollider, body: &HoverBody) -> Obb {
    Obb::new(
        [body.pos[0], body.pos[2]],
        body.state.yaw,
        hull.half_length,
        hull.half_width,
        [
            body.pos[1] - collider.half_height_m,
            body.pos[1] + collider.half_height_m,
        ],
    )
}

/// The vertical and bounding-circle rejects of the box test, without building the boxes (no trig):
/// the same expressions as `overlap`'s first two checks, so a pair this refuses is a pair `overlap`
/// refuses too, and the contacts keep their bits.
fn may_touch(
    (ha, ca, pa): (&FleetHull, &HullCollider, [f32; 3]),
    (hb, cb, pb): (&FleetHull, &HullCollider, [f32; 3]),
) -> bool {
    let (a_min, a_max) = (pa[1] - ca.half_height_m, pa[1] + ca.half_height_m);
    let (b_min, b_max) = (pb[1] - cb.half_height_m, pb[1] + cb.half_height_m);
    if a_max <= b_min || b_max <= a_min {
        return false;
    }
    let d = [pb[0] - pa[0], pb[2] - pa[2]];
    let reach = math::sqrt(ha.half_length * ha.half_length + ha.half_width * ha.half_width)
        + math::sqrt(hb.half_length * hb.half_length + hb.half_width * hb.half_width);
    d[0] * d[0] + d[1] * d[1] < reach * reach
}

/// One body's mutable part and mass terms in a contact.
struct Side<'a> {
    body: Option<&'a mut HoverBody>,
    center: [f32; 2],
    inv_mass: f32,
    inv_inertia: f32,
}

#[inline]
fn dot(a: [f32; 2], b: [f32; 2]) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}

/// The yaw torque of a unit force `n` at the offset `r`: `r.z n.x - r.x n.z` (a positive yaw rate
/// turns the nose from +Z toward +X).
#[inline]
fn cross(r: [f32; 2], n: [f32; 2]) -> f32 {
    r[1] * n[0] - r[0] * n[1]
}

impl Side<'_> {
    fn hull<'b>(hull: &FleetHull, collider: &HullCollider, body: &'b mut HoverBody) -> Side<'b> {
        let (a, b) = (hull.half_length, hull.half_width);
        let inertia = collider.mass_kg * (a * a + b * b) / 3.0;
        Side {
            center: [body.pos[0], body.pos[2]],
            inv_mass: 1.0 / collider.mass_kg,
            inv_inertia: if inertia > 0.0 { 1.0 / inertia } else { 0.0 },
            body: Some(body),
        }
    }

    fn velocity_at(&self, r: [f32; 2]) -> [f32; 2] {
        match &self.body {
            Some(b) => {
                let (v, w) = (b.state.velocity, b.state.yaw_rate);
                [v[0] + w * r[1], v[2] - w * r[0]]
            }
            None => [0.0, 0.0],
        }
    }

    fn apply(&mut self, dir: [f32; 2], j: f32, r: [f32; 2]) {
        let (inv_mass, inv_inertia) = (self.inv_mass, self.inv_inertia);
        if let Some(b) = self.body.as_deref_mut() {
            b.state.velocity[0] += inv_mass * j * dir[0];
            b.state.velocity[2] += inv_mass * j * dir[1];
            b.state.yaw_rate += inv_inertia * j * cross(r, dir);
        }
    }

    fn push(&mut self, dir: [f32; 2], distance: f32) {
        if let Some(b) = self.body.as_deref_mut() {
            b.pos[0] += dir[0] * distance;
            b.pos[2] += dir[1] * distance;
        }
    }
}

/// Resolve one manifold between `a` and `b`; returns `(impulse, closing speed)`.
fn resolve(a: &mut Side<'_>, b: &mut Side<'_>, m: &Manifold, config: &HullContactConfig) -> (f32, f32) {
    let n = m.normal;
    let ra = [m.point[0] - a.center[0], m.point[1] - a.center[1]];
    let rb = [m.point[0] - b.center[0], m.point[1] - b.center[1]];
    let va = a.velocity_at(ra);
    let vb = b.velocity_at(rb);
    let rel = [vb[0] - va[0], vb[1] - va[1]];
    let vn = dot(rel, n);
    let ca = cross(ra, n);
    let cb = cross(rb, n);
    let k = a.inv_mass + b.inv_mass + ca * ca * a.inv_inertia + cb * cb * b.inv_inertia;
    let mut impulse = 0.0;
    let mut closing = 0.0;
    if vn < 0.0 && k > 0.0 {
        closing = -vn;
        impulse = -(1.0 + config.restitution) * vn / k;
        a.apply(n, -impulse, ra);
        b.apply(n, impulse, rb);
        let va = a.velocity_at(ra);
        let vb = b.velocity_at(rb);
        let rel = [vb[0] - va[0], vb[1] - va[1]];
        let vn2 = dot(rel, n);
        let tangent = [rel[0] - vn2 * n[0], rel[1] - vn2 * n[1]];
        let speed = math::sqrt(dot(tangent, tangent));
        if speed > 1.0e-6 {
            let t = [tangent[0] / speed, tangent[1] / speed];
            let ta = cross(ra, t);
            let tb = cross(rb, t);
            let kt = a.inv_mass + b.inv_mass + ta * ta * a.inv_inertia + tb * tb * b.inv_inertia;
            if kt > 0.0 {
                let jt = det_min(speed / kt, config.friction * impulse);
                a.apply(t, jt, ra);
                b.apply(t, -jt, rb);
            }
        }
    }
    let lin = a.inv_mass + b.inv_mass;
    if lin > 0.0 {
        let push = det_max(m.depth - SLOP_M, 0.0) * config.push_fraction;
        a.push(n, -(push * (a.inv_mass / lin)));
        b.push(n, push * (b.inv_mass / lin));
    }
    (impulse, closing)
}

impl HoverFleet {
    /// The contact passes for the hulls (see the module docs): call it right after
    /// [`HoverFleet::step_all`] each tick. Appends the contacts found to `contacts` (not cleared;
    /// reserve its capacity to keep the tick free of allocation) and returns how many it appended.
    /// The configuration and every collider are validated first; nothing changes on an error.
    pub fn resolve_contacts(
        &mut self,
        setup: &HullContactSetup<'_>,
        contacts: &mut Vec<HullContact>,
    ) -> Result<u32, HullContactError> {
        // O(n^2) pairs: tens of hulls stay far under 0.1 ms, a few hundred do not.
        let _span = tracing::trace_span!("detsim_hover_contacts", hulls = self.bodies.len()).entered();
        setup.config.validate()?;
        for (index, collider) in setup.colliders.iter().enumerate() {
            collider.validate(index as u32)?;
        }
        let config = setup.config;
        let mut count = 0_u32;
        for pass in 0..config.iterations {
            for i in 0..self.bodies.len() {
                for j in i + 1..self.bodies.len() {
                    let (hi, hj) = (self.hull_of[i], self.hull_of[j]);
                    let (hull_i, hull_j) = (&self.hulls[hi as usize], &self.hulls[hj as usize]);
                    let (ci, cj) = (collider_of(setup.colliders, hi), collider_of(setup.colliders, hj));
                    let (lo, rest) = self.bodies.split_at_mut(j);
                    let (bi, bj) = (&mut lo[i], &mut rest[0]);
                    if !may_touch((hull_i, ci, bi.pos), (hull_j, cj, bj.pos)) {
                        continue;
                    }
                    let Some(m) = overlap(&obb_of(hull_i, ci, bi), &obb_of(hull_j, cj, bj)) else {
                        continue;
                    };
                    let mut a = Side::hull(hull_i, ci, bi);
                    let mut b = Side::hull(hull_j, cj, bj);
                    let (impulse, closing) = resolve(&mut a, &mut b, &m, &config);
                    count += 1;
                    contacts.push(HullContact {
                        pass,
                        hull: i as u32,
                        other: HullContactOther::Hull(j as u32),
                        depth: m.depth,
                        normal: m.normal,
                        point: m.point,
                        impulse,
                        closing_m_s: closing,
                    });
                }
            }
            for (i, body) in self.bodies.iter_mut().enumerate() {
                let ht = self.hull_of[i];
                let hull = &self.hulls[ht as usize];
                let collider = collider_of(setup.colliders, ht);
                for (o, obstacle) in setup.obstacles.iter().enumerate() {
                    if obstacle.validate().is_err() {
                        continue;
                    }
                    let Some(m) = overlap(&obb_of(hull, collider, body), &Obb::of_static(obstacle)) else {
                        continue;
                    };
                    let mut a = Side::hull(hull, collider, body);
                    let mut b = Side {
                        body: None,
                        center: obstacle.center,
                        inv_mass: 0.0,
                        inv_inertia: 0.0,
                    };
                    let (impulse, closing) = resolve(&mut a, &mut b, &m, &config);
                    count += 1;
                    contacts.push(HullContact {
                        pass,
                        hull: i as u32,
                        other: HullContactOther::Obstacle(o as u32),
                        depth: m.depth,
                        normal: m.normal,
                        point: m.point,
                        impulse,
                        closing_m_s: closing,
                    });
                }
            }
        }
        Ok(count)
    }

    /// The overlap depth of two hulls' boxes, meters (0 when they do not touch, or a slot does not
    /// exist), with these colliders: for tests and debug views.
    pub fn hull_overlap(&self, colliders: &[HullCollider], a: u32, b: u32) -> f32 {
        let (Some(ba), Some(bb)) = (self.get(a), self.get(b)) else {
            return 0.0;
        };
        let (ha, hb) = (self.hull_of[a as usize], self.hull_of[b as usize]);
        let oa = obb_of(&self.hulls[ha as usize], collider_of(colliders, ha), ba);
        let ob = obb_of(&self.hulls[hb as usize], collider_of(colliders, hb), bb);
        overlap(&oa, &ob).map_or(0.0, |m| m.depth)
    }
}

#[cfg(test)]
mod tests;
