# Procedural geometry nodes

Open **Procedural Graph**, then select **Geometry nodes**. Choose **Scattered rocks sample** and
**Evaluate** to build an extruded terrain patch with 24 seeded rock instances. The preview shows
up to 2,000 wireframe triangles; the counts and hash describe the complete result.

Use **Add node** with the search field to find an operation. Drag its output to a compatible input;
the pins label their types. Click a node header to edit its parameters, choose **Use as output** to
inspect it, or remove it. Drag nodes to organize the canvas. Global Undo and Redo restore graph edits.
Enter a project-relative `.geonodes.json` path to save or load an asset.

| Group | Nodes |
|---|---|
| Primitives | Grid, cube, sphere, cylinder, line |
| Modeling | Transform, merge, extrude, inset, bevel, subdivide, Boolean, delete, mirror, array |
| Distribution | Scatter points on a surface, instance on points |
| Fields | Position, constant, noise, set position, attribute set/get |
| Values and math | Float, vector, int, bool, add, multiply, compare |
| Curves and results | Curve-to-mesh, output |

Face selections use triangle indices; an empty selection selects all faces. Inset works on each
selected triangle separately. Simple subdivision adds midpoint triangles without smoothing.
Bevel takes vertex-index edge pairs and follows the editable mesh kernel's sharp-edge restrictions.
Curve-to-mesh sweeps an open-ended tube. Instance and Array realize their copies into ordinary meshes.

Fields are vectors sampled at mesh points. Noise Field can displace terrain with amplitudes such as
`[0, 0, 0.25]`. Frequency-scaled noise coordinates must stay within ±1,000,000,000 on each axis.
Attribute Set stores vectors by name; Attribute Get reads them in a downstream
consumer's mesh. Transform, mirror and replication preserve attributes, subdivision interpolates them,
and merge keeps shared attribute names. Other topology operations clear them; set attributes after
those operations when needed. Boolean results use material slot zero.

Repeated evaluations reuse cached node outputs. Editing a node reruns only its output's dependent
branch. Moving nodes on the canvas leaves the cache valid. The result shows executed/cached counts
and a content hash for repeatability. Runtime code uses `Graph::from_json` and `Evaluator::evaluate`;
the graph format and evaluator do not depend on the editor.

[Agent commands](../agents/geometry-nodes.md) provide the same authoring operations and exact cache statistics.

Use **Parameters JSON** on the selected node to edit face/edge index lists or other compound
parameters, then choose **Apply parameters**. Invalid edits leave the saved document unchanged.
The **Wireframe preview** stays below the canvas and draws at most 2,000 triangles.

For a headless runtime demonstration, run `cargo run -p regia_gen --example geometry_graph`.
The three result lines show initial, cached and edited output hashes and node execution lists.
`-- --asset` prints the sample as a `.geonodes.json` document that the editor can load.

To ship a graph, validate it with `Graph::validate`, save its JSON under your project's `data/`,
and add an opaque-blob descriptor under `assets/` using
[the example descriptor](../../docs/formats/geometry-graph.example.blob.ron). The existing opaque-blob
cook includes it in the base pak without adding an editor dependency. Read the pak entry through
the asset VFS, call `regia_asset::decode_cooked_file`, then pass the UTF-8 payload to
`Graph::from_json` and `Evaluator::evaluate`. This works without loose source files.

The Nodes list provides keyboard authoring: Enter selects and frames a node, Alt+arrows moves it,
Delete removes it, Ctrl+Shift+A adds a compatible node, and Ctrl+Shift+C connects by target node
number or row name and input name. Each edit uses the global undo stack.
