# Playtest detectors

Detectors that run during play, with any driver. A finding is a lead: something to look at, not a verdict that the run failed. They count fixed steps and frames. They do not use wall-clock time.

`playtest.detect`, `playtest.drive`, and `playtest.drive_cancel` need edit permission and change state. `playtest.findings` and `playtest.drive_status` are read-only. `demo.screenshot_at` needs play permission, like `demo.seek`, because the seek moves the demo.

## playtest.detect

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "playtest.detect",
  "params": {
    "enable": ["dead_control", "soft_lock", "script_error", "silent_audio"],
    "params": {}
  }
}
```

`enable` is required. An empty list disarms the detectors and keeps the findings already stored. Arming again continues the sequence numbers. An unknown name returns `detect_unknown_kind` and leaves the armed set as it was.

`params` is optional. Omitted numbers use the defaults. An explicit `0` is zero.

| Field | Default | Meaning |
|---|---|---|
| `window_frames` | 30 | Dead-control and silent-audio window, in fixed steps. |
| `input_frames` | 120 | How recently an action must have fired for input to count as live. |
| `stall_frames` | 1200 | How long the progress metric must stay unchanged. |
| `min_db` | -60 | A voice quieter than this is silent. Must be finite. |
| `ignore_actions` | empty | Bound actions that do not open a dead-control watch. |
| `watch` | empty | Extra entity bits or names folded into the dead-control digest. |
| `metric` | absent | When set, soft-lock uses a host snapshot instead of position and screens. |
| `expect_audio` | empty | Entity bits, names or tags that are watched even without a play request. |
| `capture` | false | Ask for one screenshot per finding kind, at most one per 600 frames. |

The result is `{ "enabled": ["..."], "armed": true }`.

## playtest.findings

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "playtest.findings",
  "params": { "since_seq": 0 }
}
```

Returns findings with `seq` greater than `since_seq` (omit it for every stored finding) and `next_seq`, the next sequence number that will be assigned. Sequence numbers start at 1.

```json
{
  "seq": 1,
  "kind": "dead_control",
  "frame": 4410,
  "tick": 4410,
  "subject": { "action": "interact" },
  "text": "action interact triggered at frame 4380; no watched state changed in 30 frames",
  "evidence": { "track_offset_ms": null, "screenshot": null }
}
```

`subject` has exactly one of `action`, `entity` or `emitter`. `track_offset_ms` is the virtual key-track clock when a recording is open, and null otherwise. `screenshot` is a file path when a capture finished, and null until then or when no renderer is installed. One finding is stored per episode, not on every later frame. The store keeps the newest 1024 findings.

## Detectors

**dead_control.** A bound input-map action fires, and within `window_frames` none of the watched state changes: the possessed entity's transform, linear velocity, animation state and UI focus, plus any `watch` token that resolves to an entity transform. A same-step change, or a host call that reports the action wrote state, closes the watch with no finding. The watched set does not include every component a system might write. A finding means those watched values stayed put.

**soft_lock.** An action fired within `input_frames`, and the progress metric is unchanged for `stall_frames`. The default metric is the player position quantized to 0.5 m, the sorted set of open UI screens, and the level id's display text. When `params.metric` is set, the metric is the string last given to the host snapshot (`PlayDetect::note_metric`). The sampler does not read an arbitrary component field. The finding fires once until the metric changes.

**script_error.** A new mod error, or a log line whose level is `ERROR`, or whose message contains `panicked` or `assertion failed`. The substring `assert` alone does not match, and neither does the word `panic` inside other text. The same source and text produce one finding. Mod errors that already existed when the detector was armed are not findings. A disabled script that only warns is not a finding.

**silent_audio.** An emitter named in `expect_audio` (entity bits, entity name or tag), or an emitter whose play was requested while the detector is armed, reports zero voices or a peak below `min_db` for `window_frames`. An audible step ends the episode, so a later silence can fire again. A missing expected emitter counts as silence. When several emitters match one token, the loudest peak is the one that is measured.

## False positives

A finding is a lead. Dead control does not see a write that never touches the watched transform, velocity, animation state, focus, `watch` tokens, or a host effect note. Soft lock does not see progress that is not in the metric. Set `metric` and update the snapshot when the progress you care about is a quest stage or another field. `ignore_actions` drops bindings that are allowed to do nothing, such as a debug toggle.

## Recording clock

The key-track writer records `Section`, `Press`, `Release` and `Wait` steps for key track v1. Press and release targets are `input.<action>`. An empty action is refused. `Wait` advances a virtual clock. The writer does not choose directions or analog angles. While `PlayDetect::set_recording` holds a millisecond offset, findings copy that offset into `track_offset_ms`. Clearing it makes later findings null again. Disarming the detectors does not clear the clock.

## Player driver

`playtest.drive`, `playtest.drive_status`, and `playtest.drive_cancel` move the player along the navmesh by injecting the project's real input bindings through `play.inject_input`. The driver never calls `character.move_to` and never writes `CharacterInput` directly.

### playtest.drive

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "playtest.drive",
  "params": {
    "goal": { "tag": "spawn_b" },
    "actions": { "move": "Move", "jump": "Jump", "interact": "Interact" },
    "timeout_frames": 3600,
    "record": "tracks/to_spawn_b.track.ron",
    "then": "interact"
  }
}
```

`goal` is required and must name exactly one of:

- `{ "entity": 77 }` — an entity id with a `Transform` or `GlobalTransform`.
- `{ "position": [x, y, z] }` — a finite world position.
- `{ "tag": "spawn_b" }` — the nearest entity carrying that gameplay tag.

`actions` is optional. When omitted, the driver inspects `InputConfig` and resolves movement, jump, and interact actions automatically:

- A single `Axis2D` or `Axis3D` movement action bound to `Keys2D`, `GamepadStick(Left)`, or a movement name (excluding `look_actions`, look-only sources, and `Menu`-only actions).
- Or four separate directional `Button` / `Axis1D` actions (matched by name or `KeyW`/`KeyS`/`KeyA`/`KeyD` and arrow bindings), or two signed `Axis1D` axes.
- Optional `jump` (`Space`, `GamepadButton::South`, or jump name) and `interact` (`KeyE`/`KeyF` or interact/use name).

When `actions` is passed, `actions.move` may be either an `Axis2D`/`Axis3D` action name string or an object `{ "forward", "back", "left", "right", "jump"?, "interact"? }`; flat keys (`forward`, `back`, `left`, `right`, `jump`, `interact`) are accepted too.

Pathing uses `regia_nav` (`NavMesh` with `NavObstacles`, or `NavTileCache`). Without a navmesh, `playtest.drive` refuses with `drive_no_navmesh` instead of walking a straight line. Steering projects the corridor direction into the active `CameraRig` yaw basis and quantizes to the eight compass directions.

Progress rules on the fixed step:

- More than 1 m off the path for 30 frames triggers a re-plan.
- Less than 0.15 m horizontal progress for 30 frames triggers one jump (when a jump action is mapped), then re-plans if still blocked for another 30 frames.
- Three failed re-plans fail with `drive_stuck`; reaching `timeout_frames` (default 3600, max 1000000) fails with `drive_timeout`. Both errors release all held actions, include `last_position` and counters in `data`, and emit/include a `soft_lock` finding when detectors are armed.

On arrival, held movement releases. When `then` is set (for example `"interact"`), the driver waits until horizontal speed settles (up to 20 fixed steps), then injects one press and release of that action.

With `record` (a project-relative or temp-dir `.track.ron` path), the driver writes key track v1 (`Section`, `Press`, `Release`, `Wait`) atomically and keeps `PlayDetect::set_recording` synced so findings carry `evidence.track_offset_ms`. Single `Axis2D` movement actions record digital compass targets `input.<action>.forward`, `input.<action>.back`, `input.<action>.left`, and `input.<action>.right`; four-action configs record `input.<action>` directly.

Result: `{ arrived, cancelled, frames, distance_m, replans, jumps, track }`.

### playtest.drive_status

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "playtest.drive_status",
  "params": {}
}
```

Returns `{ active, frames, distance_m, replans, jumps, position, goal, remaining_m, waypoints_left, recording }`.

### playtest.drive_cancel

```json
{
  "jsonrpc": "2.0",
  "id": 5,
  "method": "playtest.drive_cancel",
  "params": {}
}
```

Stops an active drive, releases all held actions, finalizes any open recording, answers the pending `playtest.drive` with `arrived: false, cancelled: true`, and returns `{ cancelled, frames, distance_m }`.

## demo.screenshot_at

On a playing demo (not while recording, and not when no demo is loaded):

```json
{
  "jsonrpc": "2.0",
  "id": 6,
  "method": "demo.screenshot_at",
  "params": { "tick": 120, "width": 1280, "height": 720 }
}
```

The call checks `tick`, `camera`, `width` and `height` before it seeks. `width` and `height`, when present, must be in 1..=4096. They are echoed and not applied: the capture is the primary window framebuffer, which has no requested size. `camera` must be entity bits. It is echoed and does not retarget the view.

The result is `{ path, tick, seek_ms, keyframe_tick, steps_to_replay, camera, width, height }`. `seek_ms` is `tick * 1000 / tick_rate_hz`, or 0 when the rate is 0. The PNG has a `tEXt` chunk, keyword `tick`, whose text is the decimal tick. The file is under the system temp directory, named `regia-evidence-<tick>-<n>-<pid>.png`.

The seek is applied at the end of the frame, the same way `demo.seek` applies. The saved image is the frame after that seek. The call answers when the framebuffer is copied, not in the request itself.

## Errors

| Code | When |
|---|---|
| `detect_unknown_kind` | `enable` names something other than the four detectors. Nothing is armed or disarmed. |
| `drive_no_navmesh` | `playtest.drive` found no `NavMesh` or `NavTileCache` with walkable polygons. |
| `drive_busy` | Another `playtest.drive` session is already running. |
| `drive_timeout` | `playtest.drive` reached `timeout_frames` before arriving. `data` carries `last_position` and, when detectors are armed, a `soft_lock` finding. |
| `drive_stuck` | `playtest.drive` failed three re-plans (unreachable or obstructed route). `data` carries `last_position` and, when detectors are armed, a `soft_lock` finding. |
| `F0003` | No player entity or matching goal entity/tag was found. |
| `F0013` | `playtest.drive` needs `InputPlugin` / `InputInjection`. |
| `demo_not_installed` | The world has no demo driver. |
| `demo_no_demo` | No demo is loaded. |
| `demo_busy` | A recording is in progress. |
| `demo_tick_out_of_range` | `tick` is past the end of the recording. |
| `demo_no_keyframe` | No snapshot keyframe sits at or before `tick`. |
| `F0011` | The tick is in range and this app has no renderer. The seek is not queued. |

A wrong JSON type names the parameter (`data.param`) and the expected type (`data.expected`).
