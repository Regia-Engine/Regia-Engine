# Geometry node graphs

The editor's `geonodes.*` methods share the Geometry nodes tab of the Procedural Graph panel and
its global undo stack. Games evaluate the same graphs through `regia_gen::geometry_graph`.

| Method | Parameters | Result |
|---|---|---|
| `geonodes.create` | `sample?: bool` | `{ changed }` |
| `geonodes.catalog` | none | `{ nodes: [{ kind, op, output, inputs }] }` |
| `geonodes.add_node` | `op`, `position?: [x,y]` | `{ node }`; selects the new node as output |
| `geonodes.connect` | `from`, `to`, `input` | `{ changed }` |
| `geonodes.disconnect` | `node`, `input` | `{ changed }` |
| `geonodes.set_params` | `node`, `params` | `{ changed }`; patches existing literal fields |
| `geonodes.set_output` | `node` | `{ changed }` |
| `geonodes.remove_node` | `node` | `{ changed }`; removes incident connections |
| `geonodes.evaluate` | none | `{ hash, kind, vertices, triangles, executed, cached, node_hashes }` |
| `geonodes.stats` | none | same last successful result; unavailable after geometry edits |
| `geonodes.document` | none | `{ version, nodes, output }` |
| `geonodes.load` | `path` | `{ changed }` |
| `geonodes.save` | `path` | `{ path, bytes }` |

Use `geonodes.catalog` for complete parameter defaults and typed socket names. Each source node has
one output. Connections require identical socket types: mesh, curve, points, float, vector, int,
bool or field. An invalid connection leaves the document unchanged. Mutations require `edit_scene`;
save requires `assets`; catalog/document/evaluate/stats require `read`. These are editor-host methods.

The blocks below use the `method params` shorthand.

```text
geonodes.create {"sample":true}
```

Call `geonodes.evaluate` twice. Both hashes match; the first `executed` contains twelve node IDs,
the second is empty and `cached` contains all twelve. Then:

```text
geonodes.set_params {"node":7,"params":{"scale":[0.4,0.5,0.6]}}
```

Evaluation now executes `[7,8,9,10,11,12]`; nodes 1–6 are cached. `editor.undo` restores the prior
parameters and evaluation restores the original content hash. Canvas movement does not invalidate
mesh evaluation. `node_hashes` are dependency fingerprints, while `hash` covers the output value.

A graph can also be built node by node. `geonodes.catalog` lists the operators; ids count up from 1 in
an empty graph. This one wires a cube to an output and evaluates to 12 triangles:

```text
geonodes.create
geonodes.catalog
geonodes.add_node {"op":{"kind":"cube","size":[1,1,1]}}
geonodes.add_node {"op":{"kind":"output"},"position":[240,0]}
geonodes.connect {"from":1,"to":2,"input":"mesh"}
geonodes.evaluate
geonodes.stats
```

Read the graph, save it and load it back:

```text
geonodes.document
geonodes.save {"path":"assets/block.geonodes.json"}
geonodes.load {"path":"assets/block.geonodes.json"}
```

Take a wire out, evaluate another node, or remove a node together with its wires:

```text
geonodes.disconnect {"node":2,"input":"mesh"}
geonodes.set_output {"node":1}
geonodes.remove_node {"node":2}
```

Paths are project-relative and must end in `.geonodes.json`. Load is bounded to 2 MiB; save is
atomic. Version zero migrates to one; future versions are rejected. Incomplete graphs can be saved
but evaluation requires every mandatory input. See [the format](../../docs/formats/geometry-graph.md)
and [the authoring guide](../user-guide/geometry-nodes.md).

## Errors

`data.code` uses the following lowercase codes. Standard dispatcher permission/parameter and
project-path errors also apply.

| Code | Meaning |
|---|---|
| `geonodes_invalid` | Invalid literal, malformed JSON, unknown field, non-finite arithmetic, or missing attribute |
| `geonodes_connection` | Missing node/input, unknown socket or incompatible socket types |
| `geonodes_cycle` | A directed cycle |
| `geonodes_limit` | Asset, node, geometry, attribute or cache bound exceeded |
| `geonodes_version` | Unsupported format version |
| `geonodes_geometry` | Existing mesh kernel refused the requested operation |
| `geonodes_no_graph` | Create or load a graph first |
| `geonodes_not_evaluated` | Evaluate the current document before reading stats |
| `geonodes_io` | File access or atomic save failed |
