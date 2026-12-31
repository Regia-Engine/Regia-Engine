# Transactional runtime terrain deformation

Edit a live terrain heightfield atomically through `TerrainDeformation` (`begin`, `submit`,
`commit`, `restore`), with `regia_world_geom` cave and tunnel boundary coupling, deterministic
fixed-point integer-millimeter arithmetic (bit-identical across x86-64 and aarch64), volume
accounting in cubic meters, an ordered save/restore journal (`RGTD` v1), and compacted late-join
snapshots (`RGTS` v1) (ADR-16495).

Methods: `terrain.deform_begin`, `terrain.deform_submit`, `terrain.deform_commit`,
`terrain.deform_restore`, `terrain.deform_state`, `terrain.deform_save`, `terrain.deform_load`.

## Transaction lifecycle and deterministic edit path

1. **`terrain.deform_begin`** opens one active transaction clipped to a region (`full`, `box`, or
   `circle`). Samples outside the region are never modified.
2. **`terrain.deform_submit`** validates and canonicalizes each brush operation (`dig`, `add`,
   `set_height`, `smooth`, `crater`) into exact integer millimeters and Q16 weights (`0..=65_536`)
   without mutating the terrain.
3. **`terrain.deform_commit`** applies all queued ops atomically in ascending `(row, col)` order,
   enforces any attached `CaveBoundary`, computes net removed and added volume (`m^3`) via
   trapezoidal dual-cell weights (`1` interior, `1/2` edge, `1/4` corner), records a journal entry
   and undo delta, and updates every terrain height consumer.
4. **`terrain.deform_restore`** rolls back from the current journal sequence to `point` (`0`
   restores the exact original `f32` height bits of the base terrain) and notifies every consumer.

Because all brush math uses pure integer `i64`/`i128` arithmetic (exact integer `isqrt`, Q16
polynomials, and `regia_world_geom::units::{m_to_mm, mm_to_m}`), committed heights are
bit-identical across x86-64 and aarch64.

## Terrain height consumers updated on commit and restore

Every subsystem that reads or caches terrain height receives the committed or restored dirty
rectangle:

1. **CPU height mirror & spatial pyramid** (`Terrain::map`, `Terrain::minmax`): updated atomically,
   keeping CDLOD culling and picking (`regia_pick` / `raycast_with_holes`) synchronized immediately.
2. **Render height tiles & GPU draw** (`TerrainSharedDraw` / `TerrainGpu` via
   `TerrainHeightPatches`): updates only the dirty rectangle of the GPU height texture, height
   mips, slope mips, shadow key, virtual-texture pages in place (zero full cache flush), and DDGI
   `height_edit_boxes`.
3. **Physics heightfield collider** (`regia_physics` `phys_v2` via `RuntimeTerrainColliderPlugin`
   and `flush_terrain_collider_rect`; direct lockstep colliders via
   `regia_phys_core::geom::HeightField::patch_heights_mm`): patches `CollisionHeightfield` over
   the dirty rectangle and rebuilds only touched chunk colliders (`O(dirty)`).
4. **Navigation mesh** (`NavWorldPlugin` / `NavRegionQueue` / `NavTileCache`): receives
   `TerrainHeightsChanged` world bounds and incrementally rebuilds affected nav tiles.
5. **Scatter placement** (`ScatterRuntimePlugin` / `RuntimeScatter` / `ScatterField`): receives
   `TerrainHeightsChanged` and re-sits resident scatter tiles onto the new ground elevation.
6. **Water / shore distance cache** (`WaterPlugin` / `WaterShore` / `ShoreField`): mutating
   `Terrain` schedules a shoreline rebake on the `SHORE_REBAKE_FRAMES` cadence (or immediately with
   `flush_shore: true` / `flush_terrain_shore`).
7. **Sun cover** (`TerrainSunCover` / `SunCover`): observes `Changed<Terrain>` and refreshes cave
   overburden shadow sealing.
8. **Editor sculpt log** (`TerrainEdits`): records the dirty rectangle when present.
9. **Grass & footsteps**: read live `Terrain::map` and the GPU height texture directly.

## Cave and tunnel boundary coupling (`CaveBoundary`)

When a `CaveBoundary` (extracted from `regia_world_geom::WorldGeom` via
`CaveBoundary::from_world_geom` or built from explicit volumes and entrances) is attached to
`TerrainDeformation`:

- **Roof cover floor (never open a hole into a cave)**: any sample above a covered roof triangle
  (`TriKind::Roof`) or cave volume cannot be lowered below `roof_mm + min_cover_mm` (nor lowered
  further if already below it).
- **Entrance preservation (never seal an entrance)**: mouth-ring vertices (`ring_pins`) and cut
  mouth cells stay pinned (`delta == 0`) so the terrain-to-tunnel collar stays watertight; upward
  edits inside an entrance corridor (`CaveEntranceMm`) are capped at
  `max(portal_top_mm - min_clearance_mm, floor_mm)`.

Every commit reports `cave_clamped_samples` so callers can inspect how many sample updates were
constrained by cave geometry.

## `terrain.deform_begin`

Opens a deformation transaction clipped to `region` (default `{ "kind": "full" }`).

```json
{
  "region": { "kind": "box", "min": [-20.0, -20.0], "max": [20.0, 20.0] }
}
```

Reply: `{ tx_id, journal_len, journal_seq, region }`.

## `terrain.deform_submit`

Queues one brush op into the open transaction.

```json
{
  "tx_id": 1,
  "op": "dig",
  "center": [0.0, 0.0],
  "radius_m": 2.0,
  "depth_m": 0.6,
  "falloff": "quadratic"
}
```

Parameters:

- `tx_id` (integer, optional): active transaction id (defaults to the open transaction).
- `op` (string, required): `dig`, `add`, `set_height`, `smooth`, or `crater`.
- `center` (array of 2 numbers, required): world `[x, z]` in meters.
- `radius_m` (number, required): brush radius in meters (`>= 0.001`).
- `depth_m` (number): depth removed in meters (`>= 0`; required for `dig` and `crater`).
- `height_m` (number): height added in meters (`>= 0`; required for `add`).
- `rim_height_m` (number, optional): raised rim height for `crater` (`>= 0`, default `0`).
- `target_height_m` (number): target elevation for `set_height`.
- `strength` (number, optional): blend strength in `0..=1` (`set_height` default `1.0`, `smooth`
  default `0.5`).
- `iterations` (integer, optional): Jacobi smooth passes in `1..=16` (default `1`).
- `falloff` (string, optional): `flat`, `linear`, `smoothstep` (default), `quadratic`, or
  `cosine`.

Reply: `{ tx_id, queued_ops }`.

## `terrain.deform_commit`

Applies all queued ops atomically onto the first `Terrain`.

```json
{
  "tx_id": 1,
  "flush_collider": true,
  "flush_shore": false
}
```

Reply: `{ tx_id, seq, journal_len, samples_changed, cave_clamped_samples, dirty_rect, volume: { removed_m3, added_m3, net_m3, removed_mm3, added_mm3 }, chunks_rebuilt, digest }`.

## `terrain.deform_restore`

Rolls the terrain and journal back to sequence `point` (`0` restores the unedited base terrain).

```json
{
  "point": 0,
  "flush_collider": true,
  "flush_shore": false
}
```

Reply: `{ point, journal_len, entries_rolled_back, samples_changed, dirty_rect, remaining_volume, chunks_rebuilt, digest }`.

## `terrain.deform_state`

Read-only inspection of the deformation controller, journal length, last commit volume, cumulative
volume, attached cave boundary summary, and canonical state digest.

```text
terrain.deform_state
```

Reply: `{ has_terrain, open_tx, queued_ops, journal_len, journal_seq, baseline_seq, override_count, last_commit_volume, total_volume, cave_boundaries, digest, imprint_ops, recent_imprints }`.

`imprint_ops` counts the body imprint operations in the journal. `recent_imprints` lists the newest
eight, newest first, each `{ seq, footprint, center_m, half_extents_m, floor_height_m, max_cut_m, rim_width_m }`
with `footprint` `"box"` or `"disc"` and lengths in meters.

## Body imprint operation

`DeformOp::Imprint` is the journal operation behind [body imprints](terrain-sand.md): it lowers
the samples under a box or disc footprint to a tilted floor plane, by at most `max_cut_m`, and
lays the same height on the samples within `rim_width_m` of the footprint, weighted toward the
`push` direction. The operation keeps the sum of sample heights: a rim sample at the map's height
limit or at a cave boundary passes its share to the other rim samples, and height no rim sample
can take stays under the footprint, so `removed` and `added` volumes of the entry are equal.

The imprint runtime writes these operations from physics contacts, one journal entry per fixed
step, after `terrain.imprint_config` turns imprints on; `terrain.deform_submit` does not accept
them. They are part of the journal like every other operation: `terrain.deform_restore` undoes
them exactly, `terrain.deform_save` and `terrain.deform_load` carry them in `RGTD` v1, and a
replayed journal gives bit-identical heights. A build without this operation answers
`deform_blob_decode` for a journal that holds one; journals without imprints are unchanged. The
runtime forgets its press depths when the journal goes back (a restore or a load), so the ground
can be pressed again from the restored surface.

## `terrain.deform_save`

Atomically saves either the full edit journal (`mode: "journal"`, `RGTD` v1) or a compacted net
override snapshot (`mode: "snapshot"`, `RGTS` v1) under the project root.

```json
{
  "path": "deform/session.rgtd",
  "mode": "journal"
}
```

Reply: `{ path, mode, bytes, journal_len, journal_seq, override_count, digest }`.

## `terrain.deform_load`

Loads a saved `RGTD` v1 journal (replaying every commit deterministically) or `RGTS` v1 compacted
snapshot (writing final net millimeter overrides directly) onto the first `Terrain` so late-joining
clients end with bit-identical heights.

```json
{
  "path": "deform/session.rgtd",
  "flush_collider": true,
  "flush_shore": false
}
```

Reply: `{ path, mode, bytes, seq, journal_len, entries_replayed, samples_written, dirty_rect, total_volume, chunks_rebuilt, digest }`.

## Error codes

| Code | Meaning |
|---|---|
| `deform_tx_open` | Another deformation transaction is already open; commit or abort it first. |
| `deform_no_tx` | No deformation transaction is open (`terrain.deform_begin` was not called). |
| `deform_tx_mismatch` | Supplied `tx_id` does not match the active open transaction. |
| `deform_bad_region` | Region bounds are non-finite, inverted, or circle `radius_m <= 0`. |
| `deform_bad_center` | Brush `center` is not two finite numbers `[x, z]`. |
| `deform_bad_radius` | Brush `radius_m` is not finite or `< 0.001` m. |
| `deform_bad_depth` | `depth_m`, `height_m`, `rim_height_m`, or `target_height_m` is missing, negative, or non-finite. |
| `deform_bad_strength` | `strength` is non-finite or outside `0..=1`. |
| `deform_bad_iterations` | Smooth `iterations` is outside `1..=16`. |
| `deform_too_many_ops` | Open transaction already holds the maximum `256` queued ops. |
| `deform_journal_full` | Journal reached the maximum `65_536` entries; compact to a snapshot. |
| `deform_bad_restore_point` | Restore `point` is missing or beyond `journal_seq`. |
| `deform_map_mismatch` | Target terrain map dimensions, extent, origin, or height range do not match the journal/snapshot. |
| `deform_blob_decode` | `RGTD`/`RGTS` blob is corrupt, truncated, oversized, fails checksum, or replayed digest disagrees. |
| `deform_blob_version` | `RGTD`/`RGTS` blob uses an unsupported format version. |
| `deform_restore_before_baseline` | Requested restore `point` precedes the compacted snapshot's `baseline_seq`. |
| `deform_io_read` | Saved journal or snapshot file could not be read under the project root. |
| `deform_io_write` | Journal or snapshot file could not be written atomically under the project root. |
| `path_outside_project` | Supplied path escapes the configured project root. |
