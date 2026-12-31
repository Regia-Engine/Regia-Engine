// SPDX-License-Identifier: MPL-2.0
//! Which editor windows can be seen, and what the editor does while its main window cannot
//! (ADR-16811).
//!
//! A minimized or fully covered window is not painted: no swapchain image is acquired, no picture
//! is submitted for it and nothing is presented. [`WindowVisibility`] keeps that state per window
//! from the occlusion events, the minimized state, the size and the redraws the window system
//! withholds. While the main window is hidden the event loop sleeps between the few frames
//! [`HiddenPacer`] plans: play keeps stepping, agent requests are answered, a floated panel that is
//! still visible keeps drawing, and a wanted screenshot is drawn off screen.
//!
//! Everything here is plain state over instants the caller passes in, so tests drive it without a
//! window system. The windowed editor's event loop holds one [`WindowVisibility`] per window.
//!
//! Not painting an invisible window and dropping the minimized state when macOS reports the window
//! visible again are ideas taken from two public changes to egui's window integration
//! (`docs/provenance.md`); no code is shared with them.

use std::time::{Duration, Instant};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_app::prelude::*;
use serde_json::{Value, json};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// How often the minimized state of a visible window is read. On X11 each read asks the server.
pub const MINIMIZED_POLL: Duration = Duration::from_millis(250);

/// How long a requested redraw may stay undelivered before the window counts as hidden. Wayland
/// reports neither covered nor minimized windows; it stops sending frame callbacks, so the redraw
/// never comes.
pub const REDRAW_STALL: Duration = Duration::from_millis(250);

/// The hidden cadence when a frame is wanted at full rate: play, a wanted picture, a visible panel.
pub const FULL_RATE: Duration = Duration::from_millis(16);

/// The shortest time between two play steps that a visible play window's redraws drive. Its present
/// normally waits for the display; a present that does not wait must not spin the loop.
pub const PLAY_REDRAW_FLOOR: Duration = Duration::from_millis(4);

/// The hidden cadence of UI passes for a short time after an agent request (some requests finish
/// only in a UI pass), and of play steps while a visible play window's redraws drive play.
pub const SETTLING_RATE: Duration = Duration::from_millis(100);

/// The hidden cadence when nothing is wanted: file watches, autosave and tasks keep moving.
pub const KEEP_ALIVE: Duration = Duration::from_secs(1);

/// Off-screen frames drawn before a screenshot of a hidden window is taken, so temporal
/// anti-aliasing and the lighting history settle first.
pub const PICTURE_WARM_UP: u32 = 16;

/// The longest a slow device warms up before the screenshot is taken anyway.
pub const PICTURE_WARM_UP_LIMIT: Duration = Duration::from_secs(1);

/// Whether one window can be seen, and how many frames it painted and skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowVisibility {
    occluded: bool,
    minimized: bool,
    empty: bool,
    stalled: bool,
    was_hidden: bool,
    redraw_asked: Option<Instant>,
    polled: Option<Instant>,
    painted: u64,
    skipped: u64,
}

impl WindowVisibility {
    /// Whether the window must not be painted.
    #[must_use]
    pub fn hidden(&self) -> bool {
        self.occluded || self.minimized || self.empty || self.stalled
    }

    /// The window system reports the window fully covered.
    #[must_use]
    pub fn occluded(&self) -> bool {
        self.occluded
    }

    /// The window is minimized, or has no area (a minimized window on Windows).
    #[must_use]
    pub fn minimized(&self) -> bool {
        self.minimized || self.empty
    }

    /// The window system withholds the window's redraws.
    #[must_use]
    pub fn stalled(&self) -> bool {
        self.stalled
    }

    /// Frames presented to the window.
    #[must_use]
    pub fn painted(&self) -> u64 {
        self.painted
    }

    /// Editor frames that ran without painting the window because it was hidden.
    #[must_use]
    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// The window's occlusion event. A visible window is not minimized either: macOS sends only
    /// this event when a window comes back from the Dock.
    pub fn occlusion_event(&mut self, occluded: bool) {
        self.occluded = occluded;
        if !occluded {
            self.minimized = false;
            self.clear_stall();
        }
    }

    /// The window's new size: a window without area cannot be painted.
    pub fn resized(&mut self, width: u32, height: u32) {
        self.empty = width == 0 || height == 0;
    }

    /// The pointer is over the window or it took the focus, so it is on screen whatever an earlier
    /// event said: a missed event must not leave a window the user works in unpainted. Keys are no
    /// such proof (a covered window can hold the keyboard).
    pub fn in_use(&mut self) {
        self.occluded = false;
        self.minimized = false;
        self.clear_stall();
    }

    /// Whether to read the minimized state now: every time while the window is hidden, so a
    /// restore is seen at once, otherwise each [`MINIMIZED_POLL`].
    #[must_use]
    pub fn poll_due(&self, now: Instant) -> bool {
        self.hidden()
            || self
                .polled
                .is_none_or(|at| now.saturating_duration_since(at) >= MINIMIZED_POLL)
    }

    /// The minimized state as the window system answers it; `None` (it cannot say) changes nothing.
    pub fn poll(&mut self, minimized: Option<bool>, now: Instant) {
        self.polled = Some(now);
        if let Some(minimized) = minimized {
            self.minimized = minimized;
        }
    }

    /// A redraw was requested at `now` (the oldest undelivered request counts).
    pub fn redraw_asked(&mut self, now: Instant) {
        self.redraw_asked.get_or_insert(now);
    }

    /// Whether a requested redraw has not been delivered yet.
    #[must_use]
    pub fn redraw_pending(&self) -> bool {
        self.redraw_asked.is_some()
    }

    /// The window system delivered a redraw, so it shows the window again if it had stopped.
    pub fn redraw_arrived(&mut self) {
        self.clear_stall();
    }

    fn clear_stall(&mut self) {
        self.stalled = false;
        self.redraw_asked = None;
    }

    /// Marks the window stalled once a redraw is outstanding for [`REDRAW_STALL`]. Called after the
    /// loop delivered its events, so a redraw that is only waiting its turn does not count.
    pub fn check_stall(&mut self, now: Instant) {
        if self
            .redraw_asked
            .is_some_and(|at| now.saturating_duration_since(at) >= REDRAW_STALL)
        {
            self.stalled = true;
        }
    }

    /// When [`Self::check_stall`] should run next, while a redraw is outstanding.
    #[must_use]
    pub fn stall_at(&self) -> Option<Instant> {
        self.redraw_asked
            .filter(|_| !self.stalled)
            .map(|at| at + REDRAW_STALL)
    }

    /// `Some(hidden)` once after the window was hidden or shown.
    pub fn transition(&mut self) -> Option<bool> {
        let hidden = self.hidden();
        (hidden != self.was_hidden).then(|| {
            self.was_hidden = hidden;
            hidden
        })
    }

    /// A frame was presented to the window.
    pub fn note_painted(&mut self) {
        self.painted = self.painted.saturating_add(1);
    }

    /// An editor frame ran without painting the window.
    pub fn note_skipped(&mut self) {
        self.skipped = self.skipped.saturating_add(1);
    }
}

/// What the editor needs from its frames while the main window is hidden.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HiddenNeeds {
    /// Play is running.
    pub playing: bool,
    /// A visible play window drives play with its own redraws.
    pub play_window: bool,
    /// A picture of the main window is wanted (a screenshot, a measuring run).
    pub picture: bool,
    /// An agent request or input arrived a moment ago.
    pub settling: bool,
    /// A floated panel's own window is visible.
    pub panel: bool,
    /// That panel needs full rate: play, a realtime viewport or recent input.
    pub panel_full_rate: bool,
    /// When egui asked for its next frame; only a visible panel follows it.
    pub egui_at: Option<Instant>,
}

/// One editor frame while the main window is hidden. None of them presents to that window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiddenFrame {
    /// The worlds advance and agent requests are answered; no UI pass, no drawing.
    Step,
    /// [`HiddenFrame::Step`] plus the UI pass and the visible floated panels. The main window's
    /// viewports render nothing.
    Ui,
    /// The whole frame drawn into an off-screen target.
    Picture {
        /// The picture has settled: the waiting screenshots are taken from this frame.
        serve: bool,
    },
}

/// The next frame of a hidden main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HiddenPlan {
    /// The frame due now.
    pub frame: Option<HiddenFrame>,
    /// How long the event loop may sleep when no frame is due (not after now when one is).
    pub wait: Instant,
}

/// Paces the editor's frames while its main window is hidden.
#[derive(Debug, Clone, Copy, Default)]
pub struct HiddenPacer {
    last_step: Option<Instant>,
    last_ui: Option<Instant>,
    woken: bool,
    warm: u32,
    warm_since: Option<Instant>,
    last_picture: Option<Instant>,
}

impl HiddenPacer {
    /// The main window was just hidden: its last frame counts as the last one here.
    pub fn hidden_at(&mut self, now: Instant) {
        self.last_step = Some(now);
        self.last_ui = Some(now);
        self.cool_down();
    }

    /// An agent request or other work arrived: run a frame with a UI pass now.
    pub fn wake(&mut self) {
        self.woken = true;
    }

    /// The frame due at `now`, and the time of the next one.
    #[must_use]
    pub fn plan(&self, now: Instant, needs: &HiddenNeeds) -> HiddenPlan {
        let ui_every = if needs.picture || (needs.panel && needs.panel_full_rate) {
            FULL_RATE
        } else if needs.settling {
            SETTLING_RATE
        } else {
            KEEP_ALIVE
        };
        let step_every = match (needs.playing, needs.play_window) {
            (true, false) => FULL_RATE,
            (true, true) => SETTLING_RATE,
            (false, _) => KEEP_ALIVE,
        };
        let after = |last: Option<Instant>, every| last.map_or(now, |last| last + every);
        let mut ui_at = after(self.last_ui, ui_every);
        if needs.panel
            && let Some(egui_at) = needs.egui_at
        {
            // An animation asks for a frame at once, every frame: keep it at the full rate.
            ui_at = ui_at.min(egui_at.max(after(self.last_ui, FULL_RATE)));
        }
        if self.woken {
            ui_at = now;
        }
        let step_at = after(self.last_step, step_every);
        let frame = if ui_at <= now {
            Some(if needs.picture {
                let warmed = self.warm + 1 >= PICTURE_WARM_UP
                    || self
                        .warm_since
                        .is_some_and(|at| now.saturating_duration_since(at) >= PICTURE_WARM_UP_LIMIT);
                HiddenFrame::Picture { serve: warmed }
            } else {
                HiddenFrame::Ui
            })
        } else if step_at <= now {
            Some(HiddenFrame::Step)
        } else {
            None
        };
        HiddenPlan {
            frame,
            wait: ui_at.min(step_at),
        }
    }

    /// When a visible play window may ask for its next redraw ([`PLAY_REDRAW_FLOOR`]).
    #[must_use]
    pub fn play_redraw_at(&self, now: Instant) -> Instant {
        self.last_step.map_or(now, |last| last + PLAY_REDRAW_FLOOR)
    }

    /// `frame` starts at `now`.
    pub fn ran(&mut self, now: Instant, frame: HiddenFrame) {
        self.last_step = Some(now);
        if frame == HiddenFrame::Step {
            return;
        }
        self.last_ui = Some(now);
        self.woken = false;
        if matches!(frame, HiddenFrame::Picture { .. }) {
            self.warm = self.warm.saturating_add(1);
            self.warm_since.get_or_insert(now);
            self.last_picture = Some(now);
        } else if self
            .last_picture
            .is_some_and(|at| now.saturating_duration_since(at) >= KEEP_ALIVE)
        {
            // The scene may have changed since: the next screenshot settles again.
            self.cool_down();
        }
    }

    fn cool_down(&mut self) {
        self.warm = 0;
        self.warm_since = None;
        self.last_picture = None;
    }
}

/// Whether the main window's viewports render this frame: absent or `false` they do. Set by the
/// event loop before each editor frame.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MainPanesPaused(pub bool);

/// Whether a viewport pane drawn in `ctx`'s current window skips its render because nobody can see
/// it. A pane in a floated panel's own window keeps rendering.
#[must_use]
pub fn panes_paused(ctx: &egui::Context, world: &World) -> bool {
    ctx.viewport_id() == egui::ViewportId::ROOT
        && world
            .get_resource::<MainPanesPaused>()
            .is_some_and(|paused| paused.0)
}

/// Which window a [`WindowRow`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowName {
    /// The editor's main window.
    Main,
    /// A floated panel's window, by the serial `editor.panel_instances` reports; `None` for a
    /// pinned Inspector.
    Panel(Option<u64>),
    /// The separate play window.
    Play,
}

/// One window's state in [`WindowVisibilityStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowRow {
    /// The window.
    pub name: WindowName,
    /// Its state.
    pub visibility: WindowVisibility,
}

impl WindowRow {
    fn json(&self) -> Value {
        let (window, serial) = match self.name {
            WindowName::Main => ("main", None),
            WindowName::Panel(serial) => ("panel", serial),
            WindowName::Play => ("play", None),
        };
        json!({
            "window": window,
            "serial": serial,
            "hidden": self.visibility.hidden(),
            "occluded": self.visibility.occluded(),
            "minimized": self.visibility.minimized(),
            "stalled": self.visibility.stalled(),
            "frames_painted": self.visibility.painted(),
            "frames_skipped": self.visibility.skipped(),
        })
    }
}

/// The windows' states at the start of the current frame. The windowed editor inserts it; a
/// headless editor has none.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowVisibilityStatus {
    /// Main window first, then the floated panels, then the play window.
    pub windows: Vec<WindowRow>,
}

/// `editor.window_visibility`.
fn window_visibility(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let status = world.get_resource::<WindowVisibilityStatus>();
    Ok(json!({
        "supported": status.is_some(),
        "windows": status.map_or_else(Vec::new, |status| {
            status.windows.iter().map(WindowRow::json).collect::<Vec<_>>()
        }),
    }))
}

/// This module's agent methods, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.window_visibility",
            tool: "window_visibility",
            description: "Whether each editor window can be seen (minimized, fully covered, redraws withheld) and how many frames it painted and skipped. A hidden window is not painted; agent requests are still answered. Empty in a headless editor.",
            params: &[],
            result: "{ supported, windows: [{ window: main|panel|play, serial, hidden, occluded, minimized, stalled, frames_painted, frames_skipped }] }",
            mutating: false,
            permission: Permission::Read,
        },
        window_visibility as Handler,
    )]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Runs the hidden loop for `span`, sleeping exactly as long as each plan allows, and returns
    /// the frames with their offsets.
    fn run(
        pacer: &mut HiddenPacer,
        start: Instant,
        span: Duration,
        needs: &HiddenNeeds,
    ) -> Vec<(Duration, HiddenFrame)> {
        let mut frames = Vec::new();
        let mut now = start;
        while now < start + span {
            let plan = pacer.plan(now, needs);
            if let Some(frame) = plan.frame {
                pacer.ran(now, frame);
                frames.push((now - start, frame));
                let next = pacer.plan(now, needs);
                assert_eq!(next.frame, None, "one frame per wake");
                assert!(next.wait > now, "the loop sleeps after a frame");
                now = next.wait;
            } else {
                assert!(plan.wait > now, "the loop sleeps when nothing is due");
                now = plan.wait;
            }
        }
        frames
    }

    fn hidden_pacer(now: Instant) -> HiddenPacer {
        let mut pacer = HiddenPacer::default();
        pacer.hidden_at(now);
        pacer
    }

    #[test]
    fn each_reason_hides_the_window_and_its_end_shows_it() {
        let now = Instant::now();
        let mut window = WindowVisibility::default();
        assert!(!window.hidden());
        assert_eq!(window.transition(), None);

        window.occlusion_event(true);
        assert!(window.hidden() && window.occluded());
        assert_eq!(window.transition(), Some(true));
        assert_eq!(window.transition(), None, "a change is reported once");
        window.occlusion_event(false);
        assert_eq!(window.transition(), Some(false));

        window.poll(Some(true), now);
        assert!(window.hidden() && window.minimized());
        window.poll(None, now);
        assert!(window.hidden(), "a system that cannot say changes nothing");
        window.poll(Some(false), now);
        assert!(!window.hidden());

        window.resized(0, 0);
        assert!(window.hidden() && window.minimized());
        window.resized(1280, 720);
        assert!(!window.hidden());
    }

    #[test]
    fn a_window_back_from_the_dock_is_visible_at_once() {
        let now = Instant::now();
        let mut window = WindowVisibility::default();
        window.poll(Some(true), now);
        window.occlusion_event(true);
        assert_eq!(window.transition(), Some(true));
        window.occlusion_event(false);
        assert!(!window.minimized());
        assert_eq!(window.transition(), Some(false));
    }

    #[test]
    fn the_pointer_or_focus_shows_a_window_whose_visible_event_was_missed() {
        let now = Instant::now();
        let mut window = WindowVisibility::default();
        window.occlusion_event(true);
        window.poll(Some(true), now);
        window.redraw_asked(now);
        window.check_stall(now + REDRAW_STALL);
        window.in_use();
        assert!(!window.hidden());
        assert!(!window.redraw_pending());

        window.resized(0, 0);
        window.in_use();
        assert!(window.hidden(), "a window without area cannot be painted");
    }

    #[test]
    fn withheld_redraws_hide_the_window_until_one_arrives() {
        let now = Instant::now();
        let mut window = WindowVisibility::default();
        window.redraw_asked(now);
        window.redraw_asked(now + 200 * MS);
        assert_eq!(window.stall_at(), Some(now + REDRAW_STALL), "the oldest counts");
        window.check_stall(now + REDRAW_STALL - MS);
        assert!(!window.hidden());
        window.check_stall(now + REDRAW_STALL);
        assert!(window.hidden() && window.stalled());
        assert_eq!(window.stall_at(), None);
        window.redraw_arrived();
        assert!(!window.hidden());

        window.redraw_asked(now);
        window.redraw_arrived();
        window.check_stall(now + 10 * REDRAW_STALL);
        assert!(!window.hidden(), "a delivered redraw never stalls");
    }

    #[test]
    fn the_minimized_state_is_read_rarely_while_visible_and_always_while_hidden() {
        let now = Instant::now();
        let mut window = WindowVisibility::default();
        assert!(window.poll_due(now));
        window.poll(Some(false), now);
        assert!(!window.poll_due(now + MINIMIZED_POLL - MS));
        assert!(window.poll_due(now + MINIMIZED_POLL));
        window.poll(Some(true), now);
        assert!(window.poll_due(now));
    }

    #[test]
    fn an_idle_hidden_editor_sleeps_between_keep_alives() {
        let start = Instant::now();
        let mut pacer = hidden_pacer(start);
        let frames = run(&mut pacer, start, 10 * KEEP_ALIVE, &HiddenNeeds::default());
        assert_eq!(frames.len(), 9);
        assert!(frames.iter().all(|(_, frame)| *frame == HiddenFrame::Ui));
    }

    #[test]
    fn egui_animations_do_not_wake_a_hidden_editor_without_a_visible_panel() {
        let start = Instant::now();
        let mut needs = HiddenNeeds {
            egui_at: Some(start),
            ..HiddenNeeds::default()
        };
        let mut pacer = hidden_pacer(start);
        assert_eq!(run(&mut pacer, start, KEEP_ALIVE, &needs), Vec::new());
        needs.panel = true;
        let mut pacer = hidden_pacer(start);
        let frames = run(&mut pacer, start, KEEP_ALIVE, &needs);
        assert_eq!(frames.len(), 62, "the visible panel animates at the full rate");
    }

    #[test]
    fn an_agent_request_runs_a_frame_at_once() {
        let start = Instant::now();
        let mut pacer = hidden_pacer(start);
        let needs = HiddenNeeds {
            settling: true,
            ..HiddenNeeds::default()
        };
        assert_eq!(pacer.plan(start + MS, &needs).frame, None);
        pacer.wake();
        assert_eq!(pacer.plan(start + MS, &needs).frame, Some(HiddenFrame::Ui));
        pacer.ran(start + MS, HiddenFrame::Ui);
        assert_eq!(
            pacer.plan(start + MS, &needs),
            HiddenPlan {
                frame: None,
                wait: start + MS + SETTLING_RATE,
            }
        );
    }

    #[test]
    fn play_keeps_stepping_without_ui_passes() {
        let start = Instant::now();
        let mut needs = HiddenNeeds {
            playing: true,
            ..HiddenNeeds::default()
        };
        let mut pacer = hidden_pacer(start);
        let frames = run(&mut pacer, start, KEEP_ALIVE, &needs);
        assert_eq!(frames.len(), 62);
        assert!(frames.iter().all(|(_, frame)| *frame == HiddenFrame::Step));

        needs.play_window = true;
        let mut pacer = hidden_pacer(start);
        let frames = run(&mut pacer, start, KEEP_ALIVE, &needs);
        assert_eq!(frames.len(), 9, "only the fallback: the play window drives play");
    }

    #[test]
    fn a_screenshot_is_taken_after_the_picture_settled() {
        let start = Instant::now();
        let needs = HiddenNeeds {
            picture: true,
            ..HiddenNeeds::default()
        };
        let mut pacer = hidden_pacer(start);
        let frames = run(&mut pacer, start, 20 * FULL_RATE, &needs);
        let first_served = frames
            .iter()
            .position(|(_, frame)| *frame == HiddenFrame::Picture { serve: true });
        assert_eq!(first_served, Some(PICTURE_WARM_UP as usize - 1));

        // A slow device is not kept warming up.
        let mut pacer = hidden_pacer(start);
        pacer.ran(start + FULL_RATE, HiddenFrame::Picture { serve: false });
        assert_eq!(
            pacer
                .plan(start + FULL_RATE + PICTURE_WARM_UP_LIMIT, &needs)
                .frame,
            Some(HiddenFrame::Picture { serve: true })
        );

        // The next screenshot after a pause settles again.
        let mut pacer = hidden_pacer(start);
        run(&mut pacer, start, 20 * FULL_RATE, &needs);
        run(
            &mut pacer,
            start + KEEP_ALIVE,
            3 * KEEP_ALIVE,
            &HiddenNeeds::default(),
        );
        assert_eq!(
            pacer.plan(start + 5 * KEEP_ALIVE, &needs).frame,
            Some(HiddenFrame::Picture { serve: false })
        );
    }

    #[test]
    fn only_the_main_windows_panes_pause() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        assert!(!panes_paused(&ctx, &world));
        world.insert_resource(MainPanesPaused(true));
        assert!(panes_paused(&ctx, &world));
        world.insert_resource(MainPanesPaused(false));
        assert!(!panes_paused(&ctx, &world));
    }

    #[test]
    fn the_agent_method_reports_every_window() {
        let mut world = World::new();
        let answer = window_visibility(&mut world, &json!({})).unwrap();
        assert_eq!(answer, json!({ "supported": false, "windows": [] }));

        let mut main = WindowVisibility::default();
        main.note_painted();
        main.occlusion_event(true);
        main.note_skipped();
        main.note_skipped();
        world.insert_resource(WindowVisibilityStatus {
            windows: vec![
                WindowRow {
                    name: WindowName::Main,
                    visibility: main,
                },
                WindowRow {
                    name: WindowName::Panel(Some(3)),
                    visibility: WindowVisibility::default(),
                },
            ],
        });
        let answer = window_visibility(&mut world, &json!({})).unwrap();
        assert_eq!(answer["supported"], json!(true));
        assert_eq!(
            answer["windows"][0],
            json!({
                "window": "main", "serial": null, "hidden": true, "occluded": true,
                "minimized": false, "stalled": false, "frames_painted": 1, "frames_skipped": 2,
            })
        );
        assert_eq!(answer["windows"][1]["serial"], json!(3));
        assert_eq!(answer["windows"][1]["hidden"], json!(false));
    }
}
