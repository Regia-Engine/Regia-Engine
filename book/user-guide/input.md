# Input

<!-- index: Input action -->
<!-- index: Input binding -->
<!-- index: Input rebinding -->
<!-- index: Input context -->
<!-- index: Cursor grab -->
<!-- index: Virtual stick -->
<!-- index: Touch controls -->

`regia_input` turns platform input into two things you use: **messages** (raw events) and
**actions** (named, mapped inputs). Actions are the portable form: the same gameplay code runs on
keyboard and mouse, gamepads and touch, and the bindings can be changed by the player at runtime.
What an agent can inject and read is mapped on [Input (agents)](../agents/input.md).

## Raw messages

Keyboard, mouse, touch, IME and back-button events arrive as messages from `PlatformPlugin`:

```rust
use regia::prelude::*;

fn on_key(mut keys: MessageReader<KeyboardInput>) {
    for e in keys.read() {
        if e.state == ButtonState::Pressed {
            // e.physical_key / e.logical_key
        }
    }
}
```

Raw events are platform-shaped; use them for text entry and debug keys, and actions for gameplay.

### Typed text

`KeyboardInput` names the key. The text a press typed arrives as its own `TextTyped` message, right
after the key, as the OS keyboard layout produced it. Only printable text is sent (Enter, Tab,
Backspace and Escape type nothing; read the key), auto-repeat types again, and a release types
nothing. A key the platform marks synthetic types nothing. Text composed by an input method arrives
as `ImeEvent::Commit`, so a text field reads both:

```rust
use regia::prelude::*;

fn name_field(
    mut typed: MessageReader<TextTyped>,
    mut ime: MessageReader<ImeEvent>,
    mut name: Local<String>,
) {
    for event in typed.read() {
        name.push_str(&event.text);
    }
    for event in ime.read() {
        if let ImeEvent::Commit(_, text) = event {
            name.push_str(text);
        }
    }
}
```

### Keys held across a focus change

When the window gains focus with a key already down, the platform reports that key pressed and
marks the event with a `KeySynthetic` message. `Keyboard` does not count such a key as pressed and
gives it no `just_pressed` edge, so a one-shot action cannot fire from a press made in another
window. `Keyboard::held_before_focus` stays true until a real press or a release. A release of a
key that was never pressed here is not a release edge. Losing focus releases every key this app is
holding, and forgets keys that were only held since before focus.

### Apps without OS devices

`InputPlugin::without_devices(config)` is `InputPlugin::new(config).with_devices(false)`. It
installs keyboard, mouse, touch and text without opening the desktop gamepad backend, the
SpaceMouse, or the Android and iOS pad polls. `with_devices(true)` opens those backends again.
Pads written as platform messages still reach `Gamepads`. On a browser build the page listeners stay, because they
also carry canvas focus into the keyboard guard. `REGIA_GAMEPADS=off` (or `0`) keeps an ordinary
`InputPlugin` from opening the desktop pads. `os_gamepad_backend_opens` counts desktop backend open
attempts in this process. `input.state` is the read-only agent query for the same key flags.

## Defining actions

An action has a name and a kind (`Button`, `Axis1D`, `Axis2D` or `Axis3D`). Bindings map a source
(`InputSource`: a key, a 2D key set, mouse motion or a button, a gamepad button, stick or axis) to
an action. Build the configuration in code and hand it to `InputPlugin`:

```rust
use regia::prelude::*;
use regia_input::prelude::*;

fn input_config() -> InputConfig {
    InputConfig::new()
        .action("Move", ActionKind::Axis2D)
        .action("Look", ActionKind::Axis2D)
        .action("Jump", ActionKind::Button)
        .action("Fire", ActionKind::Button)
        .binding(Binding::new("Move", InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD")))
        .binding(Binding::new("Move", InputSource::gamepad_stick(Stick::Left)))
        .binding(Binding::new("Look", InputSource::MouseDelta))
        .binding(Binding::new("Look", InputSource::gamepad_stick(Stick::Right)))
        .binding(Binding::new("Jump", InputSource::key("Space")))
        .binding(Binding::new(
            "Jump",
            InputSource::gamepad_button(regia::platform::GamepadButton::South),
        ))
        .binding(Binding::new("Fire", InputSource::mouse_button(MouseButton::Left)))
}

pub struct Game;

impl Plugin for Game {
    fn build(&self, app: &mut App) {
        app.add_plugins(InputPlugin::new(input_config()));
    }
}
```

Keys are named by their physical position (`"KeyW"`, `"Space"`, `"ShiftLeft"`), so WASD stays
WASD on an AZERTY keyboard. The configuration also round-trips through RON
(`InputConfig::from_ron` / `to_ron`) if you prefer to keep it in a file under `config/`.

## Reading actions

```rust
use regia::prelude::*;
use regia_input::prelude::*;

fn drive_player(actions: Res<Actions>) {
    let move_axis = actions.axis2d("Move"); // Vec2, x right, y forward
    let jumping = actions.pressed("Jump"); // held this frame
    let jumped = actions.just_pressed("Jump"); // went down this frame
    let _ = (move_axis, jumping, jumped);
}
```

`value(name)` returns the raw `Vec3`, `axis1d` a scalar, `axis2d` a `Vec2`; `phase(name)` and
`triggered(name)` report the trigger state (below); `elapsed(name)` how long it has been held.
`actions.player(n)` reads local player `n` in split-screen: each player's devices are assigned
through `DeviceAssignment` in the `PlayerInputs` resource.

Actions are evaluated once per **fixed step** in `FixedUpdate` (and once per frame with a zero
delta when the frame runs no fixed step), so a `FixedUpdate` system reading actions orders itself
`after(InputSet::Evaluation)`. `just_pressed` is the per-step edge (use it in simulation); a
system that runs once per frame (`Update`, quicksave, agent polling) uses
`just_pressed_this_frame`, which stays true for the whole frame even when a multi-step frame
consumed the step-level edge on its first step. It is true on one frame per press at every display
rate: on a display faster than the fixed rate, a press is reported on the frame it lands, and the
later fixed step that sees it does not report it again (ADR-11183). Mouse motion (`InputSource::MouseDelta`) is per
frame: a frame that runs several fixed steps applies it once, on its last step, so a `FixedUpdate`
reader sees it once and an `Update` mouse look sees the whole frame's motion.

A press between two fixed steps is not lost (ADR-14497). When a button is released and pressed
again before the next fixed step runs (a fast double tap on a 144 Hz display over a 60 Hz fixed
loop, or both events in one frame's batch), the next step still sees a press, and
`just_pressed_this_frame` reports it on the frame it lands. This applies to Button actions with
the default `Down` trigger or only `Down`/`Pressed`; `Hold`, `Tap`, `Released`, `Pulse` and
`Chord` keep reading whether the button is down, so a release and press the steps never saw does
not restart a hold. OS key auto-repeat is never a press. An analog trigger pulled past its press
threshold and eased back inside one frame reads fully pressed for that frame.

`triggered(name)` reports the trigger state the last evaluation left, so a `Hold` that fires on
the first of a frame's two fixed steps already reads `Ongoing` in `Update`. A once-per-frame
reader uses `triggered_this_frame(name)`, which is true on the frame the trigger fired:

```rust
use regia::prelude::*;
use regia_input::prelude::*;

#[derive(Resource, Default)]
struct Menu {
    radial_open: bool,
}

fn ui(actions: Res<Actions>, mut menu: ResMut<Menu>) {
    if actions.triggered_this_frame("Interact") {
        menu.radial_open = true;
    }
}
```

## Modifiers and triggers

A binding can process its value before the action sees it. Triggers run per binding: each binding's
trigger list runs on that binding's own value, and an empty list is `Down`. The action takes the
strongest phase of its bindings, so a `Pressed` on one binding and an empty list on a sibling means
holding the sibling holds the action, and a press of the `Pressed` key still fires while the sibling is
down; an action that was already active reports `Ongoing`, not a second `Started`. A `Hold` or `Tap` on
one binding sees only that binding's key and times that key's own press. The action's value combines its
bindings: a button keeps the last non-zero value and axes add, and a zero value contributes nothing. An
injected value, or an assist that changes whether the action is down, is one value for the whole action:
every binding's triggers then see that value.

| Modifier | Effect |
|---|---|
| `DeadZone(DeadZone::radial(lo, hi))` / `axial(lo, hi)` | Ignore stick noise, rescale the rest |
| `Scale(v)`, `Negate { .. }`, `Swizzle(..)`, `InvertY(bool)` | Shape and remap axes |
| `Smooth(t)` | Exponential smoothing |
| `ResponseCurve(..)` | `Linear`, `Square`, `Cubic`, `SquareRoot`, `SmoothStep` |
| `ScaleByDelta` | Multiply by the frame delta |

| Trigger | Fires |
|---|---|
| `Down` (default) | while actuated |
| `Pressed` / `Released` | on the frame it goes down / up |
| `Hold(secs)` | once held this long |
| `Tap(secs)` | when released within this time |
| `Pulse(secs)` | immediately, then repeatedly while held |
| `Chord(action)` | while the named action's previous-frame `actuated` flag is set (`Started`, `Ongoing` or `Triggered`, and non-zero). A `Pressed` partner only chords on the following frame. Losing the partner ends as `Idle`, not `Completed`. Bind the partner with the default `Down` |

Use them with `Binding::new(..).with_modifier(..).with_trigger(..)`.

## Contexts

Group bindings into **contexts** (`InputConfig::context(name, InputContext::consuming(priority))` and
`binding_in(context, binding)`), then enable and disable them at runtime through the
`InputContexts` resource: a vehicle context while driving, a menu context while paused. Higher
priority contexts evaluate first; a context built with `InputContext::consuming` also hides its
actuated inputs from lower ones (so it wins a shared input), while `InputContext::new` lets both fire.

## Rebinding

`InputRebinder` listens for the next raw input and turns it into a new binding for an action
(the classic "press a key for Jump" screen), detecting conflicts. The result is stored in
`InputOverrides`, merged over the project configuration at startup and saved to
`user://input_overrides.ron` immediately after every change, so a rebind survives restarts.

A capture can be limited to one device (`RebindSlot::KeyboardMouse`, `RebindSlot::Gamepad`), which
keeps the bindings on the other devices. `set_axis_tuning` sets a dead zone and invert on an action's
axes, and `save_profile` and `load_profile` keep named copies in `user://input_profiles/`.
`regia_ui::RebindPanel` with `RebindPanelOptions` is the screen for all of this; the First Person
template has one working in `game/src/controls.rs` (F10). See
[the agent guide page](../agents/input-rebind.md).

## Touch and Android

Touch arrives as `TouchInput` messages, and the `Touches` state tracks every active touch point
(`centroid`, per-touch displacement) for gestures and virtual sticks; `samples/sim_bridge` has
on-screen touch controls. Without UI widgets, the `TouchControls` resource maps screen zones (a
button or a floating stick) and recognized gestures to actions through `InputInjection`, so they
run the same triggers as a key; agents read it with `input.touch_controls` (see
[Android](android.md)). On Android, gamepads come through the activity's input events (there
is no `gilrs` on Android, so `regia_input` has a separate Android backend); the action layer
is identical. The Android back button arrives as `BackPressed`.

The `regia_ui` widgets `VirtualStick { action: "Move", .. }` and `VirtualButton { action: "Jump" }`
write to their actions with no glue code: while a finger is on the stick, `Move` holds the stick's
deflection (x right, y up), and while the button is pressed, `Jump` holds `1.0`. Both go through
`InputInjection::hold`, so triggers and phases work as they do for a key, and lifting the finger
hands the action back to its device bindings. While a finger rests on the stick, the stick wins
over the keyboard for that action. `TouchControls` (screen zones and gestures without widgets) uses
the same path.

## Cursor grab

A look-driven game writes `cursor_grab` on the `Window` component: `CursorGrab::Locked` while
playing, `CursorGrab::None` while a menu is open, `CursorGrab::Confined` when the cursor should
stay inside the window and remain visible. Apply the change on the main thread. A system that
calls the OS setter from a worker pool deadlocks the frame on Windows. Take `NonSendMarker` so
the system stays on the main thread. The same rule covers `set_title` and `request_inner_size`.

winit 0.30 does not implement every grab on every backend. Regia rewrites the request before it
is sent, and logs the rewrite once per process:

| Request | Windows | X11 and Xwayland | Wayland | macOS |
|---|---|---|---|---|
| `Locked` | requested as `Confined` | requested as `Confined` | `Locked` | `Locked` |
| `Confined` | `Confined` | `Confined` | `Confined` | requested as `Locked` |
| `None` | `None` | `None` | `None` | `None` |

A grab the OS still rejects is retried on a later frame. The component keeps the mode you asked
for. The fallback is only the mode sent to the window. Tell players who read a settings label
that "locked" on Windows and X11 confines the cursor to the window. On macOS, "confined" hides
and locks it, because that platform has no confine.

The behavior is [spec 11](../../docs/specs/11-platform-and-input.md) §§ 5–7, implemented in
`regia_platform::window_os`.

## Gyro aiming

A pad with a gyroscope can aim. `InputSource::GamepadGyro { space }` reads the pad's turn rate as a 2D value in
rad/s: x is yaw (positive turning right), y is pitch (positive when the far edge of the pad tilts up). Bind it to an
`Axis2D` action, set the sensitivity with `Scale`, and gate it on a held button with `Chord`:

<!-- ignore-reason: continues the reader's `config` builder from the section above -->
```rust,ignore
use regia::input::{Binding, GyroSpace, InputSource, Modifier, Trigger};

let config = config
    .action("Aim", ActionKind::Button)
    .binding(Binding::new("Aim", InputSource::gamepad_button(GamepadButton::LeftTrigger)))
    .binding(
        Binding::new("Look", InputSource::GamepadGyro { space: GyroSpace::Local })
            .with_modifier(Modifier::Scale(Vec3::new(1.0, 1.0, 0.0)))
            .with_trigger(Trigger::Chord("Aim".into())),
    );
```

The `Chord` gates the action's phase, not its value, so read the gyro while `actions.pressed("Look")` is true:
`axis2d` keeps reporting the raw rate when the aim button is up. The value is a rate: turn the camera by
`value * delta_seconds` each frame, or add `ScaleByDelta` to the binding to
get the angle for the frame. `GyroSpace::World` measures yaw about the direction of gravity, so turning the body
pans the view however the pad is tilted; `GyroSpace::Local` (the default) measures it about the pad's own axis. A
pad without a gyroscope reads zero. Today the readings come from Steam Input's motion sensor (with the Steam
Input bridge on) and from the agent protocol's `gamepad_gyro` event; see
[Input (agents)](../agents/input.md#gyro-aiming).

## Testing input

The agent protocol can inject raw events and scheduled action values (`play.inject_input`), and
`InputInjection` does the same from a test, so input-driven behavior runs deterministically in
CI. See the [agent guide's testing page](../agents/testing.md). Input specification:
[spec 11](../../docs/specs/11-platform-and-input.md) §§ 5–7.

## Checking an input config

`regia input lint <config.ron>` reads an `InputConfig` RON file and reports:

| Code | Finding |
|---|---|
| `duplicate_key` | Two actions in one context fire on the same input (the same key, or the same key with the same chord modifier). This is the rule the in-game rebind screen uses to refuse a conflicting binding (`regia_input::context_clashes`), so the lint and the rebind screen agree. |
| `unbound_action` | A declared action that no context binds. Chord helpers and the actions named with `--optional ACTION` are left out. |
| `undeclared_action` | A binding to an action the config does not declare. |
| `layout_no_label` | A `keyboard_layout` preset has no printed label for a bound key, so the prompt would show a raw key code. |
| `layout_label_clash` | Two bound keys print the same label under one layout preset, so the player cannot tell the prompts apart. |

Some keys are shared on purpose, such as one key that both interacts and boards. Declare those pairs with
`--allow-shared CONTEXT:KEY:ACTION_A,ACTION_B`; `KEY` is a key code (`KeyE`), its printed label, or `*` for every key.
A declared pair is not reported.

`regia input diff <old> <new>` compares two files, each an `InputConfig` or an `InputOverrides` file. When one side is
a config and the other an overrides file, the overrides are applied to that config the way the runtime applies a
player's saved rebinds, so the diff shows exactly which defaults they change and whether a rebind now shares a key
with a default it left alone. Two overrides files are each applied to an empty config. The report lists `changed`
(an action bound differently: other inputs, chords, triggers or modifiers), `missing` (bound in old, not in new),
`extra` (bound in new, not in old) and `duplicate` (an overlapping pair in either file). Bindings are physical key
codes, so the diff compares key codes; `--layout FROM:TO` instead compares the label each key prints under the two
presets (`qwerty`, `colemak`, `colemak_dh`, `azerty`, `azerty_be`, `azerty_afnor`). That shows whether a player who moves
from one keyboard to the other sees the same letters in the prompts.

Both take `--json`. `input lint` prints `{"command": "input lint", "ok", "file", "contexts", "bindings", "findings":
[{"code", "message", ...}]}`; a `duplicate_key` finding adds `context`, `first`, `second`, `first_input`,
`second_input` (as RON) and `shared` (the inputs both fire on). `input diff` prints `{"command": "input diff", "ok", "old": {"file", "kind"}, "new":
{"file", "kind"}, "layout": null | {"from", "to"}, "changed": [{"context", "action", "old", "new"}], "missing",
"extra", "duplicate": [{"file": "old" | "new", "context", "first", "second", "shared"}]}`; `kind` is `config` or
`overrides`. Exit 0 means no findings (lint) or the same bindings (diff),
exit 1 means findings or differences, and exit 2 is a usage error or an unreadable file: `input_lint_usage`,
`input_lint_read`, `input_lint_parse`, `input_diff_usage`, `input_diff_read`, `input_diff_parse`.

## Mouse wheel

A wheel notch can be a button. `InputSource::wheel_up()` and `InputSource::wheel_down()` each press
once per whole notch of the vertical wheel, for one fixed step, with a released step between two
presses of the same direction. Three notches in one event are three presses, at 30 Hz and at 430 Hz
against the 60 Hz fixed loop. A fraction of a line carries until it makes a whole notch. Turning the
other way drops that fraction. A flung wheel queues at most 32 presses (`MAX_PENDING_WHEEL_NOTCHES`).

`InputSource::mouse_wheel_axis(WheelAxis::Y)` reads this frame's vertical wheel in lines (positive
is up). Pixel scrolling is 40 pixels per line. The value is applied once, on the frame's last fixed
step, the same way mouse motion is. A list that claims the wheel (`PointerClaims::set_wheel_claimed`)
takes the notches and the axis for that frame, so the game action does not fire.

Rebinding a button while scrolling stores the direction ("Mouse Wheel Up"). Rebinding an axis stores
"Mouse Wheel". Saved overrides are format version 4, the first version that holds a wheel source.
Older files load unchanged and the next save writes version 4. See [Input (agents)](../agents/input.md#mouse-wheel).

## Custom cursor image

`Window::cursor_image` replaces the OS arrow on desktop. `CursorImage::new` takes tightly packed
RGBA8 rows (top row first, straight alpha), a size and a hotspot. Each side must be from 1 to 256
pixels (`MAX_CURSOR_IMAGE_SIZE`), the byte count must be `width * height * 4`, and the hotspot must
lie inside the image. A bad image is `cursor_image_bad_size`, `cursor_image_bad_length` or
`cursor_image_hotspot_outside`. `None` restores the system's default arrow.

The runner uploads each distinct image once and keeps up to 16. An image the OS refuses is not
cached, and the arrow comes back (`cursor_image_refused` in the log). While `CursorRelease` holds
the pointer, the OS shows the default arrow; letting go restores the image. Android and iOS have no
pointer cursor to replace. `window.get` reports `{ width, height, hotspot_x, hotspot_y }` or
`null`. See [Window and virtual file system](../agents/window-and-vfs.md).

## Joysticks, throttles and wheels

A flight stick, a throttle or a wheel is a gamepad-class device. Elements the standard layout
does not name (`LeftStickX`, `South`, `RightTrigger`, and the rest) arrive as
`GamepadAxis::Raw(code)` and `GamepadButton::Raw(code)`. The code is the operating system's own
element number: on Linux, `(event type << 16) | event code` (`ABS_THROTTLE` is `0x30006`,
`BTN_TRIGGER` is `0x10120`); on macOS, `(usage page << 16) | usage` (generic-desktop `Z` is
`0x10032`). It is stable for one device on one platform and differs across platforms, so a
default binding is either per platform or captured by the player.

Bind one with `InputSource::gamepad_axis(GamepadAxis::Raw(0x30006))` or
`InputSource::gamepad_button(GamepadButton::Raw(0x10120))`. In RON that is
`GamepadAxis(Raw(196614))` and `GamepadButton(Raw(65824))`. Rebind capture records the same
element; the label is `Axis 0x30006` or `Button 0x10120`. A raw axis has no dead zone until a
binding adds one. `Pad::info` names where the standard-layout names came from (`database`,
`driver`, `unmapped` or `unreported`) and lists the native code behind each named element.
`Gamepads::set_raw_for_mapped(true)` also reports each named element a second time under its
native code. Android, iOS and the web report only the standard layout.

`input.joysticks` lists the connected devices and their raw values. `play.inject_input` names a
raw element `raw:0x30006` (hex) or `raw:196614` (decimal). Saved overrides that hold a raw source
are format version 5. See [Joysticks, throttles and wheels](../agents/input-joysticks.md).
