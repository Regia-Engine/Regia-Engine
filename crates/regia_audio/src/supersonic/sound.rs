// SPDX-License-Identifier: MPL-2.0
//! Multi-branch retarded-time audio source (`docs/specs/16-audio.md` § 3h, ADR-15929).
//!
//! Renders up to [`MAX_RETARDED_ARRIVALS`] simultaneous causal arrivals of one static sound on
//! the audio thread with:
//! - Exact silence when no causal arrival exists (ahead of a Mach cone, or before a distant
//!   wavefront arrives).
//! - Signed variable-rate cubic Hermite resampling: positive rate plays forward, negative rate
//!   plays **backwards in time** on the approaching supersonic branch inside the Mach cone.
//! - Sub-sample-accurate birth delay and 12 ms raised-cosine birth/death envelopes so cone
//!   crossings and branch ends produce zero clicks.
//! - Per-branch stereo panning toward the retarded emission position and 4-pole ISO 9613-1
//!   kilometer-scale air absorption.
//! - Zero heap allocations and zero mutexes on the audio thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, Sender, bounded};
use kira::{
    Frame,
    info::Info,
    sound::{Sound, SoundData},
};

use crate::medium::MAX_CUTOFF_HZ;
use crate::sound::LoopRegion;
use crate::supersonic::atmosphere::AirAbsorptionFilter;
use crate::supersonic::retarded::{MAX_RETARDED_ARRIVALS, MAX_SUPERSONIC_DOPPLER_RATE};

/// Duration of the smooth anti-click fade when a retarded branch is born or ends, seconds.
const BRANCH_FADE_SECS: f32 = 0.012;
/// One-pole smoothing time constant for gain, pan and playback rate updates, seconds.
const PARAM_SMOOTH_SECS: f32 = 0.008;
/// Gentle proportional phase-lock gain pulling `cursor_secs` toward exact retarded emission time
/// after a caustic rate clamp settles without jumping or clicking.
const PHASE_LOCK_KP: f64 = 2.0;
/// Maximum phase error corrected gently before snapping on initial birth only.
const PHASE_LOCK_MAX_ERR_SECS: f64 = 0.25;

/// Target state for one retarded-time branch pushed from the game thread to the audio thread.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct RetardedBranchTarget {
    /// Whether this slot is currently carrying an arrival.
    pub active: bool,
    /// Monotonic generation id; incrementing it signals a newly born branch so the audio thread
    /// seeds `cursor_secs` to `source_time_secs` and starts its birth fade-in cleanly.
    pub generation: u32,
    /// Exact source time `tau - tau_start` (seconds) at the start of this frame.
    pub source_time_secs: f64,
    /// Sub-frame delay (seconds) before a newly born branch begins fading in.
    pub birth_delay_secs: f64,
    /// Signed playback rate (`> 0` forward, `< 0` time-reversed), already bounded.
    pub rate: f32,
    /// Linear spatial gain `0..=1` (rolloff, cone, medium offset, occlusion, emitter volume).
    pub gain: f32,
    /// Stereo pan `-1..=1` toward the retarded emission position.
    pub pan: f32,
    /// ISO 9613-1 stage-1 low-pass cutoff, Hz.
    pub air_fc1_hz: f32,
    /// ISO 9613-1 stage-2 low-pass cutoff, Hz.
    pub air_fc2_hz: f32,
}

impl Default for RetardedBranchTarget {
    fn default() -> Self {
        Self {
            active: false,
            generation: 0,
            source_time_secs: 0.0,
            birth_delay_secs: 0.0,
            rate: 1.0,
            gain: 0.0,
            pan: 0.0,
            air_fc1_hz: MAX_CUTOFF_HZ,
            air_fc2_hz: MAX_CUTOFF_HZ,
        }
    }
}

/// Complete fixed-size snapshot sent per frame from the game thread to [`RetardedSound`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RetardedSnapshot {
    pub branches: [RetardedBranchTarget; MAX_RETARDED_ARRIVALS],
    /// True while gameplay pause holds world voices.
    pub paused: bool,
}

/// Game-thread handle controlling a live [`RetardedSound`].
pub(crate) struct RetardedHandle {
    tx: Sender<RetardedSnapshot>,
    stop_flag: Arc<AtomicBool>,
}

impl RetardedHandle {
    /// Pushes the latest snapshot without blocking or allocating. If the audio thread has not
    /// drained yet, drops nothing critically stale because the bounded queue keeps the newest frames.
    pub(crate) fn update(&self, snapshot: RetardedSnapshot) {
        let _ = self.tx.try_send(snapshot);
    }

    /// Requests a smooth fade-out and termination of the voice.
    pub(crate) fn stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }
}

/// Kira [`SoundData`] constructing a [`RetardedSound`] and its [`RetardedHandle`].
pub(crate) struct RetardedSoundData {
    frames: Arc<[Frame]>,
    source_sample_rate: u32,
    loop_region: Option<(f64, f64)>,
}

impl RetardedSoundData {
    pub(crate) fn new(
        frames: Arc<[Frame]>,
        source_sample_rate: u32,
        loop_region: Option<LoopRegion>,
    ) -> Self {
        let duration = frames.len() as f64 / f64::from(source_sample_rate.max(1));
        let loop_bounds = loop_region.and_then(|region| {
            let start = if region.start_secs.is_finite() {
                region.start_secs.clamp(0.0, duration)
            } else {
                0.0
            };
            let end = region
                .end_secs
                .filter(|e| e.is_finite())
                .map_or(duration, |e| e.clamp(0.0, duration));
            (end - start > 1e-4).then_some((start, end))
        });
        Self {
            frames,
            source_sample_rate: source_sample_rate.max(1),
            loop_region: loop_bounds,
        }
    }
}

impl SoundData for RetardedSoundData {
    type Error = std::convert::Infallible;
    type Handle = RetardedHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        let (tx, rx) = bounded(8);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sound = RetardedSound::new(
            self.frames,
            self.source_sample_rate,
            self.loop_region,
            rx,
            Arc::clone(&stop_flag),
        );
        Ok((Box::new(sound), RetardedHandle { tx, stop_flag }))
    }
}

/// Per-branch DSP state living exclusively on the audio thread.
#[derive(Clone, Copy, Debug)]
struct BranchDsp {
    generation: u32,
    /// True while audible or fading out.
    running: bool,
    target_active: bool,
    birth_delay_secs: f64,
    cursor_secs: f64,
    target_source_time_secs: f64,
    target_rate: f32,
    current_rate: f32,
    target_gain: f32,
    current_gain: f32,
    target_pan: f32,
    current_pan: f32,
    envelope: f32,
    air_fc1_hz: f32,
    air_fc2_hz: f32,
    air_filter: AirAbsorptionFilter,
}

impl Default for BranchDsp {
    fn default() -> Self {
        Self {
            generation: 0,
            running: false,
            target_active: false,
            birth_delay_secs: 0.0,
            cursor_secs: 0.0,
            target_source_time_secs: 0.0,
            target_rate: 1.0,
            current_rate: 1.0,
            target_gain: 0.0,
            current_gain: 0.0,
            target_pan: 0.0,
            current_pan: 0.0,
            envelope: 0.0,
            air_fc1_hz: MAX_CUTOFF_HZ,
            air_fc2_hz: MAX_CUTOFF_HZ,
            air_filter: AirAbsorptionFilter::default(),
        }
    }
}

/// Real-time audio-thread renderer for a retarded-time emitter.
struct RetardedSound {
    frames: Arc<[Frame]>,
    source_sample_rate: f64,
    duration_secs: f64,
    loop_region: Option<(f64, f64)>,
    rx: Receiver<RetardedSnapshot>,
    stop_flag: Arc<AtomicBool>,
    paused: bool,
    master_fade: f32,
    branches: [BranchDsp; MAX_RETARDED_ARRIVALS],
}

impl RetardedSound {
    fn new(
        frames: Arc<[Frame]>,
        source_sample_rate: u32,
        loop_region: Option<(f64, f64)>,
        rx: Receiver<RetardedSnapshot>,
        stop_flag: Arc<AtomicBool>,
    ) -> Self {
        let rate = f64::from(source_sample_rate.max(1));
        let duration_secs = frames.len() as f64 / rate;
        Self {
            frames,
            source_sample_rate: rate,
            duration_secs,
            loop_region,
            rx,
            stop_flag,
            paused: false,
            master_fade: 1.0,
            branches: [BranchDsp::default(); MAX_RETARDED_ARRIVALS],
        }
    }

    fn apply_snapshot(&mut self, snap: RetardedSnapshot) {
        self.paused = snap.paused;
        for (slot, target) in self.branches.iter_mut().zip(snap.branches.iter()) {
            let safe_rate = if target.rate.is_finite() {
                target
                    .rate
                    .clamp(-MAX_SUPERSONIC_DOPPLER_RATE, MAX_SUPERSONIC_DOPPLER_RATE)
            } else {
                1.0
            };
            let safe_gain = if target.gain.is_finite() {
                target.gain.clamp(0.0, 2.0)
            } else {
                0.0
            };
            let safe_pan = if target.pan.is_finite() {
                target.pan.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            if target.active && (!slot.running || target.generation != slot.generation) {
                // Brand new branch (e.g. caustic birth or initial wavefront arrival): seed cursor
                // and parameters cleanly while starting envelope from 0.0 (no click).
                slot.generation = target.generation;
                slot.running = true;
                slot.target_active = true;
                slot.birth_delay_secs = if target.birth_delay_secs.is_finite() {
                    target.birth_delay_secs.max(0.0)
                } else {
                    0.0
                };
                slot.cursor_secs =
                    wrap_source_time(target.source_time_secs, self.duration_secs, self.loop_region);
                slot.target_source_time_secs = target.source_time_secs;
                slot.target_rate = safe_rate;
                slot.current_rate = safe_rate;
                slot.target_gain = safe_gain;
                slot.current_gain = safe_gain;
                slot.target_pan = safe_pan;
                slot.current_pan = safe_pan;
                slot.envelope = 0.0;
                slot.air_fc1_hz = target.air_fc1_hz;
                slot.air_fc2_hz = target.air_fc2_hz;
                slot.air_filter.reset();
            } else if target.active {
                slot.target_active = true;
                slot.target_source_time_secs = target.source_time_secs;
                slot.target_rate = safe_rate;
                slot.target_gain = safe_gain;
                slot.target_pan = safe_pan;
                slot.air_fc1_hz = target.air_fc1_hz;
                slot.air_fc2_hz = target.air_fc2_hz;
            } else {
                slot.target_active = false;
            }
        }
    }
}

#[inline]
fn sample_frames_at(
    frames: &[Frame],
    source_sample_rate: f64,
    duration_secs: f64,
    loop_region: Option<(f64, f64)>,
    time_secs: f64,
) -> Frame {
    let len = frames.len();
    if len == 0 {
        return Frame::ZERO;
    }
    let pos = if let Some((start, end)) = loop_region {
        let span = end - start;
        if span <= 1e-9 {
            return Frame::ZERO;
        }
        let wrapped = start + (time_secs - start).rem_euclid(span);
        wrapped * source_sample_rate
    } else {
        if time_secs < 0.0 || time_secs >= duration_secs {
            return Frame::ZERO;
        }
        time_secs * source_sample_rate
    };

    let i1 = pos.floor() as isize;
    let frac = (pos - i1 as f64) as f32;
    let fetch = |idx: isize| -> Frame {
        if let Some((start, end)) = loop_region {
            // A start within half a frame of the end rounds past the last frame.
            let s_idx = ((start * source_sample_rate).round() as isize).clamp(0, len as isize - 1);
            let e_idx = ((end * source_sample_rate).round() as isize).clamp(s_idx + 1, len as isize);
            let span = e_idx - s_idx;
            let w = s_idx + (idx - s_idx).rem_euclid(span);
            frames[w as usize]
        } else if idx < 0 || idx >= len as isize {
            Frame::ZERO
        } else {
            frames[idx as usize]
        }
    };

    let p0 = fetch(i1 - 1);
    let p1 = fetch(i1);
    let p2 = fetch(i1 + 1);
    let p3 = fetch(i1 + 2);
    Frame::new(
        catmull_rom(p0.left, p1.left, p2.left, p3.left, frac),
        catmull_rom(p0.right, p1.right, p2.right, p3.right, frac),
    )
}

/// 4-point Catmull-Rom cubic Hermite interpolation (works identically forward and backward).
#[inline]
fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
    let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let a2 = -0.5 * y0 + 0.5 * y2;
    let a3 = y1;
    a0 * t3 + a1 * t2 + a2 * t + a3
}

#[inline]
fn wrap_source_time(t: f64, duration_secs: f64, loop_region: Option<(f64, f64)>) -> f64 {
    if !t.is_finite() {
        return 0.0;
    }
    if let Some((start, end)) = loop_region {
        let span = end - start;
        if span > 1e-9 {
            return start + (t - start).rem_euclid(span);
        }
    }
    t.clamp(-0.05, duration_secs + 0.05)
}

impl Sound for RetardedSound {
    fn on_start_processing(&mut self) {
        let mut latest = None;
        while let Ok(snap) = self.rx.try_recv() {
            latest = Some(snap);
        }
        if let Some(snap) = latest {
            self.apply_snapshot(snap);
        }
    }

    fn process(&mut self, out: &mut [Frame], dt: f64, _info: &Info) {
        if !dt.is_finite() || dt <= 0.0 {
            out.fill(Frame::ZERO);
            return;
        }
        let rate = (1.0 / dt) as f32;
        let smooth_k = 1.0 - (-(dt as f32) / PARAM_SMOOTH_SECS).exp();
        let env_step = (dt as f32) / BRANCH_FADE_SECS;
        let stopping = self.stop_flag.load(Ordering::Acquire);

        for slot in &mut self.branches {
            if slot.running {
                slot.air_filter.set(slot.air_fc1_hz, slot.air_fc2_hz, rate);
            }
        }

        for frame in out.iter_mut() {
            // Smooth master pause / stop fade so pausing or despawning never clicks.
            let master_target = if stopping || self.paused { 0.0 } else { 1.0 };
            if self.master_fade < master_target {
                self.master_fade = (self.master_fade + env_step).min(master_target);
            } else if self.master_fade > master_target {
                self.master_fade = (self.master_fade - env_step).max(master_target);
            }

            if self.master_fade <= 0.0 && self.paused {
                *frame = Frame::ZERO;
                continue;
            }

            let mut mix_l = 0.0_f32;
            let mut mix_r = 0.0_f32;

            for slot in &mut self.branches {
                if !slot.running {
                    continue;
                }
                if slot.birth_delay_secs > 0.0 {
                    if slot.birth_delay_secs >= dt {
                        slot.birth_delay_secs -= dt;
                        continue;
                    }
                    // Fractional start inside this sample: clear delay and advance cursor by remainder.
                    let frac_dt = dt - slot.birth_delay_secs;
                    slot.birth_delay_secs = 0.0;
                    slot.cursor_secs += f64::from(slot.current_rate) * frac_dt;
                }

                // Smooth envelope (raised cosine of linear progress `envelope in 0..1`).
                if slot.target_active && !stopping {
                    slot.envelope = (slot.envelope + env_step).min(1.0);
                } else {
                    slot.envelope = (slot.envelope - env_step).max(0.0);
                    if slot.envelope <= 0.0 {
                        slot.running = false;
                        continue;
                    }
                }
                let env_gain = 0.5 * (1.0 - (std::f32::consts::PI * slot.envelope).cos());

                // Gentle phase-lock for non-looping sources so reversed bursts land on exact
                // emission times even after a brief caustic rate clamp near M_r = 1.
                let desired_rate = if self.loop_region.is_none() && slot.target_active {
                    let err = (slot.target_source_time_secs - slot.cursor_secs)
                        .clamp(-PHASE_LOCK_MAX_ERR_SECS, PHASE_LOCK_MAX_ERR_SECS);
                    slot.target_source_time_secs += f64::from(slot.target_rate) * dt;
                    let adj = f64::from(slot.target_rate) + PHASE_LOCK_KP * err;
                    // Keep direction sign matching `target_rate` so a reversed branch never flips forward.
                    let same_sign = if slot.target_rate < 0.0 {
                        adj.min(-0.1)
                    } else {
                        adj.max(0.1)
                    };
                    (same_sign as f32).clamp(-MAX_SUPERSONIC_DOPPLER_RATE, MAX_SUPERSONIC_DOPPLER_RATE)
                } else {
                    slot.target_rate
                };

                slot.current_rate += (desired_rate - slot.current_rate) * smooth_k;
                slot.current_gain += (slot.target_gain - slot.current_gain) * smooth_k;
                slot.current_pan += (slot.target_pan - slot.current_pan) * smooth_k;

                let sample = sample_frames_at(
                    &self.frames,
                    self.source_sample_rate,
                    self.duration_secs,
                    self.loop_region,
                    slot.cursor_secs,
                );
                slot.cursor_secs += f64::from(slot.current_rate) * dt;
                if let Some((start, end)) = self.loop_region {
                    let span = end - start;
                    if span > 1e-9 {
                        slot.cursor_secs = start + (slot.cursor_secs - start).rem_euclid(span);
                    }
                }

                // Equal-power stereo pan + branch gain + anti-click envelope + ISO 9613-1 air LP.
                let gain = slot.current_gain * env_gain;
                let p = (slot.current_pan + 1.0) * 0.5;
                let gl = (1.0 - p).max(0.0).sqrt() * gain;
                let gr = p.max(0.0).sqrt() * gain;
                let mono_or_stereo_l = sample.left * gl;
                let mono_or_stereo_r = sample.right * gr;
                let (fl, fr) = slot.air_filter.process_stereo(mono_or_stereo_l, mono_or_stereo_r);
                mix_l += fl;
                mix_r += fr;
            }

            let m_env = 0.5 * (1.0 - (std::f32::consts::PI * self.master_fade).cos());
            *frame = Frame::new(mix_l * m_env, mix_r * m_env);
        }
    }

    fn finished(&self) -> bool {
        self.stop_flag.load(Ordering::Acquire) && self.master_fade <= 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loop that starts within half a frame of the clip's end still has one frame to play.
    #[test]
    fn a_loop_at_the_very_end_of_a_clip_reads_its_last_frame() {
        let frames = [Frame::from_mono(0.1), Frame::from_mono(0.2)];
        let region = Some((0.000_39, 0.000_5));
        for i in 0..64 {
            let frame = sample_frames_at(&frames, 4_000.0, 0.000_5, region, f64::from(i) * 1e-5);
            assert!((frame.left - 0.2).abs() < 1e-6, "{i}: {}", frame.left);
        }
    }
}
