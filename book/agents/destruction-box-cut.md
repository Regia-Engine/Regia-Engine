# Runtime box-cut chunks

`regia_framework::destruction_draw::box_cut` provides a CPU fallback when a broken unit has no
cooked fracture set. Given the unit's intact mesh (one or more `CpuMesh` and `CpuMaterial` parts at
one LOD, with optional `MeshUv1` streams) and a slice of oriented `PieceBox` volumes in mesh space,
it clips source triangles against each box's six planes with Sutherland-Hodgman clipping, borrows
nearest triangles for any box that catches no geometry, and adds a reversed-winding inner shell
drawn with the set's cut material.

The output `BoxCutSet` registers into `DestructionMeshes::register_box_cut` so `HostChunk` draws it
with no other change. This module is presentation only and never reads or writes simulation state.

| Method | Permission | What it does |
|---|---|---|
| `destruction.box_cut_stats` | read | Report cached box-cut sets, pending background cuts, total triangles, last cut time in ms, and upload-ahead pinning counters. |

The in-process guide is available through `agent.guide {"topic":"destruction-box-cut"}`.

## Setting it up

```rust,wrap
# use std::sync::Arc;
# use regia::prelude::*;
# use regia_core::math::Vec3;
# use regia_framework::destruction_draw::{
#     BoxCutCache, BoxCutPart, BreakHeat, DestructionDrawPlugin, DestructionMeshes,
#     HeatSteps, HostChunk, HostChunkHeat, PieceBox,
# };
# use regia_render::{CpuMaterial, CpuMesh};
# let app: &mut App = todo!();
# let (hull_mesh, hull_material): (Arc<CpuMesh>, Arc<CpuMaterial>) = todo!();
app.add_plugins(DestructionDrawPlugin);
app.insert_resource(HeatSteps { levels: 8 });

let parts = vec![BoxCutPart::new(hull_mesh, hull_material)];
let boxes = vec![
    PieceBox::axis_aligned(Vec3::new(-0.5, 0.5, 0.0), Vec3::new(0.5, 0.5, 1.0)),
    PieceBox::axis_aligned(Vec3::new(0.5, 0.5, 0.0), Vec3::new(0.5, 0.5, 1.0)),
];

// Queue on the background worker while the unit is alive; register automatically when ready.
app.world_mut()
    .resource_mut::<BoxCutCache>()
    .request_for_asset("unit_hull", "unit_hull_lod0", 0, parts, boxes);
```

- **Attribute preservation**: Sutherland-Hodgman clips against the oriented box's six local planes
  and linearly interpolates position, normal, UV0, `MeshUv1`, tangent, vertex color, and matching
  skin weights.
- **Coverage and bit stability**: Each source triangle is clipped into every box it intersects;
  triangles coplanar on a shared face between adjacent boxes are emitted once. Empty boxes borrow
  the nearest source triangles in deterministic `(distance_sq, part, tri)` order so no piece draws
  empty. Output buffers are bit-identical for the same input.
- **Inner shell and stepped heat**: Each piece's inner shell reverses triangle winding, flips
  normals and tangents, and shifts vertices inward by `inner_shell_offset` (default `0.01` m).
  `HeatSteps { levels }` quantizes `BreakHeat` cut-face cooling across at most `levels` interned
  materials instead of allocating a new material per frame.
- **Worker, idle eviction, and upload-ahead**: `BoxCutCache` runs cuts on one named background
  thread (`regia-box-cut`), keyed by `(source, lod, layout_hash)`. `get` is non-blocking. Idle sets
  drop after `idle_seconds` (default `180.0`). `upload_ahead` (default `40_000` triangles/frame)
  pins finished sets resident through `FrameRenderer::pin_keys` using `regia_render::mesh_key` and
  `regia_render::shading_model::material_key` (never `Arc` addresses) and unpins evicted sets.

## `destruction.box_cut_stats`

```json
destruction.box_cut_stats {}
→ { "sets_cached": 1, "pending": 0, "triangles": 48, "last_cut_ms": 0.42,
    "pinned_keys": 6, "pending_upload_parts": 0,
    "idle_seconds": 180.0, "upload_budget_tris": 40000 }
```

## Verifying with the agent protocol

Spawn `HostChunk` entities naming the fallback asset and queue the cut with `BoxCutCache`. Wait for
the background worker to finish using `play.wait_until` on the `BoxCutCache` predicate resource:

```json
{"method":"play.wait_until","params":{"condition":{"all":[
  {"resource":"BoxCutCache","path":"sets_cached","op":"gte","value":1},
  {"resource":"BoxCutCache","path":"pending","op":"eq","value":0}
]}}}
```

Then read `destruction.box_cut_stats {}` and `physics.destruction_draw {}` to confirm surface and
inner-shell draws are active, and capture `seeing.screenshot` (`target: "offscreen"`) to inspect
the cut pieces and cooling inner shells.

Errors:

| Code | When |
|---|---|
| `F0003` | No `BoxCutCache` resource in the app (add `DestructionDrawPlugin`). |
