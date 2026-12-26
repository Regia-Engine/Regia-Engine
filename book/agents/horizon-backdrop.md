# Horizon backdrop

The horizon backdrop draws the world past the last streaming ring (ADR-16492). A bake from the
center of the camera's world cell stores an unlit cylindrical strip: albedo, normal, depth,
height and coverage. Each frame relights that strip with the current sun, sky and fog, so the
picture follows the time of day without a new bake.

The strip is drawn after the sky and before translucency, on single-sample frames. Its clip
depth is just in front of the far plane, so it covers only pixels the scene left clear. A
smoothstep seam centered on radius `R` fades the strip in across `seam_band_m`. At `R` the
weight is one half. Pixels inside the band whose live depth is still close stay with the live
geometry.

## Quality

`HorizonMode::Auto` is on for Medium, High and Ultra. It is off for Low, VeryLow, MobileLow,
MobileHigh and Deck unless `measured_cheap` is set. On Android it stays off unless
`measured_cheap` is set or the mode is `On`. `Off` never draws and spends no bake rays.

## Bake

One tick traces at most `rays_per_step` texels. The shown strip stays until the new bake
finishes. Leaving the cell, plus `hysteresis_m` past its border, starts the next bake. A
request during a bake does not move that bake's cursor.

The host attaches the published strip with
`TerrainSharedDraw::attach_horizon`. Without that call the agent methods and the CPU bake
still run, and the frame draws nothing.

HLOD proxies in the strip are bounding spheres with a flat albedo. Scatter impostors are
vertical cards facing the bake center. They are not a resample of the impostor atlas. A height
grid marches at the sample spacing for at most 64 steps.

## Agent methods

```text
world.horizon_status
world.horizon_rebake { "camera": [0.0, 2.0, 0.0] }
```

### `world.horizon_status`

Read. Not mutating. No parameters.

Returns `enabled`, `mode`, `tier`, `state`, `cell`, `center`, `generation`, `columns`, `rows`,
`baked_texels`, `rays_per_step`, `radius_m`, `seam_band_m` and `measured_cheap`.

`state` is `idle`, `baking` or `ready`. `generation` is the strip on screen (0 before the
first bake finishes). `center` is that strip's center, or the cell center of the last eye
when nothing is shown yet.

When `TerrainPlugin` is not installed the same keys come back with `enabled` false and
`state` `absent`.

### `world.horizon_rebake`

Play. Mutating.

`camera` is optional: an array of three finite numbers, the eye in meters. When it is set,
one tick runs from that eye. Other keys are ignored.

Returns `generation` and `state`. `generation` is the bake the request will publish, which
can be ahead of the strip `world.horizon_status` still shows.

A missing runtime is `F0003` (`not_found`), with the hint to add `TerrainPlugin`. A `camera`
that is not an array of three numbers, or that holds a non-finite value, is `F0002`
(`invalid_params`).
