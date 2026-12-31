# Forward variants

Five blocks of the forward shader were added for v0.6 (ADR-7211, 7970, 7975): shading debug
views, extra directional lights, ambient volumes, the far band of mesh-occluder contact blobs,
and the baked volume on the interior shade. A sixth, the large-mesh occluders (about 700
expressions), is off in every frame without the planet image light. Each sits behind a uniform
test that is false in a frame that does not use the feature.

The Qualcomm Adreno compiler (Adreno 643, Fairphone 5) fails to link the forward shader past a
size (ADR-10754), and with these blocks in it is past that size. v0.7.3 compiled them out on
Adreno for good. Since ADR-10767 they (and the mesh occluders) are per-frame variant flags
instead:

| Block | `blocks` name | Used by a frame with |
|---|---|---|
| Shading debug views | `debug_views` | `render.set_debug_view` with a shading view (`normals`, `roughness`, ...) |
| Extra directional lights | `extra_lights` | a second (third, fourth) directional light |
| Ambient volumes | `ambient_volumes` | an ambient volume |
| Far band | `far_band` | mesh occluders that reach the far band (`MeshOccluder::far_band`) |
| Interior bake | `interior_bake` | a baked GI volume lighting the frame |
| Mesh occluders | `mesh_occluders` | large-mesh occluders under the planet image light (`render.set_mesh_occluders`); a far band frame has them too |
| Pane trace | `pane_trace` | reflection occlusion on (no mobile preset): transmissive panes trace their reflection in the `lab transmit add (depth)` pipeline (ADR-165, ADR-10861) |

## Modes

- `per_frame` (the default on every device since ADR-12523): a frame composes the forward module
  with only the blocks its features use. The per-object forward sets and the GPU-driven colour
  pipelines are keyed by that set. Turning a feature on builds the variant with its block on the
  next frame; turning it off goes back to the sets already built. Nothing is dropped. The smaller
  module holds fewer live values. Historical RTX 5080 observations recorded a 14-24 % shorter non-terrain
  forward interval (`play.hitch_report` `gpu_passes.forward_split.rest_ms`, see [hitches](hitches.md)).
  Those runs used heading cameras and fixed camera steps per rendered frame with wall-time capture windows
  (ADR-12611), so they do not establish a controlled speedup. A matched-pose frozen-scene rerun is owed.
- `full` (`REGIA_FORWARD_VARIANTS=0`): every block on every frame, the module every device but
  Adreno drew before ADR-12523. No define is added, so its SPIR-V is byte-identical to before
  ADR-10767.

A block a frame leaves out is one whose uniform test is false in that frame, so the variant
draws the full module's pixels. `tests/forward_variants.rs` checks this byte for byte on
lavapipe and native Metal (Apple M5) for a plain frame and for frames with an extra light,
an ambient volume, a debug view and all three. The mesh-occluder and far-band cases pass on both too.

`REGIA_FORWARD_VARIANTS=0` turns per-frame variants off for a process (also on Adreno, to test a
new driver); `=1` keeps them on.

## Forward families

Since ADR-10861 every other forward family composes the frame's blocks too: glass, mask decals,
thin film, subsurface, OIT, lightmap receivers (CPU path and instanced), the visibility-buffer
resolve and its lightmap shade. Each family's pipeline and module caches are keyed by the set it
composes. A family's own entries can be larger than the main ones (a lightmap receiver adds the
lightmap lookups), so on Adreno each family fits the frame's set under the ceiling of its own
entries (10 701), in the same drop order; what it drops on top of the frame's own drops is listed
per family under `families`. No family entry reads the pane trace, so families never key on it.

Material graphs and the single-pass visibility resolve build their pipelines before the frame
picks its blocks. They compose every block when their own module fits the ceiling (the sample
graph does, at 10 313). A graph whose module is past it composes without the five v0.6 blocks
instead, as on Adreno since v0.7.3, and is counted under `trimmed_modules` (warned once).

A module no caller keyed (the shader reload's revalidation) composes without the five blocks in
`per_frame` mode on Adreno, as before, and with every block on every other device.

## The Adreno fit

A frame that uses several blocks at once can compose a module past what the Adreno compiler
links. Before such a set is built, the renderer measures it (once per set, cached; the base and
any single block other than the far band are proven by the guard and not measured). A set past
the ceiling drops blocks in a fixed order (far band, ambient volumes, interior bake, extra
lights, mesh occluders with the far band, debug views) until it fits. In a debug-view frame the
dropped lighting blocks do not show: the view replaces the lit colour. Every drop is reported:

- `render.forward_variants` lists the blocks under `dropped`;
- a warning names the frame's blocks and the dropped ones, once per set.

A pipeline past the ceiling would fail to link and lose the GPU device (ADR-10754), so the frame
draws without the dropped blocks instead.

The fit is per entry point. `fs_transmit_add` (the `lab transmit add (depth)` pipeline, which
draws transmissive materials over the refraction copy) traces each pane's reflection when
reflection occlusion is on; that trace is about 375 expressions. Since ADR-10861 it is the
`pane_trace` block, so a frame with reflection occlusion off (every mobile preset) composes the
entry without it, 46 expressions over every other entry, under its own ceiling proved on the
phone (10 743 links, 10 750 fails). The entry then keeps the main pipelines' set in 61 of the 64
block sets (was 33), and 41 sets keep every block on every pipeline (was 33). It still gets its
own fit: what it drops on top of the frame's own drops is listed under `transmit_dropped`, and
only transmissive surfaces go without those blocks. It drops the pane trace first (a pane then
keeps its environment reflection). The 3 sets where it still drops a block: the mesh occluders
with a debug view and ambient volumes (with or without the far band; the view replaces the lit
colour), and with ambient volumes and the far band (transmissive surfaces lose the far band).

## Size guard

`forward_variants::tests::every_keyed_adreno_variant_fits_and_the_base_has_headroom` composes all 64
block sets of the two Adreno forward sets (opaque and GPU-driven) and measures every fragment
entry (naga expressions reachable from the entry, each called function counted once; the measure
ADR-10754 calibrated on the phone). The ceilings come from an on-phone sweep of every block set on
the Fairphone 5 (Adreno 643, driver 923a446bf8):

| Entry | Links at | Fails at |
|---|---|---|
| `fs_main` and every entry but `fs_transmit_add` | 10 709 | 10 873 |
| `fs_transmit_add` | 10 701 | 10 735 |
| `fs_transmit_add` without the pane trace (ADR-10861) | 10 743 | 10 750 |

Every block set without the mesh occluders links on that phone, all five other blocks at once
included. See ADR-10767 for the sizes of each block.

The same sweep found a compiler crash, not a size limit: any forward pipeline with the extra
lights' per-light shadows crashed the Adreno compiler, because of one helper call. On Adreno the
shadow now computes that slope inline (same arithmetic); every other device is unchanged.

## Agent protocol

- `render.forward_variants` reads the state:

```json
{"method": "render.forward_variants", "params": {}}
```

```json
{
  "mode": "per_frame",
  "blocks": ["debug_views", "extra_lights", "ambient_volumes", "far_band", "interior_bake",
             "mesh_occluders", "pane_trace"],
  "used": ["extra_lights"],
  "composed": ["extra_lights"],
  "dropped": [],
  "transmit_dropped": [],
  "pipelines": {
    "sets": [{"blocks": [], "count": 1}, {"blocks": ["extra_lights"], "count": 1}],
    "gpu_color": [{"blocks": ["extra_lights"], "count": 2}]
  },
  "families": [
    {"family": "glass", "composed": ["extra_lights"], "dropped": []},
    {"family": "lightmap", "composed": ["extra_lights"], "dropped": []}
  ],
  "trimmed_modules": 0
}
```

- `render.set_forward_variants {"mode": "per_frame" | "full" | "process"}` sets the mode for the
  runtime renderer (`process`: follow the process default). It answers the new state. The pixels
  are the same either way; a switch builds the new mode's pipelines on the next frame.

```json
{"method": "render.set_forward_variants", "params": {"mode": "full"}}
```

| Code | When |
|---|---|
| `forward_variants_bad_mode` | `mode` is missing or not `per_frame` / `full` / `process` |
| `F0003` | no `RuntimeRenderer` in the app (a host that drives `FrameRenderer` itself calls `forward_variants_report` and `set_forward_variant_mode`) |

## Rust

<!-- ignore-reason: `renderer` is the host's own `FrameRenderer`, which needs a wgpu device -->
```rust,ignore
use regia_render::{ForwardExtras, ForwardVariantMode};
renderer.set_forward_variant_mode(Some(ForwardVariantMode::PerFrame));
let report = renderer.forward_variants_report();
assert!(report.composed.contains(ForwardExtras::EXTRA_LIGHTS) || report.used == ForwardExtras::NONE);
```


## Baked card-map block

`card_maps` (ADR-15545) is the eighth forward block: baked strand/flow inputs and hair's
stochastic alpha on TAA. Per-frame mode selects it when a frame has mapped hair cards or
hair under temporal AA. Unmapped, non-temporal frames keep the original small base shader.
The block stays enabled while the existing size fitter trims optional lighting features.
A graph that still exceeds the proven Adreno ceiling after the historic trim can also lose
mesh occluders; if that is insufficient, compilation returns an error instead of submitting
a shader past the proven ceiling. Full-mode adapters keep all blocks.
