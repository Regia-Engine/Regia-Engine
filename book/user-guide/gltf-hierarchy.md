# glTF as a named hierarchy and the wireframe view

Two calls turn a glTF into named entities. `spawn_model` is the one a game uses: it spawns the
**cooked** model at run time, from the dev cache or a package. `spawn_gltf_hierarchy` is for desktop
tools that must open the **source** file (a turret editor, a socket placer). Both follow the same
naming rules. Their top-level nodes differ by a half turn about +Y: the cook turns glTF's +Z front to the engine's
−Z forward (unless the file's `.meta` says `forward: Keep`), and the editor call keeps the file's own axes.

## Spawn a model in the game

```rust
use regia::prelude::*;
use regia_framework::model_spawn::{ModelFailed, ModelReady, SpawnModelExt, SpawnedModel};
use regia_scene::Transform;

fn setup(mut commands: Commands) {
    // The root exists now; its children appear when the file has been read.
    commands.spawn_model("models/tank.glb", Transform::IDENTITY);
}

fn when_ready(
    mut ready: MessageReader<ModelReady>,
    mut failed: MessageReader<ModelFailed>,
    models: Query<&SpawnedModel>,
) {
    for model in ready.read() {
        let muzzle = models.get(model.root).ok().and_then(|m| m.node("socket_muzzle"));
        info!("{}: {} nodes, muzzle {muzzle:?}", model.path, model.nodes);
    }
    for model in failed.read() {
        warn!("{}: {} ({})", model.path, model.reason, model.code);
    }
}
```

`regia::DefaultPlugins` has the plugin (`ModelSpawnPlugin`). The path is the source file's, with or
without `assets/` in front. `ModelInstance::new(path)` on any entity does the same as the call, so a
level can hold a model: only the root is saved, and the children are spawned again when it opens.

- **Status.** The root carries `ModelStatus`: `Loading`, `Ready` or `Failed { code, reason }`. A
  failed root stays, without children. The codes are `asset_server_missing`, `model_not_found`,
  `chunk_not_mounted` and `model_load_failed`.
- **Hierarchy.** One entity per node with its `Name` and local `Transform`. A node's first part is on
  the node entity; each further one is a child named `Node#Material`. A model cooked before the node
  table existed (version 1) has no hierarchy: its parts are children of the root and
  `ModelReady::has_nodes` is `false`. Cook it again to get the nodes.
- **LODs.** Generated levels become the part's `MeshLodChain`. Authored levels (`Hull_LOD1`) are
  hidden entities: the cooked model has no switch distances, so the game decides when to show them.
- **Skins.** A skinned part is a child of the root with a `SkinnedMesh`. Its joints are the model's
  node entities, parented joint to joint in the skeleton's bind pose. Add
  `regia_framework::skinning::SkinnedMeshPlugin` so the mesh follows them.
- **Animations.** `ModelAnimations` on the root holds the clips by name. Nothing plays by itself: put
  an `Animator` with a clip on the skinned part.
- **Morph targets.** The part gets `MeshMorphTargets`, and `MorphWeights` at zero.
- **Sharing.** Roots of one model share its meshes, textures and materials, so the second spawn reads
  nothing and uploads nothing. The last root to go frees them.
- **Cancel.** Despawn the root while it loads and nothing is spawned.
- **Lockstep.** The children appear on whichever frame the read ends, which differs between machines.
  Keep gameplay state on the root or on your own entities, not on the spawned nodes.
- **Hot reload.** Spawned models keep the version they were spawned from. The next spawn reads the
  new one.

The cooked model does not carry these, so `spawn_model` cannot restore them: `KHR_lights_punctual`
lights, default morph weights, authored LOD distances, glTF node indices, the index of an unnamed
node (it is called `Unnamed`), and `EXT_mesh_gpu_instancing` transforms (they cook to a separate
instance asset). It has no clip list or skeleton link either; the call finds both through the asset
manifest, where clips and skeletons are named after the source file.

An agent spawns a model with [`scene.spawn_model`](../agents/runtime-gameplay.md#spawning-a-model-at-runtime).

## `spawn_gltf_hierarchy`

<!-- ignore-reason: uses `regia_editor`, which is desktop-only and not a dependency of the book's compile check -->
```rust,ignore
# use std::path::Path;
# use regia_ecs::prelude::World;
# let path = Path::new("model.glb");
# let mut world = World::new();
use regia_editor::gltf_hierarchy::{GltfSpawnOptions, spawn_gltf_hierarchy};

let spawned = spawn_gltf_hierarchy(&mut world, path, &GltfSpawnOptions::default())
    .map_err(std::io::Error::other)?;
let muzzle = spawned.entity("socket_muzzle");        // name -> entity
let some_entity = world.spawn_empty().id();
let node = spawned.node_of(some_entity);             // entity -> node (name, parent, triangles, materials)
println!("{:?}", spawned.report);                    // counts, duplicate names, warnings
```

- One entity per scene node: `Name`, `ChildOf`, the node's local `Transform`. A root entity named
  after the file stem (`root_name`) holds the top-level nodes.
- Meshes are in node-local space. A node with several materials gets named child entities
  (`Node#Material`) that map back to the node in `node_of`.
- Empty nodes, including `socket_*`, are empty entities (`keep_sockets: false` drops them).
- `collision_*` nodes (collision hulls) are spawned as entities with `GltfCollisionNode` but are
  not drawn, as in the cook (ADR-1622). `show_collision: true` draws them for debugging. The
  merged-mesh loader (`load_gltf_model`) leaves them out as well.
- A `KHR_lights_punctual` node carries the engine's `PointLight`, `SpotLight` or `DirectionalLight`
  (`lights: false` leaves them out). Point intensity goes from candela to lumens (× 4π). A light with
  no `range` ends where it falls to 1 lux. A directional light's direction is set once at spawn, so it
  does not follow a moved root. The renderer draws one directional light, so a model's joins only a
  scene that has none; the report warns when it was left out.
- A skin becomes a `Skeleton` and a `SkinnedMesh` on each skinned mesh (spec 17 § 2). Its
  `joints` are the joint nodes' own entities, so moving a joint entity moves the bone. The
  bind-pose `SkinJoints` is set at spawn; `SkinnedMeshPlugin` rewrites it from the posed joints
  every frame ([Morph targets and skinned meshes](morph-targets.md)).
- A mesh with morph targets gets `MeshMorphTargets` (per material part), `MorphWeights` at the
  file's default weights and `MorphTargetNames` (`extras.targetNames`), so it draws deformed.
- No axis conversion: skinned and rigid vertices share the file's frame.
- `editor_only` tags every entity with `GltfEditorOnly` for saves and exports to skip.

Limits: default scene only, `JOINTS_0`/`WEIGHTS_0`, triangle lists. Skins read the GLB's embedded
buffer; a `.gltf` with external buffers gets bind poses computed from the joint transforms.

## Wireframe

`PaneRequest::debug_view = DebugViewMode::Wireframe` overlays every mesh's edges (green) on the
lit editor pane. A game host inserts the resource instead:

```rust,wrap
# use regia_ecs::prelude::World;
# let mut world = World::new();
world.insert_resource(regia_render::DebugView {
    mode: regia_render::DebugViewMode::Wireframe,
    ..Default::default()
});
```

The lines are drawn by the gizmo pass after post, so the colour is exact and the forward and
GPU-driven paths behave the same. Every other `DebugViewMode` value is implemented too (unlit, normals,
base color, roughness, metallic, AO, overdraw, light complexity, shadow cascades, LOD coloring, motion
vectors, mip level; see [Render lights](../agents/render-lights.md)).

## UV checker, texel density and material ID

These swap each mesh for an unlit debug copy, so the colors are exact on every path:

<!-- ignore-reason: uses `regia_editor`, which is desktop-only and not a dependency of the book's compile check -->
```rust,ignore
use regia_render::DebugViewMode;
# use regia_editor::render::PaneRequest;
# use regia_editor::viewport::EditorCamera;
# use regia_editor::views::ViewKind;
# let mut request = PaneRequest {
#     pane: 0, kind: ViewKind::Perspective, camera: EditorCamera::default(),
#     width: 1, height: 1, ids: false, warm_frames: 0,
#     debug_view: Default::default(), reference: None,
# };
// One checker cell = 25 cm of surface.
request.debug_view = DebugViewMode::UvChecker { tile_m: 0.25 };
// Blue under 512 px/m, green within 10 percent, red over.
request.debug_view = DebugViewMode::TexelDensity { target_px_per_m: 512.0, tolerance: 0.1 };
// One stable color per material name; the legend is in `PaneInfo::debug_legend`.
request.debug_view = DebugViewMode::MaterialId;
```

Name materials with the `MaterialLabel` component (`spawn_gltf_hierarchy` does). To get the
legend as a callback, insert `regia_render::DebugLegendSink(Arc::new(|legend| ...))`; it
receives the `LegendEntry` rows (`name`, `color`) each frame drawn in material ID mode. In a game window set the
`DebugView` resource's `mode` instead. A material with no base-color texture counts as 1024
pixels square in texel density.
