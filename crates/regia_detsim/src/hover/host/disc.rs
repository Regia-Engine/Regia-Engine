// SPDX-License-Identifier: MPL-2.0
//! Ground-plane disc-parity contact pass for [`HoverFleet`] (ADR-15576).
//!
//! [`HoverFleet::resolve_contacts`] resolves hulls as oriented boxes with rotational impulses
//! (ADR-10747). Games that run a flat disc-push collision contract select [`FleetContactMode::Disc`]
//! and call [`HoverFleet::resolve_disc_contacts`], [`HoverFleet::resolve_disc_contacts_with`], or
//! [`HoverFleet::resolve_contacts_mode`] right after [`HoverFleet::step_all`].
//!
//! The disc pass delegates pair separation, velocity exchange, tangent slide, static rebound, role
//! and anchor rules, tunnel floor bands, airborne foot clearance and foot crush detection directly
//! to [`DiscPushSolver`] in `regia_phys_core` (ADR-14921), keeping one single source of truth for
//! lockstep bits:
//!
//! - **Roles** ([`DiscRole`]): [`DiscRole::Hull`], [`DiscRole::Foot`], [`DiscRole::Building`] and
//!   [`DiscRole::Wreck`], spanning both [`HoverFleet`] hulls and external [`DiscActor`]s.
//! - **Anchors**: parked hulls (`parked = true`) hold their ground against every moving body except
//!   a mobile anchor (`anchor = true`); mobile anchors hold against moving hulls and parked hulls
//!   while yielding to buildings and wrecks; two anchors never collide.
//! - **Tunnel floors** ([`DiscFloorRule`]): [`DiscFloorRule::Flat`], [`DiscFloorRule::SameLayer`],
//!   or [`DiscFloorRule::Bands`] where bodies on open ground (`layer == 0`) always meet and any
//!   pair involving a covered passage (`layer != 0`) collides only when their vertical bands
//!   overlap (`[y - below_m, y + above_m]`, or `tall_above_m` when `tall = true`).
//! - **Airborne foot clearance**: when either body in a pair involving a [`DiscRole::Foot`] is
//!   airborne (`airborne = true`, synced from `HoverBody::state.airborne` when omitted on a hull
//!   slot), pairs separated vertically by more than `airborne_clear_mover_m` (against moving
//!   bodies) or `airborne_clear_fixed_m` (against fixed sides) pass without colliding.
//! - **Ram and smash damage** ([`RamDamageParams`], [`ram_damage_raw`]): closing contacts emit
//!   [`DiscRam`] events computed with strict IEEE `f32` arithmetic as
//!   `floor(c² · m · K / divisor)`, selecting `dynamic_k` for dynamic-vs-dynamic contacts and
//!   `static_k` when either side is static or anchored under [`disc_static_flags`].
//!   [`RamDamageParams::compat_fixture`] carries `dynamic_k = 0.25`, `static_k = 0.375` and
//!   `divisor = 10_000.0`; [`RamDamageParams::default`] carries Regia's own defaults.
//! - **Foot crush**: when [`HoverDiscSetup::check_crush`] is enabled, [`DiscPushSolver::crush`]
//!   reports moving hulls running over foot characters in canonical `(a, b)` order.
//!
//! # Order, determinism and allocation
//!
//! All arithmetic is scalar IEEE `f32` in source order with no fused multiply-add, square roots
//! routed through the caller's [`DetMath`] provider ([`PinnedLibm`] by default, or [`LibmBare`]
//! for exact compat bits), and in-place `sort_unstable_by` ordering with zero hash containers.
//! Passing a warm [`HoverDiscScratch`] and reserved [`HoverDiscOutput`] to
//! [`HoverFleet::resolve_disc_contacts_with`] allocates nothing on the heap per tick.

use core::fmt;

use crate::float::det_min;

pub use regia_phys_core::arena::EntityId;
pub use regia_phys_core::collide::response::{
    BodyLayers, ContactRecord, DISC_FEATURE_CRUSH, DISC_FEATURE_PUSH, DiscAllow, DiscBody, DiscFloorRule,
    DiscPushParams, DiscPushSolver, DiscPushStats, DiscRole, PairFilter, ResponseRule, push_disc_events,
};
pub use regia_phys_core::det_math::{DetMath, LibmBare, PinnedLibm};
use regia_phys_core::event::TickEvents;
use regia_phys_core::hash::{Mix, StateHash};

use super::HoverFleet;
use super::contact::{HullContact, HullContactError, HullContactSetup};

/// Which contact pass a [`HoverFleet`] runs after [`HoverFleet::step_all`] (ADR-15576).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FleetContactMode {
    /// Oriented-box SAT impulse pass ([`HoverFleet::resolve_contacts`], ADR-10747).
    #[default]
    Obb,
    /// Ground-plane disc push pass with roles, anchors, tunnel floors, airborne clearance, crush
    /// detection and the ram/smash damage formula ([`HoverFleet::resolve_disc_contacts`],
    /// ADR-15576).
    Disc,
}

impl StateHash for FleetContactMode {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            FleetContactMode::Obb => 0_u8.hash_into(mix),
            FleetContactMode::Disc => 1_u8.hash_into(mix),
        }
    }
}

/// How [`HoverFleet`] orders hulls and external [`DiscActor`]s before calling [`DiscPushSolver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DiscPassOrder {
    /// Ascending [`EntityId`] order `(index, generation)` across hulls and actors together. This
    /// matches [`DiscPushSolver`]'s ascending-id pass contract bit for bit when hulls, pilots,
    /// buildings and wrecks have interleaved entity ids.
    #[default]
    ByEntityId,
    /// All [`HoverFleet`] hulls in ascending slot order, followed by external [`DiscActor`]s in
    /// slice order.
    FleetThenActors,
}

impl StateHash for DiscPassOrder {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            DiscPassOrder::ByEntityId => 0_u8.hash_into(mix),
            DiscPassOrder::FleetThenActors => 1_u8.hash_into(mix),
        }
    }
}

/// Disc-pass collision properties for one [`super::FleetHull`] type (indexed by hull type).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullDiscCollider {
    /// Ground-plane disc radius (m). Valid: finite, `> 0.0`, `<= 1000.0`.
    pub radius_m: f32,
    /// Hull mass (kg) used by the ram and smash damage formula. Valid: finite, `> 0.0`, `<= 1e7`.
    pub mass_kg: f32,
    /// Default role for hulls of this type (typically [`DiscRole::Hull`]).
    pub role: DiscRole,
    /// Whether hulls of this type act as mobile anchors by default.
    pub anchor: bool,
}

impl HullDiscCollider {
    /// 2.0 m radius, 1000 kg mass, [`DiscRole::Hull`], not a mobile anchor.
    pub const DEFAULT: HullDiscCollider = HullDiscCollider {
        radius_m: 2.0,
        mass_kg: 1000.0,
        role: DiscRole::Hull,
        anchor: false,
    };

    /// Validate all numeric fields against their allowed bounds.
    pub fn validate(&self, hull_type: u32) -> Result<(), HoverDiscError> {
        for (field, value, max) in [
            ("radius_m", self.radius_m, 1000.0),
            ("mass_kg", self.mass_kg, 1.0e7),
        ] {
            if !(value.is_finite() && value > 0.0 && value <= max) {
                return Err(HoverDiscError::BadCollider {
                    hull_type,
                    field,
                    value,
                });
            }
        }
        Ok(())
    }
}

impl Default for HullDiscCollider {
    fn default() -> Self {
        HullDiscCollider::DEFAULT
    }
}

/// Per-slot runtime disc metadata for one hull in a [`HoverFleet`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HullDiscState {
    /// Stable [`EntityId`] used for pass order, tie-break bias and contact records. `None` assigns
    /// `EntityId { index: slot + 1, generation: 0 }` (1-based so index 0 stays reserved).
    pub id: Option<EntityId>,
    /// Role override for this slot (`None` inherits [`HullDiscCollider::role`]).
    pub role: Option<DiscRole>,
    /// Parked hull waiting for a driver: anchored against everything except a mobile anchor.
    pub parked: bool,
    /// Mobile anchor override (`None` inherits [`HullDiscCollider::anchor`]).
    pub anchor: Option<bool>,
    /// Airborne override (`None` reads `HoverBody::state.airborne`).
    pub airborne: Option<bool>,
    /// Whether the hull uses `tall_above_m` under [`DiscFloorRule::Bands`].
    pub tall: bool,
    /// Floor layer (`0` open ground, `1..` covered passage / tunnel), at the position the pass
    /// starts from: refresh it before every contact pass, the pass never writes it.
    pub layer: u32,
    /// Collision layers for [`PairFilter`].
    pub layers: BodyLayers,
    /// Ticks since spawn for [`PairFilter::min_age_ticks`].
    pub age_ticks: u64,
}

impl Default for HullDiscState {
    fn default() -> Self {
        Self {
            id: None,
            role: None,
            parked: false,
            anchor: None,
            airborne: None,
            tall: false,
            layer: 0,
            layers: BodyLayers::ALL,
            age_ticks: u64::MAX,
        }
    }
}

/// A non-hull actor (foot character / pilot, building, wreck, or external disc) participating in
/// the same disc pass as a [`HoverFleet`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiscActor {
    /// Underlying disc body passed to [`DiscPushSolver`]. Dynamic actors have `pos[0]`, `pos[2]`,
    /// `vel[0]` and `vel[2]` updated in place.
    pub body: DiscBody,
    /// Actor mass (kg) for the ram/smash damage formula (`0.0` for static buildings/wrecks or
    /// massless bodies; valid: finite, `>= 0.0`, `<= 1e7`).
    pub mass_kg: f32,
}

impl DiscActor {
    /// Wrap a [`DiscBody`] with mass `mass_kg`.
    #[must_use]
    pub const fn new(body: DiscBody, mass_kg: f32) -> Self {
        Self { body, mass_kg }
    }

    /// Convenience constructor for a building disc (`tall = true`, `mass_kg = 0.0`).
    #[must_use]
    pub fn building(id: EntityId, pos: [f32; 3], radius_m: f32, layer: u32) -> Self {
        Self {
            body: DiscBody {
                tall: true,
                layer,
                ..DiscBody::new(id, pos, [0.0; 3], radius_m).with_role(DiscRole::Building)
            },
            mass_kg: 0.0,
        }
    }

    /// Convenience constructor for a settled wreck or debris chunk disc (`mass_kg = 0.0`).
    #[must_use]
    pub fn wreck(id: EntityId, pos: [f32; 3], radius_m: f32, tall: bool, layer: u32) -> Self {
        Self {
            body: DiscBody {
                tall,
                layer,
                ..DiscBody::new(id, pos, [0.0; 3], radius_m).with_role(DiscRole::Wreck)
            },
            mass_kg: 0.0,
        }
    }

    /// Convenience constructor for a foot character / pilot disc.
    #[must_use]
    pub fn foot(
        id: EntityId,
        pos: [f32; 3],
        vel: [f32; 3],
        radius_m: f32,
        airborne: bool,
        layer: u32,
    ) -> Self {
        Self {
            body: DiscBody {
                airborne,
                layer,
                ..DiscBody::new(id, pos, vel, radius_m).with_role(DiscRole::Foot)
            },
            mass_kg: 0.0,
        }
    }

    /// Validate position, velocity, radius and mass.
    pub fn validate(&self, actor: usize) -> Result<(), HoverDiscError> {
        for v in self.body.pos {
            if !v.is_finite() {
                return Err(HoverDiscError::BadActor {
                    actor,
                    field: "pos",
                    value: v,
                });
            }
        }
        for v in self.body.vel {
            if !v.is_finite() {
                return Err(HoverDiscError::BadActor {
                    actor,
                    field: "vel",
                    value: v,
                });
            }
        }
        if !(self.body.radius.is_finite() && self.body.radius > 0.0 && self.body.radius <= 1000.0) {
            return Err(HoverDiscError::BadActor {
                actor,
                field: "radius",
                value: self.body.radius,
            });
        }
        if !(0.0..=1.0e7).contains(&self.mass_kg) {
            return Err(HoverDiscError::BadActor {
                actor,
                field: "mass_kg",
                value: self.mass_kg,
            });
        }
        Ok(())
    }
}

/// Which mass enters `floor(c² · m · K / divisor)` for each side of a colliding pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RamMassRule {
    /// Dynamic-vs-dynamic: each side takes damage proportional to the **other** body's mass (the
    /// striker). Dynamic-vs-static: both sides use the **moving** body's mass (smash damage).
    #[default]
    StrikerOrSelfOnStatic,
    /// Each side uses its own mass (`mass_a` for side `a`, `mass_b` for side `b`).
    SelfMass,
    /// Both sides use `mass_a + mass_b` (or the moving body's mass on a static pair).
    CombinedMass,
    /// Both sides use `det_min(mass_a, mass_b)` (or the moving body's mass on a static pair).
    MinPositiveMass,
    /// Both sides use reduced mass `(mass_a * mass_b) / (mass_a + mass_b)` (or the moving body's
    /// mass on a static pair).
    ReducedMass,
}

impl RamMassRule {
    /// Select `(mass_for_a_kg, mass_for_b_kg)` for a contact pair.
    #[must_use]
    pub fn select(self, mass_a: f32, mass_b: f32, a_static: bool, b_static: bool) -> (f32, f32) {
        if a_static && !b_static {
            return match self {
                RamMassRule::SelfMass => (mass_a, mass_b),
                RamMassRule::StrikerOrSelfOnStatic
                | RamMassRule::CombinedMass
                | RamMassRule::MinPositiveMass
                | RamMassRule::ReducedMass => (mass_b, mass_b),
            };
        }
        if b_static && !a_static {
            return match self {
                RamMassRule::SelfMass => (mass_a, mass_b),
                RamMassRule::StrikerOrSelfOnStatic
                | RamMassRule::CombinedMass
                | RamMassRule::MinPositiveMass
                | RamMassRule::ReducedMass => (mass_a, mass_a),
            };
        }
        match self {
            RamMassRule::StrikerOrSelfOnStatic => (mass_b, mass_a),
            RamMassRule::SelfMass => (mass_a, mass_b),
            RamMassRule::CombinedMass => {
                let m = mass_a + mass_b;
                (m, m)
            }
            RamMassRule::MinPositiveMass => {
                let m = det_min(mass_a, mass_b);
                (m, m)
            }
            RamMassRule::ReducedMass => {
                let sum = mass_a + mass_b;
                let m = if sum > 0.0 { (mass_a * mass_b) / sum } else { 0.0 };
                (m, m)
            }
        }
    }
}

impl StateHash for RamMassRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag: u8 = match self {
            RamMassRule::StrikerOrSelfOnStatic => 0,
            RamMassRule::SelfMass => 1,
            RamMassRule::CombinedMass => 2,
            RamMassRule::MinPositiveMass => 3,
            RamMassRule::ReducedMass => 4,
        };
        tag.hash_into(mix);
    }
}

/// Parameters for the lockstep ram and smash damage formula `floor(c² · m · K / divisor)`
/// (ADR-15576).
///
/// # Exact arithmetic order
///
/// Evaluated in strict IEEE `f32` source order without fused multiply-add (see [`ram_damage_raw`]):
///
/// 1. If `closing_m_s <= min_closing_m_s` or any of `closing_m_s`, `mass_kg`, `k`, `divisor` is
///    non-finite or `<= 0.0`, damage is `0`.
/// 2. `c2 = closing_m_s * closing_m_s`
/// 3. `energy_term = c2 * mass_kg`
/// 4. `scaled = energy_term * k`
/// 5. `quotient = scaled / divisor`
/// 6. If `quotient` overflowed to `+inf`, saturate to `max_damage`.
/// 7. `floored = quotient.floor()` (IEEE 754 `roundToIntegralTowardNegative`).
/// 8. If `!floored.is_finite() || floored <= 0.0`, damage is `0`; else convert via `f64` and
///    saturate to `max_damage`.
///
/// [`Default`] holds Regia's own defaults; [`RamDamageParams::compat_fixture`] holds the compat
/// fixture constants (`dynamic_k = 0.25`, `static_k = 0.375`, `divisor = 10_000.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RamDamageParams {
    /// Coefficient `K` for dynamic-vs-dynamic impacts (neither side static or anchored).
    pub dynamic_k: f32,
    /// Coefficient `K` for dynamic-vs-static impacts (building, wreck, parked hull or anchor).
    pub static_k: f32,
    /// Denominator (`10_000.0` = `1e4`). Must be finite and `> 0.0`.
    pub divisor: f32,
    /// Closing speed (m/s) at or below which no ram damage is reported. Finite and `>= 0.0`.
    pub min_closing_m_s: f32,
    /// Upper cap on reported damage per side (`u32::MAX` = uncapped).
    pub max_damage: u32,
    /// How the mass `m` is chosen for each side of a pair.
    pub mass_rule: RamMassRule,
    /// Whether pairs involving a [`DiscRole::Foot`] emit ram damage records (foot crush is already
    /// reported separately by [`DiscPushSolver::crush`]).
    pub include_foot: bool,
}

impl Default for RamDamageParams {
    /// Regia's own defaults: `dynamic_k = 0.2`, `static_k = 0.3`, `divisor = 10_000.0`,
    /// `min_closing_m_s = 4.0`, uncapped, striker/self-on-static mass rule, foot excluded.
    fn default() -> Self {
        Self {
            dynamic_k: 0.2,
            static_k: 0.3,
            divisor: 10_000.0,
            min_closing_m_s: 4.0,
            max_damage: u32::MAX,
            mass_rule: RamMassRule::StrikerOrSelfOnStatic,
            include_foot: false,
        }
    }
}

impl RamDamageParams {
    /// Compat fixture values: `floor(c² · m · K / 1e4)` with `K = 0.25` dynamic and `K = 0.375`
    /// static, `min_closing_m_s = 0.0`, uncapped, striker/self-on-static mass rule, foot excluded.
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            dynamic_k: 0.25,
            static_k: 0.375,
            divisor: 10_000.0,
            min_closing_m_s: 0.0,
            max_damage: u32::MAX,
            mass_rule: RamMassRule::StrikerOrSelfOnStatic,
            include_foot: false,
        }
    }

    /// Validate all fields against their allowed bounds.
    pub fn validate(&self) -> Result<(), HoverDiscError> {
        let bad = |field: &'static str, value: f32| HoverDiscError::BadRamParams { field, value };
        for (field, value, lo_open, max) in [
            ("dynamic_k", self.dynamic_k, false, 1.0e6),
            ("static_k", self.static_k, false, 1.0e6),
            ("divisor", self.divisor, true, 1.0e12),
            ("min_closing_m_s", self.min_closing_m_s, false, 1.0e6),
        ] {
            let low_ok = if lo_open { value > 0.0 } else { value >= 0.0 };
            if !(value.is_finite() && low_ok && value <= max) {
                return Err(bad(field, value));
            }
        }
        Ok(())
    }

    /// Evaluate the ram/smash damage for one pair from its closing speed, static flag and side
    /// masses. Returns `(mass_for_a_kg, mass_for_b_kg, damage_a, damage_b)`.
    #[must_use]
    pub fn evaluate_pair(
        &self,
        closing_m_s: f32,
        mass_a_kg: f32,
        mass_b_kg: f32,
        a_static: bool,
        b_static: bool,
    ) -> (f32, f32, u32, u32) {
        if !(closing_m_s.is_finite() && closing_m_s > self.min_closing_m_s) {
            return (0.0, 0.0, 0, 0);
        }
        let k = if a_static || b_static {
            self.static_k
        } else {
            self.dynamic_k
        };
        let (ma, mb) = self.mass_rule.select(mass_a_kg, mass_b_kg, a_static, b_static);
        let da = ram_damage_raw(closing_m_s, ma, k, self.divisor, self.max_damage);
        let db = ram_damage_raw(closing_m_s, mb, k, self.divisor, self.max_damage);
        (ma, mb, da, db)
    }
}

impl StateHash for RamDamageParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.dynamic_k.hash_into(mix);
        self.static_k.hash_into(mix);
        self.divisor.hash_into(mix);
        self.min_closing_m_s.hash_into(mix);
        self.max_damage.hash_into(mix);
        self.mass_rule.hash_into(mix);
        u8::from(self.include_foot).hash_into(mix);
    }
}

/// Compute `floor(c² · m · K / divisor)` in strict IEEE `f32` source order, capped at
/// `max_damage` (ADR-15576).
///
/// See [`RamDamageParams`] for the exact operation order.
#[must_use]
pub fn ram_damage_raw(closing_m_s: f32, mass_kg: f32, k: f32, divisor: f32, max_damage: u32) -> u32 {
    if !(closing_m_s.is_finite()
        && closing_m_s > 0.0
        && mass_kg.is_finite()
        && mass_kg > 0.0
        && k.is_finite()
        && k > 0.0
        && divisor.is_finite()
        && divisor > 0.0)
    {
        return 0;
    }
    let c2 = closing_m_s * closing_m_s;
    let energy_term = c2 * mass_kg;
    let scaled = energy_term * k;
    let quotient = scaled / divisor;
    if quotient.is_infinite() && quotient.is_sign_positive() {
        return max_damage;
    }
    let floored = quotient.floor();
    if !(floored.is_finite() && floored > 0.0) {
        return 0;
    }
    let cap = f64::from(max_damage);
    let val = f64::from(floored);
    if val >= cap { max_damage } else { val as u32 }
}

/// Compute `(a_static, b_static)` using the exact role and anchor rules of [`DiscPushSolver`].
///
/// A structure ([`DiscRole::Building`] or [`DiscRole::Wreck`]) is always static; a parked hull is
/// static against everything except a mobile anchor; a mobile anchor is static against everything
/// except a structure.
#[must_use]
pub const fn disc_static_flags(a: &DiscBody, b: &DiscBody) -> (bool, bool) {
    let a_structure = matches!(a.role, DiscRole::Building | DiscRole::Wreck);
    let b_structure = matches!(b.role, DiscRole::Building | DiscRole::Wreck);
    let a_static = a_structure || (a.parked && !b.anchor) || (a.anchor && !b_structure);
    let b_static = b_structure || (b.parked && !a.anchor) || (b.anchor && !a_structure);
    (a_static, b_static)
}

/// Ram or smash damage computed from one closing disc contact (ADR-15576).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiscRam {
    /// Lower entity id of the pair (matches [`ContactRecord::a`]).
    pub a: EntityId,
    /// Higher entity id of the pair (matches [`ContactRecord::b`]).
    pub b: EntityId,
    /// `true` when either side was static or anchored under [`disc_static_flags`] (selected
    /// `static_k` rather than `dynamic_k`).
    pub is_static: bool,
    /// Pre-response closing speed along the contact normal (m/s).
    pub closing_m_s: f32,
    /// Effective mass `m` (kg) used for `damage_a`.
    pub mass_for_a_kg: f32,
    /// Effective mass `m` (kg) used for `damage_b`.
    pub mass_for_b_kg: f32,
    /// Damage dealt to `a` (`floor(c² · mass_for_a_kg · K / divisor)`).
    pub damage_a: u32,
    /// Damage dealt to `b` (`floor(c² · mass_for_b_kg · K / divisor)`).
    pub damage_b: u32,
    /// Midpoint of centers before the push (matches [`ContactRecord::point`]).
    pub point: [f32; 3],
    /// Unit contact normal `[x, z]` from `a` to `b`.
    pub normal: [f32; 2],
}

/// Configuration for one [`HoverFleet`] disc-parity contact pass (ADR-15576).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverDiscSetup<'a> {
    /// One disc collider per hull type (`FleetHull` index); an out-of-range type reads the last
    /// entry, and an empty slice reads [`HullDiscCollider::DEFAULT`].
    pub colliders: &'a [HullDiscCollider],
    /// Optional per-slot flags parallel to [`HoverFleet::bodies`]. Empty uses
    /// [`HullDiscState::default`] for every hull (reading `HoverBody::state.airborne`
    /// automatically).
    pub hull_states: &'a [HullDiscState],
    /// Parameters forwarded to [`DiscPushSolver`].
    pub disc: DiscPushParams,
    /// Optional ram/smash damage parameters (`None` skips ram damage computation).
    pub ram: Option<RamDamageParams>,
    /// Whether to run [`DiscPushSolver::crush`] for moving hulls over [`DiscRole::Foot`] actors.
    pub check_crush: bool,
    /// Pair visit order across fleet hulls and external actors.
    pub order: DiscPassOrder,
}

impl Default for HoverDiscSetup<'_> {
    /// Regia's defaults: [`DiscPushParams::default`] (`EnergySafe`, `SameLayer`),
    /// [`RamDamageParams::default`], crush enabled, [`DiscPassOrder::ByEntityId`].
    fn default() -> Self {
        Self {
            colliders: &[],
            hull_states: &[],
            disc: DiscPushParams::default(),
            ram: Some(RamDamageParams::default()),
            check_crush: true,
            order: DiscPassOrder::ByEntityId,
        }
    }
}

impl HoverDiscSetup<'_> {
    /// Compat preset: [`DiscPushParams::compat_fixture`] (`ResponseRule::Legacy`, tunnel band
    /// floors, exchange/slide/rebound/crush fixture numbers) and
    /// [`RamDamageParams::compat_fixture`] (`K = 0.25` dynamic, `K = 0.375` static, `divisor =
    /// 1e4`), with crush enabled and ascending [`EntityId`] order. Pair with [`LibmBare`] via
    /// [`HoverFleet::resolve_disc_contacts_with`] for bit-exact compat parity.
    #[must_use]
    pub fn compat_fixture() -> Self {
        Self {
            colliders: &[],
            hull_states: &[],
            disc: DiscPushParams::compat_fixture(),
            ram: Some(RamDamageParams::compat_fixture()),
            check_crush: true,
            order: DiscPassOrder::ByEntityId,
        }
    }
}

/// Counters of one [`HoverFleet`] disc-parity contact pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HoverDiscStats {
    /// Underlying [`DiscPushSolver`] counters (`overlapping`, `pushed`, `energy_limited`).
    pub push: DiscPushStats,
    /// Ram and smash damage records appended during this pass.
    pub rams: u32,
    /// Foot crush records appended during this pass.
    pub crushes: u32,
}

/// Contacts, ram damage records and foot crushes appended by one disc pass.
///
/// Reserve capacities and call [`HoverDiscOutput::clear`] between ticks to avoid heap allocation
/// on the tick path.
#[derive(Debug, Clone, Default)]
pub struct HoverDiscOutput {
    /// Pushed pairs in canonical `(a, b)` order (from [`DiscPushSolver::step`]).
    pub contacts: Vec<ContactRecord>,
    /// Ram and smash damage records in canonical `(a, b)` order.
    pub rams: Vec<DiscRam>,
    /// Foot crush records in canonical `(a, b)` order (from [`DiscPushSolver::crush`]).
    pub crushes: Vec<ContactRecord>,
}

impl HoverDiscOutput {
    /// Reserve `capacity` slots in each output buffer.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            contacts: Vec::with_capacity(capacity),
            rams: Vec::with_capacity(capacity),
            crushes: Vec::with_capacity(capacity),
        }
    }

    /// Clear all three output buffers while keeping their allocated capacity.
    pub fn clear(&mut self) {
        self.contacts.clear();
        self.rams.clear();
        self.crushes.clear();
    }

    /// Push this pass's closing contacts and crushes into a [`TickEvents`] stream as
    /// [`regia_phys_core::event::EventKind::Hit`] from
    /// [`regia_phys_core::event::EventSource::Disc`].
    pub fn push_to_tick_events(&self, events: &mut TickEvents) {
        push_disc_events(events, &self.contacts, &self.crushes);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscOrigin {
    Fleet(usize),
    Actor(usize),
}

#[derive(Debug, Clone, Copy)]
struct ScratchEntry {
    origin: DiscOrigin,
    mass_kg: f32,
    body: DiscBody,
}

/// Reusable scratch buffers for [`HoverFleet::resolve_disc_contacts_with`].
///
/// Once grown to cover the fleet plus external actors, subsequent ticks perform zero heap
/// allocations (sorting uses in-place `sort_unstable_by` and lookups use binary search).
#[derive(Debug, Clone, Default)]
pub struct HoverDiscScratch {
    entries: Vec<ScratchEntry>,
    bodies: Vec<DiscBody>,
    id_index: Vec<(EntityId, usize)>,
}

impl HoverDiscScratch {
    /// Create scratch storage pre-sized for `capacity` total bodies (hulls + actors).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
            bodies: Vec::with_capacity(capacity),
            id_index: Vec::with_capacity(capacity),
        }
    }
}

/// Why a [`HoverFleet`] disc-parity pass was refused; nothing is modified on error.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HoverDiscError {
    /// A [`HullDiscCollider`] field is out of range (`bad_disc_collider`).
    BadCollider {
        /// The hull type index.
        hull_type: u32,
        /// The field name.
        field: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// A [`DiscActor`] field is out of range (`bad_disc_actor`).
    BadActor {
        /// The actor index in the slice.
        actor: usize,
        /// The field name.
        field: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// A [`DiscPushParams`] field is out of range (`bad_disc_params`).
    BadParams {
        /// The field name.
        field: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// A [`RamDamageParams`] field is out of range (`bad_ram_params`).
    BadRamParams {
        /// The field name.
        field: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// `hull_states` is non-empty and its length differs from `fleet.len()`
    /// (`disc_state_length_mismatch`).
    StateLengthMismatch {
        /// Hulls in the fleet.
        hulls: usize,
        /// Entries in `hull_states`.
        states: usize,
    },
    /// Two hulls or actors share the same [`EntityId`] (`duplicate_disc_id`).
    DuplicateId {
        /// The duplicated entity id.
        id: EntityId,
    },
}

impl HoverDiscError {
    /// Lowercase ASCII error code for the agent protocol and diagnostics.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            HoverDiscError::BadCollider { .. } => "bad_disc_collider",
            HoverDiscError::BadActor { .. } => "bad_disc_actor",
            HoverDiscError::BadParams { .. } => "bad_disc_params",
            HoverDiscError::BadRamParams { .. } => "bad_ram_params",
            HoverDiscError::StateLengthMismatch { .. } => "disc_state_length_mismatch",
            HoverDiscError::DuplicateId { .. } => "duplicate_disc_id",
        }
    }

    /// Field or subject at fault.
    #[must_use]
    pub const fn field(&self) -> &'static str {
        match self {
            HoverDiscError::BadCollider { field, .. }
            | HoverDiscError::BadActor { field, .. }
            | HoverDiscError::BadParams { field, .. }
            | HoverDiscError::BadRamParams { field, .. } => field,
            HoverDiscError::StateLengthMismatch { .. } => "hull_states",
            HoverDiscError::DuplicateId { .. } => "id",
        }
    }
}

impl fmt::Display for HoverDiscError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HoverDiscError::BadCollider {
                hull_type,
                field,
                value,
            } => write!(
                f,
                "{}: hull type {hull_type} `{field}` = {value} is out of range",
                self.code()
            ),
            HoverDiscError::BadActor { actor, field, value } => write!(
                f,
                "{}: actor {actor} `{field}` = {value} is out of range",
                self.code()
            ),
            HoverDiscError::BadParams { field, value } => write!(
                f,
                "{}: disc push `{field}` = {value} is out of range",
                self.code()
            ),
            HoverDiscError::BadRamParams { field, value } => write!(
                f,
                "{}: ram damage `{field}` = {value} is out of range",
                self.code()
            ),
            HoverDiscError::StateLengthMismatch { hulls, states } => write!(
                f,
                "{}: {hulls} fleet hulls with {states} hull states",
                self.code()
            ),
            HoverDiscError::DuplicateId { id } => write!(
                f,
                "{}: duplicate entity id ({}, gen {})",
                self.code(),
                id.index,
                id.generation
            ),
        }
    }
}

impl std::error::Error for HoverDiscError {}

/// Unified contact-pass request for [`HoverFleet::resolve_contacts_mode`].
pub enum FleetContactRequest<'a, 'b> {
    /// Oriented-box SAT contact pass (ADR-10747).
    Obb {
        /// OBB contact colliders, static boxes and config.
        setup: &'a HullContactSetup<'b>,
        /// Output sink for resolved OBB contacts.
        contacts: &'a mut Vec<HullContact>,
    },
    /// Ground-plane disc-parity contact pass (ADR-15576).
    Disc {
        /// Disc colliders, per-hull flags, push parameters and ram formula settings.
        setup: &'a HoverDiscSetup<'b>,
        /// External non-hull actors (pilots, buildings, wrecks) participating in the pass.
        actors: &'a mut [DiscActor],
        /// Reusable scratch storage.
        scratch: &'a mut HoverDiscScratch,
        /// Output sink for contacts, ram damage and foot crushes.
        output: &'a mut HoverDiscOutput,
    },
}

impl FleetContactRequest<'_, '_> {
    /// Which [`FleetContactMode`] this request runs.
    #[must_use]
    pub const fn mode(&self) -> FleetContactMode {
        match self {
            FleetContactRequest::Obb { .. } => FleetContactMode::Obb,
            FleetContactRequest::Disc { .. } => FleetContactMode::Disc,
        }
    }
}

/// Result summary from [`HoverFleet::resolve_contacts_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetContactSummary {
    /// Number of OBB contacts appended.
    Obb(u32),
    /// Counters of the disc-parity pass.
    Disc(HoverDiscStats),
}

/// Unified error returned by [`HoverFleet::resolve_contacts_mode`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FleetContactError {
    /// OBB contact validation failure.
    Obb(HullContactError),
    /// Disc-parity contact validation failure.
    Disc(HoverDiscError),
}

impl FleetContactError {
    /// Lowercase ASCII error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            FleetContactError::Obb(e) => e.code(),
            FleetContactError::Disc(e) => e.code(),
        }
    }
}

impl fmt::Display for FleetContactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FleetContactError::Obb(e) => e.fmt(f),
            FleetContactError::Disc(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FleetContactError {}

fn disc_collider_of(colliders: &[HullDiscCollider], hull_type: u32) -> &HullDiscCollider {
    colliders
        .get(hull_type as usize)
        .or(colliders.last())
        .unwrap_or(&HullDiscCollider::DEFAULT)
}

/// Validate [`DiscPushParams`] before mutating fleet state.
pub fn validate_disc_push_params(p: &DiscPushParams) -> Result<(), HoverDiscError> {
    let bad = |field: &'static str, value: f32| HoverDiscError::BadParams { field, value };
    for (field, value, max) in [
        ("push_share", p.push_share, 1.0),
        ("degenerate_dist_m", p.degenerate_dist_m, 100.0),
        ("exchange_restitution", p.exchange_restitution, 10.0),
        ("slide_keep", p.slide_keep, 10.0),
        ("slide_sign_min_m_s", p.slide_sign_min_m_s, 1000.0),
        ("static_restitution", p.static_restitution, 10.0),
        ("bounce_min_m_s", p.bounce_min_m_s, 1.0e5),
        ("pair_speed_ceiling_m_s", p.pair_speed_ceiling_m_s, 1.0e6),
        ("airborne_clear_mover_m", p.airborne_clear_mover_m, 1.0e5),
        ("airborne_clear_fixed_m", p.airborne_clear_fixed_m, 1.0e5),
        ("crush_speed_m_s", p.crush_speed_m_s, 1.0e5),
        ("crush_layer_gap_m", p.crush_layer_gap_m, 1.0e5),
        ("crush_foot_reach_m", p.crush_foot_reach_m, 1000.0),
    ] {
        if !(0.0..=max).contains(&value) {
            return Err(bad(field, value));
        }
    }
    if let DiscFloorRule::Bands {
        below_m,
        above_m,
        tall_above_m,
    } = p.floor
    {
        for (field, value) in [
            ("floor.below_m", below_m),
            ("floor.above_m", above_m),
            ("floor.tall_above_m", tall_above_m),
        ] {
            if !(0.0..=1.0e5).contains(&value) {
                return Err(bad(field, value));
            }
        }
    }
    Ok(())
}

impl HoverFleet {
    /// Resolve ground-plane disc contacts for this fleet and optional external `actors` using
    /// [`PinnedLibm`] and pass-all pair/crush callbacks.
    ///
    /// Call right after [`HoverFleet::step_all`] each tick. Validates all inputs before changing
    /// any body or appending to `output`. For custom [`DetMath`] (such as [`LibmBare`] for compat
    /// bits) or custom pair/crush vetoes, call [`HoverFleet::resolve_disc_contacts_with`].
    pub fn resolve_disc_contacts(
        &mut self,
        setup: &HoverDiscSetup<'_>,
        actors: &mut [DiscActor],
        scratch: &mut HoverDiscScratch,
        output: &mut HoverDiscOutput,
    ) -> Result<HoverDiscStats, HoverDiscError> {
        let mut allow_all = |_: &DiscBody, _: &DiscBody| true;
        let mut crush_all = |_: &DiscBody, _: &DiscBody| true;
        self.resolve_disc_contacts_with(
            PinnedLibm,
            setup,
            actors,
            scratch,
            &mut allow_all,
            &mut crush_all,
            output,
        )
    }

    /// Resolve ground-plane disc contacts with an explicit [`DetMath`] provider and game pair /
    /// crush callbacks (ADR-15576).
    ///
    /// Steps performed in deterministic order:
    /// 1. Validate colliders, hull-state length, actors, [`DiscPushParams`], [`RamDamageParams`]
    ///    and [`EntityId`] uniqueness (changes nothing on error).
    /// 2. Assemble [`DiscBody`] scratch entries for every fleet hull and external actor, ordering
    ///    by [`HoverDiscSetup::order`] (in-place `sort_unstable_by` for [`DiscPassOrder::ByEntityId`]).
    /// 3. Run [`DiscPushSolver::step`] with `math` and `allow_pair`, appending sorted
    ///    [`ContactRecord`]s to `output.contacts`.
    /// 4. Write updated XZ positions and XZ velocities back to [`HoverFleet`] hulls and dynamic
    ///    `actors`.
    /// 5. If `setup.ram` is `Some`, compute [`DiscRam`] damage (`floor(c² · m · K / divisor)`) for
    ///    every newly appended closing contact and append to `output.rams`.
    /// 6. If `setup.check_crush` is `true`, run [`DiscPushSolver::crush`] with `allow_crush` and
    ///    append sorted crush records to `output.crushes`.
    #[expect(
        clippy::too_many_arguments,
        reason = "separates the math provider, setup, external actors, reusable scratch, callbacks and output sink without allocation"
    )]
    pub fn resolve_disc_contacts_with<M: DetMath>(
        &mut self,
        math: M,
        setup: &HoverDiscSetup<'_>,
        actors: &mut [DiscActor],
        scratch: &mut HoverDiscScratch,
        allow_pair: &mut DiscAllow<'_>,
        allow_crush: &mut DiscAllow<'_>,
        output: &mut HoverDiscOutput,
    ) -> Result<HoverDiscStats, HoverDiscError> {
        let total = self.bodies.len() + actors.len();
        let _span = tracing::trace_span!("detsim_hover_disc_contacts", bodies = total).entered();

        // 1. Validate everything before mutating any state.
        validate_disc_push_params(&setup.disc)?;
        if let Some(ram) = &setup.ram {
            ram.validate()?;
        }
        for (index, collider) in setup.colliders.iter().enumerate() {
            collider.validate(index as u32)?;
        }
        if !setup.hull_states.is_empty() && setup.hull_states.len() != self.bodies.len() {
            return Err(HoverDiscError::StateLengthMismatch {
                hulls: self.bodies.len(),
                states: setup.hull_states.len(),
            });
        }
        for (index, actor) in actors.iter().enumerate() {
            actor.validate(index)?;
        }

        // 2. Populate reusable scratch buffers.
        scratch.entries.clear();
        scratch.bodies.clear();
        scratch.id_index.clear();

        for (slot, body) in self.bodies.iter().enumerate() {
            let hull_type = self.hull_of[slot];
            let collider = disc_collider_of(setup.colliders, hull_type);
            let st = setup.hull_states.get(slot).copied().unwrap_or_default();
            let id = st.id.unwrap_or(EntityId {
                index: (slot as u32).saturating_add(1),
                generation: 0,
            });
            let role = st.role.unwrap_or(collider.role);
            let anchor = st.anchor.unwrap_or(collider.anchor);
            let airborne = st.airborne.unwrap_or(body.state.airborne);
            let disc_body = DiscBody {
                id,
                pos: body.pos,
                vel: body.state.velocity,
                radius: collider.radius_m,
                role,
                parked: st.parked,
                anchor,
                airborne,
                tall: st.tall,
                layer: st.layer,
                layers: st.layers,
                age_ticks: st.age_ticks,
            };
            scratch.entries.push(ScratchEntry {
                origin: DiscOrigin::Fleet(slot),
                mass_kg: collider.mass_kg,
                body: disc_body,
            });
        }
        for (index, actor) in actors.iter().enumerate() {
            scratch.entries.push(ScratchEntry {
                origin: DiscOrigin::Actor(index),
                mass_kg: actor.mass_kg,
                body: actor.body,
            });
        }

        if setup.order == DiscPassOrder::ByEntityId {
            scratch.entries.sort_unstable_by_key(|a| a.body.id);
        }

        for (idx, entry) in scratch.entries.iter().enumerate() {
            scratch.id_index.push((entry.body.id, idx));
        }
        if setup.order != DiscPassOrder::ByEntityId {
            scratch.id_index.sort_unstable_by_key(|a| a.0);
        }
        for pair in scratch.id_index.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(HoverDiscError::DuplicateId { id: pair[0].0 });
            }
        }

        for entry in &scratch.entries {
            scratch.bodies.push(entry.body);
        }

        // 3. Run the disc push pass through regia_phys_core's single source of truth.
        let solver = DiscPushSolver::new(math);
        let first_contact = output.contacts.len();
        let push = solver.step(&setup.disc, &mut scratch.bodies, allow_pair, &mut output.contacts);

        // 4. Write updated XZ position and velocity back to fleet hulls and external actors.
        for (entry, updated) in scratch.entries.iter().zip(scratch.bodies.iter()) {
            match entry.origin {
                DiscOrigin::Fleet(slot) => {
                    let hull = &mut self.bodies[slot];
                    hull.pos[0] = updated.pos[0];
                    hull.pos[2] = updated.pos[2];
                    hull.state.velocity[0] = updated.vel[0];
                    hull.state.velocity[2] = updated.vel[2];
                }
                DiscOrigin::Actor(index) => {
                    actors[index].body.pos = updated.pos;
                    actors[index].body.vel = updated.vel;
                }
            }
        }

        // 5. Evaluate ram and smash damage on newly appended closing contacts.
        let mut rams_added = 0_u32;
        if let Some(ram_params) = &setup.ram {
            for rec in &output.contacts[first_contact..] {
                if !(rec.closing_speed.is_finite() && rec.closing_speed > ram_params.min_closing_m_s) {
                    continue;
                }
                let Ok(pa) = scratch.id_index.binary_search_by_key(&rec.a, |&(id, _)| id) else {
                    continue;
                };
                let Ok(pb) = scratch.id_index.binary_search_by_key(&rec.b, |&(id, _)| id) else {
                    continue;
                };
                let ea = &scratch.entries[scratch.id_index[pa].1];
                let eb = &scratch.entries[scratch.id_index[pb].1];
                if !ram_params.include_foot
                    && (ea.body.role == DiscRole::Foot || eb.body.role == DiscRole::Foot)
                {
                    continue;
                }
                let (a_static, b_static) = disc_static_flags(&ea.body, &eb.body);
                let (mass_for_a_kg, mass_for_b_kg, damage_a, damage_b) =
                    ram_params.evaluate_pair(rec.closing_speed, ea.mass_kg, eb.mass_kg, a_static, b_static);
                if damage_a > 0 || damage_b > 0 {
                    output.rams.push(DiscRam {
                        a: rec.a,
                        b: rec.b,
                        is_static: a_static || b_static,
                        closing_m_s: rec.closing_speed,
                        mass_for_a_kg,
                        mass_for_b_kg,
                        damage_a,
                        damage_b,
                        point: [rec.point.x, rec.point.y, rec.point.z],
                        normal: [rec.normal.x, rec.normal.z],
                    });
                    rams_added = rams_added.saturating_add(1);
                }
            }
        }

        // 6. Optional foot crush pass (reads post-push bodies, matching the reference order).
        let mut crushes_added = 0_u32;
        if setup.check_crush {
            let first_crush = output.crushes.len();
            solver.crush(&setup.disc, &scratch.bodies, allow_crush, &mut output.crushes);
            crushes_added = (output.crushes.len() - first_crush) as u32;
        }

        Ok(HoverDiscStats {
            push,
            rams: rams_added,
            crushes: crushes_added,
        })
    }

    /// Run whichever contact mode `request` selects: oriented-box SAT ([`FleetContactMode::Obb`])
    /// or ground-plane disc-parity ([`FleetContactMode::Disc`]).
    pub fn resolve_contacts_mode(
        &mut self,
        request: FleetContactRequest<'_, '_>,
    ) -> Result<FleetContactSummary, FleetContactError> {
        match request {
            FleetContactRequest::Obb { setup, contacts } => self
                .resolve_contacts(setup, contacts)
                .map(FleetContactSummary::Obb)
                .map_err(FleetContactError::Obb),
            FleetContactRequest::Disc {
                setup,
                actors,
                scratch,
                output,
            } => self
                .resolve_disc_contacts(setup, actors, scratch, output)
                .map(FleetContactSummary::Disc)
                .map_err(FleetContactError::Disc),
        }
    }
}

#[cfg(test)]
mod tests;
