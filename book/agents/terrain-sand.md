# Sand slump

Dug sand relaxes to its angle of repose and keeps its mass (ADR-16530, ADR-16944). The slide is an
integer Jacobi pass: one truncated flux per axis edge,
`dn * (g - crit) * rate_q16 / (g * 65_536)`. When that quotient is 0 but the slope is still
steeper than repose, the flux is 1 mm toward the lower cell. The edit path uses no
floating-point transcendentals. A GPU compute pass (`sand_slump.wgsl`) runs the same integer
millimeter relaxation over local height windows and produces bit-identical heights to the CPU
reference (`relax_height_grid_materials`); the CPU remains the fallback when compute is absent and
remains authoritative on `FixedUpdate` in networked or replayed simulations (`deterministic_sim`).

Heights committed through `TerrainDeformation` keep the collider, the `RGTD` v1 journal, and a
late-join `RGTS` v1 snapshot on the same surface. Direct deformations (`deform::apply_crater`,
`deform::apply_dig`, `deform::apply_drag_furrow`, and moving `SandDragBody` entities) wake local
dirty windows automatically in `SandSlumpRuntime` without an agent call: windows relax across
frames within the frame budget, stream intermediate visual updates to a linked terrain draw,
publish once at rest via `TerrainHeightsChanged` so collision and navigation rebuild once rather
than per iteration, and then sleep with zero active work.

Per-material repose angles are held in a runtime table (`SandMaterialTable`) keyed by `sand`,
`gravel`, `snow`, and `soil` (and optional terrain layer indices), defaulting to the global
repose parameters so existing scenes and the frozen `.terrain.layers.ron` format stay unchanged.

The agent schema allows one dot. The methods are `terrain.sand_config`, `terrain.sand_relax`,
`terrain.sand_state`, and `terrain.sand_wetness`. Body imprints add `terrain.imprint_config` and
`terrain.imprint_state` ([Body imprints](#body-imprints)).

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

Stores global slump parameters, per-material repose angles, GPU solver toggle, deterministic
authority, and frame budget. Omitted fields keep their current values. This call does not move
sand.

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
  "rate": 0.2,
  "use_gpu": true,
  "deterministic_sim": false,
  "iterations_per_frame": 4,
  "max_cells_per_frame": 65536,
  "materials": {
    "sand": { "dry_angle_deg": 34.0 },
    "gravel": { "dry_repose_tan": 0.7813 },
    "snow": { "dry_repose_tan": 1.0 },
    "soil": { "dry_repose_tan": 0.9004 }
  }
}
```

`dry_repose_tan`, `wet_repose_tan`, and `soaked_repose_tan` are slopes (`rise / run`), finite and
in `0..64`. `moisture`, `wet_at`, and `soaked_at` are in `0..=1`, and `wet_at` must be less than
or equal to `soaked_at`. `iterations` and `iterations_per_frame` are integers in `1..=64`. `rate`
is in `0..=1`. `max_cells_per_frame` is an integer in `64..=16_777_216`. `materials` maps `sand`, `gravel`,
`snow`, or `soil` to an object containing any subset of `dry_repose_tan`, `wet_repose_tan`,
`soaked_repose_tan`, `dry_angle_deg` (`0..=89`), `wet_angle_deg`, `soaked_angle_deg`, `wet_at`,
and `soaked_at`, or `null` to return that material to inheriting the global values.

A pass applies at most a rate of `0.25`, the largest that cannot overshoot; a higher value is stored
as given and runs at `0.25`.

From dry up to `wet_at` the tangent moves from `dry_repose_tan` to `wet_repose_tan`. At `wet_at`
it is `wet_repose_tan`. From there up to `soaked_at` it moves from `wet_repose_tan` to
`soaked_repose_tan`. At and above `soaked_at` it is `soaked_repose_tan`.

Errors: `sand_bad_angle`, `sand_bad_budget`, `sand_bad_iterations`, `sand_bad_material`,
`sand_bad_moisture`, `sand_bad_rate`.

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

One call runs at most `iterations` passes, so tall sand on a fine grid is still steeper than repose when it returns.
Call again until `samples_moved` is `0`.

What the settled result matches (`crates/regia_terrain/tests/sand_textbook.rs`):

- The slope of a settled pile is the repose tangent within 2 % at 1 m, 0.5 m, and 0.25 m sample spacing, and does not
  depend on how the passes are split over calls or on `rate`.
- The total volume is exact to the millimeter when no sample is clamped.
- A vertical cut always slumps to the repose slope of its moisture. The slump has no cohesion: damp sand settles
  steeper than dry sand, soaked sand settles flatter, and neither keeps a standing wall.
- The slump carries no momentum. A released column spreads as far as published experiments (within 10 %) only when it
  is squat, up to a height of 0.2 times its radius. A taller column spreads less than real sand does.

Errors: `F0003` (no terrain), `deform_tx_open`, `deform_journal_full`, `deform_map_mismatch`,
`sand_bad_angle`, `sand_bad_iterations`, `sand_bad_moisture`, `sand_bad_rate`, `sand_bad_region`.

## terrain.sand_state

Reads the stored parameters, resolved per-material angles (`materials`), runtime progress
(`active_windows`, `iterations_left`, `solver` as `"gpu"` or `"cpu"`, `gpu_time_ms`, `use_gpu`,
`deterministic_sim`, `iterations_per_frame`, `max_cells_per_frame`), `last_commit_volume`,
`mass_error_mm`, `samples_moved`, `max_axis_drop_mm`, `mask_installed`, `width`, `height`, and
`has_terrain`. It does not insert a controller or a mask. When a `SandSlumpSettings` resource is
present it wins over the controller; otherwise the controller's copy is reported, or the defaults
when neither exists.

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

The wave film can supply the mask: in Rust, `WaveWetLive::slump_moisture` turns the live film into
a `SandWetnessMask` of the terrain's size, so sand the waves wetted stands at its wet angle. The
engine does not install it by itself ([Moving-water wetness](wave-wet.md)).

`moisture` alone sets the uniform value and clears the mask.

```json
{ "moisture": 0.2 }
```

If `moisture_milli` and `moisture` are both present, the array wins. An empty object is
`sand_bad_wetness`.

Errors: `F0003`, `sand_bad_moisture`, `sand_bad_wetness`.

## Body imprints

A body that presses or drags on loose ground lowers the height samples under its footprint and
lays the same height in a rim around it; the rim then slumps to its angle of repose (ADR-16982).
Imprints are off until `terrain.imprint_config` sets `enabled`.

- **Contacts.** Each fixed step, after the physics step, the contact feed
  (`regia_framework::terrain_imprint`) turns the contact forces between a terrain collider and a
  body that carries the `TerrainImprinter` component into one contact per body: a plan-view
  footprint (a box or a disc, taken from the collider shape unless the component sets one), the
  smoothed contact force in newtons, and the horizontal velocity. A body without the component
  leaves no mark. Rust code without the physics feed pushes `ImprintContact` values into the
  `ImprintContacts` resource.
- **Depth.** The contact pressure `p` is the load over the footprint area. At or below the
  material's `firmness_pa` the ground carries the body and no operation is written (the contact
  is counted as `light_load`). Above it the body sinks toward
  `max_depth_m * (p - firmness_pa) / p` at `sink_rate_m_per_s`, then stops (`at_rest`). A second
  pass over the same samples deepens the track only up to that depth for the heavier of the two
  loads; each sample remembers how far it has been pressed.
- **Rim.** The height cut under the footprint is laid on the samples within `rim_width_m` of it.
  A body that does not slide lays it evenly. A sliding body lays `rim_share` of it evenly around
  and the rest ahead, and leaves nothing behind once it slides at `slip_full_speed_m_per_s`: the
  result is a furrow with a berm on each side and a pile in front.
- **Volume.** Heights are integer millimeters. The sum of sample heights is the same before and
  after every operation: a rim sample at a height limit or under a cave roof passes its share to
  the other rim samples, and what no rim sample can take stays under the footprint. Tile borders
  do not matter, because the operation works on the terrain's one height grid.
- **Settling.** The samples an operation touched join an awake window. Each fixed step the
  windows relax with the slump law of `terrain.sand_config` (repose angles, rate, moisture),
  `relax_iterations_per_step` passes at a time and at most `relax_max_cells_per_step` samples
  times passes. A window that no longer moves a sample sleeps.
- **Collision and navigation.** The terrain draw follows every step. Collision and navigation get
  one `TerrainHeightsChanged` per settled window, and one every `publish_awake_steps` fixed steps
  for a window a long drag keeps awake (`0` waits for the window to settle).
- **Journal.** Each fixed step with work commits one `TerrainDeformation` entry that holds the
  step's `Imprint` operations, in ascending body id order, and the slump operations of its awake
  windows. Undo, save, load and replication therefore use the journal of
  [terrain deformation](terrain-deform.md), and replaying the journal gives the same heights
  without the contacts. The path runs on the CPU in `FixedUpdate` and does not use the GPU slump.

Wheel and track traction on soft ground is not part of this: an imprint changes the ground, not
the tire force.

## terrain.imprint_config

Stores the imprint settings. Omitted fields keep their current values; the reply is the full
settings object. `materials` is keyed by `sand`, `gravel`, `snow` and `soil`; each entry may set
`firmness_pa` (`1..=1e9`), `rim_share` (`0..=1`) and `max_depth_m` (`0..=10`), and `null` restores
the material's preset.

| Field | Range | Default |
|---|---|---|
| `enabled` | boolean | `false` |
| `default_material` | `sand`, `gravel`, `snow`, `soil` (ground with no material map) | `sand` |
| `sink_rate_m_per_s` | `0.001..=100` | `0.25` |
| `rim_width_m` | `0.01..=64` | `0.5` |
| `slip_full_speed_m_per_s` | `0.001..=100` | `0.5` |
| `relax_iterations_per_step` | `1..=64` | `4` |
| `relax_max_cells_per_step` | `64..=16777216` | `65536` |
| `publish_awake_steps` | `0..=3600` | `30` |

| Material | `firmness_pa` | `rim_share` | `max_depth_m` |
|---|---|---|---|
| `sand` | 1500 | 0.6 | 0.12 |
| `gravel` | 8000 | 0.5 | 0.05 |
| `snow` | 1000 | 0.4 | 0.25 |
| `soil` | 20000 | 0.5 | 0.04 |

```json
terrain.imprint_config { "enabled": true, "materials": { "sand": { "firmness_pa": 1500.0, "max_depth_m": 0.12 } } }
→ { "enabled": true, "default_material": "sand", "sink_rate_m_per_s": 0.25, "rim_width_m": 0.5 }
```

Errors: `imprint_config_out_of_range` (a material value outside its range; `data.param` names the
field, for example `materials.sand.rim_share`, and `data.range` the range), `F0002` (a top-level
number outside the range in the table, an unknown material or field). A refused call changes
nothing.

## terrain.imprint_state

Reads the settings (the keys of `terrain.imprint_config`) and the runtime: `has_terrain`,
`sleeping` (no window is awake), `active_windows` and `windows` (at most 64, each
`{ rect, passes_left, awake_steps, unpublished }` in sample columns and rows), `tracked_bodies`
(bodies in a press), `pressed_samples`, `imprint_ops` and `slump_ops` (operations written since the
runtime started), `windows_settled`, `publishes`, `moved_volume_m3` (ground moved from footprints
to rims, in cubic meters; `moved_volume_mm3` is the same as an exact decimal string),
`last_step_cells`, `skipped` (a count per reason) and `last_skipped` (the most recent
`{ body, reason }` records, at most 64). `feed` is the physics contact feed of the last fixed step
(`{ bodies_in_contact, fed, held, no_outline }`) or `null` in an app without it.

| `skipped` reason | Meaning |
|---|---|
| `light_load` | Pressure at or below the material's `firmness_pa`. |
| `at_rest` | The body has reached its depth for this load. |
| `off_terrain` | The footprint does not touch the terrain. |
| `bad_contact` | Non-finite or out-of-range footprint, load or velocity. |
| `duplicate_body` | A second contact for one body in the same step. |
| `too_many_contacts` | More than 128 imprint operations in one step. |
| `journal_full` | The deformation journal holds 65,536 entries; compact it to a snapshot. |
| `transaction_open` | Another deformation transaction is open. |
| `bad_settings` | The slump settings of `terrain.sand_config` are out of range. |

```json
terrain.imprint_state {}
```

No error codes. The call always succeeds.

### Example: drop a crate and read the volume

Spawn a 500 kg crate with a one-meter base half a meter above dry sand and mark it:

```rust,wrap
# use regia::prelude::*;
# use regia_core::math::Vec3;
# use regia_scene::Transform;
# fn spawn_crate(mut commands: Commands, ground_y: f32) {
use regia_framework::terrain_imprint::TerrainImprinter;
use regia_physics::{Collider, ColliderShape, RigidBody};

// A one-meter cube of density 500 kg/m^3: 500 kg.
commands.spawn((
    Transform::from_translation(Vec3::new(0.0, ground_y + 1.0, 0.0)),
    RigidBody::dynamic(),
    Collider {
        shape: ColliderShape::Box { half_extents: Vec3::splat(0.5) },
        density: 500.0,
        ..Collider::default()
    },
    TerrainImprinter::default(),
));
# }
# let _ = spawn_crate;
```

An entity that already exists takes the component through the protocol:
`scene.add_component { "entity": 4294967310, "component": "TerrainImprinter" }`. Then turn imprints
on, run three seconds of fixed steps and read the result:

```json
terrain.imprint_config { "enabled": true }
play.step { "frames": 180 }
terrain.imprint_state {}
→ { "sleeping": true, "active_windows": 0, "tracked_bodies": 1, "imprint_ops": 14, "moved_volume_m3": 0.0703 }
```

`moved_volume_m3` is the volume the crate pushed out of its footprint into the rim. The net
change is zero: `total_volume` of `terrain.deform_state` reports equal `removed` and `added`
volumes for the imprint entries, and `sleeping` is `true` once the rim has settled.
