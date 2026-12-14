# Physics capture

The capture hook is how a physics recorder sees the simulation. After every fixed step, and after
every solver sub-step when asked, it calls one observer with the step number, the fixed `dt`, the
step's index within the frame and read-only views of the channels the observer enabled. It is the
engine half of a recorder: it stores nothing itself and writes no file.

`physics.capture_probe` (MCP `physics_capture_probe`) runs the hook over a fixed Strict scene and
reports what the observer saw. `physics.stats` reports whether the app's physics world has an
observer attached (`capture_attached`) and which channels it captures (`capture_channels`).

## Contract

- **One observer per world.** `regia_phys_core::World::set_observer(Some(observer))` attaches a
  `StepObserver`; `None` detaches it. In an app, insert `regia_physics::capture::PhysicsCapture`
  (added by `PhysicsPlugin` with the `capture` feature) and call `attach` / `detach`; the change
  applies at the next fixed step.
- **After each fixed step** the observer's `on_step` gets a `StepInfo { step, dt, frame_step,
  solver_substep: None }`. `step` is the world's step count after the step (the first is `1`);
  `frame_step` counts from `0` within the frame.
- **After each solver sub-step**, when the observer's `solver_substeps()` is `true`, `on_step` gets
  `solver_substep: Some(i)` (`i` from `0`) with the step's number and `dt`. Sub-step calls come
  before the step call and carry bodies only. Rapier exposes no sub-step boundary, so the rapier
  backend makes no sub-step calls.
- **Channels are read on attach and after every call**, so an observer may narrow or widen them
  between steps. A disabled channel's view is `None`; an enabled channel the backend does not
  fill is empty, and `StepView::supported()` says which channels the backend fills.
- **Queries and character moves** report through `on_query` and `on_character_move` as they run,
  only while QUERIES or CHARACTERS is on.
- **User draws** (`regia_physics::capture::draw_sphere`, `draw_box`, `draw_line`, `draw_arrow`,
  `draw_text`, or `World::capture_user_draw`) queue for the next step's view and are dropped
  while USER is off.

## Channels

| Channel | Records | phys_core | rapier |
| --- | --- | --- | --- |
| `bodies` | Pose, velocities, mass, type, awake flag per body, in body id order. | yes | yes |
| `shapes` | Shape kind, world bounds, material and filter per body, keyed by the step it last changed; `changed_since(step)` gives the new ones. | yes | yes |
| `contacts` | Touching manifolds with up to four points: position, normal, depth, impulse. | yes | yes |
| `queries` | Ray, shape cast and overlap queries: inputs, filter and hits. | yes | no |
| `joints` | Joint kind, bodies, anchor error, impulse and broken flag. | yes | yes (never broken) |
| `characters` | Swept mover moves: start, velocity, target, end, hit, grounded, passes. | yes | no |
| `broadphase` | Proxy bounds per shape. | yes | no |
| `user` | Gameplay debug draws: sphere, box, line, arrow, text, with a tag, color and entity. | yes | yes |

The default set is `bodies`, `shapes`, `contacts` and `user`.

## Cost and determinism

- **Off is free.** With no observer attached a step pays one branch and allocates nothing. With
  the `capture` feature off (an app without the agent protocol) the hook is compiled out of
  `regia_physics`.
- **Capture never changes the simulation.** The observer gets read-only views; it is not part of
  `Snapshot`, `StateHash` or the rapier `state_digest`. A Strict world's hash after 600 steps is
  the same with an all-channels, sub-step observer and without one. Cloning a world drops the
  observer.

## `physics.capture_probe`

Runs the probe scene: a ground, a 16-body pile of spheres and boxes, and a distance joint between
the first two pile bodies. Each step it also casts one ray through the pile, moves one swept
capsule over a floor slab and queues one user draw. The scene runs a second time without an
observer to compare state hashes. It needs no scene and changes nothing in the app.

| Param | Type | Default | Meaning |
| --- | --- | --- | --- |
| `steps` | integer | `60` | Steps to run, `1..=600`. |
| `channels` | array of strings | the default set | Channel names from the table above. |
| `solver_substeps` | boolean | `false` | Also observe every solver sub-step (four per step). |

The result has `steps`, `steps_seen`, `solver_substeps_seen`, `channels`, `supported` (the
channels the backend fills), `records` and `bytes` (per enabled channel: records handed out and
their in-memory size), `total_bytes`, `state_hash` (16 hex digits) and `hash_matches_uncaptured`.
`records` and `bytes` count the step calls only: sub-step calls are counted in
`solver_substeps_seen` and add no records, so `records.bodies` is steps x bodies with or without
`solver_substeps`. Shapes count only the records new or changed at each step, so a static scene
reports each shape once. User draws queued after step `n` arrive with step `n + 1`.

Sixty steps with bodies and contacts:

```json
physics.capture_probe { "steps": 60, "channels": ["bodies", "contacts"] }
→ { "steps": 60, "steps_seen": 60, "solver_substeps_seen": 0,
    "channels": ["bodies", "contacts"],
    "supported": ["bodies", "shapes", "contacts", "queries", "joints", "characters", "broadphase", "user"],
    "records": { "bodies": 1020, "contacts": 665 },
    "bytes": { "bodies": 73440, "contacts": 74480 },
    "total_bytes": 147920,
    "state_hash": "386135f2db30123f",
    "hash_matches_uncaptured": true }
```

Every step reports all 17 bodies (ground and pile). With `"steps": 10` and
`"solver_substeps": true`, `solver_substeps_seen` is 40 (four sub-steps per step) and
`records.bodies` stays 170. `hash_matches_uncaptured: false` would mean
capture changed the simulation; report it as an engine bug.

Errors: `capture_probe_bad_input` (JSON-RPC invalid parameters) for an unknown parameter, `steps`
outside `1..=600` or an unknown channel name.

## Rust API

`regia_phys_core::capture` holds `CaptureChannels`, `StepInfo`, `StepObserver`, `StepView`, the
record types and `StepSource` (the backend side). `regia_physics::capture` re-exports them with
`PhysicsCapture`, `RAPIER_SUPPORTED` and the `draw_*` helpers, behind the `capture` feature.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide. The values are
illustrative: the tables above say what each param takes.

```json
physics.capture_probe { "steps": 60, "channels": ["bodies", "contacts"] }
physics.capture_probe { "steps": 10, "channels": ["bodies", "queries", "characters"], "solver_substeps": true }
```
