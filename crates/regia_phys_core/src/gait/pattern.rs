// SPDX-License-Identifier: MPL-2.0
//! Deterministic gait diagrams, preset constructors, and speed-switched pattern sets (ADR-15581).
//!
//! A [`GaitPattern`] specifies a periodic stride diagram for `1..=MAX_LEGS` feet. Foot `i`'s phase
//! at cycle position `cycle` is `wrap_unit(cycle + phase_offset[i])`: phase `0` is touchdown, the
//! foot is in stance while its phase is strictly below `duty_factor`, and it swings from lift-off
//! (phase `duty_factor`) back to `1.0`.
//!
//! Presets reproduce textbook locomotion diagrams (Wilson 1966 for hexapod tripod, ripple and
//! metachronal wave gaits; Hildebrand 1965 for quadruped walk, trot, pace and bound). Leg order
//! across all presets is pairs front to back, left before right (`0` front-left, `1` front-right,
//! ...).
//!
//! All arithmetic obeys the Strict lockstep rules: plain `f32` `+ - * /`, IEEE `floor`, and
//! sign-safe `det_min`/`det_max`/`det_clamp`. No heap allocations.

use crate::float::{canon_zero, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::GaitError;

/// Maximum number of legs a gait pattern can drive.
pub const MAX_LEGS: usize = 16;

/// Leg count of [`GaitPattern::tripod`], the six-leg alternating tripod.
pub const TRIPOD_LEGS: usize = 6;

/// Maximum number of patterns in a [`GaitPatternSet`].
pub const MAX_PATTERNS: usize = 4;

/// Lift-off times closer than this (in cycles) merge into one lift-off group, and at a beat
/// boundary a swing within this margin of its end lands before the next group lifts.
pub(crate) const EVENT_EPS: f32 = 1.0e-5;

/// Largest allowed duty-factor step between adjacent patterns in a [`GaitPatternSet`].
///
/// With phase offsets blended along the shorter arc around the unit circle (at most `0.5` cycles),
/// keeping adjacent duty factors within `0.5` guarantees every foot's phase advances monotonically
/// relative to lift-off during a pattern transition.
pub const MAX_DUTY_STEP: f32 = 0.5;

/// Copy `values` into a [`MAX_LEGS`] array, filling remaining entries with `fill`.
#[must_use]
pub fn leg_array<T: Copy, const N: usize>(values: [T; N], fill: T) -> [T; MAX_LEGS] {
    let mut out = [fill; MAX_LEGS];
    for (slot, value) in out.iter_mut().zip(values) {
        *slot = value;
    }
    out
}

/// A periodic gait diagram specifying per-foot phase offsets and duty factor.
///
/// Equality compares `legs`, `duty_factor`, and the active entries `phase_offset[..legs]` by exact
/// IEEE bit pattern, ignoring unused slots.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct GaitPattern {
    /// Number of feet driven (`1..=MAX_LEGS`).
    pub legs: u8,
    /// Per-foot phase offset in cycles, in `[0, 1)`; entries past `legs` are ignored.
    pub phase_offset: [f32; MAX_LEGS],
    /// Fraction of the stride cycle each foot spends in stance, in `(0, 1)`.
    pub duty_factor: f32,
}

impl PartialEq for GaitPattern {
    fn eq(&self, other: &Self) -> bool {
        let legs = usize::from(self.legs).min(MAX_LEGS);
        self.legs == other.legs
            && same_bits(&[self.duty_factor], &[other.duty_factor])
            && same_bits(&self.phase_offset[..legs], &other.phase_offset[..legs])
    }
}

impl Default for GaitPattern {
    fn default() -> Self {
        Self::tripod()
    }
}

impl GaitPattern {
    /// Build a validated pattern from explicit per-foot phase offsets and a duty factor.
    pub fn new(phase_offset: &[f32], duty_factor: f32) -> Result<Self, GaitError> {
        if phase_offset.is_empty() || phase_offset.len() > MAX_LEGS {
            return Err(GaitError::Pattern);
        }
        let mut offsets = [0.0; MAX_LEGS];
        offsets[..phase_offset.len()].copy_from_slice(phase_offset);
        let pattern = Self {
            legs: phase_offset.len() as u8,
            phase_offset: offsets,
            duty_factor,
        };
        pattern.validate()?;
        Ok(pattern)
    }

    /// Build a pattern from each foot's lift-off time in cycles (`lift[i]` in `[0, 1)`).
    fn from_lifts(lift: &[f32], duty_factor: f32) -> Self {
        let mut offsets = [0.0; MAX_LEGS];
        for (offset, &t) in offsets.iter_mut().zip(lift) {
            let mut value = duty_factor - t;
            if value < 0.0 {
                value += 1.0;
            }
            *offset = if value >= 1.0 - EVENT_EPS {
                0.0
            } else {
                canon_zero(value)
            };
        }
        Self {
            legs: lift.len() as u8,
            phase_offset: offsets,
            duty_factor,
        }
    }

    /// Validate that `legs` is in `1..=MAX_LEGS`, every active offset is finite in `[0, 1)`, and
    /// `duty_factor` is finite in `(0, 1)`.
    pub fn validate(&self) -> Result<(), GaitError> {
        let legs = usize::from(self.legs);
        if legs == 0
            || legs > MAX_LEGS
            || !self.duty_factor.is_finite()
            || self.duty_factor <= 0.0
            || self.duty_factor >= 1.0
            || self.phase_offset[..legs]
                .iter()
                .any(|o| !o.is_finite() || !(0.0..1.0).contains(o))
        {
            return Err(GaitError::Pattern);
        }
        Ok(())
    }

    /// Active leg count as `usize`, clamped to [`MAX_LEGS`].
    #[must_use]
    pub fn leg_count(&self) -> usize {
        usize::from(self.legs).min(MAX_LEGS)
    }

    /// Foot `leg`'s cycle phase at `cycle`: `wrap_unit(cycle + phase_offset[leg])`.
    #[must_use]
    pub fn foot_phase(&self, leg: usize, cycle: f32) -> f32 {
        let offset = self.phase_offset.get(leg).copied().unwrap_or(0.0);
        wrap_unit(cycle + offset)
    }

    /// True when foot `leg` is in stance at `cycle` (its phase is strictly below `duty_factor`).
    #[must_use]
    pub fn in_stance(&self, leg: usize, cycle: f32) -> bool {
        self.foot_phase(leg, cycle) < self.duty_factor
    }

    /// Six-leg alternating tripod (duty `0.5`): feet `[0, 3, 4]` lift together, then `[1, 2, 5]`.
    #[must_use]
    pub fn tripod() -> Self {
        Self::from_lifts(&[0.0, 0.5, 0.5, 0.0, 0.0, 0.5], 0.5)
    }

    /// Ripple gait for an even leg count in `4..=MAX_LEGS`: metachronal back-to-front wave on each
    /// side, right side offset half a cycle after left, duty factor `1 - 2 / legs`.
    pub fn ripple(legs: usize) -> Result<Self, GaitError> {
        if !(4..=MAX_LEGS).contains(&legs) || !legs.is_multiple_of(2) {
            return Err(GaitError::Pattern);
        }
        let pairs = legs / 2;
        let mut lift = [0.0; MAX_LEGS];
        for pair in 0..pairs {
            let t = (pairs - 1 - pair) as f32 / pairs as f32;
            lift[2 * pair] = t;
            lift[2 * pair + 1] = wrap_unit(t + 0.5);
        }
        let pattern = Self::from_lifts(&lift[..legs], 1.0 - 1.0 / pairs as f32);
        pattern.validate()?;
        Ok(pattern)
    }

    /// Metachronal wave gait for an even leg count in `2..=MAX_LEGS`: one foot swings at a time,
    /// left side back to front then right side back to front, duty factor `(legs - 1) / legs`.
    pub fn wave(legs: usize) -> Result<Self, GaitError> {
        if !(2..=MAX_LEGS).contains(&legs) || !legs.is_multiple_of(2) {
            return Err(GaitError::Pattern);
        }
        let pairs = legs / 2;
        let n = legs as f32;
        let mut lift = [0.0; MAX_LEGS];
        for pair in 0..pairs {
            let order = pairs - 1 - pair;
            lift[2 * pair] = order as f32 / n;
            lift[2 * pair + 1] = (pairs + order) as f32 / n;
        }
        let pattern = Self::from_lifts(&lift[..legs], (n - 1.0) / n);
        pattern.validate()?;
        Ok(pattern)
    }

    /// Quadruped lateral-sequence walk (duty `0.75`): left hind, left fore, right hind, right fore.
    #[must_use]
    pub fn quadruped_walk() -> Self {
        Self::from_lifts(&[0.25, 0.75, 0.0, 0.5], 0.75)
    }

    /// Quadruped trot (duty `0.5`): diagonal pairs alternate.
    #[must_use]
    pub fn trot() -> Self {
        Self::from_lifts(&[0.0, 0.5, 0.5, 0.0], 0.5)
    }

    /// Quadruped pace (duty `0.5`): lateral pairs alternate.
    #[must_use]
    pub fn pace() -> Self {
        Self::from_lifts(&[0.0, 0.5, 0.0, 0.5], 0.5)
    }

    /// Quadruped bound (duty `0.4`): fore pair then hind pair, with flight phases.
    #[must_use]
    pub fn bound() -> Self {
        Self::from_lifts(&[0.0, 0.0, 0.5, 0.5], 0.4)
    }

    /// Biped walk (duty `0.6`): left and right alternate with double-support overlap.
    #[must_use]
    pub fn biped_walk() -> Self {
        Self::from_lifts(&[0.0, 0.5], 0.6)
    }

    /// Blend from `self` toward `to` by `amount` in `[0, 1]`: linear duty factor, shortest-arc
    /// phase offsets around the unit circle.
    pub(crate) fn blend(&self, to: &Self, amount: f32) -> Self {
        let mut out = *to;
        out.duty_factor = self.duty_factor + (to.duty_factor - self.duty_factor) * amount;
        for i in 0..to.leg_count() {
            let delta = offset_delta(self.phase_offset[i], to.phase_offset[i]);
            out.phase_offset[i] = wrap_unit(self.phase_offset[i] + delta * amount);
        }
        out
    }
}

impl StateHash for GaitPattern {
    fn hash_into(&self, mix: &mut Mix) {
        let legs = self.leg_count();
        mix.u64(u64::from(self.legs));
        self.duty_factor.hash_into(mix);
        for &offset in &self.phase_offset[..legs] {
            offset.hash_into(mix);
        }
    }
}

impl DetState for GaitPattern {
    const STATE_TAG: [u8; 8] = *b"gaitpat\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let legs = self.leg_count();
        w.u8(self.legs);
        w.f32(self.duty_factor);
        for &offset in &self.phase_offset[..legs] {
            w.f32(offset);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let legs = r.u8()?;
        let n = usize::from(legs);
        if n == 0 || n > MAX_LEGS {
            return Err(DetStateError::BadValue {
                detail: format!("gait pattern leg count {legs} out of range 1..={MAX_LEGS}"),
            });
        }
        let duty_factor = r.f32()?;
        let mut phase_offset = [0.0; MAX_LEGS];
        for slot in phase_offset.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let pat = Self {
            legs,
            phase_offset,
            duty_factor,
        };
        pat.validate().map_err(|_| DetStateError::BadValue {
            detail: "invalid gait pattern fields".into(),
        })?;
        Ok(pat)
    }
}

/// Bit-exact float slice comparison.
fn same_bits(a: &[f32], b: &[f32]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

/// Signed shortest-arc delta from `from` to `to` around the unit cycle, in `(-0.5, 0.5]`.
pub(crate) fn offset_delta(from: f32, to: f32) -> f32 {
    let mut delta = to - from;
    if delta > 0.5 {
        delta -= 1.0;
    } else if delta <= -0.5 {
        delta += 1.0;
    }
    canon_zero(delta)
}

/// Wrap `value` into `[0, 1)` using IEEE `floor` and canonical `+0.0`.
pub(crate) fn wrap_unit(value: f32) -> f32 {
    let wrapped = value - value.floor();
    if wrapped >= 1.0 {
        0.0
    } else {
        canon_zero(det_max(wrapped, 0.0))
    }
}

/// Speed-selected gait patterns with hysteresis, ordered slowest first.
///
/// Pattern `k + 1` replaces pattern `k` once ground speed exceeds `switch_speeds[k] + hysteresis`,
/// and pattern `k` returns once speed drops below `switch_speeds[k] - hysteresis`. Transitions
/// blend phase offsets and duty factor smoothly over one stride cycle.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct GaitPatternSet {
    /// Active pattern count (`1..=MAX_PATTERNS`).
    pub count: u8,
    /// Patterns ordered slowest first; entries past `count` are ignored.
    pub patterns: [GaitPattern; MAX_PATTERNS],
    /// Transition ground speeds in m/s between neighboring patterns, strictly increasing; entries
    /// past `count - 1` are ignored.
    pub switch_speeds: [f32; MAX_PATTERNS - 1],
    /// Half-width in m/s of the hysteresis band around each switch speed, nonnegative.
    pub hysteresis: f32,
}

impl PartialEq for GaitPatternSet {
    fn eq(&self, other: &Self) -> bool {
        let count = usize::from(self.count).min(MAX_PATTERNS);
        let speeds = count.saturating_sub(1);
        self.count == other.count
            && same_bits(&[self.hysteresis], &[other.hysteresis])
            && self.patterns[..count] == other.patterns[..count]
            && same_bits(&self.switch_speeds[..speeds], &other.switch_speeds[..speeds])
    }
}

impl Default for GaitPatternSet {
    fn default() -> Self {
        Self::tripod()
    }
}

impl GaitPatternSet {
    /// Use a single pattern at every speed.
    #[must_use]
    pub fn single(pattern: GaitPattern) -> Self {
        Self {
            count: 1,
            patterns: [pattern; MAX_PATTERNS],
            switch_speeds: [0.0; MAX_PATTERNS - 1],
            hysteresis: 0.0,
        }
    }

    /// Six-leg alternating tripod at every speed.
    #[must_use]
    pub fn tripod() -> Self {
        Self::single(GaitPattern::tripod())
    }

    /// Three-stage six-leg progression: metachronal wave (slow) -> ripple (medium) -> tripod
    /// (fast), switching at `wave_to_ripple` and `ripple_to_tripod` m/s with `hysteresis` m/s.
    pub fn hexapod_auto(
        wave_to_ripple: f32,
        ripple_to_tripod: f32,
        hysteresis: f32,
    ) -> Result<Self, GaitError> {
        let wave = GaitPattern::wave(TRIPOD_LEGS)?;
        let ripple = GaitPattern::ripple(TRIPOD_LEGS)?;
        let tripod = GaitPattern::tripod();
        Self::new(
            &[wave, ripple, tripod],
            &[wave_to_ripple, ripple_to_tripod],
            hysteresis,
        )
    }

    /// Build a validated speed-switched pattern set.
    pub fn new(patterns: &[GaitPattern], switch_speeds: &[f32], hysteresis: f32) -> Result<Self, GaitError> {
        let Some(first) = patterns.first() else {
            return Err(GaitError::Pattern);
        };
        if patterns.len() > MAX_PATTERNS || switch_speeds.len() + 1 != patterns.len() {
            return Err(GaitError::Pattern);
        }
        let mut set = Self::single(*first);
        set.count = patterns.len() as u8;
        set.patterns[..patterns.len()].copy_from_slice(patterns);
        set.switch_speeds[..switch_speeds.len()].copy_from_slice(switch_speeds);
        set.hysteresis = hysteresis;
        set.validate()?;
        Ok(set)
    }

    /// Validate pattern count, consistent leg counts, bounded adjacent duty-factor steps, finite
    /// nonnegative hysteresis, and strictly separated switch speeds.
    pub fn validate(&self) -> Result<(), GaitError> {
        let count = usize::from(self.count);
        if count == 0 || count > MAX_PATTERNS {
            return Err(GaitError::Pattern);
        }
        let legs = self.patterns[0].legs;
        for (k, pattern) in self.patterns[..count].iter().enumerate() {
            pattern.validate()?;
            if pattern.legs != legs {
                return Err(GaitError::Pattern);
            }
            if k > 0 && (pattern.duty_factor - self.patterns[k - 1].duty_factor).abs() > MAX_DUTY_STEP {
                return Err(GaitError::Pattern);
            }
        }
        if !self.hysteresis.is_finite() || self.hysteresis < 0.0 {
            return Err(GaitError::Pattern);
        }
        let speeds = &self.switch_speeds[..count - 1];
        if speeds
            .iter()
            .any(|s| !s.is_finite() || *s - self.hysteresis <= 0.0)
            || speeds.windows(2).any(|w| w[1] - w[0] <= 2.0 * self.hysteresis)
        {
            return Err(GaitError::Pattern);
        }
        Ok(())
    }

    /// Number of feet driven by every pattern in the set.
    #[must_use]
    pub fn leg_count(&self) -> usize {
        self.patterns[0].leg_count()
    }

    /// Select the next pattern index for ground `speed` given the `current` index.
    #[must_use]
    pub fn select(&self, current: usize, speed: f32) -> usize {
        let count = usize::from(self.count).clamp(1, MAX_PATTERNS);
        let current = current.min(count - 1);
        if current + 1 < count && speed > self.switch_speeds[current] + self.hysteresis {
            current + 1
        } else if current > 0 && speed < self.switch_speeds[current - 1] - self.hysteresis {
            current - 1
        } else {
            current
        }
    }

    /// Initial pattern index for a walker starting at ground `speed`.
    #[must_use]
    pub fn select_start(&self, speed: f32) -> usize {
        let count = usize::from(self.count).clamp(1, MAX_PATTERNS);
        (0..count - 1)
            .take_while(|&k| speed > self.switch_speeds[k])
            .count()
    }
}

impl StateHash for GaitPatternSet {
    fn hash_into(&self, mix: &mut Mix) {
        let count = usize::from(self.count).min(MAX_PATTERNS);
        mix.u64(u64::from(self.count));
        self.hysteresis.hash_into(mix);
        for pat in &self.patterns[..count] {
            pat.hash_into(mix);
        }
        for &s in &self.switch_speeds[..count.saturating_sub(1)] {
            s.hash_into(mix);
        }
    }
}

impl DetState for GaitPatternSet {
    const STATE_TAG: [u8; 8] = *b"gaitpset";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let count = usize::from(self.count).min(MAX_PATTERNS);
        w.u8(self.count);
        w.f32(self.hysteresis);
        for pat in &self.patterns[..count] {
            pat.save(w);
        }
        for &s in &self.switch_speeds[..count.saturating_sub(1)] {
            w.f32(s);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let count = r.u8()?;
        let n = usize::from(count);
        if n == 0 || n > MAX_PATTERNS {
            return Err(DetStateError::BadValue {
                detail: format!("pattern count {count} out of range 1..={MAX_PATTERNS}"),
            });
        }
        let hysteresis = r.f32()?;
        let first = GaitPattern::load(r)?;
        let mut patterns = [first; MAX_PATTERNS];
        for slot in patterns.iter_mut().take(n).skip(1) {
            *slot = GaitPattern::load(r)?;
        }
        let mut switch_speeds = [0.0; MAX_PATTERNS - 1];
        for slot in switch_speeds.iter_mut().take(n - 1) {
            *slot = r.f32()?;
        }
        let set = Self {
            count,
            patterns,
            switch_speeds,
            hysteresis,
        };
        set.validate().map_err(|_| DetStateError::BadValue {
            detail: "invalid gait pattern set".into(),
        })?;
        Ok(set)
    }
}

/// Lift-off schedule derived from a [`GaitPattern`]: feet grouped by lift-off time in cycle order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Schedule {
    /// Number of lift-off groups (beats per cycle).
    pub groups: usize,
    /// Lift-off time of each group in cycles, ascending in `[0, 1)`.
    pub start: [f32; MAX_LEGS],
    /// Duration of each group's beat in cycles.
    pub len: [f32; MAX_LEGS],
    /// Group index of each leg.
    pub group: [u8; MAX_LEGS],
    /// Swing duration in cycles: `1.0 - duty`.
    pub swing: f32,
    /// Stance fraction.
    pub duty: f32,
}

impl Schedule {
    /// Build the lift-off schedule of a validated pattern without allocating.
    pub fn of(pattern: &GaitPattern) -> Self {
        let legs = pattern.leg_count().clamp(1, MAX_LEGS);
        let duty = pattern.duty_factor;
        let mut lift = [0.0_f32; MAX_LEGS];
        for (t, &offset) in lift.iter_mut().zip(&pattern.phase_offset[..legs]) {
            let mut value = duty - offset;
            if value < 0.0 {
                value += 1.0;
            }
            *t = if value >= 1.0 { 0.0 } else { canon_zero(value) };
        }
        // Stable insertion sort by lift-off time.
        let mut order = [0_usize; MAX_LEGS];
        for (i, slot) in order.iter_mut().enumerate() {
            *slot = i;
        }
        for k in 1..legs {
            let mut m = k;
            while m > 0 && lift[order[m - 1]] > lift[order[m]] {
                order.swap(m - 1, m);
                m -= 1;
            }
        }
        let mut start = [0.0_f32; MAX_LEGS];
        let mut group = [0_u8; MAX_LEGS];
        let mut groups = 0_usize;
        for &leg in &order[..legs] {
            let t = lift[leg];
            if groups == 0 || t - start[groups - 1] > EVENT_EPS {
                start[groups] = t;
                groups += 1;
            }
            group[leg] = (groups - 1) as u8;
        }
        if groups > 1 && start[0] + 1.0 - start[groups - 1] <= EVENT_EPS {
            let last = (groups - 1) as u8;
            for g in &mut group[..legs] {
                if *g == last {
                    *g = 0;
                }
            }
            groups -= 1;
        }
        let mut len = [0.0_f32; MAX_LEGS];
        for (j, length) in len.iter_mut().enumerate().take(groups) {
            *length = if j + 1 < groups {
                start[j + 1] - start[j]
            } else {
                1.0 - start[j] + start[0]
            };
        }
        Self {
            groups,
            start,
            len,
            group,
            swing: 1.0 - duty,
            duty,
        }
    }

    /// Cycles elapsed since foot `leg`'s group lifted off, at `phase` through beat `beat`.
    pub fn elapsed(&self, leg: usize, beat: usize, phase: f32) -> f32 {
        let lifted = usize::from(self.group[leg]);
        let mut base = self.start[beat] - self.start[lifted];
        if base < 0.0 {
            base += 1.0;
        }
        base + phase * self.len[beat]
    }

    /// Scheduled swing progress in `[0, 1]` of foot `leg` if the pattern currently has it swinging.
    pub fn swing_progress(&self, leg: usize, beat: usize, phase: f32) -> Option<f32> {
        let elapsed = self.elapsed(leg, beat, phase);
        (elapsed < self.swing).then(|| det_min(elapsed / self.swing, 1.0))
    }

    /// Foot `leg`'s phase (`0` touchdown, `duty` lift-off) at `(beat, phase)`.
    pub fn foot_phase(&self, leg: usize, beat: usize, phase: f32) -> f32 {
        let value = wrap_unit(self.duty + self.elapsed(leg, beat, phase));
        if value >= 1.0 - EVENT_EPS { 0.0 } else { value }
    }

    /// Overall cycle position in `[0, 1)` for `(beat, phase)`.
    pub fn cycle(&self, beat: usize, phase: f32) -> f32 {
        wrap_unit(self.start[beat] + phase * self.len[beat])
    }

    /// Map cycle position `cycle` back to `(beat, phase)` with `phase` in `[0, 1)`.
    pub fn locate(&self, cycle: f32) -> (usize, f32) {
        let cycle = wrap_unit(cycle);
        let mut beat = self.groups - 1;
        for j in 0..self.groups {
            if self.start[j] <= cycle {
                beat = j;
            }
        }
        let mut into = cycle - self.start[beat];
        if into < 0.0 {
            into += 1.0;
        }
        let phase = det_max(into / self.len[beat], 0.0);
        (beat, if phase >= 1.0 { 1.0 - f32::EPSILON } else { phase })
    }
}
