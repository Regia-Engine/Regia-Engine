// SPDX-License-Identifier: MPL-2.0
//! The [`InputPlugin`]: resources, system sets and `PreUpdate` wiring for the input layer
//! (`docs/specs/11-platform-and-input.md` §§ 6–7).
//!
//! Pipeline (`docs/specs/11-platform-and-input.md` §§ 6–7):
//!
//! `PreUpdate`, in order:
//!
//! 1. [`InputSet::Backends`] — the platform gamepad backends poll their native sources (gilrs on
//!    desktop, evdev on FreeBSD, android-activity + `InputManager` JNI on Android) and translate events into the
//!    platform's raw gamepad messages;
//! 2. [`InputSet::Devices`] — keyboard, mouse, touch (with gestures) and gamepad state are
//!    updated from the messages, and [`LastUsedDevice`] is tracked;
//! 3. [`InputSet::Rebinding`] — a pending [`InputRebinder`] capture is applied;
//! 4. [`InputSet::Evaluation`] — only on frames whose fixed loop will run no step (a fast
//!    display banking less than one step, a paused app): the action values are re-evaluated
//!    with a zero delta so edges refresh and one-frame injections apply, and the mouse delta is
//!    cleared.
//!
//! `FixedUpdate`, once per fixed step, in [`InputSet::Evaluation`]:
//!
//! 5. bindings are evaluated into [`Actions`] with that step's delta — triggers, holds, taps,
//!    pulses, smoothing and assists all advance in simulation time, and an edge (a press, say)
//!    is true for exactly one fixed step — then the mouse delta is cleared. A multi-step frame
//!    applies its mouse motion once, on its last step, so `Update` readers (which see the last
//!    step) see the motion too (ADR-5599).

use regia_app::prelude::*;
use regia_platform::{Vfs, VfsPath};

use crate::actions::{Actions, clear_mouse_delta, evaluate_actions, evaluate_actions_unless_stepped};
use crate::config::{GAMEPLAY_CONTEXT, InputConfig};
use crate::device::{Keyboard, LastUsedDevice, Mouse, mark_synthetic_keys, update_keyboard, update_mouse};
use crate::gamepad::{Gamepads, update_gamepads};
use crate::rebind::{InputOverrides, InputRebinder, OVERRIDES_PATH, apply_rebinding_with_policy};
use crate::touch::{TouchMouseEmulation, Touches, update_touches};

/// System sets of [`InputPlugin`]. `Backends`, `Devices` and `Rebinding` run inside `PreUpdate`,
/// configured to run in declaration order; `Evaluation` runs in `FixedUpdate`, once per fixed
/// step (see [`evaluate_actions`]).
///
/// Gameplay systems that must see this frame's action values order themselves
/// `after(InputSet::Evaluation)` — in `FixedUpdate` that is a hard requirement (evaluation
/// advances one step at a time there); in `PreUpdate` it orders after the zero-step-frame
/// fallback.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputSet {
    /// Platform gamepad backends poll and translate native events into messages.
    Backends,
    /// [`Keyboard`], [`Mouse`], [`Touches`] and [`Gamepads`] are updated from the messages.
    Devices,
    /// A pending rebind capture is applied to the config and persisted.
    Rebinding,
    /// Action values are evaluated from the device state in `FixedUpdate` (one fixed step at a
    /// time), or in `PreUpdate` when the frame runs no fixed step; then `Mouse::delta` is
    /// cleared.
    Evaluation,
}

/// Installs the input layer (`docs/specs/11-platform-and-input.md` §§ 6–7): the raw device
/// resources, the action-mapping config and the `PreUpdate` systems between them.
///
/// The consumed messages are registered here too (idempotent), so the plugin also works without
/// `regia_platform::PlatformPlugin` (tests, headless tools); the platform plugin still owns
/// producing the messages. When a [`Vfs`] is already mounted, saved rebinding overrides
/// (`user://input_overrides.ron`) are merged over `config` at build time.
///
/// [`InputPlugin::without_devices`] (or `new(config).with_devices(false)`) installs the same
/// messages, resources, sets and schedules but opens no OS device backend (no gilrs context, no
/// SpaceMouse driver), for headless apps built many times in one process. [`InputDeviceStatus`]
/// records which backend the build opened.
///
/// ```
/// use regia_app::prelude::*;
/// use regia_input::prelude::*;
///
/// let config = InputConfig::new()
///     .action("Move", ActionKind::Axis2D)
///     .action("Jump", ActionKind::Button)
///     .binding(Binding::new("Move", InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD")))
///     .binding(Binding::new("Jump", InputSource::key("Space")));
///
/// let mut app = App::new();
/// app.add_plugins(InputPlugin::new(config));
/// // In gameplay systems: actions.pressed("Jump"), actions.axis2d("Move"), ...
/// ```
pub struct InputPlugin {
    config: InputConfig,
    os_keymap: bool,
    devices: bool,
}

/// Which OS device backends an [`InputPlugin`] opened, for status readers (the `input.devices`
/// agent method). Inserted by every [`InputPlugin`] build.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputDeviceStatus {
    /// `false` when the plugin was built with [`InputPlugin::without_devices`] (or
    /// `with_devices(false)`): no gamepad or SpaceMouse backend was opened.
    pub devices: bool,
    /// The gamepad backend of this build and its state.
    pub gamepad_backend: GamepadBackendState,
    /// Whether the app has the SpaceMouse plugin (desktop builds with the `devices` feature),
    /// whether this plugin added it or the app added its own first.
    pub spacemouse: bool,
}

/// The gamepad backend an [`InputPlugin`] runs, as reported by [`InputDeviceStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadBackendState {
    /// No gamepad backend: built with [`InputPlugin::without_devices`], or a desktop build
    /// without the `devices` feature (the server).
    None,
    /// The gilrs context is open (Linux, macOS, Windows).
    Gilrs,
    /// gilrs failed to start (no udev, a container); no OS pads are read.
    GilrsUnavailable,
    /// `REGIA_GAMEPADS=off` kept the OS pads closed (see [`GAMEPADS_ENV`]).
    EnvOff,
    /// The stage change carried an open gilrs context in.
    GilrsCarried,
    /// The evdev device reader is open (FreeBSD).
    Evdev,
    /// The evdev device reader failed to open; no OS pads are read (FreeBSD).
    EvdevUnavailable,
    /// The stage change carried an evdev reader in (FreeBSD).
    EvdevCarried,
    /// The android-activity input-event translation (Android).
    Android,
    /// Apple's GameController framework (iOS).
    Ios,
    /// The browser Gamepad API (wasm32).
    Web,
}

impl GamepadBackendState {
    /// The lowercase name the agent protocol reports.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Gilrs => "gilrs",
            Self::GilrsUnavailable => "gilrs_unavailable",
            Self::EnvOff => "env_off",
            Self::GilrsCarried => "gilrs_carried",
            Self::Evdev => "evdev",
            Self::EvdevUnavailable => "evdev_unavailable",
            Self::EvdevCarried => "evdev_carried",
            Self::Android => "android",
            Self::Ios => "ios",
            Self::Web => "web",
        }
    }
}

impl InputPlugin {
    /// Creates the plugin with the given action mapping; the `Gameplay` context starts enabled
    /// for player 0. Opens the OS gamepad backend and the SpaceMouse where this build has them.
    pub fn new(config: InputConfig) -> Self {
        Self {
            config,
            os_keymap: true,
            devices: true,
        }
    }

    /// The plugin with every message, resource, system set and evaluation schedule of
    /// [`InputPlugin::new`], but no OS device backend: no gilrs context, no SpaceMouse plugin, no
    /// Android or iOS gamepad poll. Pads can still arrive as injected platform messages
    /// (ADR-14498, ADR-16463).
    ///
    /// For headless tests and tools that build many `App`s in one process: on Linux each gilrs
    /// context starts a hotplug thread holding a netlink socket (or inotify descriptor) and an
    /// `eventfd` that outlive the `App`. Keyboard, mouse, touch and text still run. Injected
    /// gamepad messages still reach [`Gamepads`]. [`Self::without_os_keymap`] still applies.
    /// [`Self::devices`] is false. Builds [`Self::new`] and then [`Self::with_devices`] with
    /// `false`.
    #[must_use]
    pub fn without_devices(config: InputConfig) -> Self {
        Self::new(config).with_devices(false)
    }

    /// Whether this plugin opens the OS gamepad backend and the SpaceMouse.
    ///
    /// `true` is the default from [`Self::new`]. `false` is what [`Self::without_devices`] builds.
    /// [`Self::devices`] reads the flag.
    #[must_use]
    pub fn with_devices(mut self, devices: bool) -> Self {
        self.devices = devices;
        self
    }

    /// Whether this plugin opens the OS gamepad backend and the SpaceMouse.
    #[must_use]
    pub fn devices(&self) -> bool {
        self.devices
    }
    /// Does not read the OS keyboard layout ([`crate::refresh_os_keymap`]): the [`Keyboard`]'s
    /// layout lookups answer from its preset and from learned presses only. For tests and tools
    /// that need the same answers on every machine.
    #[must_use]
    pub fn without_os_keymap(mut self) -> Self {
        self.os_keymap = false;
        self
    }
}

impl Default for InputPlugin {
    /// An empty config (no actions); replace the `InputConfig` resource to extend it at runtime.
    fn default() -> Self {
        Self::new(InputConfig::default())
    }
}

impl Plugin for InputPlugin {
    fn build(&self, app: &mut App) {
        let mut config = self.config.clone();
        if let Err(err) = config.validate_action_aliases() {
            // A config built in code skips the RON load check; names on the loop stay unrenamed.
            tracing::warn!(target: "regia_input", "{err}; those names are not renamed");
        }

        // Merge persisted rebinding overrides when a Vfs is already mounted (PlatformPlugin is
        // built first in DefaultPlugins; in tests without one, overrides stay memory-only).
        let mut load_failed = false;
        let loaded_overrides = app.world().get_resource::<Vfs>().and_then(|vfs| {
            let path = VfsPath::parse(OVERRIDES_PATH).ok()?;
            match InputOverrides::load_or_recover(vfs, &path) {
                Ok(mut overrides) => {
                    // Stored under current action names, so the next save drops old names.
                    overrides.apply_action_aliases(&config.action_aliases);
                    let applied = config.merge_overrides(&overrides);
                    if applied > 0 {
                        tracing::info!(
                            target: "regia_input",
                            "{applied} user input override(s) merged over the project config"
                        );
                    }
                    Some(overrides)
                }
                Err(err) => {
                    tracing::error!(
                        target: "regia_input",
                        "loading input overrides failed ({err}); using the project config and \
                         leaving the file untouched (rebinds will not be saved)"
                    );
                    load_failed = true;
                    Some(InputOverrides::default())
                }
            }
        });

        app.add_message::<regia_platform::KeyboardInput>()
            .add_message::<regia_platform::KeySynthetic>()
            .add_message::<regia_platform::TextTyped>()
            .add_message::<regia_platform::MouseButtonInput>()
            .add_message::<regia_platform::MouseMotion>()
            .add_message::<regia_platform::MouseWheel>()
            .add_message::<regia_platform::CursorMoved>()
            .add_message::<regia_platform::TouchInput>()
            .add_message::<regia_platform::TouchForce>()
            .add_message::<regia_platform::WindowFocused>()
            .add_message::<regia_platform::GamepadConnected>()
            .add_message::<regia_platform::GamepadDisconnected>()
            .add_message::<regia_platform::GamepadButtonChanged>()
            .add_message::<regia_platform::GamepadAxisChanged>()
            .add_message::<regia_platform::GamepadMotion>()
            .add_message::<regia_platform::RumbleRequest>()
            .add_message::<crate::touch::GestureEvent>()
            .add_message::<crate::KeyboardLayoutChanged>()
            .init_resource::<Keyboard>()
            .init_resource::<Mouse>()
            .init_resource::<Touches>()
            .init_resource::<Gamepads>()
            .init_resource::<Actions>()
            .init_resource::<crate::actions::MouseDeltaSchedule>()
            .init_resource::<crate::BindPolicy>()
            .init_resource::<crate::InputAssists>()
            .init_resource::<crate::InputInjection>()
            .init_resource::<crate::UiPointerGate>()
            // Written by the live-dials panel before evaluation; inactive until that panel is open.
            .init_resource::<crate::PanelInputGate>()
            .init_resource::<crate::actions::PlayerInputs>()
            .init_resource::<crate::actions::InputContexts>()
            // Written by regia_ui before evaluation; empty without it (ADR-7976).
            .init_resource::<crate::PointerClaims>()
            // Routing records stay off until input.route_trace enables them (ADR-16405).
            .init_resource::<crate::route_trace::RouteTrace>()
            .insert_resource({
                let mut rebinder = InputRebinder::default();
                if load_failed {
                    rebinder.block_persist();
                }
                rebinder
            })
            .init_resource::<TouchMouseEmulation>()
            .init_resource::<LastUsedDevice>()
            .insert_resource(loaded_overrides.unwrap_or_default())
            .insert_resource(crate::rebind::InputDefaults(self.config.clone()))
            .insert_resource(config)
            .configure_sets(
                PreUpdate,
                (
                    InputSet::Backends,
                    InputSet::Devices,
                    InputSet::Rebinding,
                    InputSet::Evaluation,
                )
                    .chain(),
            )
            .add_systems(First, crate::actions::clear_frame_edges)
            // Chained: touch mouse emulation writes `Mouse` after the physical mouse update, and
            // every device system writes `LastUsedDevice`, so an unordered set would make a mixed
            // frame's result depend on the executor. The fixed
            // order also fixes the tie: the last system with activity this frame wins.
            .add_systems(
                PreUpdate,
                (
                    mark_synthetic_keys,
                    update_keyboard,
                    update_mouse,
                    update_touches,
                    update_gamepads,
                )
                    .chain()
                    .in_set(InputSet::Devices),
            )
            // After the devices and the UI's pointer claims (written between `Devices` and
            // `Evaluation`), before the evaluation reads the injection (ADR-10680).
            .add_systems(
                PreUpdate,
                crate::touch_controls::apply_touch_controls
                    .in_set(InputSet::Evaluation)
                    .before(crate::actions::plan_mouse_delta),
            )
            // The layout lookups' change notice, after the presses that may have corrected them.
            .add_systems(
                PreUpdate,
                crate::announce_keyboard_layout
                    .in_set(InputSet::Devices)
                    .after(update_keyboard),
            )
            .add_systems(PreUpdate, apply_rebinding_with_policy.in_set(InputSet::Rebinding))
            // Action evaluation advances the simulation's action state one *fixed step* at a
            // time (see `evaluate_actions`): the evaluation lives in `FixedUpdate`. On frames
            // whose fixed loop runs no step — a fast display banking less than one step, a
            // paused app — the chained fallback evaluates in `PreUpdate` with a zero delta, and
            // the mouse delta is cleared there too (on stepped frames the `FixedUpdate` chain
            // clears it after the frame's last step read it; clearing it here as well would zero
            // it before that read). `plan_mouse_delta` predicts the frame's step count first, so
            // the motion lands on the last step and `Update` readers see it (ADR-5599).
            .add_systems(
                PreUpdate,
                (
                    crate::actions::drop_claimed_wheel_notches,
                    crate::actions::plan_mouse_delta,
                    (evaluate_actions_unless_stepped, clear_mouse_delta)
                        .chain()
                        .run_if(no_fixed_step_this_frame),
                )
                    .chain()
                    .in_set(InputSet::Evaluation),
            )
            .add_systems(
                FixedUpdate,
                (
                    crate::actions::stage_mouse_delta,
                    crate::actions::step_wheel_pulses,
                    evaluate_actions,
                    clear_mouse_delta,
                )
                    .chain()
                    .in_set(InputSet::Evaluation),
            );

        // The OS keyboard layout, read on the first frame and on focus gain (ADR-14602).
        if self.os_keymap {
            app.add_systems(
                PreUpdate,
                crate::refresh_os_keymap
                    .in_set(InputSet::Devices)
                    .before(update_keyboard),
            );
        }

        // The default context starts enabled for player 0.
        if !self.config.contexts.is_empty() {
            let mut contexts = crate::actions::InputContexts::default();
            if self.config.contexts.contains_key(GAMEPLAY_CONTEXT) {
                contexts.push(0, GAMEPLAY_CONTEXT);
            }
            app.insert_resource(contexts);
        }

        // Each backend block below rebinds `status` with what it opened.
        let status = InputDeviceStatus {
            devices: self.devices,
            gamepad_backend: GamepadBackendState::None,
            spacemouse: false,
        };

        // No backend in a `devices`-less desktop build (the server), nor without devices.
        #[cfg(any(feature = "devices", target_os = "android"))]
        if self.devices {
            app.add_systems(PreUpdate, backend_poll().in_set(InputSet::Backends));
        }
        #[cfg(target_os = "android")]
        let status = if self.devices {
            InputDeviceStatus {
                gamepad_backend: GamepadBackendState::Android,
                ..status
            }
        } else {
            status
        };

        // iOS: the GameController framework (gilrs finds no pads there; spec 140 § 6.3). A
        // non-send backend keeps the poll on the main thread.
        #[cfg(target_os = "ios")]
        let status = if self.devices {
            app.world_mut()
                .insert_non_send(crate::gamepad_ios::IosGamepadBackend::default());
            app.add_systems(
                PreUpdate,
                crate::gamepad_ios::poll_ios_gamepads.in_set(InputSet::Backends),
            );
            InputDeviceStatus {
                gamepad_backend: GamepadBackendState::Ios,
                ..status
            }
        } else {
            status
        };

        // Desktop: the SpaceMouse (spec 29); a no-op until a device appears. Added only when
        // the app did not add it first (with its own backend).
        #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
        let status = {
            let spacemouse = std::any::type_name::<crate::spacemouse::SpaceMousePlugin>();
            if self.devices && !app.has_plugin(spacemouse) {
                app.add_plugins(crate::spacemouse::SpaceMousePlugin::default());
            }
            InputDeviceStatus {
                spacemouse: app.has_plugin(spacemouse),
                ..status
            }
        };

        // A stage change keeps the pads' state and the pad context (ADR-11184): the device
        // handles stay open and a held button is still held in the next stage.
        regia_app::stage::carry_resource::<crate::gamepad::Gamepads>(app);
        #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
        app.world_mut()
            .get_resource_or_init::<regia_app::stage::StageCarry>()
            .non_send::<crate::gamepad::PadContext>();

        // Browser: the Gamepad API backend replaces gilrs (standard mapping, remaps for unknown
        // layouts, neutral values while hidden; ADR-11330). The gilrs poll stays registered with
        // an empty context, so it only drains the rumble queue.
        // Without devices the page listeners stay: they carry the keyboard and the mouse too.
        #[cfg(target_arch = "wasm32")]
        let status = {
            crate::web::install(app);
            app.add_systems(PreUpdate, crate::web::poll_web_input.in_set(InputSet::Backends))
                .add_systems(
                    PreUpdate,
                    crate::web_input::apply_web_input_guard
                        .in_set(InputSet::Devices)
                        .after(update_keyboard)
                        .after(update_mouse)
                        .after(update_touches),
                );
            #[cfg(feature = "devices")]
            if self.devices {
                crate::gamepad::install_context(app.world_mut(), crate::gamepad::PadContext::new(None));
            }
            if self.devices {
                InputDeviceStatus {
                    gamepad_backend: GamepadBackendState::Web,
                    ..status
                }
            } else {
                status
            }
        };

        // Desktop: create the pad context up front (a machine without udev — containers,
        // headless CI — simply reports no gamepads), unless a stage change carried one in.
        // `without_devices` leaves the context unopened (ADR-14498).
        #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
        let carried_pads = app.world().get_non_send::<crate::gamepad::PadContext>().is_some();
        #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
        let status = InputDeviceStatus {
            gamepad_backend: if !self.devices {
                tracing::debug!(target: "regia_input", "gamepads: built without device backends");
                GamepadBackendState::None
            } else if carried_pads {
                tracing::debug!(target: "regia_input", "gamepads: the stage change kept the pad context");
                crate::gamepad::PadContext::CARRIED
            } else {
                Self::open_pads(app)
            },
            ..status
        };

        app.insert_resource(status);
    }
}

impl InputPlugin {
    /// Opens the pad context and stores it for [`crate::gamepad::poll_pads`].
    /// `REGIA_GAMEPADS=off` skips the OS pads: a process whose pads arrive another way (the
    /// editor's Game tab forwards them through `play.inject_input`) must not also read them itself.
    #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
    fn open_pads(app: &mut App) -> GamepadBackendState {
        if gamepads_off(regia_core::brand::env_var(GAMEPADS_ENV).ok().as_deref()) {
            tracing::info!(target: "regia_input", "gamepads: OS pads not read ({GAMEPADS_ENV}=off)");
            crate::gamepad::install_context(app.world_mut(), crate::gamepad::PadContext::default());
            return GamepadBackendState::EnvOff;
        }
        // Count the attempt, including a failure: `REGIA_GAMEPADS=off` returned above and is
        // not an open. Android and the browser never call this function.
        OS_GAMEPAD_BACKEND_OPENS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let context = crate::gamepad::PadContext::open();
        let state = if context.is_open() {
            crate::gamepad::PadContext::OPENED
        } else {
            crate::gamepad::PadContext::UNAVAILABLE
        };
        crate::gamepad::install_context(app.world_mut(), context);
        state
    }
}

/// Environment variable that, set to `off` (or `0`), keeps [`InputPlugin`] from opening the
/// desktop OS gamepads; pads can still arrive as injected platform messages.
pub const GAMEPADS_ENV: &str = "REGIA_GAMEPADS";

/// Whether a [`GAMEPADS_ENV`] value turns the OS pads off.
#[must_use]
pub fn gamepads_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("off") || v == "0"
    })
}

/// Attempts to open the desktop gamepad backend (gilrs, or evdev on FreeBSD) in this process
/// (ADR-14498).
///
/// Incremented only where [`InputPlugin`] opens that backend. [`InputPlugin::without_devices`],
/// [`gamepads_off`], Android and the browser leave it unchanged. The count exists on every
/// build and stays 0 when this process never opens that backend.
static OS_GAMEPAD_BACKEND_OPENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times this process has attempted to open the desktop gamepad backend: gilrs, or evdev on
/// FreeBSD (ADR-14498).
#[must_use]
pub fn os_gamepad_backend_opens() -> u64 {
    OS_GAMEPAD_BACKEND_OPENS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The platform gamepad backend poll of this build: gilrs on desktop, evdev on FreeBSD, the
/// android-activity translation on Android. (No backend → no gamepads, e.g. in headless tests.)
#[cfg(all(feature = "devices", not(target_os = "android")))]
fn backend_poll() -> crate::gamepad::PadPoll {
    crate::gamepad::poll_pads
}

/// Run condition: the fixed loop runs no step this frame (a fast display banking less than one
/// step, a paused app with an empty bank, or no sim step configured). The `PreUpdate`
/// evaluation fallback and the mouse-delta clear run instead of the `FixedUpdate` chain.
fn no_fixed_step_this_frame(time: Res<Time>, fixed: Option<Res<FixedTime>>) -> bool {
    !fixed.is_some_and(|fixed| fixed.would_run(time.sim_delta()))
}

#[cfg(target_os = "android")]
fn backend_poll() -> crate::gamepad::AndroidPoll {
    crate::gamepad::poll_android_gamepads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regia_gamepads_off_values_turn_the_os_pads_off() {
        assert!(gamepads_off(Some("off")));
        assert!(gamepads_off(Some(" OFF ")));
        assert!(gamepads_off(Some("0")));
        assert!(!gamepads_off(None));
        assert!(!gamepads_off(Some("")));
        assert!(!gamepads_off(Some("on")));
        assert!(!gamepads_off(Some("1")));
    }

    #[test]
    fn without_devices_is_a_constructor_and_keeps_the_keymap_switch() {
        let plugin = InputPlugin::without_devices(InputConfig::default()).without_os_keymap();
        assert!(!plugin.devices());
        assert!(!plugin.os_keymap);
        assert!(InputPlugin::new(InputConfig::default()).devices());
        assert!(InputPlugin::default().devices());
        let config = InputConfig::default();
        assert!(!InputPlugin::new(config.clone()).with_devices(false).devices());
        assert!(InputPlugin::without_devices(config).with_devices(true).devices());
    }
}
