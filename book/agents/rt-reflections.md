# Ray-traced reflections

Ray-traced reflections trace one mirror ray per output texel from every surface smoother than a
roughness cutoff, with hardware ray queries, against the frame's shared top-level acceleration
structure (the one the ray-traced sun shadows and ReSTIR GI use). This is part 1 of the feature
(ADR-10115): the traced pass and a simple composite. The switch is **off by default**; nothing in a
default frame, preset or golden changes while it is off.

## What a traced frame does

1. For each output texel (one per 2x2 pixels at half resolution, the default) the pass reads the
   scene depth and the forward pass's perceptual roughness (the HDR image's alpha). A surface at or
   above `roughness_cutoff` (default 0.4), and the sky, are not traced: the texel is 0.
2. The surface normal comes from the depth buffer; the ray leaves along the mirror direction.
3. A hit is shaded with the hit draw's **base colour and emissive** (no textures yet), lit by the
   sun (with a shadow ray toward it) and the ambient term, using the interpolated world-space hit
   normal fetched from the global vertex and index buffers (`rt_hit_attributes.wgsl`, ADR-16043,
   ADR-16679; no `vertex_return` required). Hit UVs are also interpolated in the shared helper to
   prepare for bindless textured hits. There is no recursive reflection.
4. A miss returns the flat sky of the ambient term (radiance = ambient lux / pi).
5. The reflection texture (`Rgba16Float`, radiance times the HDR pre-exposure, premultiplied by a
   weight that fades from 1 at three quarters of the cutoff to 0 at the cutoff) is sampled
   bilinearly and blended over the lit HDR image (72 % at full weight, the screen-space
   reflections' blend). The screen-space GI and reflection passes then read the composited image.

Only opaque casters are in the traced scene (alpha-masked foliage is not reflected yet); skinned,
morphed and vertex-animated draws are not either (the sun trace's rules).

## Turn it on

The device must have been created with hardware ray queries: request them before the device
exists, for example with `regia_render::hwrt::set_device_request(HwrtRequest::On)` or a profile with
`sun_shadow_trace` or `restir_gi` on. On a device without them the switch stays on, the frame graph
lists the node as inactive, nothing is dispatched or created, and `reason` is `rt_unsupported`.

```json
{"jsonrpc":"2.0","id":1,"method":"render.set_rt_reflections","params":{"on":true,"roughness_cutoff":0.4,"half_res":true}}
{"jsonrpc":"2.0","id":2,"method":"render.get_rt_reflections","params":{}}
```

Rust: `FrameRenderer::set_rt_reflections(RtReflectionsSettings { on: true, ..Default::default() })`,
`FrameRenderer::rt_reflections_report()`, and `FrameRenderer::read_rt_reflections(&device)` to read
the last reflection texture back (tests and tools; it blocks on the GPU).

## `render.get_rt_reflections`

Returns:

- `settings`: `on`, `roughness_cutoff`, `half_res`.
- `reason`: why the pass does not trace, or null while it does (codes below). Before the first
  frame an on switch on a device without ray queries already says `rt_unsupported`.
- `device`: `{ probed, ray_query }` of the last device created, or null before one.
- `frame`: the last main-view frame: `active`, `reason`, `message`, `dispatches` and `composites`
  (cumulative counters), `size` of the reflection texture, `resource_builds` and `last_error`.

## `render.set_rt_reflections`

Params (all optional, at least one): `on` (boolean), `roughness_cutoff` (number in (0, 1]),
`half_res` (boolean). Answers `{ before, after, note }`; each state has the shape of
`render.get_rt_reflections`. Changes apply from the next frame. Turning the switch off drops the
frame-graph node and releases every texture, buffer and pipeline the pass made.

## Reasons and errors

| Code | Meaning |
|---|---|
| `rt_off` | The switch is off. |
| `rt_unsupported` | The device has no hardware ray queries; nothing is dispatched. |
| `rt_needs_linear_hdr` | The frame has no linear HDR image (enable the post stack or TAA). |
| `rt_needs_single_sample_depth` | The frame has no single-sample depth prepass (MSAA, or the prepass is off). |
| `rt_hdr_format` | The HDR image is not `Rgba16Float`. |
| `rt_held_frame` | The view is held (static-screen reuse, a frozen temporal resolve) or is a probe capture or texture view. |
| `rt_no_tlas` | The traced scene was refused or holds nothing. |
| `rt_failed` | A GPU resource could not be made (`last_error`). |
| `rt_invalid_cutoff` | Error from `render.set_rt_reflections`: `roughness_cutoff` is outside (0, 1]; nothing changed. |

`F0002` covers other bad params (an unknown field, a wrong type, no field at all); `F0003` a missing
`RuntimeRenderer`.

## Frame graph

`render.graph` holds the optional `rt_reflections` node (module `rt_reflections`, reads `color` and
`depth`, writes `color`) between the `after_opaque` slot and `radiance_cache` only while the switch
is on. With the switch off the graph is the graph without the feature.

## Verify it

- `cargo test -p regia_render --test rt_reflections_frame`: a red box over a mirror floor; the
  reflection texture is red at the analytically mirrored pixel and nowhere far from it, the final
  frame is redder there than without the pass, a 0.6 floor is skipped under the 0.4 cutoff and
  traced under 0.9, the switch off dispatches and makes nothing, and a device without ray queries
  reports `rt_unsupported`. The traced tests print `skipped: no ray queries on <adapter>` where the
  adapter has none (`REGIA_REQUIRE_RAY_QUERIES=1` turns the skip into a failure).
- `cargo test -p regia_render --lib frame::rt_reflections` for the settings, reasons and shader.
- `cargo test -p regia_agent_render --lib rt_reflections` for the protocol.

## Not in this slice

Reflection-probe lookup on a miss (the flat sky stands in), textures at the hit, alpha-masked
casters, and replacing the forward pass's own environment specular instead of blending over it.

## Part 2: denoise and composite (ADR-10185)

With `denoise` on (the default inside the pass; the pass itself stays off by default) the frame does
more than part 1:

1. **Rough rays.** A surface rougher than a mirror sends its ray along a GGX microfacet normal
   sampled from the distribution of visible normals (alpha = roughness squared), with a new random
   number per texel and frame. One frame of a rough surface is noisy; the passes below remove it.
2. **Temporal accumulation** at the trace's resolution. Each texel's world point is reprojected into
   the history with the history frame's camera. A history tap counts only if it saw a surface at the
   reprojected point's eye distance (within 3 %): where an object moved away (a disocclusion) the
   texel starts over at history length 1, so nothing stale shows behind it. The history is clamped
   to the current frame's 3x3 neighborhood (mean +- 2 sigma) so a moving reflected object does not
   leave a ghost, and blended at 1 / length. The longest history grows with roughness: 1 (none) for a
   mirror, whose ray is exact, up to 32 frames from roughness 0.25.
3. **Spatial filter.** Three iterations (steps 1, 2, 4) of an edge-avoiding a-trous wavelet filter
   guided by the luminance variance, normal and eye distance. It is roughness-aware: a mirror keeps
   its texel, a surface near the cutoff takes the whole kernel, and taps of another roughness are
   weighted down.
4. **Upsample and composite.** Each full-resolution pixel takes the four nearest result texels,
   weighted by eye distance and roughness (a joint bilateral upsample), and is blended over the lit
   HDR image with its own roughness weight: 1 below half the cutoff, a smoothstep to 0 at the cutoff
   (part 1 faded over the last quarter). The weight's slope is zero at the cutoff, so a surface
   whose roughness crosses it shows no seam against the probe/SSR result the forward pass made. This
   happens before the screen-space passes and TAA.

`denoise: false` keeps part 1's composite of the raw trace (the rough rays stay).

```json
{"jsonrpc":"2.0","id":3,"method":"render.set_rt_reflections","params":{"on":true,"denoise":true}}
```

`render.get_rt_reflections` adds `settings.denoise` and, under `frame`, `denoise_dispatches` (5 per
denoised frame: temporal, three a-trous iterations, upsample) and `history_frames` (frames the
history has run since it last started over; a resize or any settings change starts it over).

Rust: `FrameRenderer::read_rt_reflections_stage(&device, RtReflectionsStage::Denoised)` reads the
denoised image at the trace's resolution; `RtReflectionsStage::History` reads the history record
(r = eye distance, g and b = luminance moments, a = history length); `RtReflectionsStage::Trace` is
`read_rt_reflections`.

### Verify part 2

`cargo test -p regia_render --test rt_reflections_denoise` (the bars are in ADR-10185):

- `rt_reflections_noise_falls_over_frames`: a static 0.3 floor; the raw trace's frame-to-frame
  variance stays high while the denoised image's falls below a quarter of its second-frame value
  and below 5 % of the raw trace's after 16 frames.
- `rt_reflections_history_rejects_disocclusion`: a traced box moves 6 m; every texel it uncovered
  has history length 1 on the next frame, the open floor keeps its history.
- `rt_reflections_cutoff_has_no_seam`: floor tiles at 0.38 and 0.42 under a 0.4 cutoff; the
  composite adds at most 0.02 to the relative luminance step across the seam.

### Not in part 2

This frame's motion vectors (the velocity texture is written after this node, so the history uses
the history frame's camera and the depth test; a moving reflector restarts its history instead of
following it), skipping SSR where the trace has weight (SSR still blends over the composited image
below roughness 0.7), and a held static screen keeps accumulating only for its first 32 frames.

## Part 3: tiers, cost and look plates (ADR-10233)

The profile carries the request: `RenderProfile::rt_reflections`. Where each tier stands
(`RtReflectionsPlacement`):

| Tier (preset row / quality menu) | Placement | Row value today |
|---|---|---|
| Desktop Ultra, Cinematic / Ultra | `default` | off until the look round flips the switch |
| Desktop High / High | `opt_in` | off; a menu offers it, a host sets the field |
| Desktop Low, Deck, Mobile Low/High / Medium, Low, Very Low, Deck, Mobile | `off` | off; not offered |

Every tier needs hardware ray queries: without them the request leaves the frame the off frame
(`rt_unsupported`, nothing dispatched or made). The look-round switch is one line,
`profile::RT_REFLECTIONS_PRESET_DEFAULT`; `RenderSettings::preset()` ignores the field on both
sides, so an opt-in or a flipped Ultra row keeps every system on its preset.

The renderer applies the profile's request when it changes
(`FrameRenderer::sync_profile_rt_reflections`, called by the runtime every frame through
`ExtractedFrame::rt_reflections`). `render.set_rt_reflections` keeps its own switch until the
profile's request changes again.

`render.get_rt_reflections` adds:

```json
"tier": {
  "preset": "DesktopHigh",
  "placement": "opt_in",
  "offered": true,
  "preset_default": false,
  "profile_request": true,
  "applied_request": true
}
```

`preset` and `placement` are null for a customised profile; `tier` is null without
`RenderSettings`. `applied_request` is the request the renderer last applied.

### Verify part 3

- `cargo test -p regia_render --lib -- rt_reflections_tier_rule_matches_adr preset_roundtrip_keeps_rt_reflections the_profile_request_applies_on_a_change_only`
- `cargo test -p regia_render --test rt_reflections_tiers`: on every adapter,
  `rt_reflections_profile_on_without_ray_queries_is_the_off_frame` (the request on a device
  without ray queries draws the off frame byte for byte).
- On a card: `cargo test -p regia_render --test rt_reflections_tiers -- --include-ignored --nocapture`
  prints the cost table (Desktop Ultra and High quality, 1080p and 1440p, cutoffs 0.3/0.4/0.6)
  and, with `REGIA_PLATES_DIR` set, writes `rt_reflections_{ultra,high}_{off,on}.png`.
