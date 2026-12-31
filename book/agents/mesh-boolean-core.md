# Mesh boolean core

`regia_mesh_bool` computes union, difference and intersection over borrowed
`&[[f64; 3]]` positions and `&[[u32; 3]]` triangles. `Mesh::source_ids` optionally
supplies one application face ID per triangle. Without IDs, triangle indices are
used. Convert f32 positions with `f64::from` for exact conversion.

<!-- ignore-reason: fragment: the positions and triangles are the caller's buffers -->
```rust,ignore
use regia_mesh_bool::{Mesh, BoolOp, boolean};
let a = Mesh { positions: &positions_a, triangles: &triangles_a, source_ids: None };
let b = Mesh { positions: &positions_b, triangles: &triangles_b, source_ids: None };
let result = boolean(&a, &b, BoolOp::Difference)?;
```

`BoolResult` owns `positions`, `triangles`, `sources` and `seam_edges`. Each
`FaceSource` carries the original `operand`, application `face`, and `triangle`.
Source regions survive coplanar cleanup. Seams are sorted output vertex pairs
whose incident triangles have different operand IDs. Repeated application face
IDs within one operand do not create seams.

`boolean_many(&inputs, op)` applies a fixed left fold, composing provenance back
to the original batch inputs. Difference subtracts each later operand in order.
Zero inputs return empty geometry; one returns the validated input. All inputs
are validated before any operation, including operands after an empty result.
`BoolResult::as_mesh()` borrows geometry for verification or an independent new
operation; it does not carry historical provenance into that independent call.
Use the batch function when original IDs must survive.

Inputs must describe embedded, closed, outward-oriented solids, including
inward-facing cavity walls. `verify_closed` checks finite/numerically usable
coordinates, nondegenerate faces, valid indices, opposing edge incidences,
connected vertex fans and positive signed volume. Every returned result is
checked too. It detects topological T-junctions but is not a general geometric
self-intersection or containment classifier. Coordinates above magnitude 1e70,
or faces whose squared normals underflow or overflow, are refused; rescale them.
An empty mesh has no positions or triangles. Unused finite vertices are permitted.

`BoolError::InvalidMesh` names the location, issue kinds, offending triangle and
application face IDs, and vertices (edge errors include both endpoints).
`Construction` and `Kernel` retain upstream diagnostics plus candidate input
faces/sources because upstream cannot always localize its failures.
`InvalidProvenance`, `InvalidResult` and `TooManyOperands` distinguish boundary
failures. These are Rust errors; no new agent-protocol error code is assigned.

The core has no ECS or editor dependency. `regia_gen` uses it for closed-solid
CSG, and `mesh.boolean` adds asset/scene jobs. See [Closed mesh booleans](mesh-boolean.md)
for attribute transfer, result IDs and protocol error codes.

Default execution is serial. The optional `rayon` feature is checked against the
same digest fixtures. Platform `acos`/`powf` in the unmodified dependency remain a
residual determinism risk; this is not a deterministic simulation API. Shipping
panic=abort means a backend panic terminates the process; validation and fuzzing
harden the boundary without pretending to recover a panic.

Verification on an authorized build host:

```sh
cargo test -p regia_mesh_bool
cargo test -p regia_mesh_bool --features rayon
cargo test -p regia_mesh_bool --release hull_200k_pair -- --ignored --nocapture
```

Coverage-guided fuzzing and the stable mutation driver are described in
`crates/regia_mesh_bool/fuzz/README.md`. No new content format or migration exists.
