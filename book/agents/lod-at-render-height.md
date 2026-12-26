# Level of detail at the internal height (agents)

A frame drawn below its output size (a render scale under 1) still picked every level of detail for
the output: the mesh LOD switch sizes are scaled to the output height, the streamed scatter's LOD
sizes are fractions of the screen whatever its pixel count, and the terrain draws 32 cells per node
edge. At Very Low (a third of the output: 1280x720 draws 427x240) that put several triangles in
every drawn pixel. Triangles under a pixel cost the forward pass several times their pixels (each
one that covers a pixel centre shades a 2x2 block), and on the Intel N150 they were about a third
of the outdoor frame's GPU work (ADR-10126).

`RenderProfile::lod_at_render_height` (a profile column, ADR-10126) measures all three at the
internal height, `RenderProfile::lod_height(output_height)` = output height times `render_scale`:

| What | Without the column | With it |
|---|---|---|
| Mesh LOD (`MeshLodChain`) | stored switch sizes times `1080 / output height` | times `1080 / lod_height` |
| Streamed scatter (`RuntimeScatter`) | LOD sizes as fractions of the screen height | times `min(1, lod_height / 1080)` (`regia_terrain::scatter_lod_scale`) |
| Terrain mesh (`TerrainSharedDraw`) | 32 cells per node edge | `regia_terrain::gpu::shared_grid_for_render_height(lod_height)`: 32 from 721 rows, 16 from 361, 8 below |

- **Who sets it.** The quality ladder's Very Low (`QualityTier::very_low_columns`). No preset row
  does, so every preset's frame is the frame it was. A host may set it with any row;
  `RenderSettings::preset()` and the systems that pick their tier by preset do not look at it.
- **What it keeps.** The terrain's quadtree is deepened until a leaf cell is one heightfield texel
  whatever the grid, so the ground at the camera is the same mesh; every LOD range is nearer by the
  grid ratio. With the default ranges and a 60° field of view the far cell of each range is 4.9 to
  9.7 px wide at every height from 180 to 1440 rows (`regia_terrain::gpu::shared_cell_px`). The
  scatter's distance fade and streaming range, and the per-pixel terrain normal, do not change.
- **What it costs.** The far mesh is coarser in metres. On the test plain within 200 m the drawn
  surface departs from the heightfield by at most 0.13 m with 32 cells, 0.24 m with 16 and 0.52 m
  with 8, on the map's border row too (the shading still uses the per-pixel normal, so the loss is
  in silhouettes and parallax, not in lighting). In pixels of its own frame the 16-cell grid stays
  under the 32-cell grid's error on its 1440-row design frame up to 540 rows and is 7 % over it at
  720 rows. The border-row defect reported with ADR-10126 (several metres off inside a morph band)
  was in the CPU model of the drawn surface (`regia_terrain::rendered_height`, which the scatter
  seats rocks on), not in the drawn terrain: ADR-10707 fixed it, and no play-area margin is needed.
- **When it applies.** Mesh and scatter LOD follow the profile from the next frame. The terrain
  grid follows a running game: `TerrainSharedDraw::rebuild_for_lod_height` rebuilds the cooked or
  live mesh, the min/max pyramid and the GPU index buffers for the new lod height, and the same
  height again restores the cell count and the vertex positions.
  `TerrainSharedDraw::from_cooked` still builds the 32-cell design grid.
  `TerrainSharedDraw::from_cooked_for_lod_height` builds the grid of that height.
  `TerrainSharedDraw::new_for_lod_height` is the live constructor for one height. A CPU query
  published from that mesh (`TerrainCpuQuery`) hits the displayed surface; a query from an older
  grid, root, revision or height generation refuses.

## Methods

- `render.get_profile` returns `profile.lod_at_render_height`.
- `render.set_profile {"lod_at_render_height": false}` switches it alone (`preset` is optional
  then; a preset in the same call is applied first, and `{"preset": "VeryLow"}` turns it on). Not
  persisted. The preset and the tier other systems read do not move.
- `terrain.scatter` shows the effect on the scatter (`per_lod` counts of the last frame), and
  `render.frame_work` the triangles of direct draws.

```json
{"method": "render.set_profile", "params": {"preset": "VeryLow"}}
{"method": "render.get_profile", "params": {}}
{"method": "render.set_profile", "params": {"lod_at_render_height": false}}
```

To compare on a device: take `play.hitch_report` and `seeing.screenshot` with the column on, switch
it off, wait a second for the scatter's cross-fade, and take both again. The showcase's
`SHOWCASE_TERRAIN_LOD_HEIGHT=<rows>` builds the terrain grid of that height whatever the profile
(1440 is the default grid), for the terrain's share alone.
