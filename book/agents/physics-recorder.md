# Physics recorder: capture steps, seek and inspect

The physics recorder keeps a copy of the physics world after every fixed step while it records, so an
agent (or the editor) can go back to any recorded step and look at bodies, contacts, joints and scene
queries as they were. Decision: ADR-15296.

It needs `regia_physics::PhysicsRecorderPlugin` added next to `PhysicsPlugin`. Without it every method
answers `F0003` with the code `record_no_plugin` and a hint naming the plugin. While the recorder is idle it
costs nothing: its capture system does not run and pushed scene queries and user draws are dropped without
allocating.

## Recording

```json
physics.record_start { "channels": ["bodies", "contacts", "queries"], "source": "local", "cap_bytes": 268435456 }
→ { "state": "recording", "stop_reason": null, "capture_id": 1, "channels": ["bodies", "contacts", "queries"],
    "frames": 0, "segments": 0, "bytes": 0, "cap_bytes": 268435456, "first_step": null, "last_step": null,
    "captured_steps": 0, "dropped_records": 0 }
physics.record_stop {}
→ { "state": "stopped", "stop_reason": "user", "capture_id": 1, "channels": ["bodies", "contacts", "queries"],
    "frames": 60, "segments": 1, "bytes": 48120, "cap_bytes": 268435456, "first_step": 1, "last_step": 60,
    "captured_steps": 60, "dropped_records": 0 }
physics.recorder_status {}
→ { "state": "stopped", "stop_reason": "user", "capture_id": 1, "channels": ["bodies", "contacts", "queries"],
    "frames": 60, "segments": 1, "bytes": 48120, "cap_bytes": 268435456, "first_step": 1, "last_step": 60,
    "captured_steps": 60, "dropped_records": 0,
    "segment_list": [{ "index": 0, "frames": 60, "first_step": 1, "last_step": 60 }] }
```

- Channels: `bodies` (pose, velocities, sleep state, mass of every body), `shapes` (collider shape and local
  offset, written when a collider appears or changes), `contacts` (contact points with normal, signed
  separation `distance` — negative or zero when touching, positive when predicted — and impulse), `joints`
  (kind, world anchors, anchor error, last-substep impulses in world space on the default phys_v2 backend
  or the first body's joint frame on the rapier fallback, broken flag), `queries`
  (scene queries), `characters` (character moves), `broadphase`
  (collider bounds) and `user` (lines, arrows, spheres, boxes and text labels drawn into the
  capture with a tag). The default is `bodies`, `shapes`, `contacts` and `user`.
- `cap_bytes` limits the capture's estimated memory (default 2 GiB, at least 1024). When the next step would go
  past it, recording stops with `stop_reason: "cap_reached"` and every step recorded so far stays readable.
- Calling `physics.record_start` again replaces the capture. The editor's Record control does not: it
  keeps the open capture, so a play restart during that capture opens a new segment.
- `physics.record_stop` stops and keeps the capture. `physics.recorder_status` reports the same fields plus
  `segment_list`.
- A segment is one unbroken run of steps. When play restarts while recording (the step counter goes back),
  the capture opens a new segment instead of mixing the two runs; seek methods take `segment` (default: the
  last one).

Scene queries made through `PhysicsQuery` are recorded with the tag `scene_query` when the `queries`
channel is on. Character moves made through the framework controller are recorded when the `characters`
channel is on. Game code can push the same kinds of records, and tagged user draws, through
`PhysicsRecorder::record_query_with`, `record_character_with` and the `draw_*` helpers. Those closures
run only while the matching channel records.

## Capture files

```json
physics.capture_save { "path": "capture.physrec" }
→ { "state": "stopped", "stop_reason": "user", "capture_id": 1, "channels": ["bodies", "shapes", "contacts", "user"],
    "frames": 60, "segments": 1, "bytes": 48120, "cap_bytes": 2147483648, "first_step": 1, "last_step": 60,
    "captured_steps": 60, "dropped_records": 0 }
physics.capture_open { "path": "capture.physrec" }
→ { "state": "stopped", "stop_reason": "user", "capture_id": 1, "channels": ["bodies", "shapes", "contacts", "user"],
    "frames": 60, "segments": 1, "bytes": 48120, "cap_bytes": 2147483648, "first_step": 1, "last_step": 60,
    "captured_steps": 60, "dropped_records": 0 }
```

`physics.capture_save { path }` writes the current capture to `path` as a `.physrec` file (version 1,
magic `RGPR`). A capture with no frames is `capture_empty`. An empty `path` is `capture_bad_path`.
A write that fails is `capture_save_io`.

Both paths are relative to the project, or absolute under the project, the temp directory or an
`output_roots` entry; any other place is `path_outside_project` ([Request paths](safety.md#request-paths)).

`physics.capture_open { path }` replaces the capture with that file and leaves the recorder stopped.
The file needs no project: another machine opens it the same way. A missing file, or one that is not a
regular file, is `capture_open_io`.
A file that ends early is `physrec_truncated`, a wrong header is `physrec_bad_magic`, another version is
`physrec_bad_version`, and a file whose records do not fit or exceeds the 256 MiB file limit is `physrec_corrupt`.

The editor panel's Open and Save controls call these two methods. Typing the path is view state.

## The editor panel

The Physics Recorder panel records during play and scrubs the capture. It has three modes:

- **Live** follows the latest step of the latest segment.
- **Scrub** stays on the step you pick.
- **Playback** walks recorded steps forward, at most eight steps per panel frame.

While the pointer is over the panel, Left and Right move one step and cross segment boundaries, Home
and End jump to the ends of the current segment, and Space toggles playback. The panel draws the
current step in its own viewport (bodies, contacts, joints, queries and user draws; broadphase bounds
are not drawn). The outliner lists the bodies on that step. A body that is not on the step is not
listed. The inspector shows the selected body's pose (and its pose in the compare capture when present). Colors and sizes come from the
theme, and the recording state uses the theme error color. Every control has an accessible name.
Scrub position, draw toggles and the path are view state: they are not commands on the undo stack.
A second file, opened with Compare, stays beside the scrubbed capture. Bodies from that file are
drawn on the same step, and the inspector shows that pose when the selected entity is in both.

## Seeking

```json
physics.capture_seek { "step": 1, "segment": 0, "max_bodies": 64, "user_tag": "ai." }
→ { "capture_id": 1, "segment": 0, "step": 1, "dt": 0.016666668, "wall_secs": 0.0,
    "counts": { "bodies": 2, "shapes": 2, "contacts": 0, "joints": 0, "queries": 1, "characters": 0,
                "broadphase": 0, "user": 0 },
    "bodies": [], "bodies_truncated": false, "user": [] }
physics.capture_query { "step": 1, "segment": 0, "entity": 7 }
→ { "segment": 0, "step": 1, "entity": 7, "body": null, "shape": null, "contacts": [] }
physics.capture_list_queries { "step": 1, "segment": 0, "kind": "ray", "tag": "scene_query", "hit": true }
→ { "total": 1, "truncated": false, "queries": [] }
```

`physics.capture_seek { step, segment?, max_bodies?, user_tag? }` returns one step: `dt`, `wall_secs`, the
record count per channel, the first `max_bodies` bodies (sorted by entity, default 64) and the user draws whose
tag starts with `user_tag`. The recorded pose of a body is the pose the simulation produced at that step, bit
for bit.

`physics.capture_query { step, entity | joint | query_tag }` inspects one target:

- `entity`: its body record, the latest shape record at or before the step, and its contacts at the step.
- `joint`: the joint record (needs the `joints` channel).
- `query_tag`: every recorded scene query with that exact tag, with its hits.

`physics.capture_list_queries { step?, segment?, kind?, tag?, hit?, hit_entity? }` filters the recorded scene
queries at one step or across the capture; `kind` is `ray`, `shape_cast`, `overlap` or `point`; `hit: false`
lists the misses. At most 4096 are listed; `total` counts all matches.

## Finding a tunneling body

A fast, thin body that passes through a wall without colliding shows up as a body whose position jumps from
one side of the wall to the other between two steps while no contact between the two is recorded:

1. `physics.record_start { "channels": ["bodies", "contacts"] }`, then step the game past the moment.
2. `physics.recorder_status` for the step range, then `physics.capture_seek` at a few steps to find the two steps
   where the body's position crosses the wall.
3. `physics.capture_query { step, entity }` at both steps: `contacts` has no touching contact (`distance <= 0.0`). Turn on `ccd` for that body's
   `RigidBody` and record again: a touching contact with the wall now appears.

## Errors

The stable code is in brackets at the start of the message.

| Code | JSON-RPC | Meaning |
|---|---|---|
| `record_no_plugin` | `F0003` | The app has no `PhysicsRecorderPlugin`. |
| `record_unknown_channel` | `F0002` | A channel name is not one of the eight. |
| `record_bad_channels` | `F0002` | `channels` holds something other than strings. |
| `record_bad_cap` | `F0002` | `cap_bytes` is below 1024. |
| `record_not_running` | `F0002` | `physics.record_stop` while nothing records. |
| `capture_empty` | `F0003` | No capture, or one with no recorded steps. |
| `capture_step_out_of_range` | `F0002` | The step was not recorded in that segment; the message gives the range. |
| `capture_bad_segment` | `F0002` | The segment index does not exist. |
| `capture_bad_target` | `F0002` / `F0003` | Not exactly one of `entity`, `joint`, `query_tag`; a bad entity id; or the target has no record at the step. |
| `capture_bad_query_kind` | `F0002` | `kind` is not `ray`, `shape_cast`, `overlap` or `point`. |
| `capture_bad_path` | `F0002` | `path` is missing or empty. |
| `capture_open_io` | `F0002` | The capture file could not be read. |
| `capture_save_io` | `F0002` | The capture file could not be written. |
| `physrec_truncated` | `F0002` | The file ended before a complete header or record. |
| `physrec_bad_magic` | `F0002` | The file does not start with the capture magic. |
| `physrec_bad_version` | `F0002` | The file's version is not 1. |
| `physrec_corrupt` | `F0002` | A count, string or record does not fit the file. |
