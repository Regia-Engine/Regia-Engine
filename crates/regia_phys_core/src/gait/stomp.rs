// SPDX-License-Identifier: MPL-2.0
//! Stomp and foot contacts integrated with [`DiscPushSolver`] and [`DiscRole::Foot`]
//! (ADR-14454, ADR-15581).
//!
//! Each walker foot projects into a [`DiscBody`] with [`DiscRole::Foot`], carrying:
//!
//! - its world position `[x, y, z]`,
//! - its floor layer from the [`crate::query::floor::FloorQuery`] hit,
//! - its airborne flag (`!foot.planted` or airborne walker), so swinging feet step over low
//!   targets according to [`DiscPushParams::airborne_clear_mover_m`] and
//!   [`DiscPushParams::airborne_clear_fixed_m`],
//! - its configured per-leg pad radius ([`FootContactParams::foot_radius`]), and
//! - its anchor flag ([`FootDiscMode::PlantedAnchor`] sets `parked = foot.planted` so planted
//!   heavy feet push lighter dynamic targets out cleanly while [`FootDiscMode::Dynamic`] shares
//!   displacement).
//!
//! [`resolve_foot_contacts`] merges the walker's foot discs with world target discs in ascending
//! [`EntityId`] order, runs [`DiscPushSolver::step`] (excluding self-foot pairs belonging to the
//! same walker) and [`DiscPushSolver::crush`], writes resolved positions and velocities back to
//! `targets`, classifies touchdown stomp impacts ([`StompContact`]), and optionally feeds net
//! horizontal displacement back into the walker body ([`FootPushFeedback::ShiftBody`]).
//!
//! [`push_gait_disc_events`] pushes foot contacts, crushes, and stomps into the unified
//! [`TickEvents`] stream (ADR-14588).

use crate::arena::EntityId;
use crate::collide::response::{
    BodyLayers, ContactRecord, DISC_FEATURE_CRUSH, DiscAllow, DiscBody, DiscPushParams, DiscPushSolver,
    DiscPushStats, DiscRole,
};
use crate::det_math::DetMath;
use crate::event::{EventKind, EventSource, TickEvents};
use crate::float::canon_zero;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::pattern::{MAX_LEGS, leg_array};
use super::stepper::WalkerGaitState;

/// [`crate::event::TickEvent::feature`] for a walker foot push contact emitted through
/// [`DiscPushSolver`].
pub const DISC_FEATURE_FOOT_CONTACT: u64 = 10;

/// [`crate::event::TickEvent::feature`] for a walker foot touchdown stomp emitted through
/// [`resolve_foot_contacts`].
pub const DISC_FEATURE_FOOT_STOMP: u64 = 11;

/// Transition event reported for a leg during a gait step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FootEventKind {
    /// Leg left the ground at the start of a pattern or forced swing.
    LiftOff,
    /// Leg planted on ground at the end of a pattern swing.
    Touchdown,
    /// Leg planted on ground at the end of a forced reach-recovery swing.
    ForcedTouchdown,
    /// Leg landed with impact speed at or above [`FootContactParams::stomp_min_speed`].
    Stomp,
}

impl StateHash for FootEventKind {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match *self {
            Self::LiftOff => 0u64,
            Self::Touchdown => 1u64,
            Self::ForcedTouchdown => 2u64,
            Self::Stomp => 3u64,
        };
        mix.u64(tag);
    }
}

/// Deterministic per-leg foot transition emitted during a gait step.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FootStepEvent {
    /// Leg index (`0..legs`).
    pub leg: u8,
    /// Kind of transition.
    pub kind: FootEventKind,
    /// World contact point `[x, y, z]`, meters.
    pub position: [f32; 3],
    /// Unit outward surface normal at `position`.
    pub normal: [f32; 3],
    /// Floor layer index at `position`.
    pub layer: u32,
    /// Touchdown impact speed (m/s; `0.0` for lift-off).
    pub impact_speed: f32,
    /// Foot pad contact disc radius (m).
    pub foot_radius: f32,
}

impl FootStepEvent {
    /// True when the event represents a foot planting onto the floor (`Touchdown`,
    /// `ForcedTouchdown`, or `Stomp`).
    #[inline]
    #[must_use]
    pub const fn is_touchdown(&self) -> bool {
        matches!(
            self.kind,
            FootEventKind::Touchdown | FootEventKind::ForcedTouchdown | FootEventKind::Stomp
        )
    }
}

impl StateHash for FootStepEvent {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.leg));
        self.kind.hash_into(mix);
        self.position.hash_into(mix);
        self.normal.hash_into(mix);
        mix.u64(u64::from(self.layer));
        self.impact_speed.hash_into(mix);
        self.foot_radius.hash_into(mix);
    }
}

/// How walker feet behave as bodies inside [`DiscPushSolver`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FootDiscMode {
    /// Planted feet set `parked = true` on their [`DiscRole::Foot`] disc so heavy planted feet
    /// push lighter dynamic targets out cleanly without drifting off their foothold.
    #[default]
    PlantedAnchor,
    /// Feet enter [`DiscPushSolver`] as non-parked [`DiscRole::Foot`] bodies, sharing overlap push
    /// with hulls, wrecks, and other foot characters.
    Dynamic,
}

impl StateHash for FootDiscMode {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::PlantedAnchor => 0,
            Self::Dynamic => 1,
        });
    }
}

impl DetState for FootDiscMode {
    const STATE_TAG: [u8; 8] = *b"ftdmode\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::PlantedAnchor => 0,
            Self::Dynamic => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::PlantedAnchor),
            1 => Ok(Self::Dynamic),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FootDiscMode tag {v}"),
            }),
        }
    }
}

/// Whether net horizontal displacement computed by [`DiscPushSolver`] on walker feet feeds back
/// into the walker body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FootPushFeedback {
    /// Only target discs move; walker body and planted feet stay at their solved gait positions.
    #[default]
    TargetOnly,
    /// Shift the walker body XZ (and planted feet) by the mean horizontal push received by its
    /// feet in [`DiscPushSolver`].
    ShiftBody,
}

impl StateHash for FootPushFeedback {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::TargetOnly => 0,
            Self::ShiftBody => 1,
        });
    }
}

impl DetState for FootPushFeedback {
    const STATE_TAG: [u8; 8] = *b"ftpushf\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::TargetOnly => 0,
            Self::ShiftBody => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::TargetOnly),
            1 => Ok(Self::ShiftBody),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FootPushFeedback tag {v}"),
            }),
        }
    }
}

/// Settings governing walker foot discs and stomp detection through [`DiscPushSolver`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootContactParams {
    /// Per-leg contact disc radius, meters (positive, finite).
    pub foot_radius: [f32; MAX_LEGS],
    /// Collision layers for [`crate::collide::response::PairFilter`].
    pub foot_layers: BodyLayers,
    /// Whether planted feet act as anchored discs or share overlap displacement.
    pub disc_mode: FootDiscMode,
    /// Whether foot displacement feeds back into the walker body.
    pub feedback: FootPushFeedback,
    /// Minimum touchdown impact speed (m/s) required to emit a [`FootEventKind::Stomp`] and
    /// classify overlapping touchdown contacts as [`StompContact`]s (nonnegative, finite).
    pub stomp_min_speed: f32,
    /// Maximum vertical height gap (m) between a touching-down foot and a target for stomp
    /// contact detection (nonnegative, finite).
    pub stomp_layer_gap_m: f32,
    /// Extra horizontal reach (m) added to `foot_radius + target.radius` for stomp detection
    /// (nonnegative, finite).
    pub stomp_reach_extra_m: f32,
}

impl FootContactParams {
    /// Neutral Regia defaults: 0.45 m foot pads, `PlantedAnchor`, `TargetOnly`, stomp threshold
    /// `0.5` m/s within `2.0` m vertical gap.
    pub const REGIA: Self = Self {
        foot_radius: [0.45; MAX_LEGS],
        foot_layers: BodyLayers::ALL,
        disc_mode: FootDiscMode::PlantedAnchor,
        feedback: FootPushFeedback::TargetOnly,
        stomp_min_speed: 0.5,
        stomp_layer_gap_m: 2.0,
        stomp_reach_extra_m: 0.0,
    };

    /// Build parameters with uniform pad radius across the first `N` legs.
    #[must_use]
    pub fn with_radii<const N: usize>(mut self, radii: [f32; N], fill: f32) -> Self {
        self.foot_radius = leg_array(radii, fill);
        self
    }

    /// Validate active leg radii and stomp thresholds.
    #[must_use]
    pub fn is_valid(&self, legs: usize) -> bool {
        let n = legs.min(MAX_LEGS);
        self.foot_radius[..n].iter().all(|r| r.is_finite() && *r > 0.0)
            && self.stomp_min_speed.is_finite()
            && self.stomp_min_speed >= 0.0
            && self.stomp_layer_gap_m.is_finite()
            && self.stomp_layer_gap_m >= 0.0
            && self.stomp_reach_extra_m.is_finite()
            && self.stomp_reach_extra_m >= 0.0
    }
}

impl Default for FootContactParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FootContactParams {
    fn hash_into(&self, mix: &mut Mix) {
        for &r in &self.foot_radius {
            r.hash_into(mix);
        }
        mix.u64(u64::from(self.foot_layers.member));
        mix.u64(u64::from(self.foot_layers.collides));
        self.disc_mode.hash_into(mix);
        self.feedback.hash_into(mix);
        self.stomp_min_speed.hash_into(mix);
        self.stomp_layer_gap_m.hash_into(mix);
        self.stomp_reach_extra_m.hash_into(mix);
    }
}

impl DetState for FootContactParams {
    const STATE_TAG: [u8; 8] = *b"ftcprms\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for &r in &self.foot_radius {
            w.f32(r);
        }
        w.u32(self.foot_layers.member);
        w.u32(self.foot_layers.collides);
        self.disc_mode.save(w);
        self.feedback.save(w);
        w.f32(self.stomp_min_speed);
        w.f32(self.stomp_layer_gap_m);
        w.f32(self.stomp_reach_extra_m);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_for_legs(r, MAX_LEGS)
    }
}

impl FootContactParams {
    /// Loads parameters of a walker with `legs` legs: the radii of the other slots are unused and
    /// may be zero, as in [`Self::is_valid`].
    pub(crate) fn load_for_legs(r: &mut DetReader<'_>, legs: usize) -> Result<Self, DetStateError> {
        let mut foot_radius = [0.0; MAX_LEGS];
        for slot in &mut foot_radius {
            *slot = r.f32()?;
        }
        let member = r.u32()?;
        let collides = r.u32()?;
        let disc_mode = FootDiscMode::load(r)?;
        let feedback = FootPushFeedback::load(r)?;
        let stomp_min_speed = r.f32()?;
        let stomp_layer_gap_m = r.f32()?;
        let stomp_reach_extra_m = r.f32()?;
        let out = Self {
            foot_radius,
            foot_layers: BodyLayers { member, collides },
            disc_mode,
            feedback,
            stomp_min_speed,
            stomp_layer_gap_m,
            stomp_reach_extra_m,
        };
        if !out.is_valid(legs) {
            return Err(DetStateError::BadValue {
                detail: "invalid FootContactParams".into(),
            });
        }
        Ok(out)
    }
}

/// One stomp impact where a walker's touching-down [`DiscRole::Foot`] disc hit a world target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StompContact {
    /// Owning walker's entity identifier.
    pub walker_id: EntityId,
    /// Leg index (`0..legs`) that delivered the stomp.
    pub leg: u8,
    /// Foot disc's entity identifier passed to [`DiscPushSolver`].
    pub foot_id: EntityId,
    /// Struck target's entity identifier.
    pub target_id: EntityId,
    /// Canonical contact record (`a <= b`).
    pub record: ContactRecord,
    /// Foot touchdown impact speed, m/s.
    pub impact_speed: f32,
    /// Floor layer of the stomp.
    pub layer: u32,
}

impl StateHash for StompContact {
    fn hash_into(&self, mix: &mut Mix) {
        mix_entity_id(mix, self.walker_id);
        mix.u64(u64::from(self.leg));
        mix_entity_id(mix, self.foot_id);
        mix_entity_id(mix, self.target_id);
        mix_record(mix, &self.record);
        self.impact_speed.hash_into(mix);
        mix.u64(u64::from(self.layer));
    }
}

/// Output of one [`resolve_foot_contacts`] pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FootContactResult {
    /// Pair counters from [`DiscPushSolver::step`].
    pub stats: DiscPushStats,
    /// Disc push records involving walker feet and targets, sorted by `(a, b)`.
    pub push_records: Vec<ContactRecord>,
    /// Crush records from [`DiscPushSolver::crush`] (fast hulls running over walker feet or
    /// target foot characters).
    pub crush_records: Vec<ContactRecord>,
    /// Touchdown stomp contacts sorted by `(walker_id, leg, target_id)`.
    pub stomps: Vec<StompContact>,
    /// Mean horizontal displacement applied to the walker's feet during the disc push pass.
    pub body_push_delta: [f32; 3],
}

impl StateHash for FootContactResult {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.stats.overlapping));
        mix.u64(u64::from(self.stats.pushed));
        mix.u64(u64::from(self.stats.energy_limited));
        mix.u64(self.push_records.len() as u64);
        for r in &self.push_records {
            mix_record(mix, r);
        }
        mix.u64(self.crush_records.len() as u64);
        for r in &self.crush_records {
            mix_record(mix, r);
        }
        mix.u64(self.stomps.len() as u64);
        for s in &self.stomps {
            s.hash_into(mix);
        }
        self.body_push_delta.hash_into(mix);
    }
}

fn mix_entity_id(mix: &mut Mix, id: EntityId) {
    mix.u64(u64::from(id.index));
    mix.u64(u64::from(id.generation));
}

fn mix_record(mix: &mut Mix, r: &ContactRecord) {
    mix_entity_id(mix, r.a);
    mix_entity_id(mix, r.b);
    r.normal.hash_into(mix);
    r.point.hash_into(mix);
    r.penetration.hash_into(mix);
    r.closing_speed.hash_into(mix);
    r.normal_impulse.hash_into(mix);
}

/// Derive a deterministic synthetic [`EntityId`] for leg `leg` of `walker_id` when the caller does
/// not supply explicit per-leg ids.
///
/// Reserves the top bit (`0x8000_0000`) and encodes `(walker_id.index << 4) | (leg & 0xF)`, keeping
/// the generation unchanged so foot ids never collide with ordinary low entity indices and never
/// equal index `0`.
#[inline]
#[must_use]
pub const fn foot_disc_id(walker_id: EntityId, leg: u8) -> EntityId {
    let idx = 0x8000_0000 | ((walker_id.index & 0x07ff_ffff) << 4) | ((leg as u32) & 0x0f);
    EntityId {
        index: idx,
        generation: walker_id.generation,
    }
}

/// Build one [`DiscBody`] with [`DiscRole::Foot`] for each active leg of `state`, appending to
/// `out` in leg order `0..legs`.
pub fn build_foot_discs(
    walker_id: EntityId,
    state: &WalkerGaitState,
    params: &FootContactParams,
    age_ticks: u64,
    foot_ids: Option<&[EntityId; MAX_LEGS]>,
    out: &mut Vec<DiscBody>,
) {
    let legs = state.leg_count();
    for i in 0..legs {
        let foot = &state.feet[i];
        let id = match foot_ids {
            Some(ids) => ids[i],
            None => foot_disc_id(walker_id, i as u8),
        };
        let mut body =
            DiscBody::new(id, foot.position, state.velocity, params.foot_radius[i]).with_role(DiscRole::Foot);
        body.airborne = !foot.planted || state.airborne;
        body.parked = match params.disc_mode {
            FootDiscMode::PlantedAnchor => foot.planted && !state.airborne,
            FootDiscMode::Dynamic => false,
        };
        body.layer = foot.layer;
        body.layers = params.foot_layers;
        body.age_ticks = age_ticks;
        out.push(body);
    }
}

/// Resolve walker foot pushes, crush checks, and touchdown stomp impacts against `targets` using
/// [`DiscPushSolver`] and [`DiscRole::Foot`] (ADR-14454).
///
/// # Exact operation order
///
/// 1. Project every active leg of `state` into a [`DiscBody`] with [`DiscRole::Foot`] via
///    [`build_foot_discs`].
/// 2. Combine foot discs and `targets` into one slice sorted in ascending [`EntityId`] order,
///    preserving each entry's origin slot (`Foot(leg)` or `Target(idx)`).
/// 3. Run [`DiscPushSolver::crush`] over the pre-push combined slice (vetoing self-foot pairs,
///    airborne bodies, and mismatched floors, and forwarding every other pair to `allow`) so fast
///    hulls report crush contacts against grounded feet before separation alters velocities.
/// 4. Run [`DiscPushSolver::step`] with an allow filter that vetoes self-foot pairs belonging to
///    this walker and forwards every other pair to `allow`.
/// 5. Write updated `pos` and `vel` back to `targets`, and accumulate mean horizontal displacement
///    on walker feet as `body_push_delta`.
/// 6. For each touchdown event in `step_events` whose `impact_speed >= foot_params.stomp_min_speed`,
///    scan `targets` in ascending `EntityId` order for overlaps within
///    `foot_radius + target.radius + stomp_reach_extra_m` horizontally and `stomp_layer_gap_m`
///    vertically that pass [`DiscPushParams::floor`], [`DiscPushParams::filter`], and `allow`,
///    emitting a [`StompContact`] carrying the canonical [`ContactRecord`].
/// 7. If [`FootContactParams::feedback`] is [`FootPushFeedback::ShiftBody`], apply
///    `body_push_delta` to `state.position` and planted feet.
#[expect(
    clippy::too_many_arguments,
    reason = "contact resolution takes solver, params, walker state, step events, targets and filter hook"
)]
pub fn resolve_foot_contacts<M: DetMath>(
    solver: &DiscPushSolver<M>,
    disc_params: &DiscPushParams,
    foot_params: &FootContactParams,
    walker_id: EntityId,
    state: &mut WalkerGaitState,
    step_events: &[FootStepEvent],
    targets: &mut [DiscBody],
    age_ticks: u64,
    foot_ids: Option<&[EntityId; MAX_LEGS]>,
    allow: &mut DiscAllow<'_>,
) -> FootContactResult {
    let _span = tracing::trace_span!(
        "gait_resolve_foot_contacts",
        legs = state.leg_count(),
        targets = targets.len()
    )
    .entered();

    let legs = state.leg_count();
    let mut foot_discs = Vec::with_capacity(legs);
    build_foot_discs(
        walker_id,
        state,
        foot_params,
        age_ticks,
        foot_ids,
        &mut foot_discs,
    );

    let mut foot_id_set = [EntityId {
        index: 0,
        generation: 0,
    }; MAX_LEGS];
    let mut foot_orig_pos = [[0.0_f32; 3]; MAX_LEGS];
    for i in 0..legs {
        foot_id_set[i] = foot_discs[i].id;
        foot_orig_pos[i] = foot_discs[i].pos;
    }

    #[derive(Clone, Copy)]
    enum Origin {
        Foot(usize),
        Target(usize),
    }

    let target_pre_pos: Vec<[f32; 3]> = targets.iter().map(|t| t.pos).collect();
    let total = legs + targets.len();
    let mut indexed: Vec<(EntityId, Origin, DiscBody)> = Vec::with_capacity(total);
    for (leg, &disc) in foot_discs.iter().enumerate() {
        indexed.push((disc.id, Origin::Foot(leg), disc));
    }
    for (idx, &disc) in targets.iter().enumerate() {
        indexed.push((disc.id, Origin::Target(idx), disc));
    }
    indexed.sort_by_key(|entry| entry.0);

    let mut combined: Vec<DiscBody> = indexed.iter().map(|entry| entry.2).collect();
    let is_walker_foot = |id: EntityId| -> bool { foot_id_set[..legs].contains(&id) };

    let mut crush_records = Vec::new();
    solver.crush(
        disc_params,
        &combined,
        &mut |hull, foot| {
            if is_walker_foot(hull.id) && is_walker_foot(foot.id) {
                return false;
            }
            if hull.airborne || foot.airborne || disc_params.floor.apart(hull, foot) {
                return false;
            }
            allow(hull, foot)
        },
        &mut crush_records,
    );

    let mut push_records = Vec::new();
    let stats = solver.step(
        disc_params,
        &mut combined,
        &mut |a, b| {
            if is_walker_foot(a.id) && is_walker_foot(b.id) {
                return false;
            }
            allow(a, b)
        },
        &mut push_records,
    );

    let mut sum_dx = 0.0_f32;
    let mut sum_dz = 0.0_f32;
    let mut moved_feet = 0_u32;
    for (entry, body) in indexed.iter().zip(combined.iter()) {
        match entry.1 {
            Origin::Target(idx) => {
                targets[idx].pos = body.pos;
                targets[idx].vel = body.vel;
            }
            Origin::Foot(leg) => {
                let dx = body.pos[0] - foot_orig_pos[leg][0];
                let dz = body.pos[2] - foot_orig_pos[leg][2];
                if dx != 0.0 || dz != 0.0 {
                    sum_dx += dx;
                    sum_dz += dz;
                    moved_feet += 1;
                }
            }
        }
    }
    let body_push_delta = if moved_feet > 0 {
        let inv = 1.0 / moved_feet as f32;
        [canon_zero(sum_dx * inv), 0.0, canon_zero(sum_dz * inv)]
    } else {
        [0.0, 0.0, 0.0]
    };

    // Build canonical sorted target order for touchdown stomp detection against pre-push poses.
    let mut target_order: Vec<usize> = (0..targets.len()).collect();
    target_order.sort_by_key(|&idx| targets[idx].id);

    let mut stomps = Vec::new();
    for ev in step_events {
        if !ev.is_touchdown() || ev.impact_speed < foot_params.stomp_min_speed {
            continue;
        }
        let leg = usize::from(ev.leg);
        if leg >= legs {
            continue;
        }
        let foot_body = foot_discs[leg];
        for &t_idx in &target_order {
            let target = &targets[t_idx];
            if target.role == DiscRole::Building {
                continue;
            }
            let pre_pos = target_pre_pos[t_idx];
            let pre_target = DiscBody {
                pos: pre_pos,
                ..*target
            };
            if disc_params.floor.apart(&foot_body, &pre_target) {
                continue;
            }
            if !disc_params.filter.passes(
                foot_body.layers,
                pre_target.layers,
                foot_body.age_ticks,
                pre_target.age_ticks,
            ) {
                continue;
            }
            let dy = (ev.position[1] - pre_pos[1]).abs();
            if dy > foot_params.stomp_layer_gap_m {
                continue;
            }
            let dx = pre_pos[0] - ev.position[0];
            let dz = pre_pos[2] - ev.position[2];
            let dist_sq = dx * dx + dz * dz;
            let reach = ev.foot_radius + target.radius + foot_params.stomp_reach_extra_m;
            if dist_sq > reach * reach {
                continue;
            }
            if !allow(&foot_body, &pre_target) {
                continue;
            }
            let dist = DetMath::sqrt(&solver.math, dist_sq);
            let (nx, nz) = if dist > disc_params.degenerate_dist_m {
                (dx / dist, dz / dist)
            } else {
                (0.0, 0.0)
            };
            let penetration = reach - dist;
            let (lo, hi, normal) = if foot_body.id <= target.id {
                (foot_body.id, target.id, Vec3::new(nx, -1.0, nz))
            } else {
                (target.id, foot_body.id, Vec3::new(-nx, 1.0, -nz))
            };
            let record = ContactRecord {
                a: lo,
                b: hi,
                normal,
                point: Vec3::new(ev.position[0], ev.position[1], ev.position[2]),
                penetration,
                closing_speed: ev.impact_speed,
                normal_impulse: 0.0,
            };
            stomps.push(StompContact {
                walker_id,
                leg: ev.leg,
                foot_id: foot_body.id,
                target_id: target.id,
                record,
                impact_speed: ev.impact_speed,
                layer: ev.layer,
            });
        }
    }
    stomps.sort_by_key(|s| (s.walker_id, s.leg, s.target_id));

    if foot_params.feedback == FootPushFeedback::ShiftBody
        && (body_push_delta[0] != 0.0 || body_push_delta[2] != 0.0)
    {
        state.position[0] += body_push_delta[0];
        state.position[2] += body_push_delta[2];
        for foot in &mut state.feet[..legs] {
            if foot.planted {
                foot.position[0] += body_push_delta[0];
                foot.position[2] += body_push_delta[2];
            }
        }
    }

    FootContactResult {
        stats,
        push_records,
        crush_records,
        stomps,
        body_push_delta,
    }
}

/// Append a [`FootContactResult`]'s disc push contacts, crush contacts, and touchdown stomps into
/// the tick's unified [`TickEvents`] stream (ADR-14588).
pub fn push_gait_disc_events(events: &mut TickEvents, result: &FootContactResult) {
    for r in result.push_records.iter().filter(|r| r.closing_speed > 0.0) {
        events.push_pair(EventKind::Hit, EventSource::Disc, DISC_FEATURE_FOOT_CONTACT, *r);
    }
    for r in &result.crush_records {
        events.push_pair(EventKind::Hit, EventSource::Disc, DISC_FEATURE_CRUSH, *r);
    }
    for stomp in &result.stomps {
        events.push_pair(
            EventKind::ControllerContact,
            EventSource::Disc,
            DISC_FEATURE_FOOT_STOMP,
            stomp.record,
        );
    }
}
