# Geometry processing on editable meshes

ADR-15488 extends spec 127's EditMesh kernel and Modeling tools additively. This
feature changes no document, cooked mesh or asset format and adds no dependency.
The pinned MIT pmp source and port records are in docs/ported-sources.toml and
provenance.md; the public contract is book/agents/geometry-processing.md.

## Kernels

`regia_gen::edit::processing` exposes uniform_remesh, adaptive_remesh, fair,
fill_holes, curvature, geodesic and decimate, each with a documented parameter and
result type. Inputs are immutable and failures return GenError. Limits and
attribute policy follow the agent page. Geometry-changing output is validated.

Remeshing composes split-long, collapse-short, valence-improving flips,
tangential Jacobi relaxation and optional projection onto original triangles.
Boundary/material vertices are fixed. Adaptive sizing uses principal curvature
and pmp's chord-error formula. Results include the actual edge-band histogram
count; constraints need not permit every edge to fall within the band.

Fairing solves the initial cotangent Dirichlet system (area) or mass-weighted
biharmonic system (curvature), with fixed-order conjugate gradients and a relative
residual check. Every connected component needs constraints. Curvature additionally
fixes a boundary one-ring. Position-only edits preserve original indexing.

Hole filling ports Liepa's dynamic-programming triangulation stage with a
lexicographic normal-disagreement/area objective and existing-chord exclusions.
Loops exceeding the selected edge bound are skipped. Optional patch-only refinement
splits/collapses/flips new edges, relaxes with a uniform Laplacian, then curvature-fairs
new vertices with existing vertices and edges fixed. It defaults on. Curvature uses
mixed Voronoi area, cotangent Laplace mean and angle-deficit Gaussian curvature. Principal values derive from H and K.
Fast marching ports the causal triangle quadratic with edge fallback on obtuse
stencils; virtual unfolding is excluded. Decimation accumulates original face
plane quadrics and evaluates endpoint collapses under link/orientation checks.

## Surface and verification

Seven pure gen methods and seven editor document methods share the same kernels.
Editor jobs capture identity/revision; publication rejects stale or cancelled
work and commits successful edits to snapshot undo. The Modeling Mesh tools menu
supplies typed operation parameters. All controls have agent routes.

Acceptance: sphere curvature versus 1/R and 1/R²; sphere geodesics versus great
circle; watertight hole repair; remesh histogram in the requested band; flat-patch
fairing; decimation face count and closedness; invalid topology and parameter
refusals; repeated output equality. Editor tests cover analysis without edits,
undo, cancellation and stale-result rejection. No image goldens.
