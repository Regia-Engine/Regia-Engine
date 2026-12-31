// SPDX-License-Identifier: MPL-2.0
//! Gamepad state (`docs/specs/11-platform-and-input.md` § 6): the [`Gamepads`] resource, the
//! `PreUpdate` system that fills it from the platform's raw gamepad messages, and the platform
//! backends that produce those messages — gilrs on desktop, evdev on FreeBSD, android-activity events
//! plus `InputManager` JNI on Android.
//!
//! Backends are deliberately message-driven: `poll_pads` / `poll_android_gamepads` translate
//! native events into `regia_platform` messages, and [`update_gamepads`] drains them. Tests
//! (and the agent protocol) can drive gamepads by writing the same messages, no hardware needed.
//!
//! Axis convention (see `regia_platform::GamepadAxis`): x = right, **y = up**; the Android
//! backend flips the OS's down-positive Y.

use std::collections::BTreeMap;
#[cfg(any(
    all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))),
    target_os = "android",
    test
))]
use std::collections::BTreeSet;
use std::time::Duration;

use regia_app::prelude::*;
#[cfg(any(
    all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))),
    target_os = "android",
    test
))]
use regia_platform::ButtonState;
use regia_platform::{
    GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged, GamepadConnected,
    GamepadDisconnected, GamepadMotion, RumbleRequest,
};

use crate::device::LastUsedDevice;

/// Announcements for devices absent from the engine's connected set.
#[cfg(any(
    all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))),
    test
))]
fn missing_gamepads<T>(
    gamepads: &Gamepads,
    devices: impl IntoIterator<Item = (u64, T)>,
    name_of: impl Fn(&T) -> &str,
) -> Vec<GamepadConnected> {
    devices
        .into_iter()
        .filter(|(id, _)| !gamepads.pads.contains_key(id))
        .map(|(device, name)| GamepadConnected {
            device,
            name: name_of(&name).to_string(),
        })
        .collect()
}

/// The value above which an analog button counts as "pressed" ([`Gamepads::pressed`]).
pub const BUTTON_THRESHOLD: f32 = 0.5;

/// Most rumble requests [`Gamepads`] keeps queued for the backend (the oldest are dropped first).
/// A backend drains the queue every frame; without one (the `devices`-less server build) it
/// would otherwise grow for the life of the process.
pub const MAX_QUEUED_RUMBLE: usize = 64;

/// State of one gamepad button: analog value plus this-frame edges.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PadButton {
    /// Analog magnitude, 0..1 (triggers are analog; digital buttons are 0 or 1).
    pub value: f32,
    /// The button crossed [`BUTTON_THRESHOLD`] downwards→upwards this frame.
    pub just_pressed: bool,
    /// The button crossed back below the threshold this frame.
    pub just_released: bool,
}

/// Where a pad's standard-layout names come from ([`PadInfo::mapping`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PadMapping {
    /// The backend has not described the device (tests, forwarded pads, Android, iOS and web).
    #[default]
    Unreported,
    /// A gamepad mapping database entry names the device's elements.
    Database,
    /// No database entry: the OS driver's own layout names what it can. Unnamed elements arrive
    /// as [`GamepadAxis::Raw`] / [`GamepadButton::Raw`].
    Driver,
    /// Neither a database entry nor a driver layout: every element arrives raw.
    Unmapped,
}

impl PadMapping {
    /// The lowercase name used by `input.joysticks`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreported => "unreported",
            Self::Database => "database",
            Self::Driver => "driver",
            Self::Unmapped => "unmapped",
        }
    }
}

/// What the backend reports about a connected device besides its name. Filled by the desktop
/// backend when the device connects ([`Gamepads::describe_pad`]).
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct PadInfo {
    /// Where the standard-layout names come from.
    pub mapping: PadMapping,
    /// The OS's own device name (`Pad::name` may be the mapping database's name instead).
    pub os_name: Option<String>,
    /// USB vendor id, when the OS reports it.
    pub vendor_id: Option<u16>,
    /// USB product id, when the OS reports it.
    pub product_id: Option<u16>,
    /// The native element code behind each named axis the mapping knows.
    pub axis_codes: BTreeMap<GamepadAxis, u32>,
    /// The native element code behind each named button the mapping knows.
    pub button_codes: BTreeMap<GamepadButton, u32>,
}

impl PadInfo {
    /// Info with `mapping` and nothing else reported.
    #[must_use]
    pub fn new(mapping: PadMapping) -> Self {
        Self {
            mapping,
            ..Self::default()
        }
    }
}

/// State of one connected gamepad.
#[derive(Debug, Clone, Default)]
pub struct Pad {
    /// Human-readable name as reported by the backend.
    pub name: String,
    /// Button state by button: standard-layout buttons, plus [`GamepadButton::Raw`] for elements
    /// no mapping names.
    pub buttons: BTreeMap<GamepadButton, PadButton>,
    /// Axis values by axis: standard-layout axes, plus [`GamepadAxis::Raw`] for elements no
    /// mapping names.
    pub axes: BTreeMap<GamepadAxis, f32>,
    /// The latest gyroscope reading; `None` until the pad sends one (a pad without a gyroscope
    /// never does).
    pub gyro: Option<PadGyro>,
    /// What the backend reported about the device. [`PadMapping::Unreported`] when it said nothing.
    pub info: PadInfo,
}

/// A pad's angular velocity, as the last frame's [`GamepadMotion`] samples left it.
///
/// The rates follow [`GamepadMotion`]: rad/s in the pad frame (x right, y far edge, z out of the
/// face); `yaw` is positive turning right, `pitch` positive when the far edge rises, `roll`
/// positive when the right side dips. A reading holds until the next sample.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PadGyro {
    /// Turn rate in rad/s, positive to the right.
    pub yaw: f32,
    /// Tilt rate in rad/s, positive when the far edge rises.
    pub pitch: f32,
    /// Roll rate in rad/s, positive when the right side dips.
    pub roll: f32,
    /// The unit direction away from the ground in the pad frame, when the source reports gravity.
    pub up: Option<[f32; 3]>,
}

impl PadGyro {
    /// The turn rate about the gravity-up axis in rad/s, positive to the right: the angular
    /// velocity `(pitch, roll, -yaw)` projected on [`PadGyro::up`] and negated, so a pad held at
    /// any tilt turns the view about the world's vertical. Falls back to the local `yaw` when no
    /// gravity direction is known.
    #[must_use]
    pub fn world_yaw(&self) -> f32 {
        match self.up {
            Some([x, y, z]) => -(self.pitch * x + self.roll * y - self.yaw * z),
            None => self.yaw,
        }
    }
}

impl Pad {
    /// The analog value of `button` (0 when the pad never reported it).
    pub fn button_value(&self, button: GamepadButton) -> f32 {
        self.buttons.get(&button).map_or(0.0, |b| b.value)
    }

    /// True while `button` is past [`BUTTON_THRESHOLD`].
    pub fn pressed(&self, button: GamepadButton) -> bool {
        self.button_value(button) > BUTTON_THRESHOLD
    }

    /// True on the frame `button` crossed the threshold downwards→upwards.
    pub fn just_pressed(&self, button: GamepadButton) -> bool {
        self.buttons.get(&button).is_some_and(|b| b.just_pressed)
    }

    /// True on the frame `button` crossed back below the threshold.
    pub fn just_released(&self, button: GamepadButton) -> bool {
        self.buttons.get(&button).is_some_and(|b| b.just_released)
    }

    /// The value of `axis` (0 when never reported).
    pub fn axis(&self, axis: GamepadAxis) -> f32 {
        self.axes.get(&axis).copied().unwrap_or(0.0)
    }

    /// True while the pad is connected.
    pub fn is_connected(&self) -> bool {
        !self.name.is_empty()
    }

    /// The axes no mapping names, as `(native code, value)`, in code order.
    pub fn raw_axes(&self) -> impl Iterator<Item = (u32, f32)> + '_ {
        self.axes
            .iter()
            .filter_map(|(axis, value)| axis.raw_code().map(|code| (code, *value)))
    }

    /// The buttons no mapping names, as `(native code, state)`, in code order.
    pub fn raw_buttons(&self) -> impl Iterator<Item = (u32, PadButton)> + '_ {
        self.buttons
            .iter()
            .filter_map(|(button, state)| button.raw_code().map(|code| (code, *state)))
    }
}

/// Every connected gamepad and its state, updated in `PreUpdate` (specs 11 § 6).
#[derive(Resource, Debug, Default)]
pub struct Gamepads {
    pub(crate) pads: BTreeMap<u64, Pad>,
    /// Rumble requests queued this frame; the active backend drains them after the device update.
    pub(crate) rumble: Vec<(u64, f32, Duration)>,
    /// The player's haptics intensity (ADR-2646): every queued strength is multiplied by it.
    /// `None` is full strength.
    rumble_scale: Option<f32>,
    /// Whether the desktop backend also reports every named element under its native code
    /// ([`Gamepads::set_raw_for_mapped`]).
    raw_for_mapped: bool,
    /// The per-pad gyro sums of the frame being folded (device, summed rates with the latest
    /// `up`, sample count), kept between frames so a pad streaming motion every frame allocates
    /// nothing in steady state.
    motion_scratch: Vec<(u64, PadGyro, f32)>,
}

impl Gamepads {
    /// The state of one pad, if connected.
    pub fn pad(&self, device: u64) -> Option<&Pad> {
        self.pads.get(&device).filter(|p| p.is_connected())
    }

    /// All connected pads, by device id.
    pub fn pads(&self) -> impl Iterator<Item = (u64, &Pad)> {
        self.pads
            .iter()
            .filter(|(_, p)| p.is_connected())
            .map(|(id, p)| (*id, p))
    }

    /// How many pads are connected.
    pub fn connected(&self) -> usize {
        self.pads().count()
    }

    /// The name of a connected pad.
    pub fn name(&self, device: u64) -> Option<&str> {
        self.pad(device).map(|p| p.name.as_str())
    }

    /// The first connected pad id (gamepads are usually played one at a time).
    pub fn first(&self) -> Option<u64> {
        self.pads().map(|(id, _)| id).next()
    }

    /// Whether `button` is pressed on `device`.
    pub fn pressed(&self, device: u64, button: GamepadButton) -> bool {
        self.pad(device).is_some_and(|p| p.pressed(button))
    }

    /// The first pad on which `button` crossed the threshold this frame.
    pub fn just_pressed(&self, button: GamepadButton) -> Option<u64> {
        self.pads()
            .find(|(_, p)| p.just_pressed(button))
            .map(|(id, _)| id)
    }

    /// The first pad on which `button` was released this frame.
    pub fn just_released(&self, button: GamepadButton) -> Option<u64> {
        self.pads()
            .find(|(_, p)| p.just_released(button))
            .map(|(id, _)| id)
    }

    /// The value of `axis` on `device` (0 if unknown).
    pub fn axis(&self, device: u64, axis: GamepadAxis) -> f32 {
        self.pad(device).map_or(0.0, |p| p.axis(axis))
    }

    /// Marks `device` connected under `name`.
    ///
    /// Device backends do this from [`GamepadConnected`]. A headless host with no backend, and
    /// tests, use this so [`Gamepads::pads`] yields the pad. An empty `name` leaves the pad
    /// disconnected ([`Pad::is_connected`]).
    pub fn connect_pad(&mut self, device: u64, name: impl Into<String>) {
        let pad = self.pads.entry(device).or_default();
        pad.name = name.into();
    }

    /// Rumble requests queued for the backend and not yet applied, oldest first.
    ///
    /// Each item is `(device id, strength 0..=1 after the haptics scale, duration)`.
    /// [`Gamepads::rumble`] appends here; a device backend drains the queue.
    #[must_use]
    pub fn queued_rumbles(&self) -> &[(u64, f32, Duration)] {
        &self.rumble
    }

    /// Queues a rumble on `device` with `strength` (0..1) for `duration`; the active backend
    /// applies it (fire and forget — rumble errors are logged, not returned). At most
    /// [`MAX_QUEUED_RUMBLE`] requests wait; the oldest are dropped first.
    pub fn rumble(&mut self, device: u64, strength: f32, duration: Duration) {
        let scale = self.rumble_scale();
        self.rumble
            .push((device, strength.clamp(0.0, 1.0) * scale, duration));
        self.trim_rumble();
    }

    /// Sets the player's haptics intensity (ADR-2646, an accessibility choice): `0` turns rumble
    /// off, `1` (the default) plays it as requested. Every later request, from [`Gamepads::rumble`]
    /// or a `RumbleRequest` message, is scaled by it. Clamped into `0..=1`; NaN reads as `1`.
    pub fn set_rumble_scale(&mut self, scale: f32) {
        let scale = if scale.is_nan() {
            1.0
        } else {
            scale.clamp(0.0, 1.0)
        };
        self.rumble_scale = (scale < 1.0).then_some(scale);
    }

    /// The haptics intensity in effect (`0..=1`, see [`Gamepads::set_rumble_scale`]).
    pub fn rumble_scale(&self) -> f32 {
        self.rumble_scale.unwrap_or(1.0)
    }

    /// Records what the backend knows about `device` ([`Pad::info`]). The info is dropped with
    /// the pad when it disconnects.
    pub fn describe_pad(&mut self, device: u64, info: PadInfo) {
        self.pads.entry(device).or_default().info = info;
    }

    /// When on, the desktop backend reports each named axis and button a second time under its
    /// native code ([`GamepadAxis::Raw`] / [`GamepadButton::Raw`]) with the value as the backend
    /// reports it, before trigger normalization. Off by default.
    pub fn set_raw_for_mapped(&mut self, on: bool) {
        self.raw_for_mapped = on;
    }

    /// Whether named elements are also reported by native code ([`Gamepads::set_raw_for_mapped`]).
    #[must_use]
    pub fn raw_for_mapped(&self) -> bool {
        self.raw_for_mapped
    }

    /// Drops the oldest queued rumble requests beyond [`MAX_QUEUED_RUMBLE`]: a build without a
    /// device backend (the server) never drains the queue.
    fn trim_rumble(&mut self) {
        let excess = self.rumble.len().saturating_sub(MAX_QUEUED_RUMBLE);
        if excess > 0 {
            self.rumble.drain(..excess);
        }
    }

    /// Test helper: pretend one axis of one pad has the given value.
    #[cfg(test)]
    pub(crate) fn set_axis_for_test(&mut self, device: u64, axis: GamepadAxis, value: f32) {
        let pad = self.pads.entry(device).or_default();
        pad.name = "test pad".into();
        pad.axes.insert(axis, value);
    }
}

/// `PreUpdate` (set [`crate::InputSet::Devices`]): drains the platform's raw gamepad messages
/// (including [`RumbleRequest`]s, which are queued for the backend) into the [`Gamepads`]
/// resource and tracks [`LastUsedDevice`]. The axis and motion readers share one tuple
/// parameter: both are continuous pad samples.
#[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
pub fn update_gamepads(
    mut gamepads: ResMut<Gamepads>,
    mut connected: MessageReader<GamepadConnected>,
    mut disconnected: MessageReader<GamepadDisconnected>,
    mut buttons: MessageReader<GamepadButtonChanged>,
    (mut axes, mut motion): (MessageReader<GamepadAxisChanged>, MessageReader<GamepadMotion>),
    mut rumble: MessageReader<RumbleRequest>,
    mut last_used: ResMut<LastUsedDevice>,
) {
    // Clear the edges of every pad; they are recomputed from this frame's messages below.
    for pad in gamepads.pads.values_mut() {
        for button in pad.buttons.values_mut() {
            button.just_pressed = false;
            button.just_released = false;
        }
    }
    for event in connected.read() {
        tracing::info!(target: "regia_input", "gamepad {} connected: {}", event.device, event.name);
        let pad = gamepads.pads.entry(event.device).or_default();
        pad.name = event.name.clone();
    }
    // The four message kinds carry no order between them, so a button or axis change in the
    // same batch as its pad's disconnect (unplug while playing) would recreate the pad with the
    // value stuck. Ids disconnected this frame take no button or axis update. A backend whose poll
    // saw the same id come back leaves that disconnect out (`settle_reconnects`).
    let mut gone: Vec<u64> = Vec::new();
    for event in disconnected.read() {
        tracing::info!(target: "regia_input", "gamepad {} disconnected", event.device);
        // Drop the entry: ids are only stable while connected (Android), so keeping a cleared
        // pad per id would grow the map and the per-frame edge-clearing walk.
        gamepads.pads.remove(&event.device);
        gone.push(event.device);
    }
    for event in buttons.read() {
        if gone.contains(&event.device) {
            continue;
        }
        last_used.gamepad(event.device);
        let pad = gamepads.pads.entry(event.device).or_default();
        if pad.name.is_empty() {
            // The backend knows the pad (it is sending events) but its Connected message has not
            // been processed yet (or was never sent); keep it usable with a placeholder name.
            pad.name = "gamepad".into();
        }
        let entry = pad.buttons.entry(event.button).or_default();
        let sample = if event.value.is_finite() { event.value } else { 0.0 };
        let was_past = entry.value > BUTTON_THRESHOLD;
        let now_past = sample > BUTTON_THRESHOLD;
        entry.value = sample.clamp(0.0, 1.0);
        entry.just_pressed |= now_past && !was_past;
        entry.just_released |= !now_past && was_past;
    }
    for event in axes.read() {
        if gone.contains(&event.device) {
            continue;
        }
        last_used.gamepad(event.device);
        let pad = gamepads.pads.entry(event.device).or_default();
        if pad.name.is_empty() {
            pad.name = "gamepad".into();
        }
        let sample = if event.value.is_finite() { event.value } else { 0.0 };
        pad.axes.insert(event.axis, sample.clamp(-1.0, 1.0));
    }
    apply_motion(&mut gamepads, motion.read(), &gone);
    let scale = gamepads.rumble_scale();
    for request in rumble.read() {
        gamepads
            .rumble
            .push((request.device, request.strength * scale, request.duration));
    }
    gamepads.trim_rumble();
}

/// Applies queued rumble requests through the desktop gilrs backend (fire and forget).
#[cfg(all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))))]
pub(crate) fn apply_rumble_gilrs(gilrs: &mut gilrs::Gilrs, requests: Vec<(u64, f32, Duration)>) {
    for (device, strength, duration) in requests {
        let ids = gilrs
            .gamepads()
            .filter(|(id, _)| usize::from(*id) == device as usize)
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        if ids.is_empty() {
            tracing::warn!(target: "regia_input", "rumble: gamepad {device} not connected");
            continue;
        }
        if !ids.iter().all(|id| gilrs.gamepad(*id).is_ff_supported()) {
            continue;
        }
        let magnitude = (strength.clamp(0.0, 1.0) * u16::MAX as f32).round() as u16;
        let ticks = gilrs::ff::Ticks::from_ms(duration.as_millis().min(u32::MAX as u128) as u32);
        let effect = gilrs::ff::EffectBuilder::new()
            .add_effect(gilrs::ff::BaseEffect {
                kind: gilrs::ff::BaseEffectType::Strong { magnitude },
                scheduling: gilrs::ff::Replay {
                    play_for: ticks,
                    ..Default::default()
                },
                envelope: Default::default(),
            })
            .gamepads(&ids)
            .finish(gilrs);
        match effect {
            Ok(effect) => {
                if let Err(err) = effect.play() {
                    tracing::warn!(target: "regia_input", "rumble play failed: {err}");
                }
            }
            Err(err) => tracing::warn!(target: "regia_input", "rumble setup failed: {err}"),
        }
    }
}

/// Applies queued rumble requests through the Android `InputDevice` vibrator.
#[cfg(target_os = "android")]
pub(crate) fn apply_rumble_android(gamepads: &mut Gamepads) {
    for (device, strength, duration) in std::mem::take(&mut gamepads.rumble) {
        if let Err(err) = regia_platform::gamepad_rumble(device as i32, strength, duration) {
            tracing::debug!(target: "regia_input", "gamepad {device} rumble: {err}");
        }
    }
}

/// One gamepad change read outside the input layer (by `PadReader` on desktop builds with the
/// `devices` feature): the same platform messages the input plugin's backend writes.
#[derive(Debug, Clone, PartialEq)]
pub enum PadEvent {
    /// A pad appeared.
    Connected(GamepadConnected),
    /// A pad went away.
    Disconnected(GamepadDisconnected),
    /// A button changed.
    Button(GamepadButtonChanged),
    /// An axis moved.
    Axis(GamepadAxisChanged),
}

// ---------------------------------------------------------------------------
// Desktop backend: gilrs (FreeBSD: `gamepad_evdev`)
// ---------------------------------------------------------------------------

#[cfg(all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))))]
mod gilrs_backend {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use crate::GamepadBackendState;
    use gilrs::{Axis, Button, EventType, Gilrs};
    use regia_platform::{GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, GamepadDisconnected};

    /// The gilrs context (not `Sync`, so it lives in the `World` as a non-send resource, inserted
    /// with [`install_context`] and read with `NonSendMut` so only the main thread touches it; a
    /// plain `Resource` would never be found by `NonSendMut`). `None` when gilrs could not
    /// initialise (no udev on this machine, headless test...): the gamepad layer then simply
    /// reports no pads. The `gilrs` handle is deliberately not part of this crate's public API
    /// (`docs/03` § 3: dependencies do not leak).
    #[derive(Default)]
    pub(crate) struct GilrsContext {
        gilrs: Option<Gilrs>,
        /// The latched trigger-axis range of every `(pad, axis)` the backend has seen
        /// ([`TriggerRange`]): backend state, owned here because only the poll loop updates it.
        trigger_ranges: std::collections::BTreeMap<(u64, GamepadAxis), TriggerRange>,
    }

    // How `InputDeviceStatus` reports this backend.
    #[cfg(not(target_arch = "wasm32"))]
    impl GilrsContext {
        /// The state after a successful [`Self::open`].
        pub(crate) const OPENED: GamepadBackendState = GamepadBackendState::Gilrs;
        /// The state after a failed [`Self::open`].
        pub(crate) const UNAVAILABLE: GamepadBackendState = GamepadBackendState::GilrsUnavailable;
        /// The state when a stage change carried the context in.
        pub(crate) const CARRIED: GamepadBackendState = GamepadBackendState::GilrsCarried;

        /// Whether gilrs started.
        pub(crate) fn is_open(&self) -> bool {
            self.gilrs.is_some()
        }
    }

    impl GilrsContext {
        /// A context wrapping `gilrs` (none when gilrs could not initialise).
        pub(crate) fn new(gilrs: Option<Gilrs>) -> Self {
            Self {
                gilrs,
                trigger_ranges: std::collections::BTreeMap::new(),
            }
        }

        /// Opens the machine's pads; a failure is logged and leaves a context without pads.
        #[cfg(not(target_arch = "wasm32"))]
        pub(crate) fn open() -> Self {
            match Gilrs::new() {
                Ok(gilrs) => Self::new(Some(gilrs)),
                Err(err) => {
                    tracing::info!(target: "regia_input", "gamepads unavailable (gilrs: {err})");
                    Self::default()
                }
            }
        }
    }

    /// The trigger-axis range of one pad axis. A single sample's sign cannot identify whether a
    /// pad reports 0..1 or −1..1, so the range is *latched*: the first negative sample proves a
    /// −1..1 pad and every later sample — including non-negative ones — is shifted into 0..1.
    /// Until then the pad reads as 0..1 so its rest position stays 0 (ADR-4768). The mapping is
    /// monotonic: shifting only negative samples would collapse a −1..1 pull to 0 at the
    /// midpoint.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(crate) enum TriggerRange {
        /// No negative sample yet: the pad reads as 0..1, values pass through.
        #[default]
        Unit,
        /// A negative sample arrived: the pad is −1..1, every sample is shifted.
        Signed,
    }

    /// Maps one trigger-axis sample through the pad's latched range, updating the latch: a
    /// negative sample latches [`TriggerRange::Signed`]. Pure and deterministic (multiplies only).
    pub(crate) fn normalize_trigger(latch: &mut TriggerRange, value: f32) -> f32 {
        // A non-finite sample is not a pull, and must not latch the range (audfix-input).
        if !value.is_finite() {
            return 0.0;
        }
        if value < 0.0 {
            *latch = TriggerRange::Signed;
        }
        match latch {
            TriggerRange::Unit => value.clamp(0.0, 1.0),
            TriggerRange::Signed => (value * 0.5 + 0.5).clamp(0.0, 1.0),
        }
    }

    /// Maps a gilrs button to the standard layout. Digital shoulders are `LeftTrigger` /
    /// `RightTrigger` in gilrs' naming; analog triggers are `LeftTrigger2`/`RightTrigger2`.
    fn map_button(button: Button) -> Option<GamepadButton> {
        Some(match button {
            Button::South => GamepadButton::South,
            Button::East => GamepadButton::East,
            Button::West => GamepadButton::West,
            Button::North => GamepadButton::North,
            Button::LeftTrigger => GamepadButton::LeftShoulder,
            Button::RightTrigger => GamepadButton::RightShoulder,
            Button::LeftTrigger2 => GamepadButton::LeftTrigger,
            Button::RightTrigger2 => GamepadButton::RightTrigger,
            Button::LeftThumb => GamepadButton::LeftStick,
            Button::RightThumb => GamepadButton::RightStick,
            Button::DPadUp => GamepadButton::DPadUp,
            Button::DPadDown => GamepadButton::DPadDown,
            Button::DPadLeft => GamepadButton::DPadLeft,
            Button::DPadRight => GamepadButton::DPadRight,
            Button::Start => GamepadButton::Start,
            Button::Select => GamepadButton::Select,
            Button::Mode => GamepadButton::Mode,
            _ => return None,
        })
    }

    /// Maps a gilrs axis to the standard layout (Y is up-positive through gilrs' gamepad DB).
    fn map_axis(axis: Axis) -> Option<GamepadAxis> {
        Some(match axis {
            Axis::LeftStickX => GamepadAxis::LeftStickX,
            Axis::LeftStickY => GamepadAxis::LeftStickY,
            Axis::RightStickX => GamepadAxis::RightStickX,
            Axis::RightStickY => GamepadAxis::RightStickY,
            Axis::LeftZ => GamepadAxis::LeftTrigger,
            Axis::RightZ => GamepadAxis::RightTrigger,
            Axis::DPadX => GamepadAxis::DPadX,
            Axis::DPadY => GamepadAxis::DPadY,
            Axis::Unknown => return None,
        })
    }

    /// Maps a trigger-axis (LeftZ/RightZ) sample to the standard 0..1 range through the pad's
    /// latched range (see [`TriggerRange`]).
    fn normalize_trigger_for(
        trigger_ranges: &mut std::collections::BTreeMap<(u64, GamepadAxis), TriggerRange>,
        device: u64,
        axis: GamepadAxis,
        value: f32,
    ) -> f32 {
        let latch = trigger_ranges.entry((device, axis)).or_default();
        normalize_trigger(latch, value)
    }

    fn button_state(value: f32) -> ButtonState {
        if value > super::BUTTON_THRESHOLD {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        }
    }

    /// One gilrs element event with its opaque `Code` flattened to `u32` (`Code::into_u32`), so
    /// [`translate_element`] is a pure function a test can feed without a device.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub(crate) enum ElementEvent {
        /// A button went down (`ButtonPressed`).
        Pressed(Button, u32),
        /// A button went up (`ButtonReleased`).
        Released(Button, u32),
        /// A button's analog value changed (`ButtonChanged`).
        ButtonValue(Button, f32, u32),
        /// An axis moved (`AxisChanged`).
        Axis(Axis, f32, u32),
    }

    /// The element event inside a gilrs event, `None` for lifecycle and other events.
    fn element_event(event: &EventType) -> Option<ElementEvent> {
        Some(match *event {
            EventType::ButtonPressed(button, code) => ElementEvent::Pressed(button, code.into_u32()),
            EventType::ButtonReleased(button, code) => ElementEvent::Released(button, code.into_u32()),
            EventType::ButtonChanged(button, value, code) => {
                ElementEvent::ButtonValue(button, value, code.into_u32())
            }
            EventType::AxisChanged(axis, value, code) => ElementEvent::Axis(axis, value, code.into_u32()),
            _ => return None,
        })
    }

    /// Translates one element event of `device` into platform messages appended to `out`.
    ///
    /// A named element maps onto the standard layout (trigger axes through the pad's latched
    /// range). An element no mapping names (gilrs' `Unknown`) becomes [`GamepadAxis::Raw`] /
    /// [`GamepadButton::Raw`] with its native code and the value as gilrs reports it. With
    /// `raw_for_mapped`, a named element is reported a second time under its native code with
    /// the gilrs value, before trigger normalization.
    pub(crate) fn translate_element(
        device: u64,
        event: ElementEvent,
        trigger_ranges: &mut std::collections::BTreeMap<(u64, GamepadAxis), TriggerRange>,
        raw_for_mapped: bool,
        out: &mut Vec<PadEvent>,
    ) {
        let (button, code, state, value) = match event {
            ElementEvent::Pressed(button, code) => (button, code, ButtonState::Pressed, 1.0),
            ElementEvent::Released(button, code) => (button, code, ButtonState::Released, 0.0),
            ElementEvent::ButtonValue(button, value, code) => (button, code, button_state(value), value),
            ElementEvent::Axis(axis, value, code) => {
                let mapped = map_axis(axis);
                if let Some(mapped) = mapped {
                    // gilrs reports stick Y with up = +1 through its gamepad DB; triggers
                    // (LeftZ/RightZ) arrive as −1..1 on some pads and 0..1 on others, with
                    // the range latched per pad and axis once a negative sample proves it.
                    let value = match mapped {
                        GamepadAxis::LeftTrigger | GamepadAxis::RightTrigger => {
                            normalize_trigger_for(trigger_ranges, device, mapped, value)
                        }
                        _ => value,
                    };
                    out.push(PadEvent::Axis(GamepadAxisChanged {
                        device,
                        axis: mapped,
                        value,
                    }));
                }
                if mapped.is_none() || raw_for_mapped {
                    out.push(PadEvent::Axis(GamepadAxisChanged {
                        device,
                        axis: GamepadAxis::Raw(code),
                        value,
                    }));
                }
                return;
            }
        };
        let mapped = map_button(button);
        if let Some(mapped) = mapped {
            out.push(PadEvent::Button(GamepadButtonChanged {
                device,
                button: mapped,
                state,
                value,
            }));
        }
        if mapped.is_none() || raw_for_mapped {
            out.push(PadEvent::Button(GamepadButtonChanged {
                device,
                button: GamepadButton::Raw(code),
                state,
                value,
            }));
        }
    }

    /// The gilrs axes and buttons the standard layout names, for `pad_info`'s code tables.
    const NAMED_AXES: [Axis; 8] = [
        Axis::LeftStickX,
        Axis::LeftStickY,
        Axis::RightStickX,
        Axis::RightStickY,
        Axis::LeftZ,
        Axis::RightZ,
        Axis::DPadX,
        Axis::DPadY,
    ];
    const NAMED_BUTTONS: [Button; 17] = [
        Button::South,
        Button::East,
        Button::West,
        Button::North,
        Button::LeftTrigger,
        Button::RightTrigger,
        Button::LeftTrigger2,
        Button::RightTrigger2,
        Button::LeftThumb,
        Button::RightThumb,
        Button::DPadUp,
        Button::DPadDown,
        Button::DPadLeft,
        Button::DPadRight,
        Button::Start,
        Button::Select,
        Button::Mode,
    ];

    /// Maps gilrs' mapping source onto [`PadMapping`].
    fn pad_mapping(source: gilrs::MappingSource) -> PadMapping {
        match source {
            gilrs::MappingSource::SdlMappings => PadMapping::Database,
            gilrs::MappingSource::Driver => PadMapping::Driver,
            gilrs::MappingSource::None => PadMapping::Unmapped,
        }
    }

    /// What gilrs knows about a connected device: mapping source, OS name, USB ids and the
    /// native code behind each named element the mapping can resolve.
    fn pad_info(pad: &gilrs::Gamepad<'_>) -> PadInfo {
        let mut info = PadInfo::new(pad_mapping(pad.mapping_source()));
        info.os_name = Some(pad.os_name().to_string());
        info.vendor_id = pad.vendor_id();
        info.product_id = pad.product_id();
        for axis in NAMED_AXES {
            if let (Some(named), Some(code)) = (map_axis(axis), pad.axis_code(axis)) {
                info.axis_codes.insert(named, code.into_u32());
            }
        }
        for button in NAMED_BUTTONS {
            if let (Some(named), Some(code)) = (map_button(button), pad.button_code(button)) {
                info.button_codes.insert(named, code.into_u32());
            }
        }
        info
    }

    /// Drains gilrs' queued events into `out` as platform gamepad messages, in arrival order
    /// ([`translate_element`]). Returns the devices this drain announced (`Connected`).
    fn drain_events(
        gilrs: &mut Gilrs,
        trigger_ranges: &mut std::collections::BTreeMap<(u64, GamepadAxis), TriggerRange>,
        raw_for_mapped: bool,
        out: &mut Vec<PadEvent>,
    ) -> BTreeSet<u64> {
        let mut announced = BTreeSet::new();
        while let Some(gilrs::Event { id, event, .. }) = gilrs.next_event() {
            let device = usize::from(id) as u64;
            match event {
                EventType::Connected => {
                    announced.insert(device);
                    let name = gilrs.gamepad(id).name().to_string();
                    tracing::info!(target: "regia_input", "gamepad {device} connected: {name}");
                    out.push(PadEvent::Connected(GamepadConnected { device, name }));
                }
                EventType::Disconnected => {
                    tracing::info!(target: "regia_input", "gamepad {device} disconnected");
                    out.push(PadEvent::Disconnected(GamepadDisconnected { device }));
                }
                other => {
                    if let Some(element) = element_event(&other) {
                        translate_element(device, element, trigger_ranges, raw_for_mapped, out);
                    }
                }
            }
        }
        announced
    }

    /// Reads the machine's gamepads outside an app's input layer (the editor reads them to
    /// forward to a Game tab's process): the same gilrs translation as the input plugin's
    /// backend, handed back as [`PadEvent`]s. Not `Send` on every platform: keep it on the thread
    /// that created it (a non-send resource).
    pub struct PadReader {
        context: GilrsContext,
        known: BTreeSet<u64>,
    }

    impl Default for PadReader {
        fn default() -> Self {
            Self::new()
        }
    }

    impl std::fmt::Debug for PadReader {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PadReader")
                .field("available", &self.available())
                .field("known", &self.known)
                .finish()
        }
    }

    impl PadReader {
        /// Opens the platform's gamepads; [`Self::available`] is false when that failed (no
        /// udev in a container, a headless CI host): `read` then answers nothing.
        #[must_use]
        pub fn new() -> Self {
            let gilrs = match Gilrs::new() {
                Ok(gilrs) => Some(gilrs),
                Err(err) => {
                    tracing::info!(target: "regia_input", "pad reader: gamepads unavailable (gilrs: {err})");
                    None
                }
            };
            Self {
                context: GilrsContext::new(gilrs),
                known: BTreeSet::new(),
            }
        }

        /// Whether the platform's gamepads could be opened.
        #[must_use]
        pub fn available(&self) -> bool {
            self.context.gilrs.is_some()
        }

        /// The changes since the last read, in arrival order. A pad that was already connected
        /// when the reader opened (or that a driver listed without an event) is announced with
        /// a `Connected` first.
        pub fn read(&mut self) -> Vec<PadEvent> {
            let GilrsContext {
                gilrs,
                trigger_ranges,
            } = &mut self.context;
            let Some(gilrs) = gilrs.as_mut() else {
                return Vec::new();
            };
            let mut out = Vec::new();
            let announced = drain_events(gilrs, trigger_ranges, false, &mut out);
            for event in &out {
                match event {
                    PadEvent::Connected(c) => {
                        self.known.insert(c.device);
                    }
                    PadEvent::Disconnected(d) => {
                        self.known.remove(&d.device);
                    }
                    _ => {}
                }
            }
            for (id, pad) in gilrs.gamepads() {
                let device = usize::from(id) as u64;
                if !announced.contains(&device) && self.known.insert(device) {
                    out.insert(
                        0,
                        PadEvent::Connected(GamepadConnected {
                            device,
                            name: pad.name().to_string(),
                        }),
                    );
                }
            }
            out
        }
    }

    /// Resolves an unplug and a replug of the same device inside one drain while the events are
    /// still in order: the message channels carry no order between kinds, so `update_gamepads`
    /// would apply the unplug last and drop the pad and its new samples. For a device that connects
    /// again after its last unplug, the unplug and everything before it leave `events`, and the old
    /// pad leaves `gamepads` so nothing it held stays held. Other devices keep all their events.
    fn settle_reconnects(events: &mut Vec<PadEvent>, gamepads: &mut Gamepads) {
        // Device -> index of its last unplug, and whether it connected again after it.
        let mut unplugged: BTreeMap<u64, (usize, bool)> = BTreeMap::new();
        for (index, event) in events.iter().enumerate() {
            match event {
                PadEvent::Disconnected(m) => {
                    unplugged.insert(m.device, (index, false));
                }
                PadEvent::Connected(m) => {
                    if let Some((_, back)) = unplugged.get_mut(&m.device) {
                        *back = true;
                    }
                }
                PadEvent::Button(_) | PadEvent::Axis(_) => {}
            }
        }
        unplugged.retain(|_, (_, back)| *back);
        if unplugged.is_empty() {
            return;
        }
        for device in unplugged.keys() {
            gamepads.pads.remove(device);
        }
        let mut index = 0;
        events.retain(|event| {
            let device = match event {
                PadEvent::Connected(m) => m.device,
                PadEvent::Disconnected(m) => m.device,
                PadEvent::Button(m) => m.device,
                PadEvent::Axis(m) => m.device,
            };
            let keep = unplugged.get(&device).is_none_or(|(last, _)| index > *last);
            index += 1;
            keep
        });
    }

    /// Writes one drain's events as platform messages, one channel per kind, after
    /// [`settle_reconnects`].
    fn send_pad_events(
        mut events: Vec<PadEvent>,
        gamepads: &mut Gamepads,
        connected: &mut MessageWriter<GamepadConnected>,
        disconnected: &mut MessageWriter<GamepadDisconnected>,
        buttons: &mut MessageWriter<GamepadButtonChanged>,
        axes: &mut MessageWriter<GamepadAxisChanged>,
    ) {
        settle_reconnects(&mut events, gamepads);
        for event in events {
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

    /// `PreUpdate` (set [`crate::InputSet::Backends`]): polls gilrs and translates its events
    /// into the platform's gamepad messages. Every poll reconciles the connected pad list. Rumble requests queued on [`Gamepads`] are applied here too.
    #[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
    pub(crate) fn poll_gilrs(
        mut context: Option<NonSendMut<GilrsContext>>,
        mut gamepads: ResMut<Gamepads>,
        mut connected: MessageWriter<GamepadConnected>,
        mut disconnected: MessageWriter<GamepadDisconnected>,
        mut buttons: MessageWriter<GamepadButtonChanged>,
        mut axes: MessageWriter<GamepadAxisChanged>,
    ) {
        let Some(context) = context.as_mut() else {
            gamepads.rumble.clear();
            return;
        };
        // Disjoint field borrows: the event loop holds the gilrs handle while the trigger
        // latches are updated per sample.
        let GilrsContext {
            gilrs,
            trigger_ranges,
        } = &mut **context;
        let Some(gilrs) = gilrs.as_mut() else {
            gamepads.rumble.clear();
            return;
        };
        let mut events = Vec::new();
        let announced = drain_events(gilrs, trigger_ranges, gamepads.raw_for_mapped(), &mut events);
        send_pad_events(
            events,
            &mut gamepads,
            &mut connected,
            &mut disconnected,
            &mut buttons,
            &mut axes,
        );
        // Some desktop drivers update their list without a Connected event. Reconcile every
        // poll, including when another pad is held; avoid duplicating this poll's events.
        for event in missing_gamepads(
            &gamepads,
            gilrs
                .gamepads()
                .map(|(id, pad)| (usize::from(id) as u64, pad))
                .filter(|(id, _)| !announced.contains(id)),
            |pad| pad.name(),
        ) {
            connected.write(event);
        }
        // Describe each device once (mapping state, USB ids, named-element codes) after the
        // reconcile above, which reads the pad map's keys to find unannounced devices.
        for (id, pad) in gilrs.gamepads() {
            let device = usize::from(id) as u64;
            if gamepads
                .pads
                .get(&device)
                .is_none_or(|known| known.info.mapping == PadMapping::Unreported)
            {
                gamepads.describe_pad(device, pad_info(&pad));
            }
        }
        // Rumble last (needs the exclusive gilrs borrow).
        if !gamepads.rumble.is_empty() {
            let requests = std::mem::take(&mut gamepads.rumble);
            apply_rumble_gilrs(gilrs, requests);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Runs each of `batches` as one poll's ordered events through the backend's message
        /// writers and `update_gamepads`, and returns the pads after the last one.
        fn pads_after(batches: Vec<Vec<PadEvent>>) -> Gamepads {
            #[derive(Resource, Default)]
            struct Drain(Vec<PadEvent>);

            fn send(
                mut drain: ResMut<Drain>,
                mut gamepads: ResMut<Gamepads>,
                mut connected: MessageWriter<GamepadConnected>,
                mut disconnected: MessageWriter<GamepadDisconnected>,
                mut buttons: MessageWriter<GamepadButtonChanged>,
                mut axes: MessageWriter<GamepadAxisChanged>,
            ) {
                send_pad_events(
                    std::mem::take(&mut drain.0),
                    &mut gamepads,
                    &mut connected,
                    &mut disconnected,
                    &mut buttons,
                    &mut axes,
                );
            }

            let mut app = crate::gamepad::tests::app_with_gamepads();
            app.init_resource::<Drain>()
                .add_systems(PreUpdate, send.before(update_gamepads));
            for batch in batches {
                app.world_mut().resource_mut::<Drain>().0 = batch;
                app.update();
            }
            app.world_mut()
                .remove_resource::<Gamepads>()
                .expect("app_with_gamepads inserts it")
        }

        fn plugged(device: u64) -> PadEvent {
            PadEvent::Connected(GamepadConnected {
                device,
                name: "Pad".into(),
            })
        }

        fn unplugged(device: u64) -> PadEvent {
            PadEvent::Disconnected(GamepadDisconnected { device })
        }

        fn button(device: u64, button: GamepadButton, value: f32) -> PadEvent {
            PadEvent::Button(GamepadButtonChanged {
                device,
                button,
                state: if value > 0.5 {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                value,
            })
        }

        fn axis(device: u64, axis: GamepadAxis, value: f32) -> PadEvent {
            PadEvent::Axis(GamepadAxisChanged { device, axis, value })
        }

        /// A cable flicker whose unplug, replug and first samples land in one poll: the pad stays,
        /// with the samples that followed the replug and nothing it held before the unplug.
        #[test]
        fn a_reconnect_within_one_poll_keeps_the_pad_and_its_new_samples() {
            let pads = pads_after(vec![
                vec![
                    plugged(4),
                    plugged(5),
                    button(4, GamepadButton::RightTrigger, 1.0),
                    button(5, GamepadButton::East, 1.0),
                ],
                vec![
                    axis(4, GamepadAxis::LeftStickX, 1.0),
                    unplugged(4),
                    plugged(4),
                    button(4, GamepadButton::South, 1.0),
                    axis(4, GamepadAxis::LeftStickY, 0.5),
                    axis(5, GamepadAxis::LeftStickX, -0.5),
                ],
            ]);
            assert_eq!(pads.connected(), 2, "{pads:?}");
            assert_eq!(pads.pad(4).map(|pad| pad.name.as_str()), Some("Pad"));
            assert!(pads.pressed(4, GamepadButton::South));
            assert_eq!(pads.axis(4, GamepadAxis::LeftStickY), 0.5);
            assert!(
                !pads.pressed(4, GamepadButton::RightTrigger),
                "a control held before the unplug is released"
            );
            assert_eq!(pads.axis(4, GamepadAxis::LeftStickX), 0.0);
            // Another pad in the same poll is untouched.
            assert!(pads.pressed(5, GamepadButton::East));
            assert_eq!(pads.axis(5, GamepadAxis::LeftStickX), -0.5);
        }

        /// The last connection event of the poll decides: a pad that ends unplugged is gone, however
        /// often it came back in between, and no sample brings it back.
        #[test]
        fn a_poll_that_ends_unplugged_leaves_no_pad() {
            for last in [
                vec![button(4, GamepadButton::RightTrigger, 1.0), unplugged(4)],
                vec![
                    unplugged(4),
                    plugged(4),
                    button(4, GamepadButton::RightTrigger, 1.0),
                    unplugged(4),
                ],
            ] {
                let pads = pads_after(vec![vec![plugged(4)], last]);
                assert_eq!(pads.connected(), 0, "{pads:?}");
            }
        }

        #[test]
        fn bumpers_and_triggers_map_to_distinct_standard_buttons() {
            // gilrs uses Trigger for L1/R1 and Trigger2 for L2/R2 on desktop,
            // including its Windows XInput backend.
            for (native, expected) in [
                (Button::LeftTrigger, GamepadButton::LeftShoulder),
                (Button::RightTrigger, GamepadButton::RightShoulder),
                (Button::LeftTrigger2, GamepadButton::LeftTrigger),
                (Button::RightTrigger2, GamepadButton::RightTrigger),
            ] {
                assert_eq!(map_button(native), Some(expected), "{native:?}");
            }
        }

        #[test]
        fn mapped_bumpers_and_triggers_update_only_their_own_button() {
            let mut app = crate::gamepad::tests::app_with_gamepads();
            let mappings = [
                (Button::LeftTrigger, GamepadButton::LeftShoulder),
                (Button::RightTrigger, GamepadButton::RightShoulder),
                (Button::LeftTrigger2, GamepadButton::LeftTrigger),
                (Button::RightTrigger2, GamepadButton::RightTrigger),
            ];
            for (native, expected) in mappings {
                let mapped = map_button(native).expect("gilrs shoulder/trigger button is mapped");
                for value in [0.75, 0.0] {
                    app.world_mut().write_message(GamepadButtonChanged {
                        device: 7,
                        button: mapped,
                        state: button_state(value),
                        value,
                    });
                    app.update();
                    let gamepads = app.world().resource::<Gamepads>();
                    let pad = gamepads.pad(7).expect("translated button event creates a pad");
                    for (_, other) in mappings {
                        assert_eq!(pad.pressed(other), other == expected && value > BUTTON_THRESHOLD);
                        assert_eq!(
                            pad.button_value(other),
                            if other == expected { value } else { 0.0 }
                        );
                    }
                    assert_eq!(pad.just_pressed(expected), value > BUTTON_THRESHOLD);
                    assert_eq!(pad.just_released(expected), value == 0.0);
                }
            }
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn evdev_bumpers_and_triggers_use_the_expected_native_codes() {
            // EV_KEY = 1; gilrs packs the event kind in the upper 16 bits.
            // Linux input-event-codes: BTN_TL/TR = 0x136/0x137,
            // BTN_TL2/TR2 = 0x138/0x139.
            for (button, code, expected) in [
                (Button::LeftTrigger, 0x136, GamepadButton::LeftShoulder),
                (Button::RightTrigger, 0x137, GamepadButton::RightShoulder),
                (Button::LeftTrigger2, 0x138, GamepadButton::LeftTrigger),
                (Button::RightTrigger2, 0x139, GamepadButton::RightTrigger),
            ] {
                assert_eq!(button.to_nec().map(|code| code.into_u32()), Some(0x10000 | code));
                assert_eq!(map_button(button), Some(expected));
            }
        }

        #[test]
        fn trigger_axes_keep_their_side_and_analog_range() {
            let mut ranges = std::collections::BTreeMap::new();
            for (native, expected) in [
                (Axis::LeftZ, GamepadAxis::LeftTrigger),
                (Axis::RightZ, GamepadAxis::RightTrigger),
            ] {
                assert_eq!(map_axis(native), Some(expected));
                assert_eq!(normalize_trigger_for(&mut ranges, 1, expected, 0.25), 0.25);
                assert_eq!(normalize_trigger_for(&mut ranges, 1, expected, 1.0), 1.0);
            }
        }

        /// The mapping must be monotonic per pad. A 0..1 pad never latches and its rest
        /// position (0.0) stays 0.0, not a half-held trigger (ADR-4768). A −1..1 pad latches on
        /// its first negative sample — the rest position is −1 — and from then on the *whole*
        /// range is shifted, so the pull does not collapse to 0.0 at the midpoint (a
        /// sign-of-one-sample guess would map −0.1 → 0.45 and the next sample 0.0 → 0.0).
        #[test]
        fn trigger_axis_normalization_is_monotonic_per_pad() {
            // A 0..1 pad: no negative sample ever arrives, values pass through.
            let mut unit = TriggerRange::default();
            assert_eq!(normalize_trigger(&mut unit, 0.0), 0.0, "rest on a 0..1 pad");
            assert_eq!(
                normalize_trigger(&mut unit, 0.2),
                0.2,
                "lower half is not rescaled"
            );
            assert_eq!(normalize_trigger(&mut unit, 1.0), 1.0, "full pull on a 0..1 pad");
            assert_eq!(unit, TriggerRange::Unit, "no negative sample: stays a 0..1 pad");

            // A −1..1 pad: rest (−1) latches immediately; the full sweep is monotonic.
            let mut signed = TriggerRange::default();
            let sweep = [-1.0, -0.5, -0.1, 0.0, 0.2, 0.5, 1.0];
            let mapped: Vec<f32> = sweep.iter().map(|&v| normalize_trigger(&mut signed, v)).collect();
            assert_eq!(mapped, vec![0.0, 0.25, 0.45, 0.5, 0.6, 0.75, 1.0]);
            assert!(mapped.windows(2).all(|w| w[0] <= w[1]), "monotonic: {mapped:?}");
            assert_eq!(
                normalize_trigger(&mut signed, 0.0),
                0.5,
                "the positive half keeps the shift after latching: no collapse at rest"
            );
            assert_eq!(normalize_trigger(&mut signed, 2.0), 1.0, "clamped");
            assert_eq!(normalize_trigger(&mut signed, -3.0), 0.0, "clamped");
            let mut fresh = TriggerRange::default();
            assert_eq!(
                normalize_trigger(&mut fresh, f32::NAN),
                0.0,
                "NaN is not a half-pull"
            );
            assert_eq!(fresh, TriggerRange::default(), "NaN does not latch the range");
        }

        /// Latches are per pad and per axis: a −1..1 left trigger does not rescale another
        /// pad's (or the right trigger's) 0..1 values.
        #[test]
        fn trigger_range_latches_are_per_pad_and_axis() {
            let mut ranges = std::collections::BTreeMap::new();
            let left = (1u64, GamepadAxis::LeftTrigger);
            let right = (1u64, GamepadAxis::RightTrigger);
            let other_pad = (2u64, GamepadAxis::LeftTrigger);
            assert_eq!(
                normalize_trigger(ranges.entry(left).or_default(), -1.0),
                0.0,
                "pad 1 left trigger latches as −1..1"
            );
            assert_eq!(normalize_trigger(ranges.entry(left).or_default(), 0.2), 0.6);
            assert_eq!(
                normalize_trigger(ranges.entry(right).or_default(), 0.2),
                0.2,
                "the right trigger of the same pad is a separate latch"
            );
            assert_eq!(
                normalize_trigger(ranges.entry(other_pad).or_default(), 0.2),
                0.2,
                "another pad's trigger is a separate latch"
            );
        }

        /// Regression: the context must be a non-send resource, or `NonSendMut` never sees it and
        /// the backend is silently never polled.
        #[test]
        fn installed_context_is_visible_to_the_poll_system() {
            let mut world = World::new();
            install_context(&mut world, GilrsContext::new(None));
            assert!(world.contains_non_send::<GilrsContext>());
            let seen = world
                .run_system_cached(|context: Option<NonSendMut<GilrsContext>>| context.is_some())
                .unwrap_or(false);
            assert!(seen);
        }

        /// A reader whose platform pads could not be opened reads nothing and says so.
        #[test]
        fn a_pad_reader_without_platform_pads_reads_nothing() {
            let mut reader = PadReader {
                context: GilrsContext::new(None),
                known: BTreeSet::new(),
            };
            assert!(!reader.available());
            assert!(reader.read().is_empty());
            assert!(reader.read().is_empty());
        }

        /// The element events gilrs emits for a flight stick whose throttle axis (native code
        /// 0x23) and base button (native code 0x2c) no mapping names, next to a stick X axis
        /// the driver layout does name.
        struct FakeJoystick;

        impl FakeJoystick {
            const THROTTLE: u32 = 0x23;
            const BASE_BUTTON: u32 = 0x2c;
            const STICK_X: u32 = 0x0003_0000;

            fn throttle(value: f32) -> ElementEvent {
                ElementEvent::Axis(Axis::Unknown, value, Self::THROTTLE)
            }

            fn stick_x(value: f32) -> ElementEvent {
                ElementEvent::Axis(Axis::LeftStickX, value, Self::STICK_X)
            }

            fn base_button(down: bool) -> [ElementEvent; 2] {
                let value = if down { 1.0 } else { 0.0 };
                let edge = if down {
                    ElementEvent::Pressed(Button::Unknown, Self::BASE_BUTTON)
                } else {
                    ElementEvent::Released(Button::Unknown, Self::BASE_BUTTON)
                };
                [
                    ElementEvent::ButtonValue(Button::Unknown, value, Self::BASE_BUTTON),
                    edge,
                ]
            }
        }

        fn translate_all(events: &[ElementEvent], raw_for_mapped: bool) -> Vec<PadEvent> {
            let mut ranges = std::collections::BTreeMap::new();
            let mut out = Vec::new();
            for event in events {
                translate_element(4, *event, &mut ranges, raw_for_mapped, &mut out);
            }
            out
        }

        fn deliver(app: &mut App, events: Vec<PadEvent>) {
            for event in events {
                match event {
                    PadEvent::Connected(m) => {
                        app.world_mut().write_message(m);
                    }
                    PadEvent::Disconnected(m) => {
                        app.world_mut().write_message(m);
                    }
                    PadEvent::Button(m) => {
                        app.world_mut().write_message(m);
                    }
                    PadEvent::Axis(m) => {
                        app.world_mut().write_message(m);
                    }
                }
            }
        }

        #[test]
        fn an_unmapped_axis_reports_raw_values_and_a_raw_binding_drives_an_action() {
            use crate::{ActionKind, Actions, Binding, InputConfig, InputPlugin, InputSource};

            let out = translate_all(
                &[FakeJoystick::throttle(-0.4), FakeJoystick::stick_x(0.25)],
                false,
            );
            assert_eq!(
                out,
                vec![
                    PadEvent::Axis(GamepadAxisChanged {
                        device: 4,
                        axis: GamepadAxis::Raw(0x23),
                        value: -0.4,
                    }),
                    PadEvent::Axis(GamepadAxisChanged {
                        device: 4,
                        axis: GamepadAxis::LeftStickX,
                        value: 0.25,
                    }),
                ]
            );

            let config = InputConfig::new()
                .action("Throttle", ActionKind::Axis1D)
                .action("Fire", ActionKind::Button)
                .binding(Binding::new(
                    "Throttle",
                    InputSource::gamepad_axis(GamepadAxis::Raw(FakeJoystick::THROTTLE)),
                ))
                .binding(Binding::new(
                    "Fire",
                    InputSource::gamepad_button(GamepadButton::Raw(FakeJoystick::BASE_BUTTON)),
                ));
            let mut app = App::new();
            app.add_plugins(InputPlugin::new(config));
            app.world_mut().write_message(GamepadConnected {
                device: 4,
                name: "test stick".into(),
            });
            app.update();
            deliver(&mut app, out);
            app.update();
            let pad = app
                .world()
                .resource::<Gamepads>()
                .pad(4)
                .cloned()
                .expect("stick connected");
            assert_eq!(pad.raw_axes().collect::<Vec<_>>(), vec![(0x23, -0.4)]);
            assert!((app.world().resource::<Actions>().axis1d("Throttle") + 0.4).abs() < 1e-6);
            assert!(!app.world().resource::<Actions>().pressed("Fire"));

            let mut events = vec![FakeJoystick::throttle(0.9)];
            events.extend(FakeJoystick::base_button(true));
            deliver(&mut app, translate_all(&events, false));
            app.update();
            let actions = app.world().resource::<Actions>();
            assert!((actions.axis1d("Throttle") - 0.9).abs() < 1e-6);
            assert!(actions.pressed("Fire") && actions.just_pressed("Fire"));

            deliver(&mut app, translate_all(&FakeJoystick::base_button(false), false));
            app.update();
            assert!(!app.world().resource::<Actions>().pressed("Fire"));
        }

        #[test]
        fn unmapped_buttons_keep_their_code_and_both_edges() {
            let mut events = FakeJoystick::base_button(true).to_vec();
            events.extend(FakeJoystick::base_button(false));
            let out = translate_all(&events, false);
            let states: Vec<_> = out
                .iter()
                .map(|event| match event {
                    PadEvent::Button(m) => (m.button, m.state, m.value),
                    other => panic!("expected a button event, got {other:?}"),
                })
                .collect();
            let raw = GamepadButton::Raw(0x2c);
            assert_eq!(
                states,
                vec![
                    (raw, ButtonState::Pressed, 1.0),
                    (raw, ButtonState::Pressed, 1.0),
                    (raw, ButtonState::Released, 0.0),
                    (raw, ButtonState::Released, 0.0),
                ]
            );
        }

        #[test]
        fn raw_for_mapped_reports_named_elements_twice_with_the_native_code() {
            let named_only = translate_all(&[FakeJoystick::stick_x(0.5)], false);
            assert_eq!(named_only.len(), 1, "{named_only:?}");

            let out = translate_all(
                &[
                    FakeJoystick::stick_x(0.5),
                    ElementEvent::Axis(Axis::RightZ, -1.0, 0x0003_0005),
                    ElementEvent::Pressed(Button::South, 0x0001_0130),
                ],
                true,
            );
            let axis = |axis, value| {
                PadEvent::Axis(GamepadAxisChanged {
                    device: 4,
                    axis,
                    value,
                })
            };
            let button = |button| {
                PadEvent::Button(GamepadButtonChanged {
                    device: 4,
                    button,
                    state: ButtonState::Pressed,
                    value: 1.0,
                })
            };
            assert_eq!(
                out,
                vec![
                    axis(GamepadAxis::LeftStickX, 0.5),
                    axis(GamepadAxis::Raw(0x0003_0000), 0.5),
                    axis(GamepadAxis::RightTrigger, 0.0),
                    axis(GamepadAxis::Raw(0x0003_0005), -1.0),
                    button(GamepadButton::South),
                    button(GamepadButton::Raw(0x0001_0130)),
                ]
            );
        }

        #[test]
        fn mapping_sources_map_onto_pad_mapping() {
            assert_eq!(
                pad_mapping(gilrs::MappingSource::SdlMappings),
                PadMapping::Database
            );
            assert_eq!(pad_mapping(gilrs::MappingSource::Driver), PadMapping::Driver);
            assert_eq!(pad_mapping(gilrs::MappingSource::None), PadMapping::Unmapped);
            assert_eq!(NAMED_AXES.iter().filter(|a| map_axis(**a).is_some()).count(), 8);
            assert_eq!(
                NAMED_BUTTONS.iter().filter(|b| map_button(**b).is_some()).count(),
                17
            );
        }
    }
}

#[cfg(all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))))]
pub use gilrs_backend::PadReader;
#[cfg(all(feature = "devices", not(any(target_os = "freebsd", target_os = "android"))))]
pub(crate) use gilrs_backend::{GilrsContext as PadContext, poll_gilrs as poll_pads};

#[cfg(all(feature = "devices", target_os = "freebsd"))]
pub use crate::gamepad_evdev::PadReader;
#[cfg(all(feature = "devices", target_os = "freebsd"))]
pub(crate) use crate::gamepad_evdev::{PadContext, poll_pads};

/// Stores `context` where [`poll_pads`]'s `NonSendMut` parameter can find it.
#[cfg(all(feature = "devices", not(target_os = "android")))]
pub(crate) fn install_context(world: &mut World, context: PadContext) {
    world.insert_non_send(context);
}

/// The fastest rate a gyro sample keeps, in rad/s (about 5730 deg/s, past every consumer IMU's
/// range); a larger or non-finite rate reads as 0, so one corrupt sample cannot spin the view.
pub const MAX_GYRO_RATE: f32 = 100.0;

/// Folds this frame's [`GamepadMotion`] samples into each pad's [`Pad::gyro`]: several samples for
/// one pad are averaged (they cover equal slices of the frame, so the mean rate integrates to the
/// same turn), a pad with no sample this frame keeps its last reading, and ids disconnected this
/// frame are skipped. Motion does not mark the pad as the last-used device: a pad lying on a desk
/// still reports sensor noise.
fn apply_motion<'a>(gamepads: &mut Gamepads, samples: impl Iterator<Item = &'a GamepadMotion>, gone: &[u64]) {
    let rate = |v: f32| {
        if v.is_finite() && v.abs() <= MAX_GYRO_RATE {
            v
        } else {
            0.0
        }
    };
    // Per pad: the summed rates and the latest usable `up`, and the sample count. A linear
    // search over the few pads that sent motion this frame, in a buffer reused across frames.
    let mut sums = std::mem::take(&mut gamepads.motion_scratch);
    sums.clear();
    for sample in samples {
        if gone.contains(&sample.device) {
            continue;
        }
        let slot = match sums.iter().position(|(device, ..)| *device == sample.device) {
            Some(slot) => slot,
            None => {
                sums.push((sample.device, PadGyro::default(), 0.0));
                sums.len() - 1
            }
        };
        let Some((_, sum, count)) = sums.get_mut(slot) else {
            continue;
        };
        sum.yaw += rate(sample.yaw);
        sum.pitch += rate(sample.pitch);
        sum.roll += rate(sample.roll);
        if let Some(up) = sample.up.and_then(unit_up) {
            sum.up = Some(up);
        }
        *count += 1.0;
    }
    for &(device, sum, count) in &sums {
        let pad = gamepads.pads.entry(device).or_default();
        if pad.name.is_empty() {
            pad.name = "gamepad".into();
        }
        pad.gyro = Some(PadGyro {
            yaw: sum.yaw / count,
            pitch: sum.pitch / count,
            roll: sum.roll / count,
            up: sum.up,
        });
    }
    gamepads.motion_scratch = sums;
}

/// `up` scaled to unit length; `None` when it is not finite or too short to have a direction.
fn unit_up([x, y, z]: [f32; 3]) -> Option<[f32; 3]> {
    let length = (x * x + y * y + z * z).sqrt();
    (length.is_finite() && length > 1e-6).then(|| [x / length, y / length, z / length])
}

/// The desktop backend system's type (fn pointer), for scheduling in the plugin.
#[cfg(all(feature = "devices", not(target_os = "android")))]
pub(crate) type PadPoll = fn(
    Option<NonSendMut<PadContext>>,
    ResMut<Gamepads>,
    MessageWriter<regia_platform::GamepadConnected>,
    MessageWriter<regia_platform::GamepadDisconnected>,
    MessageWriter<regia_platform::GamepadButtonChanged>,
    MessageWriter<regia_platform::GamepadAxisChanged>,
);

/// The Android backend system's type (fn pointer), for scheduling in the plugin.
#[cfg(target_os = "android")]
pub(crate) type AndroidPoll = fn(
    ResMut<Gamepads>,
    Res<Time>,
    MessageReader<regia_platform::NativeKeyInput>,
    MessageReader<regia_platform::KeyboardInput>,
    MessageReader<regia_platform::TouchInput>,
    Res<crate::Touches>,
    MessageWriter<regia_platform::GamepadConnected>,
    MessageWriter<regia_platform::GamepadDisconnected>,
    MessageWriter<regia_platform::GamepadButtonChanged>,
    MessageWriter<regia_platform::GamepadAxisChanged>,
    Local<AndroidPendingSamples>,
    Local<AndroidAxisState>,
    Local<GamepadScanGate>,
);

// ---------------------------------------------------------------------------
// Android device discovery. The walk of InputManager is a binder call on the
// frame thread, so it runs on a gate the unit tests can count without JNI.
// ---------------------------------------------------------------------------

/// Frames between Android `InputManager` walks while the device set is stable.
///
/// 30 frames re-entered JNI twice a second at 60 Hz. 600 frames is 10 s at 60 Hz
/// and 5 s at 120 Hz. `GamepadScanGate::hint_device_change` walks on the next poll.
#[cfg(any(test, target_os = "android"))]
pub(crate) const ANDROID_GAMEPAD_RESCAN_FRAMES: u64 = 600;

/// Minimum spacing between scans requested by input from an already-connected pad.
#[cfg(any(test, target_os = "android"))]
const ANDROID_GAMEPAD_INPUT_RESCAN_FRAMES: u64 = 30;

/// Whether this frame should walk `InputManager`.
///
/// `hint` is set when pad input arrives, including while another pad is connected. The fallback
/// interval covers a pad that never produces a button or axis. The Android backend keeps it in a
/// system `Local`, so the hint and the last walk survive whichever thread runs the system (a
/// `thread_local!` lost them under the multi-threaded executor, ADR-4933).
#[cfg(any(test, target_os = "android"))]
#[derive(Debug, Default)]
pub struct GamepadScanGate {
    last_frame: Option<u64>,
    hint: bool,
    input_hint_at: Option<u64>,
}

#[cfg(any(test, target_os = "android"))]
impl GamepadScanGate {
    /// The next `due` walks, even inside the fallback interval.
    pub(crate) fn hint_device_change(&mut self) {
        self.hint = true;
    }

    /// Input can belong to a newly attached pad even while another pad is connected.
    /// Bound active-input discovery to once per 30 frames instead of every stick sample.
    pub(crate) fn hint_input(&mut self, frame: u64, has_connected_pad: bool) {
        if !has_connected_pad
            || self
                .last_frame
                .is_none_or(|last| frame < last || frame - last >= ANDROID_GAMEPAD_INPUT_RESCAN_FRAMES)
        {
            self.hint_device_change();
        } else if let Some(last) = self.last_frame {
            // Keep one edge through the cooldown; discovery must not require repeated input.
            self.input_hint_at = Some(last.saturating_add(ANDROID_GAMEPAD_INPUT_RESCAN_FRAMES));
        }
    }

    /// `true` when `frame` should call the enumerator. A `true` result records the walk.
    pub(crate) fn due(&mut self, frame: u64) -> bool {
        let elapsed = match self.last_frame {
            None => true,
            // A clock that went backwards is a new window, not a reason to wait.
            Some(last) if frame < last => true,
            Some(last) => frame - last >= ANDROID_GAMEPAD_RESCAN_FRAMES,
        };
        let due = self.hint || elapsed || self.input_hint_at.is_some_and(|at| frame >= at);
        if due {
            self.last_frame = Some(frame);
            self.hint = false;
            self.input_hint_at = None;
        }
        due
    }
}

/// Diffs `devices` against `gamepads` and reports connects and disconnects.
///
/// A renamed device is reported as a fresh connect, matching the Android poll. Test stand-in
/// for one enumerate: the Android poll itself plans through `plan_android_devices`.
#[cfg(test)]
pub(crate) fn note_gamepad_scan(
    gamepads: &mut Gamepads,
    devices: impl IntoIterator<Item = (u64, String)>,
    mut connected: impl FnMut(GamepadConnected),
    mut disconnected: impl FnMut(GamepadDisconnected),
) {
    let mut seen: BTreeMap<u64, String> = BTreeMap::new();
    for (id, name) in devices {
        seen.insert(id, name);
    }
    for (id, name) in &seen {
        let pad = gamepads.pads.entry(*id).or_default();
        if pad.name != *name {
            pad.name.clone_from(name);
            connected(GamepadConnected {
                device: *id,
                name: name.clone(),
            });
        }
    }
    for id in gamepads.pads.keys().copied().collect::<Vec<_>>() {
        if !seen.contains_key(&id) && gamepads.pads[&id].is_connected() {
            disconnected(GamepadDisconnected { device: id });
        }
    }
}

// ---------------------------------------------------------------------------
// Android backend: android-activity events seen through winit + InputManager JNI
// ---------------------------------------------------------------------------

#[cfg(target_os = "android")]
mod android_backend {
    use super::*;
    use crate::android_map::joystick_from_touch;
    use regia_platform::{
        GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, GamepadDisconnected, KeyboardInput,
        NativeKeyInput, TouchInput,
    };

    /// `PreUpdate` (set [`crate::InputSet::Backends`]): the Android gamepad backend.
    ///
    /// * Device discovery: polls `InputManager` through `GamepadScanGate` (JNI) and writes
    ///   `GamepadConnected`/`GamepadDisconnected` for gamepad/joystick-class devices. A button
    ///   edge, or axes from a device that is not connected, hints a new scan even while another
    ///   pad is connected (at most once per 30 frames of active input).
    /// * Buttons: winit delivers gamepad keys as unidentified keys; the runner writes their
    ///   keycode as a number in `NativeKeyInput` (see `android_button_samples`). winit does not
    ///   expose the Android device id, so every button goes to the first pad `InputManager` has
    ///   actually returned. Samples that arrive before that stay unattributed; they are applied on
    ///   the enumerate frame that first reports an id, after that frame's disconnects. An empty
    ///   enumerate leaves the current pads in place.
    /// * Axes: the GameActivity native glue passes only touchscreen motion events on, so the
    ///   generated activity records joystick `MotionEvent`s itself and this polls its snapshot
    ///   ([`regia_platform::native_pad_axes`]): both sticks, both analog triggers and the hat, per
    ///   device id, mapped by [`crate::android_map::pad_axes_from_native`]. A project whose activity
    ///   predates that hook falls back to winit's touch reports, which carry the left stick only
    ///   ([`joystick_from_touch`]).
    #[tracing::instrument(target = "regia_input", level = "trace", skip_all)]
    #[allow(clippy::too_many_arguments)] // an ECS system: one parameter per resource it touches
    pub fn poll_android_gamepads(
        mut gamepads: ResMut<Gamepads>,
        time: Res<Time>,
        mut native_keys: MessageReader<NativeKeyInput>,
        mut keys: MessageReader<KeyboardInput>,
        mut touches: MessageReader<TouchInput>,
        touch_state: Res<crate::Touches>,
        mut connected: MessageWriter<GamepadConnected>,
        mut disconnected: MessageWriter<GamepadDisconnected>,
        mut buttons: MessageWriter<GamepadButtonChanged>,
        mut axes: MessageWriter<GamepadAxisChanged>,
        mut pending: Local<super::AndroidPendingSamples>,
        mut axis_state: Local<super::AndroidAxisState>,
        mut scan_gate: Local<super::GamepadScanGate>,
    ) {
        let frame = time.frame_count();
        // --- device discovery -----------------------------------------------------
        let scan = scan_gate.due(frame);
        let enumerated = if scan {
            Some(
                regia_platform::enumerate_gamepads()
                    .into_iter()
                    .map(|device| (device.id as u64, device.name))
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let plan = super::plan_android_devices(&gamepads, enumerated.as_deref());
        let connecting: BTreeSet<u64> = plan.connect.iter().map(|(id, _)| *id).collect();
        for device in &plan.disconnect {
            axis_state.forget(*device);
        }
        let live: BTreeSet<u64> = gamepads
            .pads()
            .map(|(id, _)| id)
            .filter(|id| !plan.disconnect.contains(id) && !connecting.contains(id))
            .collect();
        for (device, name) in plan.connect {
            connected.write(GamepadConnected { device, name });
        }
        for device in plan.disconnect {
            disconnected.write(GamepadDisconnected { device });
        }

        // --- buttons, attributed after the enumerate plan -------------------------
        // Pad input may come from an additional device: hint discovery regardless of pad count.
        let button_samples = super::android_button_samples(native_keys.read(), keys.read());
        let mut pad_edge = !button_samples.is_empty();

        // --- axes: the activity's snapshot, or winit's touch reports on an old shim -
        let has_pad = gamepads.connected() > 0;
        let snapshot = if axis_state.poll_due(frame, has_pad) {
            regia_platform::native_pad_axes()
        } else {
            Some(Vec::new())
        };
        let mut axis_samples = Vec::new();
        match snapshot {
            Some(pads) => {
                // Touch reports are not joystick input when the activity records axes.
                touches.clear();
                let (events, unknown) = axis_state.changes(&pads, &live, &connecting);
                pad_edge |= unknown;
                for event in events {
                    axes.write(event);
                }
            }
            None => {
                for touch in touches.read() {
                    if let Some((x, y)) =
                        joystick_from_touch(touch.phase, touch.position, touch_state.get(touch.id).is_some())
                    {
                        pad_edge = true;
                        axis_samples.push((GamepadAxis::LeftStickX, x));
                        axis_samples.push((GamepadAxis::LeftStickY, y));
                    }
                }
            }
        }
        let (button_events, axis_events) =
            super::take_android_samples(&mut pending, plan.target, &button_samples, &axis_samples);
        for event in button_events {
            buttons.write(event);
        }
        for event in axis_events {
            axes.write(event);
        }
        if pad_edge {
            scan_gate.hint_input(frame, has_pad);
        }

        // --- rumble ---------------------------------------------------------------
        super::apply_rumble_android(&mut gamepads);
    }
}

#[cfg(target_os = "android")]
pub use android_backend::poll_android_gamepads;

/// Player scale for phone vibration (ADR-3464).
///
/// [`Gamepads::set_rumble_scale`] is the model: `0` turns vibration off, `1` (the default) plays
/// it as requested. Reduced motion does not change this scale. The raw device call stays
/// [`regia_platform::Haptics::vibrate`]; this type only multiplies the amplitude first.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct PhoneVibration {
    scale: Option<f32>,
}

impl PhoneVibration {
    /// Sets the scale. Clamped into `0..=1`; NaN reads as `1` (full, stored as the default).
    pub fn set_scale(&mut self, scale: f32) {
        let scale = if scale.is_nan() {
            1.0
        } else {
            scale.clamp(0.0, 1.0)
        };
        self.scale = (scale < 1.0).then_some(scale);
    }

    /// The scale in effect (`0..=1`).
    #[must_use]
    pub fn scale(&self) -> f32 {
        self.scale.unwrap_or(1.0)
    }

    /// `amplitude` after the player's scale. A non-finite amplitude reads as `0`.
    #[must_use]
    pub fn scaled_amplitude(&self, amplitude: f32) -> f32 {
        let amplitude = if amplitude.is_finite() {
            amplitude.clamp(0.0, 1.0)
        } else {
            0.0
        };
        amplitude * self.scale()
    }

    /// Vibrates the phone for `duration` at `amplitude` (`0..=1`), scaled by [`Self::scale`].
    /// Desktop builds succeed without moving the device.
    pub fn vibrate(
        &self,
        haptics: &regia_platform::Haptics,
        duration: Duration,
        amplitude: f32,
    ) -> Result<(), regia_platform::ServiceError> {
        haptics.vibrate(duration, self.scaled_amplitude(amplitude))
    }
}

/// Gamepad buttons from this frame's Android key events.
///
/// The runner writes a [`regia_platform::NativeKeyInput`] carrying the keycode as a number next to
/// every unidentified [`regia_platform::KeyboardInput`]; those are read when present. A frame with
/// none (an app that injects only the text form) falls back to parsing the physical-key text,
/// which accepts the hexadecimal form winit prints and decimal. Auto-repeat events are skipped: a
/// held button is already down.
#[cfg(any(target_os = "android", test))]
fn android_button_samples<'a>(
    native: impl IntoIterator<Item = &'a regia_platform::NativeKeyInput>,
    keys: impl IntoIterator<Item = &'a regia_platform::KeyboardInput>,
) -> Vec<(GamepadButton, ButtonState, f32)> {
    use crate::android_map::{android_keycode, button_from_akeycode};
    let sample = |state: ButtonState, button: GamepadButton| match state {
        ButtonState::Pressed => (button, ButtonState::Pressed, 1.0),
        ButtonState::Released => (button, ButtonState::Released, 0.0),
    };
    let mut saw_native = false;
    let mut out = Vec::new();
    for key in native {
        saw_native = true;
        if key.repeat {
            continue;
        }
        if let regia_platform::NativeKeyCode::Android(code) = key.code
            && let Some(button) = button_from_akeycode(code)
        {
            out.push(sample(key.state, button));
        }
    }
    if saw_native {
        return out;
    }
    for key in keys {
        if key.repeat {
            continue;
        }
        if let Some(button) = android_keycode(&key.physical_key).and_then(button_from_akeycode) {
            out.push(sample(key.state, button));
        }
    }
    out
}

/// Controller-axis state of the Android backend between frames (ADR-16084).
///
/// The generated activity keeps the latest raw axes per device; the backend polls that snapshot
/// and writes only the values that changed since it last wrote them, per device and axis.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
pub struct AndroidAxisState {
    /// The last value written per device and axis.
    last: BTreeMap<(u64, GamepadAxis), f32>,
    /// Frame of the last poll while no pad was connected.
    idle_poll_at: Option<u64>,
}

#[cfg(any(target_os = "android", test))]
impl AndroidAxisState {
    /// Whether to read the activity's snapshot this frame: every frame while a pad is connected,
    /// otherwise once per [`ANDROID_GAMEPAD_INPUT_RESCAN_FRAMES`], so a pad that has only moved a
    /// stick is still found.
    fn poll_due(&mut self, frame: u64, has_connected_pad: bool) -> bool {
        if has_connected_pad {
            self.idle_poll_at = None;
            return true;
        }
        let due = self
            .idle_poll_at
            .is_none_or(|last| frame < last || frame - last >= ANDROID_GAMEPAD_INPUT_RESCAN_FRAMES);
        if due {
            self.idle_poll_at = Some(frame);
        }
        due
    }

    /// Drops what was written for `device`, so a reconnect writes its axes again.
    fn forget(&mut self, device: u64) {
        self.last.retain(|(id, _), _| *id != device);
    }

    /// Axis messages for this frame's snapshot. A device in `connected` gets one message per
    /// axis whose value changed since the last write. Returns `true` as the second value when the
    /// snapshot names a device that is neither connected nor `connecting` this frame, so the caller
    /// can ask for a device scan. A connecting device's axes are written next frame, after its
    /// connect message has been applied.
    fn changes(
        &mut self,
        pads: &[regia_platform::NativePadAxes],
        connected: &BTreeSet<u64>,
        connecting: &BTreeSet<u64>,
    ) -> (Vec<GamepadAxisChanged>, bool) {
        let mut events = Vec::new();
        let mut unknown = false;
        for pad in pads {
            let Ok(device) = u64::try_from(pad.device) else {
                continue;
            };
            if !connected.contains(&device) {
                unknown |= !connecting.contains(&device);
                continue;
            }
            for (axis, value) in crate::android_map::pad_axes_from_native(pad) {
                let previous = self.last.insert((device, axis), value);
                if previous != Some(value) {
                    events.push(GamepadAxisChanged { device, axis, value });
                }
            }
        }
        (events, unknown)
    }
}

/// Button edges kept while no real device id exists. A missing device must not grow this
/// without bound; older edges are dropped first.
#[cfg(any(target_os = "android", test))]
const MAX_PENDING_ANDROID_BUTTONS: usize = 64;

/// Button and axis samples that arrived before a real Android device id existed.
///
/// The Android poll system keeps one of these in a `Local`. It is not part of the
/// input config or the saved project. Desktop builds do not construct it. Button
/// samples stay in arrival order, so a press and a release in one poll are both edges.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
pub struct AndroidPendingSamples {
    /// Press and release samples in arrival order. Last-state coalescing drops a click.
    buttons: Vec<(GamepadButton, ButtonState, f32)>,
    axes: BTreeMap<GamepadAxis, f32>,
}

/// What one Android enumerate step should tell [`update_gamepads`].
#[cfg(any(target_os = "android", test))]
struct AndroidDevicePlan {
    connect: Vec<(u64, String)>,
    disconnect: Vec<u64>,
    /// Pad that receives this frame's buttons and axes. `None` until a real id exists.
    target: Option<u64>,
}

/// Connect and disconnect plan for one Android frame.
///
/// `enumerated` is `None` on frames that do not query `InputManager`. `Some` is the query
/// result. An empty list leaves the current pads in place: a failed query and "no devices"
/// are the same `Vec`, and dropping every pad on that result deletes held buttons. A
/// non-empty list connects those ids and disconnects a connected id the list omits.
/// The target is the lowest remaining id. There is no invented device 0.
#[cfg(any(target_os = "android", test))]
fn plan_android_devices(gamepads: &Gamepads, enumerated: Option<&[(u64, String)]>) -> AndroidDevicePlan {
    let mut ids: BTreeSet<u64> = gamepads.pads().map(|(id, _)| id).collect();
    let mut connect = Vec::new();
    let mut disconnect = Vec::new();
    if let Some(found) = enumerated
        && !found.is_empty()
    {
        let seen: BTreeSet<u64> = found.iter().map(|(id, _)| *id).collect();
        for (id, name) in found {
            if gamepads.name(*id) != Some(name.as_str()) {
                connect.push((*id, name.clone()));
            }
            ids.insert(*id);
        }
        for id in gamepads.pads().map(|(id, _)| id).collect::<Vec<_>>() {
            if !seen.contains(&id) {
                disconnect.push(id);
                ids.remove(&id);
            }
        }
    }
    AndroidDevicePlan {
        connect,
        disconnect,
        target: ids.iter().next().copied(),
    }
}

/// Keeps button and axis samples until a real device id exists, then emits them at
/// `target`. Samples that arrive before the first enumerate are not written to device 0.
/// Once a target exists, this frame's samples (and anything still pending) are emitted
/// and the buffer is cleared, so a held button is not repeated on later frames.
#[cfg(any(target_os = "android", test))]
fn take_android_samples(
    pending: &mut AndroidPendingSamples,
    target: Option<u64>,
    buttons: &[(GamepadButton, ButtonState, f32)],
    axes: &[(GamepadAxis, f32)],
) -> (Vec<GamepadButtonChanged>, Vec<GamepadAxisChanged>) {
    for (axis, value) in axes {
        pending.axes.insert(*axis, *value);
    }
    let Some(device) = target else {
        pending.buttons.extend(buttons.iter().copied());
        if pending.buttons.len() > MAX_PENDING_ANDROID_BUTTONS {
            let overflow = pending.buttons.len() - MAX_PENDING_ANDROID_BUTTONS;
            pending.buttons.drain(0..overflow);
        }
        return (Vec::new(), Vec::new());
    };
    let mut button_events = Vec::with_capacity(pending.buttons.len() + buttons.len());
    for (button, state, value) in pending.buttons.drain(..) {
        button_events.push(GamepadButtonChanged {
            device,
            button,
            state,
            value,
        });
    }
    for &(button, state, value) in buttons {
        button_events.push(GamepadButtonChanged {
            device,
            button,
            state,
            value,
        });
    }
    let axis_events = pending
        .axes
        .iter()
        .map(|(axis, value)| GamepadAxisChanged {
            device,
            axis: *axis,
            value: *value,
        })
        .collect();
    pending.axes.clear();
    (button_events, axis_events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Devices;

    pub(super) fn app_with_gamepads() -> App {
        let mut app = App::new();
        app.add_message::<GamepadConnected>()
            .add_message::<GamepadDisconnected>()
            .add_message::<GamepadButtonChanged>()
            .add_message::<GamepadAxisChanged>()
            .add_message::<GamepadMotion>()
            .add_message::<RumbleRequest>()
            .init_resource::<crate::device::LastUsedDevice>()
            .init_resource::<Gamepads>()
            .add_systems(PreUpdate, update_gamepads);
        app
    }

    /// Without a device backend (the `devices`-less server build) nothing drains the rumble
    /// queue; it must stay bounded instead of growing every frame.
    #[test]
    fn rumble_queue_stays_bounded_without_a_backend() {
        let mut app = app_with_gamepads();
        for frame in 0..100u64 {
            for i in 0..50u64 {
                app.world_mut().write_message(RumbleRequest {
                    device: frame * 50 + i,
                    strength: 1.0,
                    duration: Duration::from_millis(100),
                });
            }
            app.world_mut()
                .resource_mut::<Gamepads>()
                .rumble(frame, 0.5, Duration::from_millis(50));
            app.update();
        }
        let queued = &app.world().resource::<Gamepads>().rumble;
        assert!(queued.len() <= 64, "{} rumble requests queued", queued.len());
        // The newest requests survive.
        assert_eq!(queued.last().map(|r| r.0), Some(99 * 50 + 49));
    }

    /// Sixty frames of an unchanged device set must walk InputManager once, then once more
    /// when a connect is hinted. The old gate walked on every multiple of 30.
    #[test]
    fn android_gamepad_scan_runs_once_across_sixty_frames_until_a_connect() {
        let mut gate = GamepadScanGate::default();
        let mut gamepads = Gamepads::default();
        let mut walks = 0u32;
        let mut connects = Vec::new();
        for frame in 1..=60 {
            if gate.due(frame) {
                walks += 1;
                note_gamepad_scan(
                    &mut gamepads,
                    [(1u64, "Pad".to_string())],
                    |event| connects.push(event),
                    |_| {},
                );
            }
        }
        assert_eq!(walks, 1, "InputManager walks in 60 stable frames: {walks}");
        assert_eq!(gamepads.connected(), 1);
        assert_eq!(connects.len(), 1);

        gate.hint_device_change();
        let mut hinted = 0u32;
        if gate.due(61) {
            hinted += 1;
            note_gamepad_scan(
                &mut gamepads,
                [(1u64, "Pad".to_string()), (2, "Second".to_string())],
                |event| connects.push(event),
                |_| {},
            );
        }
        assert_eq!(
            hinted, 1,
            "a connect hint must walk again before the fallback interval"
        );
        assert_eq!(gamepads.connected(), 2);
        assert_eq!(gamepads.name(2), Some("Second"));
        // The pad that was already listed is not reported again.
        assert_eq!(connects.len(), 2);
    }

    /// Frame 31 is not a multiple of 30. Only a connect hint walks there.
    #[test]
    fn a_connect_hint_walks_input_manager_before_the_fallback() {
        let mut gate = GamepadScanGate::default();
        assert!(gate.due(30), "the first walk is due");
        gate.hint_device_change();
        assert!(
            gate.due(31),
            "frame 31 is inside the old 30-frame step; only a connect hint walks again"
        );
        assert!(
            !gate.due(32),
            "the hint is one walk, then the fallback interval applies"
        );
    }

    /// The fallback is 600 frames, not the old 30-frame step. A clock that jumps backwards walks.
    #[test]
    fn the_fallback_walk_is_six_hundred_frames_and_a_backwards_clock_walks() {
        let mut gate = GamepadScanGate::default();
        assert!(gate.due(1), "the first poll walks");
        assert!(!gate.due(30), "frame 30 is no longer a walk");
        assert!(
            !gate.due(600),
            "599 frames after frame 1 is still inside the window"
        );
        assert!(gate.due(601), "600 frames after frame 1 walks again");
        assert!(
            gate.due(100),
            "a frame clock that went backwards starts a new window"
        );
        assert!(
            !gate.due(699),
            "the new window is measured from the backwards walk"
        );
        assert!(gate.due(700));
    }

    fn native_key(
        code: regia_platform::NativeKeyCode,
        state: ButtonState,
        repeat: bool,
    ) -> regia_platform::NativeKeyInput {
        regia_platform::NativeKeyInput {
            window: Entity::PLACEHOLDER,
            code,
            state,
            repeat,
            timestamp: regia_platform::InputTimestamp::ZERO,
        }
    }

    fn text_key(physical_key: &str, state: ButtonState) -> regia_platform::KeyboardInput {
        regia_platform::KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: physical_key.to_owned(),
            logical_key: String::new(),
            state,
            repeat: false,
            timestamp: regia_platform::InputTimestamp::ZERO,
        }
    }

    /// The runner writes winit's hexadecimal text and the numeric code for each pad button; the
    /// numeric message wins and the text is not counted a second time.
    #[test]
    fn android_buttons_come_from_the_numeric_keycode_once() {
        use regia_platform::NativeKeyCode::{Android, Xkb};
        let native = [
            native_key(Android(96), ButtonState::Pressed, false),
            native_key(Android(96), ButtonState::Pressed, true),
            native_key(Android(108), ButtonState::Released, false),
            native_key(Android(19), ButtonState::Pressed, false),
            native_key(Xkb(96), ButtonState::Pressed, false),
        ];
        let text = [
            text_key("Unidentified(Android(0x0060))", ButtonState::Pressed),
            text_key("Unidentified(Android(0x006C))", ButtonState::Released),
        ];
        assert_eq!(
            android_button_samples(&native, &text),
            vec![
                (GamepadButton::South, ButtonState::Pressed, 1.0),
                (GamepadButton::Start, ButtonState::Released, 0.0),
            ],
            "repeat, D-pad and non-Android codes are not pad buttons; text is not re-read"
        );
    }

    /// Without numeric messages (text-only injection), the hexadecimal text winit prints still
    /// maps, and so does decimal text.
    #[test]
    fn android_buttons_fall_back_to_hex_or_decimal_key_text() {
        let text = [
            text_key("Unidentified(Android(0x0060))", ButtonState::Pressed),
            text_key("Unidentified(Android(0x0060))", ButtonState::Released),
            text_key("Unidentified(Android(103))", ButtonState::Pressed),
            text_key("KeyA", ButtonState::Pressed),
        ];
        assert_eq!(
            android_button_samples(&[], &text),
            vec![
                (GamepadButton::South, ButtonState::Pressed, 1.0),
                (GamepadButton::South, ButtonState::Released, 0.0),
                (GamepadButton::RightShoulder, ButtonState::Pressed, 1.0),
            ]
        );
    }

    fn native_pad(device: i32, set: &[(u32, f32)]) -> regia_platform::NativePadAxes {
        let mut values = [f32::NAN; regia_platform::NATIVE_PAD_AXES.len()];
        for &(id, value) in set {
            if let Some(index) = regia_platform::NATIVE_PAD_AXES.iter().position(|&a| a == id) {
                values[index] = value;
            }
        }
        regia_platform::NativePadAxes {
            device,
            values,
            flat: [0.0; regia_platform::NATIVE_PAD_AXES.len()],
        }
    }

    #[test]
    fn android_axis_snapshots_write_only_changes_for_connected_pads() {
        let mut state = AndroidAxisState::default();
        let connected: BTreeSet<u64> = [4].into();
        let none = BTreeSet::new();
        // AXIS_X, AXIS_Y, AXIS_Z, AXIS_RZ, AXIS_LTRIGGER.
        let pad = native_pad(4, &[(0, 0.5), (1, 0.0), (11, -0.25), (14, 0.5), (17, 0.75)]);
        let (events, unknown) = state.changes(&[pad], &connected, &none);
        assert!(!unknown);
        let got: Vec<(GamepadAxis, f32)> = events.iter().map(|e| (e.axis, e.value)).collect();
        assert_eq!(
            got,
            vec![
                (GamepadAxis::LeftStickX, 0.5),
                (GamepadAxis::LeftStickY, 0.0),
                (GamepadAxis::RightStickX, -0.25),
                (GamepadAxis::RightStickY, -0.5),
                (GamepadAxis::LeftTrigger, 0.75),
            ]
        );
        assert!(events.iter().all(|e| e.device == 4));
        // The same snapshot again writes nothing; one moved axis writes one message.
        assert!(state.changes(&[pad], &connected, &none).0.is_empty());
        let moved = native_pad(4, &[(0, 0.5), (1, 0.0), (11, -0.25), (14, 0.5), (17, 0.0)]);
        let (events, _) = state.changes(&[moved], &connected, &none);
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].axis, events[0].value), (GamepadAxis::LeftTrigger, 0.0));
        // After a disconnect the device's axes are written again on reconnect.
        state.forget(4);
        assert_eq!(state.changes(&[moved], &connected, &none).0.len(), 5);
    }

    #[test]
    fn android_axes_of_an_unknown_device_ask_for_a_scan_but_a_connecting_one_waits() {
        let mut state = AndroidAxisState::default();
        let pad = native_pad(9, &[(0, 1.0), (1, 0.0)]);
        let (events, unknown) = state.changes(&[pad], &BTreeSet::new(), &BTreeSet::new());
        assert!(events.is_empty());
        assert!(unknown, "an id InputManager has not reported asks for a scan");
        let connecting: BTreeSet<u64> = [9].into();
        let (events, unknown) = state.changes(&[pad], &BTreeSet::new(), &connecting);
        assert!(
            events.is_empty(),
            "written next frame, after the connect is applied"
        );
        assert!(!unknown);
        // The values were never written, so the first frame as a connected pad writes them.
        let (events, _) = state.changes(&[pad], &connecting, &BTreeSet::new());
        assert_eq!(events.len(), 2);
        // A negative id is not a device.
        let (events, unknown) = state.changes(
            &[native_pad(-1, &[(0, 1.0), (1, 0.0)])],
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert!(events.is_empty() && !unknown);
    }

    #[test]
    fn android_axis_poll_runs_every_frame_with_a_pad_and_every_30_without() {
        let mut state = AndroidAxisState::default();
        assert!(state.poll_due(0, false), "the first idle frame polls");
        assert!(!state.poll_due(1, false));
        assert!(!state.poll_due(29, false));
        assert!(state.poll_due(30, false));
        assert!(state.poll_due(31, true));
        assert!(state.poll_due(32, true));
        assert!(
            state.poll_due(33, false),
            "the idle cadence restarts after a pad leaves"
        );
        assert!(!state.poll_due(34, false));
        assert!(state.poll_due(5, false), "a clock that went backwards polls");
    }

    #[test]
    fn connection_and_button_lifecycle_from_messages() {
        let mut app = app_with_gamepads();
        app.world_mut().write_message(GamepadConnected {
            device: 7,
            name: "Test Pad".into(),
        });
        app.update();

        let gamepads = app.world().resource::<Gamepads>();
        assert_eq!(gamepads.connected(), 1);
        assert_eq!(gamepads.name(7), Some("Test Pad"));

        app.world_mut().write_message(GamepadButtonChanged {
            device: 7,
            button: GamepadButton::South,
            state: ButtonState::Pressed,
            value: 1.0,
        });
        app.world_mut().write_message(GamepadAxisChanged {
            device: 7,
            axis: GamepadAxis::LeftStickY,
            value: -0.75,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            assert!(gamepads.pressed(7, GamepadButton::South));
            assert_eq!(gamepads.just_pressed(GamepadButton::South), Some(7));
            assert_eq!(gamepads.axis(7, GamepadAxis::LeftStickY), -0.75);
        }

        // Analog trigger edge at the threshold; edges reset the next frame.
        app.world_mut().write_message(GamepadButtonChanged {
            device: 7,
            button: GamepadButton::LeftTrigger,
            state: ButtonState::Pressed,
            value: 0.4,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            assert!(
                !gamepads.pressed(7, GamepadButton::LeftTrigger),
                "0.4 < threshold"
            );
            assert_eq!(
                gamepads
                    .pad(7)
                    .map(|p| p.button_value(GamepadButton::LeftTrigger)),
                Some(0.4),
                "analog value preserved even below the threshold"
            );
            assert_eq!(gamepads.just_pressed(GamepadButton::South), None, "edge cleared");
        }

        app.world_mut().write_message(GamepadDisconnected { device: 7 });
        app.update();
        let gamepads = app.world().resource::<Gamepads>();
        assert_eq!(gamepads.connected(), 0);
        assert!(gamepads.pad(7).is_none());
        assert!(gamepads.pads.is_empty(), "disconnect removes the map entry");
    }

    #[test]
    fn devices_view_combines_pads_and_respects_filters() {
        let mut gamepads = Gamepads::default();
        let mut pad = Pad {
            name: "p".into(),
            ..Default::default()
        };
        pad.buttons.insert(
            GamepadButton::LeftTrigger,
            PadButton {
                value: 0.7,
                ..Default::default()
            },
        );
        gamepads.pads.insert(1, pad);
        let (keyboard, mouse) = (
            crate::device::Keyboard::default(),
            crate::device::Mouse::default(),
        );
        let devices = Devices::new(&keyboard, &mouse, &gamepads);
        assert!((devices.max_button_value(GamepadButton::LeftTrigger) - 0.7).abs() < 1e-6);
        let filtered = Devices {
            pad: Some(2),
            ..devices
        };
        assert_eq!(filtered.max_button_value(GamepadButton::LeftTrigger), 0.0);
    }

    #[test]
    fn devices_axis_prefers_the_pad_with_the_largest_magnitude() {
        let mut gamepads = Gamepads::default();
        for (id, value) in [(0u64, 0.0f32), (1, -0.6)] {
            // A pad with a name is connected; `pads()` skips unnamed entries.
            let mut pad = Pad {
                name: format!("pad {id}"),
                ..Pad::default()
            };
            pad.axes.insert(GamepadAxis::LeftStickX, value);
            gamepads.pads.insert(id, pad);
        }
        let (keyboard, mouse) = (
            crate::device::Keyboard::default(),
            crate::device::Mouse::default(),
        );
        let devices = Devices::new(&keyboard, &mouse, &gamepads);
        assert!((devices.axis(GamepadAxis::LeftStickX) + 0.6).abs() < 1e-6);
        let only_idle = Devices {
            pad: Some(0),
            ..devices
        };
        assert_eq!(only_idle.axis(GamepadAxis::LeftStickX), 0.0);
    }

    #[test]
    fn analog_edges_clamp_rumble_and_the_first_pad() {
        let mut app = app_with_gamepads();
        assert_eq!(app.world().resource::<Gamepads>().first(), None);
        assert_eq!(
            app.world()
                .resource::<Gamepads>()
                .just_released(GamepadButton::South),
            None
        );

        // A button or axis before Connected still creates a usable pad, with a placeholder name,
        // and out-of-range magnitudes are clamped into the canonical ranges.
        app.world_mut().write_message(GamepadButtonChanged {
            device: 4,
            button: GamepadButton::South,
            state: ButtonState::Pressed,
            value: 1.5,
        });
        app.world_mut().write_message(GamepadAxisChanged {
            device: 5,
            axis: GamepadAxis::LeftStickY,
            value: -2.0,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            assert_eq!(gamepads.name(4), Some("gamepad"));
            assert_eq!(
                gamepads.pad(4).map(|pad| pad.button_value(GamepadButton::South)),
                Some(1.0),
                "button values clamp to 1"
            );
            assert!(gamepads.pressed(4, GamepadButton::South));
            assert_eq!(gamepads.name(5), Some("gamepad"));
            assert_eq!(
                gamepads.axis(5, GamepadAxis::LeftStickY),
                -1.0,
                "axes clamp to -1"
            );
            assert_eq!(gamepads.first(), Some(4), "ids are ordered");
        }

        app.world_mut().write_message(GamepadConnected {
            device: 4,
            name: "Renamed".into(),
        });
        app.world_mut().write_message(GamepadConnected {
            device: 2,
            name: "Low".into(),
        });
        app.update();
        assert_eq!(app.world().resource::<Gamepads>().name(4), Some("Renamed"));
        assert_eq!(app.world().resource::<Gamepads>().first(), Some(2));

        // The threshold is exclusive: 0.5 is still released, and dropping onto it is a release.
        app.world_mut().write_message(GamepadButtonChanged {
            device: 2,
            button: GamepadButton::South,
            state: ButtonState::Pressed,
            value: 0.5,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            assert!(!gamepads.pressed(2, GamepadButton::South));
            assert_eq!(
                gamepads.pad(2).map(|pad| pad.button_value(GamepadButton::South)),
                Some(0.5)
            );
            assert!(gamepads.pressed(4, GamepadButton::South), "pad 4 stays down");
            assert_eq!(
                gamepads.just_pressed(GamepadButton::South),
                None,
                "the edge from the earlier frame was cleared"
            );
            assert_eq!(gamepads.just_released(GamepadButton::South), None);
        }
        app.world_mut().write_message(GamepadButtonChanged {
            device: 2,
            button: GamepadButton::South,
            state: ButtonState::Pressed,
            value: 0.75,
        });
        app.update();
        assert_eq!(
            app.world()
                .resource::<Gamepads>()
                .just_pressed(GamepadButton::South),
            Some(2)
        );
        app.world_mut().write_message(GamepadButtonChanged {
            device: 2,
            button: GamepadButton::South,
            state: ButtonState::Released,
            value: 0.5,
        });
        app.world_mut().write_message(GamepadButtonChanged {
            device: 4,
            button: GamepadButton::South,
            state: ButtonState::Released,
            value: -0.25,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            assert!(!gamepads.pressed(2, GamepadButton::South));
            assert!(!gamepads.pressed(4, GamepadButton::South));
            assert_eq!(
                gamepads.pad(4).map(|pad| pad.button_value(GamepadButton::South)),
                Some(0.0),
                "negative button values clamp to 0"
            );
            assert_eq!(
                gamepads.just_released(GamepadButton::South),
                Some(2),
                "the lower id is reported when several pads release together"
            );
        }

        // Press and release in one frame record both edges; the stored value is the last event.
        app.world_mut().write_message(GamepadButtonChanged {
            device: 2,
            button: GamepadButton::East,
            state: ButtonState::Pressed,
            value: 1.0,
        });
        app.world_mut().write_message(GamepadButtonChanged {
            device: 2,
            button: GamepadButton::East,
            state: ButtonState::Released,
            value: 0.0,
        });
        app.world_mut().write_message(GamepadAxisChanged {
            device: 2,
            axis: GamepadAxis::RightStickX,
            value: 1.5,
        });
        app.update();
        {
            let gamepads = app.world().resource::<Gamepads>();
            let east = gamepads
                .pad(2)
                .and_then(|pad| pad.buttons.get(&GamepadButton::East))
                .copied()
                .expect("east was reported");
            assert!(east.just_pressed && east.just_released);
            assert_eq!(east.value, 0.0);
            assert!(!gamepads.pressed(2, GamepadButton::East));
            assert_eq!(gamepads.just_pressed(GamepadButton::East), Some(2));
            assert_eq!(gamepads.just_released(GamepadButton::East), Some(2));
            assert_eq!(gamepads.axis(2, GamepadAxis::RightStickX), 1.0);
        }

        app.world_mut().write_message(GamepadDisconnected { device: 2 });
        app.world_mut().write_message(GamepadDisconnected { device: 99 });
        app.update();
        assert_eq!(app.world().resource::<Gamepads>().first(), Some(4));
        assert!(app.world().resource::<Gamepads>().pad(2).is_none());

        app.world_mut()
            .resource_mut::<Gamepads>()
            .rumble(4, 1.5, Duration::from_millis(30));
        app.world_mut()
            .resource_mut::<Gamepads>()
            .rumble(4, -0.2, Duration::from_secs(1));
        app.world_mut().write_message(RumbleRequest {
            device: 4,
            strength: 0.25,
            duration: Duration::from_millis(5),
        });
        app.update();
        assert_eq!(
            app.world().resource::<Gamepads>().rumble,
            vec![
                (4, 1.0, Duration::from_millis(30)),
                (4, 0.0, Duration::from_secs(1)),
                (4, 0.25, Duration::from_millis(5)),
            ]
        );
    }

    #[test]
    fn the_rumble_scale_turns_every_request_down_or_off() {
        let mut app = app_with_gamepads();
        assert_eq!(app.world().resource::<Gamepads>().rumble_scale(), 1.0);
        app.world_mut().resource_mut::<Gamepads>().set_rumble_scale(0.5);
        app.world_mut()
            .resource_mut::<Gamepads>()
            .rumble(1, 0.8, Duration::from_millis(10));
        app.world_mut().write_message(RumbleRequest {
            device: 1,
            strength: 0.5,
            duration: Duration::from_millis(20),
        });
        app.update();
        assert_eq!(
            std::mem::take(&mut app.world_mut().resource_mut::<Gamepads>().rumble),
            vec![
                (1, 0.4, Duration::from_millis(10)),
                (1, 0.25, Duration::from_millis(20)),
            ]
        );
        // Off: requests still queue (a stop is a stop) but at zero strength.
        let mut pads = app.world_mut().resource_mut::<Gamepads>();
        pads.set_rumble_scale(0.0);
        pads.rumble(1, 1.0, Duration::from_millis(10));
        assert_eq!(pads.rumble, vec![(1, 0.0, Duration::from_millis(10))]);
        // Out-of-range and NaN values clamp; 1 is the default again.
        pads.set_rumble_scale(7.0);
        assert_eq!(pads.rumble_scale(), 1.0);
        pads.set_rumble_scale(f32::NAN);
        assert_eq!(pads.rumble_scale(), 1.0);
        pads.set_rumble_scale(-1.0);
        assert_eq!(pads.rumble_scale(), 0.0);
    }

    #[test]
    fn phone_vibration_scales_amplitude_and_desktop_accepts_it() {
        let mut phone = PhoneVibration::default();
        assert_eq!(phone.scale(), 1.0);
        assert_eq!(phone.scaled_amplitude(0.5), 0.5);
        phone.set_scale(0.5);
        assert_eq!(phone.scale(), 0.5);
        assert_eq!(phone.scaled_amplitude(1.0), 0.5);
        phone.set_scale(0.0);
        assert_eq!(phone.scaled_amplitude(1.0), 0.0);
        phone.set_scale(f32::NAN);
        assert_eq!(phone.scale(), 1.0);
        phone.set_scale(2.0);
        assert_eq!(phone.scale(), 1.0);
        phone.set_scale(-1.0);
        assert_eq!(phone.scale(), 0.0);
        phone.set_scale(0.5);
        let haptics = regia_platform::Haptics::default();
        assert!(phone.vibrate(&haptics, Duration::from_millis(10), 1.0).is_ok());
    }

    /// Drives the Android attribution helpers the way `poll_android_gamepads` does:
    /// connect and disconnect messages first, then this frame's buttons, then
    /// [`update_gamepads`].
    fn dispatch_android_frame(
        app: &mut App,
        pending: &mut AndroidPendingSamples,
        enumerated: Option<Vec<(u64, String)>>,
        buttons: &[(GamepadButton, ButtonState, f32)],
    ) {
        let plan = plan_android_devices(app.world().resource::<Gamepads>(), enumerated.as_deref());
        for (device, name) in plan.connect {
            app.world_mut().write_message(GamepadConnected { device, name });
        }
        for device in plan.disconnect {
            app.world_mut().write_message(GamepadDisconnected { device });
        }
        let (button_events, axis_events) = take_android_samples(pending, plan.target, buttons, &[]);
        for event in button_events {
            app.world_mut().write_message(event);
        }
        for event in axis_events {
            app.world_mut().write_message(event);
        }
        app.update();
    }

    #[test]
    fn android_buttons_wait_for_a_real_device_and_survive_an_empty_enumerate() {
        let mut app = app_with_gamepads();
        let mut pending = AndroidPendingSamples::default();

        // Frame 1 is not an enumerate frame. South is held. Nothing may land on
        // an invented device 0.
        dispatch_android_frame(
            &mut app,
            &mut pending,
            None,
            &[(GamepadButton::South, ButtonState::Pressed, 1.0)],
        );
        {
            let pads = app.world().resource::<Gamepads>();
            assert!(pads.pad(0).is_none(), "no invented device 0");
            assert_eq!(pads.connected(), 0);
        }

        // Frame 30: device 3 is enumerated. winit does not repeat the button down.
        // The held sample must be down on id 3.
        dispatch_android_frame(&mut app, &mut pending, Some(vec![(3, "Pad".into())]), &[]);
        {
            let pads = app.world().resource::<Gamepads>();
            assert!(pads.pad(0).is_none(), "device 0 was never a pad");
            assert!(
                pads.pressed(3, GamepadButton::South),
                "the button held since before enumerate is down on device 3"
            );
            assert_eq!(pads.name(3), Some("Pad"));
        }

        // An empty enumerate (JNI failure, or no devices reported) leaves the pad
        // and its held button in place.
        dispatch_android_frame(&mut app, &mut pending, Some(vec![]), &[]);
        {
            let pads = app.world().resource::<Gamepads>();
            assert_eq!(pads.connected(), 1);
            assert!(pads.pressed(3, GamepadButton::South));
            assert_eq!(pads.name(3), Some("Pad"));
        }

        // A later non-empty enumerate that omits 3 and lists 5 disconnects 3.
        dispatch_android_frame(&mut app, &mut pending, Some(vec![(5, "Other".into())]), &[]);
        {
            let pads = app.world().resource::<Gamepads>();
            assert!(pads.pad(3).is_none(), "a listed set that omits 3 disconnects it");
            assert_eq!(pads.name(5), Some("Other"));
        }
    }

    /// A press and a release in one poll are two edges. Coalescing to the last state drops
    /// the click: `update_gamepads` only keeps `just_pressed` when it sees the press.
    #[test]
    fn audfix_android_press_and_release_keeps_both_edges() {
        let mut pending = AndroidPendingSamples::default();
        let (buttons, _) = take_android_samples(
            &mut pending,
            Some(3),
            &[
                (GamepadButton::South, ButtonState::Pressed, 1.0),
                (GamepadButton::South, ButtonState::Released, 0.0),
            ],
            &[],
        );
        assert_eq!(
            buttons.len(),
            2,
            "press then release must both be emitted, got {buttons:?}"
        );
        assert_eq!(buttons[0].state, ButtonState::Pressed);
        assert_eq!(buttons[0].value, 1.0);
        assert_eq!(buttons[1].state, ButtonState::Released);
        assert_eq!(buttons[1].value, 0.0);
        assert!(
            pending.buttons.is_empty(),
            "a known device does not keep the edges"
        );
    }

    /// A press and a release in one Android batch must both reach [`update_gamepads`].
    /// Collapsing them to the last sample drops the tap: the button was never down, so
    /// the release is not an edge either.
    #[test]
    fn android_same_frame_press_and_release_keeps_both_edges() {
        let mut app = app_with_gamepads();
        let mut pending = AndroidPendingSamples::default();
        dispatch_android_frame(&mut app, &mut pending, Some(vec![(3, "Pad".into())]), &[]);
        dispatch_android_frame(
            &mut app,
            &mut pending,
            None,
            &[
                (GamepadButton::East, ButtonState::Pressed, 1.0),
                (GamepadButton::East, ButtonState::Released, 0.0),
            ],
        );
        {
            let pads = app.world().resource::<Gamepads>();
            let east = pads
                .pad(3)
                .and_then(|pad| pad.buttons.get(&GamepadButton::East))
                .copied()
                .expect("east was reported");
            assert!(
                east.just_pressed && east.just_released,
                "a same-frame tap keeps both edges, value {east:?}"
            );
            assert_eq!(east.value, 0.0);
            assert!(!pads.pressed(3, GamepadButton::East));
        }
        dispatch_android_frame(&mut app, &mut pending, None, &[]);
        let pads = app.world().resource::<Gamepads>();
        assert_eq!(pads.just_pressed(GamepadButton::East), None);
        assert_eq!(pads.just_released(GamepadButton::East), None);
    }
}

#[cfg(test)]
mod hotplug_tests {
    use super::*;

    #[test]
    fn enumeration_announces_second_pad_without_reannouncing_first() {
        let mut gamepads = Gamepads::default();
        gamepads.pads.entry(1).or_default().name = "First".into();
        gamepads.pads.get_mut(&1).expect("first").buttons.insert(
            GamepadButton::South,
            PadButton {
                value: 1.0,
                ..PadButton::default()
            },
        );
        let found = missing_gamepads(&gamepads, [(1, "First"), (2, "Second")], |name| *name);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].device, 2);
        assert!(
            gamepads.pressed(1, GamepadButton::South),
            "the first pad stays held"
        );
        gamepads.pads.entry(2).or_default().name = "Second".into();
        assert!(missing_gamepads(&gamepads, [(1, "First"), (2, "Second")], |name| *name).is_empty());
    }

    #[test]
    fn android_input_without_a_known_pad_still_hints_the_next_poll() {
        let mut gate = GamepadScanGate::default();
        assert!(gate.due(1));
        gate.hint_input(2, false);
        assert!(
            gate.due(3),
            "keep the original immediate first-pad discovery hint"
        );
    }

    #[test]
    fn android_active_input_discovers_additional_pads_without_per_frame_scans() {
        let mut gate = GamepadScanGate::default();
        assert!(gate.due(1));
        for frame in 2..31 {
            gate.hint_input(frame, true);
            assert!(!gate.due(frame));
        }
        gate.hint_input(31, true);
        assert!(
            gate.due(32),
            "active input hints a full-list scan even with a pad connected"
        );
        assert!(!gate.due(33));
    }

    #[test]
    fn android_one_input_hint_survives_the_scan_cooldown() {
        let mut gate = GamepadScanGate::default();
        assert!(gate.due(100));
        gate.hint_input(101, true);
        for frame in 102..130 {
            assert!(!gate.due(frame));
        }
        assert!(
            gate.due(130),
            "one edge must survive until the bounded scan is due"
        );
        assert!(!gate.due(131), "the pending hint is consumed once");
    }

    #[test]
    fn android_enumeration_finds_second_pad_while_first_is_held() {
        let mut gamepads = Gamepads::default();
        gamepads.pads.entry(1).or_default().name = "First".into();
        let plan = plan_android_devices(&gamepads, Some(&[(1, "First".into()), (2, "Second".into())]));
        assert_eq!(plan.connect, vec![(2, "Second".into())]);
        assert!(plan.disconnect.is_empty());
        assert_eq!(plan.target, Some(1));
    }

    #[test]
    fn a_described_pad_lists_its_info_and_raw_elements_until_it_disconnects() {
        let mut app = super::tests::app_with_gamepads();
        app.world_mut().write_message(GamepadConnected {
            device: 9,
            name: "test throttle".into(),
        });
        let mut info = PadInfo::new(PadMapping::Driver);
        info.vendor_id = Some(0x1234);
        info.product_id = Some(0x5678);
        info.axis_codes.insert(GamepadAxis::LeftStickX, 0x0003_0000);
        app.world_mut()
            .resource_mut::<Gamepads>()
            .describe_pad(9, info.clone());
        for (axis, value) in [(GamepadAxis::Raw(0x23), 0.5), (GamepadAxis::Raw(0x06), -3.0)] {
            app.world_mut().write_message(GamepadAxisChanged {
                device: 9,
                axis,
                value,
            });
        }
        app.world_mut().write_message(GamepadButtonChanged {
            device: 9,
            button: GamepadButton::Raw(0x2c),
            state: ButtonState::Pressed,
            value: 1.0,
        });
        app.update();

        let gamepads = app.world().resource::<Gamepads>();
        let pad = gamepads.pad(9).expect("connected");
        assert_eq!(&pad.info, &info, "the Connected message keeps the description");
        assert_eq!(
            pad.raw_axes().collect::<Vec<_>>(),
            vec![(0x06, -1.0), (0x23, 0.5)]
        );
        let buttons: Vec<_> = pad
            .raw_buttons()
            .map(|(code, b)| (code, b.just_pressed))
            .collect();
        assert_eq!(buttons, vec![(0x2c, true)]);
        assert!(gamepads.pressed(9, GamepadButton::Raw(0x2c)));
        assert!(!gamepads.pressed(9, GamepadButton::Raw(0x2d)));
        assert_eq!(gamepads.axis(9, GamepadAxis::Raw(0x23)), 0.5);

        app.world_mut().write_message(GamepadDisconnected { device: 9 });
        app.update();
        app.world_mut().write_message(GamepadConnected {
            device: 9,
            name: "a different device".into(),
        });
        app.update();
        let pad = app
            .world()
            .resource::<Gamepads>()
            .pad(9)
            .cloned()
            .expect("reconnected");
        assert_eq!(
            pad.info.mapping,
            PadMapping::Unreported,
            "info leaves with the pad"
        );
        assert_eq!(pad.raw_axes().count(), 0);
    }

    #[test]
    fn raw_for_mapped_is_an_opt_in_setting() {
        let mut gamepads = Gamepads::default();
        assert!(!gamepads.raw_for_mapped());
        gamepads.set_raw_for_mapped(true);
        assert!(gamepads.raw_for_mapped());
        assert_eq!(PadMapping::default().as_str(), "unreported");
        assert_eq!(PadMapping::Database.as_str(), "database");
        assert_eq!(PadMapping::Driver.as_str(), "driver");
        assert_eq!(PadMapping::Unmapped.as_str(), "unmapped");
    }
}
