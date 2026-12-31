// SPDX-License-Identifier: MPL-2.0
//! Face-only convex-hull SAT contact solver ([`HullSatSolver`]) with swept translation checks,
//! vertical landing classification, repeated-hit restitution relief, and parameterized impact
//! damage for rams, foot contacts, terrain hits, and hard landings (ADR-15577).
//!
//! [`HullSatSolver`] implements [`ContactSolver`] over [`HullSatWorld`], [`HullSatParams`],
//! [`ContactRecord`], and [`HullSatStats`]. It drives [`step_contacts`] with built-in hooks for:
//!
//! - **Per-part convex hulls** resolved from a [`HullRegistry`] via [`HullSatMeta::hull_key`]
//!   (falling back to the collider's bounding sphere when a key is absent or unregistered).
//! - **Face-only SAT narrow phase** (`edge_axes = false` by default in [`HullSatParams`], or
//!   configurable via [`ContactParams::edge_axes`]) with separator and vertex-support caches.
//! - **Swept translation contacts** via [`swept_contact_with_face_slack`] so fast hulls cannot
//!   tunnel through thin obstacles within the step's correction budget.
//! - **Vertical landing classification** via [`planar_direction`], honoring per-body `aloft` and
//!   `slippery` flags and optional horizontal head-on deflection ([`HeadOnCone`]) for foot bodies.
//! - **Mass-shared positional push and velocity response** with separate [`PairMaterial`] tables
//!   for moving-vs-moving, moving-vs-fixed, and foot pairs, optional spawn-grace sharing
//!   ([`HullSatMeta::graced`]), and optional repeated-hit restitution relief ([`RecentRelief`]).
//! - **Impact damage** ([`ImpactDamageParams`]) scored from accumulated normal impulse via
//!   [`speed_change`] (for hulls/structures) and closing speed (for foot bodies), plus standalone
//!   evaluators and recording for terrain hits and hard landings.
//!
//! # Exact operation order
//!
//! Every calculation uses plain `f32` arithmetic in source order (no fused multiply-add, no
//! platform transcendentals; square roots use [`crate::linalg::sqrt`] and extrema use
//! [`crate::float`]).
//!
//! - **Repeated-hit relief (`RecentRelief::eval`):** for `age = (tick - last_tick) as f32 * dt`,
//!   returns `0.0` when `end_secs <= 0.0 || age >= end_secs`, `relief` when `age <= full_secs`,
//!   else `relief * (end_secs - age) / det_max(end_secs - full_secs, 1e-6)`.
//! - **Effective restitution (non-foot pair):** `r = det_max(relief_a, relief_b)`,
//!   `e_eff = 1.0 - (1.0 - mat.restitution) * (1.0 - r)`. Foot pairs use `foot.restitution`
//!   directly without relief rounding.
//! - **Linear damage curve:** when `speed.is_finite()` and `speed` clears `safe_speed`
//!   (`>=` if `safe_inclusive`, else `>`), computes `raw = (speed - safe_speed) * hp_per_m_s`,
//!   applies `.floor()` when `floor_result` is set, and returns the result if finite and `> 0.0`.
//! - **Quadratic damage curve:** when `speed.is_finite()` and `speed` clears `safe_speed`,
//!   computes `raw = speed * speed * nominal_mass * factor / divisor` left to right; if
//!   `floor_before_multiplier`, `d = raw.floor() * multiplier`, else
//!   `d = (raw * multiplier).floor()`; returns `d` if finite and `> 0.0`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::arena::EntityId;
use crate::collide::pair::PairContact;
use crate::collide::pool::{Geom, reference_point};
use crate::collide::response::hooks::{BodyLayers, ContactHooks, ContactPolicy, PairFilter, PairOutcome};
use crate::collide::response::record::{ContactImpact, ContactRecord};
use crate::collide::response::retention::{ContactCandidate, ContactRetention, HeldRestore};
use crate::collide::response::solver::{
    ContactQuery, ContactSolver, DirectionFlags, PairResponse, ResponseParams, ResponseRule, StepParams,
    planar_direction, speed_change,
};
use crate::collide::sat::PairMemo;
use crate::collide::shape::{ColliderShape, HullRegistry};
use crate::collide::step::{ContactScratch, ContactStatics, step_contacts};
use crate::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use crate::float::det_max;
use crate::geom::CollisionModel;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Vec3, sqrt};
use crate::motion::sweep::{SweepParams, Swept, swept_contact_with_face_slack};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Per-body metadata carried by [`HullSatBody`].
///
/// Serializes and hashes cleanly so [`CollideBody<HullSatMeta>`] implements both [`StateHash`] and
/// [`DetState`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HullSatMeta {
    /// Optional key into [`HullRegistry`] (ASCII case-insensitive) used when the body's shape is
    /// [`ColliderShape::Hull`].
    pub hull_key: Option<String>,
    /// Team identifier (`0` = neutral). Non-zero matching teams skip moving-vs-moving ram damage
    /// when [`ImpactDamageParams::friendly_fire_moving`] is `false`.
    pub team: u8,
    /// Body is airborne above its hover reach: vertical-normal contacts against moving bodies
    /// classify as vertical landings rather than horizontal pushes.
    pub aloft: bool,
    /// Contacts involving this body never classify as vertical landings.
    pub slippery: bool,
    /// Foot/character body: uses [`HullSatParams::foot`] response numbers, optional
    /// [`HeadOnCone`] deflection, and [`ImpactDamageParams::foot_contact`] on closing speed.
    pub foot: bool,
    /// Body suppresses its own share of positional push and velocity impulse while its inverse
    /// mass still counts in the pair's total; impulses across solver passes combine by maximum.
    pub graced: bool,
    /// Collision layers for [`PairFilter`].
    pub layers: BodyLayers,
    /// Age of the body in ticks for [`PairFilter::min_age_ticks`].
    pub age_ticks: u64,
}

impl Default for HullSatMeta {
    fn default() -> Self {
        Self {
            hull_key: None,
            team: 0,
            aloft: false,
            slippery: false,
            foot: false,
            graced: false,
            layers: BodyLayers::ALL,
            age_ticks: u64::MAX,
        }
    }
}

impl HullSatMeta {
    /// Metadata with a registered hull lookup key.
    #[must_use]
    pub fn with_hull_key(mut self, key: impl Into<String>) -> Self {
        self.hull_key = Some(key.into());
        self
    }

    /// Metadata with team identifier `team`.
    #[must_use]
    pub const fn with_team(mut self, team: u8) -> Self {
        self.team = team;
        self
    }

    /// Metadata with the airborne (`aloft`) flag set.
    #[must_use]
    pub const fn with_aloft(mut self, aloft: bool) -> Self {
        self.aloft = aloft;
        self
    }

    /// Metadata marked as a foot/character body (also sets `slippery = true`).
    #[must_use]
    pub const fn with_foot(mut self, foot: bool) -> Self {
        self.foot = foot;
        if foot {
            self.slippery = true;
        }
        self
    }

    /// Metadata with the contact-grace flag set.
    #[must_use]
    pub const fn with_graced(mut self, graced: bool) -> Self {
        self.graced = graced;
        self
    }

    /// Metadata with explicit collision layers.
    #[must_use]
    pub const fn with_layers(mut self, layers: BodyLayers) -> Self {
        self.layers = layers;
        self
    }

    /// Metadata with explicit spawn age in ticks.
    #[must_use]
    pub const fn with_age_ticks(mut self, age_ticks: u64) -> Self {
        self.age_ticks = age_ticks;
        self
    }
}

impl StateHash for HullSatMeta {
    fn hash_into(&self, mix: &mut Mix) {
        match &self.hull_key {
            Some(key) => {
                1u8.hash_into(mix);
                (key.len() as u64).hash_into(mix);
                for &b in key.as_bytes() {
                    b.hash_into(mix);
                }
            }
            None => 0u8.hash_into(mix),
        }
        self.team.hash_into(mix);
        self.aloft.hash_into(mix);
        self.slippery.hash_into(mix);
        self.foot.hash_into(mix);
        self.graced.hash_into(mix);
        self.layers.member.hash_into(mix);
        self.layers.collides.hash_into(mix);
        self.age_ticks.hash_into(mix);
    }
}

/// Body type processed by [`HullSatSolver`].
pub type HullSatBody = CollideBody<HullSatMeta>;

/// Restitution, friction, and tangential speed-keep triplet for one pair category.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairMaterial {
    /// Normal restitution coefficient `e`.
    pub restitution: f32,
    /// Coulomb friction coefficient (`f32::INFINITY` removes the Coulomb cap and relies on `keep`).
    pub friction: f32,
    /// Minimum fraction of relative tangential speed preserved (`0.0` allows full stop; `1.0`
    /// disables friction).
    pub keep: f32,
}

impl PairMaterial {
    /// Construct a [`PairMaterial`] triplet.
    #[must_use]
    pub const fn new(restitution: f32, friction: f32, keep: f32) -> Self {
        Self {
            restitution,
            friction,
            keep,
        }
    }
}

impl Default for PairMaterial {
    fn default() -> Self {
        Self {
            restitution: 0.0,
            friction: 0.5,
            keep: 0.0,
        }
    }
}

impl StateHash for PairMaterial {
    fn hash_into(&self, mix: &mut Mix) {
        self.restitution.hash_into(mix);
        self.friction.hash_into(mix);
        self.keep.hash_into(mix);
    }
}

impl DetState for PairMaterial {
    const STATE_TAG: [u8; 8] = *b"RGHSMAT1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.restitution);
        w.f32(self.friction);
        w.f32(self.keep);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            restitution: r.f32()?,
            friction: r.f32()?,
            keep: r.f32()?,
        })
    }
}

/// Repeated-hit restitution relief: temporarily reduces speed loss `(1 - e)` for a body that
/// recently experienced a hard contact (`closing > rest_speed`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RecentRelief {
    /// Seconds after a hard contact during which the full [`Self::relief`] applies.
    pub full_secs: f32,
    /// Seconds after a hard contact at which relief fades linearly to `0.0`. Values `<= 0.0`
    /// disable repeated-hit relief.
    pub end_secs: f32,
    /// Fraction of `(1 - e)` removed during the full window (`1.0` gives a perfectly elastic hit).
    pub relief: f32,
}

impl RecentRelief {
    /// Evaluate the relief fraction at elapsed time `age_secs` since the body's last hard contact.
    #[must_use]
    pub fn eval(&self, age_secs: f32) -> f32 {
        if self.end_secs <= 0.0 || age_secs >= self.end_secs {
            0.0
        } else if age_secs <= self.full_secs {
            self.relief
        } else {
            self.relief * (self.end_secs - age_secs) / det_max(self.end_secs - self.full_secs, 1e-6)
        }
    }
}

impl StateHash for RecentRelief {
    fn hash_into(&self, mix: &mut Mix) {
        self.full_secs.hash_into(mix);
        self.end_secs.hash_into(mix);
        self.relief.hash_into(mix);
    }
}

impl DetState for RecentRelief {
    const STATE_TAG: [u8; 8] = *b"RGHSRLF1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.full_secs);
        w.f32(self.end_secs);
        w.f32(self.relief);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            full_secs: r.f32()?,
            end_secs: r.f32()?,
            relief: r.f32()?,
        })
    }
}

/// Horizontal deflection cone applied to side contacts when a fast craft meets a foot body dead
/// ahead, pushing the foot body onto the cone edge so it slides off instead of riding the nose.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeadOnCone {
    /// Cosine of the cone half-angle (e.g. `0.939_692_6` for 20 degrees).
    pub cos_half_angle: f32,
    /// Sine of the cone half-angle (e.g. `0.342_020_1` for 20 degrees).
    pub sin_half_angle: f32,
    /// Minimum horizontal craft speed (m/s) required to engage deflection.
    pub min_speed: f32,
}

impl HeadOnCone {
    /// Twenty-degree half-angle cone active at craft horizontal speeds `>= 1.0` m/s.
    pub const TWENTY_DEG: Self = Self {
        cos_half_angle: 0.939_692_6,
        sin_half_angle: 0.342_020_1,
        min_speed: 1.0,
    };
}

impl StateHash for HeadOnCone {
    fn hash_into(&self, mix: &mut Mix) {
        self.cos_half_angle.hash_into(mix);
        self.sin_half_angle.hash_into(mix);
        self.min_speed.hash_into(mix);
    }
}

impl DetState for HeadOnCone {
    const STATE_TAG: [u8; 8] = *b"RGHSCNE1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.cos_half_angle);
        w.f32(self.sin_half_angle);
        w.f32(self.min_speed);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            cos_half_angle: r.f32()?,
            sin_half_angle: r.f32()?,
            min_speed: r.f32()?,
        })
    }
}

/// Parameterized damage curve mapping an impact speed (m/s) to hit points lost.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ImpactDamageCurve {
    /// Impact produces no damage.
    #[default]
    None,
    /// Linear slope above a threshold: `(speed - safe_speed) * hp_per_m_s`, optionally floored.
    Linear {
        /// Safe speed threshold in m/s.
        safe_speed: f32,
        /// Whether `speed == safe_speed` passes the gate (`>=` vs `>`).
        safe_inclusive: bool,
        /// Hit points lost per m/s above `safe_speed`.
        hp_per_m_s: f32,
        /// Floor the positive result before returning.
        floor_result: bool,
    },
    /// Quadratic kinetic-style curve: `floor(speed * speed * nominal_mass * factor / divisor)`
    /// scaled by `multiplier`.
    Quadratic {
        /// Safe speed threshold in m/s.
        safe_speed: f32,
        /// Whether `speed == safe_speed` passes the gate (`>=` vs `>`).
        safe_inclusive: bool,
        /// Nominal reference mass in kg.
        nominal_mass: f32,
        /// Dimensionless impact factor (e.g. moving vs static factor).
        factor: f32,
        /// Scaling divisor.
        divisor: f32,
        /// Multiplier applied after (or before) flooring.
        multiplier: f32,
        /// When `true`, computes `(speed * speed * nominal_mass * factor / divisor).floor() * multiplier`;
        /// when `false`, computes `(speed * speed * nominal_mass * factor / divisor * multiplier).floor()`.
        floor_before_multiplier: bool,
    },
}

impl ImpactDamageCurve {
    /// Evaluate the damage (hit points, `>= 0.0`) at `speed` m/s using the curve's own
    /// `nominal_mass` (for [`Self::Quadratic`]).
    #[must_use]
    pub fn eval(&self, speed: f32) -> f32 {
        match *self {
            Self::Quadratic { nominal_mass, .. } => self.eval_with_mass(speed, nominal_mass),
            Self::None | Self::Linear { .. } => self.eval_with_mass(speed, 0.0),
        }
    }

    /// Evaluate the damage (hit points, `>= 0.0`) at `speed` m/s substituting `mass` kg into
    /// [`Self::Quadratic`] (`speed * speed * mass * factor / divisor` left to right). For
    /// [`Self::None`] and [`Self::Linear`], `mass` is ignored.
    #[must_use]
    pub fn eval_with_mass(&self, speed: f32, mass: f32) -> f32 {
        if !speed.is_finite() {
            return 0.0;
        }
        match *self {
            Self::None => 0.0,
            Self::Linear {
                safe_speed,
                safe_inclusive,
                hp_per_m_s,
                floor_result,
            } => {
                let passes = if safe_inclusive {
                    speed >= safe_speed
                } else {
                    speed > safe_speed
                };
                if !passes {
                    return 0.0;
                }
                let raw = (speed - safe_speed) * hp_per_m_s;
                let dmg = if floor_result { raw.floor() } else { raw };
                if dmg.is_finite() && dmg > 0.0 { dmg } else { 0.0 }
            }
            Self::Quadratic {
                safe_speed,
                safe_inclusive,
                nominal_mass: _,
                factor,
                divisor,
                multiplier,
                floor_before_multiplier,
            } => {
                if !mass.is_finite() {
                    return 0.0;
                }
                let passes = if safe_inclusive {
                    speed >= safe_speed
                } else {
                    speed > safe_speed
                };
                if !passes {
                    return 0.0;
                }
                let raw = speed * speed * mass * factor / divisor;
                let dmg = if floor_before_multiplier {
                    raw.floor() * multiplier
                } else {
                    (raw * multiplier).floor()
                };
                if dmg.is_finite() && dmg > 0.0 { dmg } else { 0.0 }
            }
        }
    }

    /// Return a copy of this curve with `nominal_mass` updated on [`Self::Quadratic`] (leaves
    /// [`Self::None`] and [`Self::Linear`] unchanged).
    #[must_use]
    pub const fn with_nominal_mass(self, nominal_mass: f32) -> Self {
        match self {
            Self::Quadratic {
                safe_speed,
                safe_inclusive,
                nominal_mass: _,
                factor,
                divisor,
                multiplier,
                floor_before_multiplier,
            } => Self::Quadratic {
                safe_speed,
                safe_inclusive,
                nominal_mass,
                factor,
                divisor,
                multiplier,
                floor_before_multiplier,
            },
            other => other,
        }
    }
}

impl StateHash for ImpactDamageCurve {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::None => 0u8.hash_into(mix),
            Self::Linear {
                safe_speed,
                safe_inclusive,
                hp_per_m_s,
                floor_result,
            } => {
                1u8.hash_into(mix);
                safe_speed.hash_into(mix);
                safe_inclusive.hash_into(mix);
                hp_per_m_s.hash_into(mix);
                floor_result.hash_into(mix);
            }
            Self::Quadratic {
                safe_speed,
                safe_inclusive,
                nominal_mass,
                factor,
                divisor,
                multiplier,
                floor_before_multiplier,
            } => {
                2u8.hash_into(mix);
                safe_speed.hash_into(mix);
                safe_inclusive.hash_into(mix);
                nominal_mass.hash_into(mix);
                factor.hash_into(mix);
                divisor.hash_into(mix);
                multiplier.hash_into(mix);
                floor_before_multiplier.hash_into(mix);
            }
        }
    }
}

impl DetState for ImpactDamageCurve {
    const STATE_TAG: [u8; 8] = *b"RGHSCRV1";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::None => w.u8(0),
            Self::Linear {
                safe_speed,
                safe_inclusive,
                hp_per_m_s,
                floor_result,
            } => {
                w.u8(1);
                w.f32(safe_speed);
                w.bool(safe_inclusive);
                w.f32(hp_per_m_s);
                w.bool(floor_result);
            }
            Self::Quadratic {
                safe_speed,
                safe_inclusive,
                nominal_mass,
                factor,
                divisor,
                multiplier,
                floor_before_multiplier,
            } => {
                w.u8(2);
                w.f32(safe_speed);
                w.bool(safe_inclusive);
                w.f32(nominal_mass);
                w.f32(factor);
                w.f32(divisor);
                w.f32(multiplier);
                w.bool(floor_before_multiplier);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::None),
            1 => Ok(Self::Linear {
                safe_speed: r.f32()?,
                safe_inclusive: r.bool()?,
                hp_per_m_s: r.f32()?,
                floor_result: r.bool()?,
            }),
            2 => Ok(Self::Quadratic {
                safe_speed: r.f32()?,
                safe_inclusive: r.bool()?,
                nominal_mass: r.f32()?,
                factor: r.f32()?,
                divisor: r.f32()?,
                multiplier: r.f32()?,
                floor_before_multiplier: r.bool()?,
            }),
            _ => Err(DetStateError::bad_value("unknown impact damage curve tag")),
        }
    }
}

/// Which mass (kg) feeds [`ImpactDamageCurve::Quadratic`] during contact and ground-impact scoring.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ImpactDamageMass {
    /// Use each curve's own [`ImpactDamageCurve::Quadratic`] `nominal_mass` (`1500.0` kg in
    /// [`ImpactDamageParams::hover_quadratic`]).
    #[default]
    Nominal,
    /// Override every quadratic curve's reference mass with this fixed value (kg).
    Fixed(f32),
    /// Use the struck body's own mass (falling back to [`ResponseParams::fixed_body_mass`] for
    /// non-moving bodies, or the curve's `nominal_mass` when no body mass is supplied).
    SelfMass,
    /// Use the striking (other) body's mass on moving-vs-moving or foot contacts, or the body's
    /// own mass on static or ground contacts (falling back to [`ResponseParams::fixed_body_mass`]
    /// or the curve's `nominal_mass` when unavailable).
    Striker,
}

impl StateHash for ImpactDamageMass {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Nominal => 0u8.hash_into(mix),
            Self::Fixed(mass) => {
                1u8.hash_into(mix);
                mass.hash_into(mix);
            }
            Self::SelfMass => 2u8.hash_into(mix),
            Self::Striker => 3u8.hash_into(mix),
        }
    }
}

impl DetState for ImpactDamageMass {
    const STATE_TAG: [u8; 8] = *b"RGHSMSRL";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Nominal => w.u8(0),
            Self::Fixed(mass) => {
                w.u8(1);
                w.f32(mass);
            }
            Self::SelfMass => w.u8(2),
            Self::Striker => w.u8(3),
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Nominal),
            1 => Ok(Self::Fixed(r.f32()?)),
            2 => Ok(Self::SelfMass),
            3 => Ok(Self::Striker),
            _ => Err(DetStateError::bad_value("unknown impact damage mass source tag")),
        }
    }
}

/// Complete impact-damage configuration covering ram contacts, foot contacts, terrain hits, and
/// hard landings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImpactDamageParams {
    /// Damage curve for a non-foot body striking a moving body (evaluated on [`speed_change`]).
    pub moving_contact: ImpactDamageCurve,
    /// Damage curve for a non-foot body striking a fixed/static body (evaluated on [`speed_change`]).
    pub static_contact: ImpactDamageCurve,
    /// Damage curve for a foot body struck by another body (evaluated on closing speed).
    pub foot_contact: ImpactDamageCurve,
    /// Damage curve for terrain wall/cliff impacts.
    pub terrain_hit: ImpactDamageCurve,
    /// Damage curve for vertical hard landings.
    pub hard_landing: ImpactDamageCurve,
    /// When `false`, hover fall landings still update [`ImpactStats::max_landing_speed`] but deal
    /// zero damage.
    pub hover_landing_damage: bool,
    /// Whether two moving non-foot bodies on the same non-zero team damage each other.
    pub friendly_fire_moving: bool,
    /// Whether downward velocity removed by [`ContactStatics::floor_after_motion`] inside
    /// [`HullSatSolver::solve`] is scored automatically as a hard landing.
    pub score_floor_clamp: bool,
    /// Which mass feeds [`ImpactDamageCurve::Quadratic`] evaluations
    /// ([`ImpactDamageMass::Nominal`] by default).
    pub mass_source: ImpactDamageMass,
}

impl Default for ImpactDamageParams {
    /// Regia's neutral impact-damage defaults: conservative linear curves above 20 m/s for
    /// contacts and terrain hits, hover landing damage disabled, and no same-team moving ram
    /// damage.
    fn default() -> Self {
        Self {
            moving_contact: ImpactDamageCurve::Linear {
                safe_speed: 20.0,
                safe_inclusive: false,
                hp_per_m_s: 2.0,
                floor_result: true,
            },
            static_contact: ImpactDamageCurve::Linear {
                safe_speed: 20.0,
                safe_inclusive: false,
                hp_per_m_s: 3.0,
                floor_result: true,
            },
            foot_contact: ImpactDamageCurve::Linear {
                safe_speed: 5.0,
                safe_inclusive: false,
                hp_per_m_s: 10.0,
                floor_result: true,
            },
            terrain_hit: ImpactDamageCurve::Linear {
                safe_speed: 20.0,
                safe_inclusive: false,
                hp_per_m_s: 10.0,
                floor_result: true,
            },
            hard_landing: ImpactDamageCurve::Linear {
                safe_speed: 30.0,
                safe_inclusive: false,
                hp_per_m_s: 10.0,
                floor_result: true,
            },
            hover_landing_damage: false,
            friendly_fire_moving: false,
            score_floor_clamp: false,
            mass_source: ImpactDamageMass::Nominal,
        }
    }
}

impl ImpactDamageParams {
    /// Default nominal reference mass (kg) used by [`Self::hover_quadratic`].
    pub const DEFAULT_QUADRATIC_MASS: f32 = 1500.0;

    /// Quadratic ram, static-impact, foot, terrain, and hard-landing curves using
    /// [`Self::DEFAULT_QUADRATIC_MASS`] (`1500.0` kg):
    /// - moving contact: `floor(v² · m · 0.25 / 10000)` for `v > 0`
    /// - static / terrain / landing: `floor(v² · m · 0.375 / 10000)` for `v >= 5`
    /// - foot contact: `floor(v² · m · 0.25 / 10000) * 10` for `v > 1`
    /// - `hover_landing_damage = false`, `friendly_fire_moving = false`, `score_floor_clamp = false`
    #[must_use]
    pub const fn hover_quadratic() -> Self {
        Self::hover_quadratic_with_mass(Self::DEFAULT_QUADRATIC_MASS)
    }

    /// Quadratic ram, static-impact, foot, terrain, and hard-landing curves with a caller-supplied
    /// `nominal_mass` (kg). Passing [`Self::DEFAULT_QUADRATIC_MASS`] (`1500.0`) reproduces
    /// [`Self::hover_quadratic`] bit for bit.
    #[must_use]
    pub const fn hover_quadratic_with_mass(nominal_mass: f32) -> Self {
        let ground = ImpactDamageCurve::Quadratic {
            safe_speed: 5.0,
            safe_inclusive: true,
            nominal_mass,
            factor: 0.375,
            divisor: 10_000.0,
            multiplier: 1.0,
            floor_before_multiplier: true,
        };
        Self {
            moving_contact: ImpactDamageCurve::Quadratic {
                safe_speed: 0.0,
                safe_inclusive: false,
                nominal_mass,
                factor: 0.25,
                divisor: 10_000.0,
                multiplier: 1.0,
                floor_before_multiplier: true,
            },
            static_contact: ground,
            foot_contact: ImpactDamageCurve::Quadratic {
                safe_speed: 1.0,
                safe_inclusive: false,
                nominal_mass,
                factor: 0.25,
                divisor: 10_000.0,
                multiplier: 10.0,
                floor_before_multiplier: true,
            },
            terrain_hit: ground,
            hard_landing: ground,
            hover_landing_damage: false,
            friendly_fire_moving: false,
            score_floor_clamp: false,
            mass_source: ImpactDamageMass::Nominal,
        }
    }

    /// Return a copy with `nominal_mass` updated on every quadratic curve in this configuration.
    #[must_use]
    pub const fn with_nominal_mass(mut self, nominal_mass: f32) -> Self {
        self.moving_contact = self.moving_contact.with_nominal_mass(nominal_mass);
        self.static_contact = self.static_contact.with_nominal_mass(nominal_mass);
        self.foot_contact = self.foot_contact.with_nominal_mass(nominal_mass);
        self.terrain_hit = self.terrain_hit.with_nominal_mass(nominal_mass);
        self.hard_landing = self.hard_landing.with_nominal_mass(nominal_mass);
        self
    }

    /// Return a copy with [`Self::mass_source`] set to `mass_source`.
    #[must_use]
    pub const fn with_mass_source(mut self, mass_source: ImpactDamageMass) -> Self {
        self.mass_source = mass_source;
        self
    }

    /// Linear threshold curves: contacts above 25 m/s at 3 HP/(m/s), terrain hits above 20 m/s at
    /// 20 HP/(m/s), and hard landings above 30 m/s at 20 HP/(m/s).
    #[must_use]
    pub const fn linear_thresholds() -> Self {
        let contact = ImpactDamageCurve::Linear {
            safe_speed: 25.0,
            safe_inclusive: false,
            hp_per_m_s: 3.0,
            floor_result: false,
        };
        Self {
            moving_contact: contact,
            static_contact: contact,
            foot_contact: ImpactDamageCurve::None,
            terrain_hit: ImpactDamageCurve::Linear {
                safe_speed: 20.0,
                safe_inclusive: false,
                hp_per_m_s: 20.0,
                floor_result: false,
            },
            hard_landing: ImpactDamageCurve::Linear {
                safe_speed: 30.0,
                safe_inclusive: false,
                hp_per_m_s: 20.0,
                floor_result: false,
            },
            hover_landing_damage: false,
            friendly_fire_moving: false,
            score_floor_clamp: false,
            mass_source: ImpactDamageMass::Nominal,
        }
    }

    fn eval_curve(&self, curve: &ImpactDamageCurve, speed: f32, body_mass: Option<f32>) -> f32 {
        match self.mass_source {
            ImpactDamageMass::Nominal => curve.eval(speed),
            ImpactDamageMass::Fixed(m) => curve.eval_with_mass(speed, m),
            ImpactDamageMass::SelfMass | ImpactDamageMass::Striker => match body_mass {
                Some(m) => curve.eval_with_mass(speed, m),
                None => curve.eval(speed),
            },
        }
    }

    /// Damage for a non-foot body striking a moving body at speed change `speed` (m/s).
    #[must_use]
    pub fn eval_moving_contact(&self, speed: f32) -> f32 {
        self.eval_curve(&self.moving_contact, speed, None)
    }

    /// Damage for a non-foot body (`self_mass` kg) striking a moving body (`other_mass` kg) at
    /// speed change `speed` (m/s), selecting mass per [`Self::mass_source`].
    #[must_use]
    pub fn eval_moving_contact_with_mass(&self, speed: f32, self_mass: f32, other_mass: f32) -> f32 {
        let m = match self.mass_source {
            ImpactDamageMass::Striker => Some(other_mass),
            ImpactDamageMass::SelfMass => Some(self_mass),
            ImpactDamageMass::Nominal | ImpactDamageMass::Fixed(_) => None,
        };
        self.eval_curve(&self.moving_contact, speed, m)
    }

    /// Damage for a non-foot body striking a static/fixed obstacle at speed change `speed` (m/s).
    #[must_use]
    pub fn eval_static_contact(&self, speed: f32) -> f32 {
        self.eval_curve(&self.static_contact, speed, None)
    }

    /// Damage for a non-foot body (`self_mass` kg) striking a static/fixed obstacle at speed change
    /// `speed` (m/s), selecting mass per [`Self::mass_source`].
    #[must_use]
    pub fn eval_static_contact_with_mass(&self, speed: f32, self_mass: f32) -> f32 {
        self.eval_curve(&self.static_contact, speed, Some(self_mass))
    }

    /// Damage for a foot body struck at closing speed `closing_speed` (m/s).
    #[must_use]
    pub fn eval_foot_contact(&self, closing_speed: f32) -> f32 {
        self.eval_curve(&self.foot_contact, closing_speed, None)
    }

    /// Damage for a foot body (`self_mass` kg) struck by another body (`other_mass` kg) at closing
    /// speed `closing_speed` (m/s), selecting mass per [`Self::mass_source`].
    #[must_use]
    pub fn eval_foot_contact_with_mass(&self, closing_speed: f32, self_mass: f32, other_mass: f32) -> f32 {
        let m = match self.mass_source {
            ImpactDamageMass::Striker => Some(other_mass),
            ImpactDamageMass::SelfMass => Some(self_mass),
            ImpactDamageMass::Nominal | ImpactDamageMass::Fixed(_) => None,
        };
        self.eval_curve(&self.foot_contact, closing_speed, m)
    }

    /// Damage for a terrain wall/cliff hit at `speed` (m/s). Impacts at or below
    /// `min_unhurt_speed` (such as a craft's own jump landing speed) score `0.0`.
    #[must_use]
    pub fn eval_terrain_hit(&self, speed: f32, min_unhurt_speed: f32) -> f32 {
        if !speed.is_finite() || (min_unhurt_speed.is_finite() && speed <= min_unhurt_speed) {
            return 0.0;
        }
        self.eval_curve(&self.terrain_hit, speed, None)
    }

    /// Damage for a terrain wall/cliff hit for a body of `body_mass` kg at `speed` (m/s).
    #[must_use]
    pub fn eval_terrain_hit_with_mass(&self, speed: f32, min_unhurt_speed: f32, body_mass: f32) -> f32 {
        if !speed.is_finite() || (min_unhurt_speed.is_finite() && speed <= min_unhurt_speed) {
            return 0.0;
        }
        self.eval_curve(&self.terrain_hit, speed, Some(body_mass))
    }

    /// Damage for a vertical hard landing at `speed` (m/s). Returns `0.0` when
    /// [`Self::hover_landing_damage`] is `false` or `speed <= min_unhurt_speed`.
    #[must_use]
    pub fn eval_hard_landing(&self, speed: f32, min_unhurt_speed: f32) -> f32 {
        if !self.hover_landing_damage
            || !speed.is_finite()
            || (min_unhurt_speed.is_finite() && speed <= min_unhurt_speed)
        {
            return 0.0;
        }
        self.eval_curve(&self.hard_landing, speed, None)
    }

    /// Damage for a vertical hard landing for a body of `body_mass` kg at `speed` (m/s).
    #[must_use]
    pub fn eval_hard_landing_with_mass(&self, speed: f32, min_unhurt_speed: f32, body_mass: f32) -> f32 {
        if !self.hover_landing_damage
            || !speed.is_finite()
            || (min_unhurt_speed.is_finite() && speed <= min_unhurt_speed)
        {
            return 0.0;
        }
        self.eval_curve(&self.hard_landing, speed, Some(body_mass))
    }

    /// Decode a version 1 [`ImpactDamageParams`] snapshot body (pre-[`ImpactDamageMass`]).
    pub fn load_v1(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            moving_contact: ImpactDamageCurve::load(r)?,
            static_contact: ImpactDamageCurve::load(r)?,
            foot_contact: ImpactDamageCurve::load(r)?,
            terrain_hit: ImpactDamageCurve::load(r)?,
            hard_landing: ImpactDamageCurve::load(r)?,
            hover_landing_damage: r.bool()?,
            friendly_fire_moving: r.bool()?,
            score_floor_clamp: r.bool()?,
            mass_source: ImpactDamageMass::Nominal,
        })
    }

    /// Migrate a framed version 1 [`ImpactDamageParams`] snapshot (`RGHSDMG1` v1) to version 2,
    /// defaulting [`Self::mass_source`] to [`ImpactDamageMass::Nominal`].
    pub fn migrate_v1_to_v2(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
        let (tick, mut r) = crate::state::open_frame(
            bytes,
            crate::state::DetReadLimits::DEFAULT,
            crate::state::SnapshotKind::State,
            Self::STATE_TAG,
            1,
        )?;
        let params = Self::load_v1(&mut r)?;
        r.finish()?;
        crate::state::snapshot(&params, tick)
    }
}

impl StateHash for ImpactDamageParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.moving_contact.hash_into(mix);
        self.static_contact.hash_into(mix);
        self.foot_contact.hash_into(mix);
        self.terrain_hit.hash_into(mix);
        self.hard_landing.hash_into(mix);
        self.hover_landing_damage.hash_into(mix);
        self.friendly_fire_moving.hash_into(mix);
        self.score_floor_clamp.hash_into(mix);
        if self.mass_source != ImpactDamageMass::Nominal {
            u64::from_le_bytes(*b"RGHSMSRL").hash_into(mix);
            self.mass_source.hash_into(mix);
        }
    }
}

impl DetState for ImpactDamageParams {
    const STATE_TAG: [u8; 8] = *b"RGHSDMG1";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.moving_contact.save(w);
        self.static_contact.save(w);
        self.foot_contact.save(w);
        self.terrain_hit.save(w);
        self.hard_landing.save(w);
        w.bool(self.hover_landing_damage);
        w.bool(self.friendly_fire_moving);
        w.bool(self.score_floor_clamp);
        self.mass_source.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mut params = Self::load_v1(r)?;
        params.mass_source = ImpactDamageMass::load(r)?;
        Ok(params)
    }
}

/// Kind of ground impact scored via [`HullSatSolver::record_ground_impact`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroundImpactKind {
    /// Uphill terrain wall or cliff impact.
    TerrainHit,
    /// Vertical fall caught by hover engines or ground landing.
    HardLanding,
}

/// Kind of impact that caused a [`HullSatDamage`] entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImpactDamageKind {
    /// Object-to-object contact (hull ram, building hit, or foot strike).
    Ram,
    /// Terrain wall or cliff hit.
    TerrainHit,
    /// Hard vertical landing.
    HardLanding,
}

/// Accumulated impact damage scored on one body during a step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullSatDamage {
    /// Entity that took damage.
    pub body: EntityId,
    /// Index of the body in the solve slice, or `None` for out-of-band ground impacts.
    pub body_index: Option<usize>,
    /// Hit points lost (`> 0.0`).
    pub damage: f32,
    /// Peak impact speed (m/s) contributing to this entry.
    pub max_speed: f32,
    /// Category of impact.
    pub kind: ImpactDamageKind,
}

/// Per-step impact counters (derived per step, never hashed or snapshotted).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ImpactStats {
    /// Bodies damaged by hard landings.
    pub landings: usize,
    /// Fastest landing speed observed in m/s (recorded even when hover landing damage is off).
    pub max_landing_speed: f32,
    /// Bodies damaged by terrain hits.
    pub terrain_hits: usize,
    /// Fastest terrain hit speed observed in m/s.
    pub max_terrain_speed: f32,
    /// Bodies damaged by object contacts.
    pub rams: usize,
    /// Largest speed change observed across non-foot contacts in m/s.
    pub max_ram_speed: f32,
    /// Total hit points of impact damage scored across all categories this step.
    pub damage: f32,
}

/// Combined collision and impact diagnostics returned by [`HullSatSolver::solve`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HullSatStats {
    /// Broad-phase, narrow-phase, and geometry reuse counters.
    pub collision: CollisionStats,
    /// Impact-damage counters (rams, terrain hits, hard landings).
    pub impacts: ImpactStats,
}

/// Persistent settings of [`HullSatSolver`].
///
/// [`Default`] provides Regia's neutral engine tuning (8 m grid, face-only SAT, 4 solver passes,
/// 1 m max push, energy-safe velocity rule, neutral sweep and linear damage defaults). Named
/// constructors provide complete parameter packs for hover-hull SAT presets with 16 m grid,
/// 2 m max push, restitution 0.2, friction 0.3, vertical landing, and quadratic impact damage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullSatParams {
    /// Geometry and solver step parameters ([`ContactParams`] and [`ResponseParams`]).
    pub step: StepParams,
    /// Response material for moving-vs-moving non-foot pairs.
    pub moving: PairMaterial,
    /// Response material for moving-vs-fixed non-foot pairs.
    pub fixed: PairMaterial,
    /// Response material for pairs involving a foot body.
    pub foot: PairMaterial,
    /// Closing speed threshold (m/s) for foot pairs.
    pub foot_rest_speed: f32,
    /// Repeated-hit restitution relief settings.
    pub relief: RecentRelief,
    /// Translation sweep settings.
    pub sweep: SweepParams,
    /// Whether translation sweeps run before the discrete solver passes.
    pub sweep_enabled: bool,
    /// Optional head-on deflection cone for foot-vs-craft contacts.
    pub head_on_cone: Option<HeadOnCone>,
    /// Impact damage curves and rules for rams, foot hits, terrain hits, and hard landings.
    pub impact_damage: ImpactDamageParams,
    /// Fixed simulation tick length in seconds (used to convert contact-memory age to seconds).
    pub dt: f32,
}

impl Default for HullSatParams {
    fn default() -> Self {
        let mut step = StepParams::default();
        step.contact.edge_axes = false;
        step.response.solver_passes = 4;
        Self {
            step,
            moving: PairMaterial::new(0.0, 0.5, 0.0),
            fixed: PairMaterial::new(0.0, 0.5, 0.0),
            foot: PairMaterial::new(0.0, 0.5, 0.0),
            foot_rest_speed: step.response.rest_speed,
            relief: RecentRelief::default(),
            sweep: SweepParams::REGIA,
            sweep_enabled: true,
            head_on_cone: None,
            impact_damage: ImpactDamageParams::default(),
            dt: 1.0 / 60.0,
        }
    }
}

impl HullSatParams {
    /// Face-only hover-hull SAT preset: 16 m grid, no edge-edge axes, 4 passes, mass-shared push,
    /// `max_push = 2.0` m, `slop = 0.01` m, `vertical_normal = 0.7`, `min_horizontal = 0.25`,
    /// `restitution = 0.2`, `friction = 0.3`, `rest_speed = 1.0` m/s, `fixed_body_mass = 1500.0`
    /// kg, `collided_speed2 = 25.0`, `sphere_face_slack = 1e-4`, translation sweeps enabled
    /// (`face_slack = 1e-5`, `min_travel2 = 1e-10`), 20-degree foot head-on cone, and quadratic
    /// ram/terrain/landing impact damage.
    #[must_use]
    pub fn hover_legacy() -> Self {
        let contact = ContactParams {
            cell: 16.0,
            separator_cache: true,
            edge_axes: false,
            up: Vec3::Y,
            collided_speed2: 25.0,
            limits: ContactLimits {
                max_body_cells: 4096,
                max_grid_cells: 1 << 20,
                max_candidate_pairs: 1 << 20,
                max_separators: 16,
                max_support_pairs: 64,
            },
            sphere_face_slack: 1e-4,
        };
        let response = ResponseParams {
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
            filter: PairFilter::default(),
        };
        let mat = PairMaterial::new(0.2, 0.3, 0.0);
        Self {
            step: StepParams { contact, response },
            moving: mat,
            fixed: mat,
            foot: mat,
            foot_rest_speed: 1.0,
            relief: RecentRelief::default(),
            sweep: SweepParams {
                face_slack: 1e-5,
                min_travel2: 1e-10,
            },
            sweep_enabled: true,
            head_on_cone: Some(HeadOnCone::TWENTY_DEG),
            impact_damage: ImpactDamageParams::hover_quadratic(),
            dt: 1.0 / 60.0,
        }
    }

    /// Capture-tuned hover-hull SAT preset: identical geometry, sweep, and damage rules to
    /// [`Self::hover_legacy`], with inelastic fixed contacts (`restitution = 0.0, friction = 0.1`),
    /// half-elastic moving-moving contacts (`restitution = 0.5, friction = inf, keep = 0.5`), and
    /// foot contacts kept at `(0.2, 0.3, 0.0)`.
    #[must_use]
    pub fn hover_capture() -> Self {
        Self {
            moving: PairMaterial::new(0.5, f32::INFINITY, 0.5),
            fixed: PairMaterial::new(0.0, 0.1, 0.0),
            relief: RecentRelief {
                full_secs: 0.1,
                end_secs: 0.0,
                relief: 1.0,
            },
            ..Self::hover_legacy()
        }
    }

    /// Observed hover-hull SAT preset: fixed restitution `0.25` with repeated-hit relief
    /// (`full_secs = 0.1`, `end_secs = 0.5`, `relief = 1.0`).
    #[must_use]
    pub fn hover_observed() -> Self {
        Self {
            moving: PairMaterial::new(0.5, f32::INFINITY, 0.5),
            fixed: PairMaterial::new(0.25, 0.1, 0.0),
            relief: RecentRelief {
                full_secs: 0.1,
                end_secs: 0.5,
                relief: 1.0,
            },
            ..Self::hover_legacy()
        }
    }
}

impl StateHash for HullSatParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.step.hash_into(mix);
        self.moving.hash_into(mix);
        self.fixed.hash_into(mix);
        self.foot.hash_into(mix);
        self.foot_rest_speed.hash_into(mix);
        self.relief.hash_into(mix);
        self.sweep.hash_into(mix);
        self.sweep_enabled.hash_into(mix);
        match self.head_on_cone {
            Some(cone) => {
                1u8.hash_into(mix);
                cone.hash_into(mix);
            }
            None => 0u8.hash_into(mix),
        }
        self.impact_damage.hash_into(mix);
        self.dt.hash_into(mix);
    }
}

impl HullSatParams {
    /// Decode a version 1 [`HullSatParams`] snapshot body (pre-[`ImpactDamageMass`]).
    pub fn load_v1(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let step = StepParams::load(r)?;
        let moving = PairMaterial::load(r)?;
        let fixed = PairMaterial::load(r)?;
        let foot = PairMaterial::load(r)?;
        let foot_rest_speed = r.f32()?;
        let relief = RecentRelief::load(r)?;
        let sweep = SweepParams::load(r)?;
        let sweep_enabled = r.bool()?;
        let head_on_cone = if r.bool()? {
            Some(HeadOnCone::load(r)?)
        } else {
            None
        };
        let impact_damage = ImpactDamageParams::load_v1(r)?;
        let dt = r.f32()?;
        Ok(Self {
            step,
            moving,
            fixed,
            foot,
            foot_rest_speed,
            relief,
            sweep,
            sweep_enabled,
            head_on_cone,
            impact_damage,
            dt,
        })
    }

    /// Migrate a framed version 1 [`HullSatParams`] snapshot (`RGHSTPRM` v1) to version 2,
    /// defaulting `impact_damage.mass_source` to [`ImpactDamageMass::Nominal`].
    pub fn migrate_v1_to_v2(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
        let (tick, mut r) = crate::state::open_frame(
            bytes,
            crate::state::DetReadLimits::DEFAULT,
            crate::state::SnapshotKind::State,
            Self::STATE_TAG,
            1,
        )?;
        let params = Self::load_v1(&mut r)?;
        r.finish()?;
        crate::state::snapshot(&params, tick)
    }
}

impl DetState for HullSatParams {
    const STATE_TAG: [u8; 8] = *b"RGHSTPRM";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        self.step.save(w);
        self.moving.save(w);
        self.fixed.save(w);
        self.foot.save(w);
        w.f32(self.foot_rest_speed);
        self.relief.save(w);
        self.sweep.save(w);
        w.bool(self.sweep_enabled);
        match self.head_on_cone {
            Some(cone) => {
                w.bool(true);
                cone.save(w);
            }
            None => w.bool(false),
        }
        self.impact_damage.save(w);
        w.f32(self.dt);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let step = StepParams::load(r)?;
        let moving = PairMaterial::load(r)?;
        let fixed = PairMaterial::load(r)?;
        let foot = PairMaterial::load(r)?;
        let foot_rest_speed = r.f32()?;
        let relief = RecentRelief::load(r)?;
        let sweep = SweepParams::load(r)?;
        let sweep_enabled = r.bool()?;
        let head_on_cone = if r.bool()? {
            Some(HeadOnCone::load(r)?)
        } else {
            None
        };
        let impact_damage = ImpactDamageParams::load(r)?;
        let dt = r.f32()?;
        Ok(Self {
            step,
            moving,
            fixed,
            foot,
            foot_rest_speed,
            relief,
            sweep,
            sweep_enabled,
            head_on_cone,
            impact_damage,
            dt,
        })
    }
}

/// Optional game rules for [`HullSatWorld`]: per-pair exemption (e.g. tow/cargo pairs or ejecting
/// pilots) and contact retention.
///
/// A closure over two bodies is a [`Self::allow_pair`] rule with every other method at its default,
/// which keeps every contact.
pub trait HullSatAllow {
    /// Return `false` to skip resolving `(a, b)` this step.
    fn allow_pair(&mut self, a: &HullSatBody, b: &HullSatBody) -> bool;

    /// [`ContactHooks::retention`] of the solve.
    ///
    /// A dropped contact changes no velocity. It still scores impact damage from its
    /// [`ContactCandidate::impulse`] and [`ContactCandidate::closing`], is listed in
    /// [`HullSatSolver::dropped`], and leaves no hard-contact timestamp for [`RecentRelief`].
    fn retention(&self) -> ContactRetention {
        ContactRetention::All
    }

    /// [`ContactHooks::single_contact`] of the solve.
    fn single_contact(&self, body: &HullSatBody) -> bool {
        let _ = body;
        false
    }

    /// [`ContactHooks::retention_key`] of the solve.
    fn retention_key(&self, a: &HullSatBody, b: &HullSatBody, pair: (usize, usize)) -> [u64; 3] {
        let _ = (a, b);
        [pair.0 as u64, pair.1 as u64, 0]
    }

    /// [`ContactHooks::wants_candidates`] of the solve.
    fn wants_candidates(&self) -> bool {
        false
    }

    /// [`ContactHooks::select_contacts`] of the solve.
    fn select_contacts(&mut self, bodies: &[HullSatBody], candidates: &mut [ContactCandidate]) {
        let _ = (bodies, candidates);
    }

    /// [`ContactHooks::custom_response_shared`] of the solve, for a pair whose
    /// [`PairResponse::custom`] flag [`Self::select_contacts`] set. The default changes no velocity.
    fn custom_response_shared(
        &mut self,
        a: &mut HullSatBody,
        b: &mut HullSatBody,
        contact: PairContact,
        closing: f32,
        share: [bool; 2],
    ) -> (f32, f32) {
        let _ = (a, b, contact, share);
        (0.0, det_max(closing, 0.0))
    }

    /// [`ContactHooks::restore_held`] of the solve.
    fn restore_held(&mut self, index: usize, body: &HullSatBody, swept: bool) -> Option<HeldRestore> {
        let _ = (index, body, swept);
        None
    }
}

impl<F: FnMut(&HullSatBody, &HullSatBody) -> bool> HullSatAllow for F {
    fn allow_pair(&mut self, a: &HullSatBody, b: &HullSatBody) -> bool {
        self(a, b)
    }
}

/// Borrowed world passed to [`HullSatSolver::solve`].
///
/// Pass active bodies in ascending [`EntityId`] / slot order for deterministic tie-break salt
/// parity (`salt = ia + ib`).
pub struct HullSatWorld<'w> {
    /// Bodies resolved in place.
    pub bodies: &'w mut [HullSatBody],
    /// Registry of per-part convex [`CollisionModel`]s keyed by [`HullSatMeta::hull_key`].
    pub hulls: &'w HullRegistry,
    /// Horizontal world bounds and floor clamp.
    pub statics: &'w dyn ContactStatics,
    /// Current simulation tick, used for repeated-hit relief age and memory pruning.
    pub tick: u64,
    /// Optional custom pair exemption callback run after [`PairFilter`].
    pub allow: Option<&'w mut dyn HullSatAllow>,
}

/// Horizontal deflection for a foot body directly in front of a moving craft.
fn off_the_path(a: &HullSatBody, b: &HullSatBody, dir: Vec3, cone: HeadOnCone) -> Vec3 {
    let (d, u) = match (a.user.foot, b.user.foot) {
        (false, true) => (dir, a.velocity),
        (true, false) => (dir.scale(-1.0), b.velocity),
        _ => return dir,
    };
    let speed = sqrt(u.x * u.x + u.z * u.z);
    // A body at rest has no path, also when `min_speed` is zero.
    if !(speed.is_finite() && speed > 0.0 && speed >= cone.min_speed) {
        return dir;
    }
    let u = Vec3::new(u.x / speed, 0.0, u.z / speed);
    let along = d.x * u.x + d.z * u.z;
    if along < cone.cos_half_angle {
        return dir;
    }
    let side = Vec3::new(d.x - u.x * along, 0.0, d.z - u.z * along);
    let across = sqrt(side.x * side.x + side.z * side.z);
    let side = if across > 1e-4 {
        side.scale(1.0 / across)
    } else {
        Vec3::new(u.z, 0.0, -u.x)
    };
    let turned = u.scale(cone.cos_half_angle) + side.scale(cone.sin_half_angle);
    if b.user.foot { turned } else { turned.scale(-1.0) }
}

struct HullSatHooks<'a, 'w> {
    hulls: &'a HullRegistry,
    params: &'a HullSatParams,
    tick: u64,
    contact_memory: &'a BTreeMap<EntityId, u64>,
    allow: Option<&'w mut (dyn HullSatAllow + 'w)>,
    hurt: Vec<f32>,
    max_body_speed: Vec<f32>,
    max_ram_speed: f32,
    hard_hits: Vec<EntityId>,
}

impl HullSatHooks<'_, '_> {
    fn relief_of(&self, id: EntityId) -> f32 {
        self.contact_memory.get(&id).map_or(0.0, |&last_tick| {
            let age = self.tick.saturating_sub(last_tick) as f32 * self.params.dt;
            self.params.relief.eval(age)
        })
    }
}

impl ContactPolicy<HullSatMeta> for HullSatHooks<'_, '_> {
    fn slippery(&self, a: &HullSatBody, b: &HullSatBody) -> bool {
        a.user.slippery || b.user.slippery
    }

    fn aloft(&self, body: &HullSatBody) -> bool {
        body.user.aloft
    }

    fn direction(&self, q: &ContactQuery<'_, HullSatMeta>, params: &StepParams) -> PairContact {
        let flags = DirectionFlags {
            slippery: self.slippery(q.a.0, q.b.0),
            aloft: [self.aloft(q.a.0), self.aloft(q.b.0)],
        };
        let mut contact = planar_direction(q, flags, params);
        if flags.slippery
            && !contact.vertical
            && let Some(cone) = self.params.head_on_cone
        {
            let hl = if params.contact.up == Vec3::Y {
                sqrt(q.normal.x * q.normal.x + q.normal.z * q.normal.z)
            } else {
                let up = params.contact.up.normalize();
                let h = q.normal - up.scale(q.normal.dot(up));
                sqrt(h.dot(h))
            };
            if hl >= params.response.min_horizontal {
                contact.dir = off_the_path(q.a.0, q.b.0, contact.dir, cone);
            }
        }
        contact
    }
}

impl ContactHooks<HullSatMeta> for HullSatHooks<'_, '_> {
    fn hull(&self, body: &HullSatBody) -> Option<Arc<CollisionModel>> {
        match body.shape {
            ColliderShape::Hull { .. } => body
                .user
                .hull_key
                .as_deref()
                .and_then(|key| self.hulls.get_arc(key))
                .cloned(),
            _ => None,
        }
    }

    fn layers(&self, body: &HullSatBody) -> BodyLayers {
        body.user.layers
    }

    fn age_ticks(&self, body: &HullSatBody) -> u64 {
        body.user.age_ticks
    }

    fn allow_pair(&mut self, a: &HullSatBody, b: &HullSatBody) -> bool {
        match self.allow.as_deref_mut() {
            Some(allow) => allow.allow_pair(a, b),
            None => true,
        }
    }

    fn retention(&self) -> ContactRetention {
        match &self.allow {
            Some(rules) => rules.retention(),
            None => ContactRetention::All,
        }
    }

    fn single_contact(&self, body: &HullSatBody) -> bool {
        self.allow
            .as_ref()
            .is_some_and(|rules| rules.single_contact(body))
    }

    fn retention_key(&self, a: &HullSatBody, b: &HullSatBody, pair: (usize, usize)) -> [u64; 3] {
        match &self.allow {
            Some(rules) => rules.retention_key(a, b, pair),
            None => [pair.0 as u64, pair.1 as u64, 0],
        }
    }

    fn wants_candidates(&self) -> bool {
        self.allow.as_ref().is_some_and(|rules| rules.wants_candidates())
    }

    fn select_contacts(&mut self, bodies: &[HullSatBody], candidates: &mut [ContactCandidate]) {
        if let Some(rules) = self.allow.as_deref_mut() {
            rules.select_contacts(bodies, candidates);
        }
    }

    fn custom_response_shared(
        &mut self,
        a: &mut HullSatBody,
        b: &mut HullSatBody,
        contact: PairContact,
        closing: f32,
        share: [bool; 2],
    ) -> (f32, f32) {
        match self.allow.as_deref_mut() {
            Some(rules) => rules.custom_response_shared(a, b, contact, closing, share),
            None => (0.0, det_max(closing, 0.0)),
        }
    }

    fn restore_held(&mut self, index: usize, body: &HullSatBody, swept: bool) -> Option<HeldRestore> {
        self.allow
            .as_deref_mut()
            .and_then(|rules| rules.restore_held(index, body, swept))
    }

    fn pair_response(&mut self, a: &HullSatBody, b: &HullSatBody, _base: PairResponse) -> PairResponse {
        let share = [!a.user.graced, !b.user.graced];
        if a.user.foot || b.user.foot {
            return PairResponse {
                restitution: self.params.foot.restitution,
                friction: self.params.foot.friction,
                keep: self.params.foot.keep,
                rest_speed: self.params.foot_rest_speed,
                share,
                enabled: true,
                custom: false,
            };
        }
        let mat = if a.moving && b.moving {
            self.params.moving
        } else {
            self.params.fixed
        };
        let relief = det_max(self.relief_of(a.id), self.relief_of(b.id));
        PairResponse {
            restitution: 1.0 - (1.0 - mat.restitution) * (1.0 - relief),
            friction: mat.friction,
            keep: mat.keep,
            rest_speed: self.params.step.response.rest_speed,
            share,
            enabled: true,
            custom: false,
        }
    }

    fn swept_overlap(
        &mut self,
        a: (&HullSatBody, &Geom),
        b: (&HullSatBody, &Geom),
        memo: &mut PairMemo,
        params: &StepParams,
    ) -> Option<(Vec3, f32)> {
        if !self.params.sweep_enabled {
            return None;
        }
        let (ba, ga) = a;
        let (bb, gb) = b;
        let inside_b = (ba.moving && !bb.moving).then(|| reference_point(ba, ga) + (ba.start - ba.position));
        let inside_a = (bb.moving && !ba.moving).then(|| reference_point(bb, gb) + (bb.start - bb.position));
        let sa = Swept::of(ba, ga, inside_a);
        let sb = Swept::of(bb, gb, inside_b);
        swept_contact_with_face_slack(
            &sa,
            &sb,
            &mut memo.supports,
            &self.params.sweep,
            params.contact.sphere_face_slack,
        )
    }

    fn on_pair(&mut self, bodies: &[HullSatBody], outcome: &PairOutcome) {
        let (a, b) = (outcome.a, outcome.b);
        if self.params.relief.end_secs > 0.0
            && !outcome.dropped()
            && outcome.removed_speed > self.params.step.response.rest_speed
        {
            if bodies[a].moving {
                self.hard_hits.push(bodies[a].id);
            }
            if bodies[b].moving {
                self.hard_hits.push(bodies[b].id);
            }
        }
        if outcome.impulse <= 0.0 {
            return;
        }
        let dmg_params = &self.params.impact_damage;
        let fixed_mass = self.params.step.response.fixed_body_mass;
        let body_mass = |idx: usize| -> f32 {
            let body = &bodies[idx];
            if body.moving && body.mass.is_finite() && body.mass > 0.0 {
                body.mass
            } else {
                fixed_mass
            }
        };
        if bodies[a].user.foot || bodies[b].user.foot {
            let closing = outcome.removed_speed;
            if bodies[a].user.foot {
                let d = dmg_params.eval_foot_contact_with_mass(closing, body_mass(a), body_mass(b));
                self.hurt[a] += d;
                self.max_body_speed[a] = det_max(self.max_body_speed[a], closing);
            }
            if bodies[b].user.foot {
                let d = dmg_params.eval_foot_contact_with_mass(closing, body_mass(b), body_mass(a));
                self.hurt[b] += d;
                self.max_body_speed[b] = det_max(self.max_body_speed[b], closing);
            }
            return;
        }
        if !dmg_params.friendly_fire_moving
            && bodies[a].moving
            && bodies[b].moving
            && bodies[a].user.team != 0
            && bodies[a].user.team == bodies[b].user.team
        {
            return;
        }
        for (i, other) in [(a, b), (b, a)] {
            let speed = speed_change(&bodies[i], outcome.impulse, fixed_mass);
            self.max_ram_speed = det_max(self.max_ram_speed, speed);
            let d = if bodies[other].moving {
                dmg_params.eval_moving_contact_with_mass(speed, body_mass(i), body_mass(other))
            } else {
                dmg_params.eval_static_contact_with_mass(speed, body_mass(i))
            };
            self.hurt[i] += d;
            self.max_body_speed[i] = det_max(self.max_body_speed[i], speed);
        }
    }
}

/// Face-only hull-SAT [`ContactSolver`] with translation sweeps, vertical landing classification,
/// repeated-hit relief, and parameterized ram/terrain/hard-landing impact damage (ADR-15577).
///
/// Only `contact_memory` is persistent simulation state (covered by [`StateHash`] and
/// [`DetState`]); internal broadphase/narrowphase scratch and per-step reports are derived.
#[derive(Debug, Default)]
pub struct HullSatSolver {
    scratch: ContactScratch,
    contact_memory: BTreeMap<EntityId, u64>,
    damages: Vec<HullSatDamage>,
    last_stats: HullSatStats,
    before_vy: Vec<f32>,
    before_y: Vec<f32>,
}

impl Clone for HullSatSolver {
    fn clone(&self) -> Self {
        Self {
            scratch: ContactScratch::new(),
            contact_memory: self.contact_memory.clone(),
            damages: self.damages.clone(),
            last_stats: self.last_stats,
            before_vy: Vec::new(),
            before_y: Vec::new(),
        }
    }
}

impl HullSatSolver {
    /// Construct a fresh [`HullSatSolver`] with empty scratch and empty contact memory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Accumulated impact-damage entries from the most recent [`ContactSolver::solve`] and any
    /// subsequent [`Self::record_ground_impact`] calls.
    #[must_use]
    pub fn damages(&self) -> &[HullSatDamage] {
        &self.damages
    }

    /// High-speed contact impacts above [`ContactParams::collided_speed2`] from the last solve.
    #[must_use]
    pub fn impacts(&self) -> &[ContactImpact] {
        self.scratch.impacts()
    }

    /// Sorted contact records from the last solve.
    #[must_use]
    pub fn records(&self) -> &[ContactRecord] {
        self.scratch.records()
    }

    /// Contacts of the last solve that [`HullSatAllow::retention`] or
    /// [`HullSatAllow::select_contacts`] dropped; see [`ContactScratch::dropped`].
    #[must_use]
    pub fn dropped(&self) -> &[ContactRecord] {
        self.scratch.dropped()
    }

    /// Combined collision and impact diagnostics from the last solve (plus any ground impacts
    /// recorded since).
    #[must_use]
    pub fn last_stats(&self) -> HullSatStats {
        self.last_stats
    }

    /// Last hard-contact tick per moving body (used by [`RecentRelief`]).
    #[must_use]
    pub fn contact_memory(&self) -> &BTreeMap<EntityId, u64> {
        &self.contact_memory
    }

    /// Clear recorded hard-contact timestamps.
    pub fn clear_contact_memory(&mut self) {
        self.contact_memory.clear();
    }

    /// Score a ground impact (terrain wall hit or hard landing) for `body` against `params`,
    /// updating [`Self::last_stats`] and appending a [`HullSatDamage`] entry when damage `> 0.0`.
    ///
    /// `min_unhurt_speed` suppresses damage for speeds at or below a craft's own safe jump landing
    /// speed (pass `0.0` for no floor). Returns the hit points of damage scored (`0.0` when
    /// unhurt).
    pub fn record_ground_impact(
        &mut self,
        body: EntityId,
        kind: GroundImpactKind,
        speed: f32,
        min_unhurt_speed: f32,
        params: &ImpactDamageParams,
    ) -> f32 {
        self.record_ground_impact_inner(body, kind, speed, min_unhurt_speed, None, params)
    }

    /// Score a ground impact for `body` with explicit `body_mass` (kg), feeding `body_mass` into
    /// [`ImpactDamageParams::mass_source`] when it selects per-body mass.
    pub fn record_ground_impact_with_mass(
        &mut self,
        body: EntityId,
        kind: GroundImpactKind,
        speed: f32,
        min_unhurt_speed: f32,
        body_mass: f32,
        params: &ImpactDamageParams,
    ) -> f32 {
        self.record_ground_impact_inner(body, kind, speed, min_unhurt_speed, Some(body_mass), params)
    }

    fn record_ground_impact_inner(
        &mut self,
        body: EntityId,
        kind: GroundImpactKind,
        speed: f32,
        min_unhurt_speed: f32,
        body_mass: Option<f32>,
        params: &ImpactDamageParams,
    ) -> f32 {
        let clamped_speed = if speed.is_finite() && speed > 0.0 {
            speed
        } else {
            0.0
        };
        let (dmg, dmg_kind) = match kind {
            GroundImpactKind::TerrainHit => {
                self.last_stats.impacts.max_terrain_speed =
                    det_max(self.last_stats.impacts.max_terrain_speed, clamped_speed);
                let d = match body_mass {
                    Some(m) => params.eval_terrain_hit_with_mass(clamped_speed, min_unhurt_speed, m),
                    None => params.eval_terrain_hit(clamped_speed, min_unhurt_speed),
                };
                if d > 0.0 {
                    self.last_stats.impacts.terrain_hits += 1;
                }
                (d, ImpactDamageKind::TerrainHit)
            }
            GroundImpactKind::HardLanding => {
                self.last_stats.impacts.max_landing_speed =
                    det_max(self.last_stats.impacts.max_landing_speed, clamped_speed);
                let d = match body_mass {
                    Some(m) => params.eval_hard_landing_with_mass(clamped_speed, min_unhurt_speed, m),
                    None => params.eval_hard_landing(clamped_speed, min_unhurt_speed),
                };
                if d > 0.0 {
                    self.last_stats.impacts.landings += 1;
                }
                (d, ImpactDamageKind::HardLanding)
            }
        };
        if dmg > 0.0 {
            self.last_stats.impacts.damage += dmg;
            self.damages.push(HullSatDamage {
                body,
                body_index: None,
                damage: dmg,
                max_speed: clamped_speed,
                kind: dmg_kind,
            });
        }
        dmg
    }
}

impl StateHash for HullSatSolver {
    fn hash_into(&self, mix: &mut Mix) {
        (self.contact_memory.len() as u64).hash_into(mix);
        for (&id, &tick) in &self.contact_memory {
            id.index.hash_into(mix);
            id.generation.hash_into(mix);
            tick.hash_into(mix);
        }
    }
}

impl DetState for HullSatSolver {
    const STATE_TAG: [u8; 8] = *b"RGHSTSLV";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.contact_memory.len() as u64);
        for (&id, &tick) in &self.contact_memory {
            w.u32(id.index);
            w.u32(id.generation);
            w.u64(tick);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let count = usize::try_from(r.u64()?)
            .map_err(|_| DetStateError::bad_value("hull sat contact memory count overflows usize"))?;
        if count > r.remaining() / 16 {
            return Err(DetStateError::bad_value(
                "hull sat contact memory count exceeds remaining bytes",
            ));
        }
        let mut contact_memory = BTreeMap::new();
        for _ in 0..count {
            let id = EntityId {
                index: r.u32()?,
                generation: r.u32()?,
            };
            let tick = r.u64()?;
            contact_memory.insert(id, tick);
        }
        Ok(Self {
            scratch: ContactScratch::new(),
            contact_memory,
            damages: Vec::new(),
            last_stats: HullSatStats::default(),
            before_vy: Vec::new(),
            before_y: Vec::new(),
        })
    }
}

impl ContactSolver for HullSatSolver {
    type World<'w>
        = HullSatWorld<'w>
    where
        Self: 'w;
    type Settings = HullSatParams;
    type Event = ContactRecord;
    type Stats = HullSatStats;
    type Error = Infallible;

    fn solve<'w>(
        &mut self,
        world: Self::World<'w>,
        settings: &Self::Settings,
        events: &mut Vec<Self::Event>,
    ) -> Result<Self::Stats, Self::Error> {
        let _span = tracing::trace_span!("collide_hull_sat_solve", bodies = world.bodies.len()).entered();
        let n = world.bodies.len();
        self.damages.clear();
        self.last_stats = HullSatStats::default();
        if settings.impact_damage.score_floor_clamp {
            self.before_vy.clear();
            self.before_y.clear();
            self.before_vy.extend(world.bodies.iter().map(|b| b.velocity.y));
            self.before_y.extend(world.bodies.iter().map(|b| b.position.y));
        }

        let mut hooks = HullSatHooks {
            hulls: world.hulls,
            params: settings,
            tick: world.tick,
            contact_memory: &self.contact_memory,
            allow: world.allow,
            hurt: vec![0.0; n],
            max_body_speed: vec![0.0; n],
            max_ram_speed: 0.0,
            hard_hits: Vec::new(),
        };

        let collision = step_contacts(
            world.bodies,
            world.statics,
            &settings.step,
            &mut hooks,
            &mut self.scratch,
        );

        let HullSatHooks {
            hurt,
            max_body_speed,
            max_ram_speed,
            hard_hits,
            ..
        } = hooks;

        if settings.relief.end_secs > 0.0 && settings.dt.is_finite() && settings.dt > 0.0 {
            let horizon = ((settings.relief.end_secs / settings.dt) as u64).saturating_add(1);
            self.contact_memory
                .retain(|_, &mut t| world.tick.saturating_sub(t) <= horizon);
            for id in hard_hits {
                self.contact_memory.insert(id, world.tick);
            }
        } else {
            self.contact_memory.clear();
        }

        let mut impacts = ImpactStats {
            max_ram_speed,
            ..ImpactStats::default()
        };
        for (i, (&amount, &peak)) in hurt.iter().zip(&max_body_speed).enumerate() {
            if amount > 0.0 {
                impacts.rams += 1;
                impacts.damage += amount;
                self.damages.push(HullSatDamage {
                    body: world.bodies[i].id,
                    body_index: Some(i),
                    damage: amount,
                    max_speed: peak,
                    kind: ImpactDamageKind::Ram,
                });
            }
        }

        self.last_stats = HullSatStats { collision, impacts };

        if settings.impact_damage.score_floor_clamp {
            for (i, body) in world.bodies.iter().enumerate() {
                if !body.moving || body.user.foot || matches!(body.shape, ColliderShape::None) {
                    continue;
                }
                let vy_in = self.before_vy[i];
                if vy_in < 0.0 && body.position.y > self.before_y[i] && body.velocity.y >= 0.0 {
                    let drop_speed = -vy_in;
                    let mass = if body.mass.is_finite() && body.mass > 0.0 {
                        body.mass
                    } else {
                        settings.step.response.fixed_body_mass
                    };
                    let dmg = self.record_ground_impact_with_mass(
                        body.id,
                        GroundImpactKind::HardLanding,
                        drop_speed,
                        0.0,
                        mass,
                        &settings.impact_damage,
                    );
                    if dmg > 0.0
                        && let Some(entry) = self.damages.last_mut()
                    {
                        entry.body_index = Some(i);
                    }
                }
            }
        }

        events.extend_from_slice(self.scratch.records());
        Ok(self.last_stats)
    }
}

#[cfg(test)]
mod relief_horizon_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn hull_sat_relief_horizon_does_not_overflow_on_tiny_dt() {
        let mut solver = HullSatSolver::new();
        let mut params = HullSatParams::hover_observed();
        params.dt = 1e-25;
        let hulls = HullRegistry::new();
        let mut bodies = Vec::new();
        let mut events = Vec::new();
        let world = HullSatWorld {
            bodies: &mut bodies,
            hulls: &hulls,
            statics: &crate::collide::NoStatics,
            tick: 10,
            allow: None,
        };
        let _ = solver.solve(world, &params, &mut events);
    }
}

#[cfg(test)]
mod resting_cone_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::arena::EntityId;
    use crate::collide::Basis3;
    use crate::types::ColliderShape;

    #[test]
    fn head_on_cone_with_zero_min_speed_does_not_nan_stationary_craft() {
        let craft = HullSatBody::new(
            EntityId {
                index: 0,
                generation: 0,
            },
            Vec3::ZERO,
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 1.0 },
            1000.0,
            true,
            HullSatMeta::default(),
        );
        let foot = HullSatBody::new(
            EntityId {
                index: 1,
                generation: 0,
            },
            Vec3::new(0.5, 0.0, 0.0),
            Basis3::IDENTITY,
            ColliderShape::Sphere { radius: 0.5 },
            80.0,
            true,
            HullSatMeta::default().with_foot(true),
        );
        let cone = HeadOnCone {
            min_speed: 0.0,
            ..HeadOnCone::TWENTY_DEG
        };
        let d = off_the_path(&craft, &foot, Vec3::X, cone);
        assert!(d.is_finite());
    }
}
