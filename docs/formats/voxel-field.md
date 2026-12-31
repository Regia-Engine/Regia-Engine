# Voxel field: `<map>.voxfield` v1

ADR-8116, ADR-16833, spec 122 § 13 (`docs/specs/122-voxel-core.md`). Format family `voxel-field`: the integer voxel
volumes of deformable terrain, as the cook writes them, as an editor sculpt saves them, or as a host stores a dug
world. Library: `regia_voxel_core` (`VoxelField::encode`, `VoxelField::decode`). The cooked voxel far proxy (`.fvox`,
magic `FVOX`, [voxel-far.md](voxel-far.md)) is a different format.

The format is frozen: older versions are migrated, never recooked. Fuzz target `voxfield_decode`; corpus
`voxel-field/v1.bin` (one volume, one dense brick) and `voxel-field/v1-empty.bin`.

## v1

Little-endian binary: a 64-byte header, then the body.

| Offset | Bytes | Header field |
|---|---|---|
| 0 | 4 | magic `VXFD` |
| 4 | 4 | `format_version` (u32, 1) |
| 8 | 4 | `flags` (u32, 0) |
| 12 | 4 | `brick_edge` (u32, 8 voxels) |
| 16 | 4 | `dist_one` (u32, 4096: the distance value of one voxel edge) |
| 20 | 4 | `dist_clamp` (u32, 16384: the largest distance stored) |
| 24 | 4 | `volume_count` (u32, 0 to 64) |
| 28 | 32 | `body_hash`: BLAKE3 of every byte after the header |
| 60 | 4 | reserved (0) |

The body is three tables, in this order:

1. **Volumes**, 32 bytes each, by ascending `id`:

   | Offset | Bytes | Field |
   |---|---|---|
   | 0 | 2 | `id` (u16) |
   | 2 | 1 | `rim` (u8, voxels no op may write at each face) |
   | 3 | 1 | `below` (u8, the material under the box, at least 1) |
   | 4 | 1 | `above` (u8, 0: air) |
   | 5 | 3 | reserved (0) |
   | 8 | 4 | `voxel_mm` (u32, the voxel edge) |
   | 12 | 12 | `origin_mm` (3 × i32, the box's low corner) |
   | 24 | 6 | `bricks` (3 × u16, bricks per axis) |
   | 30 | 2 | reserved (0) |

2. **Slots**, 2 bytes per brick of every volume in table order, x fastest, then y, then z: a tag (u8: 0 air, 1 one
   solid material, 2 dense) and a material (u8: the solid material, 0 for the other two tags).
3. **Dense bricks**, 1536 bytes for each slot tagged 2, in slot order: 512 distances (i16), then 512 materials (u8).
   The voxel at `x, y, z` in a brick has index `x + 8 · (y + 8 · z)`. A distance is negative inside rock.

**One field, one file.** Equal fields give equal bytes on every machine, and `body_hash` equals
`VoxelField::field_hash`. That holds because the reader accepts only what the writer writes:

- every reserved byte and `flags` are 0, and the three constants match;
- the volume table is one `VoxelField::new` accepts: ascending ids, sizes and origins in range, boxes that do not touch;
- a solid slot has a material from 1 to 255, and the other slots have material 0;
- a dense voxel has `|dist| ≤ 16384`, and material 0 exactly when `dist ≥ 0`;
- a dense brick that one of the other two tags can hold is refused: 512 voxels at +16384, or 512 voxels at −16384 of
  one material. A brick whose voxels are equal but nearer to the surface than the clamp stays dense, because a slot
  cannot store its distance;
- nothing follows the last brick.

**Errors.** `VoxfieldError::code()` gives the code:

| Code | Meaning |
|---|---|
| `voxfield_bad_magic` | the file does not start with `VXFD` |
| `voxfield_newer_version` | a later engine wrote the file |
| `voxfield_corrupt` | a rule above is broken or the file is cut short; the message has the byte offset |
| `voxfield_hash_mismatch` | the body is well formed, but `body_hash` is not its hash |

The reader never panics, and it compares every count with the bytes left before it allocates.

**Size.** 64 bytes, 32 per volume, 2 per brick and 1536 per dense brick. A 256 m volume at 250 mm with 524 288 brick
slots, 40 522 of them dense, is 1 MiB of slots and 59 MiB of bricks.

**Versions.** The reader takes any version up to its own through a table of one-step migrations, which is empty at v1.
`regia upgrade-project` reads each `*.voxfield`, leaves a v1 file as it is, and reports a damaged file without changing
it.

**Tools.** `regia voxel hash <file>` prints `field_hash`, the brick counts of each volume and `resident_bytes`.
`regia voxel replay <base> <log>` applies a `VXOL` op log and prints the result's `field_hash` and `state_term`
([CLI reference](../../book/reference/cli.md)).

**Fingerprint.** `regia_voxel_core::voxfield_schema_fingerprint()` states the layout; `cargo xtask check-formats`
hashes it into `format-hashes.ron`.
