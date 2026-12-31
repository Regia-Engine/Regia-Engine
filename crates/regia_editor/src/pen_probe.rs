// SPDX-License-Identifier: MIT OR Apache-2.0
// Ported from TextureCraft (https://github.com/storytold/texturecraft, commit 9db7c11ba5a51955e6b9b9c6edd4d42064510af7),
// apps/texturecraft/src/xwayland_pen.rs (`has_pen`, `bit_set`, `pen_needs_xwayland`).
// Copyright (c) ArtCraft Team and the TextureCraft contributors.
// Adapted from PhotoCraft (https://github.com/storytold/photocraft, commit 830316b7),
// apps/photocraft/src/tablet.rs. Copyright (c) 2026 ArtCraft Team and the PhotoCraft contributors.
// Licensed under the MIT License or the Apache License, Version 2.0, at your option
// (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Whether a Linux pen should open the window through Xwayland.
//!
//! winit 0.30 does not bind the Wayland tablet protocol, so a compositor that only delivers a pen
//! to clients of that protocol sends the native window nothing from the pen. Xwayland serves the
//! pen as a pointer. This module decides that case from the environment and from
//! `/proc/bus/input/devices`. It does not open an X11 socket and does not change the window
//! backend: a non-empty `DISPLAY` counts as ready.

/// Set, and not `0`, to keep the native Wayland backend while a pen is attached.
pub const NATIVE_WAYLAND_VARIABLE: &str = "REGIA_NATIVE_WAYLAND";

/// `BTN_TOOL_PEN` (linux/input-event-codes.h).
#[cfg(any(target_os = "linux", test))]
const BTN_TOOL_PEN: u32 = 0x140;
/// `ABS_X` (linux/input-event-codes.h).
#[cfg(any(target_os = "linux", test))]
const ABS_X: u32 = 0x00;
/// `ABS_Y` (linux/input-event-codes.h).
#[cfg(any(target_os = "linux", test))]
const ABS_Y: u32 = 0x01;

/// `true` when `/proc/bus/input/devices` lists a pen. Other platforms return `false`.
#[must_use]
pub fn pen_attached() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/bus/input/devices").is_ok_and(|devices| has_pen(&devices))
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// `true` when a pen is attached on a Wayland desktop, native Wayland was not requested, and
/// `DISPLAY` is set. The display name is not checked with an X11 handshake.
#[must_use]
pub fn opens_through_xwayland() -> bool {
    let var = |name: &str| std::env::var(name).ok();
    pen_needs_xwayland(var, pen_attached(), |display| !display.is_empty())
}

/// The decision behind [`opens_through_xwayland`].
///
/// `var` reads an environment variable. `pen` reports whether a pen is attached. `xwayland_ready`
/// receives `DISPLAY` and reports whether that server can host the window. The pen and readiness
/// probes run only when a Wayland display is set and native Wayland was not requested.
pub fn pen_needs_xwayland(
    var: impl Fn(&str) -> Option<String>,
    pen: bool,
    xwayland_ready: impl FnOnce(&str) -> bool,
) -> bool {
    let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
    let wayland = set("WAYLAND_DISPLAY") || set("WAYLAND_SOCKET");
    let keeps_wayland = var(NATIVE_WAYLAND_VARIABLE).is_some_and(|value| !value.is_empty() && value != "0");
    wayland
        && !keeps_wayland
        && var("DISPLAY")
            .filter(|display| !display.is_empty())
            .is_some_and(|display| pen && xwayland_ready(&display))
}

/// A pen's `B: KEY=` bitmap has `BTN_TOOL_PEN` and its `B: ABS=` bitmap has `ABS_X` and `ABS_Y`.
#[cfg(any(target_os = "linux", test))]
fn has_pen(devices: &str) -> bool {
    devices.split("\n\n").any(|device| {
        let bitmap = |name: &str| device.lines().find_map(|line| line.strip_prefix(name));
        bitmap("B: KEY=").is_some_and(|keys| bit_set(keys, BTN_TOOL_PEN))
            && bitmap("B: ABS=").is_some_and(|axes| bit_set(axes, ABS_X) && bit_set(axes, ABS_Y))
    })
}

/// Bit `bit` of a `/proc/bus/input/devices` bitmap: hex words of the kernel's `long`, most
/// significant first. A short or malformed bitmap has the bit clear.
#[cfg(any(target_os = "linux", test))]
fn bit_set(bitmap: &str, bit: u32) -> bool {
    let word_bits = usize::BITS;
    let word = usize::try_from(bit / word_bits).unwrap_or(usize::MAX);
    bitmap
        .split_whitespace()
        .rev()
        .nth(word)
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        .is_some_and(|value| (value >> (bit % word_bits)) & 1 == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOUCHPAD: &str =
        "N: Name=\"SYNA2B33:00 06CB:CE26 Touchpad\"\nB: KEY=e520 10000 0 0 0 0\nB: ABS=2e0800000000003\n";
    const PEN: &str = "N: Name=\"Wacom Intuos Pro M Pen\"\nB: KEY=1c03 0 0 0 0 0\nB: ABS=1000f000003\n";
    const VIRTUAL_KEYBOARD: &str = "N: Name=\"RustDesk UInput Keyboard\"\nB: EV=20013\nB: KEY=ffffffffff 0 7ffffff000301ff 1000f7fffffff 7fe001fffff000f 7ffffffffffffff ffffffff0003fdff 7fff8fff00ff03ff 1ffffffffffff07 ffffffffffffffff ffffffffffefffff fffffffffffffffe\n";

    #[test]
    fn a_pen_is_a_device_with_the_pen_key_and_absolute_axes() {
        assert!(has_pen(&format!("{TOUCHPAD}\n{PEN}")));
        assert!(!has_pen(TOUCHPAD), "a touchpad is no pen");
        assert!(
            !has_pen(&format!("{VIRTUAL_KEYBOARD}\n{TOUCHPAD}")),
            "a keyboard claiming the pen key has no pen axes"
        );
        assert!(
            !has_pen("B: KEY=zz 0 0 0 0 0\nB: ABS=3\n"),
            "a malformed bitmap is no pen"
        );
    }

    #[test]
    fn a_pen_on_wayland_opens_the_window_through_xwayland() {
        fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_string())
            }
        }
        const WAYLAND: &[(&str, &str)] = &[("WAYLAND_DISPLAY", "wayland-0"), ("DISPLAY", ":0")];

        assert!(pen_needs_xwayland(env(WAYLAND), true, |display| display == ":0"));
        assert!(!pen_needs_xwayland(env(WAYLAND), false, |_| true), "no pen");
        assert!(
            !pen_needs_xwayland(env(WAYLAND), true, |_| false),
            "display not ready"
        );
        assert!(
            !pen_needs_xwayland(env(&[("WAYLAND_DISPLAY", "wayland-0")]), true, |_| true),
            "no display"
        );
        assert!(
            !pen_needs_xwayland(
                env(&[
                    ("WAYLAND_DISPLAY", "wayland-0"),
                    ("DISPLAY", ":0"),
                    (NATIVE_WAYLAND_VARIABLE, "1"),
                ]),
                true,
                |_| true,
            ),
            "kept on native wayland"
        );
        assert!(pen_needs_xwayland(
            env(&[
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("DISPLAY", ":0"),
                (NATIVE_WAYLAND_VARIABLE, "0"),
            ]),
            true,
            |_| true,
        ));
        assert!(
            !pen_needs_xwayland(env(&[("DISPLAY", ":0")]), true, |_| true),
            "already on x11"
        );
    }
}
