# Forest to the horizon

A fixed forest of about nineteen thousand trees, three canopy species and an understory, on a few kilometres of terrain. The same seed, heightfield and camera paths produce the same placement and the same frame counters (ADR-16494). The numbers are this forest's own measurements.

The example `forest_horizon` prints one row per quality tier and camera path. Tiers are `low`, `medium`, `high`, `ultra` and `no_lod`. Paths are `overview` (hilltop), `floor` (a walk) and `flight` (above the canopy). `no_lod` forces every emitted mesh to LOD 0 and turns impostors off. The row says whether that full-mesh reference fits in an 8 GiB byte ceiling (unique LOD 0 meshes plus a record per instance). It does not draw a second copy of every tree when the ceiling says it does not fit.

`submitted` is `color_triangles`: triangles of color draws `collect` emits. A shadow-only draw is not included. `in_view` is `visible_triangles`: that count for instances whose bounding sphere meets the CPU frustum. It is not a GPU Hi-Z count. `mesh` is the sum of `per_lod`. `fading` is `fading` plus `lod_fading` plus `impostor_band`. `impostor` counts resident instances past the mesh fade that an impostor covers, including off-screen ones in that band. `culled` is the rest (holes, outside the fade, or outside the view). `portal_culled` stays its own counter and can also land in `culled` or `impostor`. Full impostors are not color meshes. With the debug view on, each of them also emits a coarse stand-in so the color is visible. Those stand-in triangles are not added to `submitted` or `in_view`.

CPU milliseconds are measured only when the caller asks. A measured collect includes the calling thread's wait for the parallel collect pool.

## `render.view_mode`

Omit `mode` to read the current debug view. Pass a string to set it. The names are the same list as `render.set_debug_view`, including `scatter_lod`.

```
render.view_mode { "mode": "scatter_lod" }
```

`scatter_lod` keeps lit shading and colors each scatter instance: mesh LOD 0 green, LOD 1 yellow, LOD 2 orange, LOD 3 and coarser red, fading magenta, impostor cyan. It turns `crowd_lod` off. Any other mode turns `scatter_lod` off. If both overlays were on, a read reports `scatter_lod`.

A missing `DebugView` is `F0003`. An unknown mode is `F0002`. A non-string `mode` is `F0002`. The method can change the view, so it needs edit permission. `render.get_debug_view` is the read-only query and reports `scatter_lod` while that overlay is on.

`render.set_debug_view { "mode": "scatter_lod" }` sets the same overlay.

The editor viewport and the rendering-debug panel list **Scatter LOD** (`editor.set_viewport` view mode `scatter_lod`). The overlay follows the active pane. It is applied when that UI runs, so a change can show on the next frame.

The perf-budget row `forest_horizon_overview_high_triangles` is informational. It is not enforced.

A horizon field places at most 32 tiles in one update (`SCATTER_FRAME_TILE_BUDGET`) unless a caller set another budget. `sample_pose` keeps calling update until the pose is resident, then drops LOD history and collects, so the printed counters are the settled picture. `FOREST_HORIZON_PHASES=1` walks the path one frame at a time after the first pose has settled and prints p50, p95 and max CPU milliseconds for scan, place, evict, sort, re-sit and collect. The perf-budget row `scatter_cpu_frame_p95_us` is that p95 on the small forest. It is informational. It is not enforced. No agent method was added.
