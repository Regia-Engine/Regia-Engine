# Cooked mesh (`regia_asset::CookedMesh`), format version 4

The runtime mesh the glTF importer writes for every primitive: the payload of a cooked file
(`FCKD` header, type tag `regia_asset::CookedMesh`) in the dev cache
(`.regia/cooked/<os>/<id>.fckd`) and in paks. Version 2 (ADR-226, importer 1.8.0) adds the
skin, vertex colour and sparse morph-target blocks; nothing before them changed. Version 3
(ADR-1622) appends one byte, `skin_influences`: how many joint influences the renderer draws. Version 4
appends two optional blocks in one step (ADR-16983): `stream_uv1` (ADR-16579), the authored
`TEXCOORD_1` lightmap coordinates packed as little-endian `f32x2` per vertex (empty when the source
primitive has no `TEXCOORD_1`), and then `deform_weights` (ADR-15400), a per-vertex "deform allowed"
weight that keeps dents out of rigid zones. The same version may end with
`stream_curvature` (stream 6, ADR-16822): optional per-vertex directional curvatures (`CURVATURE`, [`mesh-curvature.md`](mesh-curvature.md)).
The schema hash is `cooked-mesh` in [`format-hashes.ron`](format-hashes.ron).

The payload is [postcard](https://docs.rs/postcard) (not self-describing): fields are written in
the order below, integers as varints, `Vec<u8>` as a length plus bytes, `Option` as a 0/1 tag.
Every stream inside a `Vec<u8>` is little endian.

## Layout

| # | Field | Encoding | Since |
|---|---|---|---|
| 1 | `aabb_min`, `aabb_max` | `[f32; 3]` each, metres | v1 |
| 2 | `bounding_sphere` | centre xyz + radius | v1 |
| 3 | `stream_positions` | stream 0: `f32x3` per vertex | v1 |
| 4 | `stream_normals_tangents` | stream 1: `snorm16x4` (octahedral normal xy, 0, tangent sign) | v1 |
| 5 | `stream_uv0` | stream 2: `f16x2` per vertex | v1 |
| 6 | `indices` | `u16` or `u32` per index (`index_width`) | v1 |
| 7 | `index_width` | `U16` / `U32` | v1 |
| 8 | `vertex_count` | `u32` | v1 |
| 9 | `lods` | `[(screen_relative_size, index_byte_offset, index_byte_length)]` | v1 |
| 10 | `submeshes` | `[(index_byte_offset, index_byte_length, material_slot)]` | v1 |
| 11 | `lod_metric` | `u32` (absent in importer 1.6.0 payloads) | v1 (1.7.0) |
| 12 | `format_version` | `u32` = 4 (3 in v3, 2 in v2 payloads) | **v2** |
| 13 | `skin` | `Option<CookedSkin>` | **v2** |
| 14 | `stream_color0` | stream 3: `COLOR_0` as linear `unorm16x4` RGBA per vertex, or empty | **v2** |
| 15 | `morph_targets` | `[CookedMorphTarget]` | **v2** |
| 16 | `skin_influences` | `u8`: 4 (default) or 8 (opt-in) | **v3** |
| 17 | `stream_uv1` | stream 5: `TEXCOORD_1` as `f32x2` little-endian bytes per vertex (`vertex_count * 8`), or empty | **v4** |
| 18 | `deform_weights` | `Vec<u8>`: `unorm8` per vertex (0 rigid, 255 free), or empty = absent | **v4** |
| 19 | `stream_curvature` | stream 6: `CURVATURE` as little-endian `f32x2` (`[k_t, k_b]` in `1/m`); left out of the payload when the mesh has none | **v4** |

### `stream_uv1` (v4, ADR-16579)

Optional authored second UV set (`TEXCOORD_1`, typically lightmap UVs). Stored as full-precision
little-endian `f32x2` pairs (`vertex_count * 8` bytes) rather than `f16x2` so coordinates retain
sub-texel precision on 4096 and 8192 lightmap atlases; empty (`0` bytes) when the source primitive
has no `TEXCOORD_1`. Validation rejects any non-empty stream whose byte length is not
`vertex_count * 8` or whose coordinates contain NaN or infinity. `stream_uv0` is untouched.
Desktop pak `gpu-mesh` v4 carries the same `stream_uv1` bytes inside its optional `FGPX` trailing
`GpuMeshExtras` block (omitted when skin, morph targets, `stream_uv1` and `deform_weights` are all empty).

### `deform_weights` (v4, ADR-15400)

A per-vertex weight that says how far a dent may move the vertex: **0** (`0.0`) is rigid (a
dent never moves it), **255** (`1.0`) is free, a value between scales the dent depth. It comes
from the glTF attribute `_DEFORM` (SCALAR; `FLOAT`, or `UNSIGNED_BYTE`/`UNSIGNED_SHORT` with
`normalized: true`), quantized round-to-nearest to `unorm8`
(`regia_asset::deform_weight_to_unorm8`). Out-of-range values are clamped (one import warning per
mesh); a NaN value refuses the import (`deform_weight_invalid`). `COLOR_0` is not used: its RGB is
vertex colour and its alpha is the optional AO (ADR-1512).

- **Empty means absent.** A mesh without `_DEFORM` stores an empty block (one zero length byte),
  and the runtime reads every vertex as free (1.0), which is how a v1–v3 mesh dents.
- **One array for every LOD.** All LODs index the one shared vertex buffer (`lods` are index
  ranges), so the block has exactly `vertex_count` entries when present and LOD *n* reads it
  through its own indices. `CookedMesh::deform_weights(lod)` returns that slice for any stored
  LOD (`None` when absent or past the chain); `CookedMesh::deform_weight_counts(lod)` counts the
  rigid, partial and free vertices LOD *n*'s triangles use.
- **Weights are never averaged.** The importer keeps vertices whose weights differ distinct
  through every split, weld and dedup, and the generated LODs simplify with `_DEFORM` as a heavily
  weighted attribute and lock the vertices on a rigid/free boundary, so a free area does not grow
  into a rigid one at a far LOD.
- Validation: a non-empty block whose length is not `vertex_count` is an error
  (`CookedMeshValidationError::DeformWeights`).

### `stream_curvature` (v4, optional at the end)

Optional per-vertex directional normal curvatures `[k_t, k_b]` (inverse metres in object space;
positive = convex) for curved silhouette POM (ADR-16822, [`mesh-curvature.md`](mesh-curvature.md)).
Tightly packed little-endian `f32x2` (8 bytes per vertex). It is the last field of the payload, and a
mesh without curvatures ends after `deform_weights`: its bytes are the ones version 4 had before this
stream was folded into it. Validation rejects any non-empty stream whose byte length is not
`vertex_count * 8`. A payload without the stream, of any version, loads with no curvatures and keeps
the flat silhouette path.

### `skin_influences` (v3)

How many influences per vertex the renderer draws. **4** is the default and what every v1 and
v2 payload loads as: the vertex-shader path draws the four strongest (`CpuSkin::top4`), whatever
the skin stores. **8** is an opt-in, written only when the glTF importer setting
`skin_influences: 8` is in the source's `.meta` settings and the skin has a second influence set
(`JOINTS_1`/`WEIGHTS_1`). The influence streams are the same either way: the opt-in changes
this byte only. Validation: any other value, or 8 on a mesh without a skin or without a second
set, is an error.

`CookedMesh::to_cpu_mesh` sets `CpuSkin::eight_influences` from it. A host turns it into
render options with `regia_render::SkinningOptions::for_cooked_skin` (eight influences on the
compute skinning path; `None`, so nothing changes, for a default mesh). A device without compute
shaders draws the four strongest.

### `CookedSkin` (stream 4)

| Field | Encoding |
|---|---|
| `joint_names` | `[String]`: one per joint index, **in the cooked skeleton's joint order** |
| `joint_width` | `U8` when the skin has ≤ 256 joints, `U16` otherwise |
| `stream_joints0` | four joint indices per vertex (`u8x4` or `u16x4`) |
| `stream_weights0` | `unorm16x4` per vertex |
| `stream_joints1` | influences 5–8 (same width), or empty |
| `stream_weights1` | `unorm16x4`, empty exactly when `stream_joints1` is |

- **Joint indices are skeleton ids.** The importer maps each glTF skin slot (`JOINTS_n` value)
  to the id the `regia_animation::Skeleton` cooked from the same file gives that joint (the
  skeleton orders joints topologically, so slot ≠ id in general). A palette built from that
  skeleton indexes the stream directly; `joint_names` lets a runtime check (or remap to) another
  skeleton by name.
- **Influence slots keep the authored order** (no sorting by weight). The second set holds
  glTF `JOINTS_1`/`WEIGHTS_1`; sets past the second are dropped with a warning.
- **Weights of one vertex (both sets) sum to exactly 65535.** Float weights are normalised and
  quantised by largest remainder (`regia_asset::quantize_skin_weights`: floor of
  `w / Σw × 65535`, the leftover units to the largest fractional parts, earlier slot first on a
  tie), so each weight is within 1/65535 of its normalised value and the same input always gives
  the same bits. `unorm8` weights are widened ×257 and `unorm16` weights are kept bit for bit when
  they already sum to one (`normalize_unorm16_weights`). A vertex whose weights are all zero gets
  65535 on slot 0. A zero-weight slot pointing past the skin writes joint 0; a weighted one is an
  import error.
- The renderer draws four influences per vertex by default (`specs/13` § 8): `CpuSkin::top4`
  keeps a four-influence vertex as stored and the four largest of eight (renormalised). A mesh
  with `skin_influences` 8 draws all eight on the compute skinning path (v3, below).
- **Skinned positions and the skeleton share one frame** (ADR-226). A skinned primitive's
  positions are baked with the skin's matrix (the import's axis yaw times the world of the first
  node that uses the skin), not its own node world; the cooked skeleton's inverse bind matrices
  undo that bake and its root joints carry their parent nodes' transform. Skinning with the cooked
  skeleton's palette therefore gives the glTF 2.0 § 3.7.3 result for any node hierarchy, and the
  bind pose lands on the cooked positions. Data only: the layout is unchanged.

### `CookedMorphTarget`

| Field | Encoding |
|---|---|
| `name` | glTF `mesh.extras.targetNames[i]`, or `target_<i>` |
| `vertex_indices` | `[u32]`, strictly increasing: the vertices this target moves |
| `position_deltas` | `f16x3` per listed vertex (metres, mesh space) |
| `normal_deltas` | `f16x3` per listed vertex, or empty |
| `tangent_deltas` | `f16x3` (xyz) per listed vertex, or empty |
| `delta_min`, `delta_max` | `[f32; 3]` component bounds of the stored position deltas (0 when none) |

A vertex is listed when any of its deltas is non-zero after rounding to `f16` (round to nearest
even). Each delta follows its base attribute: position deltas turn by the bake's linear part
like the base positions; normal deltas by the base normals' inverse-transpose matrix, divided by
the length the base normal had before it was renormalised (so a 0.01-scaled node does not
shrink them); tangent deltas turn by the linear part and keep their length. Morph targets are
drawn by the GPU morph pass (`regia_render::MorphTargets::from_cooked`, `specs/13` § 8).

## Reading older payloads

`CookedMesh::from_postcard` tries, newest first:

1. **v4 with `stream_curvature`**: `format_version` must be 4 (a larger value is `UnsupportedVersion`).
   A block of length zero is refused as a trailing byte: a mesh without curvatures leaves it out.
2. **v4 without it**: the same mesh with no curvatures. It is the current version too, so nothing
   rewrites it.
3. **v3** (`format_version` 3, no `stream_uv1` or `deform_weights` block): loads with empty
   `stream_uv1`, an empty deform block (every vertex free), no curvatures and the current
   `format_version`. Everything it held (including `stream_uv0`, skin, colours, morphs and
   `skin_influences`) is unchanged.
4. **v2** (`format_version` 2, no `skin_influences` byte): loads with `skin_influences` 4, empty
   `stream_uv1`, no deform block, no curvatures and the current `format_version`. Everything it held
   is unchanged, so it draws as a v2 build drew it.
5. **v1 with `lod_metric`** (importer 1.7.0): loads with `skin: None`, no colours, no morph
   targets, `skin_influences` 4, empty `stream_uv1`, no deform block, no curvatures and the current
   `format_version`. The vertices are exactly what a v1 build loaded.
6. **v1 without `lod_metric`** (importer ≤ 1.6.0): as before, `lod_metric` legacy and the LOD
   chain moved onto the scatter curve.

An older layout must consume the whole payload, so a damaged v2, v3 or v4 payload is an error,
never an older mesh that silently lost its skin, UV1 or deform weights. A v3 payload cut
by its last byte still says version 3, so it is an error rather than a v2 mesh; a v4 payload cut
by its empty deform block, or by both empty v4 blocks, still says version 4, so it is an error rather
than a v3 mesh. A cut exactly in front of `stream_curvature` is caught by the payload length in the
cooked file's header.
`CookedMesh::payload_version` reads the version without validating the streams.

## Migration

- **Loader:** paks and caches holding v1, v2 or v3 meshes load unchanged (above); nothing must be
  rebuilt.
- **`regia upgrade-project`:** the `cooked-mesh` format scans `*.fckd` files; a v1, v2 or v3 mesh
  is re-encoded at v4 (`regia_asset::migrate_cooked_mesh_file`, header kept except
  `payload_len`, original saved as `<file>.bak`). Cooked files of other types are skipped. Paks
  are not rewritten. A migrated v2 or v3 file is byte for byte the file a v4 cook of the same
  mesh with the default setting, no `TEXCOORD_1`, no `_DEFORM` and no `CURVATURE` attribute writes.
- **Re-cook:** importer 1.8.0 added the skin; importer 1.18.0 wrote v4 (ADR-15400, ADR-16579,
  ADR-16983); importer 1.19.0 also writes the curvatures (ADR-16822). So `regia cook` rebuilds every glTF once and
  meshes with a `TEXCOORD_1`, `_DEFORM` or `CURVATURE` attribute gain the matching stream. A migrated
  v3 file has none of them until its source is cooked again.

## Example (CPU side)

```rust
let mesh = regia_asset::load_mesh_bytes(&bytes)?.mesh; // CpuMesh
if let Some(skin) = &mesh.skin {
    assert_eq!(skin.joint_names, skeleton.joint_names);  // same import
    let render = regia_render::CpuMesh::from_cooked(&mesh)?; // joints + weights in LabVertex
}
for target in &mesh.morph_targets {
    println!("{}: {} vertices", target.name, target.vertex_indices.len());
}
```
