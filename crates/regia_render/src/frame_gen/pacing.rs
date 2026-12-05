// SPDX-License-Identifier: MPL-2.0
//! Present pacing for generated frames (ADR-514 § 4).
//!
//! With frame generation every rendered ("real") frame yields two presents: the frame
//! interpolated between the previous and this real frame, then the real frame itself. The goal is
//! to show each image for the same time. The pacer keeps a moving average of the real frame
//! interval (spikes clamped so one hitch does not throw the estimate), presents the generated
//! frame as soon as both it and the half interval since the last present are due, and the real
//! frame half an interval later. This follows the behaviour the FidelityFX SDK v1.1.4 documents for
//! its frame interpolation swap chain (`docs/techniques/frame-interpolation-swap-chain.md`, MIT):
//! a moving average of several frames, the generated frame first, then the real frame after the
//! target delta. The code is Regia Engine's own: it takes timestamps from the caller and holds no
//! clock, so tests drive it with fixed steps.
//!
//! While it keeps generating, the pacer places each generated present at the midpoint of the
//! interval between the two real presents around it (ADR-10170): the generated image shows the
//! scene half way between those two frames, so it must also be shown half way between them. The
//! real present goes out a target latency after its frame is ready: half the average interval
//! plus a jitter margin (the spread of the recent intervals over their average, the playout
//! margin of an adaptive jitter buffer), so a frame that is late by no more than the recent
//! spread keeps the cadence. A frame later than that stretches its interval to keep the
//! midpoint; one later than a whole average interval (a hitch) presents its generated image at
//! once.

use std::collections::VecDeque;

/// Tuning of the [`FramePacer`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PacingConfig {
    /// Real frame intervals in the moving average.
    pub window: usize,
    /// Intervals needed before the first generated frame.
    pub min_samples: usize,
    /// An interval longer than this multiple of the average counts as this multiple.
    pub spike_factor: f32,
    /// Below this real frame rate the pacer presents real frames only.
    pub min_base_fps: f32,
    /// Real frames to hold off after generation dropped under the floor. Doubles on each drop, up
    /// to [`Self::retry_frames_max`]: on a vsync swap chain two presents per tick halve the real
    /// frame rate, which can itself cross the floor, and generation must not flap with it.
    pub retry_frames: u32,
    /// The longest hold-off, in real frames.
    pub retry_frames_max: u32,
}

impl Default for PacingConfig {
    fn default() -> Self {
        Self {
            window: 8,
            min_samples: 2,
            spike_factor: 2.0,
            min_base_fps: 55.0,
            retry_frames: 120,
            retry_frames_max: 3840,
        }
    }
}

/// Why a real frame is presented without a generated frame before it. The codes are part of the
/// agent protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PacingSkip {
    /// Frame generation is off.
    Disabled,
    /// Not enough real frames measured yet (start, or after [`FramePacer::reset_history`]).
    Warmup,
    /// A camera cut or history reset: there is nothing to interpolate from.
    Reset,
    /// The average real frame rate is under [`PacingConfig::min_base_fps`].
    BaseRateTooLow,
}

impl PacingSkip {
    /// The protocol code (lowercase ASCII and `_`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Warmup => "warmup",
            Self::Reset => "reset",
            Self::BaseRateTooLow => "base_rate_too_low",
        }
    }
}

/// When to present, for one real frame. Times are on the caller's clock, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacingDecision {
    /// Present the generated frame at `generated_at_ns`, then the real frame at `real_at_ns`.
    Generate {
        /// Target time of the generated (interpolated) present.
        generated_at_ns: u64,
        /// Target time of the real present.
        real_at_ns: u64,
        /// The target delta between the generated and the real present: half the average real
        /// frame interval at a steady rate; under jitter, half the interval between the real
        /// presents around the generated one (ADR-10170).
        interval_ns: u64,
    },
    /// Present the real frame only.
    RealOnly {
        /// Target time of the real present.
        present_at_ns: u64,
        /// Why no generated frame comes first.
        reason: PacingSkip,
    },
}

/// Counters since the pacer was created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacingStats {
    /// Real frames seen.
    pub real_frames: u64,
    /// Generated frames scheduled.
    pub generated: u64,
    /// Real-only presents because frame generation was off.
    pub skipped_disabled: u64,
    /// Real-only presents during warm-up.
    pub skipped_warmup: u64,
    /// Real-only presents on a reset.
    pub skipped_reset: u64,
    /// Real-only presents because the base rate was too low.
    pub skipped_base_rate: u64,
}

/// The frame pacer: one per presented window.
///
/// `clone_from` reuses the target's interval history, so the frame-generation present path can
/// keep a copy of the pacer every tick without allocating.
#[derive(Debug, Default)]
pub struct FramePacer {
    /// Tuning; may change between frames.
    pub config: PacingConfig,
    intervals: VecDeque<u64>,
    last_ready_ns: Option<u64>,
    last_present_ns: Option<u64>,
    stats: PacingStats,
    /// The last frame generated.
    generating: bool,
    /// Frames generated in a row.
    generated_run: u32,
    /// The current hold-off length (0 = none yet).
    hold_off: u32,
    /// Frames left in the hold-off.
    hold_left: u32,
}

impl Clone for FramePacer {
    fn clone(&self) -> Self {
        let mut pacer = Self::default();
        pacer.clone_from(self);
        pacer
    }

    fn clone_from(&mut self, source: &Self) {
        // Every field by name, so a new one cannot be left out.
        let Self {
            config,
            intervals,
            last_ready_ns,
            last_present_ns,
            stats,
            generating,
            generated_run,
            hold_off,
            hold_left,
        } = source;
        self.config = *config;
        self.intervals.clone_from(intervals);
        self.last_ready_ns = *last_ready_ns;
        self.last_present_ns = *last_present_ns;
        self.stats = *stats;
        self.generating = *generating;
        self.generated_run = *generated_run;
        self.hold_off = *hold_off;
        self.hold_left = *hold_left;
    }
}

impl FramePacer {
    /// A pacer with `config`.
    #[must_use]
    pub fn new(config: PacingConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    /// The moving average of the real frame interval, once one interval is measured.
    #[must_use]
    pub fn average_interval_ns(&self) -> Option<u64> {
        let n = self.intervals.len() as u64;
        (n > 0).then(|| self.intervals.iter().sum::<u64>() / n)
    }

    /// The real frame rate the average implies.
    #[must_use]
    pub fn base_fps(&self) -> Option<f32> {
        self.average_interval_ns()
            .filter(|&ns| ns > 0)
            .map(|ns| (1.0e9 / ns as f64) as f32)
    }

    /// How much later each real frame reaches the screen with frame generation: half an
    /// average interval (the real frame waits behind the generated one) plus the jitter margin
    /// ([`Self::jitter_margin_ns`]). The interpolation's GPU time comes on top.
    #[must_use]
    pub fn added_latency_ns(&self) -> Option<u64> {
        self.average_interval_ns()
            .map(|ns| ns / 2 + self.jitter_margin_ns().unwrap_or(0))
    }

    /// The jitter margin of the real present's target latency: how far the longest interval in
    /// the window lies over the average, at most half the average (ADR-10170). Zero at a steady
    /// rate.
    #[must_use]
    pub fn jitter_margin_ns(&self) -> Option<u64> {
        let average = self.average_interval_ns()?;
        let longest = self.intervals.iter().copied().max()?;
        Some(longest.saturating_sub(average).min(average / 2))
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> PacingStats {
        self.stats
    }

    /// Forgets the measured intervals (a resize, a device change or a long pause); the next
    /// frames warm up again. The counters stay.
    pub fn reset_history(&mut self) {
        self.intervals.clear();
        self.last_ready_ns = None;
    }

    /// One real frame finished rendering at `ready_ns`. `reset` marks a camera cut or a history
    /// reset; `enabled` is the player's choice. Returns when to present.
    pub fn on_real_frame(&mut self, ready_ns: u64, reset: bool, enabled: bool) -> PacingDecision {
        self.stats.real_frames += 1;
        let was_generating = self.generating;
        if let Some(last) = self.last_ready_ns
            && ready_ns > last
        {
            let interval = ready_ns - last;
            let clamped = match self.average_interval_ns() {
                Some(avg) => interval.min((avg as f64 * f64::from(self.config.spike_factor.max(1.0))) as u64),
                None => interval,
            };
            self.intervals.push_back(clamped);
            while self.intervals.len() > self.config.window.max(1) {
                self.intervals.pop_front();
            }
        }
        self.last_ready_ns = Some(ready_ns.max(self.last_ready_ns.unwrap_or(0)));

        let average = self.average_interval_ns();
        let max_interval_ns = 1.0e9 / f64::from(self.config.min_base_fps.max(1.0));
        let too_slow = average.is_none_or(|avg| avg as f64 > max_interval_ns);
        let skip = if !enabled {
            Some(PacingSkip::Disabled)
        } else if reset {
            Some(PacingSkip::Reset)
        } else if self.intervals.len() < self.config.min_samples.max(1) {
            Some(PacingSkip::Warmup)
        } else if too_slow || self.hold_left > 0 {
            Some(PacingSkip::BaseRateTooLow)
        } else {
            None
        };
        if skip == Some(PacingSkip::BaseRateTooLow) {
            if self.generating {
                // Generation just crossed the floor: stay off for a while, longer each time.
                self.hold_off = (self.hold_off * 2)
                    .max(self.config.retry_frames)
                    .min(self.config.retry_frames_max);
                self.hold_left = self.hold_off;
            }
            self.hold_left = self.hold_left.saturating_sub(1);
        }
        if skip.is_none() {
            self.generated_run = self.generated_run.saturating_add(1);
            // Running for as long as it was held off means the last drop was a hitch, not two
            // presents crossing the floor by themselves: the next drop starts over.
            if self.generated_run >= self.hold_off {
                self.hold_off = 0;
            }
        } else {
            self.generated_run = 0;
        }
        self.generating = skip.is_none();

        match (skip, average) {
            (None, Some(avg)) => {
                let half = avg / 2;
                let (generated_at_ns, real_at_ns) = match self.last_present_ns {
                    // Generating already: the generated present at the midpoint (ADR-10170).
                    Some(last) if was_generating => MidInterval {
                        last_real_ns: last,
                        ready_ns,
                        average_ns: avg,
                        latency_ns: half + self.jitter_margin_ns().unwrap_or(0),
                    }
                    .schedule(),
                    // The first generated frame after real-only presents: the latency steps up
                    // from none to half an interval here, so the previous real image shows for a
                    // whole interval and the generated one for half.
                    Some(last) => {
                        let generated = ready_ns.max(last + half);
                        (generated, generated + half)
                    }
                    None => (ready_ns, ready_ns + half),
                };
                self.last_present_ns = Some(real_at_ns);
                self.stats.generated += 1;
                PacingDecision::Generate {
                    generated_at_ns,
                    real_at_ns,
                    interval_ns: real_at_ns - generated_at_ns,
                }
            }
            (reason, _) => {
                let reason = reason.unwrap_or(PacingSkip::Warmup);
                let counter = match reason {
                    PacingSkip::Disabled => &mut self.stats.skipped_disabled,
                    PacingSkip::Warmup => &mut self.stats.skipped_warmup,
                    PacingSkip::Reset => &mut self.stats.skipped_reset,
                    PacingSkip::BaseRateTooLow => &mut self.stats.skipped_base_rate,
                };
                *counter += 1;
                let present_at_ns = self.last_present_ns.map_or(ready_ns, |last| ready_ns.max(last));
                self.last_present_ns = Some(present_at_ns);
                PacingDecision::RealOnly {
                    present_at_ns,
                    reason,
                }
            }
        }
    }
}

/// The presents of one real frame while generation runs (ADR-10170): the generated image at the
/// midpoint between the last real present and this frame's real present, never before the frame
/// is ready.
#[derive(Debug, Clone, Copy)]
struct MidInterval {
    /// The last real present's target time.
    last_real_ns: u64,
    /// When this real frame finished.
    ready_ns: u64,
    /// The average real frame interval.
    average_ns: u64,
    /// The target from ready to the real present: half an interval plus the jitter margin.
    latency_ns: u64,
}

impl MidInterval {
    /// `(generated_at_ns, real_at_ns)`.
    fn schedule(self) -> (u64, u64) {
        let Self {
            last_real_ns: last,
            ready_ns: ready,
            average_ns: average,
            latency_ns: latency,
        } = self;
        let half = average / 2;
        let late = ready.saturating_sub(last);
        let real = if late <= latency {
            // On time: the real image a target latency after its frame. A frame ready before the
            // last real image was even shown still keeps its images half an interval apart.
            (ready + latency).max(last + half)
        } else if late <= average {
            // Late by more than the margin: the interval stretches so the generated image, shown
            // the moment the frame is ready, still sits at its midpoint.
            ready + late
        } else {
            // A hitch: the screen already held the last image for over an interval. Show the
            // generated image now and the real one at the usual latency.
            return (ready, ready + latency);
        };
        (last + (real - last) / 2, real)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60 fps in whole nanoseconds.
    const STEP: u64 = 16_666_666;

    /// Every present time of `decisions`, in order.
    fn presents(decisions: &[PacingDecision]) -> Vec<u64> {
        let mut out = Vec::new();
        for d in decisions {
            match *d {
                PacingDecision::Generate {
                    generated_at_ns,
                    real_at_ns,
                    ..
                } => {
                    out.push(generated_at_ns);
                    out.push(real_at_ns);
                }
                PacingDecision::RealOnly { present_at_ns, .. } => out.push(present_at_ns),
            }
        }
        out
    }

    #[test]
    fn a_steady_frame_rate_presents_at_even_half_intervals() {
        let mut pacer = FramePacer::default();
        let decisions: Vec<_> = (0..20)
            .map(|i| pacer.on_real_frame(i * STEP, false, true))
            .collect();
        // Frame 0 has no interval, frame 1 has one: both warm up.
        for d in &decisions[..2] {
            assert!(
                matches!(
                    d,
                    PacingDecision::RealOnly {
                        reason: PacingSkip::Warmup,
                        ..
                    }
                ),
                "{d:?}"
            );
        }
        let times = presents(&decisions[2..]);
        assert_eq!(times.len(), 36);
        for pair in times.windows(2) {
            assert_eq!(pair[1] - pair[0], STEP / 2, "{times:?}");
        }
        // The generated frame goes out when its real frame is ready; the real one half a frame later.
        for (i, d) in decisions.iter().enumerate().skip(2) {
            let ready = i as u64 * STEP;
            assert_eq!(
                *d,
                PacingDecision::Generate {
                    generated_at_ns: ready,
                    real_at_ns: ready + STEP / 2,
                    interval_ns: STEP / 2
                }
            );
        }
        assert_eq!(pacer.added_latency_ns(), Some(STEP / 2));
        let fps = pacer.base_fps().unwrap_or(0.0);
        assert!((fps - 60.0).abs() < 0.01, "{fps}");
        let stats = pacer.stats();
        assert_eq!(
            (stats.real_frames, stats.generated, stats.skipped_warmup),
            (20, 18, 2)
        );
    }

    #[test]
    fn presents_never_precede_their_frame_or_each_other_under_jitter() {
        let mut pacer = FramePacer::new(PacingConfig {
            min_base_fps: 20.0,
            ..PacingConfig::default()
        });
        // Deterministic uneven intervals between 12 and 21 ms, plus one 80 ms hitch.
        let mut ready = 0u64;
        let mut last_present = 0u64;
        for i in 0..64u64 {
            let step = if i == 30 {
                80_000_000
            } else {
                12_000_000 + (i * 7_919 % 9) * 1_000_000
            };
            ready += step;
            match pacer.on_real_frame(ready, false, true) {
                PacingDecision::Generate {
                    generated_at_ns,
                    real_at_ns,
                    interval_ns,
                } => {
                    assert!(generated_at_ns >= ready);
                    assert!(generated_at_ns >= last_present);
                    assert_eq!(real_at_ns, generated_at_ns + interval_ns);
                    last_present = real_at_ns;
                }
                PacingDecision::RealOnly { present_at_ns, .. } => {
                    assert!(present_at_ns >= ready && present_at_ns >= last_present);
                    last_present = present_at_ns;
                }
            }
            // The real frame never waits more than one average interval behind its ready time
            // (half for the generated present, half for itself), even after the hitch.
            let avg = pacer.average_interval_ns().unwrap_or(0);
            assert!(last_present <= ready + avg.max(80_000_000), "frame {i}");
        }
    }

    #[test]
    fn a_hitch_moves_the_average_by_at_most_the_spike_clamp() {
        let mut pacer = FramePacer::default();
        for i in 0..8 {
            pacer.on_real_frame(i * STEP, false, true);
        }
        let before = pacer.average_interval_ns().unwrap_or(0);
        assert_eq!(before, STEP);
        // A 200 ms hitch counts as 2 × the average.
        pacer.on_real_frame(7 * STEP + 200_000_000, false, true);
        let after = pacer.average_interval_ns().unwrap_or(0);
        assert_eq!(after, (7 * STEP + 2 * STEP) / 8);
    }

    #[test]
    fn the_window_keeps_only_the_latest_intervals() {
        let mut pacer = FramePacer::default();
        let mut t = 0;
        for _ in 0..10 {
            t += 2 * STEP;
            pacer.on_real_frame(t, false, true);
        }
        // Eight quick frames replace every slow interval (each within the spike clamp).
        for _ in 0..8 {
            t += STEP;
            pacer.on_real_frame(t, false, true);
        }
        assert_eq!(pacer.average_interval_ns(), Some(STEP));
    }

    #[test]
    fn reset_disabled_and_low_rate_present_the_real_frame_only() {
        let mut pacer = FramePacer::default();
        for i in 0..4 {
            pacer.on_real_frame(i * STEP, false, true);
        }
        assert_eq!(
            pacer.on_real_frame(4 * STEP, true, true),
            PacingDecision::RealOnly {
                present_at_ns: 4 * STEP,
                reason: PacingSkip::Reset
            }
        );
        // The interval measured across the reset still counts: the next frame generates again.
        assert!(matches!(
            pacer.on_real_frame(5 * STEP, false, true),
            PacingDecision::Generate { .. }
        ));
        assert!(matches!(
            pacer.on_real_frame(6 * STEP, false, false),
            PacingDecision::RealOnly {
                reason: PacingSkip::Disabled,
                ..
            }
        ));
        // 30 fps under the 55 fps floor.
        let mut slow = FramePacer::default();
        let decisions: Vec<_> = (0..6)
            .map(|i| slow.on_real_frame(i * 2 * STEP, false, true))
            .collect();
        assert!(matches!(
            decisions[5],
            PacingDecision::RealOnly {
                reason: PacingSkip::BaseRateTooLow,
                ..
            }
        ));
        let stats = slow.stats();
        assert_eq!(
            (stats.skipped_warmup, stats.skipped_base_rate, stats.generated),
            (2, 4, 0)
        );
        let stats = pacer.stats();
        assert_eq!(
            (stats.skipped_reset, stats.skipped_disabled, stats.generated),
            (1, 1, 3)
        );
    }

    #[test]
    fn reset_history_warms_up_again_and_codes_are_snake_case() {
        let mut pacer = FramePacer::default();
        for i in 0..4 {
            pacer.on_real_frame(i * STEP, false, true);
        }
        pacer.reset_history();
        assert_eq!(pacer.average_interval_ns(), None);
        assert!(matches!(
            pacer.on_real_frame(10 * STEP, false, true),
            PacingDecision::RealOnly {
                reason: PacingSkip::Warmup,
                ..
            }
        ));
        for skip in [
            PacingSkip::Disabled,
            PacingSkip::Warmup,
            PacingSkip::Reset,
            PacingSkip::BaseRateTooLow,
        ] {
            assert!(skip.code().bytes().all(|c| c.is_ascii_lowercase() || c == b'_'));
        }
    }

    /// The real intervals of a vsync swap chain at 60 Hz: 16.7 ms while real frames only, 33.3 ms
    /// while each tick presents twice.
    fn vsync_interval(generated: bool) -> u64 {
        if generated { 2 * STEP } else { STEP }
    }

    #[test]
    fn crossing_the_floor_holds_generation_off_longer_each_time() {
        // The floor sits between the two rates, the case that flaps without the hold-off.
        let mut pacer = FramePacer::new(PacingConfig {
            min_base_fps: 45.0,
            retry_frames: 20,
            retry_frames_max: 80,
            ..PacingConfig::default()
        });
        let mut now = 0;
        let mut generated_last = false;
        let mut runs_off = Vec::new();
        let mut off = 0u32;
        for _ in 0..600 {
            now += vsync_interval(generated_last);
            let decision = pacer.on_real_frame(now, false, true);
            let generate = matches!(decision, PacingDecision::Generate { .. });
            if generate {
                if off > 0 {
                    runs_off.push(off);
                }
                off = 0;
            } else {
                off += 1;
            }
            generated_last = generate;
        }
        // Warm-up first, then hold-offs of 20, 40, 80, 80 (each drop also takes the frames the
        // moving average needs to fall back under the floor).
        assert!(runs_off.len() >= 3, "{runs_off:?}");
        let holds = &runs_off[1..];
        assert!(holds.windows(2).all(|w| w[1] >= w[0]), "{runs_off:?}");
        assert!(holds.iter().all(|&h| h <= 80 + 16), "{runs_off:?}");
        assert!(holds[0] >= 20 && holds[holds.len() - 1] >= 80, "{runs_off:?}");
    }

    #[test]
    fn a_run_as_long_as_the_hold_off_forgets_it() {
        let mut pacer = FramePacer::new(PacingConfig {
            min_base_fps: 45.0,
            retry_frames: 10,
            retry_frames_max: 80,
            ..PacingConfig::default()
        });
        let mut now = 0;
        let run = |pacer: &mut FramePacer, now: &mut u64, frames: u32, step: u64| -> u32 {
            let mut skipped = 0;
            for _ in 0..frames {
                *now += step;
                if !matches!(
                    pacer.on_real_frame(*now, false, true),
                    PacingDecision::Generate { .. }
                ) {
                    skipped += 1;
                }
            }
            skipped
        };
        // A long run, then slow patches with long runs between them: every hold-off has the first
        // length, where drops close together would double it.
        run(&mut pacer, &mut now, 100, STEP);
        let mut holds = Vec::new();
        for _ in 0..3 {
            run(&mut pacer, &mut now, 20, 4 * STEP);
            holds.push(run(&mut pacer, &mut now, 40, STEP));
            assert_eq!(run(&mut pacer, &mut now, 40, STEP), 0, "generating again");
        }
        assert!(holds[0] >= 1, "{holds:?}");
        assert_eq!(holds[0], holds[1], "{holds:?}");
        assert_eq!(holds[1], holds[2], "{holds:?}");
    }

    #[test]
    fn a_rate_well_over_the_floor_never_holds_off() {
        let mut pacer = FramePacer::new(PacingConfig {
            min_base_fps: 30.0,
            ..PacingConfig::default()
        });
        for i in 0..400u64 {
            pacer.on_real_frame(i * 2 * STEP, false, true);
        }
        assert_eq!(pacer.stats().skipped_base_rate, 0);
        assert!(pacer.stats().generated > 390);
    }

    /// A copy by `clone_from` is the same pacer as a clone, and reuses the target's interval
    /// history: the frame-generation present path copies the pacer every tick.
    #[test]
    fn clone_from_copies_everything_into_the_same_buffer() {
        let mut pacer = FramePacer::new(PacingConfig {
            min_base_fps: 30.0,
            ..PacingConfig::default()
        });
        for frame in 0..40 {
            pacer.on_real_frame(frame * 10_000_000, frame == 20, true);
        }
        let mut copy = FramePacer::default();
        copy.clone_from(&pacer);
        assert_eq!(format!("{copy:?}"), format!("{:?}", pacer.clone()));
        let buffer = copy.intervals.as_slices().0.as_ptr();
        let capacity = copy.intervals.capacity();
        for frame in 40..80 {
            pacer.on_real_frame(frame * 10_000_000, false, true);
            copy.clone_from(&pacer);
            assert_eq!(format!("{copy:?}"), format!("{pacer:?}"));
        }
        assert_eq!(copy.intervals.capacity(), capacity);
        assert_eq!(
            copy.intervals.as_slices().0.as_ptr(),
            buffer,
            "the history was reallocated"
        );
    }

    /// A virtual clock for the pacer: real frames finish at jittered times drawn from a seeded
    /// generator (SplitMix64), so every run sees the same frames and no test reads the wall clock.
    struct VirtualClock {
        now_ns: u64,
        state: u64,
    }

    impl VirtualClock {
        fn new(seed: u64) -> Self {
            Self {
                now_ns: 1_000_000_000,
                state: seed,
            }
        }

        fn next_u64(&mut self) -> u64 {
            self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        /// The next real frame finishes `mean_ns` later, give or take `jitter` of it (uniform).
        fn advance(&mut self, mean_ns: u64, jitter: f64) -> u64 {
            let unit = (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
            let factor = 1.0 + jitter * (2.0 * unit - 1.0);
            self.now_ns += (mean_ns as f64 * factor) as u64;
            self.now_ns
        }
    }

    /// ADR-10170, the acceptance bar (no spec sets one): with real frames jittered
    /// uniformly within ±25 % of a 120 fps mean (seeds 1 to 8, 2,000 frames each, a 2× hitch
    /// every 97th frame), every generated frame that follows a generated frame is presented at
    /// the midpoint of the interval between the real presents around it, within 1 ns of integer
    /// rounding. Only a frame ready more than one average interval after the last real present
    /// (a hitch) is exempt, and only the injected hitches may be. Every present comes at or
    /// after its frame is ready and after the one before it, and the real present comes at most
    /// one average interval after its frame is ready.
    #[test]
    fn frame_gen_scheduler_presents_generated_frame_at_mid_interval() {
        const MEAN: u64 = 8_333_333;
        const FRAMES: u64 = 2_000;
        const HITCH_EVERY: u64 = 97;
        for seed in 1..=8u64 {
            let mut clock = VirtualClock::new(seed);
            let mut pacer = FramePacer::new(PacingConfig {
                min_base_fps: 30.0,
                ..PacingConfig::default()
            });
            let mut last_real: Option<u64> = None;
            let mut last_present = 0u64;
            let mut generating = false;
            let (mut at_midpoint, mut exempt) = (0u64, 0u64);
            let mut worst_miss = 0u64;
            for frame in 0..FRAMES {
                let hitch = frame % HITCH_EVERY == HITCH_EVERY - 1;
                let ready = if hitch {
                    clock.advance(2 * MEAN, 0.0)
                } else {
                    clock.advance(MEAN, 0.25)
                };
                let decision = pacer.on_real_frame(ready, false, true);
                let average = pacer.average_interval_ns().unwrap_or(MEAN);
                match decision {
                    PacingDecision::Generate {
                        generated_at_ns,
                        real_at_ns,
                        ..
                    } => {
                        assert!(generated_at_ns >= ready, "seed {seed} frame {frame}: early");
                        assert!(generated_at_ns > last_present, "seed {seed} frame {frame}");
                        assert!(real_at_ns > generated_at_ns, "seed {seed} frame {frame}");
                        assert!(
                            real_at_ns - ready <= average,
                            "seed {seed} frame {frame}: real present {} ns after ready, average {average}",
                            real_at_ns - ready
                        );
                        if let (true, Some(prev)) = (generating, last_real) {
                            if ready > prev + average {
                                assert!(hitch, "seed {seed} frame {frame}: exempt without a hitch");
                                exempt += 1;
                            } else {
                                let miss = (2 * generated_at_ns).abs_diff(prev + real_at_ns);
                                worst_miss = worst_miss.max(miss);
                                at_midpoint += u64::from(miss <= 1);
                            }
                        }
                        last_real = Some(real_at_ns);
                        last_present = real_at_ns;
                        generating = true;
                    }
                    PacingDecision::RealOnly { present_at_ns, .. } => {
                        assert!(present_at_ns >= ready && present_at_ns >= last_present);
                        last_real = Some(present_at_ns);
                        last_present = present_at_ns;
                        generating = false;
                    }
                }
            }
            let checked = FRAMES - 3 - exempt;
            assert_eq!(
                at_midpoint,
                checked,
                "seed {seed}: {} of {checked} generated frames off the midpoint (worst {} ns)",
                checked - at_midpoint,
                worst_miss / 2
            );
            assert!(exempt <= FRAMES / HITCH_EVERY, "seed {seed}: {exempt} exempt");
        }
    }
}
