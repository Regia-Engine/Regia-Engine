# Presentation debris and ragdolls

Use `regia_physics::presentation::PresentationWorld` for fragments and articulated bodies
whose motion is local to a viewer. The host copies a destruction event's world pose, velocity
and impulse. The visual scene owns its Fast solver, floor, bodies and joints. Two clients can
run different visual steps or use different budgets with the same authoritative snapshot.

## Drive the scene

1. Construct `PresentationWorld::new(budget, floor_y)`. The horizontal plane is at `floor_y`
   meters. Both rigid and ballistic chunks use that elevation. Insert the world as an ECS resource
   to make it visible to the agent.
2. Pass a `regia_phys_core::debris::SpawnChunkRequest` to `spawn_debris`. Use its position and
   rotation for a rigid fragment. Ballistic fragments use its position, orientation in radians
   and initial velocity. Both closed-form and stepped ballistic modes are supported.
3. Pass a reusable `RagdollSettings`, one world-space `Transform` per part in skeleton order,
   and a positive lifetime in seconds to `spawn_ragdoll`. The part transforms can be discarded
   immediately after the call. A rigid chunk and a ragdoll share contacts in the visual solver.
4. Apply a world-space impulse in N·s with `impulse_debris(chunk, impulse)` or
   `impulse_ragdoll(doll, part, impulse)`. Both act at the body's center of mass. A ballistic
   fragment takes its velocity in m/s at spawn.
5. Call `step()` once per desired 1/60 second of visual time. Read `debris_pose(chunk)` or
   `ragdoll_pose(doll, part)` for the renderer. An expired handle yields `None`. Keep each
   handle with its issuing scene.

A Bevy-based host can schedule the visual tick separately from its snapshot reader.

```rust
use regia_app::prelude::*;
use regia_physics::presentation::{PresentationBudget, PresentationError, PresentationWorld};

fn install_visuals(app: &mut App) -> Result<(), PresentationError> {
    app.insert_resource(PresentationWorld::new(PresentationBudget::default(), 0.0)?);
    app.add_systems(FixedUpdate, |mut fx: ResMut<PresentationWorld>| fx.step());
    Ok(())
}
```

The default budgets are 128 combined chunks and ragdoll parts, 128 joints and 32 spawn attempts
per visual step. A ballistic chunk costs one slot in the live budget. The static floor costs
one additional solver body. An oversized ragdoll is refused as a whole. A refused attempt
counts toward the per-step work limit. On expiry, joints and body slots return to their pools.
The host can drop an effect on `PresentationError::BudgetFull` and continue the sim tick.

## Inspect a running scene

```json
{"method":"physics.presentation_state","params":{}}
```

With permission `read`, this returns `present`, `budget` and `stats`. Stats include visual
`steps`, live `chunks`, `ragdolls`, `parts` and `joints`, allocated solver `body_slots`
(including free slots and the floor), and cumulative `budget_drops`. When the host has
no visual world, `present` is false and both objects are null.

## Preview a burst

```json
{"method":"physics.presentation_preview","params":{"position":[0,3,0],"impulse":[2,0,0],"steps":12}}
```

This heavy `read` call creates a disposable visual scene. It places a rigid sphere at the
supplied position and a 14-part humanoid two meters along +Z, then applies the supplied
impulse to the sphere and pelvis. It returns `chunk_position`, `part_positions` in skeleton
order, and `stats`. Use zero steps to inspect the spawn poses. The running host scene stays
available for an independent read with `physics.presentation_state`.

Position defaults to [0, 3, 0] meters, impulse to [1, 0, 0] N·s, and steps to 1.
Each vector component must be finite and within ±10000. Steps must be an integer from 0
through 120. The dispatcher's range or array-length limit returns
`F0002` with the exceeded limit in `data.limit`. The preview returns
`presentation_preview_invalid` for malformed vectors, nonintegral steps, unknown parameters
or a fragment that cannot be placed above the floor. The inspection method takes no parameters
and uses the protocol's standard parameter errors.
