// SPDX-License-Identifier: MPL-2.0
//! Browser input rules (spec 141 § 6, ADR-11330), platform-neutral so every rule is tested on
//! every platform with deterministic inputs. The DOM glue in `platform/web.rs` (wasm only) feeds
//! these types what the page reports; winit's web backend still delivers the keyboard, mouse,
//! wheel and touch events themselves into the existing action system.
//!
//! - [`WebInputGuard`]: canvas focus, page visibility and pointer lock. Lock loss, a hidden page
//!   and a page hide release every held key, button and touch and drop relative motion
//!   ([`apply_web_input_guard`]); an Escape out of pointer lock shows the pause UI and never
//!   reacquires the lock until the player resumes from it with a trusted gesture.
//! - [`route_key`]: physical game keys versus IME composition and browser-reserved shortcuts,
//!   which stay outside game control (the glue stops them before winit sees them).
//! - [`CanvasMetrics`]: CSS → physical pixel conversion with the device pixel ratio and the
//!   canvas origin, and safe-area insets, for DOM-side overlays such as virtual controls.
//! - [`scroll_suppressed`]: only a captured game gesture whose target is the game canvas
//!   prevents the page default; everything else scrolls and stays keyboard usable.
//! - [`WebGamepads`]: Gamepad API snapshots → the standard layout (W3C "standard" mapping), a
//!   player remap for unknown layouts (captured with [`RemapCapture`]), neutral values while
//!   the page is inactive, and stable device ids across frames through
//!   [`GamepadSnapshotTracker`].

use std::collections::{BTreeMap, BTreeSet};

use regia_app::prelude::*;
use regia_platform::{GamepadAxis, GamepadButton};
use serde::Serialize;

use crate::gamepad_ios::{ExtendedGamepadState, GamepadSnapshot, GamepadSnapshotTracker, SnapshotMessages};

/// Where a gesture came from (`Event.isTrusted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebActivation {
    /// A real user gesture, handled inside its own event callback.
    Trusted,
    /// A script-dispatched or agent-injected event; it can never request pointer lock.
    Synthetic,
}

/// A page or canvas lifecycle observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSignal {
    /// The game canvas lost keyboard focus (`blur`).
    CanvasBlur,
    /// The game canvas gained keyboard focus (`focus`).
    CanvasFocus,
    /// `visibilitychange` to hidden, `freeze` or `pagehide`.
    PageHidden,
    /// `visibilitychange` to visible, `resume` or `pageshow`.
    PageVisible,
    /// `pointerlockchange` with the canvas as the lock element.
    PointerLockAcquired,
    /// `pointerlockchange` with no lock element (Escape, a browser gesture, focus loss).
    PointerLockLost,
    /// `pointerlockerror`: the browser refused the request.
    PointerLockError,
}

/// Pointer-lock state of the game canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerLockState {
    /// No lock and none wanted right now.
    Unlocked,
    /// `requestPointerLock()` was called from a trusted gesture; waiting for the browser.
    Requested,
    /// The canvas holds the lock; relative motion is used.
    Locked,
    /// The lock was lost while playing: the pause UI is up and the lock is not reacquired until
    /// [`WebInputGuard::resume_from_pause`] with a trusted gesture.
    Paused,
}

/// Why a pointer-lock request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerLockRefusal {
    /// Not a trusted gesture.
    Synthetic,
    /// The page is hidden.
    Hidden,
    /// Already locked or requested.
    AlreadyActive,
    /// The pause UI is up: only its resume control may reacquire the lock.
    PausedNeedsResume,
}

/// What the glue and the input layer must do after a [`WebSignal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GuardOutcome {
    /// Release every held key, button and touch, and drop relative motion.
    pub release_held: bool,
    /// Show the pause UI (the lock was lost while playing).
    pub show_pause: bool,
}

/// Serializable input part of `web.lifecycle_status` (spec 141 § 10); the wasm backend keeps it
/// current as a resource.
#[derive(Resource, Debug, Clone, PartialEq, Serialize)]
pub struct WebInputStatus {
    /// The canvas has keyboard focus.
    pub focused: bool,
    /// The page is visible.
    pub visible: bool,
    /// Pointer-lock state.
    pub pointer_lock: PointerLockState,
    /// The pause UI is requested.
    pub pause_ui: bool,
    /// Times held input was released by blur, lock loss or a hidden page.
    pub releases: u64,
    /// Synthetic pointer-lock requests refused.
    pub synthetic_refusals: u64,
    /// Pointer-lock requests the browser refused (`pointerlockerror`).
    pub lock_errors: u64,
    /// Ids of connected gamepads with an unknown layout and no remap (show the remap UI).
    pub unknown_gamepads: Vec<String>,
}

/// Browser focus, visibility and pointer-lock rules (see the module docs). The wasm glue owns
/// one as a resource; tests drive it directly.
#[derive(Resource, Debug, Clone)]
pub struct WebInputGuard {
    focused: bool,
    visible: bool,
    lock: PointerLockState,
    pause_ui: bool,
    release_pending: bool,
    releases: u64,
    synthetic_refusals: u64,
    lock_errors: u64,
}

impl Default for WebInputGuard {
    fn default() -> Self {
        Self {
            focused: false,
            visible: true,
            lock: PointerLockState::Unlocked,
            pause_ui: false,
            release_pending: false,
            releases: 0,
            synthetic_refusals: 0,
            lock_errors: 0,
        }
    }
}

impl WebInputGuard {
    /// Folds one observation in. Repeated observations are idempotent.
    pub fn signal(&mut self, signal: WebSignal) -> GuardOutcome {
        let mut out = GuardOutcome::default();
        match signal {
            WebSignal::CanvasBlur => {
                if self.focused {
                    out.release_held = true;
                }
                self.focused = false;
            }
            WebSignal::CanvasFocus => self.focused = true,
            WebSignal::PageHidden => {
                if self.visible {
                    out.release_held = true;
                }
                self.visible = false;
                // The browser drops the lock with the page; come back to the pause UI.
                if matches!(self.lock, PointerLockState::Locked | PointerLockState::Requested) {
                    self.lock = PointerLockState::Paused;
                    self.pause_ui = true;
                    out.show_pause = true;
                }
            }
            WebSignal::PageVisible => self.visible = true,
            WebSignal::PointerLockAcquired => {
                self.lock = PointerLockState::Locked;
                self.pause_ui = false;
            }
            WebSignal::PointerLockLost => {
                if matches!(self.lock, PointerLockState::Locked | PointerLockState::Requested) {
                    self.lock = PointerLockState::Paused;
                    self.pause_ui = true;
                    out.release_held = true;
                    out.show_pause = true;
                }
            }
            WebSignal::PointerLockError => {
                self.lock_errors += 1;
                if self.lock == PointerLockState::Requested {
                    self.lock = PointerLockState::Unlocked;
                }
            }
        }
        if out.release_held {
            self.release_pending = true;
            self.releases += 1;
        }
        out
    }

    /// Asks to lock the pointer from a gesture. `Ok` means the glue calls
    /// `requestPointerLock()` now, inside that gesture's callback.
    pub fn request_pointer_lock(&mut self, activation: WebActivation) -> Result<(), PointerLockRefusal> {
        if activation == WebActivation::Synthetic {
            self.synthetic_refusals += 1;
            return Err(PointerLockRefusal::Synthetic);
        }
        if !self.visible {
            return Err(PointerLockRefusal::Hidden);
        }
        match self.lock {
            PointerLockState::Locked | PointerLockState::Requested => Err(PointerLockRefusal::AlreadyActive),
            PointerLockState::Paused => Err(PointerLockRefusal::PausedNeedsResume),
            PointerLockState::Unlocked => {
                self.lock = PointerLockState::Requested;
                Ok(())
            }
        }
    }

    /// The player chose Resume on the pause UI (a trusted gesture on that control): the pause
    /// ends and the lock is requested again. `Ok` means call `requestPointerLock()` now.
    pub fn resume_from_pause(&mut self, activation: WebActivation) -> Result<(), PointerLockRefusal> {
        if activation == WebActivation::Synthetic {
            self.synthetic_refusals += 1;
            return Err(PointerLockRefusal::Synthetic);
        }
        if !self.visible {
            return Err(PointerLockRefusal::Hidden);
        }
        if self.lock != PointerLockState::Paused {
            return Err(PointerLockRefusal::AlreadyActive);
        }
        self.pause_ui = false;
        self.lock = PointerLockState::Requested;
        Ok(())
    }

    /// The game left pointer-lock play (a menu): no lock wanted, no pause UI.
    pub fn leave_pointer_lock_play(&mut self) {
        self.lock = PointerLockState::Unlocked;
        self.pause_ui = false;
    }

    /// Relative mouse motion is used only while the canvas holds the lock.
    #[must_use]
    pub fn accepts_relative_motion(&self) -> bool {
        self.lock == PointerLockState::Locked
    }

    /// The game is in pointer-lock play (requested, locked or paused after a loss).
    #[must_use]
    pub fn pointer_lock_play(&self) -> bool {
        self.lock != PointerLockState::Unlocked
    }

    /// True while the canvas is focused and the page visible (keyboard input reaches the game).
    #[must_use]
    pub fn input_active(&self) -> bool {
        self.focused && self.visible
    }

    /// True while the page is visible: gamepads report values (they do not need canvas focus;
    /// a hidden page reads neutral values so nothing stays held).
    #[must_use]
    pub fn gamepads_active(&self) -> bool {
        self.visible
    }

    /// The pointer-lock state.
    #[must_use]
    pub fn pointer_lock(&self) -> PointerLockState {
        self.lock
    }

    /// True while the pause UI should be shown.
    #[must_use]
    pub fn pause_ui(&self) -> bool {
        self.pause_ui
    }

    /// Takes the pending release request (set by [`Self::signal`]).
    pub fn take_release(&mut self) -> bool {
        std::mem::take(&mut self.release_pending)
    }

    /// The status for UI and the agent protocol.
    #[must_use]
    pub fn status(&self, unknown_gamepads: Vec<String>) -> WebInputStatus {
        WebInputStatus {
            focused: self.focused,
            visible: self.visible,
            pointer_lock: self.lock,
            pause_ui: self.pause_ui,
            releases: self.releases,
            synthetic_refusals: self.synthetic_refusals,
            lock_errors: self.lock_errors,
            unknown_gamepads,
        }
    }
}

/// Applies a pending [`WebInputGuard`] release to the device state, after this frame's device
/// update: held keys and buttons go to just-released, live touches are cancelled, relative
/// motion is dropped. Outside pointer lock in pointer-lock play the motion is dropped too.
pub fn apply_web_input_guard(
    guard: Option<ResMut<WebInputGuard>>,
    mut keyboard: ResMut<crate::Keyboard>,
    mut mouse: ResMut<crate::Mouse>,
    mut touches: ResMut<crate::Touches>,
) {
    let Some(mut guard) = guard else {
        return;
    };
    if guard.take_release() {
        keyboard.release_all();
        mouse.release_all();
        touches.cancel_all();
    }
    if guard.pointer_lock_play() && !guard.accepts_relative_motion() {
        mouse.delta = regia_core::math::Vec2::ZERO;
    }
}

/// Keyboard modifiers of a DOM key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyModifiers {
    /// `ctrlKey`.
    pub ctrl: bool,
    /// `altKey`.
    pub alt: bool,
    /// `shiftKey`.
    pub shift: bool,
    /// `metaKey` (Command on macOS).
    pub meta: bool,
}

/// Where a DOM key event goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRoute {
    /// A physical game key (by `KeyboardEvent.code`); the game sees it.
    Game,
    /// Part of an IME composition: text goes to the text overlay, never to game actions.
    ImeComposition,
    /// A browser shortcut or reserved key: the browser keeps it, the game never sees it.
    Reserved,
}

/// Classifies a DOM key event by its physical `code`, its `key`, `isComposing` and modifiers.
/// Reserved: reload (F5, Ctrl/Cmd+R), address bar (F6, Ctrl/Cmd+L), fullscreen (F11), devtools
/// (F12, Ctrl/Cmd+Shift+I/J/C), tab and window keys (Ctrl/Cmd+T/W/N/Q/Tab/PageUp/PageDown/1–9),
/// print (Ctrl/Cmd+P), history (Alt+Left/Right, Alt+Home) and Alt+F4. Escape is never routed
/// to the game while it releases pointer lock; that is the browser's (see [`WebInputGuard`]).
#[must_use]
pub fn route_key(code: &str, key: &str, is_composing: bool, mods: KeyModifiers) -> KeyRoute {
    if is_composing || key == "Process" {
        return KeyRoute::ImeComposition;
    }
    if matches!(
        code,
        "F5" | "F6" | "F11" | "F12" | "BrowserBack" | "BrowserForward" | "BrowserRefresh"
    ) {
        return KeyRoute::Reserved;
    }
    let command = mods.ctrl || mods.meta;
    if command {
        if matches!(
            code,
            "KeyR" | "KeyL" | "KeyT" | "KeyW" | "KeyN" | "KeyQ" | "KeyP" | "Tab" | "PageUp" | "PageDown"
        ) {
            return KeyRoute::Reserved;
        }
        if let Some(digit) = code.strip_prefix("Digit")
            && matches!(digit, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        {
            return KeyRoute::Reserved;
        }
        if mods.shift && matches!(code, "KeyI" | "KeyJ" | "KeyC") {
            return KeyRoute::Reserved;
        }
    }
    if mods.alt && matches!(code, "ArrowLeft" | "ArrowRight" | "Home" | "F4") {
        return KeyRoute::Reserved;
    }
    KeyRoute::Game
}

/// What kind of default a DOM event would trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageGesture {
    /// A wheel event (page scroll / zoom with Ctrl).
    Wheel,
    /// A touch move or pointer drag (page pan / pinch zoom).
    TouchMove,
    /// A key press with its route.
    Key(KeyRoute),
}

/// True when the page default must be prevented: the event's target is the game canvas, the
/// game captured that gesture, and it is not a reserved key. Events elsewhere on the page (and
/// uncaptured ones) keep scrolling and stay keyboard usable.
#[must_use]
pub fn scroll_suppressed(target_is_canvas: bool, game_captured: bool, gesture: PageGesture) -> bool {
    if !target_is_canvas || !game_captured {
        return false;
    }
    !matches!(
        gesture,
        PageGesture::Key(KeyRoute::Reserved | KeyRoute::ImeComposition)
    )
}

/// Safe-area insets in CSS pixels (`env(safe-area-inset-*)`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SafeArea {
    /// Top inset.
    pub top: f64,
    /// Right inset.
    pub right: f64,
    /// Bottom inset.
    pub bottom: f64,
    /// Left inset.
    pub left: f64,
}

/// The canvas's place on the page: CSS origin and size, device pixel ratio and safe area.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasMetrics {
    /// `getBoundingClientRect().left`.
    pub css_left: f64,
    /// `getBoundingClientRect().top`.
    pub css_top: f64,
    /// CSS width.
    pub css_width: f64,
    /// CSS height.
    pub css_height: f64,
    /// `devicePixelRatio`; a non-finite or non-positive value is treated as 1.
    pub device_pixel_ratio: f64,
    /// Safe-area insets.
    pub safe_area: SafeArea,
}

impl CanvasMetrics {
    /// The device pixel ratio actually used.
    #[must_use]
    pub fn dpr(&self) -> f64 {
        let dpr = self.device_pixel_ratio;
        if dpr.is_finite() && dpr > 0.0 { dpr } else { 1.0 }
    }

    /// The canvas backing size in physical pixels (rounded, at least 1×1).
    #[must_use]
    pub fn physical_size(&self) -> (u32, u32) {
        let w = (self.css_width.max(0.0) * self.dpr()).round().max(1.0);
        let h = (self.css_height.max(0.0) * self.dpr()).round().max(1.0);
        (
            w.min(f64::from(u32::MAX)) as u32,
            h.min(f64::from(u32::MAX)) as u32,
        )
    }

    /// A DOM `clientX`/`clientY` to canvas physical pixels (origin top-left of the canvas).
    #[must_use]
    pub fn client_to_physical(&self, client_x: f64, client_y: f64) -> (f64, f64) {
        let dpr = self.dpr();
        ((client_x - self.css_left) * dpr, (client_y - self.css_top) * dpr)
    }

    /// True when a client point lies on the canvas.
    #[must_use]
    pub fn contains_client(&self, client_x: f64, client_y: f64) -> bool {
        let x = client_x - self.css_left;
        let y = client_y - self.css_top;
        x >= 0.0 && y >= 0.0 && x < self.css_width && y < self.css_height
    }

    /// The safe rectangle inside the canvas in physical pixels: `(x, y, width, height)`.
    #[must_use]
    pub fn safe_rect_physical(&self) -> (f64, f64, f64, f64) {
        let dpr = self.dpr();
        let s = self.safe_area;
        let w = (self.css_width - s.left - s.right).max(0.0);
        let h = (self.css_height - s.top - s.bottom).max(0.0);
        (s.left * dpr, s.top * dpr, w * dpr, h * dpr)
    }
}

/// One `Gamepad` object from `navigator.getGamepads()`, as read in one frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawWebGamepad {
    /// `Gamepad.index`.
    pub index: u32,
    /// `Gamepad.id` (vendor/product text).
    pub id: String,
    /// `Gamepad.mapping`: `"standard"` or empty for an unknown layout.
    pub mapping: String,
    /// `Gamepad.connected`.
    pub connected: bool,
    /// `Gamepad.buttons[i].value`.
    pub buttons: Vec<f32>,
    /// `Gamepad.axes[i]` (Y down-positive, as the Gamepad API reports).
    pub axes: Vec<f32>,
}

impl RawWebGamepad {
    /// True for the W3C standard layout.
    #[must_use]
    pub fn is_standard(&self) -> bool {
        self.mapping == "standard"
    }
}

fn value(values: &[f32], index: usize) -> f32 {
    values
        .get(index)
        .copied()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

/// Sets `button` on `state` (D-pad buttons combine into the D-pad axes).
fn set_button(state: &mut ExtendedGamepadState, button: GamepadButton, v: f32) {
    match button {
        GamepadButton::South => state.button_a = v,
        GamepadButton::East => state.button_b = v,
        GamepadButton::West => state.button_x = v,
        GamepadButton::North => state.button_y = v,
        GamepadButton::LeftShoulder => state.left_shoulder = v,
        GamepadButton::RightShoulder => state.right_shoulder = v,
        GamepadButton::LeftTrigger => state.left_trigger = v,
        GamepadButton::RightTrigger => state.right_trigger = v,
        GamepadButton::LeftStick => state.left_stick_button = Some(v),
        GamepadButton::RightStick => state.right_stick_button = Some(v),
        GamepadButton::Select => state.button_options = Some(v),
        GamepadButton::Start => state.button_menu = v,
        GamepadButton::Mode => state.button_home = Some(v),
        GamepadButton::DPadUp => state.dpad.1 = (state.dpad.1 + v).clamp(-1.0, 1.0),
        GamepadButton::DPadDown => state.dpad.1 = (state.dpad.1 - v).clamp(-1.0, 1.0),
        GamepadButton::DPadLeft => state.dpad.0 = (state.dpad.0 - v).clamp(-1.0, 1.0),
        GamepadButton::DPadRight => state.dpad.0 = (state.dpad.0 + v).clamp(-1.0, 1.0),
        // The W3C standard layout has no slot for a native joystick code.
        GamepadButton::Raw(_) => {}
    }
}

/// Sets `axis` on `state` (Y axes are up-positive in Regia).
fn set_axis(state: &mut ExtendedGamepadState, axis: GamepadAxis, v: f32) {
    match axis {
        GamepadAxis::LeftStickX => state.left_stick.0 = v,
        GamepadAxis::LeftStickY => state.left_stick.1 = v,
        GamepadAxis::RightStickX => state.right_stick.0 = v,
        GamepadAxis::RightStickY => state.right_stick.1 = v,
        GamepadAxis::LeftTrigger => state.left_trigger = v.max(0.0),
        GamepadAxis::RightTrigger => state.right_trigger = v.max(0.0),
        GamepadAxis::DPadX => state.dpad.0 = v,
        GamepadAxis::DPadY => state.dpad.1 = v,
        GamepadAxis::Raw(_) => {}
    }
}

/// The W3C standard layout's button order (`buttons[0..17]`).
pub const STANDARD_BUTTONS: [GamepadButton; 17] = [
    GamepadButton::South,
    GamepadButton::East,
    GamepadButton::West,
    GamepadButton::North,
    GamepadButton::LeftShoulder,
    GamepadButton::RightShoulder,
    GamepadButton::LeftTrigger,
    GamepadButton::RightTrigger,
    GamepadButton::Select,
    GamepadButton::Start,
    GamepadButton::LeftStick,
    GamepadButton::RightStick,
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
    GamepadButton::Mode,
];

/// A standard-layout gamepad's state: buttons by [`STANDARD_BUTTONS`], axes 0–3 the sticks with
/// Y flipped to up-positive. Missing entries read 0; non-finite values read 0.
#[must_use]
pub fn standard_layout(pad: &RawWebGamepad) -> ExtendedGamepadState {
    let mut state = ExtendedGamepadState::default();
    for (index, button) in STANDARD_BUTTONS.iter().enumerate() {
        set_button(&mut state, *button, value(&pad.buttons, index).clamp(0.0, 1.0));
    }
    state.left_stick = (value(&pad.axes, 0), -value(&pad.axes, 1));
    state.right_stick = (value(&pad.axes, 2), -value(&pad.axes, 3));
    state
}

/// One remap target: a standard button or a standard axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum RemapSlot {
    /// A standard-layout button.
    Button(GamepadButton),
    /// A standard-layout axis.
    Axis(GamepadAxis),
}

/// A player's mapping of an unknown-layout gamepad onto the standard layout.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WebGamepadRemap {
    /// Raw button index → standard button.
    pub buttons: BTreeMap<usize, GamepadButton>,
    /// Raw axis index → standard axis and whether to invert it (Gamepad API Y is down-positive).
    pub axes: BTreeMap<usize, (GamepadAxis, bool)>,
    /// Raw `(axis index, invert)` → standard button (an axis moving positive when `invert` is
    /// false, or negative when `invert` is true, drives the button, e.g. a trigger reported as an
    /// axis or a stick direction).
    pub axis_buttons: BTreeMap<(usize, bool), GamepadButton>,
    /// Raw button index → standard axis (button value in `0..=1` drives the axis).
    pub button_axes: BTreeMap<usize, GamepadAxis>,
}

impl WebGamepadRemap {
    /// The remapped state of `pad`.
    #[must_use]
    pub fn apply(&self, pad: &RawWebGamepad) -> ExtendedGamepadState {
        let mut state = ExtendedGamepadState::default();
        for (&index, &button) in &self.buttons {
            set_button(&mut state, button, value(&pad.buttons, index).clamp(0.0, 1.0));
        }
        for (&(index, invert), &button) in &self.axis_buttons {
            let raw = value(&pad.axes, index).clamp(-1.0, 1.0);
            let v = if invert { -raw } else { raw }.clamp(0.0, 1.0);
            set_button(&mut state, button, v);
        }
        for (&index, &(axis, invert)) in &self.axes {
            let v = value(&pad.axes, index).clamp(-1.0, 1.0);
            set_axis(&mut state, axis, if invert { -v } else { v });
        }
        for (&index, &axis) in &self.button_axes {
            let v = value(&pad.buttons, index).clamp(0.0, 1.0);
            set_axis(&mut state, axis, v);
        }
        state
    }

    /// True when nothing is mapped yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buttons.is_empty()
            && self.axes.is_empty()
            && self.axis_buttons.is_empty()
            && self.button_axes.is_empty()
    }
}

/// Captures one remap slot from the next deliberate input on a pad: a button rising past 0.5
/// from its resting value, or an axis moving more than 0.6 from rest (inverted when the player
/// pushed it negative for a positive slot).
#[derive(Debug, Clone, PartialEq)]
pub struct RemapCapture {
    /// The pad's `Gamepad.id`.
    pub pad_id: String,
    /// The slot being assigned.
    pub slot: RemapSlot,
    rest: Option<(Vec<f32>, Vec<f32>)>,
}

/// A raw input the capture assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemapAssignment {
    /// Raw button index.
    Button(usize),
    /// Raw axis index and inversion.
    Axis(usize, bool),
}

impl RemapCapture {
    /// Starts capturing `slot` for the pad `pad_id`; the next frame's values are its rest.
    #[must_use]
    pub fn new(pad_id: impl Into<String>, slot: RemapSlot) -> Self {
        Self {
            pad_id: pad_id.into(),
            slot,
            rest: None,
        }
    }

    /// Feeds one frame of the pad; returns the assignment once the player acts.
    pub fn feed(&mut self, pad: &RawWebGamepad) -> Option<RemapAssignment> {
        let Some((rest_buttons, rest_axes)) = self.rest.as_ref() else {
            self.rest = Some((pad.buttons.clone(), pad.axes.clone()));
            return None;
        };
        for index in 0..pad.buttons.len() {
            if value(&pad.buttons, index) > 0.5 && value(rest_buttons, index) <= 0.5 {
                return Some(RemapAssignment::Button(index));
            }
        }
        for index in 0..pad.axes.len() {
            let moved = value(&pad.axes, index) - value(rest_axes, index);
            if moved.abs() > 0.6 {
                return Some(RemapAssignment::Axis(index, moved < 0.0));
            }
        }
        None
    }
}

/// First device id the browser backend gives out (shared numbering with other snapshot backends;
/// ids are never reused within a page).
pub const FIRST_WEB_GAMEPAD_ID: u64 = 1;

/// Browser gamepads: layout mapping, remaps, the remap capture and the snapshot tracker.
#[derive(Debug, Clone, Default)]
pub struct WebGamepads {
    tracker: GamepadSnapshotTracker,
    remaps: BTreeMap<String, WebGamepadRemap>,
    unknown: BTreeSet<String>,
    capture: Option<RemapCapture>,
    last_assignment: Option<(String, RemapSlot, RemapAssignment)>,
}

/// Stable key of a browser pad while connected: its slot index and a hash of its id, so a
/// different device reusing the index is a new pad.
fn pad_key(pad: &RawWebGamepad) -> u64 {
    // FNV-1a over the id bytes.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in pad.id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (u64::from(pad.index) << 48) ^ (hash & 0x0000_ffff_ffff_ffff)
}

impl WebGamepads {
    /// Installs a remap for pads with `id` (replacing any earlier one).
    pub fn set_remap(&mut self, id: impl Into<String>, remap: WebGamepadRemap) {
        self.remaps.insert(id.into(), remap);
    }

    /// The remap for `id`, if any.
    #[must_use]
    pub fn remap(&self, id: &str) -> Option<&WebGamepadRemap> {
        self.remaps.get(id)
    }

    /// Starts capturing `slot` for pad `id` (the remap UI's "press the button for …").
    pub fn start_remap(&mut self, id: impl Into<String>, slot: RemapSlot) {
        self.capture = Some(RemapCapture::new(id, slot));
    }

    /// The slot being captured, if any.
    #[must_use]
    pub fn remap_in_progress(&self) -> Option<(&str, RemapSlot)> {
        self.capture.as_ref().map(|c| (c.pad_id.as_str(), c.slot))
    }

    /// Cancels a running capture.
    pub fn cancel_remap(&mut self) {
        self.capture = None;
    }

    /// The last assignment a capture made.
    #[must_use]
    pub fn last_assignment(&self) -> Option<&(String, RemapSlot, RemapAssignment)> {
        self.last_assignment.as_ref()
    }

    /// Connected pads with an unknown layout and no usable remap, by id (show the remap UI).
    #[must_use]
    pub fn unknown_layouts(&self) -> Vec<String> {
        self.unknown.iter().cloned().collect()
    }

    /// Device ids live after the last update.
    #[must_use]
    pub fn connected(&self) -> usize {
        self.tracker.connected()
    }

    /// The device id of `pad` while connected.
    #[must_use]
    pub fn device_id(&self, pad: &RawWebGamepad) -> Option<u64> {
        self.tracker.device_id(pad_key(pad))
    }

    /// Folds one poll of `navigator.getGamepads()` in. `active` is false while the canvas is
    /// unfocused or the page hidden: pads stay connected (same ids) but report neutral values,
    /// so nothing stays held. Disconnected entries and absent slots disconnect.
    pub fn update(&mut self, pads: &[RawWebGamepad], active: bool) -> SnapshotMessages {
        let _span = tracing::trace_span!("web_gamepads_update", pads = pads.len()).entered();
        if let Some(capture) = self.capture.as_mut()
            && active
            && let Some(pad) = pads.iter().find(|p| p.connected && p.id == capture.pad_id)
            && let Some(assignment) = capture.feed(pad)
        {
            let remap = self.remaps.entry(capture.pad_id.clone()).or_default();
            match (capture.slot, assignment) {
                (RemapSlot::Button(button), RemapAssignment::Button(index)) => {
                    remap.buttons.retain(|_, b| *b != button);
                    remap.axis_buttons.retain(|_, b| *b != button);
                    remap.button_axes.remove(&index);
                    remap.buttons.insert(index, button);
                }
                (RemapSlot::Axis(axis), RemapAssignment::Axis(index, invert)) => {
                    remap.axes.retain(|_, (a, _)| *a != axis);
                    remap.button_axes.retain(|_, a| *a != axis);
                    remap.axis_buttons.retain(|&(i, _), _| i != index);
                    remap.axes.insert(index, (axis, invert));
                }
                // An axis moved for a button slot: that axis index and direction drive the button.
                (RemapSlot::Button(button), RemapAssignment::Axis(index, invert)) => {
                    remap.buttons.retain(|_, b| *b != button);
                    remap.axis_buttons.retain(|_, b| *b != button);
                    remap.axes.remove(&index);
                    remap.axis_buttons.insert((index, invert), button);
                }
                // A button pressed for an axis slot: that button index drives the axis.
                (RemapSlot::Axis(axis), RemapAssignment::Button(index)) => {
                    remap.axes.retain(|_, (a, _)| *a != axis);
                    remap.button_axes.retain(|_, a| *a != axis);
                    remap.buttons.remove(&index);
                    remap.button_axes.insert(index, axis);
                }
            }
            self.last_assignment = Some((capture.pad_id.clone(), capture.slot, assignment));
            self.capture = None;
        }
        self.unknown.clear();
        let mut snapshots = Vec::with_capacity(pads.len());
        for pad in pads.iter().filter(|p| p.connected) {
            let extended = if pad.is_standard() {
                Some(standard_layout(pad))
            } else {
                match self.remaps.get(&pad.id).filter(|r| !r.is_empty()) {
                    Some(remap) => Some(remap.apply(pad)),
                    None => {
                        self.unknown.insert(pad.id.clone());
                        // Connected, but no input until the player maps it.
                        None
                    }
                }
            };
            let extended = if active {
                extended
            } else {
                extended.map(|s| ExtendedGamepadState {
                    left_stick_button: s.left_stick_button.map(|_| 0.0),
                    right_stick_button: s.right_stick_button.map(|_| 0.0),
                    button_options: s.button_options.map(|_| 0.0),
                    button_home: s.button_home.map(|_| 0.0),
                    ..ExtendedGamepadState::default()
                })
            };
            snapshots.push(GamepadSnapshot {
                key: pad_key(pad),
                name: pad.id.clone(),
                extended,
            });
        }
        self.tracker.update(&snapshots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_loss_pauses_releases_and_never_reacquires_by_itself() {
        let mut guard = WebInputGuard::default();
        guard.signal(WebSignal::CanvasFocus);
        assert_eq!(
            guard.request_pointer_lock(WebActivation::Synthetic),
            Err(PointerLockRefusal::Synthetic)
        );
        assert_eq!(guard.request_pointer_lock(WebActivation::Trusted), Ok(()));
        assert!(!guard.accepts_relative_motion(), "requested is not locked");
        guard.signal(WebSignal::PointerLockAcquired);
        assert!(guard.accepts_relative_motion());
        let out = guard.signal(WebSignal::PointerLockLost);
        assert_eq!(
            out,
            GuardOutcome {
                release_held: true,
                show_pause: true
            }
        );
        assert!(guard.take_release());
        assert!(!guard.take_release(), "taken once");
        assert_eq!(guard.pointer_lock(), PointerLockState::Paused);
        assert!(!guard.accepts_relative_motion());
        // A click on the canvas does not reacquire: only the pause UI's resume does.
        assert_eq!(
            guard.request_pointer_lock(WebActivation::Trusted),
            Err(PointerLockRefusal::PausedNeedsResume)
        );
        assert_eq!(
            guard.resume_from_pause(WebActivation::Synthetic),
            Err(PointerLockRefusal::Synthetic)
        );
        assert_eq!(guard.resume_from_pause(WebActivation::Trusted), Ok(()));
        assert!(!guard.pause_ui());
        guard.signal(WebSignal::PointerLockError);
        assert_eq!(guard.pointer_lock(), PointerLockState::Unlocked);
        let status = guard.status(Vec::new());
        assert_eq!(
            (status.synthetic_refusals, status.lock_errors, status.releases),
            (2, 1, 1)
        );
    }

    #[test]
    fn blur_and_hidden_release_once_and_are_idempotent() {
        let mut guard = WebInputGuard::default();
        assert!(!guard.signal(WebSignal::CanvasBlur).release_held, "never focused");
        guard.signal(WebSignal::CanvasFocus);
        assert!(guard.input_active());
        assert!(guard.signal(WebSignal::CanvasBlur).release_held);
        assert!(!guard.signal(WebSignal::CanvasBlur).release_held);
        guard.signal(WebSignal::CanvasFocus);
        assert_eq!(guard.request_pointer_lock(WebActivation::Trusted), Ok(()));
        guard.signal(WebSignal::PointerLockAcquired);
        let out = guard.signal(WebSignal::PageHidden);
        assert!(out.release_held && out.show_pause);
        assert!(!guard.signal(WebSignal::PageHidden).release_held);
        assert_eq!(
            guard.resume_from_pause(WebActivation::Trusted),
            Err(PointerLockRefusal::Hidden)
        );
        guard.signal(WebSignal::PageVisible);
        assert_eq!(
            guard.pointer_lock(),
            PointerLockState::Paused,
            "visible again stays paused"
        );
        assert_eq!(guard.status(Vec::new()).releases, 2);
    }

    #[test]
    fn reserved_shortcuts_and_ime_stay_out_of_the_game() {
        let none = KeyModifiers::default();
        let ctrl = KeyModifiers { ctrl: true, ..none };
        let cmd_shift = KeyModifiers {
            meta: true,
            shift: true,
            ..none
        };
        let alt = KeyModifiers { alt: true, ..none };
        assert_eq!(route_key("KeyW", "w", false, none), KeyRoute::Game);
        assert_eq!(route_key("Space", " ", false, none), KeyRoute::Game);
        assert_eq!(route_key("ControlLeft", "Control", false, ctrl), KeyRoute::Game);
        assert_eq!(
            route_key("KeyC", "c", false, ctrl),
            KeyRoute::Game,
            "crouch+C stays a game key"
        );
        assert_eq!(route_key("KeyW", "w", false, ctrl), KeyRoute::Reserved);
        assert_eq!(route_key("Digit3", "3", false, ctrl), KeyRoute::Reserved);
        assert_eq!(route_key("Digit0", "0", false, ctrl), KeyRoute::Game);
        assert_eq!(route_key("KeyI", "I", false, cmd_shift), KeyRoute::Reserved);
        assert_eq!(route_key("F5", "F5", false, none), KeyRoute::Reserved);
        assert_eq!(
            route_key("ArrowLeft", "ArrowLeft", false, alt),
            KeyRoute::Reserved
        );
        assert_eq!(route_key("ArrowLeft", "ArrowLeft", false, none), KeyRoute::Game);
        assert_eq!(
            route_key("KeyA", "Process", false, none),
            KeyRoute::ImeComposition
        );
        assert_eq!(route_key("KeyK", "k", true, none), KeyRoute::ImeComposition);
    }

    #[test]
    fn scroll_suppression_is_canvas_local() {
        assert!(scroll_suppressed(true, true, PageGesture::Wheel));
        assert!(scroll_suppressed(true, true, PageGesture::TouchMove));
        assert!(scroll_suppressed(true, true, PageGesture::Key(KeyRoute::Game)));
        assert!(
            !scroll_suppressed(false, true, PageGesture::Wheel),
            "page wheel scrolls"
        );
        assert!(
            !scroll_suppressed(true, false, PageGesture::Wheel),
            "uncaptured canvas wheel scrolls"
        );
        assert!(!scroll_suppressed(
            true,
            true,
            PageGesture::Key(KeyRoute::Reserved)
        ));
        assert!(!scroll_suppressed(
            true,
            true,
            PageGesture::Key(KeyRoute::ImeComposition)
        ));
    }

    #[test]
    fn canvas_metrics_convert_with_dpr_and_safe_area() {
        let m = CanvasMetrics {
            css_left: 10.0,
            css_top: 20.0,
            css_width: 400.0,
            css_height: 300.0,
            device_pixel_ratio: 2.0,
            safe_area: SafeArea {
                top: 5.0,
                right: 0.0,
                bottom: 10.0,
                left: 15.0,
            },
        };
        assert_eq!(m.physical_size(), (800, 600));
        assert_eq!(m.client_to_physical(110.0, 70.0), (200.0, 100.0));
        assert!(m.contains_client(10.0, 20.0));
        assert!(!m.contains_client(410.0, 20.0));
        assert_eq!(m.safe_rect_physical(), (30.0, 10.0, 770.0, 570.0));
        let bad = CanvasMetrics {
            device_pixel_ratio: f64::NAN,
            ..m
        };
        assert_eq!(bad.dpr(), 1.0);
        assert_eq!(bad.physical_size(), (400, 300));
    }

    fn standard_pad(index: u32, buttons: &[(usize, f32)], axes: [f32; 4]) -> RawWebGamepad {
        let mut b = vec![0.0; 17];
        for &(i, v) in buttons {
            b[i] = v;
        }
        RawWebGamepad {
            index,
            id: "Standard Pad (Vendor: 045e Product: 0b13)".into(),
            mapping: "standard".into(),
            connected: true,
            buttons: b,
            axes: axes.to_vec(),
        }
    }

    #[test]
    fn standard_layout_maps_buttons_and_flips_y() {
        let pad = standard_pad(
            0,
            &[(0, 1.0), (7, 0.75), (12, 1.0), (15, 1.0), (16, 1.0)],
            [0.5, 0.25, -1.0, -0.5],
        );
        let s = standard_layout(&pad);
        assert_eq!(s.button_a, 1.0);
        assert_eq!(s.right_trigger, 0.75);
        assert_eq!(s.dpad, (1.0, 1.0), "up and right");
        assert_eq!(s.button_home, Some(1.0));
        assert_eq!(
            s.left_stick,
            (0.5, -0.25),
            "Gamepad API Y down-positive → up-positive"
        );
        assert_eq!(s.right_stick, (-1.0, 0.5));
        let short = RawWebGamepad {
            buttons: vec![f32::NAN],
            axes: vec![],
            ..pad
        };
        assert_eq!(standard_layout(&short).button_a, 0.0, "non-finite reads 0");
    }

    #[test]
    fn cross_type_remap_applies_axis_to_button_and_button_to_axis() {
        let mut remap = WebGamepadRemap::default();
        assert!(remap.is_empty());
        // Positive and negative directions of the same axis drive two different D-pad buttons.
        remap.axis_buttons.insert((2, false), GamepadButton::DPadRight);
        remap.axis_buttons.insert((2, true), GamepadButton::DPadLeft);
        remap.button_axes.insert(4, GamepadAxis::RightTrigger);
        assert!(!remap.is_empty());

        let pad_right = RawWebGamepad {
            index: 0,
            id: "odd".into(),
            mapping: String::new(),
            connected: true,
            buttons: vec![0.0, 0.0, 0.0, 0.0, 0.75],
            axes: vec![0.0, 0.0, 0.9],
        };
        let state = remap.apply(&pad_right);
        assert_eq!(state.dpad.0, 0.9);
        assert_eq!(state.right_trigger, 0.75);

        let pad_left = RawWebGamepad {
            buttons: vec![0.0; 5],
            axes: vec![0.0, 0.0, -0.8],
            ..pad_right
        };
        let state = remap.apply(&pad_left);
        assert_eq!(state.dpad.0, -0.8);
        assert_eq!(state.right_trigger, 0.0);
    }
}
