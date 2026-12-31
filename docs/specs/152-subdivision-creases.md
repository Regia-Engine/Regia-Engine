# Catmull-Clark with creases

ADR-15483 adds subdivision to the polygon-modeling kernel of spec 127, superseding
that spec's subdivision exclusion for this feature only. No frozen format changes.

## Geometry

`regia_gen::subdivision::subdivide` takes an immutable `EditMesh` and
`SubdivisionOptions`. Existing connectivity recovers coplanar same-material quad
pairs; remaining triangles are independent control faces. A UV seam on the internal diagonal
keeps its two triangles as separate control faces rather than losing that seam. Every refinement retains
polygon topology and splits each n-gon into n quads. Uniform levels 1–4 are required;
levels 5–6 are available for convergence controls. Non-manifold edges, disconnected
vertex fans and repeated polygon vertices are refused. The generated quad-corner
count is bounded by `regia_gen::MAX_VERTICES` before refinement allocation.

Face points are centroids. Smooth edge points average their endpoints and adjacent
face points; sharp and boundary edge points are midpoints. Smooth vertices use
`(F + 2R + (n-3)P)/n`. Sharpness decreases by one per step, clamped to zero, while
positive infinity persists. Finite sharpness is bounded at 64 to bound evaluation
work. Edge rules blend by sharpness in [0,1]. Vertex rules classify zero/one incident
sharp edges as smooth/dart, two as a crease and three or more as a corner. Transitions
blend parent and child rules by the mean sharpness of features that become smooth.
Explicit vertex sharpness selects the corner rule. Boundary vertices use
`3/4 P + 1/8(Pprev+Pnext)`; `EdgesAndCorners` additionally pins single-face corners.

UV0 is face-varying. UV charts join face corners only across edges with matching UV
values at both ends, preserving seams and disconnected fans. Linear interpolation
holds old UV vertices and uses midpoint/centroid rules. SmoothBoundary uses smooth
interior masks and linear chart boundaries. Geometry creases do not affect UVs.
Children inherit the source face's material slot.

## Limits

Each output quad corner has a limit position and a per-face orthonormal tangent
frame. Local quad rings refine until finite sharpness has decayed. Smooth stationary
limit positions use `(n² P + 4 sum E + sum D)/(n(n+5))`; persistent crease positions
use `(4P + E0 + E1)/6`; corners stay pinned. Persistent dart positions use a stationary mask derived from those same refinement
equations, solved as a positive definite tridiagonal system in O(valence). Tangent planes use 24 fixed local steps after sharpness decays, then fundamental
Fourier projection on smooth rings and sine projection on persistent crease sectors
to reject higher modes even at high valence. Darts, single-face crease sectors and
corners retain directional ring frames.
The ring is translated to its current center at each step and evaluated in f64.
Directions are normalized and oriented by the face winding. Collapsed sectors have
zero directions. These tangents describe the characteristic tangent plane, not
parameter derivatives or a UV normal-map basis. No whole-mesh level-6 allocation is
needed for limit evaluation. Feature-adaptive levels and arbitrary face-parameter
queries are outside this addition.

## Editor and agents

A session resource scopes modifier settings to document identity and cage revision.
Changing the cage resets the modifier. Crease changes and modifier settings use the
shared undo stack; saved `.model.ron` and GLB export keep the authored cage. The
viewport caches the limit preview until settings or cage revision changes and keeps
cage selection/picking. Preview evaluation is synchronous and traced. Levels 1–4,
crease edits on selected edges or vertices, boundary corner policy and UV policy are
available in the modeling toolbar.

`editor.model_subdivision` configures the modifier, `editor.model_crease` sets edge or
vertex sharpness and `editor.model_subdivision_preview` reads the limit surface. See
`book/agents/subdivision.md` for the schema, examples and stable lowercase error codes.
The methods are installed through regia_agent's editor extension discovery and have
an `agent.guide` topic named `subdivision`.

## Acceptance

Known-answer cube masks, fractional and infinite sharpness, explicit corners,
boundary rules and UV charts; sharpness 0/1/2/infinity gives monotone cube-edge
results; limit positions within 1e-4 of level-6 refinement; oriented unit tangent
frames; watertight output at levels 1–4; deterministic repeated results; invalid
inputs leave the cage unchanged. Agent tests cover dispatch, discovery, undo/redo,
preview caching, errors, document replacement and unchanged saved cage. No goldens.

The raw level-6 coordinate interpretation exceeds 1e-4 at persistent dart endpoints
(`1.280e-3`, contracting at `~0.4615^k` to `5.79e-5 <= 1e-4` at level 10); closest-point
queries against the raw level-6 triangle surface also exceed 1e-4 at smooth regular
valence-4 samples on the side-length-2 cube (`1.833e-4`, contracting at `4^-k`, versus
`9.17e-5 <= 1e-4` on the unit cube `[-0.5, 0.5]^3`).
ADR-17268 amends ADR-15483 to accept the unchanged 1e-4 tolerance against limit-evaluated
level-6 vertices and triangles across all sharpness values, retaining raw level-6 1e-4
checks on finite-sharpness/non-dart control corners and on the unit smooth cube, plus
independent raw level-10 dart convergence and monotone level-2..=6 surface contraction.
