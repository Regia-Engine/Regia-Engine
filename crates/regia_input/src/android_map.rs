// SPDX-License-Identifier: MPL-2.0
//! Pure Android input translation tables for the gamepad backend (`gamepad::android_backend`).
//!
//! Kept free of JNI and ECS types so the tables are unit-tested on every host; only the Android
//! build calls them outside tests.

use regia_platform::{GamepadAxis, GamepadButton, NativePadAxes, TouchPhase};

/// Android `AKEYCODE_*` values for gamepad keys (public SDK constants, see the KeyEvent docs).
///
/// Only the `BUTTON_*` family: the D-pad arrives as arrow keys, not pad buttons. A keycode
/// outside this set is dropped. Android does not report joystick elements by native code.
pub fn button_from_akeycode(code: u32) -> Option<GamepadButton> {
    Some(match code {
        96 => GamepadButton::South,          // AKEYCODE_BUTTON_A
        97 => GamepadButton::East,           // AKEYCODE_BUTTON_B
        98 => GamepadButton::Mode,           // AKEYCODE_BUTTON_C (rare; treat as Mode)
        99 => GamepadButton::West,           // AKEYCODE_BUTTON_X
        100 => GamepadButton::North,         // AKEYCODE_BUTTON_Y
        101 => GamepadButton::Mode,          // AKEYCODE_BUTTON_Z (rare; treat as Mode)
        102 => GamepadButton::LeftShoulder,  // AKEYCODE_BUTTON_L1
        103 => GamepadButton::RightShoulder, // AKEYCODE_BUTTON_R1
        104 => GamepadButton::LeftTrigger,   // AKEYCODE_BUTTON_L2
        105 => GamepadButton::RightTrigger,  // AKEYCODE_BUTTON_R2
        106 => GamepadButton::LeftStick,     // AKEYCODE_BUTTON_THUMBL
        107 => GamepadButton::RightStick,    // AKEYCODE_BUTTON_THUMBR
        108 => GamepadButton::Start,         // AKEYCODE_BUTTON_START
        109 => GamepadButton::Select,        // AKEYCODE_BUTTON_SELECT
        110 => GamepadButton::Mode,          // AKEYCODE_BUTTON_MODE
        _ => return None,
    })
}

/// Parses the runner's physical-key name for unidentified Android keys,
/// `"Unidentified(Android(<akeycode>))"`, with the code in hexadecimal (`0x0060`, the form the
/// runner writes) or decimal (`96`).
///
/// A fallback for text that did not come with a numeric code: the runner also writes
/// [`regia_platform::NativeKeyInput`] with the keycode as a number, which the Android gamepad
/// backend reads. Only ASCII digits are accepted (no sign, no whitespace) and the value must fit
/// in `u32`.
pub fn android_keycode(physical_key: &str) -> Option<u32> {
    let inner = physical_key
        .strip_prefix("Unidentified(Android(")?
        .strip_suffix("))")?;
    if let Some(hex) = inner.strip_prefix("0x").or_else(|| inner.strip_prefix("0X")) {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u32::from_str_radix(hex, 16).ok();
    }
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse().ok()
}

/// Android `MotionEvent` axis ids (public SDK constants, see the MotionEvent docs).
mod axis {
    pub const X: u32 = 0;
    pub const Y: u32 = 1;
    pub const Z: u32 = 11;
    pub const RX: u32 = 12;
    pub const RY: u32 = 13;
    pub const RZ: u32 = 14;
    pub const HAT_X: u32 = 15;
    pub const HAT_Y: u32 = 16;
    pub const LTRIGGER: u32 = 17;
    pub const RTRIGGER: u32 = 18;
    pub const GAS: u32 = 22;
    pub const BRAKE: u32 = 23;
}

/// Maps one controller's raw Android axes onto the standard layout, following the Android
/// "Handle controller actions" guidance:
///
/// * left stick: `AXIS_X` / `AXIS_Y`;
/// * right stick: `AXIS_Z` / `AXIS_RZ`, or `AXIS_RX` / `AXIS_RY` on a pad that has no Z/RZ pair;
/// * triggers: `AXIS_LTRIGGER` / `AXIS_RTRIGGER`, or `AXIS_BRAKE` / `AXIS_GAS` (the larger of the
///   pair wins, since pads report one or both), clamped to 0..1;
/// * d-pad axes: `AXIS_HAT_X` / `AXIS_HAT_Y`.
///
/// Android's Y axes are down-positive; the standard layout is up-positive, so every Y is negated.
/// Sticks and hats are clamped to −1..1. Values inside the device's flat are already 0
/// ([`NativePadAxes::axis`]); the action layer's dead zones apply on top, as for desktop pads. An
/// axis the device lacks yields no sample.
pub fn pad_axes_from_native(pad: &NativePadAxes) -> Vec<(GamepadAxis, f32)> {
    let stick = |v: f32| v.clamp(-1.0, 1.0);
    let mut out = Vec::with_capacity(8);
    if let (Some(x), Some(y)) = (pad.axis(axis::X), pad.axis(axis::Y)) {
        out.push((GamepadAxis::LeftStickX, stick(x)));
        out.push((GamepadAxis::LeftStickY, stick(-y)));
    }
    let right = match (pad.axis(axis::Z), pad.axis(axis::RZ)) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => pad.axis(axis::RX).zip(pad.axis(axis::RY)),
    };
    if let Some((x, y)) = right {
        out.push((GamepadAxis::RightStickX, stick(x)));
        out.push((GamepadAxis::RightStickY, stick(-y)));
    }
    let trigger = |a: Option<f32>, b: Option<f32>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0).max(b.unwrap_or(0.0)).clamp(0.0, 1.0)),
    };
    if let Some(left) = trigger(pad.axis(axis::LTRIGGER), pad.axis(axis::BRAKE)) {
        out.push((GamepadAxis::LeftTrigger, left));
    }
    if let Some(right) = trigger(pad.axis(axis::RTRIGGER), pad.axis(axis::GAS)) {
        out.push((GamepadAxis::RightTrigger, right));
    }
    if let (Some(x), Some(y)) = (pad.axis(axis::HAT_X), pad.axis(axis::HAT_Y)) {
        out.push((GamepadAxis::DPadX, stick(x)));
        out.push((GamepadAxis::DPadY, stick(-y)));
    }
    out
}

/// An untracked `Moved` report with coordinates in −1..=1 (plus a 1.1 stop margin, clamped) is a
/// joystick event: winit turns Android joystick MotionEvents into touch events with axis values as
/// position (joysticks never send a `Started` pointer-down). Untracked terminal events reset that stick to center;
/// tracked touches and `Started` events are refused.
pub fn joystick_from_touch(phase: TouchPhase, position: (f64, f64), tracked: bool) -> Option<(f32, f32)> {
    if tracked {
        return None;
    }
    if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
        return Some((0.0, 0.0));
    }
    if phase != TouchPhase::Moved {
        return None;
    }
    let (x, y) = position;
    // A stick may report slightly past the unit stop; accept a margin and clamp into range.
    const MARGIN: f64 = 1.1;
    if !(-MARGIN..=MARGIN).contains(&x) || !(-MARGIN..=MARGIN).contains(&y) {
        return None;
    }
    let (x, y) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0));
    // Android's AXIS_Y is down-positive (up = −1); the engine's stick Y is up-positive.
    Some((x as f32, -(y as f32)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_slightly_past_unit_is_clamped_not_dropped() {
        assert_eq!(
            joystick_from_touch(TouchPhase::Moved, (1.02, -1.05), false),
            Some((1.0, 1.0))
        );
        assert_eq!(joystick_from_touch(TouchPhase::Moved, (1.5, 0.0), false), None);
        assert_eq!(
            joystick_from_touch(TouchPhase::Moved, (f64::NAN, 0.0), false),
            None
        );
    }
    #[test]
    fn keycode_parses_only_the_android_unidentified_form() {
        assert_eq!(android_keycode("Unidentified(Android(96))"), Some(96));
        assert_eq!(android_keycode("Unidentified(Android(0x0060))"), Some(96));
        assert_eq!(android_keycode("Unidentified(Android(x))"), None);
        assert_eq!(android_keycode("Unidentified(Android(96)"), None);
        assert_eq!(android_keycode("Unidentified(Android(0x0060)"), None);
        assert_eq!(android_keycode("KeyA"), None);
    }

    /// The runner names unidentified keys with winit's `Debug` text, which prints Android codes as
    /// `0x` plus four upper-case hex digits; decimal text stays accepted. Every mapped button
    /// round-trips through both forms.
    #[test]
    fn every_mapped_button_parses_from_hex_and_decimal_names() {
        let mapped = [
            (96, GamepadButton::South),
            (97, GamepadButton::East),
            (98, GamepadButton::Mode),
            (99, GamepadButton::West),
            (100, GamepadButton::North),
            (101, GamepadButton::Mode),
            (102, GamepadButton::LeftShoulder),
            (103, GamepadButton::RightShoulder),
            (104, GamepadButton::LeftTrigger),
            (105, GamepadButton::RightTrigger),
            (106, GamepadButton::LeftStick),
            (107, GamepadButton::RightStick),
            (108, GamepadButton::Start),
            (109, GamepadButton::Select),
            (110, GamepadButton::Mode),
        ];
        for (code, button) in mapped {
            let hex = format!("Unidentified(Android(0x{code:04X}))");
            let lower = format!("Unidentified(Android(0x{code:04x}))");
            let decimal = format!("Unidentified(Android({code}))");
            for name in [&hex, &lower, &decimal] {
                assert_eq!(android_keycode(name), Some(code), "{name}");
                assert_eq!(
                    android_keycode(name).and_then(button_from_akeycode),
                    Some(button),
                    "{name}"
                );
            }
        }
        for code in 96..=110 {
            assert!(
                button_from_akeycode(code).is_some(),
                "BUTTON_* keycode {code} is mapped"
            );
        }
    }

    #[test]
    fn bumpers_and_triggers_map_to_distinct_standard_buttons() {
        for (code, expected) in [
            (102, GamepadButton::LeftShoulder),
            (103, GamepadButton::RightShoulder),
            (104, GamepadButton::LeftTrigger),
            (105, GamepadButton::RightTrigger),
        ] {
            assert_eq!(button_from_akeycode(code), Some(expected), "keycode {code}");
        }
    }

    #[test]
    fn face_shoulder_codes_map() {
        assert_eq!(button_from_akeycode(96), Some(GamepadButton::South));
        assert_eq!(button_from_akeycode(100), Some(GamepadButton::North));
        assert_eq!(button_from_akeycode(103), Some(GamepadButton::RightShoulder));
        assert_eq!(
            button_from_akeycode(19),
            None,
            "dpad arrives as arrows, not pad buttons"
        );
        assert_eq!(button_from_akeycode(0), None);
    }

    #[test]
    fn stick_reports_flip_y_and_ignore_real_touches() {
        assert_eq!(
            joystick_from_touch(TouchPhase::Moved, (0.5, -1.0), false),
            Some((0.5, 1.0))
        );
        assert_eq!(joystick_from_touch(TouchPhase::Moved, (0.5, 0.5), true), None);
        assert_eq!(joystick_from_touch(TouchPhase::Started, (0.5, 0.5), false), None);
        assert_eq!(
            joystick_from_touch(TouchPhase::Moved, (300.0, 40.0), false),
            None,
            "pixel positions are touches, not axes"
        );
    }

    #[test]
    fn joystick_mapping_refuses_non_finite_and_non_moved_inputs() {
        for position in [
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::INFINITY, 0.0),
            (0.0, f64::NEG_INFINITY),
            // Past the 1.1 stop margin (v048 accepts and clamps up to it).
            (1.11, 0.0),
            (0.0, -1.11),
        ] {
            assert_eq!(joystick_from_touch(TouchPhase::Moved, position, false), None);
        }
        // Inside the margin the axis is clamped to the unit stop, never refused.
        assert_eq!(
            joystick_from_touch(TouchPhase::Moved, (1.05, -1.05), false),
            Some((1.0, 1.0))
        );
        assert_eq!(joystick_from_touch(TouchPhase::Ended, (0.5, 0.5), true), None);
        assert_eq!(joystick_from_touch(TouchPhase::Cancelled, (0.5, 0.5), true), None);
        assert_eq!(joystick_from_touch(TouchPhase::Started, (0.5, 0.5), false), None);
        assert_eq!(joystick_from_touch(TouchPhase::Moved, (0.5, 0.5), true), None);
    }

    #[test]
    fn untracked_terminal_touch_reports_release_the_joystick_to_center() {
        assert_eq!(
            joystick_from_touch(TouchPhase::Cancelled, (0.5, 0.5), false),
            Some((0.0, 0.0))
        );
        assert_eq!(
            joystick_from_touch(TouchPhase::Ended, (0.5, 0.5), false),
            Some((0.0, 0.0))
        );
    }

    #[test]
    fn android_keycode_parser_refuses_malformed_and_out_of_range_values() {
        for key in [
            "Unidentified(Android())",
            "Unidentified(Android(-1))",
            "Unidentified(Android(4294967296))",
            "Unidentified(Android(96)tail)",
            "Unidentified(Android( 96))",
            "Unidentified(Android(+96))",
            "Unidentified(Android(0x))",
            "Unidentified(Android(0x+60))",
            "Unidentified(Android(0x 60))",
            "Unidentified(Android(0x0060 ))",
            "Unidentified(Android(0xG0))",
            "Unidentified(Android(0x100000000))",
            "Unidentified(Android(-0x60))",
            "Unidentified(Android(60h))",
            "KeyA",
        ] {
            assert_eq!(android_keycode(key), None, "accepted malformed key {key:?}");
        }
        assert_eq!(button_from_akeycode(u32::MAX), None);
        assert_eq!(button_from_akeycode(111), None);
    }

    /// A pad snapshot with every recorded axis absent, then `set` fills (Android axis id, value).
    fn pad(set: &[(u32, f32)], flat: f32) -> NativePadAxes {
        let mut values = [f32::NAN; regia_platform::NATIVE_PAD_AXES.len()];
        for &(id, value) in set {
            let index = regia_platform::NATIVE_PAD_AXES
                .iter()
                .position(|&a| a == id)
                .expect("recorded axis id");
            values[index] = value;
        }
        NativePadAxes {
            device: 5,
            values,
            flat: [flat; regia_platform::NATIVE_PAD_AXES.len()],
        }
    }

    fn sample(samples: &[(GamepadAxis, f32)], axis: GamepadAxis) -> Option<f32> {
        samples.iter().find(|(a, _)| *a == axis).map(|(_, v)| *v)
    }

    #[test]
    fn z_and_rz_drive_the_right_stick_with_y_flipped_up() {
        let samples = pad_axes_from_native(&pad(
            &[(axis::X, 0.25), (axis::Y, -0.5), (axis::Z, 0.75), (axis::RZ, 1.0)],
            0.0,
        ));
        assert_eq!(sample(&samples, GamepadAxis::LeftStickX), Some(0.25));
        assert_eq!(
            sample(&samples, GamepadAxis::LeftStickY),
            Some(0.5),
            "AXIS_Y up (−) reads +"
        );
        assert_eq!(sample(&samples, GamepadAxis::RightStickX), Some(0.75));
        assert_eq!(
            sample(&samples, GamepadAxis::RightStickY),
            Some(-1.0),
            "AXIS_RZ down (+) reads −"
        );
        assert_eq!(
            sample(&samples, GamepadAxis::LeftTrigger),
            None,
            "no trigger axes, no trigger sample"
        );
        assert_eq!(sample(&samples, GamepadAxis::DPadX), None);
    }

    #[test]
    fn rx_and_ry_drive_the_right_stick_only_without_a_z_rz_pair() {
        let rx_only = pad_axes_from_native(&pad(&[(axis::RX, -0.4), (axis::RY, 0.6)], 0.0));
        assert_eq!(sample(&rx_only, GamepadAxis::RightStickX), Some(-0.4));
        assert_eq!(sample(&rx_only, GamepadAxis::RightStickY), Some(-0.6));
        // Z alone is not a stick pair: RX/RY is used.
        let half_z = pad_axes_from_native(&pad(&[(axis::Z, 0.9), (axis::RX, 0.1), (axis::RY, 0.2)], 0.0));
        assert_eq!(sample(&half_z, GamepadAxis::RightStickX), Some(0.1));
        // Both pairs present: Z/RZ wins.
        let both = pad_axes_from_native(&pad(
            &[(axis::Z, 0.3), (axis::RZ, 0.0), (axis::RX, 0.9), (axis::RY, 0.9)],
            0.0,
        ));
        assert_eq!(sample(&both, GamepadAxis::RightStickX), Some(0.3));
        assert_eq!(sample(&both, GamepadAxis::RightStickY), Some(0.0));
    }

    #[test]
    fn trigger_axes_and_brake_gas_map_to_the_analog_triggers() {
        let triggers = pad_axes_from_native(&pad(&[(axis::LTRIGGER, 0.4), (axis::RTRIGGER, 1.0)], 0.0));
        assert_eq!(sample(&triggers, GamepadAxis::LeftTrigger), Some(0.4));
        assert_eq!(sample(&triggers, GamepadAxis::RightTrigger), Some(1.0));
        let pedals = pad_axes_from_native(&pad(&[(axis::BRAKE, 0.7), (axis::GAS, 0.2)], 0.0));
        assert_eq!(
            sample(&pedals, GamepadAxis::LeftTrigger),
            Some(0.7),
            "AXIS_BRAKE is the left trigger"
        );
        assert_eq!(
            sample(&pedals, GamepadAxis::RightTrigger),
            Some(0.2),
            "AXIS_GAS is the right trigger"
        );
        // A pad reporting both: the larger pull wins, out-of-range values clamp.
        let both = pad_axes_from_native(&pad(
            &[
                (axis::LTRIGGER, 0.1),
                (axis::BRAKE, 0.6),
                (axis::RTRIGGER, 1.3),
                (axis::GAS, -0.2),
            ],
            0.0,
        ));
        assert_eq!(sample(&both, GamepadAxis::LeftTrigger), Some(0.6));
        assert_eq!(sample(&both, GamepadAxis::RightTrigger), Some(1.0));
    }

    #[test]
    fn hat_axes_map_to_the_dpad_axes_with_y_up() {
        let hat = pad_axes_from_native(&pad(&[(axis::HAT_X, -1.0), (axis::HAT_Y, -1.0)], 0.0));
        assert_eq!(sample(&hat, GamepadAxis::DPadX), Some(-1.0));
        assert_eq!(
            sample(&hat, GamepadAxis::DPadY),
            Some(1.0),
            "HAT_Y up (−) reads +"
        );
    }

    #[test]
    fn readings_inside_the_device_flat_are_zero_and_sticks_clamp() {
        let samples = pad_axes_from_native(&pad(
            &[(axis::X, 0.04), (axis::Y, -0.03), (axis::Z, 1.2), (axis::RZ, 0.2)],
            0.05,
        ));
        assert_eq!(sample(&samples, GamepadAxis::LeftStickX), Some(0.0));
        assert_eq!(sample(&samples, GamepadAxis::LeftStickY), Some(0.0));
        assert_eq!(
            sample(&samples, GamepadAxis::RightStickX),
            Some(1.0),
            "past the stop clamps"
        );
        assert_eq!(sample(&samples, GamepadAxis::RightStickY), Some(-0.2));
    }

    #[test]
    fn a_device_without_axes_yields_no_samples() {
        assert!(pad_axes_from_native(&pad(&[], 0.0)).is_empty());
        // One half of a stick pair is not a stick.
        assert!(pad_axes_from_native(&pad(&[(axis::X, 0.5)], 0.0)).is_empty());
    }
}
