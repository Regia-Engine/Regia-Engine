# Geometry node graphs

ADR-15480. New additive format family in batch 4; existing material, procedural placement and
modeling formats are unchanged. Runtime evaluation lives in `regia_gen::geometry_graph`.

## Model and execution

A graph contains a version, a sorted map of integer node IDs and a selected output node. Each node
has an operator, named input connections and a canvas position. Each operator has one output and
an ordered socket catalog. Types are mesh, curve, points, float, vector, int, bool and field.
Connections require exact types. No implicit casts, graph cycles or unknown sockets are accepted.
Disconnected incomplete nodes can be saved, but a complete evaluation validates every node.
Only ancestors of the selected output execute.

The evaluator traverses a stable topological order (smallest ready ID first). A node's BLAKE3 key
contains its canonical operator encoding and the ordered input names and upstream keys. Positions
on the authoring canvas do not affect evaluation. The evaluator retains immutable values behind
`Arc`; a failure leaves its previous cache intact. A parameter edit reruns its reachable descendants;
unchanged independent branches and a second evaluation of the same graph use cached values.
Evaluation reports executed IDs, cached IDs, per-node dependency hashes and an output content hash.

Geometry values wrap `regia_gen::edit::EditMesh`. Existing extrusion, bevel, deletion, solid Boolean,
lathe, box, cylinder and tube kernels are reused. Simple subdivision splits every triangle at its
edge midpoints without smoothing. Inset creates an independent centroid inset and border strip for
each selected triangle; it is not a region-offset operation. Mirror reverses winding. Array and
instance realize meshes into one output. Curve-to-mesh uses the existing open-ended tube sweep.

Fields return vectors in the consumer mesh's point domain: position, constant, named attribute or
seeded continuous three-dimensional value noise. Set Position replaces or offsets positions, always
sampling the original geometry. Attribute Set/Get stores/reads named vector point attributes.
Transform, mirror, array and instance preserve point attributes; subdivision interpolates them;
merge retains only names common to both inputs. Extrude, inset, bevel, delete and Boolean discard
custom point attributes because their point correspondence changes. A missing attribute is an error.
UV0 and material handling follows EditMesh; Boolean outputs use material slot zero.

All generated randomness uses integer mixing and fixed iteration order. Noise uses a quintic fade
and trilinear interpolation. Surface scatter samples triangle area in deterministic triangle order,
then uses square-root barycentric sampling. Rotations use `regia_core::math::det::sin_cos`.
No platform random source or wall clock participates in output or cache hashes.

## Limits and assets

The `.geonodes.json` format is version 1, at most 2 MiB. Version 0 is the pre-versioned-layout
prototype with the same fields and an explicit zero version: the migrator changes only the version.
Future versions and unknown fields are rejected. `regia upgrade-project` registers the real migrator.
Cooking means validating all required sockets and saving the same portable graph representation;
games load and evaluate it with no editor/pipeline dependency. Packaging reuses the existing
`.blob.ron` descriptor and FCKD wrapper: put the source JSON outside `assets/`, declare its cooked
manifest path through the descriptor, decode the pak payload and pass it to `Graph::from_json`.
Caches are never serialized.

Limits: 256 nodes; 262,144 positions/triangles per value; 1,048,576 aggregate cached geometry
items (point attributes count); 32 vector attributes, names 1–64 bytes; six subdivision levels.
Expansion checks run before allocating generated topology. Noise coordinates after frequency
scaling must stay within ±1,000,000,000 on each axis; values outside that range fail explicitly.
Existing kernel limits apply too.
The registered `geometry-graph` fuzz target parses, validates, canonicalizes and evaluates bounded
cases. The schema fingerprint and format registration are additive; integration records the generated
hash table with `cargo xtask check-formats --update`.

## Authoring and agent surface

The existing Procedural Graph panel provides Placement and Geometry nodes tabs without changing
saved dock layouts. Geometry authoring uses graph_kit's snarl canvas, typed colored pins, shared fuzzy
search, node selection, parameter controls, wires, deletion, output selection and global undo/redo.
The same transaction path serves the `geonodes.*` methods. The panel includes the twelve-node sample,
load/save and a bounded wireframe preview of evaluated results. Save writes atomically within the
project. The runtime evaluator is callable directly by games, independently of the editor protocol.

## Acceptance

- Every catalog operator has a deterministic typed evaluation test.
- The twelve-node terrain-and-scattered-rock graph yields the same hash twice; the second pass executes zero nodes.
- Changing node seven's transform executes exactly nodes 7–12, preserving nodes 1–6 in cache.
- A fresh evaluator agrees with the incrementally updated graph.
- Type errors, cycles, non-finite parameters, oversized outputs, migration and malformed files have tests.
- Real agent dispatch authors, evaluates, edits and undoes the sample, sharing the UI document.

## Sources

Design references only: Polyform (MIT), EliCDavis/polyform at
`960299123f671ac8baf2844aa18a766ce5d81cec`, typed ports in `nodes/node.go`; Polygonjs (MIT),
polygonjs/polygonjs at `b95eb0f68d39473ba7d74bdb5a4cface8943a123`, SOP node catalog and
`src/engine/nodes/sop/Scatter.ts`, `Transform.ts`. No code was copied or translated.
Implementation composes Regia's existing geometry kernels and original Rust graph logic.
