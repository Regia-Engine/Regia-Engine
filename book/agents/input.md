# Input (agents)

Spec 11 §§ 6–7. This page is the map of everything input-related an agent can drive or read. The details are on
the linked pages; the game-side guide is [Input](../user-guide/input.md).

## How input flows

The platform layer produces raw device messages (keyboard, mouse, touch, back button, and gamepad messages from gilrs
on desktop or `android-activity` + `InputManager` on Android). `regia_input::InputPlugin` folds them into the
`Keyboard`, `Mouse`, `Touches` and `Gamepads` resources in `PreUpdate`, then evaluates the project's `InputConfig`
(contexts, bindings, modifiers, triggers) into per-player `Actions` once per fixed step. Gameplay reads only
`Actions` (`pressed`, `just_pressed`, `value`, `axis2d`). Axis convention: x = right, y = forward/up.

An agent can enter at two points of that pipeline, and both are deterministic and replayable:

| Entry | Method | What it feeds |
|---|---|---|
| Raw events | `play.inject_input` `events` | the same messages a real window sends, so bindings, modifiers, rebind capture and UI focus all see them |
| Action values | `play.inject_input` `actions` | `InputInjection`: the named action holds the value from `at_frame` for `duration_frames` frames, bypassing bindings |

## `play.inject_input`

Full reference: [Testing](testing.md#playinject_input). At least one of `events` and `actions` is required; the whole
batch is validated first, so a refused call injects nothing.

Raw event types and their fields (absent numbers read as 0):

| `type` | Fields |
|---|---|
| `key` | `key` (physical key name, e.g. `KeyW`), `text` (logical key, defaults to `key`), `state` (`pressed`, or `released`/`up`), `typed` (the text the press typed, sent as `TextTyped` after the key; a release or synthetic key types nothing), `synthetic` (`true`: a key already down when the window gained focus, marked with `KeySynthetic`; it gives no press until released and pressed again) |
| `mouse_button` | `button` (`left`, `right`, `middle`, `back`, `forward`), `state` |
| `cursor` | `x`, `y` (window pixels, y down) |
| `wheel` | `dx`, `dy` (lines by default), optional `unit` (`line` or `pixel`) |
| `touch` | `id`, `phase` (`started`, `moved`, `ended`, `cancelled`), `x`, `y` |
| `back` | none (sends `BackPressed`, the Android back button or gesture; unless `ClosePolicy::back_closes_primary` is off it closes the primary window) |

Gamepad events (`gamepad_connect`, `gamepad_button`, `gamepad_axis`, `gamepad_disconnect` and the gyro's
`gamepad_gyro`) drive injected pads; their fields are on [Testing](testing.md#playinject_input), and the gyro is
under [Gyro aiming](#gyro-aiming). Action values are a number (x), an
array `[x, y]` / `[x, y, z]` or an object `{x, y, z}`. `at_frame` defaults to the current frame and is capped at
10,000,000 frames ahead; `duration_frames` defaults to 1 and is capped at 1,000,000.

```json
play.inject_input {"events": [{"type": "touch", "id": 0, "phase": "started", "x": 120, "y": 640}], "actions": [{"action": "Move", "value": [0, 1], "duration_frames": 30}]}
```

Errors: `F0003` when raw events are sent before the primary window exists (wait for lifecycle `Started`), `F0013`
when `actions` are sent to an app without `InputPlugin`, `F0002` for an unknown event `type`, a wrong-typed field or
a malformed action value.

## Reading and tuning input

| Need | Method | Page |
|---|---|---|
| Rebind an action, save and load profiles | `input.rebind`, `input.rebind_axis`, `input.rebind_state`, `input.rebind_save`, `input.rebind_load`, `input.rebind_profiles`, `input.rebind_cancel`, `input.rebind_reset` | [Input rebinding](input-rebind.md) |
| Hold-or-toggle, repeat and cool-down assists; look sensitivity | `input.assists` | [Input assists](input-assists.md) |
| Rumble and phone vibration intensity | `input.haptics` | [Input assists](input-assists.md#rumble-intensity) |
| On-screen touch zones, sticks and gestures | `input.touch_controls` | [Mobile lifecycle](mobile-lifecycle.md), [Android](../user-guide/android.md) |
| SpaceMouse (desktop 6-DoF) | `input.spacemouse_status`, `input.spacemouse_inject`, `input.spacemouse_nav_defaults` | [SpaceMouse](spacemouse.md) |
| Which OS device backends the app opened | `input.devices` | [Device backends](#device-backends) |
| UI focus, layers and keyboard navigation | `ui.*` | [UI input and layers](ui-input.md) |
| The prompt glyph for an action on a device | `input.glyph` | [Button-prompt glyphs](#button-prompt-glyphs) |
| Keys held, just pressed, just released, or held across focus | `input.state` | [Keyboard state](#keyboard-state) |
| What malformed input never does | — | [Hostile input](hostile-input.md) |

To check what gameplay did with an input, assert on its effect with `play.wait_until` / `play.expect` (a component
moved, a state changed), not on the action itself.

## Keyboard state

`input.state` reads the keys the `Keyboard` is reporting (ADR-14498). With no `keys` parameter it
lists every key that is held, just pressed, just released, or held since before focus. Pass `keys`
(at most 64 names, each at most 64 bytes) to ask about those keys even when every flag is false.
Each row is `key`, `pressed`, `just_pressed`, `just_released`, `held_before_focus`.
`os_gamepad_backend_opens` is how many times this process attempted to open the desktop gamepad
backend. Read-only; permission `read`. An app with no `Keyboard` answers `input_not_installed`.

```json
{"method": "input.state", "params": {"keys": ["Space"]}}
→ {"os_gamepad_backend_opens": 0, "keys": [{"key": "Space", "pressed": false, "just_pressed": false, "just_released": false, "held_before_focus": true}]}
```

## Mouse wheel

`InputSource::MouseWheel { axis, direction }` is a button: each whole notch is one press that lasts
one fixed step, with a released step between two pulses of the same direction (ADR-16514).
`InputSource::wheel_up` is vertical positive and `wheel_down` is vertical negative.
`InputSource::MouseWheelAxis` reads this frame's wheel in lines (positive is up on Y), once, on the
frame's last fixed step. A button binding of the axis reads any motion as pressed.

`play.inject_input` already accepts `type: "wheel"`. `dx` and `dy` are lines unless `unit` is
`pixel` (40 pixels is one line). Omit `unit`, or set `line`. Any other string is error code `wheel_unit`
and the batch writes nothing.

```json
play.inject_input {"events": [{"type": "wheel", "dy": 1}]}
play.inject_input {"events": [{"type": "wheel", "dy": 40, "unit": "pixel"}]}
```

<!-- ignore-reason: an excerpt of a binding: the action set comes from the reader's input setup -->
```rust,ignore
InputConfig::new()
    .action("NextWeapon", ActionKind::Button)
    .action("Zoom", ActionKind::Axis1D)
    .binding(Binding::new("NextWeapon", InputSource::wheel_up()))
    .binding(Binding::new("Zoom", InputSource::mouse_wheel_axis(WheelAxis::Y)))
```

Rebinding a button action while the player scrolls stores one direction ("Mouse Wheel Up",
"Mouse Wheel Down", "Mouse Wheel X+", "Mouse Wheel X-"). Rebinding an analog action stores the
axis ("Mouse Wheel" or "Mouse Wheel X"). A chord can use the wheel only as its last step, because
a notch cannot be held. Saved overrides are `format_version` 5. A wheel source is valid from
version 4. Files from versions 1 through 4 load unchanged and the next save writes version 5.

Error code: `wheel_unit`.

## Button-prompt glyphs

`input.glyph {action, device?}` answers the glyph a device family shows for an action (spec 11 § 7, ADR-7070).
`device` is `keyboard_mouse`, `xbox`, `playstation` or `steam_deck`; without it the current `HintDevice` answers.
The lookup tries the project's glyph table (`assets/input/project.glyphs.ron`, `docs/formats/input-glyphs-ron.md`), then the
built-in families of the UI hint actions (`activate`, `back`, ...), then the action's first binding the device can
press, named per family (`RT` on Xbox, `R2` on PlayStation). Read-only; permission `read`.

```json
{"method": "input.glyph", "params": {"action": "Fire", "device": "playstation"}}
→ {"action": "Fire", "device": "playstation", "glyph": "R2", "source": "binding", "table_rows": 0}
```

| Code | JSON-RPC | Meaning |
|---|---|---|
| `input_glyph_bad_params` | -32602 | Not `{ action, device? }`, `action` empty, or an unknown `device`. |
| `input_glyph_unknown` | -32001 | No table row, not a hint action, and no binding the device can press. |

Typed actions: `#[derive(InputAction)]` on a fieldless enum names one action per variant
(`#[action(name = "fire_primary", kind = Axis2D)]` renames it or changes its kind); `InputConfig::declare::<A>()`
declares them and `actions.pressed_action(A::Jump)` reads them. Agents still address actions by name.

UI routing (the gameplay pointer gate and the `Menu` context) is on [UI input and layers](ui-input.md).

## Game-side resources an agent cannot read directly

These resources are game-side Rust APIs; the connected-device inventory is also reported by `input.haptics`:

- `LastUsedDevice` (`Keyboard`, `Mouse`, `Gamepad(id)`, `Touch`): which device the player used last, for choosing
  button prompts. It changes only when the class or pad changes.
- `Gamepads`: connected pads (`pads`, `connected`, `first`, `name`; also `input.haptics.gamepads`), per-pad buttons and axes, and rumble:
  `rumble(device, strength, duration)` queues a request (strength clamped to 0..=1, then scaled by the player's
  haptics setting from `set_rumble_scale`); at most `MAX_QUEUED_RUMBLE` (64) requests wait and the oldest are
  dropped first. `PhoneVibration` is the matching scale for phone vibration.
- On Android the D-pad of a gamepad arrives as arrow keys, not as pad buttons, so bind both when an
  action should follow the D-pad on every platform.

## Android gamepads (ADR-16084)

Buttons come from the numeric keycode of each key event (`NativeKeyInput`, written by the runner
next to `KeyboardInput`); the right stick, analog triggers and hat come from the generated
activity's controller-motion snapshot (`regia_platform::native_pad_axes`, mapped by
`regia_input::pad_axes_from_native`). To check a build on a phone without a pad, register a
virtual one with Android's shell `uinput` tool, which reads JSON commands (`register`, `inject`,
`delay`) from stdin and keeps the device alive until its input ends:

```text
adb -s <device> shell uinput - < pad.jsonl   # Android sees a USB gamepad; logcat: "gamepad N connected"
input.haptics                                # gamepads: [{ device, name }]
```

`pad.jsonl` registers Linux event codes (`BTN_A` 304 … `BTN_THUMBR` 318, `ABS_X`/`ABS_Y`/`ABS_Z`/
`ABS_RZ` sticks, `ABS_GAS`/`ABS_BRAKE` triggers, `ABS_HAT0X`/`ABS_HAT0Y`) with each axis's range and
`flat`, waits a few seconds for the app to see the device, then injects `[type, code, value]`
triplets. Android maps them through `Generic.kl`, so buttons arrive as `KEYCODE_BUTTON_*`, sticks as
`AXIS_X`/`Y`/`Z`/`RZ`, and triggers as `AXIS_GAS`/`AXIS_BRAKE` (Right/LeftTrigger). `BTN_B` arrives as
East, not Back. `adb shell input` cannot move axes, and its `KEYCODE_BUTTON_*` key events are held until a pad is
connected. The agent protocol has no new method: pads, buttons and axes read the same as on desktop.
Android's default focus highlight is turned off by the activity, so a screenshot after a key or D-pad
press shows the game, not a grey box.

## Independent Hold bindings (v0.5.1)

Each physical binding has its own Hold timer and fired latch. Hold one key
past its threshold, then press and hold the second key bound to the same
action: the second binding fires when its own threshold is reached.
Releasing it does not rearm the first. For agent checks, send raw key events
through `play.inject_input` and advance fixed steps; action-value injection
represents one shared action value and does not distinguish physical bindings.
The latch advances only on fixed steps, like the binding's timer and Tap window.

## Additional gamepads (ADR-10916)

Desktop backends reconcile their connected-device list every frame, including while another
pad is in use; a driver need not send a Connected event for a newly listed pad. Android
scans the whole device list on its existing gated rescan (600 frames at rest; input hints a scan at most once per 30 frames),
so additional pads join without disconnecting the first. A single input hint is retained until its cooldown expires. Use `input.haptics` to inspect the
`gamepads: [{ device, name }]` connected pads after stepping; no new method or error code is required. Android's winit
input attribution still targets the first enumerated pad; discovery does not change that limit.

## One tap is one frame-level press (ADR-11183, v0.8.0)

`Actions::just_pressed_this_frame` (what `Update` systems, menus and agent polling read) is true on exactly one
frame per press or release edge at every display rate, including displays faster than the fixed rate (144, 240,
430 Hz over a 60 Hz fixed loop). A press that lands on a frame whose fixed loop runs no step is reported on that
frame; the later fixed step that sees the same press keeps its step-level `just_pressed` but does not report it a
second time. Before v0.8.0 that step reported it again a few frames later, so one tap opened two screens. For agent
checks, inject the key with `play.inject_input` `events`, step frames with a frame time below the fixed step, and
count the frames on which the action reads as just pressed: expect one per tap. No new method or error code.

## Presses between fixed steps and `triggered_this_frame` (ADR-14497, v0.8.4)

A `Down`/`Pressed` binding released and pressed again before the next fixed step (both on frames that run no step,
or both in one frame's `events`) is two presses, at every display rate; `Hold`/`Tap`/`Released`/`Pulse`/`Chord`
timers are not restarted by it, and `"repeat": true` key events are never presses. A pad trigger that crosses the
press threshold and settles back under it within one frame's events is a press. To check a `Hold` (or any timed
trigger) from an agent, read the `triggered_this_frame` key of `input.assists` once per stepped frame: the action is
listed on exactly the frame its trigger fired, even when it fired on the first of two fixed steps and
`Actions::triggered` already reads `Ongoing`.

```json
{"method": "input.assists", "params": {}}
→ {"assists": {...}, "players": [...], "gamepads": [...], "toggled_on": [], "triggered_this_frame": ["Interact"], "live": {...}, "persisted": {...}}
```

Desktop WGI pads whose first backend event is input are announced before that input
(gilrs 0.11.2 patch, ADR-11245 / partner request R84). The existing
`gamepads` field of `input.haptics` includes them after stepping; no new method or error
code is needed. The held input retains its timestamp and follows `Connected`.
Use physical pads for backend discovery checks; action injection bypasses this path.

## Gyro aiming

`InputSource::GamepadGyro { space }` reads a pad's gyroscope as a 2D value in rad/s: x is the yaw rate (positive
turning right), y the pitch rate (positive when the far edge of the pad rises). `GyroSpace::Local` takes the yaw about
the pad's own axis; `GyroSpace::World` takes it about the accelerometer's up direction, so turning still pans the view
when the pad is tilted toward the player, and falls back to local yaw without an accelerometer reading. Sensitivity is
the binding's `Scale` modifier and a button-held gate is its `Chord` trigger:

<!-- ignore-reason: an excerpt of a binding chain: `Vec3` and the action set come from the reader's input setup -->
```rust,ignore
Binding::new("Look", InputSource::GamepadGyro { space: GyroSpace::Local })
    .with_modifier(Modifier::Scale(Vec3::new(1.0, 1.0, 0.0)))
    .with_trigger(Trigger::Chord("Aim".into()))
```

The value is a rate, so a camera turns by `value * delta_seconds` each frame: one second at 1 rad/s with a scale of
0.75 turns 0.75 rad. A pad without a gyroscope reads zero (`Pad::gyro` is `None`), and so does a reading that is not
finite or faster than `regia_input::MAX_GYRO_RATE` (100 rad/s). Samples received in one frame are averaged; the last
reading holds until the next one and clears when the pad disconnects.

Sources: `play.inject_input` `gamepad_gyro` events (any app), and with Steam Input on, the first controller's motion
sensor (Steam `GetMotionData`, reported for `regia_steam::STEAM_INPUT_PAD_DEVICE`). The other pad backends (desktop
gilrs, Android, iOS GameController and the browser Gamepad API) do not report a gyroscope yet. Inject one sample per frame while the pad turns, then a still one:

```json
play.inject_input {"events": [{"type": "gamepad_gyro", "pad": 0, "yaw": 1.0, "up": [0.0, 0.0, 1.0]}]}
```

Read the pad's last reading from `Gamepads::pad(device).gyro` and the action from `Actions::axis2d`. A `Chord` gates
the action's phase, not its value: aim only while `Actions::pressed("Look")` is true. A rate out of
range, a non-number, or an `up` that is not three finite numbers (or is all zero) is `F0002` and the batch writes
nothing; `play_inject_no_gamepads` in an app without `regia_input::InputPlugin`. Rebinding labels the source `Gyro`
or `Gyro (World)`. A gyro binding in saved overrides needs `format_version` 3 or later (older files load unchanged; the current file is version 4).

## Fixed-step press frames

`Actions::fixed_press_frames(name)` and `fixed_press_frames_for(player, name)` are the render-frame
numbers of the device down edges the latest fixed steps of this frame delivered, in order
(ADR-16432). A stepless frame leaves the list empty. Two downs of one button inside one step are
both listed: down at frame 6, up at 7, down at 8, with four render frames per step, delivers
`[6, 8]` on the step at frame 8, and `just_pressed_this_frame` is true on both 6 and 8. Hold, tap,
release, pulse and chord triggers do not add a frame. `input.assists` reports the same list for
player 0 as `fixed_press_frames`, omitting actions that have none.

## Device backends

`input.devices {}` reads `regia_input::InputDeviceStatus`: which OS device backends `InputPlugin` opened when the
app was built (ADR-16463). Read-only; permission `read`.

```json
input.devices {}
→ {"devices": false, "gamepad_backend": "none", "spacemouse": false}
```

| Field | Meaning |
|---|---|
| `devices` | `false` when the app was built with `InputPlugin::without_devices(config)` (or `InputPlugin::new(config).with_devices(false)`) |
| `gamepad_backend` | `none` (no devices, or a build without the `devices` feature), `gilrs`, `gilrs_unavailable` (gilrs failed to start), `env_off` (`REGIA_GAMEPADS=off`), `gilrs_carried` (a stage carry kept the previous context), on FreeBSD `evdev`, `evdev_unavailable` and `evdev_carried` (the same three states of its evdev reader), `android`, `ios` or `web` |
| `spacemouse` | whether the app has the SpaceMouse plugin (added by `InputPlugin` with devices, or by the app itself) |

An app without devices still has every input message, resource, set and schedule: keyboard, mouse, touch and
`play.inject_input` (raw `events` and `actions`) all work, and gamepad messages written by a test or the agent still
fold into `Gamepads`. Use it for headless apps built many times in one process (test harnesses, batch tools): on
Linux each gilrs context starts a hotplug thread with descriptors that outlive the app. Without `InputPlugin` the
call answers `F0013`.
