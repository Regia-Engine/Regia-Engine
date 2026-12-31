# Shoreline sand wetness

Pale coral sand, a wet band that dries after the water leaves, black and green rock at the
waterline, and footprint decals. The colour is computed on the CPU and by
`crates/regia_terrain/src/gpu/sand_wet.wgsl`. `terrain.wgsl` samples the merged wetness film
when the beach water level is set and a cover map is installed (ADR-16544).

`terrain.sand_wet` reads the mask. When none is present it inserts the default beach: 32 by
16 cells of 0.25 m. `terrain.sand_wet_step` advances that mask. `terrain.sand_wet_write`
copies a reach stamp. `terrain.sand_shade` samples coral sand or rock. `terrain.sand_footprint`
places one decal.

```json
{"jsonrpc":"2.0","id":1,"method":"terrain.sand_wet_step","params":{"time_s":1}}
```

```text
terrain.sand_wet
terrain.sand_wet_write
terrain.sand_shade { "kind": "sand", "x": 1.0, "z": 1.0 }
terrain.sand_footprint { "x": 1.0, "z": 1.0, "yaw": 0.0 }
```

## Wetness mask

`WetnessMask` stores reach (how far the water covers the cell now, 0 to 1) and displayed
wetness. While reach is positive the displayed value is the reach and the cell's last-wet
time is the step clock. After the water leaves, displayed wetness is `exp(-age / tau_s)`,
clamped to 0..1. The default `tau_s` is 120 seconds. A cell that has never been wet keeps
last-wet at negative infinity and stays dry.

`terrain.wave_wet_step` ([Wave wetness](wave-wet.md)) writes the same displayed film with its own
decay rate and does not read `tau_s`. Drive one mask with one of the two steps: the later call
replaces what the other displayed. Which wetness the terrain shader reads, and what a texture
painted wet does, is in [Beach contracts](beach-contracts.md#wet-sand).

`SwashWetnessWrite` is the seam a shoreline writer fills: `generation`, `wetness` (reach, not
the dried colour) and `last_wet_s`. While that resource is present, `terrain.sand_wet_step`
does not refill from the shore. A new generation copies reach. The same generation leaves
reach in place and still advances drying. When the resource is absent, the shore driver fills
reach from water height plus run-up and clears the applied generation, so a later stamp of
the same generation applies again.

Run-up is Hunt's 1959 relation `R = H * ξ` with `ξ = beach_slope / sqrt(H / L0)`. `L0` comes
from the linear dispersion relation at 1000 m depth. `R` is clamped to 0..=8 metres. A zero
wave height, period or beach slope makes run-up 0, so only ground at or below the still water
is wet. The default beach (wave height 0.6 m, period 8 s, beach slope 0.08) is about 0.62 m.

The Rust grid may be up to 1024 by 1024. An agent array is capped at 65536 samples, so a
write of a full 1024² mask is refused before the handler. `terrain.sand_wet_write` with `{}`
does not create a mask and returns `applied: false`.

## Sand, rock and footprints

Dry coral is linear RGB `(0.58, 0.52, 0.42)`. Moisture darkens it with the Hapke
single-scattering inversion: path 1 at wetness 0, 1.8 at 0.5 and 3.5 at 1. The ripple normal
is analytic: wind along X at wavelength 0.08 m, swash along Z at 0.28 m. The physical slope
is small. Proof images exaggerate it for 8-bit display; `terrain.sand_shade` returns the
physical normal.

Rock soaks from dry `(0.22, 0.20, 0.18)` toward black as wetness rises, and mixes in green
`(0.04, 0.07, 0.03)` inside 0.25 m of the waterline.

`terrain.sand_footprint` spawns a decal through `DecalPool` (capacity 64 when the world has
none). The world decal grid cell is 2 m. The print is an ellipse of half-extents 0.16 m by
0.12 m, darkened by 0.72 and by a further 0.22 times wetness. `{}` places it at `(1, 0, 1)`
with yaw 0 and does not create a mask, so the print is dry. Wetness is the mask sample at
`(x, z)`, or 0 when no mask is present.

## Parameters

`terrain.sand_wet` takes no parameters.

`terrain.sand_wet_step` takes `time_s` (default 1), `water_y`, `ground_y`, `slope`,
`wave_height_m`, `period_s`, `beach_slope`, `tau_s`, `origin_x`, `origin_z`, `cell_m`,
`width` and `depth`. Pass `width` and `depth` together. Changing both to a new size rebuilds
the mask and clears its history. Changing only the origin, the cell size or `tau_s` keeps
the history. `{}` is idempotent on an existing beach.

`terrain.sand_wet_write` takes `generation` (default 0), `wetness`, `last_wet_s` and
`time_s` (default 0). Omit both arrays for a no-op. Pass both, at the same length as the
mask. With no mask, the arrays must be 512 samples or the call does not insert one.

`terrain.sand_shade` takes `x`, `y`, `z`, `kind` (`sand` or `rock`) and `water_y`. `{}`
shades sand at the origin with wetness 0 and does not create a mask.

`terrain.sand_footprint` takes `x`, `y`, `z` and `yaw`.

Numbers that do not fit in a finite `f32` are refused. The dispatcher also refuses
out-of-range numbers before the handler: `time_s` in -1e6..=1e9, `slope` and `beach_slope`
in 0..=2, `wave_height_m` in 0..=20, `period_s` in 0..=60, `tau_s` in 0.001..=1e6,
`cell_m` in 0.01..=100, `width` and `depth` in 1..=1024. `water_y`, `ground_y`, `origin_x`,
`origin_z`, `x`, `y`, `z` and `yaw` are not range-limited.

## Errors

`sand_wet_bad_params`: a setting is non-finite or still unusable inside the dispatcher
range, `width` and `depth` were not passed together, or `kind` is not `sand` or `rock`.

`sand_wet_size`: the grid is empty or oversized, or `wetness` and `last_wet_s` are missing
one side or do not match the mask.

`sand_footprint_no_pool`: a `DecalPool` is already present and its capacity is 0. Omit the
pool and the call creates one.

`terrain.sand_wet` has no method-specific error. A value outside a dispatcher range, a wrong
JSON type, or an unknown parameter is `F0002`.
