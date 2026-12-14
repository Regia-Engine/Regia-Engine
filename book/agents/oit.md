# Order-independent transparency

Translucent meshes normally draw back to front, one whole mesh at a time. That fails on what no mesh order can draw: two surfaces that
pass through each other, or one mesh wrapped around another. Weighted blended transparency needs no order. Every fragment adds its light
and coverage to two pooled targets, and a full-screen composite lays the result over the image.

## Turning it on

One switch, off by default: `RenderProfile::order_independent_transparency`, or `render.set_oit { enabled }`. No preset turns it on yet.
Nothing changes in a material: alpha-blended and premultiplied materials take the new path, and a frame without one costs nothing.

## How it works

1. **Accumulation.** Translucent draws, material graphs included, leave the sorted run and draw through the `OIT` forward variant, after the opaque draws and the sky.
   One target sums each fragment's premultiplied light and coverage, scaled by a weight that falls with distance from the eye. The other
   multiplies together what each fragment lets through (the revealage). Nothing writes depth.
2. **Composite.** A full-screen pass inside the draws' screen bounds lays the weighted average of the light over the image, in proportion to what
   the layers covered, and writes the reactive mask.
3. **The rest of the blended run** then draws as before: glass and other transmissive surfaces, additive materials (in the weighted mode; the
   moments mode takes them, below), x-ray overrides, masked instances and thin films. Refraction sees the composite.

A hair card stays in the sorted run. The pass rejects `draw.hair`, including a card whose `HairAlpha::Sorted` is alpha-blended, so crossing hair cards still depend on draw order. A hashed card alpha-tests and writes depth, and never comes here. ADR-2732 (proposed) describes sorted hair taking the pass; that route is not drawn.

The share of the background that shows is exact, in any order. One layer is exactly the sorted result, and so are layers of one color. The color of
several different layers is an approximation that favors nearer ones: where a sorted frame shows only the front layer's color, this one shows a little of the back's.

## The reactive mask

The composite writes an `R8Unorm` mask at the render size: the covered share of each pixel × 0.9, and 0 where nothing translucent drew. A translucent surface writes no motion
vectors and its light sits over a background that may move, so the history cannot follow it. The mask tells the temporal upscaler to trust this frame there:

| Upscaler | How it reads the mask |
|---|---|
| TAAU | History weight × (1 − mask). |
| TSR, FSR 3 | Their reactive input. |
| DLSS and other vendor upscalers | `UpscaleFrame::reactive`; DLSS takes it as its current-color bias. |

A host's own temporal pass reads the last frame's mask with `FrameRenderer::oit_reactive_mask`. It is `None` on a frame that did not run the pass, and an upscaler then
runs as it does without the feature.

## What it costs

Nothing unless the switch is on and a translucent mesh is visible. Such a frame takes three pooled targets the size of the HDR image (8, 2 and 1 bytes per pixel), one more
render pass per frame for the draws, one for the composite and one to go on with the blended run. While such a mesh is only culled the targets stay held,
so its return creates nothing. A first use mid-play never stalls: the mesh draws sorted while its pipelines build. A game-frame warm that sees the material builds them first.

## Where it falls back

A frame that cannot run the pass draws its translucent meshes sorted and says why in `render.oit`'s `frame.reason`:

| Code | Meaning |
|---|---|
| `profile_off` | The profile does not ask. |
| `no_material` | No draw in the frame can take the pass. |
| `no_hdr_target` | The frame has no HDR image (no post stack and no temporal upscale). |
| `msaa` | The frame is multisampled. This stays: see below. |
| `forward_lite` | A Mobile lite tier. |
| `no_independent_blend` | The device cannot blend two targets differently. |
| `pipelines_building` | The pipelines are still compiling. |
| `no_visible_draw` | The frame's translucent draws are all culled. The targets stay held. |

A multisampled frame keeps the sorted run by decision (ADR-2732). Accumulating per sample needs multisampled targets, a per-sample composite and the frame's resolve order to change, for a mode no preset that could use this pass runs. Accumulating against resolved depth would leave translucent edges unmatched with the opaque samples behind them.

Limits:

- A translucent surface in front of a pane draws under it, tinted by it: the composite comes before glass, so that a surface behind a canopy keeps the canopy's reflection over it.
- Additive materials and particles draw after the composite, so they show undimmed through a translucent surface in front of them. Particles keep their own sorted layers.
- The depth weight is at its floor past about 160 meters, so layers beyond that average evenly.
- A very bright layer next to a dim one in the same pixel loses some of its share: its weight is held so it fits the half-float target.

## Agent methods

| Method | What it does |
|---|---|
| `render.oit` | `{ enabled, frame: { requested, drawn, fallback, sorted, passes, covered_permille, reactive_mask, reason } \| null }` |
| `render.set_oit { enabled }` | Switches the active profile's knob. A preset change turns it off. |

`drawn` counts the draws in the pass, `fallback` the ones that could have been but drew sorted this frame, `sorted` the blended draws that stay in the sorted run
(glass and other transmissive draws, additive materials in the weighted mode, x-ray overrides, masked instances, thin films and hair)
on a frame that ran it. There is no `frame.hair` field. `covered_permille` is the share of the image inside the composite's bounds. `F0002` for a non-boolean `enabled`. `F0003` when the app has no `RenderSettings`.
`render.graph` lists the `oit_accum` and `oit_composite` nodes after `forward` (they record in its middle), and `taau` reads `reactive_mask`.

## How it was checked

`crates/regia_render/src/oit.rs` holds the arithmetic and its unit tests: a single layer is the "over" operator, the order changes nothing, the coverage is the exact
product. `crates/regia_render/tests/oit_frame.rs` holds the frame to that model and to the sorted frame, shows crossing plates changing with the draw order when sorted
and not with the pass, reads the mask back, and checks that each built-in upscaler takes up a translucent plate's new color faster with it. A frame that cannot run the pass is byte for byte the
sorted frame. `oit_frame_hitch.rs` is the hitch gate (no pipeline and no target created on a warmed frame's play frames) and `oit_frame_alloc.rs` counts a steady frame's allocations.

## Moments mode (ADR-10993, proposed)

`RenderProfile::oit_mode` picks which order-independent transparency the switch runs: `weighted` (above; every preset) or `moments`.
Set it with `render.set_oit { enabled, mode: "moments" }`. A preset change sets it back to `weighted`, and it never moves a profile
off its preset row.

The moments mode follows Münstermann, Krumpen, Klein and Peters, "Moment-based order-independent transparency" (2018), with colored
panes after McGuire and Mara, "Phenomenological transparency" (2017). It draws every translucent fragment twice and composites once:

1. **Moments.** Each fragment adds its optical depth (`-ln` of what it lets through) and that depth times the first four powers of
   its warped distance to two 32-bit float targets. A colored pane's optical depth is per channel; the moments weigh it by the mean.
2. **Shading.** Each fragment is shaded once and weighted by the transmittance in front of it, which the moments bound: the
   three-point distribution with those moments and one point at the fragment's depth gives the share of the optical depth in
   front. An additive fragment (a particle, an additive material) absorbs nothing but is dimmed by what is in front, like any other.
   A fragment with less than 1/255 in front in every channel is not shaded (it is behind opaque smoke) and is counted.
3. **Composite.** The image is multiplied by the exact total transmittance, per channel, and the covered light is added, scaled so
   that it takes exactly what the layers took. The additive light is added on top.

What it fixes from the weighted mode's limits: layers of different colors come out close to the sorted result (the weighted
average leaked the back layer's color), additive light behind a pane is dimmed by the pane, and a red pane in front of a blue one
lets through the product of their tints.

| Weighted | Moments |
|---|---|
| Two half-float targets (8 + 2 bytes per pixel), one draw of each fragment. | Two 32-bit float targets (16 + 16 bytes per pixel) and three half-float ones (8 × 3), two draws of each fragment. |
| Every device with independent blending. | Needs 32-bit float blending (`FLOAT32_BLENDABLE`). Without it the frame runs weighted and says `moments_unsupported`. |

### What this release covers

With `mode: "moments"` the frame's alpha-blended, premultiplied and **additive** meshes go through the passes (the `OIT_MOMENTS`
variant of the forward shader, `frame/oit_gpu.rs`), with the same fallbacks as the weighted mode. The composite writes the same
reactive mask. Still outside the passes:

- Material-graph meshes keep the sorted run in this mode (counted in `sorted`).
- Particles (`regia_vfx`) keep their own sorted layers.
- Glass and transmissive surfaces still draw after the composite, as in the weighted mode.
- In the frame the early-out drops a fragment after it is shaded (the shading's derivatives cannot follow a discard, ADR-265),
  so it saves blending, not shading, and `skipped_fragments` stays 0. The quad passes (`oit_moments::gpu::MomentQuadRenderer`,
  the conformance harness) skip before shading and count.

Those are phase B. No preset asks for moments, and every preset's frame is byte for byte as before.

### Agent fields

`render.oit` adds `mode` (the profile's) next to `enabled`, and in `frame`:

| Field | Meaning |
|---|---|
| `mode_requested` | The profile's mode: `weighted` or `moments`. |
| `mode` | The mode the frame is set up for. The pass ran only when `reason` is `null`; otherwise the image is the sorted run, whatever `mode` says. |
| `mode_fallback` | Why `mode` is not the one asked: `moments_unsupported` (no 32-bit float blending). `null` when it is. |
| `moments_capable` | The device can blend 32-bit floats. |
| `skipped_fragments` | Fragments the moments early-out skipped last frame. 0 in this release: the frame's early-out is not counted yet (above). |

`render.set_oit` takes an optional `mode` and returns `mode: { before, after }`; leaving `mode` out keeps it. `F0002` for a mode
other than `weighted` or `moments`.

### How moments mode was checked

`crates/regia_render/src/oit_moments.rs` holds the CPU model and its unit tests: CIEDE2000 against Sharma, Wu and Dalal's published
pairs, one layer is exact, the background shows through the exact product, the reconstructed share in front rises with depth, the
early-out changes nothing it should not. `crates/regia_render/tests/oit_moments.rs` holds the GPU passes to the CPU sorted reference
(`composite_sorted`):

| Test | What it shows |
|---|---|
| `oit_moments_close_to_sorted` | Six overlapping colored quads in all 720 draw orders: mean ΔE ≤ 2.0 and max ≤ 6.0 in every order; weighted blended's ΔE on the same fragments is printed for comparison. |
| `oit_moments_order_independent` | All 720 orders give the same image within half an 8-bit step per channel (the passes sum in draw order, in 32-bit and half floats), and the GPU matches the CPU model. |
| `oit_particles_dimmed_behind_glass` | An additive particle behind a 50 % grey pane shows at 50 % ± 3 % of its unoccluded value. |
| `oit_colored_tint` | White through a red pane and then a blue pane is the product of the tints. |
| `oit_early_out_counts` | Twenty layers behind a 99.9 % smoke wall: skipped fragments are counted and the image is within ΔE 1 of the run without the early-out. |
| `oit_default_identical` | Every preset's frame is byte for byte the same with the mode set to `moments` and the switch as the preset has it (off). |
| `oit_moments_frame_close_to_sorted` | Three crossing-colored plates in the frame, in both mesh orders: within ΔE 2 of the sorted result at the center, nearer than the weighted frame. |
| `oit_moments_frame_additive_dimmed` | An additive mesh behind a 50 % grey pane: 50 % ± 3 % with moments, about 100 % with weighted. |
| `oit_smoke_and_glass_gpu_cost` (ignored measurement) | Interleaved sorted, weighted and moments frames at 1280×720: twenty smoke layers, an additive emitter and a refracting pane. GPU timestamp means after twelve warm frames; camera motion prevents static-screen reuse. Prints frame, forward and late-translucency milliseconds without a timing assertion. |

Run the measurement on an exclusively locked card:

```sh
cargo test -p regia_render --test oit_moments oit_smoke_and_glass_gpu_cost -- --ignored --nocapture
```

The glass pass stays sorted in all three modes. These are frame measurements with the production
passes, including their composite and reactive-mask writes, rather than timings of the quad
conformance harness. Readback and CPU submission time are excluded from the GPU timestamps.
The `forward_glass_ms` field covers the remaining sorted translucent section: all the
layers in sorted mode, glass and additive in weighted mode, and glass in moments mode.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
render.oit
render.set_oit {"enabled": false}
```
