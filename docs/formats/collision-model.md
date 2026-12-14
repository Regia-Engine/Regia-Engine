# Collision model (`regia_phys_core::geom::CollisionModel`), format version 1

The deterministic convex collision model of one object (ADR-14206): one or more convex parts, each a
hull with face planes, wireframe edges and a bounding sphere, plus a sphere and a box over all parts.
`CollisionModel::encode` writes it and `CollisionModel::decode` reads it; the FNV-1a 64-bit hash of
the bytes is `CollisionModel::fingerprint`, which two machines compare to prove they built the same
shapes. The schema hash is `collision-model` in [`format-hashes.ron`](format-hashes.ron); the fuzz
target is `collision_model`.

The codec is hand-written, not serde: the schema fingerprint
(`regia_phys_core::geom::collision_model_schema_fingerprint`) is this layout written out, so a change
to either is a format change.

## Building

`ConvexPart::from_points(name, points, &HullParams)` sorts the points by bits, drops duplicates,
runs a greedy `f64` Quickhull (`regia_phys_core::geom::greedy_hull`) and stores the result as `f32`.
`HullParams` has three fields:

| Field | Default | Meaning |
|---|---|---|
| `max_vertices` | 64 | Most vertices a part keeps; below 4 acts as 4, above 16384 as 16384 |
| `tolerance` | 0.0 | Stop once no point lies farther than this (metres) outside the hull; 0 builds the full hull |
| `flat_thickness` | 0.05 | Total thickness (metres) given to a part whose points all lie in one plane |

The default is engine-neutral. A game that must reproduce another program's shapes uses that
program's values. The same points and params give bit-identical bytes on every supported target.

## Layout

Little endian throughout; `f32` values are stored as their IEEE-754 bits (NaN payloads and the sign
of zero survive a round trip).

| Field | Encoding |
|---|---|
| magic | 8 bytes, ASCII `RGCOLM01`; the last two digits are the format version |
| part count | `u32` |
| parts | `part` × count |
| centre | `f32` × 3, the centre of the model's bounding sphere |
| radius | `f32`, the model's bounding sphere radius |
| lo | `f32` × 3, the minimum corner of the model's box |
| hi | `f32` × 3, the maximum corner of the model's box |

### `part`

| Field | Encoding |
|---|---|
| name length | `u8` |
| name | UTF-8, that many bytes (a longer name is cut at a character boundary at 255 bytes when written) |
| vertex count | `u16` |
| vertices | `x, y, z` as `f32` each, × vertex count |
| plane count | `u16` |
| planes | `nx, ny, nz, w` as `f32` each, × plane count: a unit outward normal and the offset, so `n · p - w` is the signed distance |
| edge count | `u16` |
| edges | `a, b` as `u16` each, × edge count; both indices are below the vertex count |
| centre | `f32` × 3, the part's bounding sphere centre |
| radius | `f32`, the part's bounding sphere radius |

## Reading

`decode` refuses, without panicking and before allocating more than the input's length allows:

- a wrong magic (`invalid collision model: magic`), or the right family with another version
  (`unsupported format version (this build reads RGCOLM01)`);
- input that ends early (`collision model truncated`);
- a part name that is not UTF-8, an edge index at or past its part's vertex count;
- bytes after the last field (`trailing bytes`).

No count is trusted for allocation: each list reserves at most what the remaining bytes could hold.

## Writing

`encode` fails (`EncodeError`) instead of writing a file it could not read back: more than `u32::MAX`
parts, more than `u16::MAX` vertices, planes or edges in one part, or an edge index past its part's
vertex count. Parts built through `from_points` never hit those limits (the vertex budget caps a part
at 16384 vertices, so at most 32764 faces and 49146 edges).

## Versions

| Version | Change |
|---|---|
| 1 | First layout (ADR-14206) |
