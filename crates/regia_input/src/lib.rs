// SPDX-License-Identifier: MPL-2.0
//! Raw input (keyboard, mouse, touch, gamepads) and the action-mapping system.
//!
//! Specification: `docs/specs/11-platform-and-input.md` §§ 6–7.
//!
//! * Device state ([`Keyboard`], [`Mouse`], [`Touches`], [`Gamepads`]) is built from the
//!   platform's input messages in `PreUpdate`; the gamepad backends (gilrs on desktop,
//!   evdev on FreeBSD, android-activity + `InputManager` JNI on Android) produce the raw gamepad messages.
//! * The action layer ([`InputConfig`], contexts, modifiers, triggers) turns device state into
//!   per-player [`Actions`]; [`InputInjection`] drives actions programmatically (agent protocol,
//!   virtual controls) and [`InputRebinder`] persists user rebinding to `user://input_overrides.ron`.
//!
//! Axis convention throughout this crate: **x = right, y = forward/up** (gamepad stick Y is
//! up-positive; touch/gesture positions are window pixels with y down, as reported).
//!
//! # How the pieces fit
//!
//! The platform layer produces raw device messages, which [`update_keyboard`] / [`update_mouse`] /
//! [`update_gamepads`] / [`update_touches`] fold into the [`Devices`] resource in `PreUpdate`. The
//! action layer ([`InputConfig`] with contexts, bindings and modifiers) is then evaluated by
//! [`evaluate_actions`] into per-player [`Actions`] — the single thing gameplay systems read —
//! once per fixed step in `FixedUpdate` (or once per frame with a zero delta in `PreUpdate` when
//! the frame runs no fixed step). [`InputInjection`] feeds synthetic input through the same
//! pipeline (agent protocol, virtual controls), and [`InputRebinder`] captures the next raw
//! input, writes it to [`InputOverrides`] (persisted to `user://input_overrides.ron`) and
//! re-merges the live config. Because the axis convention is fixed at the boundary, a game reads
//! one value and never flips Y itself.
//!
//! See `book/user-guide/input.md` (input messages, actions, touch). SpaceMouse navigation
//! (desktop) is in `regia_input::spacemouse` (`docs/specs/29-spacemouse.md`, `book/user-guide/spacemouse.md`).
//!
//! [`InputPlugin`] wires device sampling into `PreUpdate` and action evaluation into
//! `FixedUpdate` (one fixed step at a time; `Update` readers see the last step of the frame);
//! gameplay systems read actions in `Update` or `FixedUpdate`:
//!
//! ```
//! use regia_app::prelude::*;
//! use regia_input::prelude::*;
//!
//! let mut app = App::new();
//! app.add_plugins(InputPlugin::new(
//!     InputConfig::new()
//!         .action("Jump", ActionKind::Button)
//!         .binding(Binding::new("Jump", InputSource::key("Space"))),
//! ));
//! app.update();
//! assert!(!app.world().resource::<Actions>().pressed("Jump")); // nothing pressed yet
//! ```

mod actions;
#[cfg(any(target_os = "android", test))]
mod android_map;
mod assist;
mod config;
mod deterministic;
mod device;
mod gamepad;
// FreeBSD: evdev pads to the standard layout (ADR-15360); the mapping is tested everywhere.
#[cfg(any(all(feature = "devices", target_os = "freebsd"), test))]
mod gamepad_evdev;
mod gamepad_ios;
mod injection;
mod plugin;
// Mouse buttons the runtime UI claimed from press to release (ADR-7976).
mod pointer_claims;
// Session ring of routing records (spec 11 § 11, ADR-16405). Off until enabled.
mod rebind;
mod route_trace;
#[cfg(all(feature = "devices", not(target_os = "android")))]
pub mod spacemouse;
mod touch;
mod touch_controls;
mod ui_routing;
// Browser input rules (spec 141 § 6, ADR-11330): platform-neutral, tested everywhere.
mod web_input;
// The browser input backend (DOM listeners, Gamepad API poll); wasm32 only.
#[cfg(target_arch = "wasm32")]
#[path = "platform/web.rs"]
pub mod web;

pub use actions::{
    ActionPhase, ActionState, Actions, DeviceAssignment, InputContexts, PlayerActions, PlayerInputs,
    clear_frame_edges, clear_mouse_delta, evaluate_actions, evaluate_actions_unless_stepped,
};
pub use assist::{ActionAssist, InputAssists, PressMode, RepeatRate};
pub use config::{
    ActionKind, Binding, BindingKey, DeadZone, DeadZoneMode, DeviceClass, GAMEPLAY_CONTEXT, InputConfig,
    InputContext, InputSource, LookSettings, Modifier, ModifierFrame, ResponseCurve, SpaceMouseConfig, Stick,
    Swizzle, Trigger, apply_modifiers,
};
pub use config::{SKIP_VIDEO_ACTION, VIDEO_CONTEXT};
pub use device::{
    Devices, InputDevice, KeyCode, Keyboard, LastUsedDevice, MAX_PENDING_WHEEL_NOTCHES, Mouse,
    PIXELS_PER_WHEEL_LINE, WheelAxis, WheelDirection, update_keyboard, update_mouse,
};
#[cfg(all(feature = "devices", not(target_os = "android")))]
pub use gamepad::PadReader;
pub use gamepad::{
    BUTTON_THRESHOLD, Gamepads, MAX_QUEUED_RUMBLE, Pad, PadButton, PadEvent, PadInfo, PadMapping,
    PhoneVibration, update_gamepads,
};
pub use injection::{InputInjection, ScheduledInjection};
// The iOS GameController seam: snapshots → gamepad messages (spec 140 § 6.3, ADR-10925).
pub use gamepad_ios::{
    ExtendedGamepadState, FIRST_IOS_GAMEPAD_ID, GamepadSnapshot, GamepadSnapshotTracker, SnapshotMessages,
};
pub use plugin::{
    GAMEPADS_ENV, GamepadBackendState, InputDeviceStatus, InputPlugin, InputSet, gamepads_off,
    os_gamepad_backend_opens,
};
pub use pointer_claims::{GameMouse, GameTouches, PointerClaims, mouse_button_name};
pub use rebind::{
    AxisTuning, BUTTON_AXIS_DEAD_ZONE, DEFAULT_DEAD_ZONE, MAX_DEAD_ZONE, MOUSE_CAPTURE_TRAVEL,
    OVERRIDES_VERSION, PROFILES_DIR, RebindSlot, SlotOverrides, axis_tuning, binding_conflicts,
    binding_label_in, chord_helper_in, has_dead_zone_axis, list_profiles, load_profile, profile_path,
    save_profile, set_axis_tuning, start_rebind_slot,
};
pub use rebind::{
    InputDefaults, InputOverrides, InputRebinder, OVERRIDES_PATH, RebindError, RebindMode, RebindOutcome,
    RebindProgress, apply_rebinding, binding_label, cancel_rebind, chord_helper, is_chord_helper,
    reset_action, reset_all, source_label, start_rebind,
};
pub use route_trace::{
    DEFAULT_QUERY_LIMIT, DEFAULT_WHY_FRAMES, DEFAULT_WINDOW, MAX_QUERY_LIMIT, MAX_RECORDS, MAX_WINDOW,
    RouteConsumer, RouteHop, RouteQuery, RouteRecord, RouteTrace, RouteTraceParams, TraceDevice, UiFrameNote,
    bound_physicals, concerns_action, gamepad_axis_label, gamepad_button_label,
};
// The `input_overrides.ron` shape for `cargo xtask check-formats` (ADR-2316).
pub use rebind::{input_overrides_migration_sources, input_overrides_schema_fingerprint};
// Damaged `input_overrides.ron` copies kept at start-up (ADR-3102).
pub use rebind::MAX_BAD_OVERRIDE_COPIES;
pub use touch::{
    DOUBLE_TAP_GAP_SECS, DOUBLE_TAP_SLOP_PX, GestureEvent, LONG_PRESS_SECS, LONG_PRESS_SLOP_PX,
    PAN_MIN_DELTA_PX, PINCH_MIN_CHANGE, SWIPE_MAX_SECS, SWIPE_MIN_PX, TAP_MAX_SECS, TAP_SLOP_PX,
    TouchMouseEmulation, TouchPoint, Touches, update_touches,
};
pub use touch_controls::{
    GestureBinding, GestureKind, TouchControlKind, TouchControlOutput, TouchControls, TouchRect, TouchZone,
};

/// `#[derive(InputAction)]` (`regia_macros`): implements [`InputAction`] for a fieldless enum.
pub use regia_macros::InputAction;
pub use ui_routing::{
    InputAction, MENU_BUTTON_ACTIONS, MENU_CANCEL, MENU_CONTEXT, MENU_DOWN, MENU_LEFT, MENU_NAVIGATE,
    MENU_NEXT, MENU_PREV, MENU_RIGHT, MENU_SUBMIT, MENU_UP, PanelInputGate, UiPointerGate,
};

#[cfg(target_os = "android")]
pub use android_map::{android_keycode, button_from_akeycode, joystick_from_touch, pad_axes_from_native};
#[cfg(target_os = "android")]
pub use gamepad::poll_android_gamepads;

/// Common imports for code that uses the input layer.
pub mod prelude {
    pub use crate::{
        actions::{ActionPhase, Actions, DeviceAssignment, InputContexts, PlayerInputs},
        assist::{ActionAssist, InputAssists, PressMode, RepeatRate},
        config::{
            ActionKind, Binding, DeadZone, InputConfig, InputContext, InputSource, LookSettings, Modifier,
            Stick, Trigger,
        },
        device::{KeyCode, Keyboard, LastUsedDevice, Mouse, WheelAxis, WheelDirection},
        gamepad::{Gamepads, Pad, PadInfo, PadMapping, PhoneVibration},
        injection::InputInjection,
        plugin::{InputPlugin, InputSet},
        rebind::{InputOverrides, InputRebinder, RebindOutcome},
        touch::{GestureEvent, Touches},
        ui_routing::{InputAction, MENU_CONTEXT, MENU_UP, PanelInputGate, UiPointerGate},
    };
    /// `#[derive(InputAction)]`.
    pub use regia_macros::InputAction;
    /// Mouse buttons, re-exported for building bindings.
    pub use regia_platform::MouseButton;
    /// Gamepad buttons and axes, re-exported from the platform layer for bindings.
    pub use regia_platform::{GamepadAxis, GamepadButton};
}

mod keyboard_layout;
pub use keyboard_layout::KeyboardLayout;

mod bind_plan;
pub use bind_plan::{
    BindPlan, BindPlanError, BindPolicy, ConflictChoice, apply_planned_bind, plan_bind, shift_home_row,
};
pub use bind_plan::{BindingClash, context_clashes};
pub use bind_plan::{ShiftClash, home_row_shift_clashes};
pub use bind_plan::{reset_group, resolve_planned_bind, shift_home_row_world};

pub use web_input::{
    CanvasMetrics, FIRST_WEB_GAMEPAD_ID, GuardOutcome, KeyModifiers, KeyRoute, PageGesture,
    PointerLockRefusal, PointerLockState, RawWebGamepad, RemapAssignment, RemapCapture, RemapSlot,
    STANDARD_BUTTONS, SafeArea, WebActivation, WebGamepadRemap, WebGamepads, WebInputGuard, WebInputStatus,
    WebSignal, apply_web_input_guard, route_key, scroll_suppressed, standard_layout,
};

// The keyboard's OS layout lookups and their change notice (ADR-14602).
mod os_keymap;
pub use os_keymap::{KeyboardLayoutChanged, KeymapSource, announce_keyboard_layout, refresh_os_keymap};

// Gyro aiming: the gyro binding's frame and a pad's latest gyro reading.
pub use config::GyroSpace;
pub use gamepad::{MAX_GYRO_RATE, PadGyro};
