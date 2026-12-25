// SPDX-License-Identifier: MPL-2.0
//! Raw device state (`docs/specs/11-platform-and-input.md` § 6): the [`Keyboard`] and [`Mouse`]
//! resources, the `PreUpdate` systems that fill them from the platform's input messages, the
//! [`Devices`] read-only view the action layer evaluates bindings against, and the
//! [`LastUsedDevice`] tracker for button-prompt UIs.
//!
//! Touch ([`crate::Touches`]) and gamepads ([`crate::Gamepads`]) live in their own modules.
//!
//! Per-frame data — `just_pressed`, `just_released`, [`Mouse::delta`] and [`Mouse::wheel`] — is
//! cleared at the start of each device update, so right after [`update_keyboard`] /
//! [`update_mouse`] it describes exactly the messages that arrived since the last frame. The
//! mouse delta is additionally cleared once the actions have been evaluated (see
//! [`crate::clear_mouse_delta`]).

use std::borrow::Borrow;
use std::collections::HashSet;
use std::fmt;

use regia_app::prelude::bevy_ecs::message::MessageId;
use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_platform::{
    ButtonState, CursorMoved, KeySynthetic, KeyboardInput, MouseButton, MouseButtonInput, MouseMotion,
    MouseWheel,
};

/// A physical key name as reported by the platform layer, e.g. `"KeyW"`: the position of the key,
/// independent of the keyboard layout.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct KeyCode(String);

impl KeyCode {
    /// Creates a key code from its platform name, e.g. `"KeyW"`.
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// The platform name of this key.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for KeyCode {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for KeyCode {
    fn from(name: String) -> Self {
        Self(name)
    }
}

fn sorted_key_names(keys: &HashSet<KeyCode>) -> Vec<String> {
    let mut names: Vec<String> = keys.iter().map(|key| key.as_str().to_owned()).collect();
    names.sort();
    names
}

impl fmt::Display for KeyCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Borrow<str> for KeyCode {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Keyboard state: which physical keys are held, and which went down or up this frame.
///
/// Updated every frame in `PreUpdate` from `regia_platform::KeyboardInput` messages
/// (see [`update_keyboard`]). Key state uses `physical_key` only; `logical_key` is not stored
/// per press, it only corrects the layout lookups. Auto-repeat events never re-trigger
/// [`Keyboard::just_pressed`].
///
/// The keyboard also answers layout questions for prompts and the rebinding UI
/// ([`Keyboard::physical_keys`], [`Keyboard::label_of`], [`Keyboard::layout_generation`];
/// ADR-14602) from the active OS keymap, keys learned from presses, or a preset.
///
/// A key the platform marks synthetic ([`regia_platform::KeySynthetic`], ADR-14498) was already
/// down when it was reported (held across a focus gain). It is not a press. [`Keyboard::held_before_focus`]
/// stays true until a real press or a release, and a focus loss forgets it without a release edge.
#[derive(Resource, Debug, Clone, Default)]
pub struct Keyboard {
    pub(crate) held: HashSet<KeyCode>,
    pub(crate) just_pressed: HashSet<KeyCode>,
    pub(crate) just_released: HashSet<KeyCode>,
    /// Keys reported down without a press in this app. Not held and not just-pressed.
    pub(crate) held_before_focus: HashSet<KeyCode>,
    /// [`KeySynthetic`] message ids collected for this frame. Empty when no system filled them,
    /// and then every event is a real press or release.
    pub(crate) synthetic: Vec<MessageId<KeyboardInput>>,
    pub(crate) layout: crate::os_keymap::LayoutState,
}

impl Keyboard {
    /// True while `key` (a physical name such as `"KeyW"`) is held down.
    pub fn pressed(&self, key: &str) -> bool {
        self.held.contains(key)
    }

    /// True on the frame `key` went down (auto-repeat excluded).
    pub fn just_pressed(&self, key: &str) -> bool {
        self.just_pressed.contains(key)
    }

    /// True on the frame `key` came back up.
    pub fn just_released(&self, key: &str) -> bool {
        self.just_released.contains(key)
    }

    /// Physical names that went down this frame, sorted so two runs of the same batch agree.
    /// Allocates the name list; a route trace calls it only while recording.
    pub fn just_pressed_names(&self) -> Vec<String> {
        sorted_key_names(&self.just_pressed)
    }

    /// Physical names that came up this frame, sorted. Allocates; see [`Self::just_pressed_names`].
    pub fn just_released_names(&self) -> Vec<String> {
        sorted_key_names(&self.just_released)
    }

    /// True when `key` was already down when the platform reported it (ADR-14498).
    ///
    /// A synthetic press of a key this app is not holding records the key here and does not
    /// press it. A later real press clears the flag and is an ordinary press. A release of a
    /// key that was never pressed here clears the flag and is not a release edge.
    pub fn held_before_focus(&self, key: &str) -> bool {
        self.held_before_focus.contains(key)
    }

    /// Physical key names that are held, just pressed, just released, or held since before focus.
    ///
    /// Sorted and de-duplicated, so a caller can report a stable list.
    #[must_use]
    pub fn reported_keys(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .held
            .iter()
            .chain(self.just_pressed.iter())
            .chain(self.just_released.iter())
            .chain(self.held_before_focus.iter())
            .map(|key| key.as_str().to_string())
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// True on a frame where any physical key went down (auto-repeat excluded).
    ///
    /// The live-dials panel uses this to switch its glyph device to the keyboard without
    /// listing every key the game might bind.
    pub fn any_just_pressed(&self) -> bool {
        !self.just_pressed.is_empty()
    }

    /// Releases every held key (they read just-released this frame): a browser lock loss or
    /// hidden page swallowed their up events (ADR-11330). Also forgets keys held since before
    /// focus; those were never pressed here, so they get no release edge.
    pub(crate) fn release_all(&mut self) {
        let held: Vec<KeyCode> = self.held.drain().collect();
        self.just_released.extend(held);
        self.held_before_focus.clear();
    }
}

/// What this frame's `WindowFocused` messages say. Reads every message (no short circuit), so
/// none is left unread for the next frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FocusChange {
    /// Some message reported a focus loss: inputs held from earlier frames lost their up events.
    pub(crate) lost: bool,
    /// The app ends the batch with no focused window (no window's last message says focused), so
    /// inputs pressed in this batch (before the loss; an unfocused app gets no input) lose their
    /// up events too. Focus moving between two of the app's windows is not a loss, in either
    /// message order.
    pub(crate) ends_unfocused: bool,
}

/// Reads this frame's focus messages (see [`FocusChange`]).
pub(crate) fn focus_change(focus: &mut MessageReader<regia_platform::WindowFocused>) -> FocusChange {
    let mut change = FocusChange::default();
    // The last state per window this batch (a handful of windows at most).
    let mut last: Vec<(Entity, bool)> = Vec::new();
    for message in focus.read() {
        change.lost |= !message.focused;
        match last.iter_mut().find(|(window, _)| *window == message.window) {
            Some(entry) => entry.1 = message.focused,
            None => last.push((message.window, message.focused)),
        }
    }
    change.ends_unfocused = change.lost && !last.iter().any(|(_, focused)| *focused);
    change
}

/// `PreUpdate` (set [`crate::InputSet::Devices`]): drains `regia_platform::KeyboardInput`
/// messages into the [`Keyboard`] resource.
///
/// A press marks the key held and just-pressed; auto-repeat presses keep it held without
/// re-triggering just-pressed; a release unmarks it and marks it just-released. Per-frame sets are
/// cleared at the start of the system, so after it runs they hold exactly this frame's events.
///
/// An unmodified, non-repeat press whose text disagrees with [`Keyboard::label_of`] for its key
/// corrects the layout lookups and moves [`Keyboard::layout_generation`] (ADR-14602). A synthetic
/// event and a repeat or release of a key held since before focus do not learn a layout: they
/// are not a press the user made here (ADR-14498).
///
/// `mark_synthetic_keys` must run first in the same frame. Without it, the synthetic id list is
/// empty and every event is real.
#[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
pub fn update_keyboard(
    mut keyboard: ResMut<Keyboard>,
    mut inputs: MessageReader<KeyboardInput>,
    mut focus: MessageReader<regia_platform::WindowFocused>,
    mut last_used: ResMut<LastUsedDevice>,
) {
    keyboard.just_pressed.clear();
    keyboard.just_released.clear();
    let synthetic = std::mem::take(&mut keyboard.synthetic);
    // Focus loss swallows the key-up events: release everything so no key stays stuck.
    // A key that was only held since before focus was never pressed here, so it is forgotten
    // with no release edge.
    let focus = focus_change(&mut focus);
    if focus.lost {
        let held: Vec<KeyCode> = keyboard.held.drain().collect();
        keyboard.just_released.extend(held);
        keyboard.held_before_focus.clear();
    }
    for (input, id) in inputs.read_with_id() {
        let key = KeyCode::new(input.physical_key.as_str());
        if synthetic.contains(&id) {
            match input.state {
                ButtonState::Pressed => {
                    if !keyboard.held.contains(&key) {
                        keyboard.held_before_focus.insert(key);
                    }
                }
                ButtonState::Released => {
                    keyboard.held_before_focus.remove(&key);
                    if keyboard.held.remove(&key) {
                        keyboard.just_released.insert(key);
                    }
                }
            }
            continue;
        }
        if keyboard.held_before_focus.contains(&key) {
            match input.state {
                ButtonState::Pressed if input.repeat => continue,
                ButtonState::Pressed => {
                    keyboard.held_before_focus.remove(&key);
                }
                ButtonState::Released => {
                    keyboard.held_before_focus.remove(&key);
                    continue;
                }
            }
        }
        last_used.keyboard();
        crate::os_keymap::learn_from(&mut keyboard, input);
        match input.state {
            ButtonState::Pressed if input.repeat => {
                keyboard.held.insert(key);
            }
            ButtonState::Pressed => {
                if keyboard.held.insert(key.clone()) {
                    keyboard.just_pressed.insert(key);
                }
            }
            ButtonState::Released => {
                if keyboard.held.remove(&key) {
                    keyboard.just_released.insert(key);
                }
            }
        }
    }
    // The batch ends unfocused: a key pressed in it (before the loss) never gets its release,
    // which goes to the newly focused app. Release it now; its press edge stays (it happened).
    if focus.ends_unfocused {
        let held: Vec<KeyCode> = keyboard.held.drain().collect();
        keyboard.just_released.extend(held);
        keyboard.held_before_focus.clear();
    }
}

/// `PreUpdate`, immediately before [`update_keyboard`]: copies this frame's [`KeySynthetic`]
/// ids onto [`Keyboard`] so the update can tell a synthetic event from a real one.
///
/// [`crate::InputPlugin`] registers the message and chains this system first. [`update_keyboard`]
/// alone, with an empty id list, treats every event as real.
pub(crate) fn mark_synthetic_keys(mut keyboard: ResMut<Keyboard>, mut marks: MessageReader<KeySynthetic>) {
    keyboard.synthetic.clear();
    keyboard.synthetic.extend(marks.read().map(|mark| mark.input));
}

/// Mouse state: buttons, cursor position, motion accumulated this frame and wheel motion.
///
/// Updated every frame in `PreUpdate` from the `regia_platform` mouse messages (see
/// [`update_mouse`]).
#[derive(Resource, Debug, Clone, Default)]
pub struct Mouse {
    pub(crate) held: HashSet<MouseButton>,
    pub(crate) just_pressed: HashSet<MouseButton>,
    pub(crate) just_released: HashSet<MouseButton>,
    pub(crate) position: Vec2,
    pub(crate) delta: Vec2,
    pub(crate) wheel: Vec2,
    /// The wheel motion [`crate::InputSource::MouseWheelAxis`] bindings read: this frame's
    /// [`Mouse::wheel`], staged across the frame's fixed steps like [`Mouse::delta`].
    pub(crate) wheel_step: Vec2,
    /// Whole wheel notches and the button pulses made from them.
    pub(crate) notches: WheelNotches,
}

/// How many physical pixels one wheel "line" is when normalising pixel-unit (touchpad) wheel
/// events. A pragmatic default in the same ballpark as desktop browsers (Chromium uses 40 px per
/// line); project-level tuning can rescale the resulting action values.
pub const PIXELS_PER_WHEEL_LINE: f32 = 40.0;

/// One axis of the mouse wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum WheelAxis {
    /// Horizontal scrolling (a tilt wheel or a touchpad's sideways swipe).
    X,
    /// Vertical scrolling (the ordinary wheel).
    Y,
}

impl WheelAxis {
    /// Row of this axis in the per-axis notch tables.
    const fn index(self) -> usize {
        match self {
            Self::X => 0,
            Self::Y => 1,
        }
    }
}

/// Which way a wheel notch turned, as the sign of the platform's wheel value. On [`WheelAxis::Y`],
/// `Positive` is a turn away from the user (wheel up) and `Negative` a turn toward the user (wheel
/// down). On [`WheelAxis::X`] the sign is the platform's horizontal value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum WheelDirection {
    /// A positive wheel value (wheel up on the vertical axis).
    Positive,
    /// A negative wheel value (wheel down on the vertical axis).
    Negative,
}

impl WheelDirection {
    /// Column of this direction in the per-direction notch tables.
    const fn index(self) -> usize {
        match self {
            Self::Positive => 0,
            Self::Negative => 1,
        }
    }
}

/// The most notches one direction queues. A flung wheel does not keep an action pulsing after it stops.
pub const MAX_PENDING_WHEEL_NOTCHES: u32 = 32;

/// A carried fraction this close to a whole notch counts as that notch, so fractional line deltas
/// that sum to just under 1 still make a notch.
const NOTCH_SNAP: f32 = 1.0e-4;

/// Whole wheel notches and the one-step button pulses made from them (ADR-16514).
///
/// [`update_mouse`] adds each frame's wheel motion: whole lines become notches, and the fraction
/// is carried to the next event (dropped when the wheel turns the other way). Every fixed step
/// [`WheelNotches::step`] turns one queued notch per direction into a pulse that lasts that step,
/// and puts a released step between two pulses of the same direction, so `n` notches are `n`
/// presses of a bound button action, each seen by the simulation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct WheelNotches {
    /// The fraction of a notch carried to the next event, per axis.
    carry: [f32; 2],
    /// Whole notches that arrived this frame, per axis and direction.
    frame: [[u32; 2]; 2],
    /// Notches still waiting for their pulse, per axis and direction.
    pending: [[u32; 2]; 2],
    /// The pulse of the current fixed step, per axis and direction.
    pulse: [[bool; 2]; 2],
}

impl WheelNotches {
    /// Adds one wheel event, in lines.
    fn add(&mut self, lines: Vec2) {
        for (axis, amount) in [lines.x, lines.y].into_iter().enumerate() {
            if !amount.is_finite() || amount == 0.0 {
                continue;
            }
            let carry = &mut self.carry[axis];
            if *carry != 0.0 && carry.signum() != amount.signum() {
                *carry = 0.0;
            }
            *carry += amount;
            let snapped = if (*carry - carry.round()).abs() < NOTCH_SNAP {
                carry.round()
            } else {
                *carry
            };
            let whole = snapped.trunc();
            *carry = snapped - whole;
            if whole == 0.0 {
                continue;
            }
            let direction = usize::from(whole < 0.0);
            let count = whole.abs().min(MAX_PENDING_WHEEL_NOTCHES as f32) as u32;
            let frame = &mut self.frame[axis][direction];
            *frame = frame.saturating_add(count);
            let pending = &mut self.pending[axis][direction];
            *pending = pending.saturating_add(count).min(MAX_PENDING_WHEEL_NOTCHES);
        }
    }

    /// Advances one fixed step. A direction that pulsed last step releases. Otherwise it pulses
    /// when a notch is queued.
    pub(crate) fn step(&mut self) {
        for (pulse, pending) in self
            .pulse
            .iter_mut()
            .flatten()
            .zip(self.pending.iter_mut().flatten())
        {
            if *pulse {
                *pulse = false;
            } else if *pending > 0 {
                *pending -= 1;
                *pulse = true;
            }
        }
    }

    /// Whether [`WheelNotches::step`] would change anything.
    pub(crate) fn active(&self) -> bool {
        self.pulse.iter().flatten().any(|pulse| *pulse) || self.pending.iter().flatten().any(|n| *n > 0)
    }

    /// Drops the notches that arrived this frame (the UI took this frame's wheel).
    pub(crate) fn drop_frame(&mut self) {
        for (pending, frame) in self
            .pending
            .iter_mut()
            .flatten()
            .zip(self.frame.iter_mut().flatten())
        {
            *pending = pending.saturating_sub(*frame);
            *frame = 0;
        }
    }

    /// Forgets queued notches and the carried fraction. A pulse in progress still releases on the
    /// next step.
    fn forget(&mut self) {
        self.carry = [0.0; 2];
        self.pending = [[0; 2]; 2];
    }
}

impl Mouse {
    /// Releases every held button and drops this frame's relative motion (ADR-11330).
    pub(crate) fn release_all(&mut self) {
        let held: Vec<MouseButton> = self.held.drain().collect();
        self.just_released.extend(held);
        self.delta = Vec2::ZERO;
        self.wheel_step = Vec2::ZERO;
        self.notches.forget();
    }

    /// True during a fixed step on which a wheel notch of `axis` turned in `direction` pulses
    /// (ADR-16514). Each whole notch is one step-long pulse, with a released step between two
    /// pulses of the same direction. A [`crate::InputSource::MouseWheel`] binding reads this.
    pub fn wheel_pulse(&self, axis: WheelAxis, direction: WheelDirection) -> bool {
        self.notches.pulse[axis.index()][direction.index()]
    }

    /// Whole wheel notches of `axis` turned in `direction` that arrived this frame. Fractions of a
    /// notch carry over to the next event.
    pub fn wheel_notches(&self, axis: WheelAxis, direction: WheelDirection) -> u32 {
        self.notches.frame[axis.index()][direction.index()]
    }

    /// Wheel notches of `axis` turned in `direction` still waiting for their pulse.
    pub fn pending_wheel_notches(&self, axis: WheelAxis, direction: WheelDirection) -> u32 {
        self.notches.pending[axis.index()][direction.index()]
    }

    /// True while `button` is held down.
    pub fn pressed(&self, button: MouseButton) -> bool {
        self.held.contains(&button)
    }

    /// True on the frame `button` went down.
    pub fn just_pressed(&self, button: MouseButton) -> bool {
        self.just_pressed.contains(&button)
    }

    /// True on the frame `button` came back up.
    pub fn just_released(&self, button: MouseButton) -> bool {
        self.just_released.contains(&button)
    }

    /// The last known cursor position, in the physical pixels the platform reports (window
    /// top-left origin, y down). Converting to logical pixels needs the window scale factor and
    /// arrives with the full M7 system.
    pub fn position(&self) -> Vec2 {
        self.position
    }

    /// Movement accumulated from this frame's `MouseMotion` messages, in device units. Zeroed
    /// after the actions have been evaluated (see [`crate::clear_mouse_delta`]).
    pub fn delta(&self) -> Vec2 {
        self.delta
    }

    /// Wheel motion accumulated this frame, normalised to *lines* (specs 11 § 6): line/notch
    /// events pass through, pixel (touchpad) events are divided by [`PIXELS_PER_WHEEL_LINE`].
    /// The value is zeroed at the start of the next frame.
    pub fn wheel(&self) -> Vec2 {
        self.wheel
    }
}

/// `PreUpdate` (set [`crate::InputSet::Devices`]): drains `regia_platform::MouseButtonInput`,
/// `MouseMotion`, `MouseWheel` and `CursorMoved` messages into the [`Mouse`] resource.
///
/// Delta and wheel accumulate every message of the frame (wheel events normalised to lines,
/// see [`Mouse::wheel`]); the cursor position is the last one reported. Per-frame data is cleared
/// at the start of the system, so after it runs it holds exactly this frame's messages.
#[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
pub fn update_mouse(
    mut mouse: ResMut<Mouse>,
    mut buttons: MessageReader<MouseButtonInput>,
    mut motions: MessageReader<MouseMotion>,
    mut wheels: MessageReader<MouseWheel>,
    mut cursors: MessageReader<CursorMoved>,
    mut focus: MessageReader<regia_platform::WindowFocused>,
    mut last_used: ResMut<LastUsedDevice>,
) {
    mouse.just_pressed.clear();
    mouse.just_released.clear();
    mouse.delta = Vec2::ZERO;
    mouse.wheel = Vec2::ZERO;
    mouse.notches.frame = [[0; 2]; 2];
    // Focus loss swallows the button-up events: release every held button. Queued wheel notches
    // were meant for the window that lost focus, so they do not pulse after it.
    let focus = focus_change(&mut focus);
    if focus.lost {
        let held: Vec<MouseButton> = mouse.held.drain().collect();
        mouse.just_released.extend(held);
        mouse.notches.forget();
    }
    for input in buttons.read() {
        last_used.mouse();
        match input.state {
            ButtonState::Pressed => {
                if mouse.held.insert(input.button) {
                    mouse.just_pressed.insert(input.button);
                }
            }
            ButtonState::Released => {
                if mouse.held.remove(&input.button) {
                    mouse.just_released.insert(input.button);
                }
            }
        }
    }
    // As for keys: a button pressed in a batch that ends unfocused never gets its release.
    if focus.ends_unfocused {
        let held: Vec<MouseButton> = mouse.held.drain().collect();
        mouse.just_released.extend(held);
    }
    for motion in motions.read() {
        if motion.delta != (0.0, 0.0) {
            last_used.mouse();
        }
        mouse.delta += finite_delta(motion.delta);
    }
    for wheel in wheels.read() {
        last_used.mouse();
        let scale = match wheel.unit {
            regia_platform::WheelUnit::Line => 1.0,
            regia_platform::WheelUnit::Pixel => 1.0 / PIXELS_PER_WHEEL_LINE,
        };
        let lines = Vec2::new(wheel.delta.0, wheel.delta.1) * scale;
        mouse.wheel += lines;
        mouse.notches.add(lines);
    }
    mouse.wheel_step = mouse.wheel;
    for cursor in cursors.read() {
        mouse.position = Vec2::new(cursor.position.0 as f32, cursor.position.1 as f32);
    }
}

/// A read-only view over all raw devices, with the acting player's pad restriction applied.
/// [`crate::InputSource::raw`] evaluates against this; constructing one directly is only needed
/// for tests and custom sources.
#[derive(Debug, Clone, Copy)]
pub struct Devices<'a> {
    /// Keyboard state.
    pub keyboard: &'a Keyboard,
    /// Mouse state.
    pub mouse: &'a Mouse,
    /// Gamepad state (all connected pads).
    pub gamepads: &'a crate::gamepad::Gamepads,
    /// When set, gamepad sources only read this pad (per-player device assignment).
    pub pad: Option<u64>,
}

impl Devices<'_> {
    /// All devices, any pad.
    pub fn new<'a>(
        keyboard: &'a Keyboard,
        mouse: &'a Mouse,
        gamepads: &'a crate::gamepad::Gamepads,
    ) -> Devices<'a> {
        Devices {
            keyboard,
            mouse,
            gamepads,
            pad: None,
        }
    }

    /// The largest analog value of `button` across the allowed pads (0 if none pressed). Trigger
    /// buttons are analog, so a half-pull reports its magnitude. A batch that crossed the press
    /// threshold and settled at or under it again (a press and release, or an analog trigger
    /// pulled to 1.0 and eased back to 0.25) keeps the press edge for the rest of the frame,
    /// which counts as full actuation for every evaluation of the frame (see
    /// `InputSource::raw`); the settled value applies from the next frame.
    pub fn max_button_value(&self, button: regia_platform::GamepadButton) -> f32 {
        self.gamepads
            .pads()
            .filter(|(id, _)| self.pad.is_none_or(|pad| *id == pad))
            .map(|(_, pad)| {
                let value = pad.button_value(button);
                if pad.just_pressed(button) && value <= crate::gamepad::BUTTON_THRESHOLD {
                    1.0
                } else {
                    value
                }
            })
            .fold(0.0, f32::max)
    }

    /// Whether `button` crossed the press threshold upwards this frame on any allowed pad.
    pub(crate) fn button_just_pressed(&self, button: regia_platform::GamepadButton) -> bool {
        self.gamepads
            .pads()
            .filter(|(id, _)| self.pad.is_none_or(|pad| *id == pad))
            .any(|(_, pad)| pad.just_pressed(button))
    }

    /// The value of `axis` with the largest magnitude across the allowed pads that report it (0 if
    /// none does), so an idle or phantom pad never masks a live one.
    pub fn axis(&self, axis: regia_platform::GamepadAxis) -> f32 {
        self.gamepads
            .pads()
            .filter(|(id, _)| self.pad.is_none_or(|pad| *id == pad))
            .filter(|(_, pad)| pad.axes.contains_key(&axis))
            .map(|(_, pad)| pad.axis(axis))
            .fold(
                0.0,
                |best: f32, value| {
                    if value.abs() > best.abs() { value } else { best }
                },
            )
    }

    /// The gyro rates `(yaw, pitch)` in rad/s in `space`, from the allowed pad turning fastest (zero
    /// when no allowed pad has reported a gyro sample). `World` reads the yaw about gravity
    /// ([`crate::PadGyro::world_yaw`]) and keeps the local pitch.
    pub fn gyro(&self, space: crate::GyroSpace) -> regia_core::math::Vec2 {
        use regia_core::math::Vec2;
        self.gamepads
            .pads()
            .filter(|(id, _)| self.pad.is_none_or(|pad| *id == pad))
            .filter_map(|(_, pad)| pad.gyro)
            .map(|gyro| match space {
                crate::GyroSpace::Local => Vec2::new(gyro.yaw, gyro.pitch),
                crate::GyroSpace::World => Vec2::new(gyro.world_yaw(), gyro.pitch),
            })
            .fold(Vec2::ZERO, |best, value| {
                if value.length_squared() > best.length_squared() {
                    value
                } else {
                    best
                }
            })
    }
}

/// Which physical device the player used last, for showing the right button prompts
/// (`docs/specs/11` § 7, `LastUsedDevice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource, Default)]
pub struct LastUsedDevice(pub Option<InputDevice>);

/// A device class a player can be using.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDevice {
    /// Physical keyboard.
    Keyboard,
    /// Mouse (any button/motion).
    Mouse,
    /// One gamepad.
    Gamepad(u64),
    /// Touchscreen.
    Touch,
}

impl LastUsedDevice {
    /// Records keyboard use if the resource still shows something else.
    pub(crate) fn keyboard(&mut self) {
        if self.0 != Some(InputDevice::Keyboard) {
            self.0 = Some(InputDevice::Keyboard);
        }
    }

    /// Records mouse use if the resource still shows something else.
    pub(crate) fn mouse(&mut self) {
        if self.0 != Some(InputDevice::Mouse) {
            self.0 = Some(InputDevice::Mouse);
        }
    }

    /// Records gamepad use if the resource still shows something else.
    pub(crate) fn gamepad(&mut self, id: u64) {
        if self.0 != Some(InputDevice::Gamepad(id)) {
            self.0 = Some(InputDevice::Gamepad(id));
        }
    }

    /// Records touch use if the resource still shows something else.
    pub(crate) fn touch(&mut self) {
        if self.0 != Some(InputDevice::Touch) {
            self.0 = Some(InputDevice::Touch);
        }
    }
}

/// Converts a raw `f64` pointer delta to `f32`, dropping it (zero) when it is not finite after
/// the cast (NaN, or an `f64` too large for `f32`).
fn finite_delta(delta: (f64, f64)) -> Vec2 {
    let v = Vec2::new(delta.0 as f32, delta.1 as f32);
    if v.is_finite() { v } else { Vec2::ZERO }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Y: usize = 1;
    const UP: usize = 0;
    const DOWN: usize = 1;

    /// The pulses of `steps` fixed steps of the Y axis turned in `direction`.
    fn y_pulses(notches: &mut WheelNotches, direction: usize, steps: usize) -> Vec<bool> {
        (0..steps)
            .map(|_| {
                notches.step();
                notches.pulse[Y][direction]
            })
            .collect()
    }

    #[test]
    fn whole_lines_queue_notches_with_a_released_step_between_pulses() {
        let mut notches = WheelNotches::default();
        notches.add(Vec2::new(0.0, 3.0));
        assert_eq!((notches.frame[Y][UP], notches.pending[Y][UP]), (3, 3));
        assert_eq!(
            y_pulses(&mut notches, UP, 7),
            [true, false, true, false, true, false, false]
        );
        assert!(!notches.active());
    }

    #[test]
    fn fractions_carry_and_snap_to_a_whole_notch() {
        let mut notches = WheelNotches::default();
        for _ in 0..10 {
            notches.add(Vec2::new(0.0, -0.1));
        }
        assert_eq!(notches.pending[Y][DOWN], 1, "ten 0.1 lines are one notch");
        assert_eq!(notches.carry[Y], 0.0);
    }

    #[test]
    fn a_reversal_drops_the_carried_fraction() {
        let mut notches = WheelNotches::default();
        notches.add(Vec2::new(0.0, 0.75));
        notches.add(Vec2::new(0.0, -0.5));
        notches.add(Vec2::new(0.0, 0.5));
        assert_eq!(notches.pending[Y], [0, 0], "0.75 up was dropped on the turn down");
    }

    #[test]
    fn the_queue_is_capped_and_non_finite_motion_is_ignored() {
        let mut notches = WheelNotches::default();
        notches.add(Vec2::new(0.0, 1.0e9));
        notches.add(Vec2::new(f32::NAN, f32::INFINITY));
        assert_eq!(notches.pending[Y][UP], MAX_PENDING_WHEEL_NOTCHES);
        assert_eq!(notches.pending[0], [0, 0]);
    }

    #[test]
    fn dropping_the_frame_keeps_earlier_notches_and_forget_keeps_the_pulse() {
        let mut notches = WheelNotches::default();
        notches.add(Vec2::new(0.0, 2.0));
        notches.frame = [[0; 2]; 2];
        notches.add(Vec2::new(0.0, 1.0));
        notches.drop_frame();
        assert_eq!(notches.pending[Y][UP], 2, "only this frame's notch is dropped");
        notches.step();
        notches.forget();
        assert!(
            notches.pulse[Y][UP],
            "the pulse in progress still releases on the next step"
        );
        assert_eq!(y_pulses(&mut notches, UP, 2), [false, false]);
    }

    #[test]
    fn non_finite_pointer_deltas_are_dropped() {
        assert_eq!(finite_delta((1e300, 1.0)), Vec2::ZERO);
        assert_eq!(finite_delta((f64::NAN, 1.0)), Vec2::ZERO);
        assert_eq!(finite_delta((2.0, -3.0)), Vec2::new(2.0, -3.0));
    }

    #[test]
    fn key_code_set_lookups_work_by_name() {
        let mut held = HashSet::new();
        held.insert(KeyCode::new("KeyW"));
        assert!(held.contains("KeyW"), "Borrow<str> lookup without allocating");
        assert!(!held.contains("KeyA"));
    }

    #[test]
    fn key_code_conversions() {
        assert_eq!(KeyCode::new("KeyW").as_str(), "KeyW");
        assert_eq!(KeyCode::from(String::from("Space")), KeyCode::from("Space"));
        assert_eq!(KeyCode::from("Escape").to_string(), "Escape");
    }

    #[test]
    fn keyboard_defaults_are_empty() {
        let keyboard = Keyboard::default();
        assert!(!keyboard.pressed("KeyW"));
        assert!(!keyboard.just_pressed("KeyW"));
        assert!(!keyboard.just_released("KeyW"));
    }

    #[test]
    fn mouse_defaults_are_empty_and_zero() {
        let mouse = Mouse::default();
        assert!(!mouse.pressed(MouseButton::Left));
        assert!(!mouse.just_pressed(MouseButton::Left));
        assert!(!mouse.just_released(MouseButton::Left));
        assert_eq!(mouse.position(), Vec2::ZERO);
        assert_eq!(mouse.delta(), Vec2::ZERO);
        assert_eq!(mouse.wheel(), Vec2::ZERO);
    }

    #[test]
    fn last_used_device_tracks_the_latest_class() {
        let mut last = LastUsedDevice::default();
        assert_eq!(last.0, None);
        last.keyboard();
        assert_eq!(last.0, Some(InputDevice::Keyboard));
        last.keyboard(); // idempotent
        last.mouse();
        assert_eq!(last.0, Some(InputDevice::Mouse));
        last.gamepad(3);
        assert_eq!(last.0, Some(InputDevice::Gamepad(3)));
        last.touch();
        assert_eq!(last.0, Some(InputDevice::Touch));
    }

    #[test]
    fn gamepad_axis_readings_respect_the_pad_filter() {
        let mut gamepads = crate::gamepad::Gamepads::default();
        gamepads.set_axis_for_test(1, regia_platform::GamepadAxis::LeftStickX, 0.8);
        gamepads.set_axis_for_test(2, regia_platform::GamepadAxis::LeftStickX, -0.4);
        let (keyboard, mouse) = (Keyboard::default(), Mouse::default());
        let devices = Devices::new(&keyboard, &mouse, &gamepads);
        assert_eq!(devices.axis(regia_platform::GamepadAxis::LeftStickX), 0.8);
        let only_two = Devices {
            pad: Some(2),
            ..devices
        };
        assert_eq!(
            only_two.axis(regia_platform::GamepadAxis::LeftStickX),
            -0.4,
            "pad filter hides other pads"
        );
    }

    #[test]
    fn equal_axis_magnitudes_keep_the_lower_device_id() {
        let mut gamepads = crate::gamepad::Gamepads::default();
        gamepads.set_axis_for_test(1, regia_platform::GamepadAxis::LeftStickX, -0.5);
        gamepads.set_axis_for_test(2, regia_platform::GamepadAxis::LeftStickX, 0.5);
        let (keyboard, mouse) = (Keyboard::default(), Mouse::default());
        let devices = Devices::new(&keyboard, &mouse, &gamepads);
        assert_eq!(
            devices.axis(regia_platform::GamepadAxis::LeftStickX),
            -0.5,
            "a tie keeps the earlier pad, sign included"
        );
        gamepads.set_axis_for_test(1, regia_platform::GamepadAxis::LeftStickX, 0.5);
        gamepads.set_axis_for_test(2, regia_platform::GamepadAxis::LeftStickX, -0.75);
        let devices = Devices::new(&keyboard, &mouse, &gamepads);
        assert_eq!(
            devices.axis(regia_platform::GamepadAxis::LeftStickX),
            -0.75,
            "a strictly larger magnitude still wins"
        );
    }

    fn device_app() -> App {
        let mut app = App::new();
        app.add_message::<KeyboardInput>()
            .add_message::<MouseButtonInput>()
            .add_message::<MouseMotion>()
            .add_message::<MouseWheel>()
            .add_message::<CursorMoved>()
            .add_message::<regia_platform::WindowFocused>()
            .init_resource::<Keyboard>()
            .init_resource::<Mouse>()
            .init_resource::<LastUsedDevice>()
            .add_systems(PreUpdate, (update_keyboard, update_mouse));
        app
    }

    fn key(app: &mut App, name: &str, state: ButtonState, repeat: bool) {
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: name.into(),
            logical_key: name.into(),
            state,
            repeat,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
    }

    fn mouse_button(app: &mut App, button: MouseButton, state: ButtonState) {
        app.world_mut().write_message(MouseButtonInput {
            window: Entity::PLACEHOLDER,
            button,
            state,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
    }

    #[test]
    fn logical_key_is_not_stored_on_the_keyboard() {
        let mut app = device_app();
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: "KeyA".into(),
            logical_key: "a".into(),
            state: ButtonState::Pressed,
            repeat: false,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
        let keyboard = app.world().resource::<Keyboard>();
        assert!(keyboard.pressed("KeyA"));
        assert!(keyboard.just_pressed("KeyA"));
        assert!(!keyboard.pressed("a"), "the logical key is not a stored name");
        assert!(!keyboard.just_pressed("a"));
    }

    #[test]
    fn repeat_release_wheel_and_focus_edges() {
        let mut app = device_app();
        key(&mut app, "KeyW", ButtonState::Pressed, false);
        mouse_button(&mut app, MouseButton::Left, ButtonState::Pressed);
        app.world_mut().write_message(MouseMotion {
            delta: (1.5, -2.0),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.world_mut().write_message(MouseMotion {
            delta: (0.5, 0.25),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.world_mut().write_message(MouseWheel {
            window: Entity::PLACEHOLDER,
            delta: (80.0, -40.0),
            unit: regia_platform::WheelUnit::Pixel,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.world_mut().write_message(MouseWheel {
            window: Entity::PLACEHOLDER,
            delta: (0.5, 1.0),
            unit: regia_platform::WheelUnit::Line,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.world_mut().write_message(CursorMoved {
            window: Entity::PLACEHOLDER,
            position: (10.0, 20.0),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.world_mut().write_message(CursorMoved {
            window: Entity::PLACEHOLDER,
            position: (3.0, 4.0),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
        {
            let keyboard = app.world().resource::<Keyboard>();
            assert!(keyboard.pressed("KeyW") && keyboard.just_pressed("KeyW"));
            let mouse = app.world().resource::<Mouse>();
            assert!(mouse.pressed(MouseButton::Left) && mouse.just_pressed(MouseButton::Left));
            assert_eq!(mouse.delta(), Vec2::new(2.0, -1.75), "motions in one frame add");
            assert_eq!(
                mouse.wheel(),
                Vec2::new(2.5, 0.0),
                "80 px is 2 lines, then the line event adds"
            );
            assert_eq!(mouse.position(), Vec2::new(3.0, 4.0), "the last cursor wins");
        }

        // Repeat of a key that was never pressed still holds it, without a just-pressed edge.
        // A second press of a held key, and a release of a key that is up, add no edges.
        key(&mut app, "KeyR", ButtonState::Pressed, true);
        key(&mut app, "KeyW", ButtonState::Pressed, false);
        key(&mut app, "KeyQ", ButtonState::Released, false);
        app.update();
        {
            let keyboard = app.world().resource::<Keyboard>();
            assert!(keyboard.pressed("KeyR"));
            assert!(!keyboard.just_pressed("KeyR"));
            assert!(keyboard.pressed("KeyW"));
            assert!(!keyboard.just_pressed("KeyW"));
            assert!(!keyboard.just_released("KeyW"));
            assert!(!keyboard.pressed("KeyQ"));
            assert!(!keyboard.just_released("KeyQ"));
        }

        mouse_button(&mut app, MouseButton::Left, ButtonState::Pressed);
        mouse_button(&mut app, MouseButton::Right, ButtonState::Released);
        app.world_mut().write_message(MouseMotion {
            delta: (1.0, 0.0),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
        {
            let mouse = app.world().resource::<Mouse>();
            assert!(mouse.pressed(MouseButton::Left));
            assert!(!mouse.just_pressed(MouseButton::Left));
            assert!(!mouse.just_released(MouseButton::Right));
            assert_eq!(mouse.delta(), Vec2::new(1.0, 0.0));
            assert_eq!(mouse.wheel(), Vec2::ZERO, "wheel is per frame");
            assert_eq!(mouse.position(), Vec2::new(3.0, 4.0), "position sticks");
        }

        // A focus loss releases what was held before the batch. Focus that comes back in the
        // same batch lets a later press grab the key again: both edges, and it ends held. (A
        // batch that *ends* unfocused releases its own presses too: tests/device_batches.rs.)
        app.world_mut().write_message(regia_platform::WindowFocused {
            window: Entity::PLACEHOLDER,
            focused: false,
        });
        app.world_mut().write_message(regia_platform::WindowFocused {
            window: Entity::PLACEHOLDER,
            focused: true,
        });
        key(&mut app, "KeyW", ButtonState::Pressed, false);
        mouse_button(&mut app, MouseButton::Left, ButtonState::Pressed);
        app.update();
        {
            let keyboard = app.world().resource::<Keyboard>();
            assert!(keyboard.pressed("KeyW"));
            assert!(keyboard.just_pressed("KeyW"));
            assert!(keyboard.just_released("KeyW"));
            assert!(!keyboard.pressed("KeyR"), "focus released the repeat-held key");
            assert!(keyboard.just_released("KeyR"));
            let mouse = app.world().resource::<Mouse>();
            assert!(mouse.pressed(MouseButton::Left));
            assert!(mouse.just_pressed(MouseButton::Left));
            assert!(mouse.just_released(MouseButton::Left));
        }
    }
}
