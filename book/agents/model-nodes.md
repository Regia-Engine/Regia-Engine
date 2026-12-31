# Model nodes: per-node view of a glTF/GLB

The merged model loader bakes a glTF/GLB into one mesh per material, which is what a viewport
draws but loses which node each triangle came from. The per-node view keeps the same baked
geometry split by source node, with each node's identity, so a tool (a downstream model viewer, a
part picker, an outliner of the file) can build a part tree without spawning entities and without
rewriting the file.

This page reads the source file in the editor. In a running game, `scene.spawn_model` spawns the
cooked model with the same node names
([Runtime gameplay](runtime-gameplay.md#spawning-a-model-at-runtime)).

## `editor.model_nodes`

Read-only, CPU only, nothing spawned. Params:

- `path` (string, required): project-relative `.glb`/`.gltf`.
- `lod` (integer): keep only this level of `<name>_LOD<n>` nodes; nodes without an LOD suffix are
  always kept. Default: every level.
- `keep_collision` (boolean): bake `collision_*` meshes as the collision layer. Default false
  (collision hulls are never drawn, ADR-1622).
- `node` (integer): list only this node (glTF index) and its descendants.

```json
{ "method": "editor.model_nodes",
  "params": { "path": "models/rover.glb", "lod": 0, "keep_collision": true } }
```

Returns `{ path, roots, nodes, sockets, totals }`:

- `roots`: the default scene's root node indices, in authored order.
- `nodes[]`, in bake order (depth first, last root first):
  - `index`: the glTF node index. This is the stable key: names repeat and may be missing.
  - `name` (null when unnamed), `display_name` (`node_<index>` when unnamed or empty).
  - `index_path`: node indices from the scene root down to this node, unique like `index`.
    `name_path` is the display names joined with `/`, for people; it is not unique.
  - `parent` (null for a root), `children` (authored order), `depth`.
  - `kind`: `mesh`, `collision` (`collision_*` name), `socket` (no mesh, `socket_*` name) or
    `empty` (a transform only).
  - `mesh`: the glTF mesh index or null. `filtered`: the node has a mesh the `lod` filter or the
    collision option left out (its children are still listed and still baked).
  - `mirrored`: the world transform has a negative determinant; the baked winding was flipped
    back so faces still point out.
  - `local`, `world`: column-major 4x4 matrices (node to parent, node to model space).
  - `bounds`: `{ min, max }` in model space, or null without geometry.
  - `triangles`, `vertices`, and `parts[]` (`material`, `material_index`, `triangles`,
    `vertices`, `bounds`): one part per glTF material the node's primitives use; a primitive
    without a material is `default` with `material_index` null; collision parts are `collision`.
- `sockets`: indices of the socket nodes.
- `totals`: `nodes`, `triangles` and `vertices` (visible geometry, the merged model's counts with
  the same filter), `collision_triangles`, and `bounds` (the merged model's bounds: visible
  geometry, or the collision layer when nothing visible is left).

`roots`, `sockets` and `totals` always cover the whole model, also with `node`.

### Errors

Errors carry `data.reason` (lowercase ASCII letters, digits and `_`):

| reason | when |
|---|---|
| `model_load_failed` | the file is missing or not a glTF/GLB, it is refused (a URI leaving the asset folder, a hostile GLB header, a node with two parents or a cycle), or no triangles are left after `lod` and `keep_collision`. The message is the merged loader's. |
| `node_not_in_scene` | `node` is not a node of the default scene. |

A missing `path`, or `lod`, `keep_collision` or `node` of the wrong type, is an `invalid_params`
error naming the parameter (`data.param`, `data.expected`).

## Rust: `load_gltf_model_nodes`

The method is a thin wrapper over `regia_editor::mesh_source::load_gltf_model_nodes`, which needs
no `World`:

<!-- ignore-reason: reads an example glTF file on disk (`assets/rover.glb`) -->
```rust,ignore
use std::path::Path;
use std::sync::Arc;
use regia_editor::mesh_source::{GltfLoadOptions, ModelNodeKind, load_gltf_model_nodes};
use regia_render::CpuMaterial;

let default_material = Arc::new(CpuMaterial::default());
let view = load_gltf_model_nodes(
    Path::new("assets/rover.glb"),
    &default_material,
    &|name| regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, level)| level == 0),
    GltfLoadOptions::default(),
)?;
for node in &view.nodes {
    // `node.index` and `node.index_path` are unique; `node.name` may repeat.
    for part in &node.parts {
        // `part.part.mesh` is model space; `part.part.material` is shared by every node using it.
    }
}
let muzzles: Vec<_> = view.sockets().collect();
let same_as_merged = view.assemble(); // = load_gltf_model_with_options with the same filter
```

`assemble()` concatenates the nodes' parts per material in bake order and returns the same
vertices, indices, part order, part names and bounds as `load_gltf_model_with_options` with the
same filter and options, sharing the nodes' material payloads. `node(index)`,
`nodes_named(name)`, `subtree(index)`, `sockets()`, `triangles()` and `collision_triangles()` are
lookups over the same list.

## Notes

- The file is opened and validated by the same path as the merged loader, so anything the
  merged loader refuses is refused here, with the same message.
- `EXT_mesh_gpu_instancing` copies are baked into the instancing node's parts, as the merged
  loader bakes them.
- A primitive with no in-range triangle is skipped in both loaders, so it never widens the bounds.
