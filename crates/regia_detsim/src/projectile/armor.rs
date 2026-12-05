// SPDX-License-Identifier: MPL-2.0
//! Penetration and ricochet rules for lockstep projectiles (ADR-10747).
//!
//! [`super::step`] ends a projectile, bounces it or rests it at its first contact. [`step_armored`]
//! runs the same step with a [`PenetrationParams`] (the projectile kind's penetration and ricochet
//! numbers) and an [`ArmoredHits`] (the hit seam plus the [`Armor`] of the surface hit), and at a
//! contact applies, in this order:
//!
//! 1. **Ricochet.** The grazing angle is the angle between the velocity and the surface,
//!    `sin(graze) = -dot(v, n) / |v|`. At or below [`PenetrationParams::ricochet_angle_deg`] (and on a
//!    surface whose [`Armor::ricochet`] is true, with ricochets left) the projectile glances off:
//!    `v' = (v - n vn)(1 - ricochet_friction) - n vn ricochet_restitution`, the bounce formula of
//!    ADR-8509 with the ricochet's own numbers. The comparison is `-vn <= |v| sin(angle)`, so there
//!    is no division by the speed.
//! 2. **Penetration.** The line-of-sight thickness of a flat plate of thickness `T` hit at obliquity
//!    `theta` (from the normal) is `T / cos(theta)`; times the plate's [`Armor::resistance`] it is the
//!    effective thickness `t_eff`. The projectile's [`PenetrationParams::penetration_m`] is the
//!    reference plate it just defeats at [`PenetrationParams::ref_speed_m_s`], and the plate thickness
//!    it defeats grows with the kinetic energy (`v^2`), so the ballistic limit is
//!    `v_bl^2 = ref_speed^2 * t_eff / penetration_m`. A projectile faster than `v_bl` passes through
//!    with the residual speed `v_r = sqrt(v^2 - v_bl^2)` (the Lambert-Jonas residual-velocity relation
//!    with `p = 2`, `a = 1`), its direction unchanged, and continues from the exit point: its center
//!    at `point + dir * (T + 2 r) / cos(theta)`, one radius past the back face.
//! 3. Otherwise the ADR-8509 contact: bounce, rest or end.
//!
//! A contact uses the rest of the tick as before (the projectile stops at the contact or the exit
//! point for this tick), so there is at most one ricochet or penetration per projectile per tick.
//! Each one is reported as a [`ContactEvent`] for the game's damage rules.
//!
//! Give armor to shapes with a back face (a box plate, a body's hull): a half-space has none, so a
//! shot that penetrates one starts the next tick inside it and meets it again at `t = 0`. Arithmetic is IEEE `f32`
//! `+ - * / sqrt` in source order and one [`crate::math::sin`] per eligible contact.

use crate::math;
use crate::site_physics::WorldPhysics;

use super::hits::ShapeRef;
use super::{
    Hit, HitTarget, Impact, LinearScanHits, ProjectileParams, ProjectileParamsError,
    ProjectileParamsErrorKind, ProjectileState, SegmentHits, SegmentQuery,
};

/// A projectile kind's penetration and ricochet numbers (ADR-10747). A match setting, like
/// [`ProjectileParams`]: every peer steps the same values. [`PenetrationParams::NONE`] turns both
/// rules off ([`step_armored`] then answers [`super::step`]'s bits).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PenetrationParams {
    /// Thickness of reference plate (resistance 1), m, the projectile just defeats at normal
    /// incidence at [`PenetrationParams::ref_speed_m_s`]. 0: it never penetrates. Valid: 0 to 100.
    pub penetration_m: f32,
    /// The speed at which `penetration_m` is rated, m/s. Valid: above 0, at most 1e5.
    pub ref_speed_m_s: f32,
    /// Grazing angle, degrees from the surface, at or below which a hit ricochets. 0: it never
    /// ricochets. Valid: 0 to 89.
    pub ricochet_angle_deg: f32,
    /// Share of the normal speed a ricochet keeps (pushed back out of the surface). Valid: 0 to 1.
    pub ricochet_restitution: f32,
    /// Share of the tangential speed a ricochet takes away. Valid: 0 to 1.
    pub ricochet_friction: f32,
    /// Ricochets before the projectile stops ricocheting. A ricochet counts as a bounce in
    /// [`ProjectileState::bounces`], and this cap is compared with that count.
    pub max_ricochets: u16,
}

impl PenetrationParams {
    /// No penetration and no ricochet.
    pub const NONE: PenetrationParams = PenetrationParams {
        penetration_m: 0.0,
        ref_speed_m_s: 1.0,
        ricochet_angle_deg: 0.0,
        ricochet_restitution: 0.0,
        ricochet_friction: 0.0,
        max_ricochets: 0,
    };

    /// Every `f32` field with its valid range `[min, max]`, in declaration order.
    /// `ref_speed_m_s` must also be above 0.
    pub const FIELD_RANGES: &'static [(&'static str, f32, f32)] = &[
        ("penetration_m", 0.0, 100.0),
        ("ref_speed_m_s", 0.0, 1.0e5),
        ("ricochet_angle_deg", 0.0, 89.0),
        ("ricochet_restitution", 0.0, 1.0),
        ("ricochet_friction", 0.0, 1.0),
    ];

    fn field_values(&self) -> [f32; 5] {
        [
            self.penetration_m,
            self.ref_speed_m_s,
            self.ricochet_angle_deg,
            self.ricochet_restitution,
            self.ricochet_friction,
        ]
    }

    /// `Ok` when every field is finite and inside [`PenetrationParams::FIELD_RANGES`] and the
    /// reference speed is above 0; otherwise the first bad field, in declaration order, with the codes
    /// of [`ProjectileParamsErrorKind`]. Call it when a kind is loaded, never per tick.
    pub fn validate(&self) -> Result<(), ProjectileParamsError> {
        for (&(field, min, max), value) in Self::FIELD_RANGES.iter().zip(self.field_values()) {
            let kind = if !value.is_finite() {
                Some(ProjectileParamsErrorKind::NotFinite)
            } else if value < 0.0 {
                Some(ProjectileParamsErrorKind::Negative)
            } else if value < min || value > max || (field == "ref_speed_m_s" && value <= 0.0) {
                Some(ProjectileParamsErrorKind::OutOfRange)
            } else {
                None
            };
            if let Some(kind) = kind {
                return Err(ProjectileParamsError {
                    field,
                    kind,
                    value,
                    range: [min, max],
                });
            }
        }
        Ok(())
    }

    /// The ballistic limit of `armor` at the obliquity whose cosine is `cos_obliquity`, m/s: the
    /// slowest speed that still passes through. `f32::INFINITY` when the projectile cannot penetrate
    /// (no penetration, a solid surface, a grazing or a bad angle).
    pub fn ballistic_limit(&self, armor: &Armor, cos_obliquity: f32) -> f32 {
        let v2 = self.ballistic_limit_sq(armor, cos_obliquity);
        if v2.is_finite() {
            math::sqrt(v2)
        } else {
            f32::INFINITY
        }
    }

    /// `v_bl^2` (see the module docs), or infinity.
    fn ballistic_limit_sq(&self, armor: &Armor, cos_obliquity: f32) -> f32 {
        if !(self.penetration_m > 0.0 && armor.thickness_m.is_finite() && cos_obliquity > 0.0) {
            return f32::INFINITY;
        }
        let effective = armor.thickness_m * armor.resistance / cos_obliquity;
        self.ref_speed_m_s * self.ref_speed_m_s * effective / self.penetration_m
    }
}

impl Default for PenetrationParams {
    fn default() -> Self {
        PenetrationParams::NONE
    }
}

/// The surface a projectile hit, as the penetration and ricochet rules read it (ADR-10747).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Armor {
    /// Plate thickness along its normal, m. `f32::INFINITY`: solid, never penetrated. Valid: above
    /// 0 (finite or infinite).
    pub thickness_m: f32,
    /// How hard the plate is to defeat relative to the reference plate a projectile's
    /// [`PenetrationParams::penetration_m`] is rated against (1: the reference; 2: twice the
    /// thickness of reference plate). Valid: above 0, at most 1000.
    pub resistance: f32,
    /// Whether a shallow hit can glance off it (false: mud, water, sandbags).
    pub ricochet: bool,
}

impl Armor {
    /// A solid, impenetrable surface that ricochets: what a hit with no armor reads.
    pub const SOLID: Armor = Armor {
        thickness_m: f32::INFINITY,
        resistance: 1.0,
        ricochet: true,
    };

    /// A plate of reference resistance, `thickness_m` thick, that ricochets.
    pub const fn plate(thickness_m: f32) -> Self {
        Armor {
            thickness_m,
            resistance: 1.0,
            ricochet: true,
        }
    }

    /// `Ok` when the thickness is above 0 (infinity allowed) and the resistance finite, above 0 and
    /// at most 1000; the error names `thickness_m` or `resistance`.
    pub fn validate(&self) -> Result<(), ProjectileParamsError> {
        let checks = [
            ("thickness_m", self.thickness_m, f32::INFINITY),
            ("resistance", self.resistance, 1000.0),
        ];
        for (field, value, max) in checks {
            let kind = if value.is_nan() || (value.is_infinite() && field == "resistance") {
                Some(ProjectileParamsErrorKind::NotFinite)
            } else if value < 0.0 {
                Some(ProjectileParamsErrorKind::Negative)
            } else if value <= 0.0 || value > max {
                Some(ProjectileParamsErrorKind::OutOfRange)
            } else {
                None
            };
            if let Some(kind) = kind {
                return Err(ProjectileParamsError {
                    field,
                    kind,
                    value,
                    range: [0.0, max],
                });
            }
        }
        Ok(())
    }
}

impl Default for Armor {
    fn default() -> Self {
        Armor::SOLID
    }
}

/// The hit seam with armor (ADR-10747): the first contact of a swept sphere and the [`Armor`] of the
/// surface it touched (`None` reads as [`Armor::SOLID`]). The same determinism rules as
/// [`SegmentHits`].
pub trait ArmoredHits {
    /// The first contact along `query` and its armor, or `None`.
    fn first_armored_hit(&mut self, query: &SegmentQuery) -> Option<(Hit, Option<Armor>)>;
}

impl<T: ArmoredHits + ?Sized> ArmoredHits for &mut T {
    fn first_armored_hit(&mut self, query: &SegmentQuery) -> Option<(Hit, Option<Armor>)> {
        (**self).first_armored_hit(query)
    }
}

/// Any [`SegmentHits`] with every surface solid ([`Armor::SOLID`]): penetration never happens,
/// ricochets still do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Solid<H>(pub H);

impl<H: SegmentHits> ArmoredHits for Solid<H> {
    fn first_armored_hit(&mut self, query: &SegmentQuery) -> Option<(Hit, Option<Armor>)> {
        self.0.first_hit(query).map(|hit| (hit, None))
    }
}

/// A [`SegmentHits`] with the armor looked up from the hit (its target, point or normal) by a
/// closure: `ArmorFn { hits, armor: |hit: &Hit| ... }`. The closure must be lockstep code.
#[derive(Debug, Clone, Copy)]
pub struct ArmorFn<H, F> {
    /// The geometry.
    pub hits: H,
    /// The armor of a hit.
    pub armor: F,
}

impl<H: SegmentHits, F: FnMut(&Hit) -> Option<Armor>> ArmoredHits for ArmorFn<H, F> {
    fn first_armored_hit(&mut self, query: &SegmentQuery) -> Option<(Hit, Option<Armor>)> {
        let hit = self.hits.first_hit(query)?;
        let armor = (self.armor)(&hit);
        Some((hit, armor))
    }
}

/// The reference [`ArmoredHits`]: a [`LinearScanHits`] and an armor per shape, parallel to its
/// `planes`, `boxes` and `spheres` (a missing or `None` entry is [`Armor::SOLID`]). The hit is the
/// one [`LinearScanHits`] answers, bit for bit.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ArmoredScan {
    /// The shapes.
    pub shapes: LinearScanHits,
    /// `plane_armor[i]` is the armor of `shapes.planes[i]`.
    pub plane_armor: Vec<Option<Armor>>,
    /// `box_armor[i]` is the armor of `shapes.boxes[i]`.
    pub box_armor: Vec<Option<Armor>>,
    /// `sphere_armor[i]` is the armor of `shapes.spheres[i]`.
    pub sphere_armor: Vec<Option<Armor>>,
}

impl ArmoredHits for ArmoredScan {
    fn first_armored_hit(&mut self, query: &SegmentQuery) -> Option<(Hit, Option<Armor>)> {
        let (hit, shape) = self.shapes.first_hit_shape(query)?;
        let armor = match shape {
            ShapeRef::Plane(i) => self.plane_armor.get(i),
            ShapeRef::Box(i) => self.box_armor.get(i),
            ShapeRef::Sphere(i) => self.sphere_armor.get(i),
        };
        Some((hit, armor.copied().flatten()))
    }
}

/// What a projectile did at a contact it survived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ContactKind {
    /// It glanced off (`ricochet`).
    Ricochet,
    /// It passed through (`penetration`).
    Penetration,
}

impl ContactKind {
    /// The kind's name: `ricochet` or `penetration`.
    pub const fn name(self) -> &'static str {
        match self {
            ContactKind::Ricochet => "ricochet",
            ContactKind::Penetration => "penetration",
        }
    }
}

/// A ricochet or a penetration, on the tick it happened (for damage, decals and sound).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ContactEvent {
    /// The pool slot (0 from a lone [`step_armored`]).
    pub slot: u16,
    /// Ricochet or penetration.
    pub kind: ContactKind,
    /// The center at the contact.
    pub point: [f32; 3],
    /// The surface normal at the contact.
    pub normal: [f32; 3],
    /// What was hit.
    pub target: HitTarget,
    /// Speed into the contact, m/s.
    pub speed_in: f32,
    /// Speed out of it, m/s.
    pub speed_out: f32,
    /// Where the projectile left the surface: the exit point of a penetration, `point` for a
    /// ricochet.
    pub exit: [f32; 3],
    /// The projectile's velocity after the contact, m/s.
    pub velocity_out: [f32; 3],
    /// Its age in ticks after this tick.
    pub age_ticks: u32,
}

/// What one [`step_armored`] tick did: the end (as [`super::step`]) and a ricochet or penetration.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ArmoredStep {
    /// The projectile's end, if it ended this tick.
    pub impact: Option<Impact>,
    /// A ricochet or a penetration this tick.
    pub event: Option<ContactEvent>,
}

/// The response of the penetration and ricochet rules to one contact.
pub(super) enum Response {
    /// The ADR-8509 contact (bounce, rest or end).
    Plain,
    /// Glance off with this velocity.
    Ricochet([f32; 3]),
    /// Pass through: the exit center, the path inside, the velocity out.
    Penetrate {
        exit: [f32; 3],
        path: f32,
        vel: [f32; 3],
        speed: f32,
    },
}

/// The rules of the module docs for one contact: velocity `v` into a surface with normal `n`
/// (`vn = dot(v, n)`) at `hit.point`.
pub(super) fn respond(
    rules: &PenetrationParams,
    params: &ProjectileParams,
    armor: &Armor,
    hit: &Hit,
    v: [f32; 3],
    vn: f32,
    bounces: u16,
) -> Response {
    let speed = super::length(v);
    if !(vn < 0.0 && speed > 0.0) {
        return Response::Plain;
    }
    let n = hit.normal;
    let into = -vn;
    if rules.ricochet_angle_deg > 0.0 && armor.ricochet && bounces < rules.max_ricochets {
        let sin_max = math::sin(rules.ricochet_angle_deg * (core::f32::consts::PI / 180.0));
        if into <= speed * sin_max {
            let keep_t = 1.0 - rules.ricochet_friction;
            let push = vn * rules.ricochet_restitution;
            return Response::Ricochet([
                (v[0] - n[0] * vn) * keep_t - n[0] * push,
                (v[1] - n[1] * vn) * keep_t - n[1] * push,
                (v[2] - n[2] * vn) * keep_t - n[2] * push,
            ]);
        }
    }
    let cos = into / speed;
    let limit_sq = rules.ballistic_limit_sq(armor, cos);
    let speed_sq = speed * speed;
    if limit_sq.is_finite() && speed_sq > limit_sq {
        let out = math::sqrt(speed_sq - limit_sq);
        if out > params.stop_speed_m_s {
            let path = (armor.thickness_m + 2.0 * params.radius_m) / cos;
            let dir = [v[0] / speed, v[1] / speed, v[2] / speed];
            let p = hit.point;
            return Response::Penetrate {
                exit: [p[0] + dir[0] * path, p[1] + dir[1] * path, p[2] + dir[2] * path],
                path,
                vel: [dir[0] * out, dir[1] * out, dir[2] * out],
                speed: out,
            };
        }
    }
    Response::Plain
}

/// [`super::step`] with the penetration and ricochet rules of `rules` (see the module docs) against
/// `hits`. With [`PenetrationParams::NONE`] (or every surface solid and no ricochet angle) the state
/// and the impact are [`super::step`]'s bit for bit and there is never an event.
pub fn step_armored(
    params: &ProjectileParams,
    rules: &PenetrationParams,
    world: &WorldPhysics,
    wind: [f32; 3],
    state: &mut ProjectileState,
    dt: f32,
    hits: &mut impl ArmoredHits,
) -> ArmoredStep {
    let (impact, event) = super::step_inner(params, Some(rules), world, wind, state, dt, hits);
    ArmoredStep { impact, event }
}

#[cfg(test)]
mod tests;
