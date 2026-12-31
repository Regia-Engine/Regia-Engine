// SPDX-License-Identifier: MPL-2.0
//! The presenter's state: the pacing clock, the call in progress, the step list and the caption.
//!
//! The clock runs in scaled seconds: real seconds times the speed factor, and only while the
//! presenter is on and not paused (or while a single step finishes). Each admitted agent call
//! becomes one step: the pointer walks the call's route and dwells on its last control, or, when
//! nothing of the route is drawn, a background caption is shown for a short read time. A held
//! call is released once its step's scaled time has passed.
//!
//! A route is a list of control ids from the outermost opener (a menu title) to the control the
//! call acts on. The pointer starts at the deepest id that is drawn, so a visible control is
//! reached directly and a hidden one through the menu or tab that reveals it. Each opener the
//! pointer reaches is pressed ([`Stage::take_press`]): the host's own widget opens, and the next
//! leg starts once a deeper id has been drawn. A control scrolled out of its area is scrolled
//! into view first ([`Stage::take_reveal`]). Every function takes the real time in
//! seconds as an argument, so tests drive the clock directly.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use egui::{Pos2, Rect};

use crate::pointer::{self, PointerPath};
use crate::registry::{Target, TargetKind, TargetRegistry};

/// The speed factors the presenter accepts: a quarter of real time to real time.
pub const SPEED_RANGE: RangeInclusive<f32> = 0.25..=1.0;
/// How long the pointer rests on a found target before the call runs, in scaled seconds.
pub const DWELL_S: f32 = 0.45;
/// How long a background step (no drawn target) holds its call, in scaled seconds.
pub const BACKGROUND_S: f32 = 0.6;
/// How long the pointer rests on an opener (a menu title, a tab) before it is pressed, in scaled
/// seconds.
pub const PRESS_S: f32 = 0.2;
/// How long the pointer waits after a press for a deeper control of the route to be drawn, in
/// scaled seconds; after that the step settles on what it reached.
pub const APPEAR_S: f32 = 0.5;
/// How many drawn frames a press gets to reveal the next control, whatever the frame time, up to
/// four times [`APPEAR_S`] (a window that draws nothing cannot hold a call forever).
const APPEAR_FRAMES: u32 = 3;
/// How many target snapshots it takes until one was drawn with the presenter's menus closed: the
/// next one is of the frame that still showed them.
const CLOSE_FRAMES: u8 = 2;
/// The longest the next call waits for that snapshot, in real seconds: a window that draws nothing
/// cannot hold it forever.
const CLOSE_WAIT_S: f64 = 1.0;
/// How long the keys of a call stay on screen after the call has run, in real seconds.
pub const KEYS_LINGER_S: f64 = 1.5;
/// The times after which a resting pointer may hide, in real seconds.
pub const IDLE_POINTER_RANGE: RangeInclusive<f32> = 0.5..=60.0;
/// How many steps the step list keeps.
pub const MAX_STEPS: usize = 8;
/// The longest caption or reason text kept, in characters; longer text is cut.
pub const MAX_TEXT_CHARS: usize = 240;

/// Whether a held call may run now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Run the call now.
    Now,
    /// Keep holding it; ask again next frame.
    Later,
}

/// Why a presenter command was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageError {
    /// The presenter is off; start it first.
    Off,
    /// The speed factor is outside [`SPEED_RANGE`] (or not a number).
    BadSpeed,
}

/// One agent call as the presenter sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    /// The dispatcher's sequence number; the same call keeps it while it is held.
    pub seq: u64,
    /// What the call does (shown as the caption's first line).
    pub what: String,
    /// Why the agent made it, from the call's optional `reason`.
    pub why: Option<String>,
    /// The control ids that lead to the call's control, outermost opener first and the control
    /// itself last. Empty when the call has no control: it is a background step.
    pub route: Vec<String>,
    /// The key chord that does the same by hand (`Ctrl+S`), for the key display.
    pub keys: Option<String>,
}

/// Which parts of the overlay are painted, and when a resting pointer hides. The pacing of the
/// calls does not depend on it, so two runs that differ only here stay aligned frame by frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overlay {
    /// The caption card.
    pub captions: bool,
    /// The keys of the call being shown.
    pub keys: bool,
    /// The step list and the pacing controls on the caption card.
    pub controls: bool,
    /// Hide the pointer this many seconds (in [`IDLE_POINTER_RANGE`]) after it last moved;
    /// `None` keeps it.
    pub idle_pointer_s: Option<f32>,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            captions: true,
            keys: false,
            controls: true,
            idle_pointer_s: None,
        }
    }
}

/// The caption line: what the agent does and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Caption {
    /// What the agent does.
    pub what: String,
    /// Why, when the agent said.
    pub why: Option<String>,
    /// True when the step has no drawn target: it runs in the background.
    pub background: bool,
}

impl Caption {
    /// The first caption line: `what`, or `Background step: what` when there is no target.
    pub fn line(&self) -> String {
        if self.background {
            format!("Background step: {}", self.what)
        } else {
            self.what.clone()
        }
    }
}

/// One entry of the step list.
#[derive(Clone, Debug, PartialEq)]
pub struct StepRecord {
    /// The call's sequence number.
    pub seq: u64,
    /// The step's caption.
    pub caption: Caption,
    /// Whether the call has been released to run.
    pub done: bool,
}

/// The corner of the picture the corner region sits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CornerPlace {
    /// Top left.
    TopLeft,
    /// Top right.
    TopRight,
    /// Bottom left.
    BottomLeft,
    /// Bottom right.
    BottomRight,
}

/// An empty 16:9 region in one corner of the picture, kept free for whatever is laid over the
/// recording when it is edited. The overlay paints a plain plate there and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corner {
    /// Which corner.
    pub at: CornerPlace,
    /// The region's width in percent of the picture's.
    pub percent: u8,
}

/// Gap between the corner region and the edges of the picture in points.
pub(crate) const CORNER_MARGIN: f32 = 24.0;

impl Corner {
    /// The region's rectangle in `screen`, in points.
    #[must_use]
    pub fn rect(self, screen: Rect) -> Rect {
        let width = screen.width() * f32::from(self.percent) / 100.0;
        let size = egui::vec2(width, width * 9.0 / 16.0);
        let inner = screen.shrink(CORNER_MARGIN);
        let min = match self.at {
            CornerPlace::TopLeft => inner.min,
            CornerPlace::TopRight => egui::pos2(inner.right() - size.x, inner.top()),
            CornerPlace::BottomLeft => egui::pos2(inner.left(), inner.bottom() - size.y),
            CornerPlace::BottomRight => inner.max - size,
        };
        Rect::from_min_size(min, size)
    }
}

/// What the overlay draws this frame.
#[derive(Clone, Debug, PartialEq)]
pub struct View {
    /// Where the pointer is, once it has a position.
    pub pointer: Option<Pos2>,
    /// The click pulse ring (radius, opacity), right after the pointer arrives.
    pub pulse: Option<(f32, f32)>,
    /// The highlighted target.
    pub highlight: Option<Target>,
    /// The corner region's rectangle in points, while it is shown.
    pub corner: Option<Rect>,
    /// The caption shown.
    pub caption: Option<Caption>,
    /// The step list, oldest first.
    pub steps: Vec<StepRecord>,
    /// Whether the presenter is paused.
    pub paused: bool,
    /// The speed factor.
    pub speed: f32,
    /// The key chord to show, when the key display is on.
    pub keys: Option<String>,
    /// Which parts are painted.
    pub overlay: Overlay,
}

#[cfg(feature = "record")]
impl View {
    /// The view with every text passed through `change`.
    pub(crate) fn map_text(mut self, change: impl Fn(&str) -> String) -> Self {
        let caption = |caption: &mut Caption| {
            caption.what = change(&caption.what);
            caption.why = caption.why.as_deref().map(&change);
        };
        self.caption.iter_mut().for_each(caption);
        self.steps.iter_mut().for_each(|step| caption(&mut step.caption));
        self.keys = self.keys.as_deref().map(&change);
        self
    }
}

/// The call in progress.
#[derive(Clone, Debug)]
struct Current {
    seq: u64,
    route: Vec<String>,
    phase: Phase,
    /// Started by a single step while paused: the clock runs until it ends.
    stepped: bool,
}

/// Where the call in progress stands. Times are on the scaled clock.
#[derive(Clone, Copy, Debug)]
enum Phase {
    /// No control of the route is drawn: the caption shows until `end_s`.
    Background { end_s: f64 },
    /// Route entry `leg` is drawn but scrolled out of view: it was asked to scroll into view.
    Reveal { leg: usize, start_s: f64, frames: u32 },
    /// The pointer travels to route entry `leg`, then rests on it.
    Travel {
        leg: usize,
        start_s: f64,
        path: PointerPath,
    },
    /// Route entry `leg` was pressed; a deeper entry should be drawn soon.
    Pressed {
        leg: usize,
        start_s: f64,
        path: PointerPath,
        pressed_s: f64,
        frames: u32,
    },
    /// The pointer rests on the last control it can reach until `end_s`.
    Settled {
        start_s: f64,
        path: PointerPath,
        end_s: f64,
    },
}

/// The presenter's state. See the module documentation.
#[derive(Clone, Debug)]
pub struct Stage {
    on: bool,
    speed: f32,
    paused: bool,
    step_tokens: u32,
    clock_s: f64,
    last_real_s: Option<f64>,
    current: Option<Current>,
    steps: VecDeque<StepRecord>,
    pointer_rest: Option<Pos2>,
    highlight: Option<Target>,
    /// The control highlighted last, whether or not it still is, and how many there have been, this
    /// one included.
    last_highlight: Option<(u64, Target)>,
    corner: Option<Corner>,
    note: Option<Caption>,
    targets: TargetRegistry,
    screen: Rect,
    /// Pixels of the drawn frame per point.
    pixels_per_point: f32,
    /// The opener pressed and not yet delivered to its widget.
    press: Option<String>,
    /// The control asked to scroll into view and not yet delivered to its widget.
    reveal: Option<String>,
    /// Whether the call in progress pressed an opener, and whether what it opened must close.
    opened: bool,
    close: bool,
    /// Set while the snapshot still holds the controls of menus that are closing.
    closing: Option<Closing>,
    overlay: Overlay,
    keys: Option<KeyDisplay>,
    /// Where the pointer was last drawn, and the real time it got there.
    pointer_moved: Option<(Pos2, f64)>,
}

/// Menus the presenter opened are closing.
#[derive(Clone, Copy, Debug)]
struct Closing {
    /// Snapshots still to come before one shows them closed.
    frames: u8,
    /// The real time after which the next call no longer waits for them.
    until_s: f64,
}

/// The chord of the latest call that has one.
#[derive(Clone, Debug)]
struct KeyDisplay {
    chord: String,
    /// The real time it goes away; `None` while its call is in progress.
    until_s: Option<f64>,
}

impl Default for Stage {
    fn default() -> Self {
        Self {
            on: false,
            speed: 1.0,
            paused: false,
            step_tokens: 0,
            clock_s: 0.0,
            last_real_s: None,
            current: None,
            steps: VecDeque::new(),
            pointer_rest: None,
            highlight: None,
            last_highlight: None,
            corner: None,
            note: None,
            targets: TargetRegistry::default(),
            screen: Rect::NOTHING,
            pixels_per_point: 1.0,
            press: None,
            reveal: None,
            opened: false,
            close: false,
            closing: None,
            overlay: Overlay::default(),
            keys: None,
            pointer_moved: None,
        }
    }
}

/// `text` cut to [`MAX_TEXT_CHARS`] characters, with an ellipsis when cut.
pub fn clip_text(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Checks a speed factor against [`SPEED_RANGE`].
pub fn check_speed(speed: f32) -> Result<f32, StageError> {
    if SPEED_RANGE.contains(&speed) {
        Ok(speed)
    } else {
        Err(StageError::BadSpeed)
    }
}

impl Stage {
    /// Whether the presenter is on.
    pub fn is_on(&self) -> bool {
        self.on
    }

    /// Whether it is paused.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// The speed factor.
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// The scaled clock in seconds.
    pub fn clock_s(&self) -> f64 {
        self.clock_s
    }

    /// Which parts of the overlay are painted.
    pub fn overlay(&self) -> Overlay {
        self.overlay
    }

    /// Chooses which parts of the overlay are painted.
    pub fn set_overlay(&mut self, overlay: Overlay) {
        self.overlay = overlay;
    }

    /// Whether a call is being shown: its pointer path or its caption time still runs.
    pub fn is_presenting(&self) -> bool {
        self.current.is_some()
    }

    /// Turns the presenter on (running, not paused), optionally at a new speed. Starting while
    /// on only changes the speed.
    pub fn start(&mut self, speed: Option<f32>, now_s: f64) -> Result<(), StageError> {
        if let Some(speed) = speed {
            self.speed = check_speed(speed)?;
        }
        self.tick(now_s);
        if !self.on {
            self.on = true;
            self.paused = false;
            self.step_tokens = 0;
            self.steps.clear();
            self.note = None;
            self.highlight = None;
        }
        Ok(())
    }

    /// Turns the presenter off; the dispatcher then releases every held call in order.
    pub fn stop(&mut self) {
        self.on = false;
        self.paused = false;
        self.step_tokens = 0;
        self.drop_current();
        self.highlight = None;
        self.corner = None;
        self.note = None;
        self.keys = None;
        self.pointer_moved = None;
        self.last_real_s = None;
    }

    /// Pauses (`true`) or resumes (`false`). A paused presenter holds every call, and the
    /// pointer stops where it is.
    pub fn set_paused(&mut self, paused: bool, now_s: f64) -> Result<(), StageError> {
        if !self.on {
            return Err(StageError::Off);
        }
        self.tick(now_s);
        self.paused = paused;
        if !paused {
            self.step_tokens = 0;
        }
        Ok(())
    }

    /// Single step: pauses if running, then lets exactly one call through. A call already in
    /// progress is that one call: it finishes and the next call is held.
    pub fn step(&mut self, now_s: f64) -> Result<(), StageError> {
        if !self.on {
            return Err(StageError::Off);
        }
        self.tick(now_s);
        self.paused = true;
        match &mut self.current {
            Some(current) if !current.stepped => current.stepped = true,
            _ => self.step_tokens = self.step_tokens.saturating_add(1),
        }
        Ok(())
    }

    /// Changes the speed factor. Allowed while off (it applies from the next start).
    pub fn set_speed(&mut self, speed: f32, now_s: f64) -> Result<(), StageError> {
        let speed = check_speed(speed)?;
        self.tick(now_s);
        self.speed = speed;
        Ok(())
    }

    /// Shows a caption the agent wrote itself, outside any call, highlighting `target` when it
    /// is drawn. Answers whether the target was found (`None` when no target was named).
    pub fn caption(
        &mut self,
        text: &str,
        why: Option<&str>,
        target: Option<&str>,
        now_s: f64,
    ) -> Result<Option<bool>, StageError> {
        if !self.on {
            return Err(StageError::Off);
        }
        self.tick(now_s);
        let found = target.map(|id| self.targets.get(id).copied());
        let background = matches!(found, Some(None));
        if let Some(Some(target)) = found {
            self.show_highlight(target);
        }
        self.note = Some(Caption {
            what: clip_text(text),
            why: why.map(clip_text),
            background,
        });
        Ok(found.map(|found| found.is_some()))
    }

    fn show_highlight(&mut self, target: Target) {
        self.highlight = Some(target);
        let count = self.last_highlight.map_or(0, |(count, _)| count);
        self.last_highlight = Some((count + 1, target));
    }

    /// The control highlighted last, and how many highlights there have been, this one included.
    /// It stays when a call without a control on screen follows.
    pub fn last_highlight(&self) -> Option<(u64, Target)> {
        self.last_highlight
    }

    /// Shows, moves (`Some`) or hides (`None`) the corner region. It stays until the presenter is
    /// turned off.
    pub fn set_corner(&mut self, corner: Option<Corner>) -> Result<(), StageError> {
        if !self.on {
            return Err(StageError::Off);
        }
        self.corner = corner;
        Ok(())
    }

    /// The corner region and its rectangle in points, while it is shown.
    pub fn corner(&self) -> Option<(Corner, Rect)> {
        self.corner.map(|corner| (corner, corner.rect(self.screen)))
    }

    /// Replaces the target snapshot with the targets drawn in the last frame and records the
    /// screen area (the pointer's first position is its centre).
    pub fn set_targets(&mut self, targets: TargetRegistry, screen: Rect) {
        self.targets = targets;
        self.screen = screen;
        self.closing = self.closing.and_then(|closing| {
            let frames = closing.frames.checked_sub(1).filter(|frames| *frames > 0)?;
            Some(Closing { frames, ..closing })
        });
        if let Some(Current {
            phase: Phase::Pressed { frames, .. } | Phase::Reveal { frames, .. },
            ..
        }) = &mut self.current
        {
            *frames = frames.saturating_add(1);
        }
    }

    /// Records the scale the last frame was drawn at.
    pub fn set_pixels_per_point(&mut self, pixels_per_point: f32) {
        self.pixels_per_point = pixels_per_point;
    }

    /// Pixels of the drawn frame per point.
    pub fn pixels_per_point(&self) -> f32 {
        self.pixels_per_point
    }

    /// The opener pressed since the last ask. The host hands it to the widget registered under
    /// that id, which opens as it does for a user's click.
    pub fn take_press(&mut self) -> Option<String> {
        self.press.take()
    }

    /// The control to scroll into view since the last ask; the host hands it to its widget.
    pub fn take_reveal(&mut self) -> Option<String> {
        self.reveal.take()
    }

    /// Whether the menus the presenter opened must close now (their call was released or gone).
    pub fn take_close(&mut self) -> bool {
        std::mem::take(&mut self.close)
    }

    /// Whether `seq` is the call in progress.
    pub fn is_current(&self, seq: u64) -> bool {
        self.current.as_ref().is_some_and(|current| current.seq == seq)
    }

    /// The target snapshot.
    pub fn targets(&self) -> &TargetRegistry {
        &self.targets
    }

    /// Advances the scaled clock to real time `now_s`.
    pub fn tick(&mut self, now_s: f64) {
        let advancing =
            self.on && (!self.paused || self.current.as_ref().is_some_and(|current| current.stepped));
        if let Some(last) = self.last_real_s
            && advancing
            && now_s > last
        {
            self.clock_s += (now_s - last) * f64::from(self.speed);
        }
        self.last_real_s = Some(now_s);
    }

    /// Whether the held call `call` (the oldest held call) may run now. Off: always. On: the
    /// first ask starts the call's step (unless paused with no single step left) and answers
    /// [`Admission::Later`]; once the step's scaled time has passed the answer is
    /// [`Admission::Now`].
    pub fn admit(&mut self, call: &Call, now_s: f64) -> Admission {
        self.tick(now_s);
        if !self.on {
            return Admission::Now;
        }
        if let Some(current) = &self.current {
            if current.seq == call.seq {
                if self.advance() {
                    self.finish();
                    return Admission::Now;
                }
                return Admission::Later;
            }
            // The call in progress left the queue without running (its caller gave up).
            self.drop_current();
        }
        // The last call's menus are in the snapshot until a frame was drawn without them; a route
        // resolved now would lead to an item that is about to vanish.
        if self.closing.is_some_and(|closing| now_s < closing.until_s) {
            return Admission::Later;
        }
        self.closing = None;
        let stepped = self.paused;
        if stepped {
            if self.step_tokens == 0 {
                return Admission::Later;
            }
            self.step_tokens -= 1;
        }
        self.begin(call, stepped);
        Admission::Later
    }

    /// The deepest entry of `route` after index `after` that is drawn, on screen or not.
    fn deepest_drawn(&self, route: &[String], after: Option<usize>) -> Option<(usize, Target)> {
        let first = after.map_or(0, |index| index + 1);
        (first..route.len())
            .rev()
            .find_map(|index| self.targets.get(&route[index]).map(|target| (index, *target)))
    }

    /// The deepest entry of `route` before index `before` that is on screen.
    fn deepest_visible(&self, route: &[String], before: usize) -> Option<(usize, Target)> {
        (0..before.min(route.len())).rev().find_map(|index| {
            let target = self.targets.get(&route[index])?;
            target.visible.then_some((index, *target))
        })
    }

    /// The phase that goes to route entry `leg`, drawn at `target`: travel there, or first scroll
    /// it into view.
    fn approach(&mut self, route: &[String], leg: usize, target: &Target) -> Phase {
        if target.visible {
            self.show_highlight(*target);
            return self.travel(leg, target);
        }
        self.reveal = Some(route[leg].clone());
        Phase::Reveal {
            leg,
            start_s: self.clock_s,
            frames: 0,
        }
    }

    /// The pointer move from `from` (default: where it rests, or the screen's centre) to `target`.
    fn path_to(&self, target: &Target) -> PointerPath {
        let from = self.pointer_rest.unwrap_or_else(|| {
            if self.screen.is_positive() {
                self.screen.center()
            } else {
                target.rect.center()
            }
        });
        PointerPath::new(from, target.rect.center())
    }

    /// The phase that travels to route entry `leg`.
    fn travel(&self, leg: usize, target: &Target) -> Phase {
        Phase::Travel {
            leg,
            start_s: self.clock_s,
            path: self.path_to(target),
        }
    }

    /// Moves the call in progress along its route; true once its step is over.
    fn advance(&mut self) -> bool {
        let Some(current) = self.current.clone() else {
            return true;
        };
        let clock_s = self.clock_s;
        match current.phase {
            Phase::Background { end_s } | Phase::Settled { end_s, .. } => clock_s >= end_s,
            Phase::Reveal { leg, start_s, frames } => {
                let target = self.targets.get(&current.route[leg]).copied();
                // The first frame after the request scrolls; the next one draws it in place.
                if let Some(target) = target.filter(|target| target.visible && frames >= 2) {
                    self.show_highlight(target);
                    self.set_phase(self.travel(leg, &target));
                    return false;
                }
                let waited = clock_s - start_s;
                let appear_s = f64::from(APPEAR_S);
                if waited < appear_s || (frames < APPEAR_FRAMES && waited < appear_s * 4.0) {
                    return false;
                }
                // It cannot be shown (its area is too small): settle on what is on screen.
                let phase = match self.deepest_visible(&current.route, leg) {
                    Some((_, target)) => {
                        self.show_highlight(target);
                        let path = self.path_to(&target);
                        Phase::Settled {
                            start_s: clock_s,
                            path,
                            end_s: clock_s + f64::from(path.duration_s + DWELL_S),
                        }
                    }
                    None => {
                        // Nothing to point at: the step says so, like a call with no control.
                        if let Some(step) = self.steps.back_mut() {
                            step.caption.background = true;
                        }
                        Phase::Background {
                            end_s: clock_s + f64::from(BACKGROUND_S),
                        }
                    }
                };
                self.set_phase(phase);
                false
            }
            Phase::Travel { leg, start_s, path } => {
                let arrived_s = start_s + f64::from(path.duration_s);
                let last = leg + 1 == current.route.len();
                let panel = self
                    .targets
                    .get(&current.route[leg])
                    .is_some_and(|target| target.kind == TargetKind::Panel);
                if last || panel {
                    // A panel is not pressed: it is as close as the route gets to a control that
                    // is not drawn.
                    let end_s = arrived_s + f64::from(DWELL_S);
                    if clock_s < arrived_s {
                        return false;
                    }
                    self.set_phase(Phase::Settled { start_s, path, end_s });
                    return clock_s >= end_s;
                }
                if clock_s >= arrived_s + f64::from(PRESS_S) {
                    self.press = Some(current.route[leg].clone());
                    self.opened = true;
                    self.pointer_rest = Some(path.to);
                    self.set_phase(Phase::Pressed {
                        leg,
                        start_s,
                        path,
                        pressed_s: clock_s,
                        frames: 0,
                    });
                }
                false
            }
            Phase::Pressed {
                leg,
                start_s,
                path,
                pressed_s,
                frames,
            } => {
                // The snapshot may predate the press until one frame has been drawn after it.
                let deeper = (frames > 0)
                    .then(|| self.deepest_drawn(&current.route, Some(leg)))
                    .flatten();
                if let Some((next, target)) = deeper {
                    let phase = self.approach(&current.route, next, &target);
                    self.set_phase(phase);
                    return false;
                }
                let waited = clock_s - pressed_s;
                let appear_s = f64::from(APPEAR_S);
                if waited >= appear_s * 4.0 || (waited >= appear_s && frames >= APPEAR_FRAMES) {
                    self.set_phase(Phase::Settled {
                        start_s,
                        path,
                        end_s: clock_s,
                    });
                    return true;
                }
                false
            }
        }
    }

    fn set_phase(&mut self, phase: Phase) {
        if let Some(current) = &mut self.current {
            current.phase = phase;
        }
    }

    /// Ends the call in progress without marking it done.
    fn drop_current(&mut self) {
        self.current = None;
        if let Some(keys) = &mut self.keys {
            let now = self.last_real_s.unwrap_or_default();
            keys.until_s.get_or_insert(now + KEYS_LINGER_S);
        }
        self.press = None;
        self.reveal = None;
        if std::mem::take(&mut self.opened) {
            self.close = true;
            self.closing = Some(Closing {
                frames: CLOSE_FRAMES,
                until_s: self.last_real_s.unwrap_or_default() + CLOSE_WAIT_S,
            });
        }
    }

    fn begin(&mut self, call: &Call, stepped: bool) {
        self.highlight = None;
        let drawn = self.deepest_drawn(&call.route, None);
        let phase = match &drawn {
            Some((leg, target)) => self.approach(&call.route, *leg, target),
            None => Phase::Background {
                end_s: self.clock_s + f64::from(BACKGROUND_S),
            },
        };
        let caption = Caption {
            what: clip_text(&call.what),
            why: call.why.as_deref().map(clip_text),
            background: drawn.is_none(),
        };
        self.note = None;
        // A call without a chord ends the display of the one before it.
        self.keys = call.keys.as_deref().map(|chord| KeyDisplay {
            chord: clip_text(chord),
            until_s: None,
        });
        self.steps.push_back(StepRecord {
            seq: call.seq,
            caption,
            done: false,
        });
        while self.steps.len() > MAX_STEPS {
            self.steps.pop_front();
        }
        self.current = Some(Current {
            seq: call.seq,
            route: call.route.clone(),
            phase,
            stepped,
        });
    }

    fn finish(&mut self) {
        let Some(current) = self.current.clone() else {
            return;
        };
        self.drop_current();
        if let Phase::Settled { path, .. } = current.phase {
            self.pointer_rest = Some(path.to);
        }
        if let Some(record) = self
            .steps
            .iter_mut()
            .rev()
            .find(|record| record.seq == current.seq)
        {
            record.done = true;
        }
    }

    /// What to draw at real time `now_s`.
    pub fn view(&mut self, now_s: f64) -> View {
        self.tick(now_s);
        let (pointer, pulse) = match &self.current {
            Some(Current {
                phase:
                    Phase::Travel { start_s, path, .. }
                    | Phase::Pressed { start_s, path, .. }
                    | Phase::Settled { start_s, path, .. },
                ..
            }) => {
                let elapsed = (self.clock_s - start_s) as f32;
                (Some(path.at(elapsed)), pointer::pulse(elapsed - path.duration_s))
            }
            _ => (self.pointer_rest, None),
        };
        let pointer = pointer.filter(|at| !self.pointer_is_idle(*at, now_s));
        let keys = self
            .keys
            .as_ref()
            .filter(|keys| self.overlay.keys && keys.until_s.is_none_or(|until| now_s < until))
            .map(|keys| keys.chord.clone());
        let caption = self
            .note
            .clone()
            .or_else(|| self.steps.back().map(|record| record.caption.clone()));
        View {
            pointer,
            pulse,
            highlight: self.highlight,
            corner: self.corner().map(|(_, rect)| rect),
            caption,
            steps: self.steps.iter().cloned().collect(),
            paused: self.paused,
            speed: self.speed,
            keys,
            overlay: self.overlay,
        }
    }

    /// Notes where the pointer is at real time `now_s`; whether it has rested there for the
    /// overlay's idle time.
    fn pointer_is_idle(&mut self, at: Pos2, now_s: f64) -> bool {
        let moved_s = match self.pointer_moved {
            Some((last, moved_s)) if last == at => moved_s,
            _ => {
                self.pointer_moved = Some((at, now_s));
                now_s
            }
        };
        self.overlay
            .idle_pointer_s
            .is_some_and(|idle| now_s - moved_s >= f64::from(idle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Id, LayerId, pos2};

    fn call(seq: u64, target: Option<&str>) -> Call {
        Call {
            seq,
            what: format!("call {seq}"),
            why: Some("because".into()),
            route: target.map(str::to_owned).into_iter().collect(),
            keys: None,
        }
    }

    fn stage_with_button() -> Stage {
        let mut registry = TargetRegistry::default();
        registry.insert(
            "file.save",
            Target {
                rect: Rect::from_min_max(pos2(100.0, 100.0), pos2(140.0, 120.0)),
                layer: LayerId::new(egui::Order::Middle, Id::new("panel")),
                kind: TargetKind::Control,
                widget: None,
                visible: true,
            },
        );
        let mut stage = Stage::default();
        stage.set_targets(registry, Rect::from_min_max(pos2(0.0, 0.0), pos2(800.0, 600.0)));
        stage
    }

    /// Asks for `call` every 1/60 s from `from_s` until it is admitted or `until_s` passes;
    /// answers the real time it was admitted at.
    fn admitted_at(stage: &mut Stage, call: &Call, from_s: f64, until_s: f64) -> Option<f64> {
        let mut t = from_s;
        while t <= until_s {
            if stage.admit(call, t) == Admission::Now {
                return Some(t);
            }
            t += 1.0 / 60.0;
        }
        None
    }

    #[test]
    fn off_admits_at_once() {
        let mut stage = Stage::default();
        assert_eq!(stage.admit(&call(1, Some("file.save")), 0.0), Admission::Now);
        assert!(stage.view(0.0).steps.is_empty());
    }

    #[test]
    fn on_holds_a_call_for_its_approach_and_dwell() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let first = call(1, Some("file.save"));
        assert_eq!(stage.admit(&first, 0.0), Admission::Later);
        let at = admitted_at(&mut stage, &first, 0.0, 10.0).expect("admitted");
        let path = PointerPath::new(pos2(400.0, 300.0), pos2(120.0, 110.0));
        let expected = f64::from(path.duration_s + DWELL_S);
        assert!(
            (at - expected).abs() < 0.05,
            "admitted at {at}, expected about {expected}"
        );
        assert!(stage.view(at).steps[0].done);
    }

    #[test]
    fn slower_speed_holds_longer() {
        let mut fast = stage_with_button();
        let mut slow = stage_with_button();
        fast.start(Some(1.0), 0.0).expect("start");
        slow.start(Some(0.25), 0.0).expect("start");
        let c = call(1, Some("file.save"));
        let fast_at = admitted_at(&mut fast, &c, 0.0, 30.0).expect("fast");
        let slow_at = admitted_at(&mut slow, &c, 0.0, 30.0).expect("slow");
        assert!((slow_at / fast_at - 4.0).abs() < 0.2, "{slow_at} vs {fast_at}");
    }

    #[test]
    fn pause_blocks_every_call() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        stage.set_paused(true, 0.0).expect("pause");
        let c = call(1, Some("file.save"));
        assert_eq!(admitted_at(&mut stage, &c, 0.0, 120.0), None);
        // Nothing started while paused.
        assert!(stage.view(120.0).steps.is_empty());
        // Resuming lets it through.
        stage.set_paused(false, 120.0).expect("resume");
        assert!(admitted_at(&mut stage, &c, 120.0, 125.0).is_some());
    }

    #[test]
    fn pause_mid_step_freezes_the_pointer_and_the_call() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let c = call(1, Some("file.save"));
        assert_eq!(stage.admit(&c, 0.0), Admission::Later);
        assert_eq!(stage.admit(&c, 0.1), Admission::Later);
        stage.set_paused(true, 0.1).expect("pause");
        let frozen = stage.view(0.1).pointer;
        assert_eq!(admitted_at(&mut stage, &c, 0.1, 60.0), None);
        assert_eq!(stage.view(60.0).pointer, frozen);
    }

    #[test]
    fn step_releases_exactly_one_call() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        stage.set_paused(true, 0.0).expect("pause");
        let first = call(1, Some("file.save"));
        let second = call(2, None);
        assert_eq!(admitted_at(&mut stage, &first, 0.0, 10.0), None);
        stage.step(10.0).expect("step");
        let at = admitted_at(&mut stage, &first, 10.0, 20.0).expect("one call released");
        // The next call stays held however long we wait.
        assert_eq!(admitted_at(&mut stage, &second, at, at + 120.0), None);
        assert!(stage.is_paused());
        assert_eq!(stage.view(at + 120.0).steps.len(), 1);
        // A second step releases the second call, and only it.
        stage.step(at + 120.0).expect("step");
        let at2 = admitted_at(&mut stage, &second, at + 120.0, at + 130.0).expect("second released");
        let third = call(3, None);
        assert_eq!(admitted_at(&mut stage, &third, at2, at2 + 60.0), None);
    }

    #[test]
    fn step_while_running_finishes_the_current_call_then_holds() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let first = call(1, Some("file.save"));
        assert_eq!(stage.admit(&first, 0.0), Admission::Later);
        stage.step(0.05).expect("step");
        assert!(admitted_at(&mut stage, &first, 0.05, 5.0).is_some());
        assert_eq!(admitted_at(&mut stage, &call(2, None), 5.0, 60.0), None);
    }

    #[test]
    fn missing_target_gives_a_background_caption() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let c = call(7, Some("no.such.control"));
        assert_eq!(stage.admit(&c, 0.0), Admission::Later);
        let view = stage.view(0.0);
        let caption = view.caption.expect("caption");
        assert!(caption.background);
        assert_eq!(caption.line(), "Background step: call 7");
        assert_eq!(caption.why.as_deref(), Some("because"));
        assert!(view.highlight.is_none());
        let at = admitted_at(&mut stage, &c, 0.0, 5.0).expect("released");
        assert!((at - f64::from(BACKGROUND_S)).abs() < 0.05, "{at}");
    }

    #[test]
    fn found_target_is_highlighted_and_the_pointer_ends_on_it() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let c = call(1, Some("file.save"));
        assert_eq!(stage.admit(&c, 0.0), Admission::Later);
        let view = stage.view(0.0);
        assert!(view.highlight.is_some());
        assert_eq!(view.pointer, Some(pos2(400.0, 300.0)));
        assert_eq!(view.caption.map(|c| c.line()), Some("call 1".to_owned()));
        let at = admitted_at(&mut stage, &c, 0.0, 5.0).expect("released");
        assert_eq!(stage.view(at).pointer, Some(pos2(120.0, 110.0)));
    }

    #[test]
    fn a_dropped_call_does_not_wedge_the_next() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        assert_eq!(stage.admit(&call(1, None), 0.0), Admission::Later);
        // Call 1 timed out at its caller and left the queue; call 2 is now the oldest.
        assert!(admitted_at(&mut stage, &call(2, None), 0.1, 5.0).is_some());
    }

    #[test]
    fn speed_is_checked_and_commands_need_the_presenter_on() {
        let mut stage = Stage::default();
        assert_eq!(stage.set_paused(true, 0.0), Err(StageError::Off));
        assert_eq!(stage.step(0.0), Err(StageError::Off));
        assert_eq!(stage.caption("hi", None, None, 0.0), Err(StageError::Off));
        assert_eq!(stage.start(Some(2.0), 0.0), Err(StageError::BadSpeed));
        assert_eq!(stage.start(Some(0.1), 0.0), Err(StageError::BadSpeed));
        assert_eq!(stage.set_speed(f32::NAN, 0.0), Err(StageError::BadSpeed));
        assert!(!stage.is_on());
        stage.set_speed(0.5, 0.0).expect("speed while off");
        stage.start(None, 0.0).expect("start");
        assert_eq!(stage.speed(), 0.5);
    }

    #[test]
    fn agent_caption_reports_whether_its_target_was_found() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        assert_eq!(
            stage.caption("Saving", Some("keep work"), Some("file.save"), 0.0),
            Ok(Some(true))
        );
        assert!(stage.view(0.0).highlight.is_some());
        assert_eq!(stage.caption("Hidden", None, Some("nope"), 0.0), Ok(Some(false)));
        let caption = stage.view(0.0).caption.expect("caption");
        assert_eq!(caption.line(), "Background step: Hidden");
        assert_eq!(stage.caption("Plain", None, None, 0.0), Ok(None));
    }

    #[test]
    fn stop_releases_everything_and_clears_the_stage() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        stage.set_paused(true, 0.0).expect("pause");
        stage.stop();
        assert_eq!(stage.admit(&call(1, None), 1.0), Admission::Now);
        assert!(!stage.is_on() && !stage.is_paused());
    }

    #[test]
    fn step_list_keeps_the_latest_steps() {
        let mut stage = stage_with_button();
        stage.start(None, 0.0).expect("start");
        let mut t = 0.0;
        for seq in 0..(MAX_STEPS as u64 + 3) {
            t = admitted_at(&mut stage, &call(seq, None), t, t + 5.0).expect("released");
        }
        let steps = stage.view(t).steps;
        assert_eq!(steps.len(), MAX_STEPS);
        assert_eq!(steps.last().map(|s| s.seq), Some(MAX_STEPS as u64 + 2));
        assert!(steps.iter().all(|s| s.done));
    }

    fn drawn(ids: &[(&str, TargetKind)]) -> TargetRegistry {
        let mut registry = TargetRegistry::default();
        for (index, (id, kind)) in ids.iter().enumerate() {
            let x = 40.0 * (index as f32 + 1.0);
            registry.insert(
                id,
                Target {
                    rect: Rect::from_min_max(pos2(x, 10.0), pos2(x + 30.0, 30.0)),
                    layer: LayerId::background(),
                    kind: *kind,
                    widget: None,
                    visible: true,
                },
            );
        }
        registry
    }

    const SCREEN: Rect = Rect {
        min: pos2(0.0, 0.0),
        max: pos2(800.0, 600.0),
    };

    /// Runs `call` against a fake app: a press of an id in `reveals` adds the ids it opens from
    /// the next frame on. Answers the presses in order, and whether the call was released.
    fn walk(
        stage: &mut Stage,
        call: &Call,
        first: &[(&'static str, TargetKind)],
        reveals: &[(&str, (&'static str, TargetKind))],
    ) -> (Vec<String>, bool) {
        let mut ids = first.to_vec();
        let mut presses = Vec::new();
        for frame in 0..1200 {
            stage.set_targets(drawn(&ids), SCREEN);
            if let Some(press) = stage.take_press() {
                for (opener, opened) in reveals {
                    if *opener == press {
                        ids.push(*opened);
                    }
                }
                presses.push(press);
            }
            if stage.admit(call, f64::from(frame) / 60.0) == Admission::Now {
                return (presses, true);
            }
        }
        (presses, false)
    }

    fn routed(ids: &[&str]) -> Call {
        Call {
            route: ids.iter().map(|id| (*id).to_owned()).collect(),
            ..call(1, None)
        }
    }

    const C: TargetKind = TargetKind::Control;

    #[test]
    fn a_hidden_control_is_reached_through_each_opener_in_turn() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let call = routed(&["menu:View", "menu:View/Panels", "row:layers"]);
        let (presses, released) = walk(
            &mut stage,
            &call,
            &[("menu:View", C)],
            &[
                ("menu:View", ("menu:View/Panels", C)),
                ("menu:View/Panels", ("row:layers", C)),
            ],
        );
        assert!(released);
        assert_eq!(
            presses,
            ["menu:View", "menu:View/Panels"],
            "the control itself is not pressed"
        );
        let row = drawn(&[("menu:View", C), ("menu:View/Panels", C), ("row:layers", C)]);
        assert_eq!(
            stage.view(20.0).pointer,
            row.get("row:layers").map(|target| target.rect.center())
        );
        assert!(stage.take_close(), "the menus it opened close");
        assert!(!stage.take_close(), "once");
    }

    #[test]
    fn a_drawn_control_is_reached_without_pressing_its_openers() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let (presses, released) = walk(
            &mut stage,
            &routed(&["menu:View", "tab:layers", "layers.add"]),
            &[("menu:View", C), ("tab:layers", C), ("layers.add", C)],
            &[],
        );
        assert!(released && presses.is_empty(), "{presses:?}");
        assert!(!stage.take_close());
    }

    #[test]
    fn a_control_that_never_appears_settles_on_the_panel() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let (presses, released) = walk(
            &mut stage,
            &routed(&["tab:layers", "panel:layers", "layers.add"]),
            &[("tab:layers", C)],
            &[("tab:layers", ("panel:layers", TargetKind::Panel))],
        );
        assert!(released);
        assert_eq!(presses, ["tab:layers"], "a panel is never pressed");
        let view = stage.view(20.0);
        assert_eq!(view.highlight.map(|target| target.kind), Some(TargetKind::Panel));
        assert!(view.caption.is_some_and(|caption| !caption.background));
    }

    #[test]
    fn a_control_scrolled_out_of_view_is_scrolled_to_first() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let call = routed(&["panel:layers", "layers.add"]);
        let registry = |visible: bool| {
            let shown = drawn(&[("panel:layers", TargetKind::Panel), ("layers.add", C)]);
            let target = Target {
                visible,
                ..*shown.get("layers.add").expect("drawn")
            };
            let mut registry = drawn(&[("panel:layers", TargetKind::Panel)]);
            registry.insert("layers.add", target);
            registry
        };
        let mut scrolled = 0;
        let mut released = false;
        for frame in 0..600 {
            stage.set_targets(registry(scrolled > 0), SCREEN);
            assert!(stage.take_press().is_none());
            if let Some(id) = stage.take_reveal() {
                assert_eq!(id, "layers.add");
                scrolled += 1;
            }
            if stage.admit(&call, f64::from(frame) / 60.0) == Admission::Now {
                released = true;
                break;
            }
        }
        assert!(released);
        assert_eq!(scrolled, 1, "asked once");
        assert_eq!(
            stage.view(20.0).highlight.map(|target| target.kind),
            Some(TargetKind::Control)
        );
        // A control that never comes into view leaves the call on its panel.
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let mut released = false;
        for frame in 0..600 {
            stage.set_targets(registry(false), SCREEN);
            if stage.admit(&call, f64::from(frame) / 60.0) == Admission::Now {
                released = true;
                break;
            }
        }
        assert!(released);
        assert_eq!(
            stage.view(20.0).highlight.map(|target| target.kind),
            Some(TargetKind::Panel)
        );
        // With nothing else on screen, the step becomes a background step and says so.
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let mut hidden = TargetRegistry::default();
        hidden.insert("layers.add", *registry(false).get("layers.add").expect("drawn"));
        let released = (0..600).any(|frame| {
            stage.set_targets(hidden.clone(), SCREEN);
            stage.admit(&call, f64::from(frame) / 60.0) == Admission::Now
        });
        assert!(released);
        let caption = stage.view(20.0).caption.expect("a caption");
        assert!(caption.background, "{caption:?}");
    }

    #[test]
    fn an_opener_that_opens_nothing_does_not_hold_the_call_forever() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let (presses, released) = walk(
            &mut stage,
            &routed(&["menu:File", "file.save"]),
            &[("menu:File", C)],
            &[],
        );
        assert!(released);
        assert_eq!(presses, ["menu:File"], "pressed once");
        // The same without any frame drawn after the press.
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        stage.set_targets(drawn(&[("menu:File", C)]), SCREEN);
        assert!(admitted_at(&mut stage, &routed(&["menu:File", "file.save"]), 0.0, 10.0).is_some());
    }

    #[test]
    fn a_dropped_call_closes_the_menu_it_opened() {
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        stage.set_targets(drawn(&[("menu:File", C)]), SCREEN);
        let call = routed(&["menu:File", "file.save"]);
        let mut t = 0.0;
        while stage.take_press().is_none() {
            assert_eq!(stage.admit(&call, t), Admission::Later);
            t += 1.0 / 60.0;
        }
        assert!(!stage.take_close());
        stage.stop();
        assert!(stage.take_close());
    }

    /// An app whose File menu shows two items while it is open. It draws after the presenter took the
    /// last frame's targets, as a host does.
    #[test]
    fn calls_in_one_menu_open_it_again_after_it_closed() {
        const MENU: &str = "menu:File";
        const ITEMS: [&str; 2] = ["file.save", "file.open"];
        let mut stage = Stage::default();
        stage.start(None, 0.0).expect("start");
        let shut = [(MENU, C)];
        let opened = [(MENU, C), (ITEMS[0], C), (ITEMS[1], C)];
        let mut open = false;
        let mut t = 0.0;
        for seq in 1..=4 {
            let item = ITEMS[seq as usize % ITEMS.len()];
            let call = Call {
                seq,
                ..routed(&[MENU, item])
            };
            let mut presses = 0;
            let mut released = false;
            for _ in 0..600 {
                let last_frame = drawn(if open { &opened } else { &shut });
                if let Some(press) = stage.take_press() {
                    assert_eq!(press, MENU);
                    presses += 1;
                    open = true;
                }
                if stage.take_close() {
                    open = false;
                }
                stage.set_targets(last_frame, SCREEN);
                t += 1.0 / 60.0;
                if stage.admit(&call, t) == Admission::Now {
                    released = true;
                    break;
                }
            }
            assert!(released, "call {seq}");
            assert_eq!(presses, 1, "call {seq} opens the menu itself");
            assert!(open, "call {seq}: the item is on screen when the call runs");
        }
        // A window that draws no more frames does not hold the next call forever.
        assert!(admitted_at(&mut stage, &call(9, None), t, t + 5.0).is_some());
    }

    #[test]
    fn long_text_is_clipped() {
        let long = "x".repeat(MAX_TEXT_CHARS + 10);
        let clipped = clip_text(&long);
        assert_eq!(clipped.chars().count(), MAX_TEXT_CHARS + 1);
        assert_eq!(clip_text("short"), "short");
    }
}
