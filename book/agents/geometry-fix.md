# Geometry repair

```sh
regia assets lint-geometry assets/model.glb --drop-coincident --output assets/model-fixed.gltf --json
```

Explicit repair accepts exactly one source and a new `.gltf` output beside it. It embeds checked
buffers, preserving external image URI resolution by keeping the same directory. Source files,
shared accessors, materials and vertex buffers are unchanged. Default lint, cook and package remain
read-only. Relative paths honor `--project`. Policy/report flags (`--target` other than default, `--strict`,
`--report`, `--changed`, `--skip-staging`, `--cancel-file`) are refused with repair; run lint
separately after reviewing the prepared output.

`asset.drop_coincident` is an editor-registered extension method (`regia_editor`), outside the
runtime schema, so the example below is not checked against it:

<!-- not-a-request -->
```json
{"method":"asset.drop_coincident","params":{"path":"assets/model.glb"}}
```

Agent calls require assets permission and are heavy. `path` and `output` are capped at 4096 bytes.
Synchronous editor repair admits at most 1 MiB encoded input (including external buffers) and
4 MiB decoded reservations. Use the CLI for larger assets. Without `output` this is a dry run; give a
project-relative new `.gltf` beside the source to publish it. Results report `dropped_triangles`,
`changed_primitives`, `output` and `dry_run`. Existing output files/symlinks are refused; publishing
uses a private temporary file and atomic hard-link creation, with no overwrite.

Only exact duplicate triangle copies within one triangle-list primitive are removed. Cyclic
corner order is equivalent; opposite winding stays. Unread material extensions and other authoring metadata remain in the raw JSON.
Every vertex attribute and morph target
stream must match byte for byte, including UVs not used by the material, normals, tangents,
colors and skin streams. No approximate positional or UV threshold is used. Degenerate faces
stay; strips/fans and other topologies stay. Sparse/implicit accessor data, quantized geometry and buffer/view/accessor/primitive extensions and unknown morph streams
are refused because their semantics need further review. Each changed primitive receives a
private new index accessor; old accessors remain intact. This is stricter than the lint warning
predicate and can leave near-coincident triangles for author review.

`F0002` covers malformed input, checked-loader limits, unsupported repair cases, output IO,
wrong output directory/extension or existing output. `F0003` covers a missing project source.
Path confinement errors use `path_outside_project` and the standard safety path reasons.

Test: `cargo test -p regia_asset_pipeline --test geometry_fix` checks cyclic copies, retained
backfaces, shared accessor preservation, unchanged source and idempotence.

Repair scratch and attribute comparisons are charged to the checked-loader decoded/work budgets.
Embedded output must fit `input_limits.max_json_bytes` (16 MiB by default); oversized output is
refused before publication. The Rust API accepts a larger explicit policy; the CLI uses defaults.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```text
asset.drop_coincident {"path": "<path>"}
```
