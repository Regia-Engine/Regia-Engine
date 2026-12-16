# Vehicle wrecks and pickups

`physics.wreck_simulate` destroys a vehicle body in a fresh Strict physics world. It resolves a neighboring hull against the wreck disc and advances one rigid chunk at 60 Hz. Use it to check bounce, the collection boundary and replay hashes through the agent protocol. The MCP tool is `physics_wreck_simulate` and requires read permission.

```json
{"method":"physics.wreck_simulate","params":{"steps":90,"pickup_tick":40,"collector":[6,9,0],"radius_m":10}}
```

The wreck center is `[0,1,0]` meters. This collector is exactly 10 m away and the result is `collected`. With `radius_m: 9.99` the phase is `pickup`. Omit `pickup_tick` for a solid wreck. Tick zero means immediately after destruction and disc contact, before the first world step.

| Parameter | Meaning |
|---|---|
| `replay_chunks` | Select a ballistic query-only chunk driven by floor replay, default false |
| `steps` | Integer from 0 through 600, default 90 |
| `pickup_tick` | Optional integer from 0 through `steps` |
| `collector` | Optional finite world position in meters, sampled at conversion |
| `radius_m` | Inclusive 3D collection radius with a finite square, default 10 m |
| `restitution` | Chunk restitution from 0 through 1, default 0.75 |

`disc_contacts` counts responses from the disc pass. `chunk_bounced` records a change from falling to rising. `chunk_position` and `chunk_velocity` are the final world-space vectors, or `null` after the replay sampler retires the piece. `world_hash` and `wreck_hash` are 16-digit hexadecimal words for the physics world and lifecycle state. Invalid parameters return `F0002`.

## Host simulation

At the destruction tick call `regia_phys_core::wreck::VehicleWreck::destroy` with the live vehicle's generational shape handle, its hull disc and an ordered slice of dynamic chunk definitions. Supply each piece's world pose, launch velocity, collision filter and material. Replace the vehicle's controller entry with the result of `wreck.disc(&world)` in the entity-ordered `DiscPushSolver` pass. Call `World::step` once per fixed tick for all chunks and the rest of the scene.

Call `make_pickup` when the gameplay timer or event permits conversion. For each collector in stable entity order, call `collect_nearest` with its world position and collection radius. Credit the returned entity once. Chunk lifetime is independent of collection. Check the generation with `World::is_shape_alive` before removing a chunk through its recorded slot.

Snapshot each `VehicleWreck` with its originating `World` at the same tick. Both implement `Snapshot` and `StateHash`. Restoring one without the other can associate lifecycle state with the wrong world.

For vehicles registered with the controller seam, call `Seam::destroy_vehicle`. This removes the controller, its stand-in and any motor anchor together. A driven wreck starts at the controller pose even if its motor was still catching up. The disc pass handles neighboring vehicles and the shared world handles rigid bodies.

For authored ballistic behavior, spawn each piece as a kinematic query-only body, register a `debris::replay::DebrisState` burst under the wreck entity, and advance the burst at the same fixed tick. Pass each `piece_at` result and the game's tumble rotation to `VehicleWreck::sync_replay_chunk` after stepping the world. The existing `DebrisParams` floor, bounce and rest rules control motion. A piece that has disappeared from the burst releases its world slot. Save the burst state alongside the world and wreck.
