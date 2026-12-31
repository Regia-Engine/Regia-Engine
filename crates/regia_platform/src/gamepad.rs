// SPDX-License-Identifier: MPL-2.0
//! Raw gamepad plumbing (`docs/specs/11-platform-and-input.md` § 6): the standard-layout button and
//! axis enums and the messages backends translate their native events into.
//!
//! Backends (gilrs on desktop, evdev on FreeBSD, `android-activity` events on Android) live in `regia_input`; the
//! platform layer only owns these neutral types and the Android JNI queries the backends need
//! (device enumeration and rumble, [`crate::enumerate_gamepads`] / [`crate::gamepad_rumble`]).
//!
//! Conventions (matching the action layer, `docs/02-architecture.md` § 3): stick X is right,
//! stick Y is **up** (native backends flip where the OS reports down-positive), triggers are
//! `0..1`.

use regia_app::prelude::*;

use crate::events::ButtonState;

/// A button of the standard gamepad layout, plus [`GamepadButton::Raw`] for an element that layout
/// does not name. Every backend maps its native buttons onto this set; a button a pad does not
/// have simply never fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum GamepadButton {
    /// Face button at the bottom (A / Cross).
    South,
    /// Face button at the right (B / Circle).
    East,
    /// Face button at the left (X / Square).
    West,
    /// Face button at the top (Y / Triangle).
    North,
    /// Left digital shoulder (L1 / LB).
    LeftShoulder,
    /// Right digital shoulder (R1 / RB).
    RightShoulder,
    /// Left analog trigger (L2 / LT); also reported as [`GamepadAxis::LeftTrigger`].
    LeftTrigger,
    /// Right analog trigger (R2 / RT); also reported as [`GamepadAxis::RightTrigger`].
    RightTrigger,
    /// Left stick pressed (L3).
    LeftStick,
    /// Right stick pressed (R3).
    RightStick,
    /// D-pad up.
    DPadUp,
    /// D-pad down.
    DPadDown,
    /// D-pad left.
    DPadLeft,
    /// D-pad right.
    DPadRight,
    /// Start / Options / +.
    Start,
    /// Select / Share / − / Back.
    Select,
    /// Mode / Home / PS button (often reserved by the OS).
    Mode,
    /// An element no standard-layout name covers, addressed by its native code.
    ///
    /// The code is the backend's packed element id: on Linux `(evdev type << 16) | code`,
    /// on macOS `(usage page << 16) | usage`, on Windows `(element kind << 16) | index`.
    /// Flight sticks, throttles and wheels report extra axes and buttons here.
    Raw(u32),
}

impl GamepadButton {
    /// The native element code when this is [`GamepadButton::Raw`], otherwise `None`.
    #[must_use]
    pub const fn raw_code(self) -> Option<u32> {
        match self {
            Self::Raw(code) => Some(code),
            _ => None,
        }
    }
}

/// An axis of the standard gamepad layout, plus [`GamepadAxis::Raw`] for an element that layout
/// does not name. Sticks are −1..=1 (x right, y up), triggers 0..1, the d-pad axes −1..=1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum GamepadAxis {
    /// Left stick, left/right.
    LeftStickX,
    /// Left stick, down/up.
    LeftStickY,
    /// Right stick, left/right.
    RightStickX,
    /// Right stick, down/up.
    RightStickY,
    /// Left analog trigger, 0..1.
    LeftTrigger,
    /// Right analog trigger, 0..1.
    RightTrigger,
    /// D-pad left/right (hat X).
    DPadX,
    /// D-pad down/up (hat Y).
    DPadY,
    /// An element no standard-layout name covers, addressed by its native code.
    ///
    /// The code space matches [`GamepadButton::Raw`].
    Raw(u32),
}

impl GamepadAxis {
    /// The native element code when this is [`GamepadAxis::Raw`], otherwise `None`.
    #[must_use]
    pub const fn raw_code(self) -> Option<u32> {
        match self {
            Self::Raw(code) => Some(code),
            _ => None,
        }
    }
}

/// A gamepad was connected. `device` is a backend-defined stable id for this session.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct GamepadConnected {
    /// Backend device id.
    pub device: u64,
    /// Human-readable pad name as reported by the OS.
    pub name: String,
}

/// A gamepad was disconnected.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadDisconnected {
    /// Backend device id.
    pub device: u64,
}

/// A gamepad button changed. `value` is 0..1 (analog value for triggers, 0 or 1 for digital
/// buttons); `state` is the pressed/released edge.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct GamepadButtonChanged {
    /// Backend device id.
    pub device: u64,
    /// Which button.
    pub button: GamepadButton,
    /// Down or up.
    pub state: ButtonState,
    /// Analog magnitude, 0..1.
    pub value: f32,
}

/// A gamepad axis changed.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct GamepadAxisChanged {
    /// Backend device id.
    pub device: u64,
    /// Which axis.
    pub axis: GamepadAxis,
    /// New value (see [`GamepadAxis`] for ranges).
    pub value: f32,
}

/// One motion-sensor sample from a pad with a gyroscope: its angular velocity in rad/s, in the
/// pad's own frame.
///
/// The pad frame: x points to the pad's right, y to its far edge (away from the player when the pad
/// lies flat), z out of its face. The rates are named for a pad held flat:
///
/// - `yaw` is positive when the pad turns to the right (clockwise seen from above, so it is the
///   negated angular velocity about +z),
/// - `pitch` is positive when the far edge tilts up (the angular velocity about +x),
/// - `roll` is positive when the right side dips (the angular velocity about +y).
///
/// `up` is the accelerometer reading in the same frame, pointing away from the ground (any unit;
/// only its direction is used). `None` when the source has no accelerometer. A pad with no gyroscope
/// never sends this message.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct GamepadMotion {
    /// Backend device id.
    pub device: u64,
    /// Turn rate in rad/s, positive to the right.
    pub yaw: f32,
    /// Tilt rate in rad/s, positive when the far edge rises.
    pub pitch: f32,
    /// Roll rate in rad/s, positive when the right side dips.
    pub roll: f32,
    /// The direction away from the ground in the pad frame, from the accelerometer.
    pub up: Option<[f32; 3]>,
}

/// A request to rumble a pad, queued on the `Gamepads` resource in `regia_input` and
/// applied by the active backend (fire and forget).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct RumbleRequest {
    /// Backend device id.
    pub device: u64,
    /// Motor strength, 0..1.
    pub strength: f32,
    /// How long to rumble.
    pub duration: std::time::Duration,
}

/// The Android `MotionEvent` axis ids the generated activity records for a controller, in the order
/// of [`NativePadAxes::values`]: `AXIS_X`, `AXIS_Y`, `AXIS_Z`, `AXIS_RX`, `AXIS_RY`, `AXIS_RZ`,
/// `AXIS_HAT_X`, `AXIS_HAT_Y`, `AXIS_LTRIGGER`, `AXIS_RTRIGGER`, `AXIS_GAS`, `AXIS_BRAKE` (public
/// SDK constants).
pub const NATIVE_PAD_AXES: [u32; 12] = [0, 1, 11, 12, 13, 14, 15, 16, 17, 18, 22, 23];

/// The latest raw axis values the OS reported for one controller (Android: the generated
/// activity's `regiaPadAxes()`), before any mapping onto [`GamepadAxis`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NativePadAxes {
    /// The OS input device id (Android `InputDevice.getId()`, the id
    /// [`crate::enumerate_gamepads`] reports).
    pub device: i32,
    /// One value per [`NATIVE_PAD_AXES`] entry, in the OS's own range and sign (Android: sticks
    /// −1..1 with Y down-positive, triggers 0..1). NaN for an axis the device does not have.
    pub values: [f32; NATIVE_PAD_AXES.len()],
    /// The device's center flat for each axis (Android `MotionRange.getFlat()`): a reading at or
    /// below it in magnitude is noise around the rest position. 0 when the device reports none.
    pub flat: [f32; NATIVE_PAD_AXES.len()],
}

impl NativePadAxes {
    /// Floats per device in the activity's snapshot: the device id, the values, the flats.
    pub const STRIDE: usize = 1 + 2 * NATIVE_PAD_AXES.len();

    /// Splits the activity's flat snapshot into one entry per device. A trailing partial row and
    /// a row whose id is not a whole number in `i32` range are skipped.
    pub fn from_snapshot(snapshot: &[f32]) -> Vec<Self> {
        let n = NATIVE_PAD_AXES.len();
        snapshot
            .as_chunks::<{ Self::STRIDE }>()
            .0
            .iter()
            .filter_map(|row| {
                let id = row[0];
                if !id.is_finite() || id.fract() != 0.0 || id < i32::MIN as f32 || id >= i32::MAX as f32 {
                    return None;
                }
                let mut values = [0.0; NATIVE_PAD_AXES.len()];
                let mut flat = [0.0; NATIVE_PAD_AXES.len()];
                values.copy_from_slice(&row[1..1 + n]);
                flat.copy_from_slice(&row[1 + n..1 + 2 * n]);
                Some(Self {
                    device: id as i32,
                    values,
                    flat,
                })
            })
            .collect()
    }

    /// The value of Android axis `axis` (an `AXIS_*` id from [`NATIVE_PAD_AXES`]) with the
    /// device's flat removed: `None` when the device lacks the axis or the id is not recorded,
    /// 0 inside the flat.
    pub fn axis(&self, axis: u32) -> Option<f32> {
        let index = NATIVE_PAD_AXES.iter().position(|&a| a == axis)?;
        let value = self.values[index];
        if !value.is_finite() {
            return None;
        }
        let flat = self.flat[index];
        let flat = if flat.is_finite() { flat.abs() } else { 0.0 };
        Some(if value.abs() <= flat { 0.0 } else { value })
    }
}

pub(crate) fn register(app: &mut App) {
    app.add_message::<GamepadConnected>()
        .add_message::<GamepadDisconnected>()
        .add_message::<GamepadButtonChanged>()
        .add_message::<GamepadAxisChanged>()
        .add_message::<GamepadMotion>()
        .add_message::<RumbleRequest>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(device: f32, values: [f32; 12], flat: [f32; 12]) -> Vec<f32> {
        let mut out = vec![device];
        out.extend_from_slice(&values);
        out.extend_from_slice(&flat);
        out
    }

    #[test]
    fn a_snapshot_splits_into_one_entry_per_device() {
        let mut snapshot = row(7.0, [0.5; 12], [0.0; 12]);
        snapshot.extend(row(9.0, [f32::NAN; 12], [0.1; 12]));
        assert_eq!(NativePadAxes::STRIDE, 25);
        let pads = NativePadAxes::from_snapshot(&snapshot);
        assert_eq!(pads.len(), 2);
        assert_eq!(pads[0].device, 7);
        assert_eq!(pads[0].values, [0.5; 12]);
        assert_eq!(pads[1].device, 9);
        assert!(pads[1].values.iter().all(|v| v.is_nan()));
        assert_eq!(pads[1].flat, [0.1; 12]);
    }

    #[test]
    fn a_partial_row_or_a_bad_id_is_skipped() {
        let mut snapshot = row(1.5, [0.0; 12], [0.0; 12]);
        snapshot.extend(row(f32::NAN, [0.0; 12], [0.0; 12]));
        snapshot.extend(row(3.0, [0.0; 12], [0.0; 12]));
        snapshot.extend([4.0, 0.25]);
        let pads = NativePadAxes::from_snapshot(&snapshot);
        assert_eq!(pads.iter().map(|p| p.device).collect::<Vec<_>>(), vec![3]);
        assert!(NativePadAxes::from_snapshot(&[]).is_empty());
    }

    #[test]
    fn axis_lookup_removes_the_flat_and_reports_missing_axes() {
        let mut values = [0.0; 12];
        let mut flat = [0.0; 12];
        values[0] = 0.03; // AXIS_X inside its flat
        flat[0] = 0.05;
        values[1] = -0.6; // AXIS_Y outside its flat
        flat[1] = 0.05;
        values[2] = f32::NAN; // AXIS_Z absent
        values[8] = 0.4; // AXIS_LTRIGGER with a non-finite flat
        flat[8] = f32::INFINITY;
        let pad = NativePadAxes {
            device: 1,
            values,
            flat,
        };
        assert_eq!(pad.axis(0), Some(0.0));
        assert_eq!(pad.axis(1), Some(-0.6));
        assert_eq!(pad.axis(11), None);
        assert_eq!(pad.axis(17), Some(0.4));
        assert_eq!(pad.axis(9), None, "AXIS_SCROLL is not recorded");
    }
}
