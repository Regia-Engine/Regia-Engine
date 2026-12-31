# Mesh-layer seams

A cooked `<map>.meshlayers` file is the one triangle store (spec 121). This page is the run-time seam
on top of it (ADR-8291, spec 26 § 2a): the zipper, the ground collar, and `terrain.seam_report`.
The formats themselves are on [terrain-mesh-layers-formats](terrain-mesh-layers-formats.md).
The agent methods over the cooked geometry, `terrain.surface_at`, `terrain.segment`, `terrain.mesh_layers`,
`terrain.bake_report` and `terrain.blockers` (spec 121 § 12, ADR-8386, ADR-8627), are at the end of
this page. There is one `terrain.mesh_layers`: the level's chunks and the cooked geometry answer
together.

The raster does not draw the band. That draw is a later change. Physics, the path tracer and the bake
read the collar. The collar replaces the temporary band W-10 stored on the canonical triangles.

## What the cook's zipper writes

For a Passages source the zipper reads a partner game's pinned mesher output and W-10's ring pin. It does not
move the pinned mesher's vertices. It joins the authored open boundary to the lattice ring by arc
length (Turk and Levoy, SIGGRAPH 1994), adds a vertical skirt of `skirt_m` (default 0.25 m) facing
out of the hole, and moves throat triangles (inside the footprint and less than `throat_m`, default
2 m, under the LOD-0 ground) from the body into the band.

Refusals, as `SeamCookError::code()`:

| Code | When |
| --- | --- |
| `seam_loop_missing` | no boundary loop stays within `max_stitch_gap_m` (default 1 m) of the ring |
| `seam_strip_folds` | the strip's triangles do not share a facing after one flip |
| `seam_above_ground` | an authored loop vertex outside the cut sits more than 1 cm above the LOD-0 ground |

A closed mouth keeps the mesh and draws no band and no throat.

Collision-sourced layers can pin their open-boundary vertices (`TunnelMeshOptions { pin_boundary: true }`,
default false). The default mesh is unchanged. `TunnelDetail` did not grow a field.

## terrain.seam_report

```json
{ "hole": "north_mouth", "pass": "main", "eye": [12.0, -4.0], "texel_m": 0.5 }
```

Read-only. Measures every open mouth, or one `hole`.

- `hole` (optional): a filled mouth's id. Omit it to walk every mouth.
- `pass` (optional): `main` (the camera's `select_nodes`) or `cascade0`, `cascade1`, `cascade2`,
  `cascade3` (`select_nodes_min_level`, the same stop the shadow cascades use). Default `main`.
- `eye` (optional): `[x, z]` in metres. Omitted, the lowest `Camera`'s translation is used, otherwise
  the origin.
- `texel_m` (optional): cascade texel in metres. Default is half of that cascade's historical cell,
  so cascade k stops at level k. Ignored for `main`.

The reply is `{ pass, eye, mouths, max_gap_m, max_lip_m, worst_at, ring_vertices }`. `mouths` is
`{ hole, open }` for each mouth walked. Gap is drawn terrain above the ring; lip is the ring above
the drawn terrain. Samples sit on the unmorphed lattice edge. The render budget is 1e-4 m.
A closed mouth adds no ring vertices and no gap.

No `Terrain` and no `hole` answers an empty report (`max_gap_m` 0, `mouths` []). That is also the
answer when mesh layers are absent and `hole` is omitted.

Errors:

| Code | When |
| --- | --- |
| `unknown_hole` | `hole` is not a named hole and no mesh layer fills it, or there is no terrain |
| `hole_not_filled` | the named hole exists and no mouth fills it |
| `F0002` | `pass`, `eye` or `texel_m` is the wrong shape |

A height edit under a mouth (`terrain.patch_heights`, a crater) rebuilds the band's LOD-0 heights
and the collar inside the dirty rectangle and bumps `TerrainMeshLayers::generation`. It does not
move a ring vertex's XZ. Changing the footprint of a filled hole is `hole_filled_by_layer` on
`terrain.set_hole` (see [terrain runtime](terrain-runtime.md)).

## Level-0 pitch

CDLOD level 0 nests in the lattice. When the caller asks for the full-detail root and that root's
cell count is larger than the sample intervals `n - 1`, the quadtree span is `W * cells / (n - 1)`
and the level-0 pitch is `W / (n - 1)`, the lattice pitch. A 4096-sample map overshoots the map by
one sample. Every other root, including a coarser root on the same map, keeps `world_width` with no
extra arithmetic, so a map that already nests is bit-identical.

## Layer chunks: cook, streaming and LOD (ADR-8398)

`regia_asset_pipeline::terrain_mesh_layers::cook_mesh_layers` writes the cooked `<map>.meshlayers`
next to the map. Its canonical section is `regia_world_geom::cook::cook`'s, byte for byte (one
writer, one `content_hash`). The cook then cuts each layer's canonical triangles on the CDLOD node
grid at the chunk level: the coarsest level whose node is at most `chunk_m` (default 64 m). A
triangle goes to the chunk that holds its XZ centroid, so two neighbors share their border
vertices bit for bit. LOD `i` (up to 4 LODs, at most `root_level + 1`) is simplified with meshopt
to an absolute error of at most the terrain's level-`i` cell (`node_world_size(i) / grid_size`).
Chunk borders are locked, and so is every vertex within the layer's `max_stitch_gap_m` of a mouth
ring. Each LOD is a `CookedMesh` v4 sub-asset of the map, `meshlayers/<layer>/<x>_<z>/lod<i>`, in
the cooked cache. The layer table (`TerrainMeshLayersCooked`, version 2) is the file's chunk
section, stored after W-07's presentation section (ADR-8576). An unchanged input writes nothing.

The level-terrain load reads `<map>.meshlayers` and puts `TerrainMeshLayers` on the terrain
entity. A map without the file gets no component and draws as before. A file that does not load
is logged with its code and gives no layers. The load does not fail.

`TerrainLayerStream` (a resource; `TerrainPlugin` drives it each `Update`) wants a chunk while
its rectangle is within `visible_radius` of a `StreamViews` source. A chunk draws LOD `i` while
its rectangle distance is in `[range(i - 1), range(i))`, with `range(l) = range_factor *
node_world_size(l)`: the terrain's own ranges. The coarsest LOD of every chunk stays resident for
the life of the layers. Finer LODs fit in `budget_bytes`, nearest chunk first, ties in
`(layer, z, x)` order. While a chunk's wanted LOD waits for its load, the stream keeps drawing
the LOD it drew last when its bytes above the pending LOD's fit in the remaining budget, and
otherwise draws its coarsest LOD until the load lands (ADR-14179). One entity per
drawn chunk: `MeshRenderer`, `MapLayer(map_layer)`, `TerrainLayerChunk { layer, node, lod }`,
and `NotShadowCaster` when the layer's `cast_shadows` is false. The chunks draw with the standard
opaque forward set, which the frame warm builds, so a chunk that streams in compiles no pipeline.

### Volume layers (ADR-10071)

A `Volume { sdf, iso, cell_m }` layer cooks through
`cook_mesh_layers_with_volumes(request, &[VolumeSource])`: the host gives the `SdfField` for each
`sdf` name, or `sdf` is the path of a `.voxfield` file (below). The field is meshed by dual contouring and clipped
under the LOD-0 ground; the clipped mesh is the layer's canonical (query) triangles, and each clip
loop the layer fills is that hole's footprint, so the cut, collar and zipper are the same as for
a `Passages` layer. `terrain.mesh_layers`, `terrain.surface_at` and `terrain.bake_report` read a
volume layer like any other; no method is added. Codes: `cook_not_built` (a `Volume` layer with
no source and no `.voxfield` path), `meshlayers_volume_mesh`, `meshlayers_volume_grid`, `meshlayers_volume_mouths`. Guide:
[Volumetric terrain](../user-guide/volume-mesh.md#volumes-as-terrain-mesh-layers-adr-10071).

A canonical Volume layer whose `sdf` ends in `.voxfield` cooks from that file with no host field
(ADR-13978); `regia terrain cook` reads it too. The file must hold one volume, `iso` must be 0 and
`cell_m` must be the file's voxel edge in meters. A host's `VolumeSource` for the same name wins.
Codes: `input_missing` (no such file), `meshlayers_volume_grid` (volume count, `iso` or `cell_m`), and
the decoder's `voxfield_bad_magic`, `voxfield_newer_version`, `voxfield_corrupt`,
`voxfield_hash_mismatch`. Check a file alone with [`regia voxel hash`](../reference/cli.md#regia-voxel).
A render-only Volume layer is still `cook_not_built`.

### Voxel volumes (ADR-16872)

`voxel_volumes` in `<map>.meshlayers.ron` lists boxes of rock that later builds can dig. The fields
are in `docs/formats/terrain.md` § 12. The cook fills each box from the ground and from the mesh
layers that lie whole inside it, then applies the volume's `ops` file. It writes the field to
`<map>.voxfield` beside `<map>.meshlayers`, and a table of the volumes into the cooked file.

A volume is the only rock where it stands: the layer triangles inside it leave the cooked file. The
level loader and the renderer do not read `<map>.voxfield` yet, so do not ship a map with a volume. A
build whose world geometry has no `d2_voxels` feature refuses the cooked file.

A host that loads both files itself (`WorldGeom::from_cooked_with_voxels`, ADR-16918) gets the volume in
every simulation query. Inside the volume's rectangle the field answers and the ground does not: a hit
there has `kind` `voxel`, the volume's material and no `tri`. `GeomState::apply_voxel_op` carves, fills
or paints and returns the changed bricks. The state hash and the snapshot hold what was dug.
`WorldGeom::handshake` is what two lockstep peers compare before a match. A `terrain.ground_edit` that
reaches into a volume's box is refused with `edit_in_voxel_volume`.

Each check below is a row of `terrain.bake_report` and `regia terrain check-layers`, passed or not,
on a map with volumes. None can be waived. `location` names the volume.

| Code | What to change |
|---|---|
| `voxel_volumes_touch` | move the two named boxes apart; the cook snaps a box outward to whole bricks (8 voxels) |
| `voxel_volume_too_large` | a box over 128 bricks on an axis, or over 64 volumes: use a coarser `voxel_mm`, or fewer or smaller boxes |
| `voxel_ground_outside_box` | raise the top or lower the bottom so the ground stays inside, 4 or more voxels off both |
| `layer_crosses_voxel_volume` | move the box so the named layer is whole inside or whole outside it |
| `blocker_in_voxel_volume` | move the blocker out; a collapse inside a volume is a `Fill` op |
| `voxel_ring_step` | the field and the ground differ by more than `voxel_seam_mm` (10) at the edge: keep `ops` off the edge, use finer voxels, or put the edge on smoother ground |
| `voxel_over_budget` | the field is over the cap: `[terrain] voxel_field_cap_mib` in `Regia.toml`, 1024 by default |

Other codes: `meshlayers_invalid` (a bad box, material or `ops` file), `input_missing` (no such `ops`
file) and `voxel_field_cap_invalid` (the cap in `Regia.toml` is not a whole number of MiB).

### glTF and collision layers (ADR-10738)

A `Gltf { path, node, collision_node }` or `Collision { path, detail }` layer cooks through
`cook_mesh_layers` with nothing extra from the host: the cook reads the binary glTF (`.glb`) at
`path` in the map frame (world metres, no axis conversion, node transforms applied in `f64`; a
mirroring transform keeps the outward winding). The canonical (query) triangles are the
`collision_node` subtree when it is named, else the `node` subtree, else the whole default scene
for `Gltf`, and the whole default scene for `Collision`. Each becomes a floor, roof or wall by its
normal (45 degrees), as for a volume. A `Collision` layer cooks with zero `detail` only: a
displacement sum over 0.05 m is `render_off_collision`, a smaller non-zero one `cook_not_built`
(displaced detail is not built).

Blocker plugs: a blocker of such a layer names, in `passage`, the glTF node that holds its plug
(`from_s_m` and `to_s_m` are validated as for any blocker and not read). The node's subtree is
left out of the canonical triangles and cooked after them as the plug's triangles (kind
`Blocker`), in a section of its own (`source` `<layer>/<node>`, no portals) that `terrain.blockers`
lists and `GeomState::set_blocker` flips like a passage plug. A `Volume` layer with a blocker is
`cook_not_built` (a volume has no plug geometry).

Mouths: a boundary edge of the welded mesh (an edge of one triangle) chains into loops, and a
loop whose every vertex lies within `max_stitch_gap_m` of the LOD-0 ground is a mouth loop. The
layer's `fills` take the mouth loops in `(z, x)` order, each loop's XZ polygon is that hole's
footprint, and the cut, collar and zipper are the same as for any layer. Codes:
`meshlayers_mesh_source` (the file is not a binary glTF, a named node is missing or used twice, a
primitive is not triangles, no canonical triangles) and `meshlayers_mesh_mouths` (the mouth loops
do not match `fills`, or one is not star-shaped from its mean point).

Chunk materials join the frame warm (KI-WD-017): the layer stream hands the distinct resolved
layer materials to `FrameRenderer::set_warm_materials("terrain_mesh_layers", ..)`, so the next
frame warm builds the variants a double-sided, transmissive, filmed or graph layer material draws
with, and a chunk that streams in after the warm compiles nothing.

## `regia cook` and levels (ADR-8451)

`regia cook` (any `cook_project` call) cooks the mesh layers of every level that has them, with no
flag. A level has them when its `terrain` block names a heightfield (`layers`) and its map has a
`<map stem>.meshlayers.ron` next to it. The sim ground is the cooked heightfield with the block's
mapping: `width_m` is `world_width_m` (else the cooked index's `size_m`, else one metre a sample),
the height of one count is `height_scale_m / 65535`, and count 0 is `height_offset_m`. The run-time
terrain load reads the same values (`regia_terrain::load_level_ground`). When the cooked terrain
index carries a count mapping (ADR-8471), the mapping decides instead, as it does for the run-time
terrain (ADR-8842): `width_m` is `(n - 1) * cell_m`, one count is `meters_per_count`, count 0 is
`-zero_counts * meters_per_count`, and the block's scale and offset do not apply. A block
`world_width_m` that contradicts the mapping fails with `level_terrain_mapping`, and a grid whose
center is not the origin with `meshlayers_ground_offset`. The pass writes
`<map stem>.meshlayers` next to the map, the chunk LODs into the platform's cooked cache, and one
manifest row per chunk LOD, `assets/<map stem>.meshlayers.ron#meshlayers/<layer>/<x>_<z>/lod<i>`,
so the paks carry them. An unchanged level writes nothing. Two levels that name one map with the
same ground cook it once.

A layer's `material` resolves like an asset-registry lookup: an asset id written as text, an
`assets/` path, or a path under `assets/`. It must be a cooked `CookedStandardMaterial`, and the
presentation stores its id (`material_id`). There is no fallback: a missing material fails the
cook. An empty `material` is the default rock. At run time the chunks draw the material with its
texture slots, through the asset server.

Cook errors (in the `regia cook` report, keyed by the level path, the code in the message):

| Code | Meaning |
| --- | --- |
| `meshlayers_material_missing` | a layer's `material` names no cooked asset of the project |
| `meshlayers_material_type` | a layer's `material` names an asset that is not a `CookedStandardMaterial` |
| `meshlayers_no_heightfield` | the map has a `.meshlayers.ron`, but the level's terrain block names no `layers` file |
| `meshlayers_ground_not_square` | the cooked heightfield is not square (the sim ground lattice is) |
| `meshlayers_ground_offset` | the cooked count mapping (ADR-8471) centers the ground away from the origin; the sim ground lattice is centered on it, so set `sample0_x_m` and `sample0_z_m` to `-(n - 1) * cell_m / 2` (ADR-8842) |
| `meshlayers_level_conflict` | two levels name the same map with a different map id or height mapping; the map is not cooked |
| `meshlayers_volume_mesh` | a `Volume` layer's field did not mesh (a non-finite sample or gradient, a grid the mesher refuses; ADR-10071) |
| `meshlayers_volume_grid` | a `Volume` layer's `cell_m`, `iso` or meshed box cannot form a grid |
| `meshlayers_volume_mouths` | a `Volume` layer's clip loops on the ground do not match its `fills` (count, an open chain, or a loop not star-shaped from its mean point) |
| `meshlayers_mesh_source` | a `Gltf` or `Collision` layer's glTF does not read: not a binary glTF, a named node (`node`, `collision_node`, a blocker's `passage`) missing or used twice, a primitive that is not triangles, or no canonical triangles (ADR-10738) |
| `meshlayers_mesh_mouths` | a `Gltf` or `Collision` layer's boundary loops on the ground do not match its `fills` (count, or a loop not star-shaped from its mean point; ADR-10738) |
| `meshlayers_level_read` | the level or its `LevelSettings` do not read |
| `level_terrain_*` | the level's terrain block or its files ([Level terrain](level-terrain.md)) |

Run-time log code: `meshlayers_material_load` (a resolved material did not load; the layer draws
the default rock and the error is logged). Lightmap binding (ADR-16579): each streamed chunk entity
carries `regia_render::lightmap::LayerChunkLightmapKey { layer, x, z, lod }`, and
`regia bake-lightmaps --scene` emits stable `meshlayer:<layer>/<x>_<z>` entries in `.flmap` v7 so
LOD 0 chunks bind deterministically by key (see
[Cooked UV2 and terrain mesh-layer chunk lightmaps](kib-asset-cooked-lightmap.md)).

Chunk normals are shared across chunk borders: the cook sums area-weighted face normals over the
whole layer before it cuts it into chunks, so a vertex on a border has the same normal (and the same
box-projected UV) in every chunk and LOD that holds it. There is no lighting seam at a border, also
where neighbors draw different LODs. The chunk importer is 1.1.0, and the presentation records it,
so chunks cooked by 1.0.0 cook again. LOD cross-fade is not built.

## terrain.mesh_layers

Parameters: `map`, `section` (both optional). `{}` →

```text
{ loaded, map, layers: [{ id, chunks, lods, triangles, map_layer, cast_shadows, collider, material, material_id }],
  chunks, grid: { chunk_level, chunk_m, root_level, span_m, range_factor } | null, mouths, sections,
  portals, blockers, resident_bytes, content_hash, generation, geom_generation, shells, cover_windows,
  stream, layer_reports, mouth_reports, section_rows, portal_rows, blocker_rows }
```

Read-only. One method reads two sources (ADR-8576 item 6, ADR-8627):

- **The level's `regia_terrain::TerrainMeshLayers` component** (a level load puts it on the
  terrain entity): `layers`, `chunks` (a count), `grid`, `mouths` (the filled holes' ids),
  `generation` (bumped by a mouth or height edit), and `stream`.
- **The agent's `regia_agent::terrain_mesh_layers::TerrainMeshLayers` resource** (a host inserts it
  after a cook, for the other three methods): `map`, `geom_generation` (the blocker generation
  `terrain.surface_at` and `terrain.blockers` answer as `generation`), and the rows
  `layer_reports` (the cook's per-layer `{ id, triangles, welded_vertices, trimmed_triangles,
  degenerate_triangles, render_triangles, sections, plug_triangles, skylight_segments_opened }`),
  `mouth_reports` (`{ id, layer, cut_triangles, collar_triangles }`), `section_rows` (`{ id,
  source, covered, blocker, portals, triangles }`), `portal_rows` (`{ id, sides, mouth, nav_mm,
  blocker }`) and `blocker_rows` (`{ id, section, active }`). Without the resource `map` and
  `geom_generation` are `null` and the rows are `[]`; without a cook report on it,
  `layer_reports` and `mouth_reports` are `[]`.

`sections`, `portals` and `blockers` are counts, and they, `resident_bytes` and `content_hash` (64
lowercase hex characters) describe the resource's geometry when the resource is present, otherwise
the component's. `section` keeps only that section's plugs in `blocker_rows`; every other key
stays complete.

`material` is the layer's path as written; `material_id` is the cooked material it resolved to
(an asset id as text), or `null` for the default rock (ADR-8451).

`stream` is `null` without a `TerrainLayerStream`, otherwise `{ resident: [lod0, lod1, lod2,
lod3], pending, bytes, budget_bytes, coarsest_bytes, resident_bytes, coarsest_resident_bytes, drawn,
wanted, loads, evictions, failed, visible_radius, fade_frames, fading, cell_tagged }`. `resident` counts meshes per LOD. `pending`
counts finer LODs inside the budget that are not loaded yet. `bytes` includes the coarsest set
(`coarsest_bytes`).

`fade_frames` is the LOD cross-fade length (`TerrainLayerStream::fade_frames`, default 8, the switch
frame included; 0 or 1 switch at once) and `fading` the chunks in a cross-fade after the last frame
(ADR-8842). During a fade a chunk has two `TerrainLayerChunk` entities, the incoming LOD with
`MeshLodFade(c)` and the outgoing one with `MeshLodFade(-c)`, so every pixel is drawn by one of
them; `bytes` does not count an outgoing mesh the stream already evicted (its entity keeps it until
the fade ends).

Each streamed chunk entity with canonical triangles carries `LayerChunkCells`: the visibility cells
(`section id + 1`, as `<map>.viscells.ron` numbers them) of the canonical triangles the cook bins
into that chunk, ascending, and `unsectioned` when the chunk also holds triangles of no section. A
chunk whose triangles are all in one section also carries `VisCell(cell)`, so the portal cull
(`book/agents/viscells.md`) leaves it out with its cell; a chunk spanning several cells, or holding
unsectioned triangles, has no `VisCell` and draws from every cell. `cell_tagged` counts the chunk
entities with a `VisCell` after the last frame (ADR-14800).

`bytes` and `budget_bytes` are cooked bytes: each chunk LOD's record in the presentation section,
the unit the budget counts in before a mesh loads. The memory the resident meshes hold is
`resident_bytes` (`coarsest_resident_bytes` for the coarsest set): their 96-byte render vertices and
`u32` indices. That is the layer geometry's RAM, and the size the renderer uploads per drawn mesh.
On Switchbacks it is about 3.5 times `bytes`. Read it for a RAM, VRAM or Deck layer budget
(ADR-8873).

A world with neither source answers `loaded: false` with zero counts, `null` hash and empty lists,
never `no_world_geom`: a map without `<map>.meshlayers` is the ordinary case. `map` and `section`
are then not checked (there is nothing to check them against).

| Code | Meaning |
| --- | --- |
| `layers_loading` | `TerrainMeshLayersLoading` is present (this wins over `loaded: false`) |
| `unknown_section` | `section` is not a section id of the cooked geometry |
| `F0003` | `map` does not name the resource's map |
| `F0002` | a parameter other than `map` and `section`, or one of the wrong type |

Load codes (logged by the level load, refused by name by the fuzz target `terrain.mesh_layers_cooked`):

| Code | Meaning |
| --- | --- |
| `meshlayers_presentation_newer` | the chunk section (ADR-8576) was written by a newer engine: cook again |
| `meshlayers_presentation_stale` | the chunk section was written by an older engine (version 1 has no `material_id`): cook again (a version-2 section, from v0.6.0, loads with `collider` false, ADR-8872) |
| `meshlayers_presentation_corrupt` | the chunk section does not decode, or a chunk is outside the grid, unsorted or has 0 or more than 4 LODs |

Cook codes (`MeshLayersCookError::code`): W-06's cook codes, plus `meshlayers_cook_io` (a file
could not be written) and `meshlayers_cook_mesh` (a chunk mesh did not pack).

## Joins: picks, the reference trace, shadows and colliders (ADR-8537)

A terrain with `TerrainMeshLayers` is picked as it is drawn. `world.pick` and `terrain.raycast` cut a filled hole on
its lattice triangles (`HolesMask::contains_drawn`, the CPU mirror of the drawn cut), so ground the lattice keeps is
hit even inside the hole's coverage shape. An open mouth's band and throat at LOD 0 are terrain surface: a ray that
meets them reports `surface: "terrain"`, layer 0 and the terrain entity. A ray into the cut hits the band or the layer's
chunk entities (on the layer's `MapLayer`), never the cut ground. Without the component the pick is unchanged.
No new methods or error codes: `world.pick` and `terrain.raycast` keep their parameters and replies.

`seeing.reference_trace` with scene `current` adds each open mouth's band and collar to the traced export beside the
reference heightfield (which drops every cell touching a hole), as instances with mesh keys
`REFERENCE_PIECE_TAG | mouth << 1 | collar`; the reply's `instances` and `meshes` counts include them. Resident chunk
entities are traced at the LOD they draw.

Chunk entities of a layer with `cast_shadows: false` carry `NotShadowCaster` and stay out of every shadow view; the
other layers' chunks cast.

`TerrainMeshLayers::collider_pieces()` gives the canonical triangles (never the render LODs or the band) per layer and
chunk, for hosts that do not lockstep. A lockstep sim uses `regia_world_geom`'s queries instead. To collide with them
on a tiled terrain, put `regia_physics::TerrainLayerColliders` on the terrain entity (next to its heightfield
`Collider` and `TerrainTileCollision`), with each piece moved into the heightfield's frame (minus the field's center:
the body plus the collider offset). A piece is a `TriMesh` on the terrain's static body while a built tile is under
its chunk, is built in the tile's fixed step within `max_tiles_per_step`, and a hit on it reports the terrain entity.
Without `TerrainTileCollision` (an untiled body) the pieces of each layer (`TerrainColliderPiece::layer`) are one
`TriMesh` on the terrain's body, built in the fixed step after the component, the collider or the body changed, all at
once, and not counted in the tile counters (ADR-8872). The cooked file carries each layer's `collider` flag (chunk
section version 3, ADR-8872): `TerrainMeshLayers::cooked_collider_pieces()` gives the pieces of the flagged layers, and
`terrain.mesh_layers` rows report it as `collider`. The level loader does not insert the component (the heightfield
collider is the host's); the host builds it from `cooked_collider_pieces`. The GI bake join is not built yet (ADR-8537).

With scene `current`, `seeing.reference_trace` also traces every layer chunk the frame drew at LOD 0 (ADR-8872): the
chunk's export instances point at its cooked LOD 0 (keys `REFERENCE_CHUNK_TAG | layer << 32 | z << 16 | x`), read as
the stream reads it (the asset server, else the cooked directory). The range is the drawn set: chunks outside the
stream's visible radius are in neither the raster frame nor the trace. The status reply's `scene_info` then has
`mesh_layer_chunks: { lod0, swapped, failed }` (`lod0` counts every drawn chunk traced at LOD 0, `swapped` the ones the
frame drew coarser); a LOD 0 that does not load keeps its drawn LOD, counts in `failed` and logs the warning code
`meshlayers_reference_lod0`. Without layer chunks the key is absent.

```rust,wrap
# use regia::prelude::*;
# let layers: &regia_terrain::TerrainMeshLayers = todo!();
# let (origin, dir) = ([0.0_f32, 50.0, 0.0], [0.0_f32, -1.0, 0.0]);
# let c = [0.0_f32, 0.0];
# let mut commands: Commands = todo!();
# let terrain: Entity = todo!();
let hit = layers.raycast_bands(origin, dir, 500.0); // Option<BandHit>: hole, distance, point, normal
let pieces = layers.cooked_collider_pieces();      // Vec<LayerColliderPiece> of the `collider: true` layers
// Field center `c` (world XZ of the heightfield's center; 0, 0 for a world-centred map on a body at the origin).
let colliders = regia_physics::TerrainLayerColliders {
    pieces: pieces
        .iter()
        .map(|p| regia_physics::TerrainColliderPiece {
            layer: p.layer,
            rect: p.rect.map(|r| [r[0] - c[0], r[1] - c[1], r[2]]),
            triangles: p.triangles.iter().map(|t| t.map(|v| [v[0] - c[0], v[1], v[2] - c[1]])).collect(),
        })
        .collect(),
};
commands.entity(terrain).insert(colliders);
```

## The drawn cut (lattice windows)

A mouth a cooked mesh layer fills is cut on the ground lattice (ADR-8470): `TerrainPlugin`'s
`sync_mesh_layer_lattice` hands the open mouths' cooked cut to the draw whenever `TerrainMeshLayers`
changes, and every terrain pass discards a pixel whose pre-morph grid position lies on a cut
lattice triangle. Other holes keep their coverage windows. Cliff relief is off within two lattice
cells of the cut.

To check the cut from a test or a tool, `TerrainMeshLayers::cuts(map, x, z)` answers what the GPU
draws at a pre-morph grid point, and `TerrainMeshLayers::lattice_hole_cut(map)` gives the windows
(`None` when the cooked lattice is not the map's sample grid: the mouths then draw from their
coverage windows). There is no new agent method in this step: `terrain.holes` still lists the named
holes, and the band and the per-pass `terrain.seam_report` come with the band draw.

### `terrain.seam_report` on the drawn passes

When the host inserts the draw's `TerrainSharedDraw::draw_passes_handle()` as a resource (next to
`holes_handle()`), the draw publishes every pass it ran for the host camera each frame: `main` and
each active `cascade0`..`cascade3`, with the selection it drew and the eye it morphed around.
`terrain.seam_report` without `eye` and `texel_m` then measures a drawn pass on exactly that
selection and eye: `source` is `draw`. A pass the draw did not run, an explicit `eye` or `texel_m`,
or no linked handle selects again as before (`source` is `selected`). `passes` lists the passes
drawn last frame (empty without the handle). No new error codes.

## Cooked-geometry methods

`terrain.surface_at`, `terrain.bake_report`, `terrain.blockers`, `terrain.ground_edit` and
`terrain.ground_edits` read the cooked `TerrainMeshLayers` resource (`geom`, `state`, `report`,
`bake`, `map`, `sim_owned`). While `TerrainMeshLayersLoading` is present, each method,
`terrain.mesh_layers` too, answers `layers_loading`.

A host inserts the resource after a cook. A level load fills it too (KI-WD-023, ADR-10491): the level
spawns the `regia_terrain::TerrainMeshLayers` component from its `<map>.meshlayers`, and `AgentPlugin`
mirrors that component's geometry into the resource in `PreUpdate`, before the dispatcher, so the
methods answer on the next frame. The mirrored resource has a fresh `state`, no cook report and no
bake report (the cooked file carries neither, so `terrain.bake_report` answers `no_bake_report`), the
map named after the level's side files (`maps/canyon` is `canyon`) and `sim_owned: false`. It keeps
its state (blocker flips, ground edits) while the level holds the same geometry, is replaced when the
level loads another file, and is removed when the level's geometry goes. A resource the host inserted
itself is never replaced or removed, including a host takeover after the mirror was created.
Resource replacement revokes mirror ownership immediately (ADR-10783); ordinary blocker and ground
edits retain it. Queued mirror changes recheck ownership when they apply, so a host insert that lands
after the mirror system reads the world also wins. Removing an owned mirrored resource allows the level to be mirrored again next
frame. The mirror copies the geometry once per loaded file (the component and the resource each
hold one copy).

The caller adds its own waist reach before `terrain.surface_at`. A body usually asks at origin plus
0.9 m. The kernel uses `near_y` as given and does not add or subtract that reach.

## terrain.surface_at

Parameters: `points` (required), `tolerance_m`, `map`, `section`.

`points` is an array of `[x, z, near_y]` in metres, at most 64. `tolerance_m` is metres added to `near_y` when the floor under the point is chosen (default 0). `map` is the loaded map id. `section` is a cooked section id. On this method `section` is checked and does not filter `points`.

The reply is `{ generation, results }`. Each result has `at` (the `f32` query `[x, z, near_y]`), `section` (the support floor's section, or null outdoors), `under`, `over` and `support`. `support` is `{ floor, ceiling }`. `under` and `over` come from `surface_at` at the same height and `tolerance_m`. A hit is `{ y, normal, kind, material, section, tri }`. `kind` is `ground`, `floor`, `roof`, `wall`, `blocker` or `voxel` (a [voxel volume](#voxel-volumes-adr-16872)). `tri` is `{ layer, triangle }` or null. `ceiling`, `under` and `over` are null when that surface is absent.

An empty `points` array returns `results: []`.

## terrain.segment

Parameters: `from`, `to` (both required), `mask`, `map`.

The first solid surface between two points, from `WorldGeom::segment`: the call a projectile or a line of
sight uses. `from` and `to` are `[x, y, z]` in meters, inside the map and within 16777 m of height 0.
`mask` is an array of the surface kinds to test, out of `ground`, `floor`, `roof`, `wall`, `blocker` and
`voxel`; without it every kind counts. An empty `mask` tests nothing.

The reply is `{ generation, hit }`. `hit` is null when nothing is in the way, else
`{ t, point, kind, section, tri }`: `t` is the fraction of the way from `from` to `to`, and `tri` is
`{ layer, triangle }`, null for the ground and for a voxel volume. `section` is the triangle's section or null.

## terrain.bake_report

Parameter: `map`.

The reply is the cook's `TerrainBakeReport` (`regia_world_geom::checks`, the `bake` field of the
resource, `CookOutput::bake_report` of the cook) plus the loaded geometry and the cook report's
counts: `{ map, generation, content_hash, resident_bytes, passed, waived, failure, ground_mode,
memory_bytes, report_content_hash, welded_vertices, trimmed_triangles, ground, checks, facets }`.

`checks` lists every spec 121 § 10 check the cook ran, passed ones included, in the cook's order,
each `{ code, passed, waived, location, measured, triangles, triangle_hash }` plus `fits` and
`tiles` on a `ground_over_budget` row that has them: the rows `regia terrain check --json` prints.
`passed` is true when no unwaived failure remains; `failure` is then `null`, otherwise the first
unwaived failure's code. `waived` counts the failures an authored waiver covers. `ground_mode` and
`memory_bytes` are the authored ground mode and its spec 121 § 11 sim-ground bytes.
`report_content_hash` is the hash the cook checked; compare it with `content_hash` to see whether
the loaded geometry is the one the report describes.

A check whose sweep input is missing fails at `location` `input_missing`; it is never an empty
pass. The § 10 codes are `render_off_collision`, `nav_off_floor`, `mouth_cut_mismatch`,
`junction_open`, `lane_too_narrow`, `hull_blocked`, `drawn_solid_off_wall`, `hidden_face_in_wall`,
`not_watertight`, `above_ground_outside_cut`, `ground_inside_span`, `seam_gap`, `portal_blocked`,
`zone_mismatch`, `ground_vs_render`, `ground_pitch_seam`, `ground_over_budget`,
`column_over_max_floors`, `header_mismatch`, `lattice_mismatch`, `drift_triangles`,
`drift_manifest`, `drift_mouth`, `drift_portal`, `spawn_not_flat` and `determinism_table`, plus
`ramp_facet_slope_over_limit` (ADR-8359). A map with voxel volumes adds the seven `voxel_*`,
`layer_crosses_voxel_volume` and `blocker_in_voxel_volume` rows of
[Voxel volumes](#voxel-volumes-adr-16872).

`welded_vertices` and `trimmed_triangles` are the sums of the cook report's per-layer counts (the
weld step and the trim step). `ground` is `{ mode, sim_bytes, budget_bytes, tiles_per_side }`, and
`mode` is `full` or `nested:<max_level>`. Without a cook report on the resource the three are
`null`. `sim_bytes` is the cook's estimate of the run-time sim-ground bytes (spec 121 § 11): lattice counts,
overrides, cut bitmaps, canonical triangles, support pages and, in builds with the native query (`stage_b`, on
in the editor and the CLI), the query index, column directory, segment tables and height pyramid, each at the
size the load holds (ADR-16111). It stays within 1 % of `resident_bytes` on a loaded map.

`facets` lists floor triangles whose grade is at least 1.5. Grade is `sqrt(nx² + nz²) / abs(ny)`
from the triangle's cross product. A triangle with `abs(ny)` under 1e-6 is omitted so the reply
stays finite. Each facet is `{ x, y, z, slope, section }` at the centroid. The cook refuses a floor
facet steeper than 1.50 (`ramp_facet_slope_over_limit`) unless a waiver in `<map>.meshlayers.ron`
names its triangles, so a cook that loaded shows its K1 facets as waived rows.

No `TerrainBakeReport` on the resource is `no_bake_report`.

## terrain.blockers

Parameters: `set`, `active`, `section`, `map`.

A call with neither `set` nor `active` lists plugs as `{ id, section, active }` plus `generation` and `applied: false`. `section` filters that list. Sending both `set` and `active` flips that plug and returns `applied: true` only when the generation changes. A flip to the current state leaves the generation and returns `applied: false`. Sending one of `set` or `active` without the other is invalid params (`F0002`).

A flip that applies also reaches sound at once: when the installed `AudioRockField` is a `GeomSoundField` over the same cooked map (same content hash), it is replaced by one reading the new state, so `audio.probe_zones` and the mixer's emitter routes see the plug close or open its portals (KI-AU-025, ADR-11459). A field over another map is left alone.

The method needs `edit_scene`, including a read, because the flip is the same method. `sim_owned` on the resource makes `{ set, active }` answer `blocker_sim_owned` and change nothing. The list is still returned by a call that does not flip.

## terrain.ground_edit

Parameters: `crater`, `berm`, `rect` (exactly one), `map`.

One D1 ground edit (spec 121 § 6, ADR-8313) on the resource's `state`, in integer millimetres, the
same call a sim makes (`GeomState::apply_ground_edit`):

- `crater`: `{ x_mm, z_mm, radius_mm, depth_mm }`. Lowers the integer profile, never below a layer
  roof plus `min_cover_mm`, never on a mouth ring.
- `berm`: `{ x_mm, z_mm, radius_mm, height_mm }`. Raises the same profile.
- `rect`: `{ col, row, width, height, heights_mm }`. Absolute heights of a lattice rectangle,
  row-major with x fastest, at most 128 x 128.

The reply is `{ dirty, generation, applied, state_hash }`. `dirty` is the changed vertex rectangle
`{ col0, row0, col1, row1 }` (end exclusive) with `ground_tiles`, the ground tiles it overlaps.
`applied` is true when the generation moved: an edit that changes nothing keeps the generation and
the hash. `state_hash` is `GeomState::state_hash` as 16 hex digits.

The edit moves the agent's geometry queries (`terrain.surface_at` answers from the edited state at
once). It does not move the drawn terrain: a host hands `GeomState::height_rects` to the presentation
for that. It needs `edit_scene`. `sim_owned` on the resource answers `blocker_sim_owned` and changes
nothing (the sim owns ground edits during a match). Pass one of `crater`, `berm` and `rect`; none or
two is `F0002`. Range and footprint errors are the edit's own: `edit_out_of_map`, `edit_too_large`,
`edit_out_of_range`.

## terrain.ground_edits

Parameter: `map`.

A read of the state's edits: `{ map, promoted, override_count, overrides, truncated, state_hash,
generation }`. `promoted` lists the ground tiles an edit promoted to full pitch, ascending.
`overrides` lists `[vertex, mm]` pairs (vertex `j * n + i`, absolute millimetres), ascending vertex,
at most 65536; `truncated` is true when `override_count` is larger.

The state hash is FNV-1a-64 of each term's tag byte and little-endian fields, finished by the
SplitMix64 mixer, XORed into a running word and folded with the generation (ADR-8313 decision 7).
A fresh state hashes to `0x68752350ae1d483f` on every map. It stays that function in v0.8: it is
a sim bit and part of the snapshot, so a change would be a snapshot and sim-version step that a game
folding it (a partner game at its Stage B bump) has to take with a switch note (ADR-10491, format batch 3 row
"ground-edit state hash": no change).

## Errors of the cooked-geometry methods

| Code | When |
|---|---|
| `no_world_geom` | No `TerrainMeshLayers` resource and no level-loaded geometry to mirror (`terrain.surface_at`, `terrain.segment`, `terrain.bake_report`, `terrain.blockers`, `terrain.ground_edit`, `terrain.ground_edits`; `terrain.mesh_layers` answers `loaded: false`). |
| `layers_loading` | `TerrainMeshLayersLoading` is present. This wins over `no_world_geom`. |
| `bad_point` | `points` is missing, or a point is not three numbers. A token that is not a non-finite spelling is `bad_point`. `terrain.segment`: `from` or `to` is missing or not three numbers. |
| `bad_mask` | `terrain.segment`: `mask` holds something other than a surface kind. |
| `non_finite` | A coordinate or `tolerance_m` is NaN or infinite. JSON cannot carry those numbers, so send a string token: `NaN`, `Inf`, `Infinity`, or the same with a sign. |
| `too_many_points` | More than 64 points. More than 65536 points is `F0002` from the protocol array cap, before this code. |
| `out_of_map` | An XZ lies outside the cooked ground lattice, or an end of a `terrain.segment` is over 16777 m high or deep. |
| `unknown_section` | `section` is not a cooked section id. |
| `no_bake_report` | The geometry is loaded and the resource has no `TerrainBakeReport` (`bake`). |
| `blocker_unknown` | `set` is not a cooked plug. |
| `blocker_sim_owned` | The sim owns flips and ground edits: the call sent `set` and `active`, or was a `terrain.ground_edit`. |
| `edit_out_of_map` | `terrain.ground_edit`: a disc wholly beyond the map edge, or a rect that is empty or past it. |
| `edit_too_large` | `terrain.ground_edit`: the footprint clipped to the map is over 128 samples on a side (or `rect.heights_mm` holds more than 128 x 128 values). |
| `edit_out_of_range` | `terrain.ground_edit`: a radius outside 1..=1000000 mm, a depth or height outside 0..=2000000 mm, a height outside ±1000000 mm, or a rect whose height count is not `width * height`. |
| `edit_in_voxel_volume` | `terrain.ground_edit`: the edit reaches into the box of a voxel volume, where the ground is the field's. |
| `F0003` | `map` does not name the loaded map. |

## Acceptance (Stage B, plan row W-29)

The native acceptance suite reruns W-05's Stage A proofs against the native query (`stage_b`) on cooked fixtures,
plus the bars that decide a partner game's Stage B bump (spec 121 § 13.2, § 13.3, § 14 rule 3; ADR-8538). It has no
agent-protocol method of its own: it is a test suite over `WorldGeom` and `GeomState`, and a host reaches the
same queries through `terrain.surface_at`, `terrain.segment`, `terrain.blockers` and `terrain.bake_report`.

Rerun on any host:

```text
cargo test -p regia_world_geom --features stage_b,fixtures --test native_acceptance --test host_step_echo -- --nocapture
cargo test -p regia_world_geom --test stage_a_bits                      # Stage A bits without Stage B
cargo test -p regia_world_geom --features stage_b --test stage_a_bits   # ... and with it: the same table
```

The fixtures are a partner game's layouts cooked through `regia_world_geom::cook` on the 4096-sample lattice, every mouth
filled, with the content's authored waivers for its two steep ramp facets (`checks::waive_ramp_facets`). A fixture
whose cook fails another check is cooked with the fewest mouths unfilled that pass, and every test names the mouths it
could not drive. The drive also skips a mouth whose ramp top has no floor, and prints it.

| Test | Bar |
| --- | --- |
| `filled_fixtures_pass_the_cook_checks` | Switchbacks, The Cinder Steps and Atacama Rail cook clean with every mouth filled |
| `cooked_sections_hold_their_own_triangles` | every triangle tagged with a section lies in that section's (or its plug's) ranges, and every ranged triangle carries it, after the seal drops lips |
| `native_sweep_bars_switchbacks_and_cinder` | every hull radius (2.5 to 4.5 m) at every 0.5 m station: 0 blocked probes, wall push 0.000 m (lane tolerance 0.02 m), lid at least 10 m where a lid exists (measured on the cooked millimetre triangles; the query's `f32` figure is printed beside it, ADR-8898); the pilot disc is never blocked across a floor |
| `skylight_climbs_are_open_to_the_sky` | K8: at the middle of every open segment of every skylight climb, no lid and nothing solid within 60 m over the body (the whole climb is cut from the ground, ADR-8898) |
| `native_walks_reach_every_point` | the whole-system walk reaches 688/688 points both ways, the gallery walk 69/69 |
| `native_mouth_hop_every_hull_class_le_5cm_per_tick` | W-11's meter at every mouth of every fixture, pilot (6 and 20 m/s) and hover hull (6, 20, 50 m/s), each with its wall push: at most 0.05 m a tick |
| `cinder_south_junction_hop_le_5cm_per_tick` | K7: the same meter across the Cinder Steps' south junction, every ordered passage pair |
| `rubble_drop_le_step_bound` | K3: the whole-system walk drops at most one pilot step (0.55 m) in a tick; a partner game's 2.0 m allowance is gone |
| `two_peer_tunnel_drive_checksums_equal_x86_aarch64` | two peers, two hover hulls, 3600 ticks in and out of every mouth along the tube, a blocker flip, a crater, a segment shot every 20 ticks: equal per-tick hashes (they fold `GeomState::state_hash`), pinned per target in `goldens/tunnel_drive_two_peer.detgold` |
| `floor_step_echo_is_one_tick` | K4 guard: the hover step reads the floor at the pre-move XZ and the ground pass at the post-move XZ, so a step of h shows +h, then about -h for exactly one tick, then the spring climbs back |

Pitch seams (E1) are `pitch_seam_hop_at_full_speed_le_5cm_per_tick` in `tests/lattice_ground.rs` (W-10), the 0.5 EV
bar is `drive_through_every_mouth_steps_le_half_ev` in `tests/zones_from_bake.rs` (W-24), and Stage A's own bits are
`stage_a_bits_are_the_same_with_and_without_stage_b` (W-05).

**Cross-architecture legs.** The drive golden is recorded on x86_64-linux. On another target the test compares
its per-tick hashes with the reference trace and fails on the first diverging tick. To record a target's line after a
passing run, rerun with `REGIA_BLESS=1` on that target. The aarch64 legs are the Mac (`aarch64-macos`), qemu-user
(`cargo xtask det-golden run --legs host,qemu`) and the Android device.

**A partner game's Stage B switch (one sim-version bump, outside an alpha week).** A partner game replaces
`ir_content::surface::column` and `TunnelsState::{support, place_floor, confine, underground}` with thin calls on
`WorldGeom::{floors_at, support, place_floor, push_disc, covered_at}`. The waist rule, the hover rules and the on-foot
grid stay a partner game's. It adds `QUERY_BITS_VERSION` and `MATH_BITS_VERSION` to its handshake beside `content_hash`, folds
`GeomState::state_hash` into its checksum, and re-records in the same bump: the tunnel-fight pin
(`switchbacks_tunnel_fight_lockstep_checksum_is_pinned`), the predicted-hull drive
(`a_net_client_predicting_its_hull_through_the_tunnels_never_shows_a_vertical_jump`),
`determinism_fuzz_short_fixtures_agree_every_tick`, the 3600-tick replay hash and the lockstep checkpoints.

## The band draw (ADR-8569)

The terrain draw draws each open mouth's band, the zipper strip, the skirt and the throat, in every
pass it draws: the camera's colour (every ground-look, virtual-texture, local-light and cloud-map
variant), depth, velocity and decal-receiver passes, and each sun cascade. Each pass places the
band on its own selection and morph eye: a ring vertex goes on the drawn triangle under it, a skirt
bottom follows the ring vertex above it, and authored and throat vertices stay where the cook put
them. The band is drawn by the terrain's own pipelines, so it adds no pipeline and no warm entry,
and it takes the terrain's ground material. A closed mouth draws no band. Texture views (probe
captures, mirrors, screens, stereo eyes) and the precipitation occlusion tile draw it too
(ADR-8824, below).

`sync_mesh_layer_lattice` hands the bands to the draw with the cut, so an opened mouth shows both on
the next prepare. A host that draws the terrain itself calls
`TerrainSharedDraw::set_mouth_bands(MouthBands::from_layers(&layers).map(Arc::new))`.

`terrain.seam_report` adds `band_vertices` to its reply: the band vertices the measured pass drew
(`source` `draw`). It is 0 when the pass drew no band, and when the pass was selected rather than
read from the draw. `DrawnPass::band` holds the placed vertices for tools and tests.
No new error codes.

### Every pass, with a count (ADR-8824)

Each pass that draws terrain draws the band:

| Pass | Band set |
| --- | --- |
| colour (every variant), depth prepass, velocity, decal receiver | the camera's (set 0) |
| sun cascade `i`, full draw and page redraw under moved meshes | cascade `i`'s (set `1 + i`) |
| precipitation occlusion tile | the camera's (the tile draws the camera's nodes) |
| a texture view's passes and cascades | the view's own sets, placed on the view's selection |

A texture view places its band on its own selection and cascades, like the main camera. The
views take turns on one set of band slots, so a view placed after another one places again.
The precipitation tile now changes its key when a hole or band changes, so the tile redraws.

`terrain.seam_report` returns `band_draws`, or null when no draw linked its counters
(`TerrainSharedDraw::draw_passes_handle` links them). The value is `{ main, views }`. Each camera
has `{ color, depth, velocity, receiver, cascades, cascade_regions, precip_tile }`: the band
draws in each pass since the draw was made. `cascades` and `cascade_regions` have four entries,
the full cascade draws and the page redraws. `views` adds up every texture view. A count that
does not grow means that pass drew the terrain without the band. In Rust, the same counts are
`TerrainDrawStats::band_draws` and `view_band_draws` (`BandDrawCounts`). No new error codes.

The ray-traced sun (`set_engine_sun_traced`) and the GI trace read the heightfield and the hole
coverage, not the drawn triangles, so the band does not cast or bounce there.

## Cliff shells as layers (ADR-8597)

A cliff shell is a mesh drawn over a steep heightfield face, with a cover mask that hides the ground under it. In
`<map>.meshlayers.ron` it is a layer with `render_only: true` and a `cover`:

```ron
(id: "north_wall", source: Gltf(path: "shells/north_wall.gltf"), render_only: true,
 cover: Some((path: "shells/north_wall.cover", size: (64, 48), origin_m: (-320.0, 96.0), cell_m: 4.0, hide: 0.6)))
```

- The cover file holds `size[0] * size[1]` bytes of 8-bit coverage, row 0 at the minimum Z, column 0 at the minimum X,
  one node every `cell_m` metres from `origin_m`. A lattice triangle of the drawn ground is hidden where the bilinear
  coverage at its centroid is over `hide`.
- The cover is not a hole. It is drawn as lattice windows on a budget of its own (256 windows, a 4097² lattice in
  full), so a map may hold many shells and still has its 64 hole shapes for tunnel mouths.
- A render-only layer writes no canonical triangle: `content_hash`, the sim, colliders and picks are unchanged. The
  ground under a shell stays pickable.
- At run time a host adds shells with `TerrainMeshLayers::push_shell(ShellLayer::new(id, ShellCover::new(..)?)?)`; the
  `ShellSettings` resource turns shells, their meshes, or their ground hiding off (A/B).

Cook codes:

| Code | Meaning |
| --- | --- |
| `meshlayers_invalid` | a `cover` on a layer that is not `render_only`; a render-only layer that fills a hole, has a blocker or a collider; a cover size under 2 x 2, a bad `cell_m` or origin, or `hide` outside `0..1` |
| `shell_cover_invalid` | the cover file is not `size[0] * size[1]` bytes |
| `shell_cover_budget` | the covers need more than 256 cover windows |
| `input_missing` | the cover file cannot be read |

Run-time codes (`ShellCoverError::code`): `shell_cover_size`, `shell_cover_placement`, `shell_cover_hide`,
`shell_cover_id`.

The cook cuts the shell's binary glTF (`.glb`, the whole scene, map frame, no axis conversion) into chunk LODs on the
layer grid, so the shell streams and draws as chunk entities. Not yet: the cooked file does not carry the cover, so
the host pushes it with `push_shell` (the level loader draws the chunks only).

## Shell mesh switch (ADR-10408)

`ShellSettings` is `{ enabled, hide_ground, draw_meshes }`. All three default to true. `draw_meshes` hides the
render-only shell chunk entities when it is false. `enabled: false` hides those meshes too, and also drops the cover.
The cover otherwise follows `enabled && hide_ground`. A toggle does not load or drop a chunk: the entity count, the
residency and the stream's load counter stay put. A canonical layer's chunks stay visible.

`terrain.mesh_layers` lists `shells` as `[{ id, size, cell_m, origin, hide, hidden_nodes }]` and `cover_windows`, the
draw's cover window count. The count reads the world's `ShellSettings` (the defaults when that resource is absent),
so it follows `enabled && hide_ground` and stays when `draw_meshes` is false (ADR-10447).

`terrain.shell_settings` reads `{ enabled, hide_ground, draw_meshes }`. With no resource it answers the defaults.

`terrain.set_shell_settings` takes any of `enabled`, `hide_ground` and `draw_meshes`. Omitted fields keep their value.
The call inserts the resource when it is missing and answers the settings after the change.

```json
{ "method": "terrain.set_shell_settings", "params": { "draw_meshes": false } }
```

| Code | Meaning |
| --- | --- |
| `shell_settings_invalid` | a field is not a boolean, or the call names a field the method does not take |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
terrain.bake_report {"map": "switchbacks"}
terrain.blockers {"active": true, "set": 0}
terrain.ground_edit {"crater": {"depth_mm": 450, "radius_mm": 3000, "x_mm": 0, "z_mm": 0}}
terrain.ground_edits
terrain.mesh_layers
terrain.seam_report {"hole": "north_mouth", "pass": "main"}
terrain.segment {"from": [12.0, 40.0, 4.0], "to": [12.0, -40.0, 4.0]}
terrain.shell_settings
terrain.surface_at {"points": [[12.0, 4.0, 1.0]], "tolerance_m": 0.0}
```
