// SPDX-License-Identifier: MPL-2.0

//! Surf that follows the water you can see, synthesized, with no samples.
//!
//! The shore helper in `regia_terrain` reports `breaker_foam` and `shore_foam`.
//! Copy those fields onto [`ShoreBreak`] and push them here. A later swash step
//! pushes [`BoreEvent`] values that are already in surf-sensor units (the synth
//! divides breaking and swash by 3.6 and foam by 6.5). Both feeds land in the
//! same eight sectors. Listener distance mixes near grains against the far bed:
//! pass `0` to use each event's own distance, or a positive distance and the
//! heard range is the greater of the two.
//!
//! [`SurfEngine::publish`] copies the pending inputs into the slot
//! [`SurfEngine::render_block`] reads. A split host passes that slot by value
//! into the callback. The callback itself does not allocate and does not take a
//! data-structure guard: levels and voice counts are atomics, and the voice
//! array is fixed at construction.
//!
//! The direct setters clamp. Out-of-range agent calls are rejected instead, so
//! a bad call stays visible. See ADR-16501.

mod math;
mod random;
mod rings;
mod synth;
mod wind;

pub use rings::{RING_CAP, RingPool, RingSpec, bubble_decay, bubble_hz, modal_knock};

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use synth::Synth;
use wind::TradeWind;

use crate::StealPolicy;

use math::BLOCK;

const INPUT_BREAKING: f64 = 3.6;
const INPUT_SWASH: f64 = 3.6;
const INPUT_FOAM: f64 = 6.5;
const CLOSE_M: f64 = 4.0;
const HEADROOM: f64 = 5.0;
/// Swash stand-in when the only water input is shore foam.
const SWASH_FROM_FOAM: f64 = 0.35;
const PENDING_CAP: usize = 8;

/// One breaking event from today's shore helper.
///
/// `breaker_foam` and `shore_foam` match `regia_terrain::water_body::surf_feed::ShoreFeed`.
/// The host copies the fields. This crate does not depend on terrain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShoreBreak {
    /// Foam on the breaking face, 0..1, from `breaker_foam`.
    pub breaker_foam: f32,
    /// Foam on the beach, 0..1, from `shore_foam`.
    pub shore_foam: f32,
    /// Horizontal distance from the listener to this water, in metres.
    pub distance_m: f32,
    /// World azimuth in radians. Sector 0 is azimuth 0. Eight sectors of π/4.
    pub azimuth: f32,
}

/// A bore from a later swash step, in surf-sensor units.
///
/// `breaking`, `swash` and `foam` are the sensor's own numbers, not 0..1 foam
/// fractions. A strong bore is a few units, not 1. The shore feed is separate:
/// this engine squares `breaker_foam` and uses `shore_foam * 0.35` as swash
/// when the event is a [`ShoreBreak`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BoreEvent {
    /// Breaking energy reported by the bore sensor.
    pub breaking: f32,
    /// Sheet-flow energy reported by the bore sensor.
    pub swash: f32,
    /// Foam energy reported by the bore sensor.
    pub foam: f32,
    /// Horizontal distance from the listener to the bore, in metres.
    pub distance_m: f32,
    /// World azimuth in radians.
    pub azimuth: f32,
}

/// Levels from the last enabled block. `near` is 1 at the ear and falls off by 7 m.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfLevels {
    /// The published block was enabled.
    pub enabled: bool,
    /// Nearness of the closest heard water. 0 when no event is pending.
    pub near: f32,
    /// `1 - near`.
    pub far: f32,
    /// Mean absolute wind sample of the last block, before the master gain.
    pub wind: f32,
    /// Sum of the followed breaking amplitudes.
    pub breaking: f32,
    /// Sum of the followed foam amplitudes.
    pub foam: f32,
    /// Sum of the followed swash amplitudes.
    pub swash: f32,
}

impl Default for SurfLevels {
    fn default() -> Self {
        Self {
            enabled: true,
            near: 0.0,
            far: 1.0,
            wind: 0.0,
            breaking: 0.0,
            foam: 0.0,
            swash: 0.0,
        }
    }
}

/// How many surf voices are live, and how the cap treated the ones that did not fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfVoiceStats {
    /// Voices sounding after the last enabled block.
    pub active: u32,
    /// Admission limit in force for that block.
    pub cap: u32,
    /// Voices replaced because the pool was full.
    pub stolen: u64,
    /// Voices refused because the policy was [`StealPolicy::None`].
    pub refused: u64,
    /// Policy in force for that block.
    pub policy: StealPolicy,
}

/// Offline surf renderer. Construct it, push events, [`Self::publish`], then
/// [`Self::render_block`] once per 128-sample block.
///
/// Setters write the pending slot. They take effect on the next publish.
/// [`Self::reset_voices`] clears sounding grains immediately.
pub struct SurfEngine {
    pending: SurfFrame,
    frames: [SurfFrame; 2],
    published: AtomicU32,
    enabled: AtomicBool,
    synth: Synth,
    wind: TradeWind,
    scratch_l: [f64; BLOCK],
    scratch_r: [f64; BLOCK],
    near: AtomicU32,
    far: AtomicU32,
    wind_level: AtomicU32,
    breaking: AtomicU32,
    foam: AtomicU32,
    swash: AtomicU32,
    active: AtomicU32,
    cap: AtomicU32,
    stolen: AtomicU64,
    refused: AtomicU64,
    policy_bits: AtomicU32,
}

/// Pinned digest of the offline script in [`reference_digest`].
///
/// Updated when that script's samples change. The test prints the value it heard.
pub const REFERENCE_DIGEST: u64 = 0xf3469e012f47e734;

impl SurfEngine {
    /// `sample_rate` outside 8 kHz..=192 kHz becomes 48 kHz. `voice_cap` is clamped to 1..=[`RING_CAP`].
    ///
    /// A non-finite gain later becomes 0. The master gain and the wind gain clamp to 0..=4.
    pub fn new(sample_rate: f64, seed: u32, voice_cap: u32, policy: StealPolicy) -> Self {
        let rate = math::sane_rate(sample_rate);
        let cap = voice_cap.clamp(1, RING_CAP as u32);
        let frame = SurfFrame {
            voice_cap: cap as u16,
            steal: policy_tag(policy),
            ..SurfFrame::default()
        };
        let seed_i = seed as i32;
        Self {
            pending: frame,
            frames: [frame, frame],
            published: AtomicU32::new(0),
            enabled: AtomicBool::new(true),
            synth: Synth::new(rate, seed_i, cap as usize),
            wind: TradeWind::new(
                rate,
                seed_i.wrapping_add(0x5EED_0A11),
                f64::from(frame.wind_speed_m_s),
            ),
            scratch_l: [0.0; BLOCK],
            scratch_r: [0.0; BLOCK],
            near: AtomicU32::new(0),
            far: AtomicU32::new(1.0f32.to_bits()),
            wind_level: AtomicU32::new(0),
            breaking: AtomicU32::new(0),
            foam: AtomicU32::new(0),
            swash: AtomicU32::new(0),
            active: AtomicU32::new(0),
            cap: AtomicU32::new(cap),
            stolen: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            policy_bits: AtomicU32::new(u32::from(frame.steal)),
        }
    }

    /// Pending block runs when published. A disabled block writes silence and does not advance.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.pending.enabled = enabled;
    }

    /// Master gain on wind and surf together. Non-finite becomes 0. Values clamp to 0..=4.
    pub fn set_gain(&mut self, gain: f32) {
        self.pending.gain = finite_unit(gain);
    }

    /// Admission limit. Clamped to 1..=[`RING_CAP`]. The voice array does not move.
    pub fn set_voice_cap(&mut self, cap: u32) {
        self.pending.voice_cap = cap.clamp(1, RING_CAP as u32) as u16;
    }

    /// Which voice to stop when a new grain does not fit.
    pub fn set_steal_policy(&mut self, policy: StealPolicy) {
        self.pending.steal = policy_tag(policy);
    }

    /// `0` means each event keeps its own distance. A positive value is a floor:
    /// heard distance is the greater of this and the event. Non-finite becomes 0.
    pub fn set_listener_distance_m(&mut self, metres: f32) {
        self.pending.listener_distance_m = if metres.is_finite() && metres > 0.0 {
            metres
        } else {
            0.0
        };
    }

    /// Wind-bed gain, before the master gain. Non-finite becomes 0. Clamped to 0..=4.
    pub fn set_wind_gain(&mut self, gain: f32) {
        self.pending.wind_gain = finite_unit(gain);
    }

    /// Mean wind speed in metres per second. Non-finite or negative becomes 0. Clamped to 80.
    pub fn set_wind_speed_m_s(&mut self, speed: f32) {
        let speed = if speed.is_finite() {
            speed.clamp(0.0, 80.0)
        } else {
            0.0
        };
        self.pending.wind_speed_m_s = speed;
    }

    /// Distant-surf bed gain. Non-finite becomes 0. Clamped to 0..=4.
    /// The bed still follows sea state. Set this to 0 to silence it.
    pub fn set_bed_gain(&mut self, gain: f32) {
        self.pending.bed_gain = finite_unit(gain);
    }

    /// Open-sea energy, about 0..1.2. Non-finite becomes 0. The default is 0.4.
    pub fn set_sea_state(&mut self, state: f32) {
        self.pending.sea_state = if state.is_finite() { state } else { 0.0 };
    }

    /// Drop pending shore and bore events. The published slot changes on the next publish.
    pub fn clear_inputs(&mut self) {
        self.pending.shore_count = 0;
        self.pending.bore_count = 0;
    }

    /// Queue one shore event. The ninth drops the oldest pending shore.
    pub fn push_shore(&mut self, shore: ShoreBreak) {
        push_slot(&mut self.pending.shores, &mut self.pending.shore_count, shore);
    }

    /// Queue one bore. The ninth drops the oldest pending bore.
    ///
    /// This is the seam a later swash step uses. The fields are sensor units.
    pub fn push_bore(&mut self, bore: BoreEvent) {
        push_slot(&mut self.pending.bores, &mut self.pending.bore_count, bore);
    }

    /// Make the pending slot the one [`Self::render_block`] reads.
    pub fn publish(&mut self) {
        let current = (self.published.load(Ordering::Relaxed) as usize) & 1;
        let next = 1 - current;
        self.frames[next] = self.pending;
        self.published.store(next as u32, Ordering::Release);
        self.enabled.store(self.pending.enabled, Ordering::Relaxed);
    }

    /// Clear sounding grains now, and zero the stolen and refused counters.
    pub fn reset_voices(&mut self) {
        self.synth.clear_voices();
        self.active.store(0, Ordering::Relaxed);
        self.stolen.store(0, Ordering::Relaxed);
        self.refused.store(0, Ordering::Relaxed);
    }

    /// Render one block.
    ///
    /// Writes `min(left.len(), right.len(), 128)` samples and leaves the rest of
    /// each slice unchanged. An enabled block always advances one full block of
    /// 128, even when the slices are shorter. A disabled block writes zeros over
    /// that prefix and does not advance. Samples are assigned, not mixed onto
    /// whatever was already in the prefix.
    pub fn render_block(&mut self, left: &mut [f32], right: &mut [f32]) {
        let index = (self.published.load(Ordering::Acquire) as usize) & 1;
        let frame = self.frames[index];
        let count = left.len().min(right.len()).min(BLOCK);
        if !frame.enabled {
            for sample in left.iter_mut().take(count) {
                *sample = 0.0;
            }
            for sample in right.iter_mut().take(count) {
                *sample = 0.0;
            }
            return;
        }
        self.wind.set_gain(f64::from(frame.wind_gain));
        self.wind.set_speed(f64::from(frame.wind_speed_m_s));
        self.synth.set_voice_cap(usize::from(frame.voice_cap));
        let policy = policy_from(frame.steal);
        let (near, far) = ingest(&mut self.synth, &frame);
        self.scratch_l.fill(0.0);
        self.scratch_r.fill(0.0);
        self.wind.render(&mut self.scratch_l, &mut self.scratch_r);
        self.synth
            .render(policy, &mut self.scratch_l, &mut self.scratch_r);
        let master = f64::from(frame.gain);
        for i in 0..count {
            left[i] = (master * self.scratch_l[i]) as f32;
            right[i] = (master * self.scratch_r[i]) as f32;
        }
        let (breaking, swash, foam) = self.synth.amplitude_sums();
        store_f32(&self.near, near);
        store_f32(&self.far, far);
        store_f32(&self.wind_level, self.wind.level());
        store_f32(&self.breaking, breaking);
        store_f32(&self.swash, swash);
        store_f32(&self.foam, foam);
        self.active.store(self.synth.voices_active(), Ordering::Relaxed);
        self.cap.store(u32::from(frame.voice_cap), Ordering::Relaxed);
        self.stolen.store(self.synth.voices_stolen(), Ordering::Relaxed);
        self.refused.store(self.synth.voices_refused(), Ordering::Relaxed);
        self.policy_bits.store(u32::from(frame.steal), Ordering::Relaxed);
    }

    /// Levels of the last enabled block. Safe to call while another owner renders,
    /// because each field is an atomic. A torn mix of two blocks is possible; the
    /// offline digest does not use this path.
    pub fn levels(&self) -> SurfLevels {
        SurfLevels {
            enabled: self.enabled.load(Ordering::Relaxed),
            near: load_f32(&self.near),
            far: load_f32(&self.far),
            wind: load_f32(&self.wind_level),
            breaking: load_f32(&self.breaking),
            foam: load_f32(&self.foam),
            swash: load_f32(&self.swash),
        }
    }

    /// Voice counts of the last enabled block.
    pub fn voice_stats(&self) -> SurfVoiceStats {
        SurfVoiceStats {
            active: self.active.load(Ordering::Relaxed),
            cap: self.cap.load(Ordering::Relaxed),
            stolen: self.stolen.load(Ordering::Relaxed),
            refused: self.refused.load(Ordering::Relaxed),
            policy: policy_from(self.policy_bits.load(Ordering::Relaxed) as u8),
        }
    }
}

/// FNV-1a of the pinned offline script: 48 kHz, seed 1, cap 8, oldest-steal,
/// listener at 4 m, one shore, one bore, 16 blocks, wind included.
pub fn reference_digest() -> u64 {
    let mut engine = SurfEngine::new(48_000.0, 1, 8, StealPolicy::Oldest);
    engine.set_listener_distance_m(4.0);
    engine.push_shore(ShoreBreak {
        breaker_foam: 1.0,
        shore_foam: 0.8,
        distance_m: 4.0,
        azimuth: 0.0,
    });
    engine.push_bore(BoreEvent {
        breaking: 2.0,
        swash: 1.0,
        foam: 1.5,
        distance_m: 6.0,
        azimuth: 0.4,
    });
    engine.publish();
    fold_blocks(&mut engine, 16)
}

#[derive(Clone, Copy)]
struct SurfFrame {
    shores: [ShoreBreak; PENDING_CAP],
    bores: [BoreEvent; PENDING_CAP],
    shore_count: u8,
    bore_count: u8,
    listener_distance_m: f32,
    enabled: bool,
    gain: f32,
    wind_gain: f32,
    wind_speed_m_s: f32,
    sea_state: f32,
    shore_distance_m: f32,
    bed_gain: f32,
    steal: u8,
    voice_cap: u16,
}

impl Default for SurfFrame {
    fn default() -> Self {
        Self {
            shores: [ShoreBreak::default(); PENDING_CAP],
            bores: [BoreEvent::default(); PENDING_CAP],
            shore_count: 0,
            bore_count: 0,
            listener_distance_m: 0.0,
            enabled: true,
            gain: 1.0,
            wind_gain: 0.35,
            wind_speed_m_s: 6.5,
            sea_state: 0.4,
            shore_distance_m: 10.0,
            bed_gain: 1.0,
            steal: 0,
            voice_cap: 32,
        }
    }
}

fn policy_tag(policy: StealPolicy) -> u8 {
    match policy {
        StealPolicy::Oldest => 0,
        StealPolicy::Quietest => 1,
        StealPolicy::None => 2,
        StealPolicy::Random => 3,
    }
}

fn policy_from(tag: u8) -> StealPolicy {
    match tag {
        1 => StealPolicy::Quietest,
        2 => StealPolicy::None,
        3 => StealPolicy::Random,
        _ => StealPolicy::Oldest,
    }
}

fn finite_unit(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, 4.0)
    } else {
        0.0
    }
}

fn push_slot<T: Copy>(slots: &mut [T; PENDING_CAP], count: &mut u8, item: T) {
    let n = usize::from(*count);
    if n < PENDING_CAP {
        slots[n] = item;
        *count = (n + 1) as u8;
    } else {
        slots.copy_within(1..PENDING_CAP, 0);
        slots[PENDING_CAP - 1] = item;
    }
}

fn ingest(synth: &mut Synth, frame: &SurfFrame) -> (f64, f64) {
    synth.clear_targets();
    let listener = f64::from(frame.listener_distance_m);
    let mut closest = f64::INFINITY;
    let mut any = false;
    for shore in frame.shores.iter().take(usize::from(frame.shore_count)) {
        let breaker = finite(shore.breaker_foam);
        let foam = finite(shore.shore_foam);
        let heard = heard_distance(listener, finite(shore.distance_m));
        raise(
            synth,
            math::sector_index(finite_azimuth(shore.azimuth)),
            breaker * breaker,
            foam * SWASH_FROM_FOAM,
            foam,
            heard,
        );
        if heard < closest {
            closest = heard;
        }
        any = true;
    }
    for bore in frame.bores.iter().take(usize::from(frame.bore_count)) {
        let heard = heard_distance(listener, finite(bore.distance_m));
        raise(
            synth,
            math::sector_index(finite_azimuth(bore.azimuth)),
            finite(bore.breaking),
            finite(bore.swash),
            finite(bore.foam),
            heard,
        );
        if heard < closest {
            closest = heard;
        }
        any = true;
    }
    synth.finish_targets();
    if any {
        synth.set_controls(closest, f64::from(frame.sea_state), f64::from(frame.bed_gain));
        let near = math::nearness(closest);
        (near, 1.0 - near)
    } else {
        synth.set_controls(
            f64::from(frame.shore_distance_m),
            f64::from(frame.sea_state),
            f64::from(frame.bed_gain),
        );
        (0.0, 1.0)
    }
}

fn raise(synth: &mut Synth, sector: usize, raw_breaking: f64, raw_swash: f64, raw_foam: f64, heard: f64) {
    let breaking = headroom(breaking_energy(raw_breaking, heard));
    let swash = headroom(raw_swash / INPUT_SWASH);
    let foam = headroom(raw_foam / INPUT_FOAM);
    synth.raise_sector(sector, breaking, swash, foam, heard);
}

fn breaking_energy(raw: f64, heard: f64) -> f64 {
    let scaled = raw / INPUT_BREAKING;
    let denom = 1.0 + (heard / CLOSE_M) * (heard / CLOSE_M);
    scaled / denom
}

fn headroom(energy: f64) -> f64 {
    if !energy.is_finite() || energy <= 0.0 {
        0.0
    } else {
        libm::sqrt(energy / (1.0 + energy / HEADROOM))
    }
}

fn finite(value: f32) -> f64 {
    let x = f64::from(value);
    if x.is_finite() { x } else { 0.0 }
}

fn finite_azimuth(value: f32) -> f64 {
    let x = f64::from(value);
    if x.is_finite() { x } else { 0.0 }
}

fn heard_distance(listener: f64, event: f64) -> f64 {
    let event = if event.is_finite() && event > 0.0 {
        event
    } else {
        0.0
    };
    if listener == 0.0 {
        event
    } else {
        listener.max(event)
    }
}

fn store_f32(atom: &AtomicU32, value: f64) {
    let x = if value.is_finite() { value as f32 } else { 0.0 };
    atom.store(x.to_bits(), Ordering::Relaxed);
}

fn load_f32(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

fn fold_blocks(engine: &mut SurfEngine, blocks: usize) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut left = [0.0f32; BLOCK];
    let mut right = [0.0f32; BLOCK];
    for _ in 0..blocks {
        engine.render_block(&mut left, &mut right);
        for i in 0..BLOCK {
            hash = fnv_i16(hash, quantize(left[i]));
            hash = fnv_i16(hash, quantize(right[i]));
        }
    }
    hash
}

fn quantize(sample: f32) -> i16 {
    let clamped = f64::from(sample).clamp(-1.0, 1.0) * 32767.0;
    let nudged = if clamped >= 0.0 {
        clamped + 0.5
    } else {
        clamped - 0.5
    };
    nudged as i16
}

fn fnv_i16(mut hash: u64, sample: i16) -> u64 {
    for byte in sample.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(cap: u32, policy: StealPolicy) -> SurfEngine {
        SurfEngine::new(48_000.0, 1, cap, policy)
    }

    fn render(engine: &mut SurfEngine, blocks: usize) {
        let mut left = [0.0f32; BLOCK];
        let mut right = [0.0f32; BLOCK];
        for _ in 0..blocks {
            engine.render_block(&mut left, &mut right);
        }
    }

    fn rms(engine: &mut SurfEngine, blocks: usize) -> f64 {
        engine.publish();
        let mut acc = 0.0;
        let mut n = 0.0;
        let mut left = [0.0f32; BLOCK];
        let mut right = [0.0f32; BLOCK];
        for _ in 0..blocks {
            engine.render_block(&mut left, &mut right);
            for i in 0..BLOCK {
                let l = f64::from(left[i]);
                let r = f64::from(right[i]);
                acc += l * l + r * r;
                n += 2.0;
            }
        }
        libm::sqrt(acc / n)
    }

    #[test]
    fn sector_zero_is_in_front_and_a_quarter_turn_is_the_next() {
        assert_eq!(math::sector_index(0.0), 0);
        assert_eq!(math::sector_index(-0.01), 0);
        assert_eq!(math::sector_index(core::f64::consts::FRAC_PI_4), 1);
        assert_eq!(math::sector_index(-core::f64::consts::FRAC_PI_4), 7);
    }

    #[test]
    fn disabled_block_writes_zeros_and_does_not_advance() {
        let mut paused = engine(32, StealPolicy::Oldest);
        paused.set_enabled(false);
        paused.publish();
        let mut left = [1.0f32; BLOCK];
        let mut right = [1.0f32; BLOCK + 8];
        paused.render_block(&mut left, &mut right);
        assert!(left.iter().all(|s| *s == 0.0));
        assert!(right[..BLOCK].iter().all(|s| *s == 0.0));
        assert_eq!(right[BLOCK], 1.0);
        paused.set_enabled(true);
        paused.publish();
        paused.render_block(&mut left, &mut right);

        let mut fresh = engine(32, StealPolicy::Oldest);
        fresh.publish();
        let mut left2 = [0.0f32; BLOCK];
        let mut right2 = [0.0f32; BLOCK];
        fresh.render_block(&mut left2, &mut right2);
        assert_eq!(left, left2);
        assert_eq!(&right[..BLOCK], &right2[..]);
    }

    #[test]
    fn a_short_slice_still_advances_one_block() {
        let mut short = engine(32, StealPolicy::Oldest);
        short.publish();
        let mut prefix_l = [0.0f32; 16];
        let mut prefix_r = [0.0f32; 16];
        short.render_block(&mut prefix_l, &mut prefix_r);
        let mut next_l = [0.0f32; BLOCK];
        let mut next_r = [0.0f32; BLOCK];
        short.render_block(&mut next_l, &mut next_r);

        let mut full = engine(32, StealPolicy::Oldest);
        full.publish();
        let mut first_l = [0.0f32; BLOCK];
        let mut first_r = [0.0f32; BLOCK];
        full.render_block(&mut first_l, &mut first_r);
        let mut second_l = [0.0f32; BLOCK];
        let mut second_r = [0.0f32; BLOCK];
        full.render_block(&mut second_l, &mut second_r);
        assert_eq!(prefix_l, first_l[..16]);
        assert_eq!(prefix_r, first_r[..16]);
        assert_eq!(next_l, second_l);
        assert_eq!(next_r, second_r);
    }

    #[test]
    fn foam_is_louder_than_a_silent_bed() {
        let mut loud = engine(32, StealPolicy::Oldest);
        loud.set_wind_gain(0.0);
        loud.set_bed_gain(0.0);
        loud.set_listener_distance_m(2.0);
        loud.push_shore(ShoreBreak {
            breaker_foam: 1.0,
            shore_foam: 1.0,
            distance_m: 3.0,
            azimuth: 0.0,
        });
        let mut quiet = engine(32, StealPolicy::Oldest);
        quiet.set_wind_gain(0.0);
        quiet.set_bed_gain(0.0);
        let loud_rms = rms(&mut loud, 120);
        let quiet_rms = rms(&mut quiet, 120);
        assert!(loud_rms > 0.0);
        assert!(loud_rms > quiet_rms);
        assert_eq!(quiet_rms, 0.0);
    }

    #[test]
    fn a_close_listener_hears_grains_and_a_far_one_does_not() {
        let mut near = engine(32, StealPolicy::Oldest);
        near.set_wind_gain(0.0);
        near.set_bed_gain(0.0);
        near.set_listener_distance_m(1.0);
        near.push_shore(ShoreBreak {
            breaker_foam: 1.0,
            shore_foam: 1.0,
            distance_m: 2.0,
            azimuth: 0.0,
        });
        near.publish();
        render(&mut near, 80);
        assert!(near.levels().near > 0.5);
        assert!(near.voice_stats().active > 0);

        let mut far = engine(32, StealPolicy::Oldest);
        far.set_wind_gain(0.0);
        far.set_bed_gain(0.0);
        far.set_listener_distance_m(50.0);
        far.push_shore(ShoreBreak {
            breaker_foam: 1.0,
            shore_foam: 1.0,
            distance_m: 2.0,
            azimuth: 0.0,
        });
        far.publish();
        render(&mut far, 80);
        assert!(far.levels().near < 0.05);
        assert_eq!(far.voice_stats().active, 0);
    }

    #[test]
    fn a_bore_raises_breaking_above_the_shore_alone() {
        let shore = ShoreBreak {
            breaker_foam: 0.0,
            shore_foam: 0.2,
            distance_m: 4.0,
            azimuth: 0.0,
        };
        let mut alone = engine(32, StealPolicy::Oldest);
        alone.set_wind_gain(0.0);
        alone.push_shore(shore);
        alone.publish();
        let mut with_bore = engine(32, StealPolicy::Oldest);
        with_bore.set_wind_gain(0.0);
        with_bore.push_shore(shore);
        with_bore.push_bore(BoreEvent {
            breaking: 2.0,
            swash: 1.0,
            foam: 0.5,
            distance_m: 4.0,
            azimuth: 0.0,
        });
        with_bore.publish();
        render(&mut alone, 40);
        render(&mut with_bore, 40);
        assert!(with_bore.levels().breaking > alone.levels().breaking);
    }

    #[test]
    fn the_wind_bed_moves_and_repeats_for_the_same_seed() {
        let mut first = engine(8, StealPolicy::Oldest);
        first.publish();
        let mut a_l = [0.0f32; BLOCK];
        let mut a_r = [0.0f32; BLOCK];
        first.render_block(&mut a_l, &mut a_r);
        let mut b_l = [0.0f32; BLOCK];
        let mut b_r = [0.0f32; BLOCK];
        first.render_block(&mut b_l, &mut b_r);
        assert_ne!(a_l, b_l);
        assert!(
            a_l.iter()
                .chain(a_r.iter())
                .chain(b_l.iter())
                .chain(b_r.iter())
                .all(|s| s.is_finite())
        );

        let mut second = engine(8, StealPolicy::Oldest);
        second.publish();
        let mut c_l = [0.0f32; BLOCK];
        let mut c_r = [0.0f32; BLOCK];
        second.render_block(&mut c_l, &mut c_r);
        assert_eq!(a_l, c_l);
        assert_eq!(a_r, c_r);
    }

    #[test]
    fn oldest_steals_and_none_refuses_on_a_close_break() {
        let mut oldest = engine(2, StealPolicy::Oldest);
        oldest.set_listener_distance_m(1.0);
        oldest.set_wind_gain(0.0);
        oldest.set_bed_gain(0.0);
        oldest.push_shore(ShoreBreak {
            breaker_foam: 1.0,
            shore_foam: 1.0,
            distance_m: 2.0,
            azimuth: 0.0,
        });
        oldest.publish();
        render(&mut oldest, 120);
        assert!(oldest.voice_stats().stolen > 0);

        let mut none = engine(2, StealPolicy::None);
        none.set_listener_distance_m(1.0);
        none.set_wind_gain(0.0);
        none.set_bed_gain(0.0);
        none.push_shore(ShoreBreak {
            breaker_foam: 1.0,
            shore_foam: 1.0,
            distance_m: 2.0,
            azimuth: 0.0,
        });
        none.publish();
        render(&mut none, 120);
        let stats = none.voice_stats();
        assert!(stats.refused > 0);
        assert_eq!(stats.stolen, 0);
    }

    #[test]
    fn a_non_finite_gain_is_silent_and_the_cap_clamps() {
        let mut silent = engine(32, StealPolicy::Oldest);
        silent.set_gain(f32::NAN);
        silent.set_wind_gain(1.0);
        silent.set_voice_cap(0);
        silent.set_steal_policy(StealPolicy::Quietest);
        silent.publish();
        render(&mut silent, 1);
        let stats = silent.voice_stats();
        assert_eq!(stats.cap, 1);
        assert_eq!(stats.policy, StealPolicy::Quietest);
        let mut left = [1.0f32; BLOCK];
        let mut right = [1.0f32; BLOCK];
        silent.render_block(&mut left, &mut right);
        assert!(left.iter().chain(right.iter()).all(|sample| *sample == 0.0));

        let mut wide = engine(32, StealPolicy::Oldest);
        wide.set_voice_cap(10_000);
        wide.publish();
        render(&mut wide, 1);
        assert_eq!(wide.voice_stats().cap, RING_CAP as u32);
    }

    #[test]
    fn the_pinned_digest_is_stable() {
        let digest = reference_digest();
        assert_eq!(digest, reference_digest());
        assert_eq!(digest, REFERENCE_DIGEST, "pin {digest:#018x}");
    }
}
