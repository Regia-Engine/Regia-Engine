# Fracture pieces (`regia_phys_core::debris::FracturePieces`), format version 1

Offline-cut fracture pieces for deterministic rigid debris (ADR-14320): one or more pieces, each
carrying one convex hull or a convex decomposition of several hulls as piece-local vertex clouds,
its local pose in the parent body's frame, its mass or density, and its surface friction and
restitution. Pieces are cut offline by an offline fracture tool; the runtime decodes and simulates
them with no runtime fracturing.

`FracturePieces::encode` writes this format and `FracturePieces::decode` reads it; the FNV-1a
64-bit hash of the canonical bytes is `FracturePieces::fingerprint`. The schema hash is
`fracture-pieces` in [`format-hashes.ron`](format-hashes.ron); the fuzz target is
`fracture_pieces`.

Rotation component bits are preserved on encoding (apart from zero signs); repeated normalization
would change those bits on some round trips. Normalization happens only for runtime transforms.

The codec is hand-written, not serde: the schema fingerprint
(`regia_phys_core::debris::fracture_pieces_schema_fingerprint`) is this layout written out, so a
change to either is a format change.

## Layout

Little-endian throughout; `f32` values are stored as canonical IEEE-754 bits (`-0.0` folded to
`+0.0`).

| Field | Encoding |
|---|---|
| magic | 8 bytes, ASCII `RGFRAC01`; the last two digits are the format version |
| piece count | `u32` (`>= 1`) |
| pieces | `piece` × piece count |

### `piece`

| Field | Encoding |
|---|---|
| name length | `u8` |
| name | UTF-8, that many bytes (truncated at a UTF-8 boundary at 255 bytes on encode) |
| local position | `f32` × 3 (`x, y, z` metres in parent body space, finite) |
| local rotation | `f32` × 4 (`x, y, z, w` quaternion in parent body space, finite, non-zero with finite squared norm; normalized when used as a runtime transform) |
| mass kind | `u8`: `0` = total mass (kg), `1` = material density (kg/m³) |
| mass value | `f32` (finite, `> 0`) |
| friction | `f32` (finite, `>= 0`) |
| restitution | `f32` (finite, `0..=1`) |
| hull count | `u16` (`>= 1`) |
| hulls | `hull` × hull count |

### `hull`

| Field | Encoding |
|---|---|
| vertex count | `u16` (`>= 4`) |
| vertices | `x, y, z` as `f32` each × vertex count (piece-local metres, finite) |

## Reading

`decode` refuses, without panicking and before allocating more than the input's remaining length
allows:

- a wrong magic (`invalid fracture pieces: magic`), or the right family with another version
  (`unsupported format version (this build reads RGFRAC01)`);
- input that ends early (`fracture pieces truncated`);
- zero pieces, zero hulls on a piece, fewer than 4 vertices on a hull;
- invalid UTF-8 piece name, unknown mass kind, non-finite coordinates, zero quaternion, non-positive
  mass/density, negative friction, or restitution outside `0..=1`;
- bytes after the last field (`trailing bytes`).

## Migrator plan (`specs/12` § 4a)

Version 1 (`RGFRAC01`) is the first layout; no prior versions exist (`fracture_pieces_migration_sources`
is empty). Future incompatible layout changes will bump the magic suffix (`RGFRAC02`, ...) and
[`FRACTURE_PIECES_FORMAT_VERSION`], keep the v1 decoder inside `FracturePieces::decode` to up-convert
into the in-memory struct, preserve `fracture-pieces/v1.bin` in the frozen format corpus, and list
`1` in `fracture_pieces_migration_sources`. Version 1 currently exposes a byte codec rather than a
project/cache filename convention, so it has no `regia upgrade-project` file-discovery row yet.
Before a content pipeline stores these blobs in a project cache or pak, it must register their
locations with `regia upgrade-project`. Any subsequent incompatible layout change must include both
the in-loader up-conversion and cache rewriting through `regia upgrade-project`, as spec 12 § 4a
requires for cooked outputs. Re-cooking alone does not replace that migration requirement.

## Versions

| Version | Change |
|---|---|
| 1 | First layout (ADR-14320) |
