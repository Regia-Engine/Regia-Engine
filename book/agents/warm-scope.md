# Narrower warms: active-frame prepare, runtime terrain, graph passes, cull-none (agents)

Four host calls let a game warm what its opening frame draws and leave the rest for later
(partner requests R66, R67, R74 and R83, ADR-11035). Each keeps the image the same: a pipeline left out is
built later, by a warm worker or on first use, never with a different look.

| Host call | What it builds now | What it leaves for later |
|---|---|---|
| `SceneReadiness::prepare_with(map, ScenePrepareOptions { scope: SceneWarmScope::ActiveFrame, background_future_variants: true, ..Default::default() })` | The frame, completely: meshes, materials, its pipelines (with the temporal passes), its material graphs, the host's other targets, the installed shared pass draw (terrain), the probe capture's configuration, the visibility targets and the window-size targets. | Glass-instance sets (unless the frame draws glass), double-sided twins, the decal receiver, the mid-play passes (TSR, the depth match, the outdoor passes), the blended and transmission variants of every set, streamed-material stand-ins, the level's other graphs. With `background_future_variants` a warm worker builds them after the first scene frame was presented. |
| `TerrainSharedDraw::new_runtime(device, map, layers, config, root_level)` (and `new_runtime_for_lod_height`) | The uploads, the CDLOD pyramid and selection; no pipeline. The shared passes' pipelines are built by the frame or the engine's frame warm, as with `TerrainSharedDraw::new`. | The offscreen (lab) terrain, scatter, scatter shadow, water and sky pipelines and the offscreen hole cut, which only `regia_terrain::gpu::render_offscreen` uses. `set_holes` on a runtime draw builds no pipeline. |
| `FrameRenderer::prewarm_material_graphs_with(device, &graphs, &targets, GraphWarmOptions { passes: GraphPassMask::ALPHA_BLEND, background_rest: true })` | The pipelines of the passes asked for, in each graph set. The set is ready to draw at once for a mesh that draws in those passes. | The set's other pipelines: queued for the warm workers' background build with `background_rest`, else built when a draw first needs one (that mesh draws the standard surface while a warm worker builds it). |
| `FrameRenderer::prewarm_instanced_cull_none(device, target)` | `gpu driven forward (instanced, cull none)` opaque and alpha-tested, `instanced depth (cull none)`, `instanced depth mask (cull none)`. | The per-object cull-none set, the instanced shadow variant and the visibility-buffer rasters that `prewarm_double_sided` also builds. |

## Checking it

`render.scene_ready` answers the prepare's `scope` (`full` or `active_frame`) and
`future_variants`: `off` (a full prepare, or the background tier is off), `waiting` (until the
first scene frame is presented), `queued` (on the optional tier, label
`scene prepare (later variants)` in `render.pipeline_warm` `jobs`), `done` or `failed` (no warm
queue, or the build failed: those variants then build on first use).

```json
{"method": "render.scene_ready"}
-> { "state": "presented", "scope": "active_frame", "future_variants": "done", "pipelines": 53, ... }
```

`render.pipeline_warm` answers `warm_scope`, process counters of the three other calls:

```json
"warm_scope": {
  "graph_pipelines": { "eager": 1, "deferred": 10, "built_later": 0 },
  "instanced_cull_none": { "calls": 1, "variants": 4 },
  "terrain_offscreen": { "eager_sets": 0, "runtime_terrains": 1, "lazy_sets": 0 }
}
```

- `graph_pipelines.eager`: material-graph pipelines built with their set; `deferred`: left out of
  a set's build by `prewarm_material_graphs_with`; `built_later`: of those, built since (a draw
  needed one, or the background build ran). A sky sprite prewarmed for `ALPHA_BLEND` adds 1 to
  `eager` and up to 10 to `deferred`; while no mesh draws it in another pass, `built_later` stays
  until the background build runs.
- `instanced_cull_none`: calls of `prewarm_instanced_cull_none` and the variants they asked for (4
  per call on a GPU-driven device, 0 elsewhere).
- `terrain_offscreen.eager_sets`: terrains whose constructor built the offscreen set;
  `runtime_terrains`: `new_runtime` draws; `lazy_sets`: runtime draws that built the offscreen set
  later for an offscreen operation (0 for a game that draws terrain only through the shared passes).

Recipe for a cold-start check: launch with an empty pipeline cache, `wait_until render.scene_ready
state == "presented"`, read `pipelines` and `first_present_ms`, then `wait_until future_variants ==
"done"` and check `render.pipeline_warm` `pipelines_outside` did not grow on the first shot.

## Notes

- The background tier builds on a renderer of its own that shares the runtime renderer's
  installs (effect layers, GI, probes) and level graphs. Device-level pipelines (TSR, the depth
  match, the outdoor passes) are shared with the game's renderer; the renderer's own sets land in
  the persistent pipeline cache, so their first use in play is a cache hit on Vulkan and DX12.
  On a backend without a pipeline cache they compile on first use, as without the tier.
- Headless hosts that warm render-to-texture views only (`warm_texture_views`) warm the same with
  either scope.
- `GraphWarmOptions::ALL` is `prewarm_material_graphs`. Without running warm workers (tools,
  tests) every pass is built with its set.
