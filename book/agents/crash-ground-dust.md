# Blast dust that follows the ground

By default a crash's dust layers run on the flat plane through the crash point. With `ground_dust` they follow the terrain
(ADR-17543): no puff hangs over a valley or runs inside a hill, wherever the camera is.

| Emitter | What it is |
|---|---|
| `terrain_front` | A thin skirt kicked up at the blast front, from the wall out to `blast_reach`. |
| `terrain_surge` | The base surge near the impact: low and fast. A ridge stops it, a valley leads it on. |
| `terrain_wall` | The dust the front lifts, taller farther out, up to `wall_reach`. |
| `terrain_linger` | The thin layer left behind. It runs downhill, collects in low ground and drifts with the wind. |

No part of any puff is ever ahead of the blast front. The front is the clock of `vfx.blast_gust`.

## Turn it on

```json
{"jsonrpc":"2.0","id":1,"method":"vfx.crash","params":{"position":[0.0,12.0,0.0],"ground":"grass","yield_t":8.0,"wind":[3.0,0.0,0.0],"ground_dust":true}}
```

| Param | Default | Notes |
|---|---|---|
| `ground_dust` | false | Draw the dust along the terrain in place of the flat dust layers. Needs `dust`. |
| `ground_dust_look` | none | A registered effect that replaces the drawing (below). It turns `ground_dust` on. |

The result has `ground_dust`: `null`, or `terrain` (whether the app names a terrain) and `slots` (the most particle-pool
slots the dust takes). Without a terrain the dust runs on the crash's own ground plane.

`vfx.crashes` reports the running dust of each crash in `ground_dust`:

| Field | What it is |
|---|---|
| `front_radius_m` | Radius of the blast front now, metres. An input of the effect. |
| `strength` | How much dust is up, 1 to 0. An input of the effect. |
| `puffs`, `parcels` | Puffs born so far, and parts of the lingering layer still moving. |
| `terrain`, `finished` | Whether it follows a terrain, and whether the layer is over. |

## Name the terrain

The terrain is a height function in the `BlastGround` resource. An app with `CameraBodyPlugin` that fills `SprayGround`
has it already, because the plugin copies the height over. Any other app sets it:

```rust,wrap
# use regia_app::prelude::*;
use regia_vfx::crash::{BlastGround, GroundHeight};

# let mut app = App::new();
app.insert_resource(BlastGround {
    // A hillside that ends 500 m out.
    height: Some(GroundHeight::new(|x, _z| (x.abs() < 500.0).then_some(0.2 * x))),
});
```

Return `None` off the terrain: no dust is born there. Buildings and props are not part of the height, so the dust passes
through them.

In Rust, set `CrashSequence::ground_dust` to `Some(GroundDustLook::default())`. `CrashSequence::ground` gives one crash its own
terrain. `ShockFrontRings::follow_ground` runs the shock rings of `regia_vfx::impact_fx` over the same terrain.

## Give it another look

A look is an effect with emitters of the names above. Each one replaces the render module, the size, opacity and color over
life and the birth color of the built-in emitter. Placement, launch, size range, life, drag and wind stay.

A look may bind `front_radius_m` or `strength` to `init.size`, `init.lifetime` or `init.color` of one of these emitters. The value is
read when a puff is born. Other targets have no effect on this dust.

A look may use up to 32 of the 64 layers of the shared particle texture array (`DUST_LOOK_ART_LAYERS`).

## Cost

| | Full | Lite (Low, Deck, mobile) |
|---|---|---|
| Directions the surge is marched in | 48 | 24 |
| Live puffs at most | 5,120 | 1,280 |
| Live puffs of a 1 t to 1 kt blast, about | 3,800 | 780 |
| CPU at the detonation | 1.2 ms | 0.6 ms |
| CPU per frame after it, worst | 0.4 ms | 0.1 ms |

The CPU times are of an 8 t blast in a development build on a 4-core virtual machine. They grow with the cost of the height
function. The GPU time on a real card is not measured yet.

Profiling spans: `ground_dust_plan` (once, at the detonation), `ground_dust_settle` (once, when the layer forms) and
`ground_dust_step` (every frame).
