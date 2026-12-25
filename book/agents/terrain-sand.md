# Sand slump

Dug sand relaxes to its angle of repose and keeps its mass (ADR-16530). The slide is an integer
Jacobi pass: one truncated flux per axis edge,
`dn * (g - crit) * rate_q16 / (g * 65_536)`. When that quotient is 0 but the slope is still
steeper than repose, the flux is 1 mm toward the lower cell. The edit path uses no
floating-point transcendentals. Heights are written back through `TerrainDeformation`, so the collider, the `RGTD` v1
journal, and a late-join `RGTS` v1 snapshot stay on the same surface.

The agent schema allows one dot. The methods are `terrain.sand_config`, `terrain.sand_relax`,
`terrain.sand_state`, and `terrain.sand_wetness`.

```text
terrain.sand_config { "enabled": false, "dry_repose_tan": 0.675 }
terrain.sand_relax { "center": [0.0, 0.0], "radius_m": 2.0 }
terrain.sand_state {}
terrain.sand_wetness { "moisture": 0.0 }
```

Automatic slump is off until `enabled` is true. A commit that contains a dig or a crater and does
not already queue a slump then appends one. The disc covers every dig and crater, expanded by the
longest runout (`depth * 65_536 / smallest positive tangent`, plus two cells). A wetness mask
whose `width` and `height` match the terrain supplies per-cell moisture. Any other mask is ignored
and the uniform `moisture` on the operation is used. The journal stores that uniform value, not
the mask: replaying a masked slump needs the same mask installed first. A snapshot does not.

Mass is the unweighted sum of sample heights in millimeters. A slump keeps that sum unless a
sample is clamped to the map range or to a cave boundary. The dig itself removes mass; the slump
does not put it back. `mass_error_mm` is `sum(after) - sum(before)` of the slump buffer, and it is
`0` when nothing was clamped.

## terrain.sand_config

Stores the parameters. Omitted fields keep their current values. This call does not move sand.

```json
{
  "enabled": false,
  "dry_repose_tan": 0.675,
  "wet_repose_tan": 0.9,
  "soaked_repose_tan": 0.3375,
  "moisture": 0.0,
  "wet_at": 0.2,
  "soaked_at": 0.84,
  "iterations": 48,
  "rate": 0.2
}
```

`dry_repose_tan`, `wet_repose_tan`, and `soaked_repose_tan` are slopes (`rise / run`), finite and
in `0..64`. `moisture`, `wet_at`, and `soaked_at` are in `0..=1`, and `wet_at` must be less than
or equal to `soaked_at`. `iterations` is an integer in `1..=64`. `rate` is in `0..=1`.

From dry up to `wet_at` the tangent moves from `dry_repose_tan` to `wet_repose_tan`. At `wet_at`
it is `wet_repose_tan`. From there up to `soaked_at` it moves from `wet_repose_tan` to
`soaked_repose_tan`. At and above `soaked_at` it is `soaked_repose_tan`.

Errors: `sand_bad_angle`, `sand_bad_iterations`, `sand_bad_moisture`, `sand_bad_rate`.

## terrain.sand_relax

Opens a circle, submits one slump, and commits it. `center` and `radius_m` are required. Optional
tangents, `moisture`, `wet_at`, `soaked_at`, `iterations`, and `rate` override this call only and
are not stored. `flush_collider` defaults to true. `flush_shore` defaults to false.

```json
{
  "center": [0.0, 0.0],
  "radius_m": 2.0,
  "iterations": 48,
  "flush_collider": true,
  "flush_shore": false
}
```

The result reports `samples_moved`, `mass_error_mm`, `max_axis_drop_mm`, and `iterations_run`.
`mass_error_mm` is `0` when the slump did not clamp a sample.

Errors: `F0003` (no terrain), `deform_tx_open`, `deform_journal_full`, `deform_map_mismatch`,
`sand_bad_angle`, `sand_bad_iterations`, `sand_bad_moisture`, `sand_bad_rate`, `sand_bad_region`.

## terrain.sand_state

Reads the stored parameters, `last_commit_volume`, `mass_error_mm`, `samples_moved`,
`max_axis_drop_mm`, `mask_installed`, `width`, `height`, and `has_terrain`. It does not insert a
controller or a mask. When a `SandSlumpSettings` resource is present it wins over the controller;
otherwise the controller's copy is reported, or the defaults when neither exists.

```json
{}
```

No error codes. The call always succeeds.

## terrain.sand_wetness

`clear` set to true drops the mask and ignores every other field.

```json
{ "clear": true }
```

A full grid installs a mask. `moisture_milli` entries are integers in `0..=1000`, and the array
length must equal `width` times `height` (at most `1024 * 1024` samples). When a terrain exists,
`width` and `height` must match it.

```json
{
  "width": 2,
  "height": 2,
  "moisture_milli": [0, 200, 1000, 1000]
}
```

A rectangle paints into a mask the size of the terrain. Cells outside the rectangle keep the
current uniform `moisture`. All five rectangle fields are required together. This form needs a
terrain (`F0003` when there is none).

```json
{
  "origin_col": 0,
  "origin_row": 0,
  "rect_width": 4,
  "rect_height": 4,
  "rect_moisture": 1.0
}
```

`moisture` alone sets the uniform value and clears the mask.

```json
{ "moisture": 0.2 }
```

If `moisture_milli` and `moisture` are both present, the array wins. An empty object is
`sand_bad_wetness`.

Errors: `F0003`, `sand_bad_moisture`, `sand_bad_wetness`.
