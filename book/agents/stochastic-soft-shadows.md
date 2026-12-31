# Stochastic soft shadows

Shadow filter mode 5 (ADR-10976, ADR-11322, ADR-11672, ADR-11831) is stochastic PCSS: contact-hardening soft
shadows for the sun **and** the shadowed local lights, letting wide penumbrae widen past mode 4's
fixed-kernel radius cap.

- Where a caster touches its receiver the shadow is sharp. It widens with the caster's distance,
  as the sun's disc or the light's source radius gives.
- **Local lights** run a stochastic blocker search and filter (`local_taps` per stage: default 8
  on desktop, 4 on Deck and mobile; `2 × local_taps` total) redrawn every frame from a per-pixel
  noise pair and averaged by the temporal AA history, up to 32 texels (was 10). Their tap count
  stays fixed as the penumbra widens.
- **The sun splits by width (ADR-11322).** Where mode 4's fixed kernel already covers the
  penumbra (an estimated radius under 6 texels: contact shadows), mode 5 draws mode 4's fixed
  kernel (clamped at 9 texels), held still near contact (no search turn; the filter's per-frame
  turn fades in from 1 to 3 texels), so a contact edge does not shimmer under a moving sun. Above
  8 texels (up to 16 texels, was 9), or where the fixed search finds no blocker, it draws the
  stochastic kernel (`sun_taps` search + `sun_taps` filter, redrawn every frame). Between 6 and 8
  texels it smoothsteps between the two, running both kernels in that blend band (up to
  `search + filter + 2 × sun_taps` taps: 44 at the desktop default, 30 on the 0.67 budget).
- The sun keeps mode 4's angular-size floor at contact: a near-contact edge narrower than the
  filter's texel footprint is steepened to the sun disc's width, as
  [contact calibration](contact-calibration.md) describes.
- A local light's penumbra follows its source radius (`LightSourceSize`, or the 45 cm default).
  Every tap stays inside the light's atlas tile: a tap past the tile's border is dropped and the
  rest renormalized, as in mode 3.
- **A full-shader frame without temporal AA draws mode 4.** A still capture, a shadow debug view
  and a tier with temporal AA turned off stay noise-free and match mode 4 byte for byte.

Mode 5 is off in every preset because it moves frames. The maintainers decide the defaults. Turning it
on at runtime leaves the preset recognized: `RenderSettings::preset` still names it, so other
systems keep the tier they chose by it.

It runs whenever the resolved forward tier is `off` (`lab_forward.wgsl`: Desktop Low, High, Ultra,
Deck, Cinematic, and desktop/lavapipe previews of Mobile presets with TAA on). When the resolved
forward tier is lite (`forward_mobile.wgsl` on tile GPUs, or forced via `REGIA_FORWARD_LITE` or
`render.set_forward_lite`), the lite shader keeps its fixed kernels and `render.get_shadow_filter`
reports those kernels directly.

## Agent protocol

| Method | Params | Result |
|---|---|---|
| `render.get_shadow_filter` | none | `{ mode, taa_mode, still_mode, kernel_mode, stochastic, stochastic_active, sun_taps, local_taps, taps_per_pixel: { sun, local } }` |
| `render.set_shadow_filter` | `mode` (0..=5), `sun_taps?` (1..=16), `local_taps?` (1..=16) | `{ before, after }` (each the get result) |

The get result:

- `mode`: the mode this frame draws (0 hardware 2×2, 1 PCF 3×3, 2 PCF 5×5, 3 PCSS-lite, 4
  PCSS-lite with the angular sun penumbra, 5 stochastic PCSS). When the resolved forward tier is
  lite (`forward_mobile.wgsl`), `mode` reports the lite kernel instead of 4 or 5: `0` for `low`
  (one hardware compare on the sun) or `1` for `high` (four bilinear compares forming the 3×3
  box).
- `taa_mode`, `still_mode`: the mode on a frame with and without temporal AA on the resolved
  forward tier. On the full shader with mode 5 on they are 5 and 4; on a resolved lite tier they
  stay `0` (`low`) or `1` (`high`).
- `kernel_mode`: the mode the tier's own kernel draws (the preset's row).
- `stochastic`: mode 5 is requested. `stochastic_active`: this frame runs mode 5 (temporal AA on,
  no shadow debug view, and the frame's resolved forward tier is `off`; the tier is the one
  `render.get_forward_lite` reports: adapter, `REGIA_FORWARD_LITE` and `render.set_forward_lite`,
  with any studio feature on (environment ground plane, local reflection capture, image-light
  debug view) forcing the full shader; true on a desktop preview of a Mobile preset with TAA on
  and on a tile GPU frame with a studio feature, false on a plain tile GPU or forced lite tier).
- `sun_taps`, `local_taps`: taps per stage in mode 5 (the blocker search and the filter each).
- `taps_per_pixel`: a counter, no timing. Worst-case shadow-map taps per pixel for one light of
  each path in the shader this frame draws. On the full shader (`off`), mode 5's sun worst case
  is the 6–8 texel blend band where both kernels run: `search + filter + 2 × sun_taps` (44 at
  Desktop High's default 12/16 fixed kernel and 8 stochastic taps; 30 on the 0.67 Desktop High
  budget's 6/8 fixed kernel and 8 stochastic taps; 36 on Deck's 12/16 + 4); local lights count
  `2 × local_taps`. On a resolved lite tier, `low` reports `{ sun: 1, local: 0 }` and `high`
  reports `{ sun: 4, local: 1 }`.

`render.set_shadow_filter`:

- `mode: 5` turns stochastic PCSS on. `sun_taps` and `local_taps` default to the preset's: 4 on
  Deck and the mobile tiers, 8 elsewhere. The profile's anti-aliasing is ignored when finding the
  preset row (ADR-11831): a Mobile profile runs mode 5 only once TAA is on, so turning TAA on
  first still gives 4 (36 sun and 8 local taps per pixel on the full shader).
- `mode: 3` and `mode: 4` turn it off on a PCSS-lite tier (Desktop High and Ultra), 4 with the
  angular sun penumbra and 3 without.
- `mode: 0`, `1` or `2` turn it off on the tier whose kernel that mode is (Desktop Low and Deck
  draw 2). The kernel itself is the preset's.

Errors (each refused call changes nothing):

- `F0003`: the app has no `RenderSettings` (add `RenderPlugin`).
- `F0002` with `data.reason`:
  - `shadow_filter_mode_unknown`: `mode` is not a whole number in 0..=5.
  - `shadow_filter_mode_unavailable`: a mode 0-4 this tier's kernel does not draw (3 or 4 without
    PCSS-lite; 0-2 other than the tier's own).
  - `shadow_taps_out_of_range`: `sun_taps` or `local_taps` is not a whole number in 1..=16.
  - `shadow_taps_need_mode_5`: tap counts with a mode other than 5.
- Invalid params without a reason: params that are not an object, an unknown field, or no `mode`.

Turning it on with fewer sun taps, and reading the counter back:

```json
{"method": "render.set_shadow_filter", "params": {"mode": 5, "sun_taps": 6}}
{"method": "render.get_shadow_filter", "params": {}}
```

Back to the tier's own kernel on Desktop High:

```json
{"method": "render.set_shadow_filter", "params": {"mode": 3}}
```

To score a live frame against the tracer, use `seeing.reference_trace` and `seeing.compare` as the
[Spec 27 calibration suite](spec27-calibration.md) page describes. Score an accumulated frame: a
single mode 5 frame before its history settles is noisy by design.

## How it works

Per light and pixel, Percentage-Closer Soft Shadows (Fernando 2005; Bavoil 2008):

1. **Blocker search.** `n` taps on a disc (16 sun texels, 32 local texels) read the shadow map
   and average the depths closer than the receiver plane. No blocker means lit.
2. **Penumbra estimate.** The gap between the receiver and the average blocker, times the light's
   size (the sun's angular radius, or the local light's source radius over the tile's depth),
   gives the filter radius in texels. The sun's floor is 1 texel and local lights' 2.5 texels, as
   in mode 3.
3. **Filter.** `n` comparison taps on a disc of that radius (bilinear over the receiver plane for
   the sun), averaged; the sun's result then takes mode 4's angular-size steepening.

The sun runs mode 4's blocker search first (12 taps on a 7-texel disc, the same radius estimate).
Where it finds a blocker and the radius is under 6 texels, the pixel takes mode 4's 16-tap filter
and steepening. At contact that kernel holds still: the search does not turn from frame to frame,
and the filter's turn fades in from the 1-texel floor to 3 texels. A 16-tap kernel a texel wide
needs no temporal averaging, and turning it only adds frame-to-frame change on a moving edge. Every
stochastic sampler tried at contact flickered a few events more than mode 4 under the moving sun
(458 against 446 at the pushed head of ADR-10976), with no gain in width there. Above 8 texels, or
where the fixed search finds nothing (the outer part of a penumbra wider than its disc), the pixel
takes the stochastic search and filter below, which keep the penumbra from clipping at mode 4's
9-texel cap. Local lights always take the stochastic kernel.

Tap `i` of `n` lies on a golden-angle spiral turned by the pixel's first noise number, with its
radial index offset by the second: `r = sqrt((i + u.y) / n)`, `a = (i + u.y) · 2.39996 + 2π u.x`.
Over frames each tap sweeps its own equal-area ring at every angle, so the history converges to
the uniform disc. The filter uses antithetic pairs: each spiral point is followed by its mirror through
the disc center. Its radial indices stay at the equal-area ring centers, and its rotation
is the search rotation plus an irrational offset (sqrt(2) - 1). This cancels each pair's
linear variation across a shadow edge and reduces temporal variance.

The noise is interleaved gradient noise (Jimenez 2014) shifted in pixel space by the
frame's noise index (16 frames). The filter uses this sequence independently of the
profile's blue-noise setting. The temporal AA (Karis 2014) does the averaging. Only frames that
resolve through it run mode 5; the frame tells it from `FrameQuality::stochastic_frame`.

The terrain's own sun shadow (the shared terrain draw) keeps its fixed filter; its local lights
take mode 5 like a mesh does.

Active mode-5 frames keep rendering when the camera and lights hold still (ADR-11223).
The held-screen cache key does not include the two tap budgets, so reusing it could hide
a tap-count edit. This also keeps the temporal shadow estimator running. It can increase
the cost of held views; ordinary presets and the non-TAA mode-4 fallback retain their
existing cache behavior.

## Tests

`crates/regia_render/tests/stochastic_soft_shadows.rs` (lavapipe):

- **`stochastic_pcss_penumbra_rows`.** The spec 27 sun wall at 1, 5 and 20 m from contact, the
  visibility averaged over 32 temporal frames: 5 and 20 m within 20 % of the sun disc's width (the
  tracer samples the same disc), 1 m no wider than mode 4.
- **`stochastic_pcss_converges`.** Frames 25-32 of the temporal AA's output under a fixed camera:
  each pixel's spread under a recorded bound, and the still's grain in the penumbra no more than
  mode 4's.
- **`stochastic_pcss_flicker`.** The moving-sun flicker counter of
  [contact calibration](contact-calibration.md), on the temporal AA's output: no more events than
  mode 4.
- **`stochastic_pcss_non_taa_falls_back`.** With temporal AA off, mode 5 renders mode 4's bytes.
- **`stochastic_shadow_tap_edits_do_not_reuse_the_static_screen`.** Active temporal mode 5
  bypasses held-screen reuse at minimum, default and maximum tap budgets; ordinary presets
  and non-TAA fallback keep their reuse behavior.

`crates/regia_pt/tests/stochastic_pcss_spot.rs` (lavapipe): **`stochastic_pcss_spot_penumbra`**,
a 0.1 m spot source 4 m from a wall and a post 2 m from it. Mode 5's 10-90 % width across the
post's edge is within 25 % of the path tracer's traced sphere spot; mode 3 is printed beside it.

The agent methods' unit tests are in `crates/regia_agent_render/src/shadow_filter.rs`. They cover
preset preservation, the hybrid blend-band sun tap counter (desktop default 44 and 0.67 budget
30), resolved forward-lite tier reporting (desktop preview of Mobile presets vs tile-GPU adapter,
`REGIA_FORWARD_LITE`, `render.set_forward_lite`, and a studio feature forcing the full shader:
`studio_feature_forces_the_full_shader_in_the_shadow_filter_report`), the handheld tap default
when TAA is turned on before mode 5 (`mobile_tap_default_follows_the_tier_when_taa_is_set_first`),
tap limits, and invalid requests. A
public-dispatch get/set/get test verifies reported tap counts and that a refused edit leaves the
state intact.

```sh
cargo test -p regia_render --test stochastic_soft_shadows -- --nocapture --test-threads=1
cargo test -p regia_pt --test stochastic_pcss_spot -- --nocapture
cargo test -p regia_agent_render --lib shadow_filter
```
