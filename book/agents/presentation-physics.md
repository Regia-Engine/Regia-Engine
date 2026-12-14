# Presentation physics

`sim_bridge.presentation_stats` reads the counters of
`regia_framework::sim_bridge::presentation` (ADR-8356). The plugin places kinematic hulls, a
drawn-ground collider and debris beside an authoritative sim. It is not on the lockstep closure
and it does not feed anything back to the sim.

Add `regia_physics::PhysicsPlugin`, your `SimBridgePlugin`, and
`PresentationPhysicsPlugin { hulls, debris_lifetime_s }`, in any order. `HullShapes` maps a sim
kind to any `ColliderShape`. With the `client` feature, insert `PresentationGround::from_terrain`
so the ground collider and the hole cells the draw skips come from the same map. Insert it at any
time (ADR-10237): in `PreUpdate` the plugin keeps one ground collider for the resource, spawned
when it arrives, replaced when it changes, removed with it. Without `PhysicsPlugin` the app does
not panic: the plugin logs one error, `physics_plugin` reads `false`, and each burst's chunks
count in `debris_skipped`.
Send a `DebrisBurst` to spawn chunks that have no sim id. `debris_lifetime_s` defaults to 30
simulated seconds.

A dynamic body on an entity with a sim id is removed before the physics step. The module warns
and increments `refused_writes`. The bridge keeps the snapshot `Transform`.

## Read the counters

```json
{"method":"sim_bridge.presentation_stats","params":{}}
```

The result is:

```json
{
  "hull_bodies": 1,
  "debris_alive": 8,
  "refused_writes": 0,
  "ground_colliders": 1,
  "bursts": 1,
  "debris_spawned": 8,
  "debris_skipped": 0,
  "physics_plugin": true
}
```

`hull_bodies` and `debris_alive` are live counts. `physics_plugin` says whether the app has
`regia_physics::PhysicsPlugin` (its physics world). The other fields accumulate; a replaced ground
counts again in `ground_colliders`. Permission:
`read`. The method does not change the world.

## Errors

| Code | When |
| --- | --- |
| `presentation_physics_unavailable` | `PresentationPhysicsPlugin` is not in this app. Add `regia_framework::sim_bridge::presentation::PresentationPhysicsPlugin`. |

`presentation_physics_unavailable` is lowercase ASCII with underscores. The call needs no
parameters. A project that has not added the plugin gets this code and an empty counter set is
not invented.

## Debris can differ between clients (by design)

Presentation bodies are not sim state (ADR-8356, ADR-12576 (3)). Two clients of the same match can
show different debris, and that is the intended behavior, not a bug to report.

What is the same on every client: the same bursts at the same fixed step with the same hull poses
scatter bit-identically. The spawner draws no random numbers and the physics step is fixed. The test
`the_same_bursts_at_the_same_steps_scatter_debris_bit_identically` pins this.

What differs, and why:

| Source | Effect |
|---|---|
| Frame timing | A burst spawns in the first `Update` after its message. A client that runs two fixed steps in a frame spawns it one step later than a client that runs one. |
| Hull pose blend | Kinematic hulls take poses blended from the frame time, so the chunks hit a hull at slightly different places. |

Once two clients start one step apart, the chunks diverge and never line up again. The sim never
reads them, so scores, hits and checksums stay identical.

If your game needs the same debris on every client (debris that blocks a path, scrap that a player
collects), make it sim state. Step it in your own deterministic sim, inside the lockstep closure, and
draw it from the snapshot like any other sim entity. Do not read presentation bodies back into the sim:
the module refuses a dynamic body on an entity with a sim id (`refused_writes`) for this reason.

When a player reports "my friend saw the wreck land somewhere else", check the burst's step and the
two clients' fixed steps per frame before you look for a bug. Different debris with identical
`sim_bridge` checksums is this behavior.
