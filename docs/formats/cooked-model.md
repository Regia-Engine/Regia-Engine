# Cooked model (`regia_asset::CookedModel`), format version 2

The parts of an imported model and, since version 2, its scene graph. It is the payload of a glTF's `model`
sub-asset (`AssetId::sub_asset(gltf, "model")`), a cooked file (`FCKD` header, type tag `regia_asset::CookedModel`)
in the dev cache (`.regia/cooked/<os>/<id>.fckd`) and in paks. FBX, OBJ, PLY, STL and USD sources convert to glTF
and cook through the same path. The schema hash is `cooked-model` in [`format-hashes.ron`](format-hashes.ron).

The payload is [postcard](https://docs.rs/postcard) (not self-describing): fields in the order below, integers as
varints, `Option` as a 0/1 tag, matrices as 16 little-endian `f32` in column-major order.

## Layout

| # | Field | Type | Since |
|---|---|---|---|
| 1 | `version` | `u32` = 2 | v1 |
| 2 | `parts` | list of parts, primitives in document order | v1 |
| 2a | `parts[].mesh` | asset id of the `CookedMesh` sub-asset (one primitive) | v1 |
| 2b | `parts[].material` | `Option<asset id>` of the cooked material; `None` is glTF's default material | v1 |
| 2c | `parts[].node` | the node's name (`Unnamed` when it has none) | v1 |
| 2d | `parts[].node_index` | `Option<u32>`: the part's node in `nodes` | **v2** |
| 3 | `nodes` | list of nodes, in the order the import's walk met them | **v2** |
| 3a | `nodes[].name` | the node's name (`Unnamed` when it has none) | **v2** |
| 3b | `nodes[].local` | `[f32; 16]`: the node's transform relative to its parent | **v2** |
| 3c | `nodes[].world` | `[f32; 16]`: the node's transform relative to the model | **v2** |
| 3d | `nodes[].parent` | `Option<u32>`: the parent's index in `nodes`, `None` for a scene root | **v2** |

## What the matrices mean

The node table records the walk the importer already does to place every primitive. It visits the default scene's
roots in order and each node's children depth first, so a parent always comes before its children. Every node is
listed, including mesh-less pivots, `socket_*` and `collision_*` nodes. A node that two parents share is listed once
per parent, because the walk visits it once per parent.

The matrices are in the cooked frame. Above every scene root the importer puts the root matrix: the half turn about
Y for `forward: Convert` (glTF +Z becomes Regia -Z), times the `.meta` `scale`. A root's `local` includes that
matrix, so in every row:

- `world == nodes[parent].world * local` for a node with a parent;
- `world == local` for a scene root.

A consumer that needs the authored glTF local of a root removes the root matrix itself.

**The vertices are unchanged by version 2.** A rigid part's cooked vertices are still `world * authored vertex`, so
every consumer that ignored the table draws exactly what it drew before. A skinned part bakes its skin's matrix
instead (the bind pose); its node's matrices record where the node sits in the hierarchy, not the matrix its
vertices were baked with.

The cook gets normals with the inverse transpose of `world` (sign-corrected and renormalized). Tangents are generated
(MikkTSpace) after the bake. Their sign in `w` comes from each triangle's UV winding, and the bake neither reorders
indices nor changes UVs, so a mirroring `world` (negative determinant) keeps the authored sign. To put a part's
vertices back in node space, see `CookedModelLodsOptions::node_local` in `regia_render::cooked_model`. It does
this exactly:

- positions by `world⁻¹`;
- normals by `worldᵀ`, then normalized;
- tangents by `world⁻¹`, then normalized, with the sign in `w` kept;
- morph deltas the same way.

## Rules

`CookedModel::validate`, which runs on every load, refuses with `CookedModelLoadError::Invalid`:

- more than `MAX_COOKED_MODEL_NODES` (2²⁰) nodes;
- a node whose `parent` is not lower than its own index (this rules out cycles);
- a matrix with a non-finite number;
- a part whose `node_index` is past the table.

A version past 2 is `UnsupportedVersion`.

## Migration

A version 1 payload (the parts only) loads as version 2 with `nodes` empty and every `node_index` `None`. A part
without a node reports identity matrices and no parent, and keeps model-space vertices.
`regia upgrade-project` knows the format (`cooked-model`, `.fckd`; cooked files of other types are skipped). It
rewrites a v1 file at v2 this way and keeps the cooked header.

The node table itself comes only from a re-cook. The glTF importer moved to 1.15.0, FBX, OBJ, PLY and STL to 1.3.0,
and USD to 1.1.0, so the next `regia cook` re-imports every model source and writes v2 with the table filled. The
corpus fixture `format-corpus/cooked-model/v1.bin` is the payload of a real v0.1.29 cook.
