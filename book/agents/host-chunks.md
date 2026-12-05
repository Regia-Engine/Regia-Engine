# Verify host-driven fracture pieces

Run the deterministic sample with `cargo run -p destruction_lab --example host_chunks`. Two
ceramic halves separate, turn their cut faces toward the camera and cool. Each carries a spark
socket. The sample repeats every 240 fixed ticks at 60 Hz.

The in-process guide is available through `agent.guide {"topic":"host-chunks"}`.

Call `physics.destruction_draw {}` (play permission). With the sample open, expect
`destruction: false`, `host.chunks: 2`, `host.surface_draws: 2`, `host.cut_draws: 2` and
`host.sockets: 2`. The socket count includes sockets whose emission has ended. A chunk with an
unregistered asset or absent chunk index contributes to `chunks` and produces zero draws.
Registering or replacing its mesh set takes effect on the next update.

**Check cooling.** Set an asset's fresh RGB and its fade time in seconds. The reply's `heat`
object lists configured rows. Zero seconds disables the row.

```json
{"method":"physics.destruction_draw","params":{"heat":{"asset":"ceramic_block","heat_emissive":[1,0.12,0.01],"heat_seconds":2}}}
```

Pause with `play.pause` and advance with `play.step`. Take a `seeing.screenshot` with
`{"target":"offscreen","width":480,"height":270}` early and again after two seconds. The two
cuts go from orange to their authored material. The blue surface keeps its color.
`host.hot_cuts` counts cuts with active emission. The host and socket components support
reflected inspection and edits. The socket's local −Z sets its forward direction and +Y sets up.

To inspect a single piece, call `scene.query_entities {"component":"HostChunk"}`. Pass a
returned entity ID to `scene.get_entity` with `components: ["HostChunk", "Transform"]`.
To move emission to a different socket offset, query for `HostChunkSocket` and set that
entity's `Transform.translation` with `scene.set_property`. A new local translation of
`[0, 1, 0]` puts the emitter one meter above the asset origin at unit scale.

**Audition a break.** Supply world-space meters, an outward normal, magnitude, the table tag
and an unsigned seed. The plugin queues one bond break for the next fixed tick. Physics
moments run first when both sources share a tick, and both use the same row and step caps.

```json
{"method":"physics.destruction_fx_table","params":{"audition":{"position":[0,1,0],"normal":[0,1,0],"magnitude":1,"fx_tag":"ceramic","seed":17}}}
```

Expect `queued: true`. After the tick, read `physics.destruction_fx_stats` for the planned
row, position, unit normal and seed. `stats.vfx` counts successful moment effects when
playback is enabled. `vfx.systems` and `vfx.stats` inspect live particle systems.

Both setters validate the entire call before applying it. Invalid heat or audition values
return `F0002`. Missing draw or FX plugins return `F0003`. Table parsing, version and
validation use `destruction_fx_parse`, `destruction_fx_version` and `destruction_fx_invalid`.

The GPU acceptance test uses the same agent methods. Set `DESTRUCTION_LAB_PNG` to an existing
directory to save the frames.

```sh
cargo test -p destruction_lab --test agent_dogfood host_chunk_capture -- --nocapture
```
