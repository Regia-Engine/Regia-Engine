# Gaussian splat capture (`.gsplat`, v1)

Format family `gaussian-splat`, additive batch 4, ADR-15477. The file is a world-space capture;
positions use meters and +Y up. The PLY importer preserves source coordinates. A capture contains
at most 1,000,000 records, with real spherical harmonics of degree 0, 1, 2 or 3.

All integers and IEEE-754 binary32 scalars are little endian. No padding or trailing bytes is allowed.

| Offset | Bytes | Value |
|---|---:|---|
| 0 | 8 | `RGSPLAT` followed by NUL |
| 8 | 4 | Version, 1 |
| 12 | 4 | SH degree, 0..3 |
| 16 | 4 | Record count |
| 20 | 4 | Reserved, zero |
| 24 | 32 | BLAKE3 of bytes 0..24 followed by all record bytes |
| 56 | count × 236 | Fixed records |

Each record stores position XYZ (3 floats), positive scale XYZ (3), normalized rotation XYZW (4),
linear opacity (1), then 16 RGB-interleaved SH coefficients (48 floats). Unused SH bands are zero.
All values must be finite. Absolute position is at most 1e8 meters; scales are in (0,1e6]; opacity
is in [0,1]; quaternion squared length differs from one by at most 1e-4; coefficients have
absolute value at most 1e6. These bounds prevent unbounded allocations and invalid shader inputs.

`SplatAsset::decode` checks version and exact length before allocating, checks integrity, then
validates every record. `migrate_splat` validates and canonically rewrites v1; no older version
exists. Unknown versions are refused. `regia upgrade-project` recognizes `.gsplat` through a
version probe and does not silently rewrite unsupported versions. The asset loader also accepts
the payload inside the existing typed FCKD envelope, under type path
`regia_asset::gaussian_splats::SplatAsset`.

The `gaussian_splat_parse` fuzz target exercises framing, counts, truncation, integrity, scalar
validation and canonical round trips. Error codes are `splat_header`, `splat_version`,
`splat_limit`, `splat_length`, `splat_checksum`, and `splat_invalid_record`.
