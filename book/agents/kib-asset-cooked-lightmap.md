# Cooked UV2 (`TEXCOORD_1`) and terrain mesh-layer chunk lightmaps

Authored `TEXCOORD_1` lightmap coordinates survive cooking (`CookedMesh` v4 and `GpuMesh` v4,
ADR-16579) and validate against interior triangle overlaps before baking (`lightmap_uv_overlap`).
Terrain mesh-layer chunks receive lightmap entries keyed by stable `meshlayer:<layer>/<x>_<z>`
names across bake, load and runtime attachment (spec 26 § 2a.13, ADR-16579).

## Cooked `TEXCOORD_1` (`stream_uv1`)

- **Formats:** `CookedMesh` v4 (`regia_asset::COOKED_MESH_FORMAT_VERSION = 4`) appends
  `stream_uv1: Vec<u8>` as little-endian `f32x2` per vertex (`vertex_count * 8` bytes, or empty
  when the source primitive has no `TEXCOORD_1`). Desktop pak `GpuMesh` v4
  (`regia_asset::GPU_MESH_VERSION = 4`) carries the same `stream_uv1` inside its optional `FGPX`
  `GpuMeshExtras` block; meshes without skin, morph targets or UV1 keep zero extra bytes.
- **Migration:** `CookedMesh` v1, v2 and v3 and `GpuMesh` v1, v2 and v3 load unchanged with empty
  `uv1` and identical `uv0`. `regia upgrade-project` migrates `.fckd` v1/v2/v3 meshes to v4.
  Payloads from newer format versions (`> 4`) are refused cleanly.
- **Runtime retention:** `regia_asset::CpuMesh::uv1`, `CookedModelDraws::uv1s`,
  `CookedModelLodPart::uv1`, `AssetMeshUploads::uv1(id)`, and `regia_pt::pt_mesh_from_cpu` retain
  authored `TEXCOORD_1` alongside `uv0`.

## Overlapping `TEXCOORD_1` validation

- `regia bake-lightmaps --unwrap uv2` works on both glTF scenes and cooked levels (`--scene`).
- Before laying out or baking, `regia_asset_pipeline::lightmap_uv::validate_authored_uv2` checks:
  - coordinates are finite and within `[0, 1]` (otherwise `lightmap_uv_invalid_mesh`), and
  - no two non-degenerate triangles have overlapping interiors in 2D UV2 space (sweep-and-prune on
    U intervals followed by exact `f64` 2D separating-axis tests; touching along shared edges or
    vertices and zero-area degenerate triangles are allowed).
- An interior overlap returns the stable error code `lightmap_uv_overlap` (exit status 1, no
  output file written) naming the offending entry and triangle pair.

## Terrain mesh-layer chunk lightmap keys

- **Key format:** `meshlayer:<layer>/<x>_<z>` (`regia_asset::lightmap::LightmapLayerChunkKey`),
  stored in the `.flmap` v7 `LightmapEntry::name` table (no `.flmap` version bump).
- **Bake (`regia bake-lightmaps --scene`):** cooked `<map>.meshlayers` chunks at LOD 0 are baked
  under `meshlayer:<layer>/<x>_<z>`. `--dry-run`, bake JSON and `--inspect` include
  `"layer_chunk": { "layer", "x", "z" }` on each chunk entry. Reordering chunks or layers keeps
  the exact same keys; renaming a layer emits new keys and never aliases old entries.
- **Runtime attachment:** `regia_terrain::mesh_layer::stream` spawns
  `regia_render::lightmap::LayerChunkLightmapKey { layer, x, z, lod }` on every streamed chunk entity.
  Level attachment (`regia_framework::lightmap_level`) and
  `render.set_lightmaps { "auto_receivers": true }` match LOD 0 chunks by exact
  `meshlayer:<layer>/<x>_<z>` key only: coarser LODs (`lod > 0`), missing lightmaps, missing
  entries and renamed layers stay unbound (never aliasing another chunk's lightmap).
- **Agent inspection:** `render.get_lightmaps` reports `"layer_chunk": { "layer", "x", "z", "lod" }`
  on bound chunk receivers in `levels[].entities[]`, and
  `render.set_lightmaps { "auto_receivers": true }` lists unmatched `meshlayer:<layer>/<x>_<z>`
  keys in `unmatched_keys`.

## Error codes

| Code | Surface | Meaning |
|---|---|---|
| `lightmap_uv_overlap` | `regia bake-lightmaps --unwrap uv2`, `validate_authored_uv2` | Two triangles in authored `TEXCOORD_1` have overlapping interiors |
| `lightmap_uv_missing` | `regia bake-lightmaps --unwrap uv2` | A receiving glTF or cooked mesh has no `TEXCOORD_1` stream |
| `lightmap_uv_invalid_mesh` | `regia bake-lightmaps --unwrap uv2` | Non-finite or out-of-`[0, 1]` `TEXCOORD_1` coordinate, or invalid mesh indices |

## Verification

- `cargo test -p regia_asset --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_asset_pipeline --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_render --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_framework --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_agent_world --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_cli --lib kib_asset_cooked_lightmap`
- `cargo test -p regia_project_upgrade --lib kib_asset_cooked_lightmap`
