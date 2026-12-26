# Vertex animation to skinning (ADR-15489)

`regia_asset_pipeline::skin_decompose` fits one rest mesh and absolute sampled
positions to linear blend skinning. Vertex order and count must stay fixed across
frames. Alembic/vertex-cache importers and cooked animation readers can supply the
same `VertexAnimation`; this module does not read Alembic or any other file format.

The pure Rust port covers the rigid fitting/alternation from `DemBones.h`, convex
active-set weights from `ConvexLS.h`, and p-norm centroid binds from `DemBonesExt.h`
at electronicarts/dem-bones commit `09b899b4158ebb59c0c7a7f58e996eef52be77e3`.
Eigen is replaced with nalgebra; no exporter, application, Eigen source or foreign
code is included. The API is a single-subject subset, not upstream API compatibility.

Initialization compares high-error cluster splits with a deterministic rest-space
farthest-point/centroid seed, refines both by rigid label assignment, and retains
the seed with lower rigid reconstruction error. It uses stable serial ordering
and vertex-index tie breaks, with at least three vertices retained per cluster. Each optimization iteration runs five
Gauss-Seidel rigid transformation updates then fits each vertex's weights with an
active-set least-squares solve on the unit simplex. Dense candidate weights select
the strongest requested influences; those weights are re-solved on that support.
Nonnegativity and partition of unity always hold. There is no topology smoothing,
translation-affinity regularizer, lock handling, multi-subject fit or Euler export.
These are not needed by `decompose(clip, bone_count, iterations)`.

Coordinates are centered/scaled for fitting. Rotations use covariance SVD with a
positive-determinant correction; zero-mass bones retain a valid rigid transform.
Output skeletons have independent root joints with identity bind rotations and
fourth-power weight centroids for bind translations. Each pose contains absolute
local transforms for these roots. Standard runtime skinning is
`sum(weight * pose_matrix[bone] * inverse_bind[bone] * rest_position)`.
Reported errors evaluate the returned poses and inverse binds in f32, with the
returned f64 weights cast to f32 as in runtime skinning.

Limits: >=3 vertices, >=1 frame, bones 1..=min(64, vertices/3), iterations 1..=1000,
influences 1..=8 (capped to bone count), <=1,000,000 frame/vertex samples,
`vertices * frames * bones^2 * iterations <= 2,000,000,000`. Coordinates must be
finite with magnitude <=1e15. All validation precedes solver buffer allocation.
Errors are explicit; a poor fit still returns measured error for the caller to
accept or reject. Same-target repeatability uses no randomness or parallel sums;
cross-platform bitwise equality is not guaranteed for this offline asset tool.

The desktop editor installs a `regia_agent::skin_decompose::DecompositionBackend`.
`asset.decompose` requires assets permission, validates input, starts one cancellable
job per app, and returns its id. Progress/cancel/status use the existing registry;
no scene changes or file writes occur. Runtime-only agents report
`decompose_unavailable`. Backend callbacks keep the runtime crate independent of
pipeline dependencies. See `book/agents/skin-decomposition.md`.

Acceptance: synthesize four independently moving rigid bones with blended
transition vertices; reconstruct the returned runtime skeleton/poses/weights with
RMSE below 1e-3 of the rest bounding-box diagonal. Also test repeatability,
convexity, influence limits, invalid/degenerate inputs and agent job behavior.
No frozen format changes or new persistent format are introduced.
