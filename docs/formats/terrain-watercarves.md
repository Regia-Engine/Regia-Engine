# `<map>.terrain.watercarves` (terrain water carves, version 1)

Owner: `regia_terrain::water_carves` (`WaterCarves`, ADR-16677). Which ground each water carve of a terrain owns: the heights
below the carve, the heights it left, and the bed it blends toward. Next to the map and named like its holes file
(`maps/arena.level.ron` → `maps/arena.terrain.watercarves`, `water_carves_path`); a level that names its terrain puts it under
that map's name. Written by a level save, read when the editor opens the level (`regia_editor::water_spline`). The runtime
never reads it: the cooked heightfield holds the carved ground, so the cooked format does not change. Commit it with the level.

| Field (postcard order) | Meaning |
|---|---|
| `version` | u32 varint, 1. Read before the body: any other version is refused (`water_carve_file_version`) |
| `width`, `height` | u32 varints, the heightfield's grid. Must equal the terrain's grid, checked before any list is read |
| `carves` | the carves, bottom first. At most 4096 |

A carve is:

| Field (postcard order) | Meaning |
|---|---|
| `owner` | u128 varint, the water's stable scene id. Not zero, and used by one carve only |
| `source` | 32 bytes, a digest of the water shape and placement the carve was made from. Tells an unchanged water from an edited one |
| `blend` | `0` lower only, `1` set, `2` raise only |
| `rect` | `[col_start, row_start, col_end, row_end]`, ends exclusive, inside the grid, each side at most 1024 samples |
| `runs` | `{ start, len }` runs of consecutive sample indices (`row · width + column`), ascending, without overlap, inside `rect` |
| `base` | one `f32` per sample: the height below this carve, in meters |
| `written` | one `f32` per sample: the height this carve left |
| `target` | one `f32` per sample: the bed the carve blends toward |
| `weight` | one `f32` per sample: the blend weight, above 0 and at most 1 |

Heights are finite. The four lists have the same length, the sum of the run lengths. Bytes after the last field are refused.
Every violation is `water_carve_file_invalid`.

**Ownership.** Carves stack: the `base` of a carve that overlaps a lower one is the height the lower one left. A carve owns a
sample while the ground still holds the stack's value there. Any other value is a foreign edit and is never written. Saved
terrain heights have 16 bits, so on load the ground is compared, and given back, at that step.

**A refused file.** It is left on disk byte for byte, also by the next level save, and a Save As copies it unchanged. The
editor neither carves nor restores ground on that terrain until the file is repaired or deleted.

**Versioning.** Registered in `cargo xtask check-formats` (`terrain-watercarves`) and `regia upgrade-project` (reads the
leading postcard version; version 1 is the first, so nothing migrates). A layout change bumps `version` and ships a migrator.
