# Sparse density volumes

Phase A provides immutable, world-aligned fields in memory. No `.svol` file family is introduced.
Each CPU field has 8³ core voxels per nonempty brick and a dense brick index. GPU upload generates
a one-voxel apron for each 10³ atlas brick from neighboring cores. Values
are extinction in 1/m and RGB emission per meter, in scene-linear units. Coordinates passed to
`SparseVolume::sample` are voxel coordinates; `march` accepts world coordinates and meters.

| Method | Parameters | Result |
|---|---|---|
| `render.volumes` | none | `{ count, bricks, bytes, march_ms, steps, shadow_res }` |
| `scene.volume_from_fluid` | `fluid_entity`, `frame` | `{ entity, fluid_entity, frame, liquid_particles, total_density, bricks, bytes }` |
| `render.set_volume_quality` | `steps?`, `shadow_res?` | The updated `render.volumes` result. |

`fluid_entity` is the simulation id from `fluid.create`. Bake it with `fluid.bake` first. `frame`
is zero-based. Conversion makes a scene entity carrying `SparseVolumeInstance`; remove it with
`scene.despawn`. Its field uses the solver's original bounds and cell size and deposits 1/8 unit of
density per liquid particle. Whitewater is excluded. This is a visualization of liquid occupancy,
not a smoke temperature reconstruction. There are at most 16 volume entities through this method.

`steps` is 1..8192 (default 512), `shadow_res` is 1..64 (default 16). Invalid requests leave quality
unchanged. `bytes` counts CPU index and occupied core payload, excluding GPU aprons; shared fields are
counted for each entity. GPU atlas aprons/padding and the shadow/ambient textures are additional allocations.
`march_ms` is the last available GPU timestamp of the march passes, excluding coarse sun shadows. It is null before a delayed sample is ready, without a runtime renderer, or without timestamp support; null is not zero milliseconds.

From Rust, build a `SparseVolume` with `from_dense`, `from_temperature` or conservative `from_points`, share it in an
`Arc` and spawn `SparseVolumeInstance`. `extract_frame` copies the instances and quality into
`ExtractedFrame`; hosts drawing extracted frames must synchronize view tables or call
`set_sparse_volumes` before drawing. Fields are world aligned; an entity Transform does not move them.
Inputs have 1..256 samples per axis and at most 256³ total samples. Zero is the exterior value.

The current frame path draws a premultiplied HDR march after the outdoor atmosphere, cloud and fog
passes (`record_outdoor`), with cached coarse sun transmittance (re-dispatched only when sun
direction, sun illuminance or the field changes), HG single scattering, emission, and a cached,
double-buffered 8³ spatial sampling of the CPU probe field (six cardinal directions averaged, flat
ambient fallback, rebuilt only when the GI field, flat ambient or volume changes). It runs on
single-sample linear HDR frames. Empty lists add no GPU work.
A field whose padded atlas exceeds the device's 3D texture limit is skipped with a warning;
`render.volumes` still counts its CPU data.
Disjoint fields draw back to front by bound center; fields with the same center (for example two
entities sharing one field) draw in entity-id order, so captures do not depend on archetype order.
Intersecting fields and transparent surfaces
are an approximation: volumes composite over the shaded and fogged plate using opaque scene depth.
The one-ray validation entry uses the exact frame shader integrator and its coarse shadow for
transmittance and radiance AOVs; it is sun-only and binds an explicitly written zero ambient grid.
Animation and saved/imported assets belong to later phases.

## Verify

```text
fluid.create { "preset": "dam_break", "particle_cap": 1000 }
fluid.step { "id": 1, "steps": 1 }
fluid.bake { "id": 1, "steps": 1 }
scene.volume_from_fluid { "fluid_entity": 1, "frame": 0 }
render.volumes {}
render.set_volume_quality { "steps": 256, "shadow_res": 16 }
```

`total_density` should equal `liquid_particles / 8` within 0.1%. The CPU mirror reports occupied
brick visits, skipped empty bricks and field evaluations. The PT reference traces the identical
trilinear field with independently sampled GPU ratio tracking. Its sun-only AOV delta-tracks the
first scattering event and ratio-tracks the sun shadow. The smoke-ball test checks the frame shader
AOV's sun in-scatter against the PT reference within 0.15 stops (including coarse-shadow
interpolation) and prints the fixed-step CPU mirror alongside them. No golden images are needed.
Run `cargo run -p regia_render --example sparse_volume_bench` for a fixed 24-frame, 256³-equivalent
1440p card measurement. It prints the last completed GPU march sample; it has no timing assertion.

## Errors

Handler errors use `F0002` with a lowercase `data.reason`. The dispatcher can also reject contract
limits with `F0002`, or scene mutations without permission with `F0012`, using the common protocol
envelope.

| Reason | Meaning |
|---|---|
| `volume_bad_param` | Missing, noninteger or out-of-range id, frame or quality. |
| `volume_bad_dimensions` | Zero/oversized dimensions or too many samples. |
| `volume_bad_bounds` | Nonfinite origin, nonpositive/nonfinite cell size or overflowed bounds. |
| `volume_bad_field` | Bad length, negative or nonfinite density, emission or mass. |
| `volume_bad_point` | Particle outside the original domain or nonfinite particle position. |
| `volume_limit` | Already 16 volume entities. |
| `volume_fluid_not_found` | No simulation with that id. |
| `volume_no_bake` | No cache from `fluid.bake`. |
| `fluidcache_no_frame` | Baked frame index out of range. |
| `fluidcache_truncated`, `fluidcache_bad_magic`, `fluidcache_bad_version`, `fluidcache_too_large`, `fluidcache_corrupt` | The baked cache failed its existing reader checks; see [fluid](fluid.md). |
