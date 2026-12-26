# Sculpt core for tool and game hosts

`regia_sculpt` supplies CPU mesh operations without a renderer, editor UI or ECS.
A host can sculpt asset previews or user-created game meshes and submit the
result to its existing mesh renderer. The core does not participate in a
deterministic simulation step. Its agent workflow is in [Sculpt meshes](../agents/sculpt.md).

Construct `Mesh { positions, triangles }`, then `Sculpt::new(mesh)`. The host
resolves picking into object-space samples and supplies the surface normal,
pressure, motion delta and object units per screen pixel. Use
`begin(Brush)`, repeated `stroke(Sample)`, then `end()`. `cancel()` restores the
active stroke and `undo()` restores the previous completed operation.

To use `regia_gen::edit::EditMesh`, copy its `positions` and `triangles` into the
sculpt mesh. Copy the result back into the host's geometry after deformation.
UVs and material assignments remain host-owned; dynamic topology and remeshing
require the host to regenerate or transfer those attributes. This core does not
silently preserve attributes it cannot represent.

All ten brushes share falloff, pressure, mask and symmetry controls. Draw uses
the supplied normal; inflate follows each vertex normal. Smooth averages the
one-ring neighbors; flatten approaches the sample plane. Clay strips raises a
narrow plane footprint, pinch contracts the tangent plane, crease combines
contraction and a narrow groove, grab retains the initial selection, and snake
hook moves the selection under the current sample. Mask paints a protected
fraction that multiplies subsequent deformation.

`query_vertices` and `query_faces` use refitted BVHs. The face query measures
triangle distance, so a brush can find a large triangle whose corners are
outside the radius. Queries return indices in deterministic order.

Choose dynamic topology when strokes need new local triangles. `DetailSize::World`
uses mesh units; `DetailSize::Screen` multiplies each sample's `world_per_pixel`.
The result reports splits, collapses and edges still outside the target band.
Topology guards preserve links and avoid flipped/zero-area faces on collapse.

Choose multiresolution when a stable hierarchy is more useful. `subdivide()`
adds an interpolatory midpoint level; `set_level()` chooses an existing one.
Coarse strokes propagate upward while fine residual displacement remains stored.
Fine strokes restrict their shared vertices downward. This subdivision does not
smooth the base surface by itself; use the smooth brush for that.

`remesh(voxel_size)` samples an SDF and extracts surface nets from a closed mesh.
It reports the uncorrected and corrected volumes. A uniform centroid scale
corrects the final volume; too-coarse or ambiguous results are refused. Remesh
resets the hierarchy and masks after success, with structural undo available.

Replay the same initial mesh, brush and explicit samples on the same build and
platform for identical bits. `hash()` covers mesh and masks. Hashing, volume
measurement, BVH construction, topology rebuilds and remeshing are explicit
whole-mesh operations; the ordinary local draw stamp refits only affected BVH
branches. Profile with the `sculpt_perf` example on your target CPU.
