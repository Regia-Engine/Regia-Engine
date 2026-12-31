# RCRN: canopy crowns v1

Library: `regia_render::canopy_crowns` (`CanopyCrowns::{quantize, to_bytes, from_bytes, from_cooked_file, mesh}`).
Cook: `regia_asset_pipeline`'s level stream cook, when a host's `StreamAssets::scatter_proxy_shape` is
`ScatterProxyShape::Crowns`. Decision: ADR-16649. Agent page: `book/agents/hlod-scatter-voxels.md`.

The far proxy of one HLOD node's terrain scatter as simplified trees: a few *kinds* (one low-triangle hull per source
mesh) and one 24-byte instance per tree. It is the asset `hlod/<node>/crowns` of a level, type path
`regia_render::CanopyCrowns`, in the normal cooked header. The node's row in the `.wvoxels` table names it with shape
byte 2 (`docs/formats/world-stream.md`). The runtime expands it once, at load, into one ordinary mesh in the node's
anchor space.

The payload is little endian:

| Bytes | Content |
|---|---|
| 4 | magic `RCRN` |
| 4 | `format_version` (u32, 1) |
| 12 | `origin` (f32 x, y, z): low corner of the box the instance positions are quantized in, meters |
| 12 | `extent` (f32 x, y, z): size of that box, meters, each ≥ 0 |
| 4 | `tint_max` (f32, ≥ 0): the tint a full 10-bit channel stands for |
| 4 | kind count (u32, at most 4096) |
| 4 | instance count (u32) |
| per kind | vertex count (u32, at most 65536), index count (u32, a multiple of 3), then the vertices and the indices |
| 28 per vertex | position (3 × f32, meters at scale 1), `normal` (u32: octahedral, x in bits 0-15, y in 16-31, unorm16), linear color (3 × f32) |
| 2 per index | u16 into the kind's own vertices; triangles are counterclockwise from outside |
| 24 per instance | position (3 × u16: `origin + extent · v / 65535`), kind (u16), rotation quaternion `xyzw` (4 × i16, snorm16, never all zero), uniform scale (f32, > 0), tint (u32: red in bits 0-9, green in 10-19, blue in 20-29, each a share of `tint_max`; bits 30-31 are 0) |

A 128 m box gives positions 2 mm apart. The drawn color of a vertex is its kind's color times the instance's tint.

`from_bytes` rejects a bad magic, another version, a truncated payload, bytes past the declared arrays, a number that is
not finite or larger than 1e9, an index past its kind's vertices, an instance of a missing kind, a scale of 0 or less, a
zero rotation, and a file that would expand past 4 194 304 vertices or twice as many triangles. Lengths are checked
against the bytes that are left before anything is allocated.

Migration: none, v1 is the first version. The layout has no serde shape, so `cargo xtask check-formats` fingerprints a
description of it (`canopy_crowns_schema_fingerprint()`, registered as `canopy-crowns`). `regia upgrade-project` reports
the version of every cooked crowns file in the dev cache (`.fckd` files whose type path is `regia_render::CanopyCrowns`,
read by `cooked_canopy_crowns_file_version`).
