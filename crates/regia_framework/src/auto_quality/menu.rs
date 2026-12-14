// SPDX-License-Identifier: MPL-2.0
// Portions copied from Direct Order 27 (shell-regia/game/src/quality_bench.rs, commit c8593ef5), ADR-8012.
//! Live-menu quality decisions and a deferred match governor (ADR-11293).
use regia_render::quality::QualityTier;

/// One completed scene frame; the host must exclude loading, UI-only and suspended frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuSample {
    /// Unclamped wall frame duration in milliseconds.
    pub frame_ms: f32,
    /// GPU duration, when available for this frame.
    pub gpu_ms: Option<f32>,
}

/// A lower-only menu decision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuPick {
    /// Preset tier, bounded by the installed data tier.
    pub tier: QualityTier,
    /// Absolute internal render scale.
    pub scale: f32,
}

fn scale_or_native(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(0.25, 1.0)
    } else {
        1.0
    }
}

/// Caps a tier by walking its own platform ladder; never switches desktop to mobile or Deck.
#[must_use]
pub fn cap_installed(mut tier: QualityTier, ceiling: QualityTier) -> QualityTier {
    while tier.content_tier().rank_for_menu() > ceiling.content_tier().rank_for_menu() {
        match tier.step_down() {
            Some(lower) => tier = lower,
            None => break,
        }
    }
    tier
}

trait MenuRank {
    fn rank_for_menu(self) -> u8;
}
impl MenuRank for QualityTier {
    fn rank_for_menu(self) -> u8 {
        match self {
            Self::VeryLow | Self::MobileLow => 0,
            Self::Low | Self::Deck | Self::MobileHigh => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::Ultra => 4,
        }
    }
}

/// Judges a window median. Wall time is the frame-rate signal; GPU occupancy chooses the
/// pixel or preset lever. Cuts pixels toward 60 fps (40 fps fallback), never below 75%; a
/// slower frame that cannot reach 40 fps at that floor steps down the tier. Never raises a pick.
#[must_use]
pub fn evaluate_menu(sample: MenuSample, tier: QualityTier, ceiling: QualityTier, scale: f32) -> MenuPick {
    evaluate_at_budget(sample, tier, ceiling, scale, 16.7, 25.0)
}

/// The menu decision at a host-selected native frame-rate target, with a fallback no faster
/// than 40 fps. Invalid targets use the tier's normal target. Decisions remain lower-only.
#[must_use]
pub fn evaluate_menu_at_fps(
    sample: MenuSample,
    tier: QualityTier,
    ceiling: QualityTier,
    scale: f32,
    target_fps: f32,
) -> MenuPick {
    let fps = if target_fps.is_finite() && target_fps > 0.0 {
        target_fps.clamp(1.0, 1000.0)
    } else {
        tier.default_target_fps()
    };
    evaluate_at_budget(sample, tier, ceiling, scale, 1000.0 / fps, 1000.0 / fps.min(40.0))
}

fn evaluate_at_budget(
    sample: MenuSample,
    tier: QualityTier,
    ceiling: QualityTier,
    scale: f32,
    native_ms: f32,
    fallback_ms: f32,
) -> MenuPick {
    let tier = cap_installed(tier, ceiling);
    let scale = scale_or_native(scale);
    let keep = MenuPick { tier, scale };
    let ms = sample.frame_ms;
    if !ms.is_finite() || ms <= native_ms {
        return keep;
    }
    let gpu_bound = sample
        .gpu_ms
        .filter(|g| g.is_finite() && *g > 0.0)
        .is_some_and(|gpu| gpu >= ms * 0.6);
    let target = if ms <= fallback_ms { native_ms } else { fallback_ms };
    let down = (scale * (target / ms).sqrt()).clamp(0.75, 1.0).min(scale);
    if gpu_bound && scale > 0.75 && (ms <= fallback_ms || down > 0.7501) {
        return MenuPick { tier, scale: down };
    }
    if ms > fallback_ms
        && let Some(lower) = tier.step_down()
    {
        return MenuPick {
            tier: lower,
            scale: scale.min(lower.profile().render_scale),
        };
    }
    if ms > fallback_ms && gpu_bound && scale > 0.75 {
        return MenuPick { tier, scale: 0.75 };
    }
    keep
}

fn median(values: &mut [f32]) -> Option<f32> {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied()
}

/// Four five-second windows of real menu frames. Time is supplied by the host, not read here.
#[derive(Clone, Debug)]
pub struct MenuBench {
    pick: MenuPick,
    initial_tier: QualityTier,
    samples: Vec<MenuSample>,
    windows: u32,
    frames: u32,
    last_sample: Option<MenuSample>,
    last_p95: Option<f32>,
    target_fps: Option<f32>,
}
impl MenuBench {
    /// Starts at the GPU table's plan (or a previously detected lower plan).
    #[must_use]
    pub fn new(tier: QualityTier, scale: f32) -> Self {
        Self {
            pick: MenuPick {
                tier,
                scale: scale_or_native(scale),
            },
            initial_tier: tier,
            samples: Vec::new(),
            windows: 0,
            frames: 0,
            last_sample: None,
            last_p95: None,
            target_fps: None,
        }
    }
    /// Uses the host's native frame-rate target (invalid values fall back to the tier default).
    #[must_use]
    pub fn with_target_fps(mut self, target_fps: f32) -> Self {
        self.target_fps = Some(target_fps);
        self
    }
    /// Adds one completed menu-scene frame. Invalid durations are ignored. Keeps at most 8192
    /// samples per window to bound memory even for a custom host that forgets to close a window.
    pub fn push(&mut self, sample: MenuSample) {
        if sample.frame_ms.is_finite() && sample.frame_ms > 0.0 && self.samples.len() < 8192 {
            self.samples.push(sample);
            self.frames = self.frames.saturating_add(1);
        }
    }
    /// Closes one window; empty windows still enforce the installed ceiling.
    pub fn finish_window(&mut self, ceiling: QualityTier) -> MenuPick {
        let mut frames: Vec<_> = self.samples.iter().map(|s| s.frame_ms).collect();
        let mut gpu: Vec<_> = self
            .samples
            .iter()
            .filter_map(|s| s.gpu_ms)
            .filter(|g| g.is_finite() && *g > 0.0)
            .collect();
        self.last_sample = median(&mut frames).map(|frame_ms| MenuSample {
            frame_ms,
            gpu_ms: median(&mut gpu),
        });
        self.last_p95 = frames
            .get((frames.len() * 95 / 100).min(frames.len().saturating_sub(1)))
            .copied();
        self.pick = match self.last_sample {
            Some(sample) => match self.target_fps {
                Some(fps) => evaluate_menu_at_fps(sample, self.pick.tier, ceiling, self.pick.scale, fps),
                None => evaluate_menu(sample, self.pick.tier, ceiling, self.pick.scale),
            },
            None => MenuPick {
                tier: cap_installed(self.pick.tier, ceiling),
                ..self.pick
            },
        };
        self.samples.clear();
        self.windows = self.windows.saturating_add(1);
        self.pick
    }
    /// Total accepted frames and the last closed window's median and wall p95, milliseconds.
    #[must_use]
    pub fn measurements(&self) -> (u32, Option<MenuSample>, Option<f32>) {
        (self.frames, self.last_sample, self.last_p95)
    }
    pub(super) fn lowered_tier(&self) -> bool {
        self.pick.tier != self.initial_tier
    }
    pub(super) fn budget_ms(&self) -> f32 {
        let fps = self
            .target_fps
            .filter(|fps| fps.is_finite() && *fps > 0.0)
            .unwrap_or_else(|| self.pick.tier.default_target_fps())
            .clamp(1.0, 1000.0);
        1000.0 / fps.min(40.0)
    }
    /// Whether four windows have completed.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.windows >= 4
    }
    /// Windows already evaluated.
    #[must_use]
    pub fn windows_done(&self) -> u32 {
        self.windows
    }
    /// Current plan.
    #[must_use]
    pub fn pick(&self) -> MenuPick {
        self.pick
    }
}

/// A slow-match safety net. Each ten-second window with a median above 50 ms queues another
/// tier step. The caller applies it only after `end_match`, before starting another match.
#[derive(Clone, Debug, Default)]
pub struct MatchGovernor {
    frames: Vec<f32>,
    elapsed: f32,
    pending: Option<QualityTier>,
}
impl MatchGovernor {
    /// Samples a completed match frame; invalid durations are ignored.
    pub fn push(&mut self, frame_ms: f32, tier: QualityTier) {
        if !frame_ms.is_finite() || frame_ms <= 0.0 {
            return;
        }
        // A duration below 0.1 ms cannot sustain a slow window. Bound storage for custom hosts.
        if self.frames.len() < 100_000 {
            self.frames.push(frame_ms);
        }
        self.elapsed += frame_ms.min(1000.0) / 1000.0;
        if self.elapsed < 10.0 {
            return;
        }
        if median(&mut self.frames).is_some_and(|ms| ms > 50.0) {
            let from = self.pending.unwrap_or(tier);
            self.pending = from.step_down().or(self.pending);
        }
        self.frames.clear();
        self.elapsed = 0.0;
    }
    /// The queued step, without consuming or applying it.
    #[must_use]
    pub fn pending(&self) -> Option<QualityTier> {
        self.pending
    }
    /// Ends a match, discards its partial window and consumes the queued tier reduction.
    pub fn end_match(&mut self) -> Option<QualityTier> {
        self.frames.clear();
        self.elapsed = 0.0;
        self.pending.take()
    }
}

#[cfg(test)]
#[path = "menu_tests.rs"]
mod tests;
