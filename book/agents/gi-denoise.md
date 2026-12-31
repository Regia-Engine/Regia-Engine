# GI denoise

A noisy per-pixel GI signal (a screen-space gather, a stochastic probe lookup, later a per-pixel
ray tracer) needs a spatio-temporal filter before it is shown: one sample per pixel has an error
about as large as the signal itself, and it changes every frame. `regia_render::gi_denoise`
is that filter (ADR-864). This page explains what it does, how its quality is scored, and how an
agent checks it with `seeing.gi_denoise_check`.

It ships as a CPU reference (`GiDenoiser`), a GPU twin (`GiDenoiseGpu`, `shaders/gi_denoise.wgsl`)
held to the reference by a test, the scores and the regression scenarios. In the frame,
[ReSTIR GI](restir-gi.md) runs the same shader on its own buffers.

## What the filter does

Three passes per frame, the same on the CPU and the GPU:

1. **Temporal accumulation with history validation.** Each pixel follows its motion vector into
   the previous frame and reads the history there (bilinearly). A history sample is used only if
   its depth is within `depth_tolerance` (10 %) of the pixel's, its normal within
   `normal_tolerance` (cosine 0.9), and it is on screen. Otherwise the pixel starts over: that is
   what keeps a moving object's light from smearing onto the wall it uncovers. The new sample
   blends in with weight `max(1/n, alpha_color)` for `n` frames of history (a running mean while
   young, an exponential average once settled). The first two luminance moments accumulate too.
   **Anti-lag:** per 8×8 square, the mean of this frame's input is compared with the mean of the
   reprojected history. When they differ by more than `antilag_sigma` (5) standard errors of the
   input's mean, the change is the lighting, not noise: the square takes the new frame in with at
   least the relative size of the change and its history is shortened to match. A light that
   quadruples settles in 2 frames instead of 9; on still, unchanging light the squares almost
   never fire.
2. **Variance.** A settled pixel's noise is the variance of its accumulated luminance. A pixel with
   fewer than four frames of history estimates it from its neighbours on the same surface instead.
3. **Edge-avoiding à-trous passes.** Five passes of a 5×5 kernel with tap spacing 1, 2, 4, 8 and
   16 pixels. Each tap is weighted by depth, normal and luminance; the luminance weight is scaled by
   the pixel's standard deviation, so a noisy pixel blurs wide and a converged one keeps its
   edges.

`GiDenoiser::reset` drops the history (call it on a camera cut); a resize drops it too. NaN,
infinite and negative input is treated as 0. Pixels without a surface (depth 0, NaN or infinite)
output 0.

## Surface color: divide first, multiply after

A filter that averages reflected light also averages the texture that light is multiplied by. When
a signal already holds the surface color, give the filter the reflectance as well:

```rust,wrap
# use regia_render::gi_denoise::{GiDenoiseInput, GiDenoiser};
# let mut denoiser: GiDenoiser = todo!();
# let input: GiDenoiseInput = todo!();
# let reflectance: Vec<[f32; 3]> = todo!();
let out = denoiser.denoise_demodulated(&input, &reflectance)?;
```

`reflectance` holds one RGB value per pixel. The filter divides the signal by it, filters the light
alone and multiplies the sharp reflectance back in. Use the diffuse albedo for diffuse light, and
`gi_denoise::demodulate::specular_reflectance(f0, perceptual_roughness, n_dot_v)` for a reflection that already
holds its specular term. On a two-color checker under noisy constant light the output keeps at
least 95 % of the checker's contrast.

- Both directions use the reflectance raised to `REFLECTANCE_FLOOR` (0.001) per channel, so black
  and metal surfaces stay finite.
- A channel the surface does not reflect carries no light to divide out. It reads as unlit, and
  neighbors on the same plane average that darkness in, as they would without the division.
- `GiDenoiser::denoise` and `GiDenoiseGpu::denoise` never divide, and their output is unchanged.
- Going from one mode to the other drops the history: the two hold different quantities.

Do not pass a reflectance for a signal that is light alone; that would add the texture to it.
`seeing.gi_denoise_check` returns `signals`, the list of what each signal of the renderer holds:

| Signal | Holds | Divided | [History confidence](#history-confidence) |
|---|---|---|---|
| `restir_gi` | light arriving at the surface | no | yes |
| `probe_gi` | irradiance stored in world probes | no | no |
| `screen_space_gi` | light gathered for a constant nominal albedo | no | no |
| `ray_traced_reflections` | reflected light before the specular term | no | no |
| `screen_space_reflections` | reflected light and coverage before the specular term | no | no |
| `path_traced_indirect` | light leaving the surface, with the first hit's albedo | yes | yes |

The signals drawn in the frame are all light alone: the forward pass or the composite applies the
surface color after the filter.

## Seeing every stage: the debug grid

`GiDenoiser::denoise_stages(..)?.1.grid(&settings)` and `GiDenoiseGpu::denoise_with_grid` return an
image of the denoiser's stages, four tiles per row in the order they run, with a name and a
rectangle per tile:

| Tile | Shows |
|---|---|
| raw | the input as the filter received it |
| demodulated | the input after the division; the same as raw for a signal without surface color |
| history | frames of history: red for one, green at `max_history`, black without a surface |
| variance | the standard deviation relative to the pixel's own luminance, black 0 to white 1 |
| pass 1 … pass n | the signal after each à-trous pass (`atrous_iterations`) |
| output | the result |
| confidence | only with [history confidence](#history-confidence) on: red where the history restarts (0), green where it is kept (1) |

`denoise_retraced_stages` and `denoise_retraced_with_grid` are the same calls for a frame with
retraced samples. The grid belongs to the standalone denoiser: ReSTIR GI's compact denoiser
(ADR-10164) reuses its buffers between passes, so no frame debug view shows its stages.

## History confidence

The squares of step 1 and the short average both judge a change from the noisy color, so a change
smaller than the noise is found late, and the old light stays as a trail. History confidence asks
the scene instead. Each frame, one pixel in every 5×5 cell takes the sample it used in the
previous frame and traces it again in the current scene, with the same random numbers. Nothing
but the scene can make the two results differ:

1. **Difference.** `|new − old| / max(new, old)` of the two luminances, per cell. A cell that
   could not trace (no surface, off screen) takes the largest difference of its neighbors on the
   same surface.
2. **Filter.** `confidence_passes` passes of a 5×5 kernel over the cells, stopping at depth and
   normal edges.
3. **Confidence.** `1 − clamp(confidence_sensitivity × difference, 0, 1)`: 1 keeps the history, 0
   restarts it.
4. **History length.** The temporal blend multiplies each pixel's history length by
   `mix(confidence, 1, 1 / (1 + length))` (never below one frame) before it blends, so a long
   history under changed light is cut and a short one is left to grow.

The retrace costs at most one ray path per cell: `ceil(width / 5) × ceil(height / 5)` a frame.
The color-based detectors stay on beside it, and are the only method for a signal that cannot
trace a previous sample again.

| Setting | Default | Meaning |
|---|---|---|
| `confidence` | `false` | the switch; off, the filter's output is bit-identical to a build without it |
| `confidence_divisor` | 5 | cell side in pixels (2–16) |
| `confidence_passes` | 2 | 5×5 passes over the cells (0–6) |
| `confidence_sensitivity` | 4 | confidence lost per unit of relative difference (above 0) |

The switch is off by default everywhere: in the standalone denoiser, in ReSTIR GI and in every
render profile. See the [frame controls and GPU timing](restir-gi.md#history-confidence).

Where the confidence is below 1, the denoiser still estimates young histories from the full 7×7
neighborhood and filters color with all 25 taps at each wavelet level. Below a spacing of eight
pixels it prefilters the variance there with a center sample and four axial neighbors from the same
surface; at wider spacings it uses the variance already propagated from the previous level. Every
other pixel keeps the full 3×3 prefilter, so a frame in which no retraced sample disagrees with the
history is identical to the frame without confidence (ADR-17127).

| Signal | Applies | Why |
|---|---|---|
| `restir_gi` | yes | the reservoir stores the sample path, so the previous sample is traced again as it was |
| `path_traced_indirect` | yes | a frame traced again with the previous seed repeats every sample |
| `probe_gi` | no | the probes hold no per-pixel sample to trace again; their own blend over time stays |
| `screen_space_gi`, `screen_space_reflections` | no | gathered from the screen without ray tracing; their own temporal pass stays |
| `ray_traced_reflections` | no | filtered by its own temporal passes, not the shared denoiser |

The ray traced sun shadow has no history to shorten (it is traced fresh every frame), so the
method has nothing to do there.

In the frame, turn it on for ReSTIR GI with `render.set_restir_gi {"confidence": true}`
([ReSTIR GI](restir-gi.md)); the counters `retrace_rays`, `retrace_samples` and `retrace_changed`
then show its work.

Score it on the synthetic scenarios, where every sample can be repeated exactly:

```json
{"method": "seeing.gi_denoise_check", "params": {"scenario": "light_step", "signal": "restir_gi", "settings": {"confidence": true}}}
```

Each scenario then reports `mean_confidence` (1 on a still scene), `retraces` (samples traced
again, all frames) and `settle_frames`; with `"backend": "gpu"` also `gpu_ms` and
`confidence_gpu_ms`. Run the same call without `settings` to see the lag it removes.

In code, a caller with its own tracer gives the retraced samples with the frame:

```rust,wrap
# use regia_render::gi_denoise::confidence::confidence_cells;
# use regia_render::gi_denoise::{
#     GiConfidence, GiDenoiseInput, GiDenoiseSettings, GiDenoiser, GiRetraceSample,
# };
# let mut denoiser: GiDenoiser = todo!();
# let input: GiDenoiseInput = todo!();
# let settings: GiDenoiseSettings = todo!();
# let (width, height): (u32, u32) = todo!();
# let (cell, pixel): (usize, [u32; 2]) = todo!();
# let (stored_radiance, retraced_radiance): ([f32; 3], [f32; 3]) = todo!();
// One entry per cell, row-major; `GiRetraceSample::NONE` for a cell that traced nothing.
let (cols, rows) = confidence_cells(width, height, settings.confidence_divisor);
let mut retrace = vec![GiRetraceSample::NONE; (cols * rows) as usize];
retrace[cell] = GiRetraceSample::new(pixel, stored_radiance, retraced_radiance);
let out = denoiser.denoise_retraced(&input, None, &retrace)?;
let mean = denoiser.confidence().map(GiConfidence::mean);
```

`gi_denoise::confidence::retrace_pixel(cell, frame, divisor, width, height)` picks the pixel of a
cell for a frame, a different one every frame; `retrace_budget` gives the ray bound. The first
frame after a reset has no previous sample: pass all `NONE`.

## Scoring: the synthetic scenarios

The scores need a ground truth, so the regression tests and the agent method use deterministic
synthetic sequences (`gi_denoise::scenario`): a wall with a smooth light gradient and a hard
shadow band, a floor with a 90° crease, and a bright box in front at half the depth. The noisy
input is the truth times unit exponential noise per pixel (one path-traced bounce sample has about
this spread). Every run is bit-reproducible.

| Scenario | What moves | What it checks |
|---|---|---|
| `static` | nothing | convergence, flicker, bias, leak |
| `pan` | the camera, `pan_px` per frame | reprojection; a new column enters every frame |
| `disocclusion` | the box, `box_speed` per frame | history rejection behind the box |
| `light_step` | the light: 25 % → 100 % at `step_frame` | lag |
| `moving_shadow` | the shadow band sweeps at `shadow_speed` per frame (no box) | trail/lead by age, still error, reference-differenced flicker |

The scores, all relative to the truth's mean luminance:

| Score | Meaning | Good |
|---|---|---|
| `rel_rmse` (`raw_rel_rmse`) | RMS error against the truth after (before) filtering | low; `noise_reduction` = raw / filtered |
| `max_rel_rmse` | the worst scored frame | low |
| `flicker` (`raw_flicker`) | mean frame-to-frame change, read through the motion vectors | near 0 on a still view |
| `bias` | mean output / mean truth − 1 | near 0; the luminance weight makes it slightly negative |
| `edge_leak` | the box band's mean output at `box_irradiance` minus the same run at `box_irradiance / 8`, divided by the band's truth luminance | 0: no light crosses the depth edge |
| `shadow_edge_error` | mean absolute error within 2 px of a shadow edge | low; compare `raw_shadow_edge_error` |
| `disoccluded_rel_rmse` | error on pixels with no history this frame | low (spatial filter only) |
| `lag_frames` | frames after the light change until the mean is within 10 % | small |
| `moving_shadow_trail` | `moving_shadow`: relative mean error of lit pixels by frames since they lit (age 0 = this frame) | low; the short-average detector (below) lowers the later ages |
| `moving_shadow_lead` | the same for pixels newly shadowed | low |
| `moving_shadow_still` | `moving_shadow`: relative error of interior pixels unchanged for 10 frames | as low as `static` |
| `moving_shadow_flicker` | `moving_shadow`: `mean(|Δout − Δref|) / mean(ref)` (the truth's own change cancels) | near 0 |
| `mean_history` | average history length | near `max_history` on a still view |

At the default settings (64×48, one sample per pixel): `static` 1.27 → 0.076 error and 1.0 →
0.012 flicker, bias −1.5 %, leak 0; `pan` 0.14 (worst frame 0.17); disoccluded pixels 0.25;
`light_step` lag 2 frames (9 with `antilag_sigma` 0); `moving_shadow` 1.14 → 0.24 (about 4.7×,
less than the 5× of a still scene because the residual is the shadow's trail) with still-interior
error 0.077. The tests in `crates/regia_render/tests/gi_denoise.rs` hold these
with margin.

## `seeing.gi_denoise_check`

```json
{"method": "seeing.gi_denoise_check", "params": {}}
```

runs all five scenarios at the defaults. Parameters, all optional:

- `scenario`: `"static"`, `"pan"`, `"disocclusion"`, `"light_step"`, `"moving_shadow"`, `"all"`
  (default), or an array of them.
- `signal`: one of the `signals` names. It labels the run with the renderer signal it stands for;
  with `settings.confidence` on, a signal that cannot retrace is refused with
  `gi_confidence_unsupported`.
- `settings`: any of `alpha_color`, `alpha_moments`, `max_history`, `depth_tolerance`,
  `normal_tolerance`, `atrous_iterations` (0–6), `sigma_depth`, `depth_epsilon`, `sigma_normal`,
  `sigma_luminance`, `variance_radius` (0–4), `spatial_variance_frames`,
  `history_from_first_pass`, `antilag_sigma` (0 turns anti-lag off), `antilag_block` (2–32), and
  the short-average change detector `fast_frames` (0 turns it off, the default; 3 is the measured
  operating point), `fast_band` (default 3 standard errors), `fast_floor` (default 0.05),
  `fast_restart` (default 1), and [history confidence](#history-confidence): `confidence`,
  `confidence_divisor` (2–16), `confidence_passes` (0–6), `confidence_sensitivity`. Unset fields keep the defaults; the result echoes the settings used.
- `backend`: `"cpu"` (default, the reference) or `"gpu"` (the compute twin on the app's render
  device, so the scores are the target GPU's own; it blocks on one readback per frame, so do not
  run it during a hitch measurement).
- `width` (16–512), `height` (12–512), `frames`, `warmup`, `spp` (1–64), `seed`, `pan_px`,
  `box_speed`, `step_frame`, `shadow_speed`, `box_irradiance`: scenario overrides. `width × height × frames` is
  capped at 1 048 576 (the call runs on the app's thread).
- `blue_noise`: `true` draws the scenario's noise from the [spatiotemporal blue-noise
  table](blue-noise.md) instead of the hash.

The result is `{ backend, settings, signal, scenarios: [...], signals: [...], note }` with one entry per
scenario carrying the scores above. `signals` has one `{ name, holds, surface_color, demodulation,
filter, confidence, confidence_note }` per GI or reflection signal: `surface_color` says whether the
surface's color is multiplied in, `demodulation` whether it is divided out before the filter,
`confidence` whether history confidence applies and `confidence_note` why. `signal` echoes the
parameter (null without it).

Each scenario also carries:

| Key | Meaning |
|---|---|
| `settle_frames` | `light_step`: frames after the step until the mean error is under 10 % of the step's size (null: never) |
| `mean_confidence` | mean history confidence over the scored frames; null with `confidence` off |
| `retraces` | samples traced again, all frames; 0 with `confidence` off |
| `gpu_ms` | `backend: "gpu"`: mean GPU time of a frame's passes other than the confidence ones; null on the CPU or without timestamp queries |
| `confidence_gpu_ms` | `backend: "gpu"`: mean GPU time of a frame's confidence passes; null when none was measured |

Try a change before coding it: compare `flicker` and `lag_frames` with
`{"settings": {"alpha_color": 0.1, "alpha_moments": 0.1, "antilag_sigma": 0}}` against
`{"settings": {"antilag_sigma": 0}}` (flicker halves, lag doubles from 9 to 19 frames); with
anti-lag on, both follow the light step in 2 frames. A filter change that raises `edge_leak` above zero or `shadow_edge_error` well above
the defaults is a regression even if `rel_rmse` drops.

### Error codes

In `error.data.error_code` (the JSON-RPC error is `F0002`, invalid parameters):

| Code | When |
|---|---|
| `gi_denoise_unknown_scenario` | `scenario` names no scenario |
| `gi_denoise_unknown_setting` | `settings` has a key the filter does not know |
| `gi_denoise_invalid_setting` | a setting or scenario field is out of range; the message names it |
| `gi_denoise_too_large` | `width × height × frames` above 1 048 576 |
| `gi_denoise_gpu` | `backend: "gpu"` in an app without a render device (JSON-RPC `F0003`), or the GPU run failed |
| `gi_confidence_unsupported` | `settings.confidence` is on and `signal` names a signal that cannot trace a previous sample again; also `render.set_restir_gi {"confidence": true}` on a device without ray queries |

The Rust API returns the same codes from `GiDenoiseError::code()`, plus
`gi_denoise_size_mismatch` (an input buffer or the reflectance is not `width × height` long),
`gi_denoise_empty_frame` (a zero-sized frame).

## GPU and CPU

`GiDenoiseGpu::denoise` takes the same input as `GiDenoiser::denoise` and returns the same output.
It uploads the frame, runs the passes in one compute pass, and reads the result back (blocking);
the history stays on the GPU. It holds 176 bytes per pixel and 16 bytes per 2×2 anti-lag
square (`GiDenoiseGpu::gpu_bytes`: input, history, temporal and the two ping-pong buffers, one
`vec4` for each 2×2 square). A 64×48 frame is 552 960 bytes. While history confidence is on it
holds 48 bytes more per 5×5 cell.
`crates/regia_render/tests/gi_denoise_gpu.rs` runs both on every scenario and requires the GPU
to stay within 0.1 % mean and 2 % per pixel of the CPU (the drivers' `exp` and `pow` differ in
the last bits), with identical history lengths. Those runs turn anti-lag off: it is a threshold
test, and GPU division and square root are not correctly rounded, so a square exactly at the
threshold may decide differently. A separate clean light step checks anti-lag itself. The dividing
mode and the grid are held to the CPU the same way; history confidence is held to 1/255 per cell
(`cpu_and_gpu_confidence_agree`). The reflectance travels in unused lanes of the
input buffer, so the mode needs no more memory; the grid adds 16 bytes per pixel while it is drawn.

## Path-traced check

`crates/regia_pt/tests/gi_denoise_reference.rs` feeds sixteen one-sample path-traced frames of
the Cornell box (indirect diffuse, with the first-hit albedo as the reflectance) through the CPU
denoiser and compares the result with a 512-sample trace. It needs a GPU (the path tracer) and prints the raw,
plain-average and denoised errors, the bias and the flicker.
