// SPDX-License-Identifier: MPL-2.0
//! Game controllers on iOS (spec 140 § 6.3, ADR-10925): Apple's GameController framework through
//! `objc2-game-controller`, behind a platform-neutral seam.
//!
//! gilrs compiles on iOS but finds no pads there. The iOS backend polls `GCController.controllers`
//! once per frame in `PreUpdate` on the main thread (the framework's objects are main-thread
//! objects), reads each controller's `GCExtendedGamepad` profile into a [`GamepadSnapshot`], and
//! hands the frame's snapshots to a [`GamepadSnapshotTracker`]. The tracker is plain Rust: it
//! assigns ids, diffs against the previous frame and produces the same `regia_platform` gamepad
//! messages every other backend writes, which [`crate::gamepad::update_gamepads`] drains into
//! [`crate::Gamepads`]. Tests on any platform drive the tracker with snapshots (IOS-15, Linux half).
//!
//! Connection is seen by polling (a controller that appears in the list is connected, one that
//! leaves it is disconnected), which is what the `GCControllerDidConnect` / `DidDisconnect`
//! notifications announce; polling needs no observer and cannot miss an edge between frames.
//!
//! Layout (Apple's extended gamepad → the standard layout of `regia_platform::GamepadButton`):
//! A/B/X/Y are South/East/West/North by position; shoulders and triggers map by side; the
//! thumbstick buttons are `LeftStick`/`RightStick`; menu is `Start`, options `Select` and home
//! `Mode`. Stick and D-pad Y are up-positive in the framework, which is Regia's convention, so
//! nothing is flipped. Triggers are `0..1` analog.

use std::collections::BTreeMap;

use regia_platform::{
    ButtonState, GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged, GamepadConnected,
    GamepadDisconnected,
};

use crate::gamepad::BUTTON_THRESHOLD;

/// One controller's extended-gamepad profile, as read in one frame. Values are the framework's:
/// buttons `0..1`, stick and D-pad axes `-1..1` with Y up.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExtendedGamepadState {
    /// Left thumbstick (x right, y up).
    pub left_stick: (f32, f32),
    /// Right thumbstick (x right, y up).
    pub right_stick: (f32, f32),
    /// D-pad (x right, y up).
    pub dpad: (f32, f32),
    /// `buttonA` (bottom face button).
    pub button_a: f32,
    /// `buttonB` (right face button).
    pub button_b: f32,
    /// `buttonX` (left face button).
    pub button_x: f32,
    /// `buttonY` (top face button).
    pub button_y: f32,
    /// `leftShoulder`.
    pub left_shoulder: f32,
    /// `rightShoulder`.
    pub right_shoulder: f32,
    /// `leftTrigger` (analog).
    pub left_trigger: f32,
    /// `rightTrigger` (analog).
    pub right_trigger: f32,
    /// `leftThumbstickButton`; `None` on a controller without one.
    pub left_stick_button: Option<f32>,
    /// `rightThumbstickButton`; `None` on a controller without one.
    pub right_stick_button: Option<f32>,
    /// `buttonMenu`.
    pub button_menu: f32,
    /// `buttonOptions`; `None` on a controller without one.
    pub button_options: Option<f32>,
    /// `buttonHome`; `None` when the controller has none or the system keeps it.
    pub button_home: Option<f32>,
}

impl ExtendedGamepadState {
    /// Every standard-layout button this state reports, with its value. The D-pad directions
    /// come from the D-pad axes (the positive or negative half).
    #[must_use]
    pub fn buttons(&self) -> Vec<(GamepadButton, f32)> {
        let (dx, dy) = self.dpad;
        let mut buttons = vec![
            (GamepadButton::South, self.button_a),
            (GamepadButton::East, self.button_b),
            (GamepadButton::West, self.button_x),
            (GamepadButton::North, self.button_y),
            (GamepadButton::LeftShoulder, self.left_shoulder),
            (GamepadButton::RightShoulder, self.right_shoulder),
            (GamepadButton::LeftTrigger, self.left_trigger),
            (GamepadButton::RightTrigger, self.right_trigger),
            (GamepadButton::DPadUp, dy.max(0.0)),
            (GamepadButton::DPadDown, (-dy).max(0.0)),
            (GamepadButton::DPadLeft, (-dx).max(0.0)),
            (GamepadButton::DPadRight, dx.max(0.0)),
            (GamepadButton::Start, self.button_menu),
        ];
        let optional = [
            (GamepadButton::LeftStick, self.left_stick_button),
            (GamepadButton::RightStick, self.right_stick_button),
            (GamepadButton::Select, self.button_options),
            (GamepadButton::Mode, self.button_home),
        ];
        buttons.extend(optional.into_iter().filter_map(|(b, v)| v.map(|v| (b, v))));
        buttons
    }

    /// Every standard-layout axis with its value.
    #[must_use]
    pub fn axes(&self) -> [(GamepadAxis, f32); 8] {
        [
            (GamepadAxis::LeftStickX, self.left_stick.0),
            (GamepadAxis::LeftStickY, self.left_stick.1),
            (GamepadAxis::RightStickX, self.right_stick.0),
            (GamepadAxis::RightStickY, self.right_stick.1),
            (GamepadAxis::LeftTrigger, self.left_trigger),
            (GamepadAxis::RightTrigger, self.right_trigger),
            (GamepadAxis::DPadX, self.dpad.0),
            (GamepadAxis::DPadY, self.dpad.1),
        ]
    }
}

/// One connected controller in one frame.
#[derive(Debug, Clone, PartialEq)]
pub struct GamepadSnapshot {
    /// Identity of the native controller object while it stays connected (the backend uses the
    /// object's address, which it keeps alive). Never shown to games.
    pub key: u64,
    /// The controller's vendor name (`GCController.vendorName`), or a placeholder.
    pub name: String,
    /// Its extended-gamepad state; `None` for a controller without that profile (a Siri Remote,
    /// a micro gamepad), which stays connected but sends no input.
    pub extended: Option<ExtendedGamepadState>,
}

/// The `regia_platform` gamepad messages one frame of snapshots produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SnapshotMessages {
    /// New controllers, in snapshot order.
    pub connected: Vec<GamepadConnected>,
    /// Controllers that left the list.
    pub disconnected: Vec<GamepadDisconnected>,
    /// Button values that changed (all of them, for a controller connected this frame).
    pub buttons: Vec<GamepadButtonChanged>,
    /// Axis values that changed (all of them, for a controller connected this frame).
    pub axes: Vec<GamepadAxisChanged>,
}

/// First device id the iOS backend gives out. Ids are never reused within a process.
pub const FIRST_IOS_GAMEPAD_ID: u64 = 1;

/// Turns each frame's [`GamepadSnapshot`]s into gamepad messages: a stable device id per native
/// controller while it is connected (a reconnect is a new id, like a new `GCController` object),
/// and only the values that changed since the previous frame.
#[derive(Debug, Clone)]
pub struct GamepadSnapshotTracker {
    /// Native key → (device id, last state).
    live: BTreeMap<u64, (u64, Option<ExtendedGamepadState>)>,
    next_id: u64,
}

impl Default for GamepadSnapshotTracker {
    fn default() -> Self {
        Self {
            live: BTreeMap::new(),
            next_id: FIRST_IOS_GAMEPAD_ID,
        }
    }
}

impl GamepadSnapshotTracker {
    /// The device id of the controller with native `key`, while it is connected.
    #[must_use]
    pub fn device_id(&self, key: u64) -> Option<u64> {
        self.live.get(&key).map(|(id, _)| *id)
    }

    /// Controllers connected after the last [`Self::update`].
    #[must_use]
    pub fn connected(&self) -> usize {
        self.live.len()
    }

    /// Folds one frame's snapshots in and returns the messages for it. A key listed twice in
    /// one frame counts once (the first entry).
    pub fn update(&mut self, snapshots: &[GamepadSnapshot]) -> SnapshotMessages {
        let mut out = SnapshotMessages::default();
        let mut seen: Vec<u64> = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            if seen.contains(&snapshot.key) {
                continue;
            }
            seen.push(snapshot.key);
            let (device, previous) = match self.live.get(&snapshot.key) {
                Some(&(device, previous)) => (device, Some(previous)),
                None => {
                    let device = self.next_id;
                    self.next_id += 1;
                    out.connected.push(GamepadConnected {
                        device,
                        name: if snapshot.name.is_empty() {
                            "game controller".to_owned()
                        } else {
                            snapshot.name.clone()
                        },
                    });
                    (device, None)
                }
            };
            if let Some(state) = snapshot.extended {
                // A controller seen for the first time (or one whose profile just appeared)
                // reports every value; later frames only the changes.
                let before = previous.flatten();
                let old_buttons: BTreeMap<GamepadButton, f32> = before
                    .map(|b| b.buttons().into_iter().collect())
                    .unwrap_or_default();
                for (button, value) in state.buttons() {
                    let value = sanitize(value).clamp(0.0, 1.0);
                    if old_buttons.get(&button).map(|v| sanitize(*v).clamp(0.0, 1.0)) != Some(value) {
                        out.buttons.push(GamepadButtonChanged {
                            device,
                            button,
                            state: if value > BUTTON_THRESHOLD {
                                ButtonState::Pressed
                            } else {
                                ButtonState::Released
                            },
                            value,
                        });
                    }
                }
                let old_axes: BTreeMap<GamepadAxis, f32> =
                    before.map(|b| b.axes().into_iter().collect()).unwrap_or_default();
                for (axis, value) in state.axes() {
                    let value = sanitize(value).clamp(-1.0, 1.0);
                    if old_axes.get(&axis).map(|v| sanitize(*v).clamp(-1.0, 1.0)) != Some(value) {
                        out.axes.push(GamepadAxisChanged { device, axis, value });
                    }
                }
            }
            self.live.insert(snapshot.key, (device, snapshot.extended));
        }
        let gone: Vec<u64> = self
            .live
            .keys()
            .copied()
            .filter(|key| !seen.contains(key))
            .collect();
        for key in gone {
            if let Some((device, _)) = self.live.remove(&key) {
                out.disconnected.push(GamepadDisconnected { device });
            }
        }
        out
    }
}

/// A non-finite reading (a framework glitch) reads as 0.
fn sanitize(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

#[cfg(target_os = "ios")]
pub(crate) use backend::poll_ios_gamepads;

// Objective-C calls into GameController through the objc2 bindings, which mark them `unsafe`;
// every site states why it is sound (docs/04-conventions.md § 5, ADR-10925).
#[cfg(target_os = "ios")]
#[allow(unsafe_code)]
mod backend {
    //! The GameController framework half: reads `GCController.controllers` into snapshots.

    use objc2::rc::Retained;
    use objc2_game_controller::{
        GCController, GCControllerAxisInput, GCControllerButtonInput, GCControllerDirectionPad, GCDevice,
        GCExtendedGamepad,
    };
    use regia_app::prelude::*;
    use regia_platform::{GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, GamepadDisconnected};

    use super::{ExtendedGamepadState, GamepadSnapshot, GamepadSnapshotTracker};

    /// The controllers seen last frame, kept alive so their addresses stay unique keys, and the
    /// tracker. A non-send resource: the framework's objects belong to the main thread.
    #[derive(Default)]
    pub(crate) struct IosGamepadBackend {
        held: Vec<Retained<GCController>>,
        tracker: GamepadSnapshotTracker,
    }

    fn axis(input: &GCControllerAxisInput) -> f32 {
        // SAFETY: a property read on a framework object the caller holds, on the main thread.
        unsafe { input.value() }
    }

    fn button(input: &GCControllerButtonInput) -> f32 {
        // SAFETY: as `axis`.
        unsafe { input.value() }
    }

    fn pad(input: &GCControllerDirectionPad) -> (f32, f32) {
        // SAFETY: as `axis`; the pad's axis inputs are non-null properties.
        unsafe { (axis(&input.xAxis()), axis(&input.yAxis())) }
    }

    fn read_extended(gamepad: &GCExtendedGamepad) -> ExtendedGamepadState {
        // SAFETY: property reads on a framework object the caller holds, on the main thread. The
        // optional buttons are nullable properties and come back as `Option`.
        unsafe {
            ExtendedGamepadState {
                left_stick: pad(&gamepad.leftThumbstick()),
                right_stick: pad(&gamepad.rightThumbstick()),
                dpad: pad(&gamepad.dpad()),
                button_a: button(&gamepad.buttonA()),
                button_b: button(&gamepad.buttonB()),
                button_x: button(&gamepad.buttonX()),
                button_y: button(&gamepad.buttonY()),
                left_shoulder: button(&gamepad.leftShoulder()),
                right_shoulder: button(&gamepad.rightShoulder()),
                left_trigger: button(&gamepad.leftTrigger()),
                right_trigger: button(&gamepad.rightTrigger()),
                left_stick_button: gamepad.leftThumbstickButton().as_deref().map(button),
                right_stick_button: gamepad.rightThumbstickButton().as_deref().map(button),
                button_menu: button(&gamepad.buttonMenu()),
                button_options: gamepad.buttonOptions().as_deref().map(button),
                button_home: gamepad.buttonHome().as_deref().map(button),
            }
        }
    }

    /// `PreUpdate` (set [`crate::InputSet::Backends`]), main thread: polls the connected
    /// controllers and writes the gamepad messages for what changed.
    pub(crate) fn poll_ios_gamepads(
        mut backend: NonSendMut<IosGamepadBackend>,
        mut connected: MessageWriter<GamepadConnected>,
        mut disconnected: MessageWriter<GamepadDisconnected>,
        mut buttons: MessageWriter<GamepadButtonChanged>,
        mut axes: MessageWriter<GamepadAxisChanged>,
    ) {
        let _span = tracing::trace_span!(target: "regia_input", "poll_ios_gamepads").entered();
        // SAFETY: a class property read on the main thread (this system is non-send).
        let controllers = unsafe { GCController::controllers() };
        let held: Vec<Retained<GCController>> = controllers.to_vec();
        let snapshots: Vec<GamepadSnapshot> = held
            .iter()
            .map(|controller| {
                // SAFETY: property reads on a controller the array (and `held`) keeps alive.
                let (name, extended) = unsafe {
                    (
                        controller.vendorName().map(|n| n.to_string()).unwrap_or_default(),
                        controller.extendedGamepad().as_deref().map(read_extended),
                    )
                };
                GamepadSnapshot {
                    key: Retained::as_ptr(controller) as usize as u64,
                    name,
                    extended,
                }
            })
            .collect();
        let messages = backend.tracker.update(&snapshots);
        // The previous frame's controllers are released only now, so a disconnected
        // controller's address cannot be reused by a new one within the same diff.
        backend.held = held;
        connected.write_batch(messages.connected);
        disconnected.write_batch(messages.disconnected);
        buttons.write_batch(messages.buttons);
        axes.write_batch(messages.axes);
    }
}

#[cfg(target_os = "ios")]
pub(crate) use backend::IosGamepadBackend;

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::prelude::*;

    fn pad(key: u64, state: ExtendedGamepadState) -> GamepadSnapshot {
        GamepadSnapshot {
            key,
            name: format!("pad {key}"),
            extended: Some(state),
        }
    }

    /// IOS-15 (Linux half): every extended-gamepad element lands on its standard-layout button
    /// or axis, read back through `update_gamepads` into `Gamepads`.
    #[test]
    fn every_extended_gamepad_element_maps_to_the_standard_layout() {
        let state = ExtendedGamepadState {
            left_stick: (0.25, 0.5),
            right_stick: (-0.75, -1.0),
            dpad: (1.0, -1.0),
            button_a: 1.0,
            button_b: 0.9,
            button_x: 0.8,
            button_y: 0.7,
            left_shoulder: 0.6,
            right_shoulder: 0.55,
            left_trigger: 0.3,
            right_trigger: 0.95,
            left_stick_button: Some(1.0),
            right_stick_button: Some(1.0),
            button_menu: 1.0,
            button_options: Some(1.0),
            button_home: Some(1.0),
        };
        let mut tracker = GamepadSnapshotTracker::default();
        let messages = tracker.update(&[pad(0xA0, state)]);
        assert_eq!(messages.connected.len(), 1);
        let device = messages.connected[0].device;

        let mut app = App::new();
        app.add_plugins(crate::InputPlugin::default());
        {
            let world = app.world_mut();
            for m in messages.connected {
                world.write_message(m);
            }
            for m in messages.buttons {
                world.write_message(m);
            }
            for m in messages.axes {
                world.write_message(m);
            }
        }
        app.update();
        let gamepads = app.world().resource::<crate::Gamepads>();
        let p = gamepads.pad(device).expect("connected");
        assert_eq!(p.name, "pad 160");
        let expect_buttons = [
            (GamepadButton::South, 1.0),
            (GamepadButton::East, 0.9),
            (GamepadButton::West, 0.8),
            (GamepadButton::North, 0.7),
            (GamepadButton::LeftShoulder, 0.6),
            (GamepadButton::RightShoulder, 0.55),
            (GamepadButton::LeftTrigger, 0.3),
            (GamepadButton::RightTrigger, 0.95),
            (GamepadButton::LeftStick, 1.0),
            (GamepadButton::RightStick, 1.0),
            (GamepadButton::DPadUp, 0.0),
            (GamepadButton::DPadDown, 1.0),
            (GamepadButton::DPadLeft, 0.0),
            (GamepadButton::DPadRight, 1.0),
            (GamepadButton::Start, 1.0),
            (GamepadButton::Select, 1.0),
            (GamepadButton::Mode, 1.0),
        ];
        assert_eq!(expect_buttons.len(), 17, "the whole standard layout");
        for (b, v) in expect_buttons {
            assert_eq!(p.button_value(b), v, "{b:?}");
        }
        assert!(p.pressed(GamepadButton::RightTrigger) && !p.pressed(GamepadButton::LeftTrigger));
        let expect_axes = [
            (GamepadAxis::LeftStickX, 0.25),
            (GamepadAxis::LeftStickY, 0.5),
            (GamepadAxis::RightStickX, -0.75),
            (GamepadAxis::RightStickY, -1.0),
            (GamepadAxis::LeftTrigger, 0.3),
            (GamepadAxis::RightTrigger, 0.95),
            (GamepadAxis::DPadX, 1.0),
            (GamepadAxis::DPadY, -1.0),
        ];
        for (a, v) in expect_axes {
            assert_eq!(p.axis(a), v, "{a:?} (Y stays up-positive)");
        }
    }

    /// IOS-15: ids are stable while a controller stays connected, a disconnect frees the pad, and
    /// a reconnect (a new native object) gets a new id; ids are never reused.
    #[test]
    fn connect_and_disconnect_ids_are_stable() {
        let mut tracker = GamepadSnapshotTracker::default();
        let a = pad(1, ExtendedGamepadState::default());
        let b = pad(2, ExtendedGamepadState::default());
        let first = tracker.update(&[a.clone(), b.clone()]);
        let ids: Vec<u64> = first.connected.iter().map(|c| c.device).collect();
        assert_eq!(ids, [FIRST_IOS_GAMEPAD_ID, FIRST_IOS_GAMEPAD_ID + 1]);
        for _ in 0..3 {
            let again = tracker.update(&[b.clone(), a.clone()]);
            assert_eq!(again, SnapshotMessages::default(), "nothing changed: no messages");
        }
        assert_eq!(tracker.device_id(1), Some(ids[0]));
        assert_eq!(tracker.device_id(2), Some(ids[1]));

        let gone = tracker.update(std::slice::from_ref(&b));
        assert_eq!(gone.disconnected, [GamepadDisconnected { device: ids[0] }]);
        assert_eq!((tracker.device_id(1), tracker.connected()), (None, 1));

        let back = tracker.update(&[b.clone(), a.clone()]);
        assert_eq!(back.connected.len(), 1);
        assert_eq!(
            back.connected[0].device,
            FIRST_IOS_GAMEPAD_ID + 2,
            "a reconnect is a new id"
        );
        assert_eq!(tracker.device_id(2), Some(ids[1]), "the other pad kept its id");

        let all_gone = tracker.update(&[]);
        assert_eq!(all_gone.disconnected.len(), 2);
        assert_eq!(tracker.connected(), 0);
    }

    /// Only changes are sent after the first frame; button edges follow the threshold; a
    /// non-finite reading and out-of-range values are cleaned; a profile-less controller is
    /// connected but silent; a duplicate key in one frame counts once.
    #[test]
    fn later_frames_send_only_changes() {
        let mut tracker = GamepadSnapshotTracker::default();
        let mut state = ExtendedGamepadState::default();
        let first = tracker.update(&[pad(7, state)]);
        assert_eq!(first.buttons.len(), 13, "every always-present button, once");
        assert_eq!(first.axes.len(), 8);

        state.button_a = 0.6;
        state.left_stick = (f32::NAN, 2.0);
        let next = tracker.update(&[pad(7, state), pad(7, ExtendedGamepadState::default())]);
        assert_eq!(next.connected, []);
        assert_eq!(next.buttons.len(), 1);
        assert_eq!(next.buttons[0].button, GamepadButton::South);
        assert_eq!(next.buttons[0].state, ButtonState::Pressed);
        let axes: Vec<_> = next.axes.iter().map(|a| (a.axis, a.value)).collect();
        assert_eq!(
            axes,
            [(GamepadAxis::LeftStickY, 1.0)],
            "NaN reads 0 (unchanged), 2.0 clamps"
        );

        state.button_a = 0.4;
        let released = tracker.update(&[pad(7, state)]);
        assert_eq!(released.buttons[0].state, ButtonState::Released);

        let remote = GamepadSnapshot {
            key: 8,
            name: String::new(),
            extended: None,
        };
        let silent = tracker.update(&[pad(7, state), remote]);
        assert_eq!(silent.connected[0].name, "game controller");
        assert!(silent.buttons.is_empty() && silent.axes.is_empty());
    }
}
