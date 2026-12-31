# Show your work: the presenter (agents)

ADR-15799, ADR-16639, ADR-16767, ADR-16768. Code: `regia_presenter` (the presenter, its overlay, its recorder and its
agent adapter), `regia_agent::presenter` (the dispatcher's pacing hook and the `presenter.*` methods),
`regia_editor::ui_routes` (where each editor method is done in the editor).

Show your work makes an agent's calls visible, so a person watching the app (or a screen recording) can follow
along. While the presenter is on, the dispatcher holds every agent call until the presenter has shown it:

1. An agent pointer moves from where it rests to the control the call acts on, on a gently curved path that eases
   in and out, then gives a click pulse. When that control is not on screen yet, the pointer first goes to the menu,
   row or tab that leads there and presses it, one opener after the other, and a control that is scrolled out of view
   is scrolled into view.
2. The control is outlined.
3. A caption card at the bottom of the window says what the agent does (the method) and why (the call's `reason`),
   above a list of the last 8 steps.
4. After a short dwell the call runs, and the next held call starts its step.

The openers are really pressed, with the same click a screen reader sends. The last control is pointed at and never
pressed: the call that follows runs the function that control runs, with the call's own parameters, and answers its
result. Pressing the control as well would do the work twice.

A call whose control is not drawn this frame (or that names no control) is not an error: it is captioned as a
background step, `Background step: <method>`, and held for a short read time instead of the pointer move.

The presenter is off by default. While it is off, the dispatcher's only cost is a few resource lookups per frame and
one branch per call: no call is held, the presenter is never asked, and no held queue is made. `reason` is still
stripped from the call's parameters (see below).

## Mounting

The presenter is desktop-only and lives on the editor side of the dependency rule: no runtime crate may depend on it,
and it depends on no editor crate (a test walks the workspace manifests to check), so any egui desktop app can mount
it with only egui and `regia_presenter` (the `record` feature adds the video encoder). An app that mounts it:

- calls `Presenter::begin_frame(ctx)` before it draws and `Presenter::show(ctx)` after, as the last thing it draws;
- registers each control an agent call can act on with `regia_presenter::register_response(id, &response)` (or
  `register_rect(ctx, id, rect, layer, kind)`), under a stable control id; targets drawn in one frame resolve in
  the next;
- with the `agent` feature, inserts `regia_presenter::agent::agent_presenter(&presenter, resolver)` into its agent
  world as the `AgentPresenter` resource. The resolver maps a call (method and parameters) to a `Shown`: the caption
  (`what`) and the `route`, the control ids a person would go through, outermost opener first and the control last. An
  empty route is a background step. The default, `method_name_route`, uses the method name as the only control id.

`Presenter::with_clock` takes the host's own clock in seconds, for an app that renders at a fixed time step or a test
that must not wait.

An app that can also be recorded (feature `record`) does three more things each frame:

- it hands over pictures. An app whose egui backend answers the screenshot and window-size commands calls
  `Presenter::size_window_with_egui(ctx)` and, after `show`, `Presenter::capture_with_egui(ctx)`. Any other app sizes
  its window from `Presenter::record_view()`, asks `Presenter::frame_due()` after each drawn frame, and answers a due
  slot with `Presenter::offer_frame(slot, picture)`;
- it hides its own debug overlays, counters and toasts while `regia_presenter::record::is_clean(ctx)` is true;
- parts that draw without an egui context read `Presenter::clean_flag()`. The editor takes it as a resource:
  `regia_editor::clean_capture::CleanCapture(presenter.clean_flag())`.

Without a mounted presenter, every `presenter.*` method answers `presenter_not_mounted`.

## In the editor

The editor mounts the presenter on its first drawn frame. A headless editor with a GPU adapter mounts it at its start
and draws its window into a picture that no screen shows, only while the presenter is on ([Recording without a
window](#recording-without-a-window)); with `--no-gpu` it has none and answers `presenter_not_mounted`. Every editor
agent method declares where a person does the same thing, as data in
`crates/regia_editor/src/ui_routes/table.rs`:

| Declared as | Shown as |
|---|---|
| a menu item (`editor.save_level`: File, Save level) | the menu opens, submenus after it, and the pointer rests on the item |
| a dock panel's control (`editor.add_component`: Inspector, Add component) | View, Panels and the panel's row when the panel is closed, its tab when it is behind another, then the control |
| a dock panel (`editor.set_property`: the Inspector) | the panel; no single button stands for the call |
| a tool window's control | the menu item that opens the window, then the control in it |
| `background("...")` | a background step with that one-line caption; reads and calls no control performs |

`editor.command`, `editor.menu_invoke` and `editor.layout_apply { "open": ... }` are shown on the menu item, action or
panel row their parameters name. A method with several controls is shown on the one its parameters point to, or on the
panel when they do not say. A runtime method no editor control performs (`scene.spawn`, for example) is a background
step.

A caption names the menu, panel or window and the control, such as `File: Save level`. It never shows a parameter's
value, so no path, name or key in a call reaches the screen. The `reason` is shown as the agent wrote it, so leave
paths, names and keys out of it.

The editor's own agent panel is paced the same way as an external connection. With several connections, the oldest
call of all of them is shown first.

A test fails when an editor method has no row, when a row names a menu, panel, window or action that does not exist,
and when a row points at a control that runs another method.

### Demo script

`tools/presenter-demo/build_a_scene.jsonl` builds a small scene (a floor, a table and a lamp) with every edit shown on
its control. It has one call per line: `method`, `params` and, where a later line needs a value, `save` (a name and the
JSON pointer of the value in the result). A parameter that is exactly `"$name"` is replaced by the saved value; lines
starting with `#` are comments.

```text
presenter.start { "speed": 1.0 }
editor.create_entity { "kind": "cuboid", "reason": "Start with something to stand on" }
editor.outliner_rename { "entity": <the entity>, "name": "Floor" }
editor.undo
presenter.stop
```

## Pacing

The presenter's clock is real time times the speed factor, from 0.25 (a quarter of real time) to 1 (real time, the
default). The pointer's approach takes 0.3 to 1 scaled seconds, growing with the distance; it then dwells 0.45 scaled
seconds on the control. On an opener it rests 0.2 scaled seconds, presses it, and waits up to 0.5 scaled seconds for
the next control to appear; when nothing appears, the call is shown on the last place reached. The menus it opened close
after the call, and the next call starts once a frame was drawn without them. A background step holds its call for 0.6
scaled seconds. Paused, the presenter holds every call and the pointer stops; each `presenter.step` then lets exactly
one more call through, at the paced rhythm, and the presenter stays paused after it.

The caption card has the same controls: Pause or Resume, Step, a speed slider and Stop.

A read that repeats the call before it, with the same method and parameters, runs at once and is not shown again, so
waiting for a result by asking repeatedly makes one step, not many. Paused, it is held like every other call.

Held calls run in arrival order. Calls on one connection are never reordered: a call that arrives while older
calls are held waits behind them, even when the presenter stops in between. Stopping releases every held call at
once, in order. `presenter.*` calls are never held, so an agent can always pause, step, slow down or stop.

A held call keeps its server timeout (30 s unless the request sets `timeout_ms`): at speed 0.25 with a deep queue,
raise `timeout_ms`. A call behind four closed openers can take about 20 s by itself at that speed. A call whose caller
gave up is dropped from the held queue without being shown.

## Recording

`presenter.record_start` records the app to a WebM file (AV1, no sound) inside the project, and `presenter.record_stop`
ends it. The presenter must be on.

**Size.** `presenter.record_preset` sets the picture size before the recording: `1080p` (1920x1080), `1440p`
(2560x1440), `2160p` (3840x2160), or upright `vertical` (1080x1920), `vertical_1440p` (1440x2560) or `vertical_2160p`
(2160x3840). `scale` sets how large the interface is inside it: at 2, a
`2160p` picture shows the layout of a 1920x1080 window with twice the detail. `window` goes back to the window's own
size. A picture of another size is refused and counted in `wrong_size`, for example while the window is still
being resized or when it does not fit the display.

**Clean mode.** While a recording runs the app hides its debug overlays, stat counters, debug text and notification
toasts. No setting is changed: they return when the recording ends, and toasts are kept in the notification history.
In the editor the grid, gizmo and selection outline stay. The presenter's own pointer, highlight and caption card stay
too. Agent screenshots taken meanwhile lack the editor's selected-debug and visual-log overlays.

**Privacy.** While a recording runs, every text in the frame, from any panel, is redacted before it is painted:

| On screen | In the video |
|---|---|
| a path inside the project | the project-relative path |
| any other absolute path | `[path]` |
| the project folder itself | `[project]` |
| the account name, the host name | `[user]`, `[host]` |
| keys, tokens, e-mail addresses | a mark in their place |

Text the redaction cannot rewrite is left blank. The answers of `presenter.record_*` name the file project-relative
too.

**The app never waits for the encoder.** Pictures go through a bounded queue to an encoder thread. When the queue is
full the picture is dropped, `dropped` counts it, and the video repeats the picture before it. The video therefore
keeps real time, and its frame count is always `frames`. Encoding large pictures live needs a fast machine: when
`repeated` grows, use a smaller preset or a lower `fps`.

**Stopping takes two calls or more.** `presenter.record_stop` answers at once, usually with `record.state` =
`finishing`. Call it again until the state is `saved`, or until it answers the error that ended the recording. Only
one recording runs at a time, and a new one can start once the last file is written.
`presenter.stop` ends a running recording too; its result is still answered by `presenter.record_stop`.

### Recording profile

`presenter.record_profile { "profile": "tutorial" }` gives the app one fixed look for a video, and a script the last
word on when it ends:

- **Look.** The picture size of `preset`, an interface scale that stays readable in it, and the default dark theme.
  They are in force over the user's own settings and never saved.
- **Keys.** The keys that do the same as a call are shown while it runs, from the user's own shortcuts, and are gone
  two seconds later. `key_display: false` leaves them out.
- **Captions.** `captions: false` leaves the caption card out. The pointer and the highlight stay.
- **Pointer.** It hides `idle_cursor_s` seconds after it last moved and comes back with the next move.

`profile: null` or `presenter.stop` ends the profile and puts the look and the window size back. So does the lease:
`lease_s` seconds without a `presenter.*` or shown call end it, with the recording and the presenter, because the script
that asked for it is gone. When the app itself ends there is nothing to put back either: no setting was changed on disk.

### Holding a picture

`presenter.record_hold { "seconds": 4 }` asks for four more seconds of video without a call, on top of what is left of an
earlier hold. It answers at once. Ask again without `seconds` until `holding_s` is 0; `frame` is the video's length in
frames, the one being drawn included, so a script can note where a part begins.

The answer's `highlight` is the control outlined last: its place in pixels of the picture and `serial`, the number of
controls outlined so far. The same `serial` in two answers means that nothing new was outlined between them. It is
`null` before the first one.

### The corner region

A video often shows something else in one corner, such as its narrator, laid in when the video is cut.
`presenter.caption` with `corner` keeps that place free: an empty 16:9 region with a thin frame, drawn over the
interface. The presenter only draws the empty region. It uses no camera and puts nothing into it.

- `{ "at": "bottom_right", "percent": 25 }` shows it or moves it. `at` is `top_left`, `top_right`, `bottom_left` or
  `bottom_right`; `percent` is its share of the picture's width, 10 to 40 (default 25).
- `null` hides it. A caption without `corner` leaves it as it is, and `presenter.stop` takes it away.
- The caption card moves up when the region would cover it.

The answer to a call with `corner` says where it is, in pixels of the picture, or `null` when it is hidden:

```json
presenter.caption { "text": "Add a light", "corner": { "at": "bottom_right", "percent": 25 } }
→ { "on": true, "paused": false, "speed": 1.0, "held": 0,
  "corner": { "at": "bottom_right", "percent": 25, "x": 1416, "y": 786, "width": 480, "height": 270 } }
```

### Private texts

`private` in `presenter.record_start` lists texts that must not be seen, such as a home folder or a host name. They
are looked for in every text of every frame after the redaction, as whole words and in any case. One that is found ends
the recording: the picture is not taken, no file is left, and `presenter.record_stop` answers
`record_privacy_violation`. The redaction knows the account and folders of the app's own process; use `private` for
what else the script knows. No answer repeats the texts.

### Recording without a window

In a headless editor a recording has its own clock. Each drawn frame is one frame of the video and moves the presenter
and the open level by `1/fps` seconds, however long it took to draw. No picture is dropped or repeated on a slow
machine; the recording only takes longer. A `play.wait_until` or `play.step` call runs at its own pace. The worlds of
extra network clients in Play are not slowed down with the video.

## `reason`

Every agent call may carry an optional string parameter `reason`: why the agent makes the call. The dispatcher
removes it before the method's own parameter check, so no method rejects it, and a mounted presenter shows it as
the caption's second line. A method that declares its own `reason` parameter (for example `server.kick`) keeps
it. A `reason` of another type is refused with `F0002`. `agent.schema` lists it once, under `common_params`:

```json
{ "common_params": { "reason": { "type": "string", "description": "Why the agent makes this call; ..." } } }
```

```json
{ "method": "scene.spawn", "params": { "name": "Lamp", "reason": "The room needs a second light" } }
```

## Methods

Every method answers the presenter's state: `on`, `paused`, `speed` and `held` (calls waiting on the presenter).
None of them is held, and none changes the scene.

They need the `play` permission and count against the limit of changing calls per second: they decide when the calls
of every connection run, so a client that may only read cannot use them. `presenter.record_start` writes a file and
needs `edit_scene`. A client that polls `presenter.record_hold` or `presenter.record_stop` should pause between two
calls; `regia-xtask walkthrough --record` waits 50 ms.

### `presenter.start`

Turns the presenter on. `speed` (number, optional): the speed factor, 0.25 to 1; without it the last speed set
is kept (1 at first). Starting an already running presenter only sets the speed.

```json
presenter.start { "speed": 0.5 }
→ { "on": true, "paused": false, "speed": 0.5, "held": 0 }
```

Errors: `presenter_bad_speed` (outside 0.25 to 1), `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.stop`

Turns the presenter off and releases every held call in arrival order. Stopping a stopped presenter is not an
error.

Errors: `presenter_not_mounted`.

### `presenter.pause`

Pauses (`paused: true`, the default) or resumes (`paused: false`).

```json
{ "paused": true }
```

Errors: `presenter_off`, `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.step`

Pauses the presenter and lets exactly one held call through. While running, the call in progress finishes and the
presenter pauses after it; while paused, the next held call gets its step. Steps add up: two steps release two
calls. The presenter stays paused; `presenter.pause { "paused": false }` resumes.

Errors: `presenter_off`, `presenter_not_mounted`.

### `presenter.set_speed`

Sets the speed factor, on or off. `speed` (number, required): 0.25 to 1.

```json
{ "speed": 0.25 }
```

Errors: `presenter_bad_speed`, `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.caption`

Shows a caption the agent writes itself, outside any call, and outlines `target` when that control is drawn.
`text` (string, required, at most 1024 bytes): one short line. `why` (string, optional): shown under it.
`target` (string, optional): a control id. The answer adds `target_found` when a target was named; a target that
is not drawn makes a background-step caption, not an error.
`corner` (object or `null`, optional): the [corner region](#the-corner-region).

```json
{ "text": "Add a light", "why": "The room is too dark", "target": "outliner" }
```

```json
{ "on": true, "paused": false, "speed": 1.0, "held": 0, "target_found": true }
```

Errors: `presenter_off`, `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.record_preset`

Sets the size to draw and record at. `preset` (string, required): `1080p`, `1440p`, `2160p`,
`vertical`, `vertical_1440p`, `vertical_2160p` or `window`.
`scale` (number, optional, default 1): pixels per interface point, 0.5 to 4. It works with the presenter on or off.
The answer adds `view`, which is `null` for `window`.

```json
{ "preset": "vertical", "scale": 2 }
```

```json
{ "on": true, "paused": false, "speed": 1.0, "held": 0,
  "view": { "preset": "vertical", "width": 1080, "height": 1920, "scale": 2.0 } }
```

Errors: `presenter_recording` (a recording is running), `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.record_profile`

Puts a [recording profile](#recording-profile) in force, or ends it. The presenter must be on.

| Parameter | Meaning |
|---|---|
| `profile` (string or `null`, required) | `"tutorial"`, or `null` to end the profile |
| `preset` (string, default `1080p`) | A size of `presenter.record_preset`, not `window` |
| `key_display` (boolean, default true) | Show the keys of each call |
| `captions` (boolean, default true) | Show the caption card |
| `idle_cursor_s` (number, default 2) | Hide the pointer this long after its last move, 0.5 to 60 |
| `lease_s` (integer, default 120) | End the profile after this long without a call, 1 to 3600 |

```json
presenter.record_profile { "profile": "tutorial", "preset": "1080p", "idle_cursor_s": 2 }
→ { "on": true, "paused": false, "speed": 1.0, "held": 0,
  "profile": { "name": "tutorial",
    "view": { "preset": "1080p", "width": 1920, "height": 1080, "scale": 1.5 },
    "key_display": true, "captions": true, "idle_cursor_s": 2.0, "lease_s": 120 } }
```

Errors: `record_profile_unknown`, `presenter_off`, `presenter_recording` (a recording is running),
`presenter_bad_params`, `presenter_not_mounted`.

### `presenter.record_hold`

[Holds the picture](#holding-a-picture). `seconds` (number, optional, default 0): 0 to 60; 0 only asks.

```json
{ "seconds": 4 }
```

```json
{ "on": true, "paused": false, "speed": 1.0, "held": 0,
  "hold": { "frame": 120, "holding_s": 4.0,
    "highlight": { "serial": 3, "x": 24, "y": 96, "width": 310, "height": 640 } } }
```

Errors: `presenter_not_recording`, `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.record_start`

Starts a recording. `path` (string, optional): a project-relative `.webm` file that does not exist yet; without it the
first free `recordings/recording-<n>.webm`. `fps` (integer, optional, default 30): 1 to 60. `private` (list of strings,
optional): up to 32 [private texts](#private-texts) of at least 3 characters and at most 1024 bytes. It writes a file,
so it needs the `edit_scene` permission. A path outside the project is refused with `F0002` and `data.reason`
`path_outside_project`.

```json
{ "path": "recordings/tour.webm", "fps": 30 }
```

```json
{ "on": true, "paused": false, "speed": 1.0, "held": 0,
  "record": { "state": "recording", "path": "recordings/tour.webm", "fps": 30, "width": 1920, "height": 1080,
    "frames": 0, "captured": 0, "dropped": 0, "wrong_size": 0, "repeated": 0, "bytes": 0 } }
```

`frames` is the video's length in frames so far, `captured` the pictures taken, `dropped` those the encoder had no
room for, `repeated` the frames that repeat the one before, and `bytes` the size of the finished file. `width` and
`height` are 0 until the first picture when no preset is set.

Errors: `presenter_off`, `presenter_recording`, `presenter_record_unavailable`, `presenter_record_file_exists`,
`presenter_record_failed`, `presenter_bad_params`, `presenter_not_mounted`.

### `presenter.record_stop`

Ends the recording and answers `record` as above. While `record.state` is `finishing`, call it again. Once it is
`saved`, more calls repeat the result.

```json
{ "on": true, "paused": false, "speed": 1.0, "held": 0,
  "record": { "state": "saved", "path": "recordings/tour.webm", "fps": 30, "width": 1920, "height": 1080,
    "frames": 912, "captured": 905, "dropped": 3, "wrong_size": 0, "repeated": 10, "bytes": 1843200 } }
```

Errors: `presenter_not_recording`, `presenter_record_no_frames` (`data.wrong_size`: how many pictures had another
size), `presenter_record_failed` (`data.reason`: `encode_io` or `encode_failed`; no file is left),
`record_privacy_violation` (a private text was drawn; no file is left),
`presenter_record_unavailable`, `presenter_not_mounted`.

## Errors

| Code | Kind | Meaning |
|---|---|---|
| `presenter_not_mounted` | unsupported | The app has no presenter (a headless runtime, or an app that does not mount it). |
| `presenter_off` | unsupported | `pause`, `step`, `caption` or `record_start` while the presenter is off: call `presenter.start` first. |
| `presenter_bad_speed` | invalid params | The speed factor is outside 0.25 to 1. |
| `presenter_bad_params` | invalid params | A parameter has the wrong type or is outside its range. |
| `presenter_recording` | unsupported | A recording is running, or its file is still being written: call `presenter.record_stop` until it is saved. |
| `presenter_not_recording` | unsupported | `record_stop`, and nothing was recorded since the app started. |
| `presenter_record_unavailable` | unsupported | The app was built without `regia_presenter`'s `record` feature. |
| `presenter_record_file_exists` | invalid params | The file exists; a recording never replaces one. |
| `presenter_record_no_frames` | unsupported | The recording ended without a usable picture, so there is no video. |
| `presenter_record_failed` | internal | The file or the encoder failed; no video is left. |
| `record_profile_unknown` | invalid params | `profile` is not the name of a recording profile: pass `"tutorial"`. |
| `record_privacy_violation` | unsupported | A text of `private` was drawn, so the recording ended; no video is left. |

## Example session

```text
presenter.start { "speed": 0.5 }
scene.spawn { "name": "Lamp", "reason": "The room needs a second light" }
presenter.step
presenter.step
presenter.pause { "paused": false }
presenter.stop
```

A recorded session:

```text
presenter.start {}
presenter.record_preset { "preset": "1080p" }
presenter.record_start { "path": "recordings/tour.webm" }
scene.spawn { "name": "Lamp", "reason": "The room needs a second light" }
presenter.record_stop
presenter.record_stop
presenter.stop
```

## Limits

- Routing a call to the control a user would press is the app's job: the app declares the route and registers its
  controls. A call with no registered control is a background step.
- In the editor, a panel floating in its own OS window is not registered, so its calls show as far as the menu that
  opens it.
- With the editor in another language, a control known only by its English label is shown on its panel or menu.
- Recordings have no sound.
- Text that is part of a picture (a viewport image, an icon, a screenshot shown in a panel) is not redacted. Look at
  what the scene itself shows before you publish a recording.
- Redacted text can be shorter or longer than the original, so a label may move a little while recording.
