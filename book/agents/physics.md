# Physics: raycasts, overlaps and closest points

Query the live physics world — find what a ray hits, who is inside a volume, what is
nearest to a point. Read-only, no gameplay driven. These need
`regia_physics::PhysicsPlugin`; `agent.hello` lists the `physics` capability when it is
installed. Without it the calls return `NOT_FOUND` with a hint.

## Raycast

`physics.raycast` casts a ray in meters, world space. `direction` need not be normalized.

```json
{ "origin": [0, 5, 0], "direction": [0, -1, 0] }
→ { "hit": { "entity": 4294967296, "point": [0, 0, 0],
             "normal": [0, 1, 0], "distance": 5.0, "used_complex": false }, "count": 1 }
```

- `max_distance` (default 100) caps the cast; `exclude_sensors` (default `true`) skips
  trigger volumes — set it to `false` to include them.
- `all: true` returns every hit sorted by distance: `{ "hits": [...], "count": N }`.
- `geometry` is `"simple"` (default) or `"complex"`: complex tests a collider's `query_shape`
  where it has one, and each hit's `used_complex` says whether it did
  ([phys-queries](phys-queries.md#simple-and-complex-query-geometry)). Query-only colliders
  (`Collider.role` `QueryOnly`) are found like any other.
- `hit` is `null` on a miss — a good `play.expect`-free way to assert "nothing above X".

## Overlap

`physics.overlap` lists every entity whose collider intersects a query shape:

```json
{ "shape": { "kind": "sphere", "radius": 1.0 }, "position": [0, 0.5, 0] }
{ "shape": { "kind": "box", "half_extents": [0.5, 0.5, 0.5] }, "position": [0, 0.25, 0] }
{ "shape": { "kind": "capsule", "half_height": 0.9, "radius": 0.3 }, "position": [0, 1.2, 0] }
→ { "entities": [4294967296, 8589934592], "count": 2, "used_complex": [] }
```

Shape dimensions are required: `radius` for spheres, `radius` and `half_height` for capsules,
and `half_extents` for boxes. Each dimension must remain positive and finite in `f32`; missing
or zero dimensions return `invalid_params`.

Sensors are included by default (`exclude_sensors: false`); use it to check trigger
occupancy: who is standing in the volume. `geometry` works as for raycasts; `used_complex`
lists the entities whose `query_shape` was tested.

## Closest point

`physics.closest_point` projects a point onto the nearest collider surface:

```json
{ "point": [0, 2, 0] }
→ { "hit": { "entity": 4294967296, "point": [0, 0, 0], "is_inside": false,
             "normal": [0, 1, 0], "distance": 2.0, "used_complex": false } }
```

`max_distance` bounds the search (default unlimited); `hit` is `null` when nothing is
within it. `geometry` works as for raycasts. `is_inside: true` means the query point was inside the shape (or on its boundary).
`normal` is the outward unit normal of the nearest surface and `distance` the signed distance to it:
positive outside, negative inside (the penetration depth), so the nearest surface point is always
`point - normal * distance` with the query point (ADR-7233). Inside a shape, `point` is the query point
itself.

## Teleport

`physics.teleport` moves a rigid body to a pose on the next fixed step without simulating the way
there (ADR-7233): the jump makes no contact and starts no CCD sweep, a kinematic body gets no
velocity from it, and interpolation does not blend across it.

```json
{ "entity": 4294967296, "position": [0, 1, 0], "rotation": [0, 0, 0, 1], "velocity": "clear" }
→ { "entity": 4294967296, "position": [0, 1, 0], "rotation": [0, 0, 0, 1], "velocity": "clear" }
```

`position` is the entity's `Transform` translation (parent-relative when it has a parent);
`rotation` defaults to the current one. `velocity` is `keep` (default: the body carries on at the
velocity it had) or `clear` (it arrives at rest). An entity that does not exist or has no
`RigidBody` answers `F0003`; a bad `velocity` name or a zero or non-finite quaternion answers
`F0002`. Verify with `play.step` then `scene.get_entity` (the `Transform` is the target) or
`physics.stats`. Game code uses `regia_physics::teleport(world, entity, pose, TeleportVelocity::Keep)`,
`commands.entity(e).teleport(pose, TeleportVelocity::Clear)` (`TeleportCommands`) or
`ScriptCtx::teleport`; scripts also receive `ScriptEvent::ContactForce { entity, other, total_force }` on
both participants when a pair's contact force crosses a collider's `contact_force_threshold`.

## Working with the results

- Entity ids interop with everything: `scene.get_entity` for components, `play.expect`
  conditions, `scene.set_property` for edits.
- Positions are the **live stepped** collider poses (the same world the character
  controller moves against), not the interpolated render transforms.
- These three calls do not set `QueryFilter::from_layer`. With `PhysicsLayers` installed,
  a collider is hidden from them only when its collision-filter bits are empty (its layer
  collides with nothing, or its index is past the layer table). The query matrix is not
  consulted: a layer that nothing may query, but that still collides with something, stays
  visible. A query that passes `from_layer` is what applies the matrix (specs/15 § 3).
- To test dynamics (settling, stacking), pause and step first: `play.pause` then
  `play.step { "frames": 120 }`, then raycast to check where things landed.

## Textbook accuracy checks

`crates/regia_physics/tests/textbook.rs` compares the solvers with closed-form mechanics. Use the same
numbers when you judge a scene of your own; a larger error usually means a setting, not a rounding.

| Check | Expected | Tolerance |
|---|---|---|
| Solid sphere rolling down a ramp of 5 to 30 degrees for 2 s, friction 0.8, 60 and 120 Hz | `v^2 = v0^2 + 10/7 g h` | 1 % on speed, slip under 1 % of speed |
| The same sphere without friction | `v^2 = v0^2 + 2 g h` | 0.5 % on speed |
| 2 m cloth strip hung over a 1.6 m span | Sag of a catenary, 0.531 m | 4 % at 4 substeps, 1.5 % at 8 and 16; 8 against 16 within 1 % |
| Soft body set down on a floor, 8 against 16 substeps | Same height and width | 1.5 %; volume models keep their volume within 0.1 % |
| Cloth and soft bodies, 600 steps with no input, 4 to 16 substeps | Kinetic plus gravitational energy never above its start | None on the total; 0.5 % of weight times 1 m between successive 60-step peaks |

- A sphere rolls because of contact friction alone. A `Collider` has no rolling-resistance setting, so set
  `angular_damping` on the `RigidBody` when a ball should slow down on level ground.
- Early in a descent the ball lags the formula (2.4 % after half a second on a 5 degree ramp): measure after it has
  dropped at least 0.1 m.
- Sand has its own checks: see [terrain sand](terrain-sand.md).

## Prediction with rewind

The rapier-backed world cannot be rewound. Client-side prediction with rewind runs on a Physics v2
world through the `PhysicsPrediction` resource: see
[Physics prediction with rewind](physics-prediction.md) (`physics.prediction_stats`,
`physics.prediction_inject`).

## World stats and determinism

`physics.stats` reports what the physics world is doing (no parameters):

```json
{}
→ { "bodies": 22, "dynamic": 21, "kinematic": 0, "fixed": 1,
    "awake": 0, "sleeping": 21, "bodies_awake": 0, "bodies_asleep": 21,
    "ccd_bodies": 0,
    "colliders": 22, "sensors": 0, "query_only_shapes": 0,
    "complex_query_shapes": 0, "joints": 0, "contact_pairs": 35,
    "articulations": 0, "articulation_links": 0, "articulation_rows": 0,
    "steps": 1200, "last_step_ms": 0.08,
    "step_times_ms": { "sync": 0.002, "broadphase": 0.01, "narrowphase": 0.03,
      "solver": 0.02, "finalize": 0.01, "events": 0.001, "write_back": 0.004 },
    "non_finite_inputs": 0, "events_last_frame": 2,
    "queries_last_frame": 600, "query_batches_last_frame": 1, "query_ms_last_frame": 0.21,
    "solver_iterations": 4, "ccd_substeps": 1,
    "digest": "9c1e0b7d44a2f310",
    "steps_last_frame": 1, "step_lengths_ms_last_frame": [16.666667],
    "dropped_time_ms_total": 0.0,
    "capture_attached": false, "capture_channels": [] }
```

- `query_only_shapes` counts colliders with `role` `QueryOnly`; `complex_query_shapes` counts
  colliders whose `query_shape` is in use (one out of bounds is skipped and not counted).
  `colliders` counts each collider once, without its query shape.
- `articulations` counts the trees of links that the core solves in joint coordinates,
  `articulation_links` their links and `articulation_rows` their generalized rows (one per joint
  degree of freedom: a hinge or slider adds one, a ball joint three, a free root six). Every
  link is also a dynamic body, so it is counted in `bodies` and `dynamic` and it sleeps and wakes
  with the rest of its tree. The legacy `rapier` backend reports zero for all three. More in
  [Articulation links in the world](phys-core.md#articulation-links-in-the-world).
- `awake` / `sleeping` count dynamic bodies only. A settled pile should be all
  `sleeping`: asleep bodies cost no solver time. A pile that never sleeps is
  jittering. Check stacking with `play.step`, then `physics.stats`.
- `non_finite_inputs` counts non-finite poses, body fields, velocities, forces and
  impulses dropped at the rapier seam (ADR-1507): rapier never sees them, so one NaN
  `Transform` cannot poison a whole pile. Zero in a healthy app; a growing count means
  a script, a deserialized scene or a networked value is writing NaN or infinity. Find
  the writer, fix it at the source — the guard keeps the world alive, it does not make
  the value meaningful.
- `last_step_ms` is the wall time of the last backend step alone. The component sync before it
  and the write-back after it are not included; the frame profile has those. Use it to compare
  scene sizes, not as a budget check.
- `step_times_ms` splits that step: `sync` (changes handed to the core), `broadphase` (pair
  search, contact creation and removal), `narrowphase` (contact updates), `solver`, `finalize`
  (final poses, continuous collision, sleeping) and `events`. `write_back` is the copy of poses
  and velocities to the components after the step, on top of `last_step_ms`. The legacy
  `rapier` backend fills only `write_back`. How to act on the split:
  [Step execution](#step-execution-mode-and-workers).
- `digest` is a 64-bit hash of every body's pose, velocities and sleep flag, bit-exact,
  in 16 hex digits. Two runs of the same build with the same inputs have the same digest
  at the same `steps`. To check that a scene replays deterministically, reset or reload
  it, step the same number of frames, and compare digests. A mismatch means something
  fed different inputs, for example wall-clock time or unordered iteration in gameplay
  code.
- `events_last_frame` counts the physics messages (every kind) the fixed steps of the last
  completed frame delivered. A frame that ran no fixed step reports 0.
- `queries_last_frame` counts the scene queries (ray casts, shape casts, overlaps and the rest) of
  the last completed frame. Each query of a batch counts, and `query_batches_last_frame` counts the
  batch calls. `query_ms_last_frame` is the time callers spent in them. Many queries with few batches
  is the sign to switch to batch calls: see [Queries for many units](many-unit-queries.md).
- `solver_iterations` and `ccd_substeps` echo `PhysicsSettings`. Raise
  `solver_iterations` (default 4) for tall stacks, long chains and large mass ratios.
  Raise `ccd_substeps` (default 1) so a fast CCD body keeps the rest of its motion after
  an impact. Both are set by the game in `PhysicsSettings`; the protocol only reads them.
  A CCD body is swept against static geometry and against bodies without `ccd` where they
  end the step, not against another CCD body: two fast projectiles fired at each other can
  pass through (ADR-1387).
- `capture_attached` says whether a physics recorder has a step observer attached
  through `regia_physics::capture::PhysicsCapture`, and `capture_channels` names the
  channels it captures (`bodies`, `shapes`, `contacts`, `joints`, `user` on the rapier
  backend). Both are `false` / `[]` when nothing records. The hook, its channels and
  `physics.capture_probe` are on [Physics capture](physics-capture.md).

Without `PhysicsPlugin` the call returns `NOT_FOUND` with a hint, like the queries.

`bodies_awake` and `bodies_asleep` are the same counts as `awake` and `sleeping`, under
the names the sleep events use (ADR-14785). Prefer them in new tools.

## Sleep and wake

A dynamic body that rests long enough falls asleep: it costs no solver time until
something wakes it. Game code reads the transitions as `regia_physics::BodySlept` and
`BodyWoke` messages, each with the `entity` and the fixed `step` it happened on. A body
that is already awake sends no `BodyWoke` when it is pushed again; a body sends one
`BodySlept` when it falls asleep, not one per step while it sleeps.

`physics.sleep_events` returns the transitions after a step (oldest first):

```json
{ "since_step": 0 }
→ { "events": [ { "entity": 4294967300, "step": 212, "kind": "sleep" },
                { "entity": 4294967300, "step": 480, "kind": "wake" } ],
    "steps": 600, "dropped": 0 }
```

- `since_step` (integer, optional, default 0): only events with a step greater than this.
  Pass the last call's `steps` to read only what is new.
- `events[].kind` is `"sleep"` or `"wake"`; `entity` is the entity's bits.
- The log keeps the last 4096 transitions. `dropped` counts older ones that were thrown
  away; a non-zero `dropped` means poll more often, not that physics went wrong.
- A settled pile should show one `sleep` per body and then nothing. A body that sleeps
  and wakes over and over is being nudged every few steps: look for a script writing its
  `Transform` or a force that never ends.

## Start asleep

`RigidBody { start_asleep: true, .. }` creates a dynamic body already asleep, with zero
velocity and no `BodySlept` message. Use it for big piles placed at rest (rubble, crates
in a warehouse) so the first frames do not spend solver time settling them. The body
wakes on the first hit, joint pull, impulse or force, or `Transform` write, and then
sends `BodyWoke`. The flag is ignored on fixed and kinematic bodies and on bodies with
`can_sleep: false`: those start awake as usual.

## Mass source and scale

`physics.body_mass` reports where a body's mass comes from and the values the solver uses:

```json
{ "entity": 4294967300 }
→ { "entity": 4294967300, "source": "derived", "rescale": false,
    "mass": 8.0, "center_of_mass": [0.0, 0.0, 0.0],
    "inertia": [1.333, 1.333, 1.333], "scale": [1.0, 1.0, 1.0] }
```

- `entity` (integer, required): the entity's bits.
- `source` is `"derived"` (from the colliders' shapes and density, recomputed when they
  change) or `"override"` (a `Mass::Explicit` set by the game, kept as given).
- `rescale` says whether an override is scaled with the body's scale. It is `false`
  today: collider scale from the `Transform` is not applied in the facade yet.
- `mass` in kilograms, `center_of_mass` in the body's local frame (meters), `inertia`
  the principal moments (kg·m²). `scale` echoes the `Transform`.
- An entity without a rigid body returns `NOT_FOUND`.

A mass that looks wrong is usually a density left at the default on a large collider
(`source: "derived"`) or an override written for a different size (`source: "override"`).

## Stepping: step ceilings and one-shot input

A frame's simulation time becomes zero or more fixed steps before `Update` runs (ADR-14717).
`physics.settings` reads and sets how:

- `step_policy: "fixed"` (the default) runs whole steps of `1 / FixedTime::hz` and banks the
  remainder for the next frame. Every peer cuts time the same way, so this is the only policy
  lockstep builds accept.
- `step_policy: { "even_split": { "max_step_ms": 20 } }` splits each frame into the fewest even
  steps no longer than `max_step_ms` and banks nothing: a 50 ms frame runs three steps of
  16.67 ms. Step lengths then follow the frame rate, so use it for Fast-mode physics and
  presentation only. The steps end on the frame's clock, so rendered transforms show the last
  stepped pose (`FixedTime::overstep_fraction()` is 1, ADR-14793). A lockstep build
  (`physics-cross-platform-determinism`) answers `UNSUPPORTED` (`F0011`, reason
  `lockstep_requires_fixed`).
- `max_substeps` (0 to 64) is the most steps one frame runs. Time past the ceiling is dropped,
  not carried: the world runs slow for that frame instead of spiraling.

`physics.stats` reports the last frame's schedule: `steps_last_frame`,
`step_lengths_ms_last_frame` (one entry per step; they sum to the frame's simulated time) and
`dropped_time_ms_total` (time the ceiling dropped since start-up). A frame that ran several
hidden steps reads to gameplay as one step:

- `ExternalImpulse` and `Teleport` apply once, before the frame's first step, and are removed
  only by a frame that stepped. A frame with zero steps keeps them for the next one.
- `ExternalForce` acts on every step of the frame, so its effect scales with the frame's time.

To see a slow frame split, set the policy, run one long frame and read the stats:

```json
physics.settings { "step_policy": { "even_split": { "max_step_ms": 20 } }, "max_substeps": 4 }
play.set_time_scale { "scale": 3.0 }
play.step { "frames": 1 }
physics.stats
```

With the frame three times longer than a 16.7 ms step, `steps_last_frame` is 3 and the three
`step_lengths_ms_last_frame` are equal. Past the ceiling, `steps_last_frame` stays at
`max_substeps` and `dropped_time_ms_total` grows. `physics.settings {}` reads the settings
without changing them; `{ "step_policy": "fixed" }` goes back to the default.

## Step execution: mode and workers

`physics.settings` also reads and sets how one step executes (ADR-16071). None of these settings
changes a step's result on one binary: `physics.stats` `digest` stays the same.

- `mode`: `"strict"` (the default) steps on one thread and is bit-identical on every target.
  `"fast"` may use worker threads and wider vectors, and is not promised to match across
  targets. A lockstep build (`physics-cross-platform-determinism`) answers `UNSUPPORTED`
  (`F0011`, reason `lockstep_requires_strict`) to `"fast"`.
- `workers` (0 to 64): threads of a fast step, the calling thread included. 0 (the default)
  picks automatically: the compute pool up to a fixed cap on desktop, 1 on phones and tablets.
  Strict always uses 1. `resolved_workers` in the answer is what the step asks for.
- `min_parallel_collisions` and `min_parallel_contacts`: the fewest awake contacts for which
  contact updates use the workers, and the fewest solver contacts for which the solver does. A
  smaller step runs that part inline, because waking workers costs more than it saves.

```json
physics.settings { "mode": "fast", "workers": 4 }
→ { "step_policy": "fixed", "max_substeps": 5, "fixed_hz": 60.0, "lockstep": false,
    "mode": "fast", "workers": 4, "resolved_workers": 4,
    "min_parallel_collisions": 2048, "min_parallel_contacts": 4096 }
```

To speed up a slow step, read `step_times_ms` first. Workers help `narrowphase` and `solver`
only. A large `narrowphase` with few contacts points at detailed static meshes: use simpler
collision shapes. A large `finalize` points at many `ccd` bodies. Many `awake` bodies that should
be at rest point at a pile that never settles. A call with one bad value changes nothing.

## Events: order across steps

A slow frame runs several fixed steps (a 20 fps frame runs three 60 Hz steps). Every physics
message it raises reaches gameplay: a ball that falls through a trigger and onto the floor during
one slow frame raises `TriggerEnter`, `TriggerExit` and `CollisionStarted` in that frame, in the order
the steps produced them. Nothing is merged: a pair that begins, ends and begins again inside one
frame raises three messages.

Each message (`CollisionStarted`, `CollisionEnded`, `TriggerEnter`, `TriggerExit`, `ContactForce`,
`JointBroken`) carries `step`, the fixed step that raised it (`physics.stats` `steps` after that
step), and `seq`, its index among that step's physics messages. Each typed channel is in
`(step, seq)` order. `PhysicsEvent` carries all six kinds in one channel in `(step, seq)` order, for a
reader that needs the order between kinds:

<!-- ignore-reason: needs PhysicsPlugin and a stepped scene; crates/regia_physics/tests/event_step_order.rs runs this reader -->
```rust,ignore
fn on_physics(mut events: MessageReader<PhysicsEvent>) {
    for event in events.read() {
        match event {
            PhysicsEvent::TriggerEnter(e) => info!("step {}: {:?} entered {:?}", e.step, e.other, e.trigger),
            PhysicsEvent::CollisionStarted(e) => info!("step {}: landed", e.step),
            _ => {}
        }
    }
}
```

Delivery: the fixed steps of a frame run back to back before `Update`, and messages swap once per
frame, so an `Update` reader sees every step's messages of the frame. A frame that runs no fixed
step (a 144 Hz display over 60 Hz physics) delivers none; nothing is lost, the messages come with the
frame whose steps raise them.

`physics.events` lists the most recent events (a bounded log of 1024) in the same order:

```json
{ "since_step": 1180 }
→ { "events": [
      { "step": 1181, "seq": 0, "kind": "trigger_enter", "entity_a": 4294967302, "entity_b": 4294967310,
        "point": null, "normal": null, "impulse": null },
      { "step": 1182, "seq": 0, "kind": "trigger_exit", "entity_a": 4294967302, "entity_b": 4294967310,
        "point": null, "normal": null, "impulse": null },
      { "step": 1183, "seq": 0, "kind": "collision_started", "entity_a": 4294967297, "entity_b": 4294967310,
        "point": null, "normal": null, "impulse": null } ],
    "latest_step": 1183, "truncated": false }
```

- `since_step` keeps events of later steps; poll with the previous call's `latest_step`.
  `kinds` keeps the named kinds (`collision_started`, `collision_ended`, `trigger_enter`,
  `trigger_exit`, `contact_force`, `joint_broken`); an unknown name is `INVALID_PARAMS`.
- For triggers `entity_a` is the trigger and `entity_b` the visitor; for `joint_broken` they are the
  joint's entity and the body it connected.
- `impulse` is a `contact_force` event's force times the fixed step (N·s); other kinds report null.
  `point` and `normal` are null where the backend does not report them (the rapier backend's pair
  events).
- `truncated: true` means the log dropped events of steps after `since_step`: poll more often, or
  narrow with `kinds`.

To watch a ball pass through a sensor during a slow frame: `play.pause`, read `steps` from
`physics.stats`, make frames long with `play.set_time_scale { "scale": 3 }` (each frame then carries
three frames of game time), `play.step { "frames": 1 }`, and read `steps` again to see how many fixed
steps the frame ran. `physics.events` with the first `steps` as `since_step` then lists the ball's
`trigger_enter` and `trigger_exit` with increasing `step`, followed by its `collision_started` with
the floor if it landed in the same frame.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
physics.stats
physics.settings { "mode": "fast", "workers": 4 }
physics.settings { "step_policy": { "even_split": { "max_step_ms": 20 } }, "max_substeps": 4 }
physics.events { "since_step": 0, "kinds": ["trigger_enter", "trigger_exit"] }
physics.sleep_events { "since_step": 0 }
physics.body_mass { "entity": 4294967300 }
```
