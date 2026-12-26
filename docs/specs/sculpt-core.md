# Sculpt core (ADR-15486)

The G-7 core is `regia_sculpt`, independent of application UI. It owns a bounded
indexed triangle mesh, masks, subdivision levels and undo history. Tools and
opt-in game code may use it; editor/pipeline dependencies are prohibited.
No existing asset format changes and no new persistent format is introduced.

## Input and replay contract

The public API consists of `Mesh`, `Brush`, `BrushKind`, `Falloff`, `Symmetry`,
`DetailSize`, `Sample`, `Sculpt`, `Stats`, `StrokeReport`, `RemeshReport`, `Error`
and the mesh-count limits. Mesh arrays are validated before acceleration builds.
Samples specify object-space center, normal and delta, pressure and pixel scale.
No implicit clock, device or camera input participates. Stable vertex/face order,
edge tie breaks and floating-point operation order provide bit-identical replay
on the same binary/platform. Cross-platform lockstep is outside this contract.

Brush semantics, parameters, limits and errors are specified in
`book/agents/sculpt.md`. Symmetric selections average the reflected displacement contributions at overlaps,
scaled to the largest weight; opposing normal components cancel on symmetry planes.
Contributions accumulate in fixed X then Y then Z reflection order.
Spacing retains distance across sample boundaries. The first sample stamps once;
subsequent segments interpolate stamps at radius-scaled distances.
Movement deltas interpolate along those segments and retain unapplied motion
until the next spaced stamp. Ending does not add a trailing stamp.

## Geometry

Separate median BVHs index vertices and triangles, with 32-item leaves, stable
index tie breaks and ancestor-only refits. Vertex sphere queries filter actual
distances. Face queries use closest-point triangle distance, not just bounds.
Brush deformation reads each stamp's old positions before committing writes.
Undo captures each changed 128-entry vertex/mask or face storage node once per
stroke, plus original lengths; unchanged nodes are shared implicitly. Structural
operations retain the affected hierarchy. History keeps at most 256 entries and
128 MiB of snapshot payloads, retaining the newest structural entry even when
that entry alone exceeds the byte budget. Undo and failure rebuild acceleration.

Dynamic topology uses midpoint splits and shortest-safe collapses, a target band
of `[0.3d,d]`, link/boundary/inversion checks, deterministic ordering and a 50,000
operation limit per reflected stamp. Each pass is bounded; protected topology can leave
out-of-band edges, counted in `unresolved_edges`. Screen detail resolves as
`d = pixels * world_per_pixel`. Dyntopo is incompatible with multires or grab.

Multires subdivision splits every triangle into four with shared edge midpoints.
Old vertices retain indices and positions. Per-level object-space residuals are
stored relative to the parent interpolation. Editing a finer level restricts the
shared vertices downward; editing any level prolongs its delta to finer levels.
Unchanged values are never reconstructed on level switches, so round trips retain
exact bits. Coarse rotations do not rotate residual coordinate frames.
Subdivision validates child triangles before committing. Ending a stroke validates
all propagated levels; failure restores the other levels and retains the active
stroke for correction or cancellation.

Voxel remesh requires a closed consistently wound mesh. BVH nearest-triangle
distance supplies the unsigned field; oriented X-ray crossings supply inside
sign. Surface nets averages zero crossings per cell and stitches adjacent cells
around crossing edges. A uniform centroid correction with scale
`cbrt(input_volume / extracted_volume)` must remain in `[0.9,1.1]`, and the final
volume error must be at most 2%. Ambiguous/open output is rejected. Successful
remesh resets levels/masks and is undoable. UVs/materials remain host-owned.

## Agent and acceptance

`regia_agent` exposes `sculpt.begin`, `sculpt.stroke`, `sculpt.end`,
`sculpt.remesh`, `sculpt.set_level`, `sculpt.undo` and `sculpt.stats`. New mesh
initialization, remeshing, level operations, undo, cancellation, multires completion
and adaptive/spaced stroke calls use the shared job registry. Ordinary unspaced
strokes can request `background: true` when their footprint needs a worker.
Mutations require `edit_scene`; stats requires `read`. Stable errors and full
request/result contracts are on the agent page and in schema/contract tables.

Acceptance: 200 explicit samples on a 500,000-triangle sphere replay with identical
hashes and array bytes; undo restores initial bytes; dyntopo split/collapse stays
closed and reaches the requested edge band on the acceptance sphere; multires
round trips retain fine detail and coarse edits propagate; voxel remesh is closed
and within 2% volume. The production-size draw benchmark records CPU mean,
median, p95 and maximum separately from hash/volume work; target one draw step
below 8 ms on the build server. No wall-clock assertion belongs in a test.

## Sources

Selected MIT ports: SculptGL at `8e45dafc0f7906e5238dfffc1a2df742bd25f29d`
(brushes, multires analysis/synthesis and surface nets); mesh-graph at
`c031ade789b8658b9778b2281100b52f868b58bd` (midpoint split and guarded collapse).
The freestyle-sculpt cleanup orchestration at
`7096637ff3c3c645e7ddd4f55e2aab523dc9b715` was reviewed as a MIT reference.
Port headers, `docs/ported-sources.toml`, provenance and the alpha rewrite ledger
record use. BVH storage, explicit sampling, undo nodes and volume correction are
original Regia composition.
