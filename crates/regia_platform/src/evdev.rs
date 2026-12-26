// SPDX-License-Identifier: MPL-2.0
//! Game controllers read from the kernel's evdev devices (`/dev/input/event*`): the gamepad source
//! on FreeBSD, where the `gilrs` backend reports no devices (ADR-15360).
//!
//! FreeBSD's controller drivers (`hgame(4)` for HID pads, `xb360gp(4)`, `ps4dshock(4)`) present each
//! pad as an evdev device that uses the Linux event codes, so one reader serves HID and non-HID
//! pads alike and no HID report descriptor is parsed here.
//!
//! The work is split in two:
//!
//! * **This module** owns the devices. It finds the event nodes that are game controllers
//!   ([`is_game_controller`]), opens them without blocking, reads each one's identity and
//!   capabilities once, and turns the kernel's event stream into [`EvdevEvent`]s that still carry
//!   raw evdev codes and raw axis values.
//! * **`regia_input`** owns the meaning. It maps codes to [`crate::GamepadButton`] and
//!   [`crate::GamepadAxis`] (through the controller mapping database, keyed by [`EvdevDeviceId`],
//!   or the default evdev gamepad layout when the database has no entry), scales axes with
//!   [`EvdevAbsRange::signed`] and [`EvdevAbsRange::unit`], applies the gamepad conventions (stick
//!   Y up, triggers `0..1`) and writes the gamepad messages every other backend writes.
//!
//! The reader is not written yet: [`EvdevGamepads::open`] returns [`ServiceError::Unsupported`] on
//! every target, so a caller keeps reporting no gamepads rather than a device list nothing backs.

use std::time::Duration;

use crate::ServiceError;

/// `ABS_X`: the first axis of a stick.
pub const ABS_X: u16 = 0x00;
/// `ABS_Y`: the second axis of a stick.
pub const ABS_Y: u16 = 0x01;
/// `BTN_JOYSTICK` (also `BTN_TRIGGER`): the first button code of a joystick.
pub const BTN_JOYSTICK: u16 = 0x120;
/// `BTN_GAMEPAD` (also `BTN_SOUTH`): the first button code of a gamepad.
pub const BTN_GAMEPAD: u16 = 0x130;

/// Whether a device with these capabilities is read as a game controller: it has the two axes of
/// a stick and a joystick or gamepad button. Keyboards, mice, touchpads and the motion sensors a
/// pad exposes as separate devices fail one half or the other.
///
/// `keys` and `axes` are the `EV_KEY` and `EV_ABS` codes the device can send, in any order.
#[must_use]
pub fn is_game_controller(keys: &[u16], axes: &[u16]) -> bool {
    let has_stick = axes.contains(&ABS_X) && axes.contains(&ABS_Y);
    let has_button = keys.contains(&BTN_JOYSTICK) || keys.contains(&BTN_GAMEPAD);
    has_stick && has_button
}

/// The identity an evdev device reports (`EVIOCGID`): what a controller mapping is looked up by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EvdevDeviceId {
    /// Bus the device is attached through (USB, Bluetooth, ...), as the kernel numbers it.
    pub bus: u16,
    /// Vendor id.
    pub vendor: u16,
    /// Product id.
    pub product: u16,
    /// Version the device or its driver reports.
    pub version: u16,
}

/// The range one absolute axis reports (`EVIOCGABS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvdevAbsRange {
    /// Smallest value the axis reports.
    pub minimum: i32,
    /// Largest value the axis reports.
    pub maximum: i32,
    /// Width of the dead band around the center the device asks for (0 when it names none). The
    /// scaling helpers do not apply it; the dead zone is the input layer's decision.
    pub flat: i32,
    /// Noise the device asks to have filtered out (0 when it names none).
    pub fuzz: i32,
}

impl EvdevAbsRange {
    /// `value` scaled so the range's ends are `-1.0` and `1.0` and its middle is `0.0` (a stick
    /// axis or a hat), clamped to that interval. A range with no width gives `0.0`.
    #[must_use]
    pub fn signed(self, value: i32) -> f32 {
        let (minimum, maximum) = (f64::from(self.minimum), f64::from(self.maximum));
        let half = (maximum - minimum) / 2.0;
        if half <= 0.0 {
            return 0.0;
        }
        let center = minimum + half;
        ((f64::from(value) - center) / half).clamp(-1.0, 1.0) as f32
    }

    /// `value` scaled so the range's ends are `0.0` and `1.0` (a trigger), clamped to that
    /// interval. A range with no width gives `0.0`.
    #[must_use]
    pub fn unit(self, value: i32) -> f32 {
        let (minimum, maximum) = (f64::from(self.minimum), f64::from(self.maximum));
        let width = maximum - minimum;
        if width <= 0.0 {
            return 0.0;
        }
        ((f64::from(value) - minimum) / width).clamp(0.0, 1.0) as f32
    }
}

/// What an opened controller reported about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvdevDeviceInfo {
    /// Number the reader gave the device: unique among the devices one [`EvdevGamepads`] has seen
    /// and never given to a later device.
    pub device: u32,
    /// Device name (`EVIOCGNAME`); empty when the device reports none.
    pub name: String,
    /// Bus, vendor, product and version.
    pub id: EvdevDeviceId,
    /// Key and button codes the device can send (its `EV_KEY` capability bits), ascending.
    pub keys: Vec<u16>,
    /// Absolute axes the device can send (its `EV_ABS` capability bits) with their ranges,
    /// ascending by code.
    pub axes: Vec<(u16, EvdevAbsRange)>,
    /// Whether the device accepts rumble effects (`EV_FF` with `FF_RUMBLE`).
    pub rumble: bool,
}

/// One change read from the devices, in the order the kernel reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvdevEvent {
    /// A controller appeared. Also sent once for each controller present when the reader opens.
    Connected(EvdevDeviceInfo),
    /// A controller went away. Its number is not used again.
    Disconnected {
        /// The device's number.
        device: u32,
    },
    /// A key or button changed (`EV_KEY`). Auto-repeat events are not forwarded.
    Key {
        /// The device's number.
        device: u32,
        /// The evdev key code.
        code: u16,
        /// `true` when pressed, `false` when released.
        pressed: bool,
    },
    /// An absolute axis moved (`EV_ABS`).
    Abs {
        /// The device's number.
        device: u32,
        /// The evdev axis code.
        code: u16,
        /// The raw value, inside the axis' [`EvdevAbsRange`].
        value: i32,
    },
    /// The kernel dropped events for this device (`SYN_DROPPED`). The reader has read the device's
    /// state again, and the `Key` and `Abs` events that follow restate every control whose value
    /// differs from the last one reported.
    Resynced {
        /// The device's number.
        device: u32,
    },
}

/// The open game controllers and the scan for new ones.
#[derive(Debug)]
pub struct EvdevGamepads {
    /// Keeps construction inside this module.
    _reader: (),
}

impl EvdevGamepads {
    /// The directory event nodes are looked for in.
    pub const DEVICE_DIR: &'static str = "/dev/input";

    /// Opens every game controller present under [`Self::DEVICE_DIR`]. A node the process may not
    /// read is skipped and logged once; it does not fail the call.
    ///
    /// # Errors
    /// [`ServiceError::Unsupported`] where evdev controllers are not read, which is every target
    /// until the reader exists; [`ServiceError::Os`] when the directory cannot be listed.
    pub fn open() -> Result<Self, ServiceError> {
        Err(ServiceError::Unsupported("evdev gamepad reader"))
    }

    /// Appends what changed since the last call to `out`, oldest first, and never blocks. Devices
    /// are rescanned for at a bounded rate, so a controller plugged in later is reported by a
    /// later call.
    pub fn poll(&mut self, out: &mut Vec<EvdevEvent>) {
        let _ = out;
    }

    /// Starts a rumble effect on `device`, replacing the one playing: `strong` and `weak` are the
    /// two motors' magnitudes in `0.0..=1.0`, and a zero `duration` stops the effect.
    ///
    /// # Errors
    /// [`ServiceError::Unsupported`] when the device or its driver takes no rumble effects;
    /// [`ServiceError::Os`] when the kernel refuses the effect.
    pub fn rumble(
        &mut self,
        device: u32,
        strong: f32,
        weak: f32,
        duration: Duration,
    ) -> Result<(), ServiceError> {
        let _ = (device, strong, weak, duration);
        Err(ServiceError::Unsupported("evdev rumble"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stick_and_a_pad_or_joystick_button_make_a_game_controller() {
        assert!(is_game_controller(&[BTN_GAMEPAD, 0x131], &[ABS_X, ABS_Y, 0x02]));
        assert!(is_game_controller(&[BTN_JOYSTICK], &[ABS_Y, ABS_X]));
        // A keyboard (KEY_A is 30), a mouse (BTN_LEFT is 0x110, relative axes only) and a pad's
        // motion sensor (axes, no buttons) are not controllers.
        assert!(!is_game_controller(&[30], &[]));
        assert!(!is_game_controller(&[0x110], &[]));
        assert!(!is_game_controller(&[], &[ABS_X, ABS_Y, 0x02]));
        assert!(!is_game_controller(&[BTN_GAMEPAD], &[ABS_X]));
    }

    #[test]
    fn axis_values_scale_across_the_reported_range_and_clamp() {
        let stick = EvdevAbsRange {
            minimum: -32768,
            maximum: 32767,
            flat: 128,
            fuzz: 16,
        };
        assert_eq!(stick.signed(-32768), -1.0);
        assert_eq!(stick.signed(32767), 1.0);
        assert!(stick.signed(0).abs() < 1.0e-4);
        assert_eq!(stick.signed(i32::MAX), 1.0);
        assert_eq!(stick.signed(i32::MIN), -1.0);

        let byte_stick = EvdevAbsRange {
            minimum: 0,
            maximum: 255,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(byte_stick.signed(0), -1.0);
        assert_eq!(byte_stick.signed(255), 1.0);
        assert!(byte_stick.signed(128).abs() < 0.01);

        let trigger = EvdevAbsRange {
            minimum: 0,
            maximum: 1023,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(trigger.unit(0), 0.0);
        assert_eq!(trigger.unit(1023), 1.0);
        assert!((trigger.unit(512) - 0.5).abs() < 0.01);
        assert_eq!(trigger.unit(-5), 0.0);
        assert_eq!(trigger.unit(5000), 1.0);
    }

    #[test]
    fn a_range_with_no_width_reads_as_rest() {
        let flat = EvdevAbsRange {
            minimum: 7,
            maximum: 7,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(flat.signed(7), 0.0);
        assert_eq!(flat.unit(7), 0.0);
        let inverted = EvdevAbsRange {
            minimum: 10,
            maximum: -10,
            flat: 0,
            fuzz: 0,
        };
        assert_eq!(inverted.signed(3), 0.0);
        assert_eq!(inverted.unit(3), 0.0);
    }

    #[test]
    fn the_reader_reports_unsupported_until_it_exists() {
        assert!(matches!(EvdevGamepads::open(), Err(ServiceError::Unsupported(_))));
    }
}
