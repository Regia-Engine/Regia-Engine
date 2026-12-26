# Geometry graph JSON

Registry name: `geometry-graph`. Suffix: `.geonodes.json`. Version: **1**. Additive format batch 4,
ADR-15480. Maximum encoded size: 2 MiB. Unknown fields and future versions are errors.

```json
{
  "version": 1,
  "nodes": {
    "1": {"op": {"kind":"cube","size":[1,1,1]}, "inputs": {}, "position":[0,0]},
    "2": {"op": {"kind":"output"}, "inputs":{"mesh":1}, "position":[240,0]}
  },
  "output": 2
}
```

Node IDs are unsigned 32-bit integers encoded as JSON object keys. Input maps associate socket
names with source IDs; each source has one output. Positions are finite two-component canvas
coordinates. Operator fields and sockets are discoverable through `geonodes.catalog`. There are
no external resource paths or executable code in this format.

The runtime loader validates node count, literal encodings, connection types and acyclicity.
Evaluation additionally requires all mandatory sockets and an existing output. Cooking preserves
the same representation after complete validation. Derived geometry and evaluator caches are not
serialized. The output content hash covers exact mesh/attribute bits; node cache keys exclude canvas
positions. `schema_fingerprint()` covers model fields and the operator/socket catalog.

Version **0** is an explicit-zero prototype using the same node layout. `migrate_json` reads it,
validates it and stamps version 1. `regia upgrade-project --write` calls this migrator, preserving a
backup through the common upgrade service. Version 1 saves canonically with sorted maps.

Fuzz target: `geometry-graph` (parser, canonical round trip and bounded runtime evaluation).
Acceptance: `crates/regia_gen/tests/geometry_graph.rs` and the editor's `geometry_nodes_agent` test.

For shipping, use [the opaque-blob descriptor](geometry-graph.example.blob.ron) under `assets/`
to carry a validated JSON source outside `assets/` into the base pak. The existing FCKD wrapper
and opaque-blob importer are unchanged. Runtime code unwraps with `decode_cooked_file`, then
loads the JSON through `Graph::from_json`; no editor crate or loose file is required.
