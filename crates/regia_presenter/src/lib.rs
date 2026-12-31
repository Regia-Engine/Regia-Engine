// SPDX-License-Identifier: MPL-2.0
//! Show your work: a presenter that makes an agent's calls visible in a desktop egui app
//! (ADR-15799, ADR-16639; `book/agents/presenter.md`).
//!
//! While the presenter is on, every agent call is held by the dispatcher until the presenter
//! has shown it: an on-screen pointer moves to the control the call acts on, the control is
//! outlined, and a caption says what the agent does and why (the call's optional `reason`).
//! A pacing clock sets the rhythm: real time times a speed factor from 0.25 to 1, with pause
//! and single step. Calls without a drawn control are captioned as background steps.
//!
//! The presenter is off by default. While it is off, target registration is one failed map
//! lookup and the dispatcher's only cost is a few resource lookups per frame and one branch per
//! call.
//!
//! Mounting in an app:
//! - each frame, call [`Presenter::begin_frame`] before drawing and [`Presenter::show`] after;
//! - widgets an agent call can act on call [`register_response`] (or [`register_rect`]) with a
//!   stable control id; a menu title or tab that leads to other controls is registered by its
//!   response, so the presenter can press it;
//! - with the `agent` feature, insert `agent::agent_presenter` into the agent world so the
//!   dispatcher holds calls and answers the `presenter.*` methods;
//! - to record, hand each captured window picture over (see [`record`]).
//!
//! While a recording runs (feature `record`), [`is_clean`] tells the app to hide its debug
//! drawing and toasts, and the presenter redacts paths, names and keys in every text painted
//! before [`Presenter::show`], so `show` must be the last thing the app draws. Text painted
//! after it is blanked instead when it needs redaction.
//!
//! The crate depends on egui only (plus the agent dispatcher with the `agent` feature, and the
//! video encoder and the redaction helpers with `record`): no editor crate, so any egui desktop
//! app can mount it. No runtime crate may depend on it.

#[cfg(feature = "agent")]
pub mod agent;
pub mod film;
mod overlay;
pub mod pointer;
pub mod record;
#[cfg(feature = "record")]
mod recorder;
pub mod registry;
#[cfg(feature = "record")]
mod scrub;
pub mod stage;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

pub use film::{FilmClock, FilmStep};
pub use record::{
    FrameSlot, HoldStatus, Picture, RecordError, RecordPreset, RecordProfile, RecordRequest, RecordState,
    RecordStatus, RecordView, is_clean,
};
pub use registry::{
    Target, TargetKind, TargetRegistry, collecting, register_rect, register_response, register_target,
    shows_enough,
};
pub use stage::{
    Admission, Call, Caption, Corner, CornerPlace, Overlay, SPEED_RANGE, StageError, StepRecord, View,
};

use egui::accesskit::{Action, ActionRequest, TreeId};
use stage::Stage;

/// The presenter: shared between the app's UI thread and the agent dispatcher. Cloning shares
/// the same presenter.
#[derive(Clone)]
pub struct Presenter {
    shared: Arc<Shared>,
}

struct Shared {
    /// Mirrors whether the stage is on, for the dispatcher's lock-free check.
    active: Arc<AtomicBool>,
    stage: Mutex<Stage>,
    /// Seconds on the presenter's clock.
    clock: Clock,
    /// Set exactly while a recording takes pictures.
    clean: Arc<AtomicBool>,
    view_request: Mutex<record::ViewRequest>,
    profile: Mutex<Option<record::ActiveProfile>>,
    /// The time on the presenter's clock up to which a recording keeps running with no call.
    hold_until_s: Mutex<f64>,
    /// The running recording, or the last one. Never locked together with `stage`.
    #[cfg(feature = "record")]
    recording: Mutex<Option<recorder::Recorder>>,
}

/// A clock in seconds, from any start.
type Clock = Box<dyn Fn() -> f64 + Send + Sync>;

#[cfg(feature = "record")]
impl Shared {
    /// The redaction to apply: `Some` while a recording takes pictures.
    fn scrubber(&self) -> Option<Arc<scrub::Scrubber>> {
        if !self.clean.load(Ordering::Acquire) {
            return None;
        }
        let recording = self.recording.lock().unwrap_or_else(PoisonError::into_inner);
        recording.as_ref().map(recorder::Recorder::scrubber)
    }
}

impl Default for Presenter {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Presenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presenter")
            .field("active", &self.is_active())
            .finish_non_exhaustive()
    }
}

impl Presenter {
    /// A presenter, off.
    pub fn new() -> Self {
        let epoch = Instant::now();
        Self::with_clock(move || epoch.elapsed().as_secs_f64())
    }

    /// A presenter, off, paced by the host's clock instead of real time: `clock` answers seconds
    /// that never go back. For a host that draws frames faster than they are watched (a test, a
    /// fixed-rate frame writer): a headless recording with a fixed step gives the same video on
    /// every machine.
    pub fn with_clock(clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            shared: Arc::new(Shared {
                active: Arc::new(AtomicBool::new(false)),
                stage: Mutex::new(Stage::default()),
                clock: Box::new(clock),
                clean: Arc::new(AtomicBool::new(false)),
                view_request: Mutex::default(),
                profile: Mutex::default(),
                hold_until_s: Mutex::default(),
                #[cfg(feature = "record")]
                recording: Mutex::default(),
            }),
        }
    }

    /// Whether the presenter is on (one atomic load).
    pub fn is_active(&self) -> bool {
        self.shared.active.load(Ordering::Acquire)
    }

    /// The flag [`Self::is_active`] reads, for a dispatcher that checks it without calling in.
    pub fn active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.active)
    }

    /// Seconds on the presenter's clock.
    fn now_s(&self) -> f64 {
        (self.shared.clock)()
    }

    fn view_request(&self) -> MutexGuard<'_, record::ViewRequest> {
        self.shared
            .view_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(feature = "record")]
    fn recording(&self) -> MutexGuard<'_, Option<recorder::Recorder>> {
        self.shared
            .recording
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.shared.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, stage: &Stage) {
        self.shared.active.store(stage.is_on(), Ordering::Release);
    }

    /// Turns the presenter on, optionally at a speed in [`SPEED_RANGE`].
    pub fn start(&self, speed: Option<f32>) -> Result<(), StageError> {
        let now = self.now_s();
        let mut stage = self.stage();
        stage.start(speed, now)?;
        self.publish(&stage);
        Ok(())
    }

    /// Turns the presenter off; held calls are released in order. A recording ends too: the
    /// encoder finishes its file, and [`Self::record_stop`] answers the result.
    pub fn stop(&self) {
        {
            let mut stage = self.stage();
            stage.stop();
            self.publish(&stage);
        }
        if self.is_recording() {
            // The outcome stays with the recording for whoever asks next.
            let _ = self.record_stop();
        }
        self.end_profile();
    }

    /// Whether a call is being shown.
    pub fn is_presenting(&self) -> bool {
        self.stage().is_presenting()
    }

    /// Which parts of the overlay are painted.
    pub fn overlay(&self) -> Overlay {
        self.stage().overlay()
    }

    /// Chooses which parts of the overlay are painted; the pacing stays the same.
    pub fn set_overlay(&self, overlay: Overlay) {
        self.stage().set_overlay(overlay);
    }

    /// Pauses or resumes.
    pub fn set_paused(&self, paused: bool) -> Result<(), StageError> {
        let now = self.now_s();
        self.stage().set_paused(paused, now)
    }

    /// Single step: pause, then let exactly one call through.
    pub fn step(&self) -> Result<(), StageError> {
        let now = self.now_s();
        self.stage().step(now)
    }

    /// Changes the speed factor (a value in [`SPEED_RANGE`]).
    pub fn set_speed(&self, speed: f32) -> Result<(), StageError> {
        let now = self.now_s();
        self.stage().set_speed(speed, now)
    }

    /// Shows the agent's own caption, highlighting `target` when drawn; answers whether the
    /// target was found (`None` when none was named).
    pub fn caption(
        &self,
        text: &str,
        why: Option<&str>,
        target: Option<&str>,
    ) -> Result<Option<bool>, StageError> {
        let now = self.now_s();
        self.stage().caption(text, why, target, now)
    }

    /// Shows, moves (`Some`) or hides (`None`) the empty corner region. It stays until the
    /// presenter is turned off.
    pub fn set_corner(&self, corner: Option<Corner>) -> Result<(), StageError> {
        self.stage().set_corner(corner)
    }

    /// The corner region and its rectangle in points, while it is shown.
    pub fn corner(&self) -> Option<(Corner, egui::Rect)> {
        self.stage().corner()
    }

    /// Pixels of the drawn frame per point, which turn [`Presenter::corner`] and
    /// [`Presenter::last_highlight`] into places in a recorded picture.
    pub fn pixels_per_point(&self) -> f32 {
        self.stage().pixels_per_point()
    }

    /// The rectangle in points of the control highlighted last, and how many highlights there have
    /// been, this one included. It stays when a call without a control on screen follows.
    pub fn last_highlight(&self) -> Option<(u64, egui::Rect)> {
        self.stage()
            .last_highlight()
            .map(|(count, target)| (count, target.rect))
    }

    /// Whether the held call may run now (see [`stage::Stage::admit`]).
    pub fn admit(&self, call: &Call) -> Admission {
        let now = self.now_s();
        self.renew_profile();
        self.stage().admit(call, now)
    }

    /// Whether the call numbered `seq` is the one being shown (its route is already resolved).
    pub fn is_showing(&self, seq: u64) -> bool {
        self.stage().is_current(seq)
    }

    /// Whether the control `id` was drawn in the last frame.
    pub fn is_drawn(&self, id: &str) -> bool {
        self.stage().targets().get(id).is_some()
    }

    /// Whether it is paused, and the speed factor.
    pub fn status(&self) -> (bool, f32) {
        let stage = self.stage();
        (stage.is_paused(), stage.speed())
    }

    /// Call before the app draws its widgets: takes the targets the last frame registered as
    /// the snapshot calls are resolved against, and collects this frame's. Removes the collector
    /// while the presenter is off, so registration stays a no-op.
    pub fn begin_frame(&self, ctx: &egui::Context) {
        self.check_profile(Instant::now());
        record::publish_clean(ctx, self.is_recording());
        #[cfg(feature = "record")]
        self.begin_recorded_frame(ctx);
        let id = registry::collector_id();
        // Menus close even when the presenter was just stopped.
        let (request, close) = {
            let mut stage = self.stage();
            let press = stage.take_press().map(|id| (id, Action::Click));
            let request = press.or_else(|| stage.take_reveal().map(|id| (id, Action::ScrollIntoView)));
            let request = request
                .and_then(|(id, action)| Some((stage.targets().get(&id).and_then(|t| t.widget)?, action)));
            (request, stage.take_close())
        };
        if close {
            egui::Popup::close_all(ctx);
        }
        if let Some((widget, action)) = request {
            // egui hands the request to the widget when it is drawn, as it does a screen
            // reader's: the user's own pointer is not moved and no click lands elsewhere.
            ctx.input_mut(|input| {
                input
                    .events
                    .push(egui::Event::AccessKitActionRequest(ActionRequest {
                        action,
                        target_tree: TreeId::ROOT,
                        target_node: widget,
                        data: None,
                    }));
            });
        }
        if !self.is_active() {
            if ctx
                .data(|data| data.get_temp::<registry::Collector>(id))
                .is_some()
            {
                ctx.data_mut(|data| data.remove::<registry::Collector>(id));
            }
            return;
        }
        let collector = ctx.data_mut(|data| {
            data.get_temp_mut_or_insert_with::<registry::Collector>(id, Default::default)
                .clone()
        });
        let drawn = std::mem::take(&mut *collector.lock().unwrap_or_else(PoisonError::into_inner));
        let mut stage = self.stage();
        stage.set_targets(drawn, ctx.content_rect());
        stage.set_pixels_per_point(ctx.pixels_per_point());
    }

    /// Puts the last look at each frame in place, and tells the recording that a frame begins.
    #[cfg(feature = "record")]
    fn begin_recorded_frame(&self, ctx: &egui::Context) {
        if !self.is_recording() {
            return;
        }
        // egui keeps one plugin of a type, so this adds it once per context.
        ctx.add_plugin(scrub::RecordGuard(Arc::downgrade(&self.shared)));
        if let Some(recorder) = self.recording().as_mut() {
            recorder.begin_frame();
        }
    }

    /// Redacts what the frame painted, and tells the recording that it is drawn.
    #[cfg(feature = "record")]
    fn end_recorded_frame(&self, ctx: &egui::Context) {
        let Some(scrubber) = self.shared.scrubber() else {
            return;
        };
        scrubber.scrub_painted(ctx);
        if let Some(recorder) = self.recording().as_mut() {
            recorder.end_frame();
        }
    }

    /// Call after the app has drawn its widgets, as the last thing drawn: paints the highlight,
    /// the pointer and the caption card with its controls, and redacts the frame while a
    /// recording runs. Does nothing while the presenter is off.
    pub fn show(&self, ctx: &egui::Context) {
        if !self.is_active() {
            return;
        }
        let view = self.view();
        if let Some(action) = overlay::paint(ctx, &view) {
            match action {
                overlay::Action::Pause(paused) => {
                    let _ = self.set_paused(paused);
                }
                overlay::Action::Step => {
                    let _ = self.step();
                }
                overlay::Action::Speed(speed) => {
                    let _ = self.set_speed(speed);
                }
                overlay::Action::Stop => self.stop(),
            }
        }
        #[cfg(feature = "record")]
        self.end_recorded_frame(ctx);
        // The pacing clock and the held calls advance with frames.
        ctx.request_repaint();
    }

    /// The current view (tests and hosts that draw their own overlay). Its texts are redacted
    /// while a recording runs.
    pub fn view(&self) -> View {
        let now = self.now_s();
        let view = self.stage().view(now);
        #[cfg(feature = "record")]
        if let Some(scrubber) = self.shared.scrubber() {
            return view.map_text(|text| scrubber.scrub(text).into_owned());
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Id, LayerId, Rect, pos2};

    fn run_frame(ctx: &egui::Context, presenter: &Presenter, draw: impl FnMut(&egui::Context)) {
        let mut draw = draw;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            presenter.begin_frame(ui.ctx());
            draw(ui.ctx());
            presenter.show(ui.ctx());
        });
        // No renderer applies the font texture here, and egui asserts that none is dropped unseen.
        output.textures_delta.clear();
    }

    #[test]
    fn off_presenter_collects_nothing_and_admits_everything() {
        let ctx = egui::Context::default();
        let presenter = Presenter::new();
        run_frame(&ctx, &presenter, |ctx| {
            register_rect(
                ctx,
                "a",
                Rect::from_min_max(pos2(0.0, 0.0), pos2(9.0, 9.0)),
                LayerId::background(),
                TargetKind::Control,
            );
        });
        assert!(!presenter.is_active());
        assert!(
            ctx.data(|data| data.get_temp::<registry::Collector>(registry::collector_id()))
                .is_none()
        );
        let call = Call {
            seq: 0,
            what: "x".into(),
            why: None,
            route: Vec::new(),
            keys: None,
        };
        assert_eq!(presenter.admit(&call), Admission::Now);
    }

    #[test]
    fn targets_drawn_in_one_frame_resolve_in_the_next() {
        let ctx = egui::Context::default();
        let presenter = Presenter::new();
        presenter.start(Some(1.0)).expect("start");
        assert!(presenter.is_active());
        let rect = Rect::from_min_max(pos2(10.0, 10.0), pos2(50.0, 30.0));
        let draw = |ctx: &egui::Context| {
            register_rect(
                ctx,
                "save",
                rect,
                LayerId::new(egui::Order::Middle, Id::new("p")),
                TargetKind::Control,
            );
        };
        run_frame(&ctx, &presenter, draw);
        run_frame(&ctx, &presenter, draw);
        assert_eq!(
            presenter.stage().targets().get("save").map(|t| t.rect),
            Some(rect)
        );
        presenter.stop();
        run_frame(&ctx, &presenter, |_| {});
        assert!(
            ctx.data(|data| data.get_temp::<registry::Collector>(registry::collector_id()))
                .is_none()
        );
    }

    #[test]
    fn overlay_paints_while_on() {
        let ctx = egui::Context::default();
        let presenter = Presenter::new();
        presenter.start(None).expect("start");
        let call = Call {
            seq: 1,
            what: "scene.save".into(),
            why: Some("keep the edit".into()),
            route: vec!["missing".into()],
            keys: None,
        };
        run_frame(&ctx, &presenter, |_| {});
        assert_eq!(presenter.admit(&call), Admission::Later);
        run_frame(&ctx, &presenter, |_| {});
        let view = presenter.view();
        assert_eq!(
            view.caption.map(|c| c.line()),
            Some("Background step: scene.save".into())
        );
    }

    /// Draws a menu bar with a File menu, a nested Recent menu and a scrolled list, each widget
    /// registered by its response, and records whether the control's own click ever fired.
    fn draw_menus(ui: &mut egui::Ui, clicked: &mut bool) {
        egui::MenuBar::new().ui(ui, |ui| {
            let file = ui.menu_button("File", |ui| {
                let recent = ui.menu_button("Recent", |ui| {
                    let row = ui.button("Level one");
                    register_response("file.recent.one", &row);
                    *clicked |= row.clicked();
                });
                register_response("menu:File/Recent", &recent.response);
            });
            register_response("menu:File", &file.response);
        });
        egui::ScrollArea::vertical().max_height(60.0).show(ui, |ui| {
            for index in 0..40 {
                let row = ui.button(format!("Row {index}"));
                register_response(&format!("row:{index}"), &row);
            }
        });
    }

    /// A presenter whose clock moves 1/60 s per read, so a test never waits for real time.
    fn stepped_presenter() -> Presenter {
        let reads = std::sync::atomic::AtomicU32::new(0);
        Presenter::with_clock(move || f64::from(reads.fetch_add(1, Ordering::Relaxed)) / 60.0)
    }

    /// Admits a call for `route` over real egui frames; answers the last view while it was held.
    fn present(presenter: &Presenter, route: &[&str], clicked: &mut bool) -> View {
        let ctx = egui::Context::default();
        let call = Call {
            seq: 1,
            what: "open".into(),
            why: None,
            route: route.iter().map(|id| (*id).to_owned()).collect(),
            keys: None,
        };
        let mut last = presenter.view();
        for _ in 0..2_000 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0))),
                    ..egui::RawInput::default()
                },
                |ui| {
                    presenter.begin_frame(ui.ctx());
                    draw_menus(ui, clicked);
                    presenter.show(ui.ctx());
                },
            );
            output.textures_delta.clear();
            // The first frame draws the targets the call is resolved against.
            if ctx.cumulative_frame_nr() > 1 {
                if presenter.admit(&call) == Admission::Now {
                    return last;
                }
                last = presenter.view();
            }
        }
        panic!("the call was never released");
    }

    #[test]
    fn overlay_route_opens_the_apps_own_nested_menus() {
        let presenter = stepped_presenter();
        presenter.start(None).expect("start");
        let mut clicked = false;
        let view = present(
            &presenter,
            &["menu:File", "menu:File/Recent", "file.recent.one"],
            &mut clicked,
        );
        let highlight = view.highlight.expect("the entry is highlighted");
        assert!(presenter.is_drawn("file.recent.one"), "both menus opened");
        assert_eq!(
            presenter.stage().targets().get("file.recent.one").map(|t| t.rect),
            Some(highlight.rect)
        );
        assert!(
            !clicked,
            "the presenter presses openers, never the control itself"
        );
    }

    #[test]
    fn overlay_route_scrolls_a_hidden_row_into_view() {
        let presenter = stepped_presenter();
        presenter.start(None).expect("start");
        let view = present(&presenter, &["row:30"], &mut false);
        let highlight = view.highlight.expect("the row is highlighted");
        assert!(highlight.visible && highlight.rect.max.y < 120.0, "{highlight:?}");
    }
}
