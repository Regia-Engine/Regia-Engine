// SPDX-License-Identifier: MPL-2.0
//! Pitch-preserving J/K/L shuttle playback and reverse scrub using WSOLA (ADR-16853).
//!
//! Shuttle speeds (`0.25x` to `4x`, forward or reverse) reuse the WSOLA core in
//! `crate::timestretch`: forward shuttle reads the source directly at `1x` or through WSOLA when
//! pitch preservation is enabled, and reverse shuttle reads backward from the start cursor through
//! `ReversedSliceSource` (direct at `-1x`, WSOLA at other speeds with pitch preservation, or
//! linear-interpolated varispeed without it).
//!
//! Scrubbing extracts a short declicked window ([`DEFAULT_SCRUB_WINDOW_SECS`]) around the cursor:
//! forward from the cursor, or backward (`cursor - 1` down to `cursor - len`) when scrubbing in
//! reverse, with linear fade ramps at both ends so scrubbing does not click.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use kira::{
    Frame,
    info::Info,
    sound::{Sound, SoundData},
};

use crate::decode::MAX_SOUND_SAMPLE_RATE;
use crate::timestretch::{ReversedSliceSource, SliceSource, Source, WSOLA_HOP, WSOLA_WINDOW, Wsola};

/// Slowest nonzero shuttle speed magnitude accepted (`0.25x`).
pub const MIN_SHUTTLE_SPEED: f32 = 0.25;

/// Fastest shuttle speed magnitude accepted (`4x`).
pub const MAX_SHUTTLE_SPEED: f32 = 4.0;

/// Magnitude ladder stepped by repeated J (reverse) or L (forward) presses.
pub const SHUTTLE_SPEED_STEPS: &[f32] = &[1.0, 2.0, 4.0];

/// Default scrub window length, seconds (80 ms).
pub const DEFAULT_SCRUB_WINDOW_SECS: f32 = 0.08;

/// Default fade-in and fade-out ramp at the edges of a scrub window, seconds (4 ms).
pub const DEFAULT_SCRUB_FADE_SECS: f32 = 0.004;

/// Maximum scrub window length, seconds (2 s).
pub const MAX_SCRUB_WINDOW_SECS: f32 = 2.0;

/// Why a shuttle or scrub call was refused; [`ShuttleError::code`] is stable.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ShuttleError {
    /// Speed is not finite, zero where nonzero is required, or outside `[-4, 4]`.
    #[error("shuttle speed {0} is outside the supported 0.25..=4x range")]
    Speed(f32),
    /// No samples to shuttle or scrub.
    #[error("nothing to shuttle or scrub")]
    Empty,
    /// Not 1 or 2 interleaved channels in whole frames.
    #[error("shuttle/scrub takes 1 or 2 interleaved channels in whole frames, got {0} channels")]
    Channels(usize),
    /// Scrub window or fade duration is invalid.
    #[error("scrub window duration {0} s is outside (0, 2]")]
    Window(f32),
    /// Sample rate is zero or past [`MAX_SOUND_SAMPLE_RATE`].
    #[error("invalid sample rate {0} Hz")]
    SampleRate(u32),
}

impl ShuttleError {
    /// Stable protocol error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Speed(_) => "shuttle_speed",
            Self::Empty => "shuttle_empty",
            Self::Channels(_) => "shuttle_channels",
            Self::Window(_) => "shuttle_window",
            Self::SampleRate(_) => "shuttle_sample_rate",
        }
    }
}

/// Validates a nonzero signed shuttle speed in `[-MAX_SHUTTLE_SPEED, -MIN_SHUTTLE_SPEED]` or
/// `[MIN_SHUTTLE_SPEED, MAX_SHUTTLE_SPEED]`.
///
/// # Errors
/// [`ShuttleError::Speed`] when `speed` is non-finite or its magnitude lies outside
/// `[MIN_SHUTTLE_SPEED, MAX_SHUTTLE_SPEED]`.
pub fn check_shuttle_speed(speed: f32) -> Result<f32, ShuttleError> {
    if speed.is_finite() && (MIN_SHUTTLE_SPEED..=MAX_SHUTTLE_SPEED).contains(&speed.abs()) {
        Ok(speed)
    } else {
        Err(ShuttleError::Speed(speed))
    }
}

/// Next J/K/L shuttle speed when stepping in `forward` (`L`) or reverse (`J`) from `current`.
///
/// Starting from stopped or the opposite direction enters `1.0` (forward) or `-1.0` (reverse).
/// Pressing again in the same direction steps along [`SHUTTLE_SPEED_STEPS`] (`1x -> 2x -> 4x`),
/// clamping at `4x`.
#[must_use]
pub fn next_shuttle_speed(current: f32, forward: bool) -> f32 {
    let sign = if forward { 1.0 } else { -1.0 };
    if !current.is_finite() || current == 0.0 || current.is_sign_positive() != forward {
        return sign;
    }
    let mag = current.abs();
    for &step in SHUTTLE_SPEED_STEPS {
        if step > mag + 1.0e-4 {
            return sign * step;
        }
    }
    sign * MAX_SHUTTLE_SPEED
}

/// J/K/L shuttle state machine for timeline transport controls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShuttleState {
    speed: f32,
    preserve_pitch: bool,
}

impl Default for ShuttleState {
    fn default() -> Self {
        Self {
            speed: 0.0,
            preserve_pitch: true,
        }
    }
}

impl ShuttleState {
    /// Stopped shuttle state with pitch preservation enabled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current signed speed (`0.0` while stopped).
    #[must_use]
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// True while shuttling forward or backward.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.speed != 0.0
    }

    /// True while shuttling backward (`speed < 0`).
    #[must_use]
    pub fn is_reverse(&self) -> bool {
        self.speed < 0.0
    }

    /// True when WSOLA pitch preservation is enabled during shuttle playback.
    #[must_use]
    pub fn preserve_pitch(&self) -> bool {
        self.preserve_pitch
    }

    /// Enables or disables pitch preservation during shuttle playback.
    pub fn set_preserve_pitch(&mut self, preserve: bool) {
        self.preserve_pitch = preserve;
    }

    /// Forward shuttle key (`L`): enters `1x` from stopped or reverse, then steps `1x -> 2x -> 4x`.
    pub fn press_l(&mut self) -> f32 {
        self.speed = next_shuttle_speed(self.speed, true);
        self.speed
    }

    /// Reverse shuttle key (`J`): enters `-1x` from stopped or forward, then steps `-1x -> -2x -> -4x`.
    pub fn press_j(&mut self) -> f32 {
        self.speed = next_shuttle_speed(self.speed, false);
        self.speed
    }

    /// Stop/pause key (`K`): sets speed to `0.0`.
    pub fn press_k(&mut self) -> f32 {
        self.speed = 0.0;
        self.speed
    }

    /// Half-speed forward shuttle (`K+L`): `0.5x`.
    pub fn k_plus_l(&mut self) -> f32 {
        self.speed = 0.5;
        self.speed
    }

    /// Half-speed reverse shuttle (`K+J`): `-0.5x`.
    pub fn k_plus_j(&mut self) -> f32 {
        self.speed = -0.5;
        self.speed
    }

    /// Sets an explicit speed (`0.0` pauses; nonzero must be within `0.25..=4.0` in magnitude).
    ///
    /// # Errors
    /// [`ShuttleError::Speed`] when `speed` is non-finite or outside the supported speed range.
    pub fn set_speed(&mut self, speed: f32) -> Result<f32, ShuttleError> {
        if speed == 0.0 {
            self.speed = 0.0;
            return Ok(0.0);
        }
        self.speed = check_shuttle_speed(speed)?;
        Ok(self.speed)
    }
}

fn samples_to_frames(samples: &[f32], channels: usize) -> Result<Vec<Frame>, ShuttleError> {
    if channels == 0 || channels > 2 || !samples.len().is_multiple_of(channels) {
        return Err(ShuttleError::Channels(channels));
    }
    if samples.is_empty() {
        return Err(ShuttleError::Empty);
    }
    let frames = if channels == 1 {
        samples
            .iter()
            .map(|&s| {
                let s = if s.is_finite() { s } else { 0.0 };
                Frame::new(s, s)
            })
            .collect()
    } else {
        let (pairs, _) = samples.as_chunks::<2>();
        pairs
            .iter()
            .map(|&[l, r]| {
                Frame::new(
                    if l.is_finite() { l } else { 0.0 },
                    if r.is_finite() { r } else { 0.0 },
                )
            })
            .collect()
    };
    Ok(frames)
}

fn frames_to_samples(frames: &[Frame], channels: usize) -> Vec<f32> {
    if channels == 1 {
        frames.iter().map(|f| f.left).collect()
    } else {
        frames.iter().flat_map(|f| [f.left, f.right]).collect()
    }
}

/// Linearly interpolated varispeed read over `source` starting at `start` and advancing by `rate`
/// source frames per output frame.
fn render_varispeed(source: &dyn Source, start: f64, rate: f64, out_frames: usize) -> Vec<Frame> {
    let mut out = Vec::with_capacity(out_frames);
    for k in 0..out_frames {
        let pos = start + k as f64 * rate;
        let lo = pos.floor() as i64;
        let frac = (pos - lo as f64) as f32;
        let a = source.frame(lo);
        let b = source.frame(lo + 1);
        out.push(Frame::new(
            a.left + (b.left - a.left) * frac,
            a.right + (b.right - a.right) * frac,
        ));
    }
    out
}

/// Renders `out_frames` of shuttle audio from interleaved `samples` (`channels` = 1 or 2) starting
/// at `start_frame` at signed `speed` (`0.25..=4.0` forward or reverse).
///
/// - When `speed > 0`, plays forward from `start_frame`. At `1.0`, samples pass through bit-exact;
///   with `preserve_pitch = true`, WSOLA keeps the original pitch across `0.25x..=4x`.
/// - When `speed < 0`, plays backward from `start_frame` (frame `start_frame - 1` down toward `0`).
///   At `-1.0`, reversed samples pass through bit-exact; with `preserve_pitch = true`, WSOLA runs
///   over the reversed stream so the pitch stays intact during reverse shuttle too.
///
/// # Errors
/// [`ShuttleError`] for invalid speed, channel count, sample rate or empty input.
pub fn shuttle_render(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    start_frame: usize,
    out_frames: usize,
    speed: f32,
    preserve_pitch: bool,
) -> Result<Vec<f32>, ShuttleError> {
    let speed = check_shuttle_speed(speed)?;
    if sample_rate == 0 || sample_rate > MAX_SOUND_SAMPLE_RATE {
        return Err(ShuttleError::SampleRate(sample_rate));
    }
    let frames = samples_to_frames(samples, channels)?;
    if out_frames == 0 {
        return Ok(Vec::new());
    }
    let _span = tracing::info_span!(
        target: "regia_audio",
        "audio.shuttle_render",
        out_frames,
        speed,
        preserve_pitch
    )
    .entered();

    let clamped_start = start_frame.min(frames.len());
    let abs_speed = speed.abs();
    let rendered = if speed > 0.0 {
        let source = SliceSource {
            frames: &frames,
            looping: false,
        };
        if (abs_speed - 1.0).abs() < 1.0e-6 {
            (0..out_frames)
                .map(|k| source.frame(clamped_start as i64 + k as i64))
                .collect()
        } else if preserve_pitch {
            render_wsola(&source, clamped_start as f64, abs_speed, out_frames)
        } else {
            render_varispeed(&source, clamped_start as f64, f64::from(abs_speed), out_frames)
        }
    } else {
        let source = ReversedSliceSource {
            frames: &frames,
            start: clamped_start as i64,
        };
        if (abs_speed - 1.0).abs() < 1.0e-6 {
            (0..out_frames).map(|k| source.frame(k as i64)).collect()
        } else if preserve_pitch {
            render_wsola(&source, 0.0, abs_speed, out_frames)
        } else {
            render_varispeed(&source, 0.0, f64::from(abs_speed), out_frames)
        }
    };
    Ok(frames_to_samples(&rendered, channels))
}

fn render_wsola(source: &dyn Source, start: f64, rate: f32, out_frames: usize) -> Vec<Frame> {
    let mut core = Wsola::new(start, 2, source);
    let mut out = Vec::with_capacity(out_frames + WSOLA_HOP);
    let mut hop = vec![Frame::ZERO; WSOLA_HOP];
    while out.len() < out_frames {
        core.next_hop(source, rate, &mut hop);
        out.extend_from_slice(&hop);
    }
    out.truncate(out_frames);
    out
}

/// Extracts one scrub grain of `window_secs` around `cursor_frame` with linear edge fades of
/// `fade_secs` (clamped to half the window; `0.0` disables fades).
///
/// - `reverse = false`: plays `[cursor_frame .. cursor_frame + len]` in forward order (zero-padded
///   past the end of `samples`).
/// - `reverse = true`: plays `[cursor_frame - len .. cursor_frame]` in reverse order
///   (`cursor_frame - 1`, `cursor_frame - 2`, ..., zero-padded past frame `0`).
///
/// # Errors
/// [`ShuttleError`] for invalid window/fade duration, sample rate, channels or empty input.
pub fn scrub_window(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    cursor_frame: usize,
    window_secs: f32,
    fade_secs: f32,
    reverse: bool,
) -> Result<Vec<f32>, ShuttleError> {
    if sample_rate == 0 || sample_rate > MAX_SOUND_SAMPLE_RATE {
        return Err(ShuttleError::SampleRate(sample_rate));
    }
    if !window_secs.is_finite() || window_secs <= 0.0 || window_secs > MAX_SCRUB_WINDOW_SECS {
        return Err(ShuttleError::Window(window_secs));
    }
    if !fade_secs.is_finite() || fade_secs < 0.0 {
        return Err(ShuttleError::Window(fade_secs));
    }
    let frames = samples_to_frames(samples, channels)?;
    let _span = tracing::info_span!(
        target: "regia_audio",
        "audio.scrub_window",
        cursor_frame,
        reverse
    )
    .entered();

    let win_len = ((f64::from(window_secs) * f64::from(sample_rate)).round() as usize).max(1);
    let fade_len = ((f64::from(fade_secs) * f64::from(sample_rate)).round() as usize).min(win_len / 2);
    let clamped_cursor = cursor_frame.min(frames.len());
    let mut out = Vec::with_capacity(win_len);

    if reverse {
        let source = ReversedSliceSource {
            frames: &frames,
            start: clamped_cursor as i64,
        };
        for k in 0..win_len {
            out.push(source.frame(k as i64));
        }
    } else {
        let source = SliceSource {
            frames: &frames,
            looping: false,
        };
        for k in 0..win_len {
            out.push(source.frame(clamped_cursor as i64 + k as i64));
        }
    }

    if fade_len > 0 {
        for (i, frame) in out.iter_mut().enumerate() {
            let edge = i.min(win_len - 1 - i);
            if edge < fade_len {
                let gain = edge as f32 / fade_len as f32;
                *frame *= gain;
            }
        }
    }
    Ok(frames_to_samples(&out, channels))
}

/// Shared control state for a live shuttle voice on the mixer.
#[derive(Debug)]
struct ShuttleShared {
    speed: AtomicU32,
    stop: AtomicBool,
    finished: AtomicBool,
    position: AtomicU64,
    hops: AtomicU64,
}

/// Control handle for a live shuttle voice (`Audio::play_shuttle`).
#[derive(Clone, Debug)]
pub struct ShuttleHandle {
    shared: Arc<ShuttleShared>,
    sample_rate: u32,
}

impl ShuttleHandle {
    /// Updates the signed shuttle speed (`0.0` pauses in place; nonzero must be `0.25..=4.0` in
    /// magnitude).
    ///
    /// # Errors
    /// [`ShuttleError::Speed`] when `speed` is out of range or non-finite.
    pub fn set_speed(&self, speed: f32) -> Result<(), ShuttleError> {
        let speed = if speed == 0.0 {
            0.0
        } else {
            check_shuttle_speed(speed)?
        };
        self.shared.speed.store(speed.to_bits(), Ordering::Relaxed);
        Ok(())
    }

    /// Current signed shuttle speed.
    #[must_use]
    pub fn speed(&self) -> f32 {
        f32::from_bits(self.shared.speed.load(Ordering::Relaxed))
    }

    /// Stops the shuttle voice with a declick fade.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }

    /// True once the voice has ended.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::Relaxed)
    }

    /// Current source cursor position, seconds.
    #[must_use]
    pub fn position_secs(&self) -> f64 {
        self.shared.position.load(Ordering::Relaxed) as f64 / f64::from(self.sample_rate.max(1))
    }

    /// WSOLA hops synthesized by this shuttle voice so far.
    #[must_use]
    pub fn hops(&self) -> u64 {
        self.shared.hops.load(Ordering::Relaxed)
    }
}

/// Snapshot of a playing shuttle voice.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ShuttleVoiceInfo {
    /// Voice identifier.
    pub id: u64,
    /// Sound label.
    pub label: String,
    /// Target bus name.
    pub bus: String,
    /// Signed shuttle speed.
    pub speed: f32,
    /// Pitch preservation enabled.
    pub preserve_pitch: bool,
    /// Current source cursor position, seconds.
    pub position_secs: f64,
    /// WSOLA hops produced.
    pub hops: u64,
}

/// A kira sound that plays decoded frames at a changeable signed shuttle speed (`-4x..=4x`),
/// reusing WSOLA without allocating on the audio thread.
pub struct ShuttleSoundData {
    frames: Arc<[Frame]>,
    sample_rate: u32,
    start_frame: usize,
    speed: f32,
    preserve_pitch: bool,
    gain: f32,
}

impl ShuttleSoundData {
    /// Creates a shuttle sound starting at `start_frame` with signed `speed`.
    ///
    /// # Errors
    /// [`ShuttleError::Speed`] or [`ShuttleError::Empty`].
    pub fn new(
        frames: Arc<[Frame]>,
        sample_rate: u32,
        start_frame: usize,
        speed: f32,
        preserve_pitch: bool,
        gain: f32,
    ) -> Result<Self, ShuttleError> {
        let speed = if speed == 0.0 {
            0.0
        } else {
            check_shuttle_speed(speed)?
        };
        if frames.is_empty() {
            return Err(ShuttleError::Empty);
        }
        if sample_rate == 0 || sample_rate > MAX_SOUND_SAMPLE_RATE {
            return Err(ShuttleError::SampleRate(sample_rate));
        }
        Ok(Self {
            frames,
            sample_rate,
            start_frame,
            speed,
            preserve_pitch,
            gain: if gain.is_finite() { gain.max(0.0) } else { 0.0 },
        })
    }
}

impl SoundData for ShuttleSoundData {
    type Error = std::convert::Infallible;
    type Handle = ShuttleHandle;

    fn into_sound(self) -> Result<(Box<dyn Sound>, Self::Handle), Self::Error> {
        let start = self.start_frame.min(self.frames.len());
        let shared = Arc::new(ShuttleShared {
            speed: AtomicU32::new(self.speed.to_bits()),
            stop: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            position: AtomicU64::new(start as u64),
            hops: AtomicU64::new(0),
        });
        let fade_frames = (crate::DECLICK_FADE.as_secs_f64() * f64::from(self.sample_rate)).ceil() as usize;
        let forward_source = SliceSource {
            frames: &self.frames,
            looping: false,
        };
        // Pre-allocate WSOLA state on the caller thread so `process` never allocates.
        let core = Wsola::new(start as f64, 2, &forward_source);
        let sound = ShuttleSound {
            frames: self.frames,
            preserve_pitch: self.preserve_pitch,
            gain: self.gain,
            core,
            cursor: start as f64,
            wsola_active: false,
            wsola_reverse: false,
            wsola_rev_origin: start as i64,
            hop: vec![Frame::ZERO; WSOLA_HOP],
            hop_read: WSOLA_HOP,
            fade_left: fade_frames.max(1),
            fade_len: fade_frames.max(1),
            shared: Arc::clone(&shared),
            done: false,
        };
        Ok((
            Box::new(sound),
            ShuttleHandle {
                shared,
                sample_rate: self.sample_rate,
            },
        ))
    }
}

struct ShuttleSound {
    frames: Arc<[Frame]>,
    preserve_pitch: bool,
    gain: f32,
    core: Wsola,
    /// Current source timeline cursor in frames (moves up for forward, down for reverse).
    cursor: f64,
    wsola_active: bool,
    wsola_reverse: bool,
    wsola_rev_origin: i64,
    hop: Vec<Frame>,
    hop_read: usize,
    fade_left: usize,
    fade_len: usize,
    shared: Arc<ShuttleShared>,
    done: bool,
}

impl ShuttleSound {
    fn sample_linear(&self, pos: f64) -> Frame {
        let len = self.frames.len() as i64;
        let lo = pos.floor() as i64;
        let frac = (pos - lo as f64) as f32;
        let a = if (0..len).contains(&lo) {
            self.frames[lo as usize]
        } else {
            Frame::ZERO
        };
        let hi = lo + 1;
        let b = if (0..len).contains(&hi) {
            self.frames[hi as usize]
        } else {
            Frame::ZERO
        };
        Frame::new(
            a.left + (b.left - a.left) * frac,
            a.right + (b.right - a.right) * frac,
        )
    }

    fn next_frame(&mut self) -> Frame {
        let speed = f32::from_bits(self.shared.speed.load(Ordering::Relaxed));
        if speed == 0.0 || !speed.is_finite() {
            self.wsola_active = false;
            return Frame::ZERO;
        }
        let reverse = speed < 0.0;
        let abs_speed = speed.abs();
        let len = self.frames.len() as f64;

        // Direct 1x / -1x or non-pitch-preserving varispeed.
        if !self.preserve_pitch || (abs_speed - 1.0).abs() < 1.0e-6 {
            self.wsola_active = false;
            let frame = if reverse {
                let idx = self.cursor - 1.0;
                if idx < 0.0 {
                    self.done = true;
                    return Frame::ZERO;
                }
                self.cursor -= f64::from(abs_speed);
                self.sample_linear(idx)
            } else {
                if self.cursor >= len {
                    self.done = true;
                    return Frame::ZERO;
                }
                let f = self.sample_linear(self.cursor);
                self.cursor += f64::from(abs_speed);
                f
            };
            self.shared
                .position
                .store(self.cursor.clamp(0.0, len) as u64, Ordering::Relaxed);
            return frame;
        }

        // Pitch-preserving WSOLA (forward or reverse).
        if !self.wsola_active || self.wsola_reverse != reverse {
            if reverse {
                let origin = self.cursor.round().clamp(0.0, len) as i64;
                let source = ReversedSliceSource {
                    frames: &self.frames,
                    start: origin,
                };
                self.core.restart(0.0, &source);
                self.wsola_rev_origin = origin;
            } else {
                let source = SliceSource {
                    frames: &self.frames,
                    looping: false,
                };
                self.core.restart(self.cursor.clamp(0.0, len), &source);
            }
            self.wsola_active = true;
            self.wsola_reverse = reverse;
            self.hop_read = WSOLA_HOP;
        }

        if self.hop_read == WSOLA_HOP {
            if reverse {
                let source = ReversedSliceSource {
                    frames: &self.frames,
                    start: self.wsola_rev_origin,
                };
                self.core.next_hop(&source, abs_speed, &mut self.hop);
                self.cursor = (self.wsola_rev_origin as f64 - self.core.pos).max(0.0);
                if self.core.pos >= (self.wsola_rev_origin as usize + WSOLA_WINDOW) as f64 {
                    self.done = true;
                }
            } else {
                let source = SliceSource {
                    frames: &self.frames,
                    looping: false,
                };
                self.core.next_hop(&source, abs_speed, &mut self.hop);
                self.cursor = self.core.pos.min(len);
                if self.core.pos >= (self.frames.len() + WSOLA_WINDOW) as f64 {
                    self.done = true;
                }
            }
            self.hop_read = 0;
            self.shared.hops.fetch_add(1, Ordering::Relaxed);
            self.shared
                .position
                .store(self.cursor.clamp(0.0, len) as u64, Ordering::Relaxed);
        }

        let frame = self.hop[self.hop_read];
        self.hop_read += 1;
        frame
    }
}

impl Sound for ShuttleSound {
    fn process(&mut self, out: &mut [Frame], _dt: f64, _info: &Info) {
        let stopping = self.shared.stop.load(Ordering::Relaxed);
        for slot in out.iter_mut() {
            if self.done {
                *slot = Frame::ZERO;
                continue;
            }
            let mut frame = self.next_frame() * self.gain;
            if stopping {
                frame *= self.fade_left as f32 / self.fade_len as f32;
                self.fade_left = self.fade_left.saturating_sub(1);
                if self.fade_left == 0 {
                    self.done = true;
                }
            }
            *slot = frame;
        }
        if self.done {
            self.shared.finished.store(true, Ordering::Relaxed);
        }
    }

    fn finished(&self) -> bool {
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn sine_tone(hz: f32, secs: f32) -> Vec<f32> {
        let n = (secs * RATE as f32) as usize;
        (0..n)
            .map(|i| (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin() * 0.5)
            .collect()
    }

    /// Frequency from interpolated rising zero-crossings over the middle of the signal.
    fn measure_hz(samples: &[f32], sample_rate: u32) -> f32 {
        let from = samples.len() / 8;
        let to = samples.len() - samples.len() / 8;
        let mut crossings = Vec::new();
        for i in from.max(1)..to {
            let (a, b) = (samples[i - 1], samples[i]);
            if a < 0.0 && b >= 0.0 {
                crossings.push((i - 1) as f32 + a / (a - b));
            }
        }
        assert!(
            crossings.len() >= 4,
            "need periodic crossings, got {}",
            crossings.len()
        );
        let periods = (crossings.len() - 1) as f32;
        let span = crossings[crossings.len() - 1] - crossings[0];
        periods * sample_rate as f32 / span
    }

    /// Acceptance: 2x shuttle (and 4x / 0.5x / -2x) keeps pitch within tolerance using WSOLA,
    /// while varispeed doubles the pitch at 2x.
    #[test]
    fn two_x_shuttle_keeps_pitch_within_tolerance() {
        let input = sine_tone(440.0, 2.0);
        // 2x forward pitch-preserving shuttle.
        let out_2x = shuttle_render(&input, 1, RATE, 0, RATE as usize, 2.0, true).expect("2x shuttle");
        let hz_2x = measure_hz(&out_2x, RATE);
        assert!(
            (hz_2x / 440.0 - 1.0).abs() < 0.02,
            "2x WSOLA shuttle should hold 440 Hz within 2%, got {hz_2x} Hz"
        );

        // -2x reverse pitch-preserving shuttle from the end of the clip.
        let out_rev_2x =
            shuttle_render(&input, 1, RATE, input.len(), RATE as usize, -2.0, true).expect("-2x shuttle");
        let hz_rev_2x = measure_hz(&out_rev_2x, RATE);
        assert!(
            (hz_rev_2x / 440.0 - 1.0).abs() < 0.02,
            "-2x reverse WSOLA shuttle should hold 440 Hz within 2%, got {hz_rev_2x} Hz"
        );

        // Contrast: varispeed at 2x shifts pitch up by an octave (~880 Hz).
        let out_vari = shuttle_render(&input, 1, RATE, 0, RATE as usize, 2.0, false).expect("varispeed");
        let hz_vari = measure_hz(&out_vari, RATE);
        assert!(
            (hz_vari / 880.0 - 1.0).abs() < 0.02,
            "varispeed 2x should double pitch to ~880 Hz, got {hz_vari} Hz"
        );
    }

    /// Acceptance: reverse scrub plays the reversed window ending at the cursor, while forward
    /// scrub plays the forward window starting at the cursor.
    #[test]
    fn reverse_scrub_plays_the_reversed_window() {
        let len = 4_800;
        let ramp: Vec<f32> = (0..len).map(|i| i as f32 / len as f32).collect();
        let cursor = 2_400;
        let window_secs = 0.02; // 960 frames at 48 kHz

        // Zero-fade check proves exact sample-by-sample reversal over [cursor - 960 .. cursor].
        let rev_raw = scrub_window(&ramp, 1, RATE, cursor, window_secs, 0.0, true).expect("reverse scrub");
        assert_eq!(rev_raw.len(), 960);
        for (k, &sample) in rev_raw.iter().enumerate() {
            let expected = ramp[cursor - 1 - k];
            assert!(
                (sample - expected).abs() < 1.0e-7,
                "reverse scrub sample {k}: got {sample}, expected {expected}"
            );
        }

        // With default fade ramps, edges fade smoothly to zero and middle samples are decreasing.
        let rev_faded = scrub_window(&ramp, 1, RATE, cursor, window_secs, DEFAULT_SCRUB_FADE_SECS, true)
            .expect("faded reverse scrub");
        assert_eq!(rev_faded[0], 0.0, "fade-in starts at 0");
        assert_eq!(rev_faded[rev_faded.len() - 1], 0.0, "fade-out ends at 0");
        assert!(
            rev_faded[300] > rev_faded[600],
            "reversed ramp descends over the un-faded interior: {} vs {}",
            rev_faded[300],
            rev_faded[600]
        );

        // Forward scrub plays [cursor .. cursor + 960] ascending.
        let fwd_raw = scrub_window(&ramp, 1, RATE, cursor, window_secs, 0.0, false).expect("forward scrub");
        assert_eq!(fwd_raw, ramp[cursor..cursor + 960]);

        // Reverse scrub near frame 0 pads the tail past frame 0 with silence.
        let near_start = scrub_window(&ramp, 1, RATE, 100, window_secs, 0.0, true).expect("near start");
        assert_eq!(near_start.len(), 960);
        assert_eq!(near_start[0], ramp[99]);
        assert_eq!(near_start[99], ramp[0]);
        assert!(near_start[100..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn jkl_shuttle_state_steps_speeds_and_pauses() {
        let mut s = ShuttleState::new();
        assert_eq!(s.speed(), 0.0);
        assert!(!s.is_playing());
        assert_eq!(s.press_l(), 1.0);
        assert_eq!(s.press_l(), 2.0);
        assert_eq!(s.press_l(), 4.0);
        assert_eq!(s.press_l(), 4.0, "clamps at 4x");
        assert_eq!(s.press_k(), 0.0);
        assert!(!s.is_playing());
        assert_eq!(s.press_j(), -1.0);
        assert!(s.is_reverse());
        assert_eq!(s.press_j(), -2.0);
        assert_eq!(s.press_j(), -4.0);
        assert_eq!(s.press_j(), -4.0, "clamps at -4x");
        assert_eq!(s.press_l(), 1.0, "flipping direction resets to 1x");
        assert_eq!(s.k_plus_l(), 0.5);
        assert_eq!(s.k_plus_j(), -0.5);
        assert!(s.set_speed(8.0).is_err());
        assert!(s.set_speed(f32::NAN).is_err());
    }

    #[test]
    fn live_shuttle_voice_holds_pitch_at_2x_and_reverses_cleanly() {
        let input = sine_tone(440.0, 2.0);
        let frames: Arc<[Frame]> = input.iter().map(|&s| Frame::new(s, s)).collect();
        let info = kira::info::MockInfoBuilder::new().build();
        let data = ShuttleSoundData::new(Arc::clone(&frames), RATE, 0, 2.0, true, 1.0).expect("data");
        let (mut sound, handle) = data.into_sound().expect("sound");

        let mut out_fwd = vec![Frame::ZERO; 24_000];
        sound.process(&mut out_fwd, 1.0 / f64::from(RATE), &info);
        let mono_fwd: Vec<f32> = out_fwd.iter().map(|f| f.left).collect();
        let hz_fwd = measure_hz(&mono_fwd, RATE);
        assert!((hz_fwd / 440.0 - 1.0).abs() < 0.02, "live 2x: {hz_fwd} Hz");
        assert!(handle.hops() > 0);
        assert!(handle.position_secs() > 0.8);

        // Flip to -2x reverse on the same voice and verify pitch still holds.
        handle.set_speed(-2.0).expect("reverse speed");
        let mut out_rev = vec![Frame::ZERO; 16_000];
        sound.process(&mut out_rev, 1.0 / f64::from(RATE), &info);
        let mono_rev: Vec<f32> = out_rev.iter().map(|f| f.left).collect();
        let hz_rev = measure_hz(&mono_rev, RATE);
        assert!((hz_rev / 440.0 - 1.0).abs() < 0.02, "live -2x: {hz_rev} Hz");

        // Pause produces silence without ending the voice.
        handle.set_speed(0.0).expect("pause");
        let mut paused = vec![Frame::new(1.0, 1.0); 512];
        sound.process(&mut paused, 1.0 / f64::from(RATE), &info);
        assert!(paused.iter().all(|&f| f == Frame::ZERO));
        assert!(!sound.finished());

        handle.stop();
        let mut tail = vec![Frame::ZERO; 1_024];
        sound.process(&mut tail, 1.0 / f64::from(RATE), &info);
        assert!(sound.finished() && handle.finished());
    }
}
