# Beach lab

One pale sand beach that runs the swash strip, a runtime terrain dig, loose pebbles and
driftwood together (ADR-16534). Sea water is 1025 kg/m³. The shot in `samples/beach_lab` looks
from about 50 m at the shoreline.

Methods: `beach_lab.load`, `beach_lab.pebble_cost`, `beach_lab.crater_flood`, `beach_lab.driftwood`.

```text
beach_lab.load
beach_lab.pebble_cost { "count": 100, "steps": 8 }
beach_lab.crater_flood
beach_lab.driftwood
```

Results land on the `BeachLab` resource. `play.expect` and `play.wait_until` read it with
`{ "resource": "BeachLab", "path": "<field>", "op": "eq", "value": ... }`.

## What the scene is

- Sand slopes up toward +Z at about 9%. The albedo is `[0.76, 0.70, 0.58, 1]`.
- A swash strip sits on the beach, open toward the sea.
- A rocky headland block stands at one end of the beach.
- A few pebble spheres and driftwood boxes are drawn in the shot. The physics checks below use
  the sidecar numbers and separated spheres, not those draw meshes.

A deformation whose bounds meet the strip uploads the new bed through `DeformedBed`.
`SwashSim::sync_bed` moves the bed and keeps each cell's water depth.

## Sidecar import

`beach_lab.load` reads the bundled `tincal-physics/1` driftwood and pebble files. Each hull
records a volume and no vertex positions, so the importer builds one sphere of the same volume,

`r = cbrt(3V / 4π)`,

centered on the body origin. Those spheres are a `CookedCollisionSet` (the collision-set format
version is unchanged) and a `Floater` in sea water.

The density comes from the physics sidecar density field by the one rule every reader shares
(`regia_asset::physics_sidecar`): a body with `mass` has the density `mass / volume`, a body
without it has `density` in kg/m³, and a zero, negative or non-finite value is refused. A model
loaded through the normal asset path gets the same density and floats at the same draft. The full
rule is in [Beach contracts](beach-contracts.md#density-to-buoyancy). Unknown fields are ignored.

Some pebble hulls overlap if they are spawned together; the checks assert mass, center
of mass and hull count and do not try to separate them.

## beach_lab.load

No parameters.

```json
{ "driftwood": 6, "pebbles": 12, "sea_density": 1025.0 }
```

`driftwood` and `pebbles` are body counts. `sea_density` is kg/m³.

Error: `beach_lab_import` when a bundled file cannot be read.

## beach_lab.pebble_cost

Times rapier's pipeline step for separated dynamic spheres of density 2650 kg/m³. They start
asleep on a fixed ground. One impulse wakes them. The timed steps come after that wake. `p50_ms`
is the upper median and `p95_ms` is the nearest-rank 95th percentile. These times are
informational. They are not a frame-time gate.

```json
{ "count": 100, "steps": 8 }
```

| Field | Meaning |
|---|---|
| `count` | Required. `100`, `500` or `2000`. |
| `steps` | Timed steps after the wake. Default 8. Range `1..=64`. |

```json
{
  "count": 100,
  "steps": 8,
  "asleep_at_spawn": 100,
  "awake_after_impulse": 100,
  "p50_ms": 0.0,
  "p95_ms": 0.0,
  "ready": true
}
```

The printed line is `beach-lab pebble count=<n> p50_ms=<ms> ms p95_ms=<ms> ms`.

Errors:

- `beach_lab_bad_count`: `count` is missing or not 100, 500 or 2000. Refused before any step.
- `beach_lab_bad_steps`: `steps` is outside `1..=64`.

## beach_lab.crater_flood

Digs a deformation crater beside a swash strip and steps the shallow-water solver so the
adjacent water runs in. No parameters.

Volume across the bed upload stays within a relative error of `1e-7`. Volume across the flood
stays within `1e-4`. The crater cell starts dry, ends deeper than 0.25 m, and the wetness sample
at the center is above 0.

```json
{
  "volume_before_m3": 0.0,
  "volume_after_sync_m3": 0.0,
  "volume_after_m3": 0.0,
  "rel_error": 0.0,
  "sync_rel_error": 0.0,
  "depth_m": 0.0,
  "wetness": 0.0,
  "generation": 1,
  "started_dry": true,
  "flooded": true
}
```

The printed line starts with `beachlab crater volume_before=`.

Error: `beach_lab_flood` when the heightfield, the transaction or the swash configuration fails.

## beach_lab.driftwood

Submerges `driftwood_root_flare_s1` (2 hulls) and `driftwood_limb_fork_s1` (4 hulls). Both are
density 500 kg/m³, so a fully submerged body displaces more than its weight in sea water. The
spheres sit at the origin and the center of mass does not, so buoyancy makes a torque. Four
fixed rotations along that torque lower the center of mass. No parameters.

```json
{
  "floats": true,
  "rolled": true,
  "pieces": [
    {
      "key": "driftwood_root_flare_s1",
      "name_hash": 0,
      "mass_kg": 34.05,
      "hull_count": 2,
      "floats": true,
      "rolled": true,
      "com_y_before": 0.22,
      "com_y_after": 0.20
    }
  ]
}
```

Error: `beach_lab_import` when a bundled file cannot be read or a named piece is missing.

## BeachLab fields

| Path | Set by | Meaning |
|---|---|---|
| `loaded` | `beach_lab.load` | The sidecars were read. |
| `driftwood_count` | `beach_lab.load` | Driftwood body count. |
| `pebble_bodies` | `beach_lab.load` | Pebble body count. |
| `crater_flooded` | `beach_lab.crater_flood` | Volume, depth and wetness checks passed. |
| `crater_depth_m` | `beach_lab.crater_flood` | Water depth in the crater cell, meters. |
| `crater_rel_error` | `beach_lab.crater_flood` | Relative volume error across the flood. |
| `crater_volume_before` | `beach_lab.crater_flood` | Swash volume before the dig, m³. |
| `crater_volume_after` | `beach_lab.crater_flood` | Swash volume after the flood, m³. |
| `wetness` | `beach_lab.crater_flood` | Wetness at the crater center, 0..=1. |
| `driftwood_floats` | `beach_lab.driftwood` | Both named pieces float. |
| `driftwood_rolled` | `beach_lab.driftwood` | Both named pieces rolled toward the center of mass. |
| `pebble_ready` | `beach_lab.pebble_cost` | The run slept, woke, and ordered its percentiles. |
| `pebble_p95_ge_p50` | `beach_lab.pebble_cost` | `p95_ms >= p50_ms`. |
| `pebble_p50_ms` | `beach_lab.pebble_cost` | Upper median step time, milliseconds. |
| `pebble_p95_ms` | `beach_lab.pebble_cost` | 95th percentile step time, milliseconds. |
| `pebble_count` | `beach_lab.pebble_cost` | Sphere count of the last run. |

## Error codes

| Code | When |
|---|---|
| `beach_lab_bad_count` | `beach_lab.pebble_cost`: `count` is missing or not 100, 500 or 2000. |
| `beach_lab_bad_steps` | `beach_lab.pebble_cost`: `steps` is outside 1..=64. |
| `beach_lab_import` | `beach_lab.load` or `beach_lab.driftwood`: a sidecar could not be read, or a named piece is missing. |
| `beach_lab_flood` | `beach_lab.crater_flood`: the heightfield, the transaction or the swash configuration failed. |
