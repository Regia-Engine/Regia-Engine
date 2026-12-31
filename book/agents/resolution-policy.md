# Resolution policy and the Apple probe budget

One function, `regia_render::resolution_policy::decide`, picks the internal resolution (ADR-16436).
The same frame can also cap how many irradiance probes are traced (ADR-16455). Desktop High's
authored `render_scale` of 1.0 is not an explicit scale: a window whose backing scale is above 1
renders at `1/S` of the physical size unless a profile, a user setting or an agent set a scale.

## Who wins

The decision reads, in this order:

1. An agent scale (`render.set_profile` `render_scale`), including 1.0. Clamped to 0.05..=1.
   A non-finite value or a value that is not above 0 is unset.
2. A user scale (the graphics setting `render_scale`), including 1.0. Clamped to 0.25..=1.
3. The profile, when `render_scale` is below 1 or an upscale-quality mode is set. The permille
   already stored on the frame is kept. Temporal reconstruction is not forced.
   On a Mac with an Apple GPU the exact scales of the Low and Medium tiers (0.75 and 0.67) do not
   count when `1/S` is smaller: item 4 decides, so those tiers never draw more than one pixel per
   point by default (ADR-16858). Set a user or agent scale to draw more.
4. The window backing scale, when it is above 1. The scale is `1/S` (clamped to 0.05..=1).
   Reconstruction with TAAU is turned on only when the profile's anti-aliasing is temporal.
   FXAA and SMAA do not gain TAAU.
5. Otherwise the physical size, with the profile's authored permille.

An explicit 1.0 from the agent or the user stays at the physical size on a Retina window. A
backing scale of 1, a missing window, or a non-finite scale leaves the reason `native`.

The internal size is `round(physical * scale)`, at least 1 pixel on each axis. A zero output
width or height stays 0 by 0. Permille is `round(scale * 1000)` clamped to 50..=1000, so a
backing scale of 2 is 500 permille (half the physical size).

Resize and scale-factor events for the primary window replace that window's size and scale for
the frame they arrive. A later frame reads the window component again.

## Where it is reported

`render.get_profile` adds `resolution`. It is null until a frame has decided a size. The object is:

| Field | Meaning |
|---|---|
| `output_width`, `output_height` | Physical output, px. |
| `internal_width`, `internal_height` | Size the policy chose, px. |
| `scale` | Linear scale (`permille / 1000`). |
| `permille` | Thousandths of the output. |
| `backing_scale` | The scale the decision used (1 when none applied). |
| `reason` | `native`, `profile`, `user`, `agent` or `backing_scale`. |
| `reconstruct_taau` | True only when the backing-scale cut turned TAAU on. |

`telemetry.live` adds `internal_width`, `internal_height` and `resolution_reason` from the last
drawn view (`FrameExtent`). Those are null before a frame has drawn. The drawn internal size can
differ from the policy size when the post stack and TAAU are both off: the frame then stays at
the output size and logs that the scale was not applied.

`render.set_profile` stores `render_scale` on the agent override, not on the profile. `null`
clears it. Omitting the key leaves it. A number outside 0.05..=1 is `invalid_params`. With
`render_scale` or `probe_updates_per_frame` set, `preset` is optional. The result adds
`resolution_overrides` with the stored agent scale and the stored probe budget.

## Probe updates on an Apple GPU

The probe field is world-space. Half internal resolution does not shrink the probe update.
Desktop High traces four cascades of 20×12×20 probes, 64 rays each, a settled probe of the
finest cascade every 8 frames, and no young-probe cap. A probe under 16 updates is due every
frame while that cap is off, so a moving camera keeps a large young set in the trace.

`render.get_profile` reports `probe_updates_per_frame`:

- `null` (the default): on an Apple GPU (a Metal backend or PCI vendor `0x106B`) the settled
  divisor rises so Desktop High traces at most 192 settled probes a frame (divisor 47 on that
  grid). When the authored young budget is off, at most 256 young probes are traced through the
  existing young-probe select. A tier whose authored divisor is already slower keeps it
  (Desktop Low stays at 64). Any other GPU keeps the authored cadence, and the shader path is
  the one it had before.
- `0`: the authored cadence on every GPU.
- a positive integer: that many settled probes per frame on every GPU. The young-probe select
  stays as the tier authored it.

`render.set_profile` takes `probe_updates_per_frame` as an integer >= 0, or `null` to clear it.
Omitting the key leaves it. A non-integer is `invalid_params`. The budget is not a field of the
probe settings, so a discrete GPU with no budget keeps Desktop High's look. On an Apple GPU the
probes converge more slowly while the camera moves.

## Measuring it

The showcase reads these process variables once. Unset, they leave the profile alone.

| Variable | Meaning |
|---|---|
| `REGIA_MEASURE_RENDER_SCALE` | User scale, 0.25..=1. Wins over the backing scale. Also written onto the profile, and clears an upscale-quality mode. |
| `REGIA_MEASURE_BACKING_SCALE` | Backing scale for a draw that has no window, 1..=8. `2` is the Retina row: internal size is half the physical size and TAAU reconstructs when the profile's anti-aliasing is temporal. Not written onto the profile. |
| `REGIA_MEASURE_GI=off` | Ambient lighting. Screen-space GI and probe GI are off, so the frame-time delta is the GI cost. |
| `REGIA_MEASURE_OFFSCREEN=WxH` | Draw that many physical pixels with no window (`RuntimeRenderer::render_window_views_offscreen`). |

An offscreen run has no OS window, so the Retina row sets `REGIA_MEASURE_BACKING_SCALE=2`.
A windowed run uses the window's backing scale and does not need that variable.

```sh
REGIA_MEASURE_OFFSCREEN=2560x1440 REGIA_MEASURE_BACKING_SCALE=2 \
  REGIA_MEASURE_WARMUP=60 REGIA_MEASURE_FRAMES=300 \
  ./target/release/showcase samples/showcase/example_scene --gpu-timing --exit-after-frames 360
```

Exit 2 is a bad value. Exit 4 is a missing device or a failed draw.
