# Mobile lifecycle, thermal and touch controls

Android takes the window away on every home press or screen-off. The renderer must drop every
surface before the callback returns and create one per window on resume, keeping the GPU device.
The OS also throttles a hot phone, and touch screens have no keys. These methods let an agent test
all three on a desktop, without a phone (ADR-527).

| Method | Permission | What it does |
|---|---|---|
| `lifecycle.get` | read | Lifecycle state, the drill queue, the surface audit and the live audio output streams (`audio.live_output_streams`). |
| `lifecycle.drill` | play | Queue synthetic suspend → resume cycles. |
| `thermal.get` | read | The thermal reading in effect, the override and the quality governor. |
| `thermal.set_override` | play | Force a thermal reading, or clear the override. |
| `safe_area.get` | read | The safe-area insets in effect, any desktop/test override and the safe rectangle. |
| `safe_area.set_override` | play | Force safe-area insets (display cutout / notch test override), or clear the override. |
| `input.touch_controls` | read | Touch zones, gesture bindings, which finger holds which zone. |

## Suspend/resume drills

`lifecycle.drill { "cycles": N }` (1..=1000) queues N cycles. The windowed runner runs one cycle
per frame. Each cycle sends `Suspended` then `Resumed` through the runner's own lifecycle tracker,
the same path a Steam Deck wake takes. On a desktop the real surfaces are dropped and recreated,
audio output stops and starts again, and gameplay time does not advance. `{ "cancel": true }`
drops the queue.

```json
{ "cycles": 20 }
→ { "queued": 20, "pending": 20, "completed": 0 }
```

When the app is not running (before the first resume, suspended by the OS, or exiting), nothing
is queued:

```json
{ "cycles": 20 }
→ { "queued": 0, "refused": "lifecycle_not_running", "state": "suspended" }
```

| `refused` code | Meaning |
|---|---|
| `lifecycle_not_running` | The app is not in the `running` state; wait until `lifecycle.get` reports it. |

Bad parameters (`cycles` missing, 0, or over 1000) are `INVALID_PARAMS` (`F0002`).

## The surface audit

The renderer reports to the surface audit after every lifecycle transition. The audit checks three
rules:

| Violation `code` | Rule broken |
|---|---|
| `surface_kept_while_suspended` | A surface was still alive after `Suspended` or `WillTerminate`. |
| `surface_missing_after_resume` | After `Resumed`, fewer surfaces were alive than windows exist. |
| `surface_count_mismatch` | Surfaces created − dropped ≠ surfaces alive (a leak or a double drop). |
| `gpu_submit_while_suspended` | The GPU queue took a submit while the app was suspended (spec 140 § 4 rule 1, ADR-10925). |

The fourth rule is the iOS one: Metal refuses command buffers from an app in the background, and
the OS may end an app that keeps trying. The windowed runner marks GPU work suspended after each
`Suspended` it applies and allowed again before each `Resumed`; every queue submit made in between
is counted, whichever code made it: the count is taken where wgpu hands command buffers to the
backend, so bakes, readbacks and warm-ups are in it as well as frames. `audit.submits_while_suspended` in `lifecycle.get` (and `submits_while_suspended=` on
the `regia surface audit:` log line) must stay 0. Headless worlds never mark it, so tests that share
a process do not see each other's suspensions.

`lifecycle.get` also reports `platform_caps`: `can_quit` is `false` on iOS, where a game must not
quit itself (hide its "Quit" menu item; spec 140 § 4 rule 4), and `fixed_window` is `true` on
Android and iOS, where the window is the whole screen.

`lifecycle.get`:

```json
{}
→ { "state": "running", "resume_count": 21,
    "drill": { "pending": 0, "completed": 20 },
    "audit": { "clean": true, "suspends": 20, "resumes": 21, "live": 1, "windows": 1,
               "created_total": 21, "dropped_total": 20, "violation_count": 0, "violations": [] },
    "surfaces": { "live": 1, "created_total": 21, "dropped_total": 20, "lost_streak": 0 },
    "audio": { "live_output_streams": 1 },
    "bonjour": null }
```

`bonjour` is the LAN agent listener's advertisement on an iOS device (`null` without one; see
[UIKit scenes, text, live screen settings and Bonjour](kib-ios-lifecycle-platform.md#bonjour)).

`surfaces` is `null` without the renderer. `audio.live_output_streams` counts the device audio
output streams still alive in the process: every suspend closes the output stream (with its OS
audio unit and mixer buffers) before it returns, and every resume opens one, so after a drill it is
1 with an output device and 0 without. A higher value means closed streams outlive their owner and
the footprint grows with every cycle (ADR-16176). The audit keeps the first 32 violations; each has
`code`, `event`, `resumes` (resumes seen before it) and the counts it saw. `violation_count` keeps
counting after 32.

A full check: `lifecycle.drill { "cycles": 50 }`, then `play.wait_until` on `lifecycle.get`'s
`drill.pending == 0`. Then expect `audit.clean` to be true, `audit.resumes` to have grown by 50 and
`audio.live_output_streams` to be at most 1.
Take a `seeing.screenshot` to confirm the frame came back.

On a phone, the platform layer logs one `regia surface audit: suspends=… resumes=… created=…
dropped=… live=… windows=… violations=…` line per resume. `cargo xtask android-lifecycle` (and
`android-pass`) retains the latest snapshot with the highest violation count and fails when that count
is above 0 (ADR-11363). A new process resets its counters, so its clean audit must not erase an earlier
failure. With no violations, the report still holds the last snapshot.

## Thermal override

`thermal.get` returns `reading` (the `ThermalState` in effect: Android's `PowerManager` status and
10-second headroom, idle on desktop) and `override` (the forced reading, or `null`). It also
returns `governor`: `enabled`, `level` 0..=3, `factors`, `min_scale`, `relax_seconds`, `max_fps`
(the frame cap per level), `base_render_scale`, `holding_max_fps` and `base_max_fps`.

`thermal.set_override { "status": "severe", "headroom": 0.95 }` forces a reading from the next
frame. Statuses are `none`, `light`, `moderate`, `severe`, `critical`, `emergency` and
`shutdown`. Headroom is optional, `>= 0` (1.0 = the severe threshold). `{ "clear": true }`
removes the override, and the OS reading returns. The answer is `{ before, after }`.

The governor then steps the render scale down at once, and back up one level per `relax_seconds`
of cooler readings. When the host set `ThermalGovernor::max_fps` for that level, it also caps the
frame rate. Each level change writes a `ThermalLevelChanged { from, to, reading }` message. Games
read it to shed their own load: simulation detail, particle budgets, AI tick rate.

A check: `thermal.set_override { "status": "critical" }`, step a frame, then expect
`render.get_profile`'s `thermal.governor_level` to be 3 and the render scale to have dropped. Then
`thermal.set_override { "clear": true }`. The scale returns only after the relax time, so turn the
governor off from game code when a test needs the scale back at once.

## Safe-area override

On Android, `regia_platform::SafeArea` reads the decor view's `WindowInsets` (`systemBars()` and
`displayCutout()` on API 30+, or system window insets unioned with `DisplayCutout.getSafeInset*` on
API 28–29) on resume, resize and focus changes. On desktop the OS reports all zeros.

`safe_area.get` returns `insets` (`{ left, top, right, bottom }` in physical pixels), `override`
(the forced `SafeAreaOverride`, or `null`) and `safe_rect` (`[x, y, width, height]` inside the
primary window, or `null` when no window size is known):

```json
{}
→ { "insets": { "left": 0, "top": 118, "right": 0, "bottom": 64 },
    "override": { "left": 0, "top": 118, "right": 0, "bottom": 64 },
    "safe_rect": [0, 118, 1080, 2218] }
```

`safe_area.set_override { "top": 118, "bottom": 64 }` forces physical safe-area insets from the
next frame (omitted edges default to `0`; at least one of `left`, `top`, `right`, `bottom` is
required unless `clear: true`). `{ "clear": true }` removes the override so desktop returns to
zeros and Android returns to its live display cutout. The answer is `{ before, after }`. Desktop
hosts can also set `REGIA_SAFE_AREA=left,top,right,bottom` at startup.

```json
{"method": "safe_area.set_override", "params": {"top": 118, "bottom": 64}}
{"method": "safe_area.set_override", "params": {"clear": true}}
```

Every `UiRoot` marked with `SafeAreaPadding` re-lays out on the next frame and keeps its children
clear of the inset edges.

## Touch controls

A host maps touches to actions with the `regia_input::TouchControls` resource (code, not a RON
file):

- **Zones**: rectangles in normalized window coordinates (0..1, top-left origin, y down). The
  first finger that lands in a zone claims it until the finger lifts. A `Button` zone holds its
  action at 1.0. A `Stick` zone is a floating stick: the finger's offset from where it landed, y
  up, divided by `radius_px`, clamped to unit length, with a `dead_zone`.
- **Gesture bindings**: `tap`, `double_tap`, `long_press`, `swipe` (any direction; the value is
  the direction; the recogniser emits it only for a drag of at least 48 px that lifts within
  1 second), `swipe_up` / `swipe_down` / `swipe_left` / `swipe_right`, `pinch` (x = scale − 1)
  and `two_finger_pan` (movement in screen heights, y up). Each pulses its action for `frames`
  frames, optionally only inside a rectangle. A zone claims the finger that starts inside it.
  Gesture suppression uses the gesture's point: a tap, double tap or long press uses its position
  (the lift or the hold), a swipe uses its start, and a pinch or two-finger pan uses its center.
  A tap that lifts outside a zone still pulses when the finger went down inside one.

The values go through `InputInjection`, like the UI's virtual sticks, so triggers and phases work
as they do for a key.

`input.touch_controls`:

```json
{}
→ { "installed": true,
    "zones": [{ "name": "move", "action": "move", "rect": { "min": [0, 0], "max": [0.5, 1] },
                "kind": { "type": "stick", "radius_px": 120, "dead_zone": 0.1 } }],
    "gestures": [{ "gesture": "swipe_up", "action": "jump", "rect": null, "frames": 2 }],
    "claims": [{ "finger": 1, "zone": "move" }], "held_actions": ["move"],
    "fingers": [{ "id": 1, "phase": "Moved", "start": [200, 600], "current": [260, 540] }] }
```

Without the resource the answer is `{ "installed": false, "fingers": [...] }`. Drive the zones
with `play.inject_input` touch events (`{ "type": "touch", "id", "phase", "x", "y" }`, see
[testing](testing.md)), then read the action with the input methods.

Each finger in `fingers` carries `pressure`: 1.0, unless the platform reports a force (iOS 3D Touch
and Apple Pencil, pens; spec 140 § 6.1), which gives 0..1. A touch event may set `"pressure"`
(0..=1) to simulate one; a value outside that range is `INVALID_PARAMS`.

## Not covered

- The drill runs on a desktop. It does not reproduce Android's own teardown order (the activity's
  `onPause` before the window goes) or a native window that comes back at a new size. The device
  pass still covers those.
- The thermal override does not change what the OS throttles, only what the engine sees.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
input.touch_controls
lifecycle.get
safe_area.get
thermal.get
thermal.set_override
```
