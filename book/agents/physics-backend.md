# Physics backend

`regia_physics` steps its world through one of two backends, chosen when the crate is compiled
(ADR-14796, ADR-15623). The default build uses the engine's own solver (`phys_v2`, backed by
`regia_phys_core`). Building `regia_physics` with `--no-default-features --features rapier` selects
the legacy rapier3d pipeline for one release as a migration fallback. The facade API, the ECS
components and the agent methods are the same on both builds.

Query `physics.backend` in the running build to check which solver is active. The
`phys_v2` backend uses snapshot version 5. A snapshot taken while bodies are in
contact includes their support impulses, so a restore can continue a loaded stack.
Older physics recordings need to be captured again.

## Selecting a backend

`phys_v2` is enabled by default on `regia_physics`:

```text
cargo run -p <game>
```

To fall back to the legacy rapier3d pipeline for one release:

```text
cargo test -p regia_physics --no-default-features --features rapier
cargo run -p <game> --features regia_physics/rapier
```

Enabling `rapier` takes precedence over `phys_v2`, so games depending on umbrella crates (which
leave `regia_physics` default features on) can still select the legacy rapier3d pipeline with a
single feature flag.

The rapier crate is still linked on a `phys_v2` build. It keeps the body, collider and joint sets and
answers scene queries (ray casts, shape casts, overlaps). Only stepping moves to the new solver.
A `phys_v2` build that does not link that crate is not supported in alpha. The `rapier` cargo
feature is a separate switch: it selects rapier's stepping pipeline and does not remove the crate.

For a dynamic body with CCD enabled, the facade sweeps its full linear displacement.
Ordinary dynamic bodies use the core world's velocity limit. Physics recordings replay
with the same stepping policy as the original facade.

## Reading the backend

`physics.backend` takes no params and writes nothing. It returns:

| Key | Meaning |
|---|---|
| `present` | `true` when the world has a `PhysicsWorld` resource. When it is `false` the other keys describe the compiled default. |
| `name` | `"rapier"` or `"phys_v2"`. |
| `mode` | The determinism mode: `"Strict"` or `"Fast"` on `phys_v2` (the default; the facade steps single-threaded), `"rapier"` on the rapier fallback build. |
| `core_version` | The `regia_physics` crate version. |
| `unsupported` | Feature names the backend does not implement. Empty on rapier. |
| `unsupported_hits` | Object from a feature name to how many times the running world asked for it. |

A facade call that `phys_v2` does not implement never panics and never silently does nothing. Calls
that return a value return the "not supported by this backend" error; the per-step features in
`unsupported` (for example locked axes) are skipped and counted in
`unsupported_hits`, so an agent can see that a scene relies on one. Ray-cast vehicles and hover
craft are stepped: their impulses are velocity writes the core integrates (ADR-15624). `"vehicles"`
is not an unsupported name.

This call needs the `read` permission.

## Save and restore

On `phys_v2`, `PhysicsWorld::save_backend_state` and `restore_backend_state` capture and restore the
solver state, and `backend_state_hash` returns its state hash. On rapier they return the
"not supported by this backend" error and `None`. The same scene stepped the same number of times
gives the same hash, and a run that saves, steps on, restores and steps again gives the same hash
as a straight run.

## Known issues

- Positions are `f32` (the `Pos` alias). Precision degrades past about 16 km from the origin.
- A joint whose structure changes (bodies, axes, frames, limits) is rebuilt, which drops its warm start for one step; a motor tune keeps the joint and its warm start (ADR-15067).

`physics.vehicles`, `physics.vehicle_telemetry`, `physics.hovercraft` and `net.vehicles` include
`backend`, the same `"rapier"` or `"phys_v2"` string as `name` here (ADR-15624).

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
physics.backend
```

## Committed body reads

Under `phys_v2`, ECS pose and velocity write-back reads the committed core body through the facade handle's index and generation (ADR-15468). Pending body edits remain visible before the next step, including a swept-CCD correction applied after the solve. Bodies staged before their first step use their staged state. Reading a body does not advance the simulation or drain edits.

The existing `physics.backend` method identifies the compiled backend; no new agent method or parameter is required. Raw Rapier body/collider compatibility copies and the Rapier query tree still refresh each step during this migration. Direct reads alone do not remove that mirror cost or establish the default-backend performance threshold.

## 2D physics (ADR-15739)

When the `physics2d` cargo feature is enabled, `regia_physics::physics2d` steps `regia_phys_core::World` in planar XY mode (`WorldDef::planar = Some(PlanarDef::new(slab))`, `Mode::Strict` by default) with zero `rapier2d` runtime calls. All 2D shapes (circle, box, capsule, convex and concave polygons, two-sided segment/polyline, one-sided `PlanarOutline`), chunked `TilemapCollider2d` grids with cross-chunk ghost continuations, 2D joints (`Revolute`, `Prismatic`, `Distance`, `Weld`, `Mouse`), `Collision2d` and `Trigger2d` events, unified spatial queries (`raycast*`, `shape_cast*`, `*_overlaps`, `closest_point`), and the 2D character controller (`CharacterBody2d`, `move_character_2d`, `capsule_has_headroom_2d`) run on the planar core. `PhysicsWorld2d::{state_hash, save_snapshot, restore_snapshot}` expose deterministic rollback/replay state directly; no new agent JSON-RPC method is added.
