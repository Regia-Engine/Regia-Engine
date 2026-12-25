// SPDX-License-Identifier: MPL-2.0
//! Skip acquire and present while a window is occluded or minimized (ADR-16437).
//!
//! The simulation keeps running. Only the swapchain acquire stops, and it starts again on the
//! first report that the window is visible, reconfiguring the surface when the pause asked for it.

#[cfg(any(has_window, test))]
use std::time::Duration;

use regia_app::prelude::*;

use crate::window::WindowOcclusion;

/// The OS last said this window is minimized.
///
/// Separate from [`WindowOcclusion`]: that component stays `{ occluded: bool }` so existing
/// literals keep compiling. Wayland's minimize query answers nothing, so this stays `false` there.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowMinimized {
    /// True when the OS reports the window minimized.
    pub minimized: bool,
}

/// How many frames this window skipped acquire and present (ADR-16437).
///
/// `window.get` reads it as `render_frames_skipped`. It is `0` until a frame is skipped, and it
/// is not reset when presenting resumes.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderFramesSkipped {
    /// Frames skipped since the window was created, counting the first failure of an episode.
    pub frames: u64,
}

/// One acquire-failure episode's warning: a start, then silence, then one recovery summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum AcquireWarnEvent {
    #[default]
    Quiet,
    Started,
    Recovered {
        skipped: u64,
    },
}

/// Counts skipped frames of the current episode and remembers whether the start was already logged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AcquireWarn {
    active: bool,
    skipped: u64,
}

impl AcquireWarn {
    /// Counts one skipped frame. The first frame of an episode is [`AcquireWarnEvent::Started`];
    /// every later frame of that episode is [`AcquireWarnEvent::Quiet`].
    fn on_skipped_frame(&mut self) -> AcquireWarnEvent {
        self.skipped = self.skipped.saturating_add(1);
        if self.active {
            AcquireWarnEvent::Quiet
        } else {
            self.active = true;
            AcquireWarnEvent::Started
        }
    }

    /// Ends the episode. One [`AcquireWarnEvent::Recovered`] carries every skipped frame of it;
    /// a recovery while quiet is [`AcquireWarnEvent::Quiet`].
    fn on_recovery(&mut self) -> AcquireWarnEvent {
        if self.active {
            let skipped = self.skipped;
            *self = Self::default();
            AcquireWarnEvent::Recovered { skipped }
        } else {
            AcquireWarnEvent::Quiet
        }
    }
}

/// Logs the start of an acquire skip, and the skipped-frame total when it ends.
fn emit_acquire_warn(event: AcquireWarnEvent) {
    match event {
        AcquireWarnEvent::Quiet => {}
        AcquireWarnEvent::Started => {
            tracing::warn!(
                target: "regia_platform",
                "window present skipped: the surface is occluded or minimized; further frames will not acquire until it is visible"
            );
        }
        AcquireWarnEvent::Recovered { skipped } => {
            tracing::warn!(
                target: "regia_platform",
                "window present resumed after {skipped} skipped frames"
            );
        }
    }
}

/// Whether this window skips acquire and present this frame, and whether the surface must be
/// reconfigured when presenting starts again (ADR-16437).
///
/// `occluded == false` on [`WindowOcclusion`] is the default, not a report that the window is
/// visible. A window created already occluded never gets that report, so a failed acquire stays
/// held until an explicit visible report or a minimized edge.
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowPresent {
    skip: bool,
    reconfigure: bool,
    acquire_held: bool,
    resume: bool,
    was_minimized: bool,
    warn: AcquireWarn,
}

impl WindowPresent {
    /// True when this frame must not acquire or present.
    pub fn skip(&self) -> bool {
        self.skip
    }

    /// True after an acquire came back occluded and no visible report has cleared it.
    #[cfg(any(has_window, test))]
    pub(crate) fn acquire_held(&self) -> bool {
        self.acquire_held
    }

    /// The OS reported the window visible (`Occluded(false)`). The next settle resumes only when
    /// the window is also not occluded and not minimized.
    #[cfg(any(has_window, test))]
    pub(crate) fn request_resume(&mut self) {
        self.resume = true;
    }

    /// True after [`Self::request_resume`] until settle consumes it.
    #[cfg(any(has_window, test))]
    pub(crate) fn resume_requested(&self) -> bool {
        self.resume
    }

    /// Takes the reconfigure request set when presenting resumes. The renderer sets
    /// `needs_configure` from it.
    pub fn consume_reconfigure(&mut self) -> bool {
        let reconfigure = self.reconfigure;
        self.reconfigure = false;
        reconfigure
    }

    /// Records one occluded acquire: holds later frames off the swapchain, counts this frame, and
    /// emits the episode's start warning once.
    pub fn note_occluded_acquire(&mut self, skipped: &mut RenderFramesSkipped) {
        self.acquire_held = true;
        self.skip = true;
        self.resume = false;
        skipped.frames = skipped.frames.saturating_add(1);
        emit_acquire_warn(self.warn.on_skipped_frame());
    }

    /// Applies this frame's occlusion and minimize flags.
    ///
    /// A minimized edge from true to false requests a resume. Resume clears the hold and asks for
    /// a surface reconfigure only when the window is neither occluded nor minimized. Otherwise a
    /// reported occlusion, a minimize, or an acquire hold skips the frame.
    fn settle(&mut self, occluded: bool, minimized: bool) -> AcquireWarnEvent {
        if self.was_minimized && !minimized {
            self.resume = true;
        }
        self.was_minimized = minimized;
        if self.resume && !occluded && !minimized {
            self.resume = false;
            self.acquire_held = false;
            self.skip = false;
            self.reconfigure = true;
            self.warn.on_recovery()
        } else if occluded || minimized || self.acquire_held {
            self.skip = true;
            self.reconfigure = false;
            if occluded || minimized {
                self.resume = false;
            }
            self.warn.on_skipped_frame()
        } else {
            self.skip = false;
            AcquireWarnEvent::Quiet
        }
    }

    /// The period between simulation steps while every window skips present.
    ///
    /// Uses the frame cap when one is set. Otherwise 1/60 s, so a 60 Hz fixed step is not dropped
    /// by the hidden-rate throttle (that throttle stays for a stalled redraw and a zero-sized window).
    #[cfg(any(has_window, test))]
    pub(crate) fn paced_present_period(cap: Option<Duration>) -> Duration {
        cap.unwrap_or_else(|| Duration::from_secs_f64(1.0 / 60.0))
    }
}

/// `Render` system: decides the skip for each window before the renderer acquires.
///
/// A skipped frame increments [`RenderFramesSkipped`]. The first occluded acquire of a window that
/// had no report yet is counted in [`WindowPresent::note_occluded_acquire`] instead, so the two
/// paths do not both count the same frame.
pub fn apply_present_skip(
    mut windows: Query<(
        &WindowOcclusion,
        Option<&WindowMinimized>,
        &mut WindowPresent,
        &mut RenderFramesSkipped,
    )>,
) {
    for (occlusion, minimized, mut present, mut skipped) in &mut windows {
        let minimized = minimized.is_some_and(|state| state.minimized);
        let event = present.settle(occlusion.occluded, minimized);
        if present.skip() {
            skipped.frames = skipped.frames.saturating_add(1);
        }
        emit_acquire_warn(event);
    }
}

/// `PreUpdate`: copies each OS window's minimized flag onto [`WindowMinimized`].
///
/// A backend that does not answer (`None`, including Wayland) leaves the window not minimized.
#[cfg(has_window)]
pub fn poll_minimized(
    handles: Option<Res<crate::window_os::WindowHandles>>,
    mut windows: Query<(Entity, &mut WindowMinimized)>,
) {
    let Some(handles) = handles else {
        return;
    };
    for (entity, mut state) in &mut windows {
        state.minimized = handles.get(entity).and_then(|window| window.is_minimized()) == Some(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Resource, Default, Clone, Copy)]
    struct StepCounts {
        fixed: u32,
        rendered: u32,
    }

    fn count_fixed(mut counts: ResMut<StepCounts>) {
        counts.fixed = counts.fixed.saturating_add(1);
    }

    fn count_present(mut counts: ResMut<StepCounts>, windows: Query<&WindowPresent>) {
        for present in &windows {
            if !present.skip() {
                counts.rendered = counts.rendered.saturating_add(1);
            }
        }
    }

    fn spawn_window(app: &mut App, occluded: bool) -> Entity {
        app.world_mut()
            .spawn((
                WindowOcclusion { occluded },
                WindowMinimized::default(),
                WindowPresent::default(),
                RenderFramesSkipped::default(),
            ))
            .id()
    }

    fn run_visible(updates: u32) -> StepCounts {
        let mut app = App::new();
        enable_fixed_step(&mut app, 60.0);
        app.init_resource::<StepCounts>();
        app.add_systems(FixedUpdate, count_fixed);
        app.add_systems(Render, (apply_present_skip, count_present).chain());
        spawn_window(&mut app, false);
        for _ in 0..updates {
            app.update();
        }
        *app.world().resource::<StepCounts>()
    }

    /// An occluded window does not count a present, and each update still runs one fixed step.
    #[test]
    fn an_occluded_window_skips_present_and_keeps_fixed_steps() {
        const VISIBLE: u32 = 4;
        const OCCLUDED: u32 = 5;
        const RESUMED: u32 = 3;
        let total = VISIBLE + OCCLUDED + RESUMED;
        let visible_only = run_visible(total);

        let mut app = App::new();
        enable_fixed_step(&mut app, 60.0);
        app.init_resource::<StepCounts>();
        app.add_systems(FixedUpdate, count_fixed);
        app.add_systems(Render, (apply_present_skip, count_present).chain());
        let entity = spawn_window(&mut app, false);
        for _ in 0..VISIBLE {
            app.update();
        }
        {
            let world = app.world_mut();
            world
                .get_mut::<WindowOcclusion>(entity)
                .expect("occlusion")
                .occluded = true;
        }
        for _ in 0..OCCLUDED {
            app.update();
        }
        let skipped = app
            .world()
            .get::<RenderFramesSkipped>(entity)
            .expect("counter")
            .frames;
        assert_eq!(skipped, u64::from(OCCLUDED));
        {
            let world = app.world_mut();
            world
                .get_mut::<WindowOcclusion>(entity)
                .expect("occlusion")
                .occluded = false;
            world
                .get_mut::<WindowPresent>(entity)
                .expect("present")
                .request_resume();
        }
        for _ in 0..RESUMED {
            app.update();
        }
        let counts = *app.world().resource::<StepCounts>();
        let skipped = app
            .world()
            .get::<RenderFramesSkipped>(entity)
            .expect("counter")
            .frames;
        assert_eq!(
            counts.fixed, visible_only.fixed,
            "fixed steps match a visible run"
        );
        assert_eq!(counts.fixed, total);
        assert_eq!(counts.rendered, VISIBLE + RESUMED);
        assert_eq!(visible_only.rendered, total);
        assert_eq!(skipped, u64::from(OCCLUDED), "resume does not add skipped frames");
    }

    /// The warning starts once per episode, stays quiet, then reports every skipped frame once.
    #[test]
    fn acquire_failure_warning_is_one_start_and_one_recovery() {
        let mut warn = AcquireWarn::default();
        assert_eq!(warn.on_skipped_frame(), AcquireWarnEvent::Started);
        for _ in 0..7 {
            assert_eq!(warn.on_skipped_frame(), AcquireWarnEvent::Quiet);
        }
        assert_eq!(warn.on_recovery(), AcquireWarnEvent::Recovered { skipped: 8 });
        assert_eq!(warn.on_recovery(), AcquireWarnEvent::Quiet);
        assert_eq!(warn.on_skipped_frame(), AcquireWarnEvent::Started);
        assert_eq!(warn.on_recovery(), AcquireWarnEvent::Recovered { skipped: 1 });
    }

    /// A failed acquire with no occlusion report stays skipped until a visible report.
    #[test]
    fn an_acquire_hold_resumes_only_on_a_visible_report() {
        let mut present = WindowPresent::default();
        let mut frames = RenderFramesSkipped::default();
        present.note_occluded_acquire(&mut frames);
        assert_eq!(frames.frames, 1);
        assert!(present.skip());
        let _ = present.settle(false, false);
        assert!(present.skip(), "default-not-occluded is not a visible report");
        assert!(!present.consume_reconfigure());
        present.request_resume();
        let _ = present.settle(false, false);
        assert!(!present.skip());
        assert!(present.consume_reconfigure());
        assert_eq!(frames.frames, 1, "the hold frame was counted once");
    }

    /// Minimizing skips present. The true-to-false edge resumes when the window is not occluded.
    #[test]
    fn a_minimize_edge_resumes_present() {
        let mut present = WindowPresent::default();
        let _ = present.settle(false, true);
        assert!(present.skip());
        let _ = present.settle(false, false);
        assert!(!present.skip());
        assert!(present.consume_reconfigure());
    }

    /// A pending surface reconfigure survives another visible settle until the renderer consumes it.
    #[test]
    fn reconfigure_survives_a_visible_settle_before_consume() {
        let mut present = WindowPresent::default();
        let _ = present.settle(false, true);
        let _ = present.settle(false, false);
        let _ = present.settle(false, false);
        assert!(!present.skip());
        assert!(present.consume_reconfigure());
        assert!(!present.consume_reconfigure());
    }
}
