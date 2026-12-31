// SPDX-License-Identifier: MPL-2.0
//! Contact-lead drawn pose blending for remote entities (ADR-17379).
//!
//! A client draws its own locally controlled entity from client prediction at `own_tick` while
//! drawing remote entities from the interpolation buffer `6..=17` ticks in the past. When the
//! local entity contacts or shoves a remote entity, both the authoritative server and the client's
//! predicted world keep the hulls apart, yet the drawn picture places the lagged remote hull
//! inside the predicted local hull.
//!
//! This module blends the **drawn pose only** (never the simulation) of a remote entity flagged as
//! in or approaching contact between its interpolated snapshot pose (`weight == 0.0`) and a
//! caller-supplied predicted pose (`weight == 1.0`):
//!
//! - Entities that are never flagged take the existing interpolation path unchanged and produce
//!   bit-identical poses and view ticks.
//! - Blend-in completes before the hulls meet (either directly following a caller's continuous
//!   approach ramp from [`contact_approach_weight`], or slewed linearly over
//!   [`ContactLeadConfig::blend_in_ticks`]).
//! - Blend-out decays continuously over the usual prediction correction time
//!   ([`ContactLeadConfig::blend_out_half_life_ms`] capped by
//!   [`ContactLeadConfig::max_correction_speed_mps`]) using fixed-order scalar IEEE arithmetic so
//!   releasing contact never pops the drawn pose back to the interpolation buffer.
//! - Lag compensation receives the exact tick the entity was actually drawn at:
//!   `interp_tick + (predicted_tick - interp_tick) * effective_weight`, bounded on the server by
//!   [`bounded_view_time_with_lead`].

use std::collections::BTreeMap;

use glam::Vec3;
// The `Resource` derive emits `bevy_ecs::` paths; the prelude re-exports the crate under that name.
#[cfg(feature = "ecs")]
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde::{Deserialize, Serialize};

use super::{ExternalError, ViewTickLimits};
use crate::model::NetTick;
use crate::predict_driver::{correction_step_m, max_correction_step_for, smoothing_keep};
use crate::snapshot_delta::FieldValue;

/// Default simulation rate used to convert `ExternalInterpolator::advance(ticks)` into
/// milliseconds for blend-out smoothing.
pub const DEFAULT_CONTACT_LEAD_TICK_HZ: f64 = 60.0;

/// Default blend-out half-life in milliseconds, matching `PredictionSettings::smooth_half_life_ms`.
pub const DEFAULT_CONTACT_BLEND_OUT_HALF_LIFE_MS: f64 = 40.0;

/// Default maximum blend-out correction speed in meters per second, matching
/// `DEFAULT_MAX_CORRECTION_SPEED_MPS`.
pub const DEFAULT_CONTACT_MAX_CORRECTION_SPEED_MPS: f32 = crate::settings::DEFAULT_MAX_CORRECTION_SPEED_MPS;

/// Residual weight threshold below which a decaying lead finishes cleanly to its target so an
/// entity returns to the unled fast path in finite time.
const LEAD_FINISH_EPSILON: f32 = 1e-4;

/// Configuration for contact-lead drawn pose blending (`ExternalInterpolator::lead` and ECS
/// `NetContactLead`, ADR-17379).
///
/// Going in (`target > weight`), `blend_in_ticks == 0.0` (the default) follows the caller's target
/// weight directly so a continuous approach weight from [`contact_approach_weight`] applies on the
/// same frame with no lag; a positive `blend_in_ticks` limits upward steps to `dt_ticks /
/// blend_in_ticks`. Coming out (`target < weight`), weight decays using `blend_out_half_life_ms`
/// and `max_correction_speed_mps`, matching the client prediction correction bound.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContactLeadConfig {
    /// Simulation ticks per second used to convert tick deltas into milliseconds for blend-out
    /// smoothing (must be finite and `> 0.0`).
    pub tick_hz: f64,
    /// Ticks over which a step `0.0 -> 1.0` blends in (`0.0` = follow caller's upward weight
    /// immediately; must be finite and `>= 0.0`).
    pub blend_in_ticks: f64,
    /// Half-life of blend-out decay in milliseconds (`0.0` = finish in one step; default `40.0`,
    /// matching `PredictionSettings::smooth_half_life_ms`).
    pub blend_out_half_life_ms: f64,
    /// Fastest the drawn position moves back toward the interpolated pose during blend-out, in
    /// meters per second (`0.0` disables the speed cap; default `5.0`, matching
    /// `DEFAULT_MAX_CORRECTION_SPEED_MPS`).
    pub max_correction_speed_mps: f32,
}

impl Default for ContactLeadConfig {
    fn default() -> Self {
        Self {
            tick_hz: DEFAULT_CONTACT_LEAD_TICK_HZ,
            blend_in_ticks: 0.0,
            blend_out_half_life_ms: DEFAULT_CONTACT_BLEND_OUT_HALF_LIFE_MS,
            max_correction_speed_mps: DEFAULT_CONTACT_MAX_CORRECTION_SPEED_MPS,
        }
    }
}

impl ContactLeadConfig {
    /// Validates every field. Refused fields are named in [`ExternalError::InvalidConfig`].
    pub fn validate(&self) -> Result<(), ExternalError> {
        if !self.tick_hz.is_finite() || self.tick_hz <= 0.0 {
            return Err(ExternalError::InvalidConfig {
                field: "contact_lead.tick_hz",
                message: "tick_hz must be finite and > 0".to_owned(),
            });
        }
        if !self.blend_in_ticks.is_finite() || self.blend_in_ticks < 0.0 {
            return Err(ExternalError::InvalidConfig {
                field: "contact_lead.blend_in_ticks",
                message: "blend_in_ticks must be finite and >= 0".to_owned(),
            });
        }
        if !self.blend_out_half_life_ms.is_finite() || self.blend_out_half_life_ms < 0.0 {
            return Err(ExternalError::InvalidConfig {
                field: "contact_lead.blend_out_half_life_ms",
                message: "blend_out_half_life_ms must be finite and >= 0".to_owned(),
            });
        }
        if !self.max_correction_speed_mps.is_finite() || self.max_correction_speed_mps < 0.0 {
            return Err(ExternalError::InvalidConfig {
                field: "contact_lead.max_correction_speed_mps",
                message: "max_correction_speed_mps must be finite and >= 0".to_owned(),
            });
        }
        Ok(())
    }

    /// Milliseconds per simulation tick.
    #[must_use]
    pub fn ms_per_tick(&self) -> f64 {
        let hz = if self.tick_hz.is_finite() && self.tick_hz > 0.0 {
            self.tick_hz
        } else {
            DEFAULT_CONTACT_LEAD_TICK_HZ
        };
        1000.0 / hz
    }
}

/// Cumulative and live counters for contact-lead drawn pose blending (ADR-17379).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct ContactLeadStats {
    /// Remote entities currently carrying an active contact-lead state (weight or target > 0).
    pub active_entities: u32,
    /// Total times an entity entered contact lead from the unled state.
    pub lead_entries: u64,
    /// Total times an entity completed blend-out back to the unled state.
    pub lead_exits: u64,
    /// Total drawn samples blended toward a predicted pose (`effective_weight > 0`).
    pub blended_samples: u64,
    /// Total drawn samples that took the bit-identical unled interpolation path.
    pub unled_samples: u64,
    /// Largest single-frame correction displacement during blend-out, in meters.
    pub max_blend_out_step_m: f32,
    /// Highest effective lead weight among currently active entities (`0.0` when none).
    pub max_active_weight: f32,
}

/// Live contact-lead status of one remote entity (exposed by `net.drawn_contact`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ContactLeadEntityReport {
    /// Replicated network id (`NetId::0`) of the remote entity.
    pub net_id: u32,
    /// Current effective blend weight in `[0.0, 1.0]`.
    pub weight: f32,
    /// Target blend weight in `[0.0, 1.0]`.
    pub target: f32,
    /// Exact fractional server tick drawn on the last sample (reported for lag compensation).
    pub drawn_tick: Option<f64>,
    /// Interpolated snapshot tick before contact-lead blending.
    pub interp_tick: Option<f64>,
    /// Predicted tick blended toward.
    pub predicted_tick: Option<f64>,
}

/// Point-in-time snapshot of an interpolator's contact-lead state, published into
/// [`NetContactLeadStats`] for the `net.drawn_contact` agent method.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContactLeadSnapshot {
    /// Active blending configuration.
    pub config: ContactLeadConfig,
    /// Counters.
    pub stats: ContactLeadStats,
    /// Currently active entities, sorted by `net_id`.
    pub entities: Vec<ContactLeadEntityReport>,
}

/// One published [`ContactLeadSnapshot`] in [`NetContactLeadStats`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ContactLeadStatsEntry {
    /// Game tick at which this snapshot was published.
    pub tick: u32,
    /// Total publishes for this label (1 on first publish).
    pub publishes: u64,
    /// The snapshot.
    pub snapshot: ContactLeadSnapshot,
}

/// Contact-lead stats an external-simulation client publishes for agents (`net.drawn_contact`,
/// ADR-17379). An ECS resource with the `ecs` feature; a plain value without.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "ecs", derive(Resource))]
pub struct NetContactLeadStats {
    entries: BTreeMap<String, ContactLeadStatsEntry>,
}

impl NetContactLeadStats {
    /// Maximum distinct labels stored; a new label past this cap is refused while existing labels
    /// still refresh.
    pub const MAX_LABELS: usize = 16;

    /// Stores `snapshot` under `label` at `tick`. Returns `false` for a new label once
    /// [`Self::MAX_LABELS`] labels are already stored.
    pub fn publish(&mut self, label: &str, tick: NetTick, snapshot: ContactLeadSnapshot) -> bool {
        if let Some(entry) = self.entries.get_mut(label) {
            entry.tick = tick.0;
            entry.publishes += 1;
            entry.snapshot = snapshot;
            return true;
        }
        if self.entries.len() >= Self::MAX_LABELS {
            return false;
        }
        self.entries.insert(
            label.to_owned(),
            ContactLeadStatsEntry {
                tick: tick.0,
                publishes: 1,
                snapshot,
            },
        );
        true
    }

    /// The newest snapshot for `label`.
    pub fn get(&self, label: &str) -> Option<&ContactLeadStatsEntry> {
        self.entries.get(label)
    }

    /// Every published snapshot, sorted by label.
    pub fn entries(&self) -> &BTreeMap<String, ContactLeadStatsEntry> {
        &self.entries
    }

    /// Removes `label`; returns `false` if absent.
    pub fn remove(&mut self, label: &str) -> bool {
        self.entries.remove(label).is_some()
    }
}

/// Computes a continuous contact-approach lead weight in `[0.0, 1.0]` from predicted hull
/// separation, closing speed, the remote entity's lag offset, and the tick gap between the local
/// predicted entity and the remote interpolation buffer (ADR-17379).
///
/// The ramp begins at `full_at_m + ramp_m` and reaches `1.0` at `full_at_m` (one tick of closing
/// distance, at least `0.05 m`) so the remote entity is fully aligned with its predicted pose
/// **before** the two hulls meet:
///
/// - `gap_s = max(tick_gap, 0) / tick_hz`
/// - `full_at_m = max(max(closing_speed_mps, 0) / tick_hz, 0.05)`
/// - `ramp_m = max(max(closing_speed_mps, 0) * gap_s, lag_offset_m, 0.5)`
///
/// `lag_offset_m` is the distance between the remote entity's interpolated and predicted positions
/// (`ExternalInterpolator::lag_offset_m`, or `contact_lag_offset_m` on the ECS path). A weight `w`
/// draws the entity `(1 - w) * lag_offset_m` away from its predicted pose, and a ramp at least that
/// long keeps this below `separation_m`, so the drawn hulls cannot overlap where the predicted ones
/// do not. Closing speed alone cannot give that bound: it is near zero while two bodies move
/// together (a shove), which is when the lag offset is largest. The offset covers translation; for a
/// hull that also turns fast, add its radius times the heading difference in radians.
///
/// Any non-finite argument returns `0.0`.
#[must_use]
pub fn contact_approach_weight(
    separation_m: f32,
    closing_speed_mps: f32,
    lag_offset_m: f32,
    tick_gap: f64,
    tick_hz: f64,
) -> f32 {
    if !separation_m.is_finite()
        || !closing_speed_mps.is_finite()
        || !lag_offset_m.is_finite()
        || !tick_gap.is_finite()
        || !tick_hz.is_finite()
        || tick_hz <= 0.0
    {
        return 0.0;
    }
    let close = closing_speed_mps.max(0.0);
    let gap_s = (tick_gap.max(0.0) / tick_hz) as f32;
    let step_s = (1.0 / tick_hz) as f32;
    let full_at_m = (close * step_s).max(0.05);
    if separation_m <= full_at_m {
        return 1.0;
    }
    let ramp_m = (close * gap_s).max(lag_offset_m).max(0.5);
    let start_m = full_at_m + ramp_m;
    if separation_m >= start_m {
        return 0.0;
    }
    ((start_m - separation_m) / ramp_m).clamp(0.0, 1.0)
}

/// Bounds a client's reported per-target drawn tick for server-side lag compensation when a target
/// may have been drawn ahead of `playback_tick` via contact-lead blending (ADR-17379).
///
/// Unlike [`super::bounded_view_time`], which uses symmetric `limits.max_hold_ticks` on both sides
/// of `playback_tick`, a contact-led target is drawn **ahead** of `playback_tick` (up to the local
/// entity's predicted tick, which is at or behind `now` when the shot arrives on the server) and
/// never further in the past. This helper therefore keeps the backward clamp at
/// `(playback - max_hold_ticks).max(oldest)` so backward rewind is never widened, while allowing
/// forward lead up to `(playback + max(max_hold_ticks, max_lead_ticks)).min(now)`.
///
/// When `max_lead_ticks <= limits.max_hold_ticks` (including `0.0`), the result is bit-identical
/// to [`super::bounded_view_time`]. Non-finite `max_lead_ticks` or negative values count as `0.0`.
#[must_use]
pub fn bounded_view_time_with_lead(
    view_tick: f64,
    playback_tick: f64,
    now: u64,
    limits: ViewTickLimits,
    max_lead_ticks: f64,
) -> regia_detsim::history::HitTime {
    let limit = |x: f64| if x.is_finite() { x.max(0.0) } else { 0.0 };
    let now_f = now as f64;
    let oldest = (now_f - limit(limits.max_rewind_ticks)).max(0.0);
    let playback = if playback_tick.is_finite() {
        playback_tick.clamp(oldest, now_f)
    } else {
        now_f
    };
    let back = limit(limits.max_hold_ticks);
    let forward = back.max(limit(max_lead_ticks));
    let view = if view_tick.is_finite() {
        view_tick
    } else {
        playback
    };
    let view = view.clamp((playback - back).max(oldest), (playback + forward).min(now_f));
    let whole = view.floor();
    let frac = (view - whole) as f32;
    let tick = whole as u64;
    regia_detsim::history::HitTime::new(tick, frac).unwrap_or(regia_detsim::history::HitTime::at(tick + 1))
}

/// Per-entity internal contact-lead state inside `ExternalInterpolator`.
#[derive(Debug, Clone)]
pub(super) struct LeadEntry {
    pub weight: f32,
    pub target: f32,
    pub prev_weight: f32,
    pub last_step_ms: f64,
    pub last_step_distance_m: Option<f32>,
    pub last_distance_m: Option<f32>,
    pub last_predicted: Option<(f64, Vec<FieldValue>)>,
    pub last_interp_tick: Option<f64>,
    pub last_predicted_tick: Option<f64>,
    pub last_drawn_tick: Option<f64>,
}

impl LeadEntry {
    pub(super) fn new(target: f32, immediate_in: bool) -> Self {
        let weight = if immediate_in { target } else { 0.0 };
        Self {
            weight,
            target,
            prev_weight: weight,
            last_step_ms: 0.0,
            last_step_distance_m: None,
            last_distance_m: None,
            last_predicted: None,
            last_interp_tick: None,
            last_predicted_tick: None,
            last_drawn_tick: None,
        }
    }
}

/// Sanitizes a caller-provided blend weight into `[0.0, 1.0]` (`NaN`/inf/neg -> `0.0`).
#[inline]
pub(crate) fn sanitize_weight(weight: f32) -> f32 {
    if weight.is_finite() {
        weight.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Advances a contact-lead weight upward (`target > weight`) over `dt_ticks`.
#[inline]
pub(crate) fn step_lead_weight_up(weight: f32, target: f32, dt_ticks: f64, cfg: &ContactLeadConfig) -> f32 {
    if target <= weight {
        return weight;
    }
    if !cfg.blend_in_ticks.is_finite() || cfg.blend_in_ticks <= 0.0 {
        return target;
    }
    let dt = if dt_ticks.is_finite() {
        dt_ticks.max(0.0)
    } else {
        0.0
    };
    let dw = (dt / cfg.blend_in_ticks) as f32;
    (weight + dw).min(target)
}

/// Advances a contact-lead weight downward (`target < weight`) over `dt_ms` using the prediction
/// correction smoothing bound (`smoothing_keep` + `correction_step_m`). Returns `(new_weight,
/// step_m)` where `step_m` is the correction displacement in meters (`0.0` when `distance_m` is
/// absent or tiny).
pub(crate) fn step_lead_weight_down(
    weight: f32,
    target: f32,
    dt_ms: f64,
    distance_m: Option<f32>,
    cfg: &ContactLeadConfig,
) -> (f32, f32) {
    if target >= weight {
        return (weight, 0.0);
    }
    let dt = if dt_ms.is_finite() { dt_ms.max(0.0) } else { 0.0 };
    if dt <= 0.0 {
        return (weight, 0.0);
    }
    let rem_w = weight - target;
    let keep = smoothing_keep(dt, cfg.blend_out_half_life_ms);
    let cap = if keep > 0.0 {
        max_correction_step_for(cfg.max_correction_speed_mps, dt)
    } else {
        None
    };
    if let Some(d) = distance_m.filter(|d| d.is_finite() && *d > 1e-6) {
        let rem_dist = rem_w * d;
        let step_m = correction_step_m(rem_dist, keep, cap);
        let mut dw = (step_m / d).min(rem_w);
        if rem_w - dw < LEAD_FINISH_EPSILON && rem_dist <= cap.unwrap_or(f32::INFINITY) {
            dw = rem_w;
        }
        let new_w = (weight - dw).max(target);
        let actual_step = (weight - new_w) * d;
        (new_w, actual_step)
    } else {
        let mut dw = if keep > 0.0 { rem_w * (1.0 - keep) } else { rem_w };
        if rem_w - dw < LEAD_FINISH_EPSILON {
            dw = rem_w;
        }
        let new_w = (weight - dw).max(target);
        (new_w, 0.0)
    }
}

/// Blends one field from interpolated `a` toward predicted `b` at weight `w` in `(0.0, 1.0]`, using
/// fixed-order scalar IEEE arithmetic and falling back to `a` if `b` is non-finite.
pub(super) fn blend_drawn_field(a: FieldValue, b: FieldValue, w: f32, angle: bool) -> FieldValue {
    match (a, b) {
        (FieldValue::F32(x), FieldValue::F32(y)) => {
            if !y.is_finite() {
                return FieldValue::F32(x);
            }
            if w >= 1.0 {
                return FieldValue::F32(if angle { crate::orient::wrap_angle(y) } else { y });
            }
            if angle {
                FieldValue::F32(crate::orient::blend_angle(x, y, w))
            } else {
                FieldValue::F32(x + (y - x) * w)
            }
        }
        (FieldValue::Vec3(x), FieldValue::Vec3(y)) => {
            if !y.is_finite() {
                return FieldValue::Vec3(x);
            }
            if w >= 1.0 {
                return FieldValue::Vec3(y);
            }
            FieldValue::Vec3(Vec3::new(
                x.x + (y.x - x.x) * w,
                x.y + (y.y - x.y) * w,
                x.z + (y.z - x.z) * w,
            ))
        }
        (FieldValue::Quat(x), FieldValue::Quat(y)) => {
            if !y.is_finite() || y.length_squared() <= 0.0 {
                return FieldValue::Quat(x);
            }
            if w >= 1.0 {
                return FieldValue::Quat(crate::orient::blend_rotation(x, y, 1.0));
            }
            FieldValue::Quat(crate::orient::blend_rotation(x, y, w))
        }
        (x, y) => {
            if w >= 0.5 {
                y
            } else {
                x
            }
        }
    }
}

/// Scalar Euclidean distance between two `Vec3` values in fixed left-to-right IEEE evaluation
/// order (bit-identical across x86_64 and aarch64).
#[inline]
pub(crate) fn scalar_distance(a: Vec3, b: Vec3) -> Option<f32> {
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let dz = b.z - a.z;
    let d2 = dx * dx + dy * dy + dz * dz;
    d2.is_finite().then(|| d2.sqrt())
}

/// Computes the position separation in meters between `interp` and `pred` at `pos_field`.
pub(super) fn field_position_distance(
    interp: &[FieldValue],
    pred: &[FieldValue],
    pos_field: Option<usize>,
) -> Option<f32> {
    let idx = pos_field?;
    match (interp.get(idx), pred.get(idx)) {
        (Some(FieldValue::Vec3(a)), Some(FieldValue::Vec3(b))) => scalar_distance(*a, *b),
        _ => None,
    }
}

/// Computes the drawn tick corresponding to blending `interp_tick` toward `pred_tick` at `w`.
#[inline]
pub(crate) fn blended_drawn_tick(interp_tick: f64, pred_tick: f64, w: f32) -> f64 {
    if !pred_tick.is_finite() || w <= 0.0 {
        interp_tick
    } else if w >= 1.0 {
        pred_tick
    } else {
        interp_tick + (pred_tick - interp_tick) * f64::from(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approach_weight_reaches_one_before_contact_and_zero_when_far() {
        let hz = 60.0;
        let gap = 12.0; // 200 ms gap
        let close = 20.0; // 20 m/s -> 4 m ramp, full at 0.333 m
        assert_eq!(contact_approach_weight(0.0, close, 0.0, gap, hz), 1.0);
        assert_eq!(contact_approach_weight(-0.1, close, 0.0, gap, hz), 1.0);
        assert_eq!(contact_approach_weight(0.3, close, 0.0, gap, hz), 1.0);
        let mid = contact_approach_weight(2.0, close, 0.0, gap, hz);
        assert!(mid > 0.4 && mid < 0.7, "expected mid ramp, got {mid}");
        assert_eq!(contact_approach_weight(5.0, close, 0.0, gap, hz), 0.0);
        // Non-finite inputs return 0.
        assert_eq!(contact_approach_weight(f32::NAN, close, 0.0, gap, hz), 0.0);
        assert_eq!(contact_approach_weight(0.0, f32::INFINITY, 0.0, gap, hz), 0.0);
        assert_eq!(contact_approach_weight(0.0, close, f32::NAN, gap, hz), 0.0);
        assert_eq!(contact_approach_weight(0.0, close, 0.0, gap, 0.0), 0.0);
    }

    #[test]
    fn approach_weight_never_pulls_a_shoved_body_back_past_its_separation() {
        // Two bodies moving together have no closing speed, so only the lag offset sizes the ramp.
        for lag_offset_m in [0.0_f32, 0.4, 1.5, 3.4, 7.0] {
            for closing in [-6.0_f32, 0.0, 0.5, 20.0] {
                for cm in 0..1000u16 {
                    let separation_m = f32::from(cm) * 0.01;
                    let w = contact_approach_weight(separation_m, closing, lag_offset_m, 12.0, 60.0);
                    let pulled_back_m = (1.0 - w) * lag_offset_m;
                    assert!(
                        pulled_back_m <= separation_m + 1e-5,
                        "lag {lag_offset_m} m closing {closing} m/s separation {separation_m} m: \
                         weight {w} draws the body {pulled_back_m} m back"
                    );
                }
            }
        }
    }

    #[test]
    fn blend_out_respects_correction_speed_cap_and_reaches_zero() {
        let cfg = ContactLeadConfig::default();
        let dt_ms = cfg.ms_per_tick();
        let cap_m = max_correction_step_for(cfg.max_correction_speed_mps, dt_ms).expect("cap");
        let dist = 2.5_f32;
        let mut w = 1.0_f32;
        let mut steps = 0u32;
        while w > 0.0 {
            let (next_w, step_m) = step_lead_weight_down(w, 0.0, dt_ms, Some(dist), &cfg);
            assert!(next_w < w, "weight must strictly decrease: {w} -> {next_w}");
            assert!(
                step_m <= cap_m + 1e-5,
                "blend-out step {step_m:.5} m exceeded cap {cap_m:.5} m"
            );
            w = next_w;
            steps += 1;
            assert!(steps < 120, "blend-out did not settle within 2 s");
        }
        assert_eq!(w, 0.0);
        assert!(
            steps >= 25,
            "expected smooth multi-frame blend-out, got {steps} steps"
        );
    }

    #[test]
    fn bounded_view_time_with_lead_allows_forward_lead_without_widening_past() {
        let limits = ViewTickLimits {
            max_rewind_ticks: 60.0,
            max_hold_ticks: 10.0,
        };
        let as_f64 = |t: regia_detsim::history::HitTime| t.tick as f64 + f64::from(t.frac);
        // Contact-led target drawn at tick 99 while playback is 82 (17 ticks ahead).
        let t = bounded_view_time_with_lead(99.0, 82.0, 100, limits, 24.0);
        assert_eq!(as_f64(t), 99.0);
        // Future tick past server `now` is still clamped to `now`.
        let future = bounded_view_time_with_lead(110.0, 82.0, 100, limits, 30.0);
        assert_eq!(as_f64(future), 100.0);
        // Backward hold is NOT widened past `max_hold_ticks` (82 - 10 = 72).
        let past = bounded_view_time_with_lead(50.0, 82.0, 100, limits, 24.0);
        assert_eq!(as_f64(past), 72.0);
        // When max_lead_ticks <= max_hold_ticks, matches bounded_view_time bit for bit.
        let a = bounded_view_time_with_lead(90.5, 82.0, 100, limits, 0.0);
        let b = super::super::bounded_view_time(90.5, 82.0, 100, limits);
        assert_eq!(a, b);
    }

    #[test]
    fn config_validation_rejects_bad_values() {
        assert!(ContactLeadConfig::default().validate().is_ok());
        for bad in [
            ContactLeadConfig {
                tick_hz: 0.0,
                ..Default::default()
            },
            ContactLeadConfig {
                blend_in_ticks: -1.0,
                ..Default::default()
            },
            ContactLeadConfig {
                blend_out_half_life_ms: f64::NAN,
                ..Default::default()
            },
            ContactLeadConfig {
                max_correction_speed_mps: -0.5,
                ..Default::default()
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }
}
