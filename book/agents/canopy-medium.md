# Far-field canopy density clipmap (agents)

The canopy medium (ADR-16450, Addendum B of ADR-16382) models forest canopies past the sun shadow
cascades and dynamic GI probes as a camera-centered toroidal leaf-area density clipmap.

## Overview

- **Clipmap geometry:** Level 0 is `128 × 32 × 128` voxels at `4 m` (`512 m × 128 m × 512 m`);
  level 1 is `128 × 32 × 128` at `16 m` (`2 048 m × 512 m × 2 048 m`).
- **Fill (`canopy_medium.fill`):** Resident voxel far proxies (HLOD scatter voxels and registered
  `CanopyProxyInstance` entries) invert turbid opacity `alpha = 1 - exp(-0.5 L)` to leaf area and
  splat into the dirty toroidal slabs (`Rgba8Unorm`, `RGB` leaf albedo, `A` square-root encoded
  leaf area density).
- **Derive (`canopy_medium.derive`):** Exact 3D DDA integrates Beer–Lambert sun transmittance `T`
  (`G = 0.5`) and six cosine-weighted upward sky-visibility cones `V` into `Rg8Unorm`, plus a
  per-column `128 × 128` `Rgba8Unorm` map storing mean leaf albedo `rho_leaf` and canopy-top sun
  transmittance `T_top`. Full rebuilds (camera cut or quantized sun step) spread over 8 frames.
- **Apply:** Terrain (`terrain.wgsl`), grass, impostors, voxel proxies, and meshes
  (`lab_forward.wgsl`) sample the clipmap past the last sun cascade (convex blend over the last
  cascade's fade band) using continuous camera-eye radial distance fades (`C^2` quintic
  smootherstep across level 0→1 and the outer rim so sliding never pops) and apply
  `V * E_sky + (1 - V) * rho_leaf * (E_sun * sin(el) * T_top + E_sky) / pi` weighted by
  `max(1 - probe_a, canopy_far_w)` so sky occlusion and canopy bounce engage in lockstep with
  far sun transmittance past the cascades while leaving near cascade + probe regions untouched
  (ADR-16526). Coarse 16 m level-1 splats apply a leaf-area-conserving horizontal prefilter during
  fill to eliminate diagonal clearing stair-steps.
- **Tiers and defaults:** Off by default until look sign-off so frames stay bit-identical. When
  enabled, Desktop High/Ultra/Cinematic use 2 levels (~6.4 MiB) and Desktop Low/Deck use 1 level
  (16 m level 1 only, ~3.3 MiB). Mobile tiers stay off.

## Agent protocol

### `render.canopy_medium`

Read-only (`Permission::Read`). Reports the active canopy medium state on `RuntimeRenderer`:

```json
{
  "enabled": true,
  "levels": 2,
  "bytes": 6717440,
  "slabs_filled_this_frame": 0,
  "last_rebuild": "init",
  "last_rebuild_frame": 1,
  "rebuild_remaining_frames": 0,
  "proxies": 16,
  "fill_ms": 0.01,
  "derive_ms": 0.04
}
```

### `render.set_canopy_medium`

Mutating (`Permission::EditScene`). Enables or disables the canopy medium and/or selects its active
level count (`0`, `1`, or `2`). At least one of `enabled` or `levels` is required.

- `enabled` (boolean, optional): master switch. Setting `true` while `levels` is `0` restores `2`.
- `levels` (integer `0..=2`, optional): `0` disables, `1` keeps the 16 m level (~3.3 MiB), `2`
  keeps both 4 m and 16 m levels (~6.4 MiB).

Returns `{ before, after }`, each holding `{ enabled, levels, active_levels, bytes }`.

### Error codes

- `canopy_medium_renderer_missing` (`NOT_FOUND`): the app has no `RuntimeRenderer` resource.
- `canopy_medium_bad_params` (`INVALID_PARAMS`): params are not an object, neither `enabled` nor
  `levels` was supplied, `enabled` is not a boolean, or `levels` is outside `0..=2`.

## Checks

- `cargo test -p regia_render --lib canopy_medium`
- `cargo test -p regia_terrain --lib terrain_canopy_medium_lookup_matches_the_engine`
- `cargo test -p regia_agent_render --lib canopy_medium`

## Example calls

```text
render.canopy_medium {}
render.set_canopy_medium {"enabled": true, "levels": 2}
render.set_canopy_medium {"enabled": true, "levels": 1}
render.set_canopy_medium {"enabled": false}
```
