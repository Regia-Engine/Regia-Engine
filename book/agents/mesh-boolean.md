# Closed mesh booleans

`mesh.boolean` computes union, difference or intersection of two closed rigid
meshes. It starts a background job; poll `agent.job_status` for the completed
result. The inputs remain unchanged. The result is a new scene mesh entity with
a default material, world-space geometry and an identity transform.

```json
{"method":"mesh.boolean","params":{"a":{"entity":42},"b":{"asset":"meshes/cutter.glb"},"op":"difference"}}
```

The immediate response is `{"job":"mesh_boolean:1"}`. Then:

```json
{"method":"agent.job_status","params":{"job":"mesh_boolean:1"}}
```

When `state` is `done`, `result` describes the new mesh (the other keys of the reply are left out here):

```text
→ {
  "job": "mesh_boolean:1",
  "state": "done",
  "result": {
    "id": 44,
    "triangles": 60,
    "seam_edges": 12,
    "hash": "mesh byte hash",
    "provenance": {
      "inputs": {"a":{"entity":42},"b":{"asset":"meshes/cutter.glb"},"op":"difference"},
      "triangles_from_a": 40,
      "triangles_from_b": 20,
      "source_faces": "original_triangle_indices",
      "coordinate_space": "world"
    }
  }
}
```

Counts and IDs above are illustrative. `id` works with `scene.get_entity`,
`scene.despawn`, and another `mesh.boolean` operand. A legitimate empty result
has zero triangles and seams. The procedural and agent APIs refuse empty operands;
the array-only core API also supports empty-solid identities. IDs are session-local;
`hash` identifies geometry bytes, not the entity allocation. The summary counts result triangles
by immediate source operand; the Rust result carries the full per-triangle mapping.

Each operand is exactly one of `{ "entity": <numeric id> }` or
`{ "asset": "path or asset UUID" }`. Assets must already be loaded with
`assets.load`; unknown or unloaded assets are refused without file writes.
Scene operands include the current parent transform chain. Mirrored transforms
reverse winding; zero-scale and nonfinite transforms are refused. Asset operands
use their stored object coordinates as world coordinates. For placement, first
instantiate the asset as a scene mesh. Skin and morph inputs require a rigid
baked snapshot. Normals and UV0 are interpolated; colors, tangents, skins and
morphs are not transferred. The result does not inherit an input material.

The method needs `edit_scene`. One boolean job may run per world. Each operand
allows 1,000,000 triangles; the flat-split output allows 4,000,000 vertices.
`agent.job_cancel` prevents result insertion after the kernel finishes; it does
not interrupt the unmodified kernel. Failure and cancellation create no entity.
The result is an in-memory scene mesh, not a new cooked asset or content format;
export/persistence uses the host's existing mesh workflow.

| Code | Meaning and action |
|---|---|
| `mesh_boolean_input` | Bad selector, operation, transform, or non-rigid input. Use the documented selectors and a rigid snapshot. |
| `mesh_boolean_asset` | Asset unknown or not loaded. Load it first. |
| `mesh_boolean_entity` | Entity has no mesh renderer. Query a mesh entity. |
| `mesh_boolean_limit` | Operand or output exceeds the resource budget. Reduce tessellation. |
| `mesh_boolean_busy` | Another boolean is pending. Poll its job. |
| `mesh_boolean_failed` | Invalid solid, kernel refusal, f32 output collapse, or worker failure. Inspect the job message; repair or rescale the geometry. |

Normal protocol validation and permission errors also apply. Job failures use
`error.reason` and `error.message` on `agent.job_status`.

## Rust API

The array-only API in `regia_mesh_bool` is suitable for a language binding:

```rust
use regia_mesh_bool::{BoolOp, Mesh, boolean, verify_closed};

fn cut(
    positions_a: &[[f64; 3]], triangles_a: &[[u32; 3]],
    positions_b: &[[f64; 3]], triangles_b: &[[u32; 3]],
) -> Result<regia_mesh_bool::BoolResult, regia_mesh_bool::BoolError> {
    let a = Mesh { positions: positions_a, triangles: triangles_a, source_ids: None };
    let b = Mesh { positions: positions_b, triangles: triangles_b, source_ids: None };
    let result = boolean(&a, &b, BoolOp::Difference)?;
    verify_closed(&result.as_mesh())?;
    Ok(result)
}
```

Use counterclockwise triangles viewed from outside, shared position indices,
finite coordinates and closed oriented solids without self-intersections.
`source_ids: Some(ids)` supplies one application face ID per input triangle.
All arrays are borrowed for the call and never mutated. Output arrays are owned.
Empty arrays represent the empty solid. `boolean_many(&inputs, op)` applies a
fixed left fold and composes provenance back to the original batch operands.

`BoolResult.sources` has one `FaceSource { operand, face, triangle }` per output
triangle. `triangle` addresses the original input; `face` is its supplied ID or
that triangle index. Coplanar cleanup cannot cross source-triangle regions.
`seam_edges` contains sorted output vertex-index pairs separating source operands;
it does not mean every sharp crease or every edge on a single cutter face.

`verify_closed` checks finite coordinates, nonzero triangle areas, paired opposite
edge incidences, connected vertex fans, and positive aggregate volume. It does
not prove the absence of geometric self-intersections or classify arbitrary
nested disconnected shells. Coordinates above magnitude 1e70 and arithmetic
underflow/overflow are refused. `BoolError` distinguishes invalid mesh diagnostics
(with input/output location and face IDs), construction failures, kernel failures,
invalid result/provenance, and operand-count capacity. No recovery from backend
panics is promised.

For render attributes, use
`regia_gen::boolean_with_provenance(&a, &b, regia_gen::BoolOp::Union)`.
It returns `CsgResult { mesh, sources, seam_edges }`. Exact equal f32 positions
(including signed zero) weld in first-use order. Barycentric interpolation uses
the largest normal component as a 2D projection, and sums weights in fixed order.
Difference reverses cutter normals. Output seam indices address the first corner
copy in `mesh.positions`. Rounding that cannot retain a closed f32 solid is an error. The
existing `regia_gen::{union,difference,intersection}` return only the mesh.

Enable `regia_gen/rayon` (or `regia_mesh_bool/rayon`) to use the existing parallel
backend. The default remains serial. Set `RAYON_NUM_THREADS` before process startup
to bound its workers; measure your workload before choosing a thread count.

Repeated calls on the same build produce identical geometry, provenance and
seam bytes. Parallel thread counts must not change those bytes. Digest tests
compare 1, 2 and 8 workers, including the serial reference. Cross-platform fixture
agreement is tested; backend platform transcendental functions remain a limitation
on a universal cross-platform promise (ADR-15402). Do not use mesh booleans as a
deterministic simulation primitive.

Release profiling is `cargo test -p regia_mesh_bool --release hull_scale_profile
-- --ignored --nocapture --test-threads 1`. It reports 50k/200k/500k triangles per
operand and tracing spans without asserting a wall-clock budget. The cargo-fuzz
`cutters` target and `random_sheared_cutters_stay_closed` test exercise randomly
placed and sheared cutters through boolean, provenance checks and `verify_closed`.

With `rayon` enabled, operands of at least 50,000 triangles each are constructed
concurrently. Result order and error priority remain fixed. This is CPU work;
worker count affects scheduling, not output geometry, attributes or provenance.

Procedural f32 conversion welds identical rounded points and repairs exactly
collinear triangles by splitting their nonzero neighbor. The replacement faces
retain that neighbor's source triangle; seam edges are recomputed. Ambiguous
collapses still return an error after closed-manifold validation.

The full f32 attribute path has a separate release measurement:
`cargo test -p regia_gen --release --features rayon --test csg
procedural_hull_scale_profile -- --ignored --nocapture --test-threads 1`.
It checks 50k/200k/500k-triangle lathed sphere pairs, finite attributes, closure,
source bounds and inclusion-exclusion volumes.
