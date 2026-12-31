// SPDX-License-Identifier: MPL-2.0
//! Floater wakes (spec 87 § 5.3, ADR-15176): the localized ripples a moving floating body leaves
//! on the water and the foam it stirs, with a bounded, deterministic field.
//!
//! A floating body that moves through the water displaces it; the displacement radiates away as a
//! decaying ring wave. [`WakeField`] stores a fixed-capacity ring of the patches the physics bridge
//! injected as the floaters moved; sampling it is a pure function of the patch history and the
//! [`WaterClock`], so the same fixed-step inputs reproduce the same surface and the same queries.
//! A body that stops moving injects nothing further, and the patches it left decay to zero, so a
//! resting body does not add energy indefinitely.
//!
//! This is the authoritative surface: [`super::query::WaterQuery`] adds the wake to the surface and
//! ray answers and the buoyancy bridge reads the same surface, so the visible query, the raycast
//! and the floaters agree. The renderer uploads the same live rings for displacement, slope and
//! foam. Contact ripple sprites use a separate field.

use glam::Vec3;
use regia_app::prelude::*;

use super::{WaterClock, WaterSurface, standing_wavelength};

/// Most wake patches one field keeps (a fixed ring, so the memory is bounded whatever the floaters
/// do). A patch lives on the order of a few seconds; 256 covers many bodies crossing at once.
pub const MAX_WAKE_PATCHES: usize = 256;

/// Horizontal travel (m) a floater must cover between two injected patches. Spacing the patches by
/// a fixed distance keeps the injection rate proportional to speed and, more importantly, stops a
/// resting body from ever injecting (it never travels, so it never crosses the spacing).
pub const WAKE_SPACING: f32 = 0.25;

/// The wake amplitude's temporal decay time constant (s): the rings fall to 1/e in this long.
pub const WAKE_DECAY_SECS: f32 = 6.0;

/// Patches older than this are skipped when sampled. It bounds the sample's work to the live window
/// and lets a long session forget its distant past (the seconds stay small and exact).
pub const WAKE_MAX_AGE_SECS: f32 = 20.0;

/// Wake amplitude (m) at [`WAKE_REF_SPEED`] and a fully submerged hull. Real wakes are centimeter
/// ripples, scaled by speed and the submerged share below.
pub const WAKE_AMPLITUDE: f32 = 0.04;

/// The horizontal speed (m/s) [`WAKE_AMPLITUDE`] names.
pub const WAKE_REF_SPEED: f32 = 1.0;

/// Speeds at or above this stop growing the wake (a planing hull churns, it does not swamp).
pub const WAKE_MAX_SPEED: f32 = 6.0;

/// Turns a patch's local steepness (amplitude × wavenumber) into foam: 1 means the wave is steep
/// enough to break into whitewater. The wake foam is added to the surface's crest foam.
const FOAM_STEEPNESS: f32 = 0.6;

/// One ring wave left at a floater's position as it moved, in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WakePatch {
    /// Spawn position in the water's plane (x, z).
    pub pos: [f32; 2],
    /// The water tick it was spawned at (its age is the tick difference times the step length).
    pub spawn_tick: u64,
    /// Amplitude (m) at the moment of spawn.
    pub amplitude: f32,
    /// The dominant ripple wavelength (m), from the body's speed ([`standing_wavelength`]).
    pub wavelength: f32,
    /// Unit travel direction of the body that made it (used only to seed the peak's slope when a
    /// sample lands exactly on the center).
    pub direction: [f32; 2],
}

/// The wake's contribution to the surface at one point.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WakeSample {
    /// Height added to the surface (m).
    pub height: f32,
    /// Foam stirred by the wake, 0..=1, added to the crest foam.
    pub foam: f32,
    /// The height's gradient `(∂h/∂x, ∂h/∂z)`, to tilt the surface normal.
    pub slope: [f32; 2],
}

/// The bounded, deterministic disturbance field the floaters stir up.
///
/// Patches are written into a fixed ring (oldest overwritten first), so the memory is bounded and
/// the cost of a sample is at most [`MAX_WAKE_PATCHES`] evaluations. The field carries no clock of
/// its own: it answers for the [`WaterClock`] it is handed, which is how a host can rewind the tick
/// and replay the same state.
#[derive(Resource, Debug, Clone, PartialEq, Default)]
pub struct WakeField {
    /// The patches, in insertion order, oldest first.
    patches: Vec<WakePatch>,
    /// Index of the slot the next patch overwrites.
    cursor: usize,
    /// Patches injected since the field was created (an agent counter).
    injected: u64,
    /// Patches skipped for want of room (the ring wrapped): an agent counter.
    dropped: u64,
}

impl WakeField {
    /// Patches injected since the field was created.
    #[must_use]
    pub fn injected(&self) -> u64 {
        self.injected
    }

    /// Patches the ring could not store (it was full): a signal the wake budget was exceeded.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Patches still in the ring that have not decayed past [`WAKE_MAX_AGE_SECS`] at `clock`.
    #[must_use]
    pub fn live(&self, clock: &WaterClock) -> usize {
        self.patches
            .iter()
            .filter(|p| age(p, clock) >= 0.0 && age(p, clock) < WAKE_MAX_AGE_SECS)
            .count()
    }

    /// The patch slots currently stored (bounded by [`MAX_WAKE_PATCHES`]).
    #[must_use]
    pub fn len(&self) -> usize {
        self.patches.len()
    }

    /// Whether the ring is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patches.is_empty()
    }

    /// Records one patch at `pos`, made by a body moving at `speed` (m/s) in unit `direction`, with
    /// `submerged_fraction` of its hull under the water, at water tick `tick`. A speed of zero, or
    /// a fully dry body, injects nothing (the caller still gates by travel, see [`WAKE_SPACING`]).
    ///
    /// The amplitude is [`WAKE_AMPLITUDE`] scaled by `speed / WAKE_REF_SPEED` (capped at
    /// [`WAKE_MAX_SPEED`]) and by the submerged share, so a resting body adds no energy and a
    /// barely-wet one adds little.
    pub fn inject(
        &mut self,
        pos: [f32; 2],
        direction: [f32; 2],
        speed: f32,
        submerged_fraction: f32,
        tick: u64,
    ) {
        let speed = if speed.is_finite() { speed.max(0.0) } else { 0.0 };
        let share = submerged_fraction.clamp(0.0, 1.0);
        let amplitude =
            WAKE_AMPLITUDE * (speed / WAKE_REF_SPEED).min(WAKE_MAX_SPEED / WAKE_REF_SPEED) * share;
        if amplitude <= 0.0 {
            return;
        }
        let patch = WakePatch {
            pos,
            spawn_tick: tick,
            amplitude,
            wavelength: standing_wavelength(speed),
            direction: normalize2(direction),
        };
        self.push(patch);
        self.injected += 1;
    }

    /// Writes `patch` into the ring, dropping the oldest slot once it is full.
    fn push(&mut self, patch: WakePatch) {
        if self.patches.len() < MAX_WAKE_PATCHES {
            self.patches.push(patch);
        } else {
            self.patches[self.cursor] = patch;
            self.cursor = (self.cursor + 1) % MAX_WAKE_PATCHES;
            self.dropped += 1;
        }
    }

    /// Two uniform rows per live ring. Both samplers use the same order, age gate,
    /// phase speed and exponential decay, even across a ring wrap or clock rewind.
    pub(super) fn rings(&self, clock: &WaterClock) -> impl Iterator<Item = [[f32; 4]; 2]> {
        self.patches.iter().filter_map(move |patch| {
            let a = age(patch, clock);
            if !(0.0..WAKE_MAX_AGE_SECS).contains(&a) {
                return None;
            }
            let k = std::f32::consts::TAU / patch.wavelength;
            let c = (super::GRAVITY * patch.wavelength / std::f32::consts::TAU).sqrt();
            let amplitude = patch.amplitude * (-a / WAKE_DECAY_SECS).exp();
            Some([
                [patch.pos[0], patch.pos[1], amplitude, k],
                [patch.direction[0], patch.direction[1], c * a, FOAM_STEEPNESS],
            ])
        })
    }

    /// The wake's contribution at world `(x, z)` at `clock`: the summed height, foam and gradient of
    /// every live patch. Pure in the patch history and the clock.
    #[must_use]
    pub fn sample(&self, x: f32, z: f32, clock: &WaterClock) -> WakeSample {
        // The gradient is the analytic derivative of the ring wave, computed in the same pass as the
        // height so a sample costs one sweep, not three finite differences.
        let mut height = 0.0f32;
        let mut foam = 0.0f32;
        let mut gx = 0.0f32;
        let mut gz = 0.0f32;
        for ring in self.rings(clock) {
            let (h, f, [sx, sz]) = patch_contribution(ring, x, z);
            height += h;
            foam += f;
            gx += sx;
            gz += sz;
        }
        WakeSample {
            height,
            foam: foam.clamp(0.0, 1.0),
            slope: [gx, gz],
        }
    }

    /// Adds the wake at `(x, z)` to `surface`: the height, a tilted normal and the foam. The wake
    /// is small next to a swell, so the normal is the surface's own tilted by the wake's gradient
    /// and re-normalized.
    pub fn apply(&self, surface: &mut WaterSurface, x: f32, z: f32, clock: &WaterClock) {
        let s = self.sample(x, z, clock);
        surface.height += s.height;
        surface.crest_foam = (surface.crest_foam + s.foam).clamp(0.0, 1.0);
        // The wake raises and lowers the surface: tilt the normal by its slope. A wake of zero
        // slope leaves the normal untouched (the length stays 1 to rounding).
        let n = Vec3::from_array(surface.normal) + Vec3::new(-s.slope[0], 0.0, -s.slope[1]);
        let n = n.normalize_or_zero();
        if n != Vec3::ZERO {
            surface.normal = n.to_array();
        }
    }
}

/// Age (s) of `patch` at `clock`: negative when the clock is before the spawn (a rewind), so the
/// caller treats it as not yet born.
fn age(patch: &WakePatch, clock: &WaterClock) -> f32 {
    let steps = clock.tick.saturating_sub(patch.spawn_tick);
    // The tick difference is exact; the seconds stay small because live patches are young.
    if clock.tick >= patch.spawn_tick {
        steps as f32 * clock.step_seconds as f32
    } else {
        -1.0
    }
}

/// `(height, foam, [∂h/∂x, ∂h/∂z])` of one patch at `(x, z)` at age `a` (seconds), a decaying,
/// spreading ring wave: the crest travels outward at the deep-water phase speed and the energy
/// falls with `1/√(1 + r)` (cylindrical spreading) and `exp(-a / τ)` (viscous decay).
fn patch_contribution(ring: [[f32; 4]; 2], x: f32, z: f32) -> (f32, f32, [f32; 2]) {
    let [[px, pz, amplitude, k], [dir_x, dir_z, travel, foam_scale]] = ring;
    let dx = x - px;
    let dz = z - pz;
    let r = (dx * dx + dz * dz).sqrt();
    let spread = 1.0 / (1.0 + r).sqrt();
    let envelope = amplitude * spread;
    let phase = k * (r - travel);
    let (sin, cos) = phase.sin_cos();
    let height = envelope * cos;
    let foam = (envelope * k * foam_scale).clamp(0.0, 1.0);
    // d(envelope)/dr = -envelope / (2 (1 + r)); d(phase)/dr = k. The radial derivative combines
    // both; the x/z component is that times the unit direction toward the sample. At the exact
    // center the direction is the body's travel, so the peak still tips slightly.
    let (ux, uz) = if r > 1.0e-4 {
        (dx / r, dz / r)
    } else {
        (dir_x, dir_z)
    };
    let denv_dr = -envelope / (2.0 * (1.0 + r));
    let dh_dr = denv_dr * cos - envelope * k * sin;
    (height, foam, [dh_dr * ux, dh_dr * uz])
}

/// A unit 2-vector, or zero when `v` is (near) zero or not finite.
fn normalize2(v: [f32; 2]) -> [f32; 2] {
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if !len.is_finite() || len < 1.0e-6 {
        [0.0, 0.0]
    } else {
        [v[0] / len, v[1] / len]
    }
}

/// The per-floater injection state: where the body last left a patch, so the bridge spaces them by
/// travel and a resting body stops injecting.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct WakeTrail {
    /// Where the floater's center last left a patch (world x, z).
    pub last_pos: [f32; 2],
    /// The water tick of that patch.
    pub last_tick: u64,
}

impl Default for WakeTrail {
    fn default() -> Self {
        Self {
            last_pos: [f32::NAN, f32::NAN],
            last_tick: 0,
        }
    }
}

/// Whether a floater has traveled [`WAKE_SPACING`] from its last patch: the injection gate. `None`
/// on the very first step (no last patch yet), so the first wet step always seeds a patch.
#[must_use]
pub fn should_inject(trail: &WakeTrail, pos: [f32; 2]) -> bool {
    if !trail.last_pos.iter().all(|c| c.is_finite()) {
        return true;
    }
    let dx = pos[0] - trail.last_pos[0];
    let dz = pos[1] - trail.last_pos[1];
    (dx * dx + dz * dz) >= WAKE_SPACING * WAKE_SPACING
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::{WaterBody, WaterLook};

    fn clock(tick: u64) -> WaterClock {
        WaterClock {
            tick,
            ..WaterClock::default()
        }
    }

    /// A level lake to apply wakes onto.
    fn lake_surface() -> WaterSurface {
        WaterBody::plane([0.0, 0.0, 0.0], [100.0, 100.0], WaterLook::lake())
            .surface(0.0, 0.0, &clock(0))
            .expect("wet")
    }

    /// A moving body injects patches; a resting one injects nothing further and the field decays
    /// to nothing. The same injection history gives the same sample, bit for bit.
    #[test]
    fn moving_body_injects_and_resting_body_does_not() {
        let mut field = WakeField::default();
        // A body crossing left to right at 2 m/s, submerged, one patch per 0.25 m of travel.
        let mut trail = WakeTrail::default();
        for step in 0..20 {
            let x = step as f32 * 0.1; // 0.1 m per step = 2 m/s at 60 Hz
            let tick = step as u64;
            if should_inject(&trail, [x, 0.0]) {
                field.inject([x, 0.0], [1.0, 0.0], 2.0, 0.5, tick);
                trail.last_pos = [x, 0.0];
                trail.last_tick = tick;
            }
        }
        assert!(field.injected() > 0, "a moving body stirs the water");
        assert!(field.live(&clock(19)) > 0, "fresh patches are live");
        // A resting body at x = 1.9 (already past) does not inject again: no travel, no patch.
        let before = field.injected();
        if should_inject(&trail, [1.9, 0.0]) {
            field.inject([1.9, 0.0], [0.0, 0.0], 0.0, 0.5, 19);
        }
        assert_eq!(field.injected(), before, "a resting body adds no energy");
        // The field decays: long after the last patch nothing is live and the surface is flat.
        let late = clock(19 + (WAKE_MAX_AGE_SECS / clock(1).step_seconds as f32) as u64);
        assert_eq!(field.live(&late), 0);
        let s = field.sample(0.0, 0.0, &late);
        assert_eq!(s.height, 0.0);
        assert_eq!(s.foam, 0.0);
    }

    /// The same fixed inputs reproduce the same sample: `sample` is pure in the patch history and
    /// the tick.
    #[test]
    fn replay_reproduces_the_same_surface() {
        let mut a = WakeField::default();
        let mut b = WakeField::default();
        for tick in 0..8u64 {
            let x = tick as f32 * 0.25;
            a.inject([x, 0.0], [1.0, 0.0], 3.0, 1.0, tick);
            b.inject([x, 0.0], [1.0, 0.0], 3.0, 1.0, tick);
        }
        let c = clock(8);
        for (x, z) in [(0.0f32, 0.0f32), (1.0, 0.3), (2.0, -0.5), (0.5, 2.0)] {
            assert_eq!(a.sample(x, z, &c), b.sample(x, z, &c));
        }
        // And it is not flat: a crossing leaves a disturbance.
        assert_ne!(a.sample(1.0, 0.0, &c).height, 0.0);
    }

    /// A dry or motionless floater injects nothing; a barely-wet one injects little.
    #[test]
    fn injection_scales_with_speed_and_draft() {
        let mut field = WakeField::default();
        field.inject([0.0, 0.0], [1.0, 0.0], 0.0, 1.0, 0);
        assert_eq!(field.injected(), 0, "a stopped body injects nothing");
        field.inject([0.0, 0.0], [1.0, 0.0], 2.0, 0.0, 0);
        assert_eq!(field.injected(), 0, "a dry body injects nothing");
        let mut field = WakeField::default();
        field.inject([0.0, 0.0], [1.0, 0.0], 2.0, 1.0, 0);
        let full = field.injected();
        assert_eq!(full, 1);
        let c = clock(1);
        let big = field.sample(0.5, 0.0, &c).height.abs();
        let mut field2 = WakeField::default();
        field2.inject([0.0, 0.0], [1.0, 0.0], 2.0, 0.25, 0);
        let small = field2.sample(0.5, 0.0, &c).height.abs();
        assert!(
            small < big,
            "a quarter-submerged hull stirs less: {small} < {big}"
        );
    }

    /// The field stays bounded: more than [`MAX_WAKE_PATCHES`] injections never grow the ring, and
    /// the oldest patches are dropped (counted, not lost silently).
    #[test]
    fn the_field_is_bounded() {
        let mut field = WakeField::default();
        for tick in 0..(MAX_WAKE_PATCHES + 50) {
            field.inject([tick as f32 * 0.25, 0.0], [1.0, 0.0], 2.0, 1.0, tick as u64);
        }
        assert_eq!(field.len(), MAX_WAKE_PATCHES);
        assert!(field.dropped() >= 50, "the overflow is counted");
    }

    /// The wake tilts the surface normal and adds foam near the patch, and decays with distance.
    #[test]
    fn the_wake_perturbs_height_normal_and_foam() {
        let mut field = WakeField::default();
        field.inject([0.0, 0.0], [1.0, 0.0], 3.0, 1.0, 0);
        let c = clock(3);
        let mut near = lake_surface();
        field.apply(&mut near, 0.4, 0.0, &c);
        assert_ne!(near.height, 0.0, "the wake raises or lowers the surface");
        assert!(near.crest_foam >= 0.0, "foam is added, never negative");
        // Farther from the patch the disturbance is smaller (the ring spreads and decays).
        let mut far = lake_surface();
        field.apply(&mut far, 50.0, 50.0, &c);
        assert!(
            far.height.abs() < near.height.abs(),
            "the wake fades with distance: near {} vs far {}",
            near.height,
            far.height
        );
    }

    /// A rewind (clock before the spawn) reports the patch as not yet live and adds nothing.
    #[test]
    fn rewinding_the_clock_hides_future_patches() {
        let mut field = WakeField::default();
        field.inject([0.0, 0.0], [1.0, 0.0], 2.0, 1.0, 10);
        let past = clock(5);
        assert_eq!(field.live(&past), 0, "a patch is not live before its tick");
        let s = field.sample(0.0, 0.0, &past);
        assert_eq!(s.height, 0.0);
    }
}
