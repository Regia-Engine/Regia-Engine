# Load every cooked model LOD

To spawn a whole model as entities, call `scene.spawn_model`
([Runtime gameplay](runtime-gameplay.md#spawning-a-model-at-runtime)). This page is for hosts that
submit the parts themselves.

`regia_render::cooked_model::load_cooked_models_all_lods(&mut server, &gltf_ids)` is the opt-in
host API for authored LODs. Pass the glTF asset IDs, not their `model` sub-asset IDs. Results follow
input order; parts follow the cooked manifest order. The existing `load_cooked_models` and
`load_cooked_model` still return only authored LOD 0 and generated index LOD 0.

Each `CookedModelLods` contains:

- `parts`: exact `node` names, stable `mesh_id` primitive identities, `authored_lod`, a `material`
  index, cooked `vertices`, the complete `indices` buffer, generated `index_lods` ranges,
  `skin` (`None` when the mesh has no skin) and `morph_targets` (empty unless the load asked for
  them; see [Vertex colors and morph targets](#vertex-colors-and-morph-targets)).
- `materials`: complete resolved `LabMaterial` values for all authored LODs, in first-use order.
  Distinct cooked material IDs remain distinct, even when their factors happen to match.
- `material_ids`: identities parallel to that table; `None` names the default material.

Authored LOD comes from a case-insensitive `_LOD<n>` node suffix. Names without a valid suffix are
LOD 0. Several primitives can have the same node name; distinguish them by `mesh_id` and manifest
position. The loader does not guess a distance policy or hide parts: the host chooses which
authored parts to submit.

Generated index LOD is a separate choice. `part.lod_indices(level)` borrows a selected index
slice, and `part.lab_mesh(level)` copies that level into a rigid `LabMesh` with the part's material
index. Both return `None` for an absent level or invalid edited range. When combining model
material tables, add each model's table offset to its draw's material index. Keep the table and
selected parts together; do not map every LOD to the LOD-zero material.

```rust
fn draw_lod_one(
    server: &mut regia_asset::AssetServer,
    gltf_ids: &[regia_asset::AssetId],
    mut submit: impl FnMut(regia_render::LabMesh, &[regia_render::LabMaterial]),
) -> Result<(), regia_render::cooked_model::CookedModelLodsError> {
    let models = regia_render::cooked_model::load_cooked_models_all_lods(server, gltf_ids)?;
    for model in &models {
        for part in model.parts.iter().filter(|part| part.authored_lod == 1) {
            if let Some(mesh) = part.lab_mesh(0) {
                // mesh.material indexes this model's table.
                submit(mesh, &model.materials);
            }
        }
    }
    Ok(())
}
```

## Tangents and cooked formats

The loader accepts both cooked mesh forms, and one batch may mix them:

- **GPU-ready meshes** are the fast path. Their vertex bytes, tangents included, are copied as
  they are, with no tangent regeneration. Joint slots in the file stay zero; Skin below writes the
  influences from the trailing block. A desktop pak stores meshes GPU-ready only
  when it is built with `REGIA_PAK_GPU_MESHES=1` in the environment of `regia cook` / `regia
  package` (or `pack_cooked_directory_with(.., gpu_meshes: true)`). Android paks never do.
- **Compact meshes** are what everything else holds: the default cook output, the loose dev cache
  (`.regia/cooked/<platform>`), every Android pak, and a mesh in a pak built without GPU-ready
  meshes. Colored, skinned and morphing meshes in a GPU-ready pak are GPU-ready too: the color in
  the vertex color slot, skin and morph targets in the v3 trailing block (see Skin). A compact mesh stores only tangent handedness,
  so it goes through the legacy decode once at load: MikkTSpace tangents over LOD 0 for the one
  vertex array that every generated LOD shares, and the compact mesh's own generated LOD table.
  The vertices are exactly the legacy loader's tangents and positions, and exactly what the offline
  `gpu_mesh_file_from_cooked` conversion writes, except that a skin's joint indices and weights
  are filled as in Skin below. `COLOR_0` is not applied unless the load asks for it (see
  [Vertex colors and morph targets](#vertex-colors-and-morph-targets)).

`assets.status` and `AssetServer::load_forms()` (`gpu_meshes`, `compact_meshes`) tell which form
loaded. Every index of every generated LOD is validated before any range is exposed. A mesh with
no generated LOD table exposes one level covering all indices. This API adds no file format.

Other Rust errors are `Load(CookedModelError)` for asset loading/validation, `Empty(model_id)`
for an empty manifest, and `TooManyJoints` when a skin has more than 256 joints. A missing texture warns and retains the existing material fallback policy.
An empty input batch succeeds with an empty result.

## Texture sharing and verification

One compute-pool batch reads each referenced texture once across all models and authored LODs.
Materials carry shared image identities, so the renderer reuses uploads across those models and
LODs. A color image and the same image sampled as linear data require separate GPU views/uploads;
sharing is per image and color space. The loader performs no GPU upload itself.

Shared images are built from the maps `LabMaterial::from_cooked` has already fitted to the active
tier's resident cap (`regia_render::resident_cap`, for example 4096 on Desktop High and 2048 on
Android), so an image never uploads larger than the legacy loader's would. Load after the tier is
published (`set_resident_cap`, or the first frame) for the cap to apply. A block-compressed chain is
shared as views of the same cooked bytes the material holds, so sharing copies no texels. An RGBA8
image (a cook with `compress: false`, or an edge under 4 texels) keeps one extra copy at the capped
size per image per batch. A material that draws the neutral fallback (its base color did not load)
gets no shared image. Packed detail and aux maps share only a cooked chain the material already
holds; RGBA8 detail and aux images are packed at upload, as the legacy loader's are. Shared images
bypass automatic per-material texture streaming. Repeated loader calls make new identities;
load models that should share textures in the same call and keep those handles alive.

Use existing agent methods after the host loads the models:

- `agent.guide {"topic":"cooked-model-all-lods"}` reads this contract.
- `assets.status {"asset":"<mesh-or-texture-id>"}` reports successful external loads as loaded. `AssetServer::source_of`
  provides the pak/cache source to the host. A missing texture is not marked loaded.
- `assets.texture_memory` inspects residency after the host submits the selected parts.

This is a host-side loading API, not a new agent command that mutates the scene. No new protocol
error codes are introduced. Agent selection of parts remains the host's responsibility.

Regression commands (lavapipe or a healthy device):

```text
cargo test -p regia_render --test cooked_model_all_lods
cargo test -p regia_render --test cooked_model_all_lods_cap
cargo test -p regia_render --lib cooked_model::tests
cargo test -p regia_agent -p regia_agent_content --lib cooked_model_all_lods
```

The glTF regression cooks `Hull_LOD0` and `Hull_LOD1` with distinct materials, removes its source,
and loads both parts. A separate glTF fixture verifies decreasing meshopt index levels on each
part. A residency test counts resident images and actual GPU upload bytes across two models and
both authored LODs; unusual cooked tangents are compared byte for byte after the new load. A pak
test runs the real cook and pak writer with and without GPU-ready meshes (colored and morphing
meshes included) and checks that both paks load the same vertices and index LODs as each other and
as the legacy loader's LOD 0. A lossless test cooks a skinned, colored, morphing `Clad_LOD0` /
`Clad_LOD1` pair whose LOD 1 material is used by no other node, and checks the color round trip,
the morph target's name and deltas, the LOD-only material and the joint names together on both pak
forms. A cap test loads under a 16-texel resident cap and checks every
shared image's size and that a cooked chain is shared without a copy. The legacy fixture is checked
field by field (positions, coverage, normal and tangent contract, material factors).

## Skin

`CookedModelLodPart::skin` is the unpacked `regia_asset::CpuSkin` (joint names, both influence
sets, `eight_influences`). It comes from the compact mesh's skin, or from the GPU-ready layout v3
trailing block, through the same unpack `CpuMesh::from_cooked` reads. An unskinned part has
`skin: None`.

Each vertex's `joints` and `weights` are that skin's four strongest influences
(`CpuSkin::top4`), the same values `CpuMesh::from_cooked` writes for those bytes. A skin with more
than `MAX_JOINTS_PER_SKIN` (256) joints fails the load with `CookedModelLodsError::TooManyJoints`,
which is the same refusal as `from_cooked`. `COLOR_0` stays white unless the load asks for it.
MikkTSpace is unchanged. The
vertex array is still built once per mesh.

`part.lab_mesh(level)` copies those vertices and leaves `LabMesh::joints` empty. The host adds
`SkinJoints` (the joint palette), or sets `LabMesh::joints`, before submitting a part whose
weights are not all zero. An empty palette with non-zero weights can skin from another draw.
`load_cooked_models` / `load_cooked_model` (LOD 0 only) unpack the same skin onto
`CookedModelDraws::skins` and vertex influences (refusing skins over `MAX_JOINTS_PER_SKIN` with
`CookedModelError::TooManyJoints`). A skinned LOD 0 `LabMesh` also carries one identity
`JointMatrix` per joint. That is the bind pose: the forward shader skins any non-zero weight
sum, and an empty palette would read another draw's joints. Replace `LabMesh::joints` with the
animated palette to deform the mesh. `load_cooked_models_with` / `load_cooked_model_with` accept
`CookedModelLodsOptions` to keep cooked `COLOR_0`, unpacked `CookedModelDraws::morph_targets`
(with `CookedModelDraws::morph_set(part_index)`), and `node_local` transforms.
`CookedModelDraws::vertex_spaces` is `Node` only for a rigid part whose node world was inverted;
skinned parts, parts with no node, and singular worlds stay `Model` and unmoved.

No new agent method and no new protocol error code. `agent.guide` topic `cooked-model-all-lods`
covers this field.

`skin.joint_names` are the cooked skeleton's joint names in skeleton order (parents before
children, the glTF joint node names, made unique), and every vertex joint index is a position in
that list, not a glTF `skin.joints` slot. Bind a joint palette by name.

## Vertex colors and morph targets

The default load keeps the cooked draw `specs/13` § 8 defines: vertex color is white, because the
forward shader multiplies vertex color into base color and a cooked `COLOR_0` would tint every
existing cook. Morph targets are not unpacked. A host that applies its own vertex colors or morphs
opts in:

```rust
use regia_render::cooked_model::{CookedModelLodsOptions, load_cooked_models_all_lods_with};

fn load_lossless(
    server: &mut regia_asset::AssetServer,
    gltf_ids: &[regia_asset::AssetId],
) -> Result<(), regia_render::cooked_model::CookedModelLodsError> {
    let models = load_cooked_models_all_lods_with(server, gltf_ids, CookedModelLodsOptions::lossless())?;
    for part in models.iter().flat_map(|model| &model.parts) {
        let tint = part.vertices.first().map(|v| v.color); // cooked COLOR_0
        for target in &part.morph_targets {
            // target.name, target.vertex_indices, target.position_deltas (+ normal/tangent deltas)
            let _ = (&target.name, target.vertex_indices.len());
        }
        // Packed for the morph pre-pass: regia_render::MeshMorphTargets::new(set).
        if let Ok(Some(set)) = part.morph_set() {
            let _ = (tint, set.names());
        }
    }
    Ok(())
}
```

- `vertex_colors: true` keeps the cooked `COLOR_0` in `LabVertex::color`: from the GPU-ready
  vertex color slot, or from the compact `COLOR_0` stream (unorm16, so expect about 1/65535
  rounding). A mesh cooked without `COLOR_0` stays white.
- `morph_targets: true` fills `part.morph_targets` with `regia_asset::CpuMorphTarget` values in
  cooked order: `name` (from `mesh.extras.targetNames`, or the cook's default name),
  `vertex_indices` (strictly increasing, in range of `part.vertices`), and `position_deltas`,
  `normal_deltas`, `tangent_deltas` in the part's `vertex_space` (model space unless
  `node_local` is set, see [Node transforms](#node-transforms)). Each target is validated against the part's
  vertex count; an invalid one fails the load as `CookedModelLodsError::Load` of its mesh. A
  GPU-ready trailing block is validated when its payload is parsed.
- `part.morph_set()` packs the targets against the part's vertices (`MorphTargets::new`) for
  `MeshMorphTargets`; it is `Ok(None)` when the part has none.

Build options with `CookedModelLodsOptions::lossless()` or `..Default::default()`, so a later
option stays off in existing code. Both options read only the payload the loader already decodes:
no source file is read, no texture is transcoded, a GPU-ready mesh still gets no tangent pass, and
a compact mesh keeps its one MikkTSpace pass. Everything else (parts, materials, index LODs, skin,
texture sharing, errors) is the same as `load_cooked_models_all_lods`, which is
`load_cooked_models_all_lods_with(.., CookedModelLodsOptions::default())`.

## Node transforms

Cooked model format v2 ([`docs/formats/cooked-model.md`](../../docs/formats/cooked-model.md),
ADR-13214) keeps the scene graph the importer walked. `model.nodes` lists every node
(`CookedModelLodNode { name, local, world, parent }`, mesh-less pivots included) with a parent
always before its children, and each part carries its node's `node_index`, `local`, `world` and
`parent`. The matrices are `glam::Mat4` in the cooked frame: a scene root's `local` already holds
the import's root matrix (`forward` and the `.meta` `scale`), so `world == nodes[parent].world *
local` on every node.

By default the vertices stay baked, exactly as before: `vertex_space` is
`CookedVertexSpace::Model` and the part draws at the model's transform. A host that moves parts
about their pivots (a turret that yaws, a barrel that pitches, a hatch that opens) sets
`node_local`:

```rust
use regia_core::glam::Mat4;
use regia_render::cooked_model::{
    CookedModelLodsOptions, CookedVertexSpace, load_cooked_models_all_lods_with,
};

fn load_node_local(
    server: &mut regia_asset::AssetServer,
    gltf_ids: &[regia_asset::AssetId],
) -> Result<(), regia_render::cooked_model::CookedModelLodsError> {
    let options = CookedModelLodsOptions { node_local: true, ..Default::default() };
    for model in load_cooked_models_all_lods_with(server, gltf_ids, options)? {
        // Re-pose a node, then compose world matrices parent first (the table's order).
        let mut world: Vec<Mat4> = Vec::with_capacity(model.nodes.len());
        for node in &model.nodes {
            let local = node.local; // replace with the animated local for a moving node
            world.push(match node.parent {
                Some(parent) => world[parent] * local,
                None => local,
            });
        }
        for part in &model.parts {
            let draw = match (part.vertex_space, part.node_index) {
                (CookedVertexSpace::Node, Some(node)) => world[node],
                _ => Mat4::IDENTITY, // baked: model space
            };
            let _ = (draw, part.vertices.len());
        }
    }
    Ok(())
}
```

- With `node_local`, a rigid part's positions are multiplied by `world⁻¹`, normals by `worldᵀ`
  (normalized), tangents by `world⁻¹` (normalized, the sign in `w` kept), and morph deltas the
  same way. Drawing the result with the unchanged `world` gives the
  baked vertices back to float rounding.
- A skinned part, a part without a node (a model cooked before v2) and a part whose `world` is
  singular or not finite keep model-space vertices; check `vertex_space`, not the option.
- A skinned part's `world` is where its node sits in the hierarchy; its vertices are in the skin's
  bind pose and move with the joint palette.
- A model cooked before v2 has an empty `nodes` table, `node_index: None` and identity matrices.
  Re-cook (the importer versions moved, so `regia cook` re-imports) to fill it.

No new agent method and no new protocol error code: `agent.guide` topic `cooked-model-all-lods`
covers the options and the node table.
