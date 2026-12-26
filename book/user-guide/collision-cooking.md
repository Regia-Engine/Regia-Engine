# Collision cooking

Concave moving objects need a compound of convex hulls. Regia provides the existing
voxel-volume decomposition and a collision-aware cutting-plane search backend.
The existing importer and `physics.convex_decompose` keep their current defaults.

Use the collision-aware Rust API for closed, consistently wound collision meshes:

```rust,wrap
# let positions: Vec<regia_core::math::Vec3> = Vec::new();
# let triangles: Vec<[u32; 3]> = Vec::new();
use regia_core::mesh_query::TriMesh;
use regia_physics::convex_decomposition::{collision_aware, compound_shape};

let mesh = TriMesh::new(positions, triangles)?;
let output = collision_aware::decompose(&mesh, &collision_aware::Params {
    threshold: 0.04,
    max_hulls: 32,
    seed: 1234,
    ..Default::default()
})?;
if output.stats.threshold_met {
    let collider = compound_shape(&output.hulls);
}
```

The concavity metric measures length as a fraction of the mesh's largest extent,
using sampled surface Hausdorff distance and a volume-equivalent sphere radius.
The search expands cuts on the worst part, explores candidate cutting planes with
MCTS and greedy look-ahead, then merges only when the resulting hull still fits
its original mesh patches within the threshold. It uses Regia's existing capped
plane clipping, convex hull and BVH queries; no upstream preprocessing dependency
is needed. Open or nonmanifold input is rejected.

Higher `resolution` means more area-weighted surface samples, not more voxels.
`max_hulls` and depth/search limits bound work and can prevent meeting quality.
Inspect `stats.threshold_met` and `max_concavity`; this is a sampled estimate, not
a certified continuous Hausdorff bound. Small features can lie between samples.
All output vertices and triangle centroids are included in the sampling.

For a cooked mesh payload, use
`regia_asset_pipeline::collision_cook::hulls_for_cooked_mesh_with_backend` or
`cook_collision_sub_assets_with_backend`, passing
`CollisionBackend::CollisionAware(params)`. The latter writes the existing hull-set
format, caches by source and every backend parameter, and rejects unmet quality.
The default wrappers still use `CollisionBackend::Voxel`. The choice is in memory;
the frozen `.meta` importer settings and hull-set format are unchanged.

The [agent method](../agents/collision-aware-decomposition.md) accepts the same
settings, cooked asset ids/paths, or inline indexed geometry and returns full hulls
and deterministic stats. Run cooking at import or load time, not in a frame or
simulation step. Same-build/platform repeatability is supported; this does not
extend the deterministic simulation contract.

The raw API keeps full hull vertices. Cooking refuses any hull above the existing
4096-vertex hull-set limit; it never decimates silently or changes that format.

Merge scoring retains all original post-cut leaf meshes across merge chains so
accumulated concavity is never lost. Merged solid volume is summed over the disjoint
leaves, hull-to-union distances take the minimum over leaf BVHs, and leaf-to-hull
samples discard internal cut interfaces whose outward probe (`2e-6` normalized) lies
inside a sibling leaf via generalized winding numbers. Exterior-union evaluation
(`measure_concavity`) uses `f64` halfspace subtraction with a `2e-6` outward probe and
`5e-7` seam closure margin; sampled quality is not an exact arithmetic guarantee.
