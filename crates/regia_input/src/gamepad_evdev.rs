// SPDX-License-Identifier: MPL-2.0
//! The FreeBSD gamepad backend: turns the raw evdev changes of `regia_platform::evdev` into the
//! gamepad messages every backend writes (`docs/specs/11-platform-and-input.md` § 6, ADR-15360).
//!
//! `regia_platform` reads the devices; this module gives the codes their meaning. FreeBSD's
//! drivers number buttons in one of two ways, and the way decides where a pad's layout comes from:
//!
//! * A driver written for one family of pads (`xb360gp(4)`, `ps4dshock(4)`) uses the gamepad codes
//!   (`BTN_SOUTH`, `BTN_TL`, ...), which name the control. Those pads use [`standard_layout`].
//! * The generic HID driver (`hgame(4)`) only numbers the buttons, from `BTN_TRIGGER` up, as a
//!   Linux kernel without a driver for the pad does. Those pads are looked up in the controller
//!   mapping database shipped with gilrs (the community `SDL_GameControllerDB`, zlib license), by
//!   the identity SDL builds for a Linux device, and fall back to the common HID order.
//!
//! The values follow the conventions of the other backends: stick and d-pad Y up, triggers `0..1`
//! as both a button and an axis, the d-pad as both buttons and axes. The mapping is plain data
//! and compiles wherever the tests run; only the device reader is FreeBSD's.

use std::collections::BTreeMap;

use regia_platform::evdev::{
    BTN_GAMEPAD, BTN_JOYSTICK, EvdevAbsRange, EvdevDeviceId, EvdevDeviceInfo, EvdevEvent,
};
use regia_platform::{
    ButtonState, GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged, GamepadConnected,
    GamepadDisconnected,
};

use crate::gamepad::{BUTTON_THRESHOLD, PadEvent};

/// The controller mapping database.
const MAPPING_DB: &str = include_str!("../../../vendor/gilrs/SDL_GameControllerDB/gamecontrollerdb.txt");

/// The first hat axis code (`ABS_HAT0X`); hats take the codes up to [`LAST_HAT`].
const FIRST_HAT: u16 = 0x10;
/// The last hat axis code (`ABS_HAT3Y`).
const LAST_HAT: u16 = 0x17;

/// Dead zone of a stick whose device names none, as a fraction of its travel from the center.
const DEFAULT_STICK_DEAD_ZONE: f32 = 0.1;
/// Analog changes smaller than this are noise unless they reach an end or the rest position.
const JITTER: f32 = 0.01;

/// The part of an axis' travel a binding reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Travel {
    /// The whole range.
    Full,
    /// The whole range, reversed.
    Reversed,
    /// From the center to the maximum.
    Upper,
    /// From the center to the minimum.
    Lower,
}

/// The raw control a binding reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Key(u16),
    Axis(u16, Travel),
}

/// One stick axis, in the device's orientation (Y down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StickAxis {
    LeftX,
    LeftY,
    RightX,
    RightY,
}

/// The standard control a binding drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Button(GamepadButton),
    /// A stick axis, or the half of it the [`Travel`] names.
    Stick(StickAxis, Travel),
}

/// One line of a layout.
type Binding = (Source, Target);

/// One connected pad: its layout, the raw state and the values last reported.
#[derive(Debug)]
struct MappedPad {
    layout: Vec<Binding>,
    ranges: BTreeMap<u16, EvdevAbsRange>,
    /// Raw axis values by code; an axis not yet reported is at rest.
    raw_axes: BTreeMap<u16, i32>,
    /// Raw pressed keys by code.
    raw_keys: BTreeMap<u16, bool>,
    buttons: BTreeMap<GamepadButton, f32>,
    axes: BTreeMap<GamepadAxis, f32>,
}

/// Every connected pad, and the translation of the reader's events.
#[derive(Debug, Default)]
pub(crate) struct EvdevMapper {
    pads: BTreeMap<u32, MappedPad>,
}

impl EvdevMapper {
    /// Translates one change, appending the resulting gamepad messages to `out`.
    pub(crate) fn translate(&mut self, event: EvdevEvent, out: &mut Vec<PadEvent>) {
        match event {
            EvdevEvent::Connected(info) => {
                let device = u64::from(info.device);
                let name = if info.name.is_empty() {
                    "gamepad".to_owned()
                } else {
                    info.name.clone()
                };
                self.pads.insert(info.device, MappedPad::new(&info));
                out.push(PadEvent::Connected(GamepadConnected { device, name }));
            }
            EvdevEvent::Disconnected { device } => {
                self.pads.remove(&device);
                out.push(PadEvent::Disconnected(GamepadDisconnected {
                    device: u64::from(device),
                }));
            }
            EvdevEvent::Key {
                device,
                code,
                pressed,
            } => {
                if let Some(pad) = self.pads.get_mut(&device) {
                    pad.raw_keys.insert(code, pressed);
                    pad.report(u64::from(device), out);
                }
            }
            EvdevEvent::Abs { device, code, value } => {
                if let Some(pad) = self.pads.get_mut(&device) {
                    pad.raw_axes.insert(code, value);
                    pad.report(u64::from(device), out);
                }
            }
            // The changes that follow restate the controls that differ.
            EvdevEvent::Resynced { .. } => {}
        }
    }
}

impl MappedPad {
    fn new(info: &EvdevDeviceInfo) -> Self {
        Self {
            layout: layout_for(info),
            ranges: info.axes.iter().copied().collect(),
            raw_axes: BTreeMap::new(),
            raw_keys: BTreeMap::new(),
            buttons: BTreeMap::new(),
            axes: BTreeMap::new(),
        }
    }

    /// The raw value and range of an axis that has reported.
    fn raw_axis(&self, code: u16) -> Option<(i32, EvdevAbsRange)> {
        Some((*self.raw_axes.get(&code)?, *self.ranges.get(&code)?))
    }

    /// How far a source is actuated, `0..=1`.
    fn amount(&self, source: Source) -> f32 {
        match source {
            Source::Key(code) => {
                if self.raw_keys.get(&code).copied().unwrap_or(false) {
                    1.0
                } else {
                    0.0
                }
            }
            Source::Axis(code, travel) => self.raw_axis(code).map_or(0.0, |(value, range)| match travel {
                Travel::Full => range.unit(value),
                Travel::Reversed => 1.0 - range.unit(value),
                Travel::Upper => range.signed(value).max(0.0),
                Travel::Lower => (-range.signed(value)).max(0.0),
            }),
        }
    }

    /// A button's value: the furthest of the sources that drive it.
    fn button_value(&self, button: GamepadButton) -> f32 {
        self.layout
            .iter()
            .filter(|(_, target)| *target == Target::Button(button))
            .map(|(source, _)| self.amount(*source))
            .fold(0.0, f32::max)
    }

    /// A stick axis' value in the device's orientation, `-1..=1`, before the dead zone.
    fn stick_value(&self, axis: StickAxis) -> f32 {
        let mut value = 0.0;
        for (source, target) in &self.layout {
            let Target::Stick(bound, half) = *target else {
                continue;
            };
            if bound != axis {
                continue;
            }
            value += match (half, *source) {
                (Travel::Upper, source) => self.amount(source),
                (Travel::Lower, source) => -self.amount(source),
                (_, Source::Axis(code, travel)) => {
                    let signed = self
                        .raw_axis(code)
                        .map_or(0.0, |(value, range)| range.signed(value));
                    match travel {
                        Travel::Reversed => -signed,
                        _ => signed,
                    }
                }
                // A button bound to a whole stick axis pushes it one way.
                (_, source) => self.amount(source),
            };
        }
        value.clamp(-1.0, 1.0)
    }

    /// The dead zone of a stick axis: the device's own, or the default when it names none.
    fn stick_dead_zone(&self, axis: StickAxis) -> f32 {
        self.layout
            .iter()
            .find_map(|(source, target)| match (*source, *target) {
                (Source::Axis(code, _), Target::Stick(bound, _)) if bound == axis => self.ranges.get(&code),
                _ => None,
            })
            .map(|range| range.flat as f32 / (range.maximum as f32 - range.minimum as f32) * 2.0)
            .filter(|zone| *zone > 0.0 && *zone < 1.0)
            .unwrap_or(DEFAULT_STICK_DEAD_ZONE)
    }

    /// A stick's position after its round dead zone, Y up.
    fn stick(&self, x: StickAxis, y: StickAxis) -> (f32, f32) {
        let (raw_x, raw_y) = (self.stick_value(x), self.stick_value(y));
        let zone = self.stick_dead_zone(x).max(self.stick_dead_zone(y));
        let reach = raw_x.hypot(raw_y).min(1.0);
        if reach <= zone {
            return (0.0, 0.0);
        }
        let scale = (reach - zone) / (1.0 - zone) / reach;
        (raw_x * scale, -raw_y * scale)
    }

    /// Reports every standard control whose value changed.
    fn report(&mut self, device: u64, out: &mut Vec<PadEvent>) {
        const BUTTONS: [GamepadButton; 17] = [
            GamepadButton::South,
            GamepadButton::East,
            GamepadButton::West,
            GamepadButton::North,
            GamepadButton::LeftShoulder,
            GamepadButton::RightShoulder,
            GamepadButton::LeftTrigger,
            GamepadButton::RightTrigger,
            GamepadButton::LeftStick,
            GamepadButton::RightStick,
            GamepadButton::DPadUp,
            GamepadButton::DPadDown,
            GamepadButton::DPadLeft,
            GamepadButton::DPadRight,
            GamepadButton::Start,
            GamepadButton::Select,
            GamepadButton::Mode,
        ];
        for button in BUTTONS {
            let value = self.button_value(button);
            let last = self.buttons.entry(button).or_default();
            if changed(*last, value) {
                *last = value;
                out.push(PadEvent::Button(GamepadButtonChanged {
                    device,
                    button,
                    state: if value > BUTTON_THRESHOLD {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    },
                    value,
                }));
            }
        }
        let (left_x, left_y) = self.stick(StickAxis::LeftX, StickAxis::LeftY);
        let (right_x, right_y) = self.stick(StickAxis::RightX, StickAxis::RightY);
        let button = |button: GamepadButton| self.buttons.get(&button).copied().unwrap_or(0.0);
        let axes = [
            (GamepadAxis::LeftStickX, left_x),
            (GamepadAxis::LeftStickY, left_y),
            (GamepadAxis::RightStickX, right_x),
            (GamepadAxis::RightStickY, right_y),
            (GamepadAxis::LeftTrigger, button(GamepadButton::LeftTrigger)),
            (GamepadAxis::RightTrigger, button(GamepadButton::RightTrigger)),
            (
                GamepadAxis::DPadX,
                button(GamepadButton::DPadRight) - button(GamepadButton::DPadLeft),
            ),
            (
                GamepadAxis::DPadY,
                button(GamepadButton::DPadUp) - button(GamepadButton::DPadDown),
            ),
        ];
        for (axis, value) in axes {
            let last = self.axes.entry(axis).or_default();
            if changed(*last, value) {
                *last = value;
                out.push(PadEvent::Axis(GamepadAxisChanged { device, axis, value }));
            }
        }
    }
}

/// Whether a value moved enough to report: past the noise, or onto rest or an end stop.
fn changed(last: f32, value: f32) -> bool {
    let settles = value == 0.0 || value.abs() >= 1.0;
    value != last && (settles || (value - last).abs() >= JITTER)
}

/// The layout of a device (see the module documentation for which source applies).
fn layout_for(info: &EvdevDeviceInfo) -> Vec<Binding> {
    let names_controls = info
        .keys
        .iter()
        .any(|code| (BTN_GAMEPAD..BTN_GAMEPAD + 0x10).contains(code));
    if names_controls {
        return standard_layout(info);
    }
    let keys = numbered_keys(&info.keys);
    let axes: Vec<u16> = info
        .axes
        .iter()
        .map(|(code, _)| *code)
        .filter(|code| !(FIRST_HAT..=LAST_HAT).contains(code))
        .collect();
    let row = database_row(MAPPING_DB, info.id).unwrap_or(HID_ORDER);
    parse_row(row, &keys, &axes)
}

/// The button codes in the order the database numbers them: from `BTN_JOYSTICK` up, then the
/// codes below it.
fn numbered_keys(keys: &[u16]) -> Vec<u16> {
    let (mut high, low): (Vec<u16>, Vec<u16>) = keys.iter().partition(|code| **code >= BTN_JOYSTICK);
    high.extend(low);
    high
}

/// The layout most HID pads without a database row use: the face buttons from the west one
/// clockwise on the PlayStation order, sticks on X/Y and Z/RZ, a hat for the d-pad.
const HID_ORDER: &str = "x:b0,a:b1,b:b2,y:b3,leftshoulder:b4,rightshoulder:b5,lefttrigger:b6,righttrigger:b7,\
    back:b8,start:b9,leftstick:b10,rightstick:b11,guide:b12,leftx:a0,lefty:a1,rightx:a2,righty:a3,\
    dpup:h0.1,dpright:h0.2,dpdown:h0.4,dpleft:h0.8,";

/// The mapping of the database's Linux row for `id`: the row with the same version when there is
/// one, else the first row of the same bus, vendor and product.
fn database_row(db: &str, id: EvdevDeviceId) -> Option<&str> {
    let word = |value: u16| {
        let [low, high] = value.to_le_bytes();
        format!("{low:02x}{high:02x}")
    };
    let product = format!(
        "{}0000{}0000{}0000",
        word(id.bus),
        word(id.vendor),
        word(id.product)
    );
    let version = format!("{}0000", word(id.version));
    let mut other_version = None;
    for line in db.lines() {
        let Some((found, rest)) = line
            .strip_prefix(product.as_str())
            .and_then(|rest| rest.split_once(','))
        else {
            continue;
        };
        if !rest.contains("platform:Linux") {
            continue;
        }
        let Some((_name, row)) = rest.split_once(',') else {
            continue;
        };
        if found == version {
            return Some(row);
        }
        other_version.get_or_insert(row);
    }
    other_version
}

/// Parses a database row (`a:b0,leftx:a0,dpup:h0.1,...`) for a device whose buttons and axes have
/// these codes, in the order the database numbers them. Entries the engine has no control for, and
/// entries that name a button or axis the device does not have, are left out.
fn parse_row(row: &str, keys: &[u16], axes: &[u16]) -> Vec<Binding> {
    row.split(',')
        .filter_map(|entry| entry.split_once(':'))
        .filter_map(|(control, source)| Some((parse_source(source, keys, axes)?, parse_target(control)?)))
        .collect()
}

/// A database control name.
fn parse_target(name: &str) -> Option<Target> {
    let (half, name) = if let Some(name) = name.strip_prefix('+') {
        (Travel::Upper, name)
    } else if let Some(name) = name.strip_prefix('-') {
        (Travel::Lower, name)
    } else {
        (Travel::Full, name)
    };
    let button = match name {
        "leftx" => return Some(Target::Stick(StickAxis::LeftX, half)),
        "lefty" => return Some(Target::Stick(StickAxis::LeftY, half)),
        "rightx" => return Some(Target::Stick(StickAxis::RightX, half)),
        "righty" => return Some(Target::Stick(StickAxis::RightY, half)),
        "a" => GamepadButton::South,
        "b" => GamepadButton::East,
        "x" => GamepadButton::West,
        "y" => GamepadButton::North,
        "leftshoulder" => GamepadButton::LeftShoulder,
        "rightshoulder" => GamepadButton::RightShoulder,
        "lefttrigger" => GamepadButton::LeftTrigger,
        "righttrigger" => GamepadButton::RightTrigger,
        "leftstick" => GamepadButton::LeftStick,
        "rightstick" => GamepadButton::RightStick,
        "dpup" => GamepadButton::DPadUp,
        "dpdown" => GamepadButton::DPadDown,
        "dpleft" => GamepadButton::DPadLeft,
        "dpright" => GamepadButton::DPadRight,
        "start" => GamepadButton::Start,
        "back" => GamepadButton::Select,
        "guide" => GamepadButton::Mode,
        _ => return None,
    };
    Some(Target::Button(button))
}

/// A database source: `bN`, `aN` (with `+`, `-` or a trailing `~`) or `hN.M`.
fn parse_source(text: &str, keys: &[u16], axes: &[u16]) -> Option<Source> {
    if let Some(index) = text.strip_prefix('b') {
        return keys.get(index.parse::<usize>().ok()?).copied().map(Source::Key);
    }
    if let Some(hat) = text.strip_prefix('h') {
        let (hat, direction) = hat.split_once('.')?;
        let x = hat.parse::<u16>().ok().filter(|hat| *hat < 4)? * 2 + FIRST_HAT;
        return Some(match direction {
            "1" => Source::Axis(x + 1, Travel::Lower),
            "2" => Source::Axis(x, Travel::Upper),
            "4" => Source::Axis(x + 1, Travel::Upper),
            "8" => Source::Axis(x, Travel::Lower),
            _ => return None,
        });
    }
    let (travel, rest) = if let Some(rest) = text.strip_prefix('+') {
        (Travel::Upper, rest)
    } else if let Some(rest) = text.strip_prefix('-') {
        (Travel::Lower, rest)
    } else if let Some(rest) = text.strip_suffix('~') {
        (Travel::Reversed, rest)
    } else {
        (Travel::Full, text)
    };
    let index = rest.strip_prefix('a')?.parse::<usize>().ok()?;
    axes.get(index).map(|code| Source::Axis(*code, travel))
}

/// The layout of a device whose codes name its controls (the evdev gamepad convention).
///
/// The triggers are the Z and RZ axes when the right stick is RX and RY, and the GAS and BRAKE
/// axes or the `BTN_TL2`/`BTN_TR2` buttons otherwise. A pad with both an analog trigger and its
/// button takes the axis: the button closes part-way and would jump the value to full.
fn standard_layout(info: &EvdevDeviceInfo) -> Vec<Binding> {
    /// `ABS_X` to `ABS_RZ`, `ABS_GAS` and `ABS_BRAKE`.
    const X: u16 = 0x00;
    const Y: u16 = 0x01;
    const Z: u16 = 0x02;
    const RX: u16 = 0x03;
    const RY: u16 = 0x04;
    const RZ: u16 = 0x05;
    const GAS: u16 = 0x09;
    const BRAKE: u16 = 0x0A;
    /// `BTN_TL2` and `BTN_TR2`.
    const TL2: u16 = 0x138;
    const TR2: u16 = 0x139;

    let has_key = |code: u16| info.keys.contains(&code);
    let has_axis = |code: u16| info.axes.iter().any(|(axis, _)| *axis == code);
    let mut layout: Vec<Binding> = [
        (0x130, GamepadButton::South),
        (0x131, GamepadButton::East),
        (0x133, GamepadButton::North),
        (0x134, GamepadButton::West),
        (0x136, GamepadButton::LeftShoulder),
        (0x137, GamepadButton::RightShoulder),
        (0x13A, GamepadButton::Select),
        (0x13B, GamepadButton::Start),
        (0x13C, GamepadButton::Mode),
        (0x13D, GamepadButton::LeftStick),
        (0x13E, GamepadButton::RightStick),
        (0x220, GamepadButton::DPadUp),
        (0x221, GamepadButton::DPadDown),
        (0x222, GamepadButton::DPadLeft),
        (0x223, GamepadButton::DPadRight),
    ]
    .into_iter()
    .filter(|(code, _)| has_key(*code))
    .map(|(code, button)| (Source::Key(code), Target::Button(button)))
    .collect();

    let right_stick_is_rx = has_axis(RX) && has_axis(RY);
    let (right_x, right_y) = if right_stick_is_rx { (RX, RY) } else { (Z, RZ) };
    let (left_trigger, right_trigger) = if right_stick_is_rx && has_axis(Z) && has_axis(RZ) {
        (Z, RZ)
    } else {
        (BRAKE, GAS)
    };
    for (axis, button_code, button) in [
        (left_trigger, TL2, GamepadButton::LeftTrigger),
        (right_trigger, TR2, GamepadButton::RightTrigger),
    ] {
        if has_axis(axis) {
            layout.push((Source::Axis(axis, Travel::Full), Target::Button(button)));
        } else if has_key(button_code) {
            layout.push((Source::Key(button_code), Target::Button(button)));
        }
    }
    for (code, axis) in [
        (X, StickAxis::LeftX),
        (Y, StickAxis::LeftY),
        (right_x, StickAxis::RightX),
        (right_y, StickAxis::RightY),
    ] {
        if has_axis(code) {
            layout.push((
                Source::Axis(code, Travel::Full),
                Target::Stick(axis, Travel::Full),
            ));
        }
    }
    for (code, travel, button) in [
        (FIRST_HAT, Travel::Lower, GamepadButton::DPadLeft),
        (FIRST_HAT, Travel::Upper, GamepadButton::DPadRight),
        (FIRST_HAT + 1, Travel::Lower, GamepadButton::DPadUp),
        (FIRST_HAT + 1, Travel::Upper, GamepadButton::DPadDown),
    ] {
        if has_axis(code) {
            layout.push((Source::Axis(code, travel), Target::Button(button)));
        }
    }
    layout
}

#[cfg(all(feature = "devices", target_os = "freebsd"))]
pub use backend::PadReader;
#[cfg(all(feature = "devices", target_os = "freebsd"))]
pub(crate) use backend::{PadContext, poll_pads};

/// The systems and the reader over the real devices.
#[cfg(all(feature = "devices", target_os = "freebsd"))]
mod backend {
    use regia_app::prelude::*;
    use regia_platform::evdev::EvdevGamepads;

    use super::*;
    use crate::GamepadBackendState;
    use crate::gamepad::Gamepads;

    /// The open devices and their mapping: a non-send resource, as the gilrs context is, so the
    /// devices are read on the main thread only. Without a reader (it could not open, or the OS
    /// pads are turned off) there are no pads.
    #[derive(Debug, Default)]
    pub(crate) struct PadContext {
        pads: Option<EvdevGamepads>,
        mapper: EvdevMapper,
        raw: Vec<EvdevEvent>,
        events: Vec<PadEvent>,
    }

    impl PadContext {
        /// The state [`crate::InputDeviceStatus`] reports after a successful [`Self::open`].
        pub(crate) const OPENED: GamepadBackendState = GamepadBackendState::Evdev;
        /// The state after a failed [`Self::open`].
        pub(crate) const UNAVAILABLE: GamepadBackendState = GamepadBackendState::EvdevUnavailable;
        /// The state when a stage change carried the context in.
        pub(crate) const CARRIED: GamepadBackendState = GamepadBackendState::EvdevCarried;

        /// Whether the device reader opened.
        pub(crate) fn is_open(&self) -> bool {
            self.pads.is_some()
        }

        /// Opens the machine's pads; a failure is logged and leaves a context without pads.
        pub(crate) fn open() -> Self {
            let pads = match EvdevGamepads::open() {
                Ok(pads) => Some(pads),
                Err(err) => {
                    tracing::info!(target: "regia_input", "gamepads unavailable (evdev: {err})");
                    None
                }
            };
            Self {
                pads,
                ..Self::default()
            }
        }

        /// Fills `events` with the changes since the last call.
        fn read(&mut self) {
            let Some(pads) = self.pads.as_mut() else {
                return;
            };
            pads.poll(&mut self.raw);
            for event in self.raw.drain(..) {
                self.mapper.translate(event, &mut self.events);
            }
        }
    }

    /// Reads the machine's gamepads outside an app's input layer (the editor reads them to
    /// forward to a Game tab's process): the same translation as the input plugin's backend,
    /// handed back as [`PadEvent`]s. Keep it on the thread that created it.
    #[derive(Debug)]
    pub struct PadReader {
        context: PadContext,
    }

    impl Default for PadReader {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PadReader {
        /// Opens the platform's gamepads; [`Self::available`] is false when that failed: `read`
        /// then answers nothing.
        #[must_use]
        pub fn new() -> Self {
            Self {
                context: PadContext::open(),
            }
        }

        /// Whether the platform's gamepads could be opened.
        #[must_use]
        pub fn available(&self) -> bool {
            self.context.pads.is_some()
        }

        /// The changes since the last read, in arrival order. A pad that was already connected
        /// when the reader opened is announced with a `Connected` first.
        pub fn read(&mut self) -> Vec<PadEvent> {
            self.context.read();
            std::mem::take(&mut self.context.events)
        }
    }

    /// `PreUpdate` (set [`crate::InputSet::Backends`]): reads the devices and writes the platform's
    /// gamepad messages. FreeBSD's evdev plays no rumble, so queued requests are dropped.
    #[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
    pub(crate) fn poll_pads(
        context: Option<NonSendMut<PadContext>>,
        mut gamepads: ResMut<Gamepads>,
        mut connected: MessageWriter<GamepadConnected>,
        mut disconnected: MessageWriter<GamepadDisconnected>,
        mut buttons: MessageWriter<GamepadButtonChanged>,
        mut axes: MessageWriter<GamepadAxisChanged>,
    ) {
        gamepads.rumble.clear();
        let Some(mut context) = context else {
            return;
        };
        context.read();
        for event in context.events.drain(..) {
            match event {
                PadEvent::Connected(m) => {
                    connected.write(m);
                }
                PadEvent::Disconnected(m) => {
                    disconnected.write(m);
                }
                PadEvent::Button(m) => {
                    buttons.write(m);
                }
                PadEvent::Axis(m) => {
                    axes.write(m);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BYTE: EvdevAbsRange = EvdevAbsRange {
        minimum: 0,
        maximum: 255,
        flat: 0,
        fuzz: 0,
    };
    const HAT: EvdevAbsRange = EvdevAbsRange {
        minimum: -1,
        maximum: 1,
        flat: 0,
        fuzz: 0,
    };
    const WIDE: EvdevAbsRange = EvdevAbsRange {
        minimum: -32768,
        maximum: 32767,
        flat: 0,
        fuzz: 0,
    };

    fn id(bus: u16, vendor: u16, product: u16, version: u16) -> EvdevDeviceId {
        EvdevDeviceId {
            bus,
            vendor,
            product,
            version,
        }
    }

    /// A pad as `xb360gp(4)` presents it.
    fn xbox_pad() -> EvdevDeviceInfo {
        EvdevDeviceInfo {
            device: 1,
            name: "Pad".to_owned(),
            id: id(3, 0x045E, 0x028E, 0x0110),
            keys: vec![
                0x130, 0x131, 0x133, 0x134, 0x136, 0x137, 0x13A, 0x13B, 0x13C, 0x13D, 0x13E,
            ],
            axes: vec![
                (0, WIDE),
                (1, WIDE),
                (2, BYTE),
                (3, WIDE),
                (4, WIDE),
                (5, BYTE),
                (0x10, HAT),
                (0x11, HAT),
            ],
            rumble: false,
        }
    }

    /// A pad as `hgame(4)` presents it: numbered buttons and byte axes.
    fn hid_pad(id: EvdevDeviceId) -> EvdevDeviceInfo {
        EvdevDeviceInfo {
            device: 1,
            name: String::new(),
            id,
            keys: (0x120..0x12D).collect(),
            axes: vec![
                (0, BYTE),
                (1, BYTE),
                (2, BYTE),
                (5, BYTE),
                (0x10, HAT),
                (0x11, HAT),
            ],
            rumble: false,
        }
    }

    fn connect(info: EvdevDeviceInfo) -> EvdevMapper {
        let mut mapper = EvdevMapper::default();
        let mut out = Vec::new();
        mapper.translate(EvdevEvent::Connected(info), &mut out);
        assert!(matches!(out.as_slice(), [PadEvent::Connected(_)]));
        mapper
    }

    fn abs(mapper: &mut EvdevMapper, code: u16, value: i32) -> Vec<PadEvent> {
        let mut out = Vec::new();
        mapper.translate(
            EvdevEvent::Abs {
                device: 1,
                code,
                value,
            },
            &mut out,
        );
        out
    }

    /// Presses a key and gives the buttons that went down, then releases it.
    fn press(mapper: &mut EvdevMapper, code: u16) -> Vec<GamepadButton> {
        let mut out = Vec::new();
        for pressed in [true, false] {
            mapper.translate(
                EvdevEvent::Key {
                    device: 1,
                    code,
                    pressed,
                },
                &mut out,
            );
        }
        out.iter()
            .filter_map(|event| match event {
                PadEvent::Button(m) if m.state == ButtonState::Pressed => Some(m.button),
                _ => None,
            })
            .collect()
    }

    fn axis_value(events: &[PadEvent], axis: GamepadAxis) -> Option<f32> {
        events.iter().find_map(|event| match event {
            PadEvent::Axis(m) if m.axis == axis => Some(m.value),
            _ => None,
        })
    }

    fn button_value(events: &[PadEvent], button: GamepadButton) -> Option<f32> {
        events.iter().find_map(|event| match event {
            PadEvent::Button(m) if m.button == button => Some(m.value),
            _ => None,
        })
    }

    #[test]
    fn named_codes_use_the_standard_layout() {
        let mut pad = connect(xbox_pad());
        for (code, button) in [
            (0x130, GamepadButton::South),
            (0x131, GamepadButton::East),
            (0x133, GamepadButton::North),
            (0x134, GamepadButton::West),
            (0x136, GamepadButton::LeftShoulder),
            (0x13A, GamepadButton::Select),
            (0x13B, GamepadButton::Start),
            (0x13C, GamepadButton::Mode),
            (0x13E, GamepadButton::RightStick),
        ] {
            assert_eq!(press(&mut pad, code), [button], "{code:#x}");
        }
        assert!(press(&mut pad, 0x2C0).is_empty());
    }

    #[test]
    fn sticks_are_y_up_and_reach_both_ends() {
        let mut pad = connect(xbox_pad());
        let up = abs(&mut pad, 1, -32768);
        assert_eq!(axis_value(&up, GamepadAxis::LeftStickY), Some(1.0));
        let down = abs(&mut pad, 1, 32767);
        assert_eq!(axis_value(&down, GamepadAxis::LeftStickY), Some(-1.0));
        let right = abs(&mut pad, 3, 32767);
        assert_eq!(axis_value(&right, GamepadAxis::RightStickX), Some(1.0));
        assert_eq!(axis_value(&right, GamepadAxis::RightTrigger), None);
    }

    #[test]
    fn a_stick_at_rest_is_silent_and_returns_to_zero() {
        let mut pad = connect(hid_pad(id(3, 1, 1, 1)));
        assert!(
            abs(&mut pad, 0, 128).is_empty(),
            "a byte stick rests between two values"
        );
        assert!(abs(&mut pad, 1, 127).is_empty());
        assert!(!abs(&mut pad, 0, 255).is_empty());
        assert_eq!(
            axis_value(&abs(&mut pad, 0, 127), GamepadAxis::LeftStickX),
            Some(0.0)
        );
    }

    #[test]
    fn analog_triggers_report_a_button_and_an_axis() {
        let mut pad = connect(xbox_pad());
        assert!(abs(&mut pad, 2, 0).is_empty(), "a released trigger is at rest");
        let half = abs(&mut pad, 2, 102);
        let value = button_value(&half, GamepadButton::LeftTrigger).expect("the trigger moved");
        assert!((value - 0.4).abs() < 1.0e-6);
        assert_eq!(axis_value(&half, GamepadAxis::LeftTrigger), Some(value));
        let full = abs(&mut pad, 2, 255);
        assert_eq!(button_value(&full, GamepadButton::LeftTrigger), Some(1.0));
    }

    #[test]
    fn the_hat_reports_d_pad_buttons_and_axes() {
        let mut pad = connect(xbox_pad());
        let up = abs(&mut pad, 0x11, -1);
        assert_eq!(button_value(&up, GamepadButton::DPadUp), Some(1.0));
        assert_eq!(axis_value(&up, GamepadAxis::DPadY), Some(1.0));
        // Straight from up to down: the first button is released.
        let down = abs(&mut pad, 0x11, 1);
        assert_eq!(button_value(&down, GamepadButton::DPadUp), Some(0.0));
        assert_eq!(button_value(&down, GamepadButton::DPadDown), Some(1.0));
        assert_eq!(axis_value(&down, GamepadAxis::DPadY), Some(-1.0));
    }

    #[test]
    fn a_numbered_pad_uses_its_database_row() {
        const DB: &str = "# Linux\n\
            0300000001000000020000000a000000,Other Version,a:b5,platform:Linux,\n\
            0300000001000000020000000b000000,Wrong Platform,a:b6,platform:Windows,\n\
            0300000001000000020000000b000000,This One,a:b7,platform:Linux,\n";
        assert_eq!(database_row(DB, id(3, 1, 2, 11)), Some("a:b7,platform:Linux,"));
        assert_eq!(database_row(DB, id(3, 1, 2, 99)), Some("a:b5,platform:Linux,"));
        assert_eq!(database_row(DB, id(3, 1, 3, 11)), None);
    }

    #[test]
    fn the_shipped_database_maps_a_dualshock_4() {
        // Sony's 054c:05c4 without a driver: cross is the second button, the triggers are analog
        // on RX and RY and the right stick is Z and RZ.
        let row = database_row(MAPPING_DB, id(3, 0x054C, 0x05C4, 0x0111)).expect("a common pad has a row");
        assert!(row.contains("leftx:a0"), "{row}");
        let mut info = hid_pad(id(3, 0x054C, 0x05C4, 0x0111));
        info.axes.insert(3, (3, BYTE));
        info.axes.insert(4, (4, BYTE));
        let layout = layout_for(&info);
        for button in [
            GamepadButton::South,
            GamepadButton::LeftTrigger,
            GamepadButton::Start,
            GamepadButton::DPadUp,
        ] {
            assert!(
                layout.iter().any(|(_, target)| *target == Target::Button(button)),
                "{button:?}"
            );
        }
    }

    #[test]
    fn every_linux_row_parses_to_a_layout() {
        let keys: Vec<u16> = (0x120..0x1A0).collect();
        let axes: Vec<u16> = (0..0x10).chain(0x18..0x40).collect();
        let mut rows = 0;
        for line in MAPPING_DB
            .lines()
            .filter(|line| !line.starts_with('#') && line.contains("platform:Linux"))
        {
            let row = line.splitn(3, ',').nth(2).expect("a row has a mapping");
            assert!(!parse_row(row, &keys, &axes).is_empty(), "{line}");
            rows += 1;
        }
        assert!(rows > 500, "{rows}");
    }

    #[test]
    fn a_numbered_pad_without_a_row_uses_the_hid_order() {
        let mut pad = connect(hid_pad(id(3, 0x1234, 0x5678, 1)));
        assert_eq!(press(&mut pad, 0x121), [GamepadButton::South]);
        assert_eq!(press(&mut pad, 0x126), [GamepadButton::LeftTrigger]);
        let right = abs(&mut pad, 2, 255);
        assert_eq!(axis_value(&right, GamepadAxis::RightStickX), Some(1.0));
    }

    #[test]
    fn half_reversed_and_missing_sources_parse() {
        let (keys, axes) = ([0x120, 0x121], [0, 1]);
        assert_eq!(
            parse_source("+a1", &keys, &axes),
            Some(Source::Axis(1, Travel::Upper))
        );
        assert_eq!(
            parse_source("-a0", &keys, &axes),
            Some(Source::Axis(0, Travel::Lower))
        );
        assert_eq!(
            parse_source("a1~", &keys, &axes),
            Some(Source::Axis(1, Travel::Reversed))
        );
        assert_eq!(
            parse_source("h0.4", &keys, &axes),
            Some(Source::Axis(0x11, Travel::Upper))
        );
        assert_eq!(parse_source("b2", &keys, &axes), None);
        assert_eq!(parse_source("a", &keys, &axes), None);
        assert_eq!(parse_source("h9.1", &keys, &axes), None);
        assert_eq!(parse_target("paddle1"), None);
        assert_eq!(
            parse_target("-righty"),
            Some(Target::Stick(StickAxis::RightY, Travel::Lower))
        );
    }

    #[test]
    fn buttons_can_drive_the_halves_of_a_stick() {
        let mut info = hid_pad(id(3, 1, 1, 1));
        info.device = 1;
        let mut pad = connect(info);
        if let Some(pad) = pad.pads.get_mut(&1) {
            pad.layout = parse_row(
                "-righty:b4,+righty:b6,",
                &numbered_keys(&[0, 0x120, 0x121, 0x122, 0x123, 0x124, 0x126]),
                &[],
            );
        }
        let mut out = Vec::new();
        pad.translate(
            EvdevEvent::Key {
                device: 1,
                code: 0x124,
                pressed: true,
            },
            &mut out,
        );
        assert_eq!(axis_value(&out, GamepadAxis::RightStickY), Some(1.0));
    }

    #[test]
    fn a_disconnected_pad_takes_no_more_events() {
        let mut pad = connect(xbox_pad());
        let mut out = Vec::new();
        pad.translate(EvdevEvent::Disconnected { device: 1 }, &mut out);
        assert_eq!(out, [PadEvent::Disconnected(GamepadDisconnected { device: 1 })]);
        assert!(abs(&mut pad, 0, 32767).is_empty());
    }
}
