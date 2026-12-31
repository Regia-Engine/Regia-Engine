# UV editor (agents)

The UV editor inspects and edits UV channels on polygon-modeling documents (`ModelingDocument`,
ADR-14250, ADR-14893, ADR-16593) in a docked 2D UV view (`Panel::UvEditor`) beside the 3D viewport. Channel 0
lives in `EditMesh::uvs` (the render channel, cooked as UV0); extra UV channels
(`1..MAX_UV_CHANNELS`, up to 8 total) and canonical seam edges persist in `.model.ron` v2
(`extra_uvs`, `uv_seams`) as well as glTF `TEXCOORD_0..TEXCOORD_7`. Lightmap UV2 is baker-owned and
not edited here. Runtime 1001-based multi-tile (UDIM) texture sampling (`regia_render::uv_tiles`)
and interactive 3D UV projection gizmo handles (`Panel::UvEditor` **3D Gizmo** toggle and 3D
viewport cage/handle grips) connect directly to the same UV channels and global undo stack.

Every channel, seam, split, unwrap, projection, pack, align, distribute, straighten, transform and
direct UV write records one entry on the editor's single global undo stack (`editor.undo` /
`editor.redo`). View state (open panel, active channel, 2D pan/zoom/grid/rulers/stretch/overlap,
selection) and editor-only per-entity level preview overrides stay off the undo stack and never
dirty the open level.

## Interactive panel & shortcuts (`Panel::UvEditor`)

- Open from the Content Browser row menu (**Edit UV layout** on `.model.ron`, `.glb` or `.gltf`),
  the Window menu, the command palette (`window.open_uv_editor`), or `editor.uv_open`.
- Imported `.glb`/`.gltf` meshes open read-only with **Convert to model document** to switch to an
  editable model document.
- Unsaved UV edits participate in the standard **Save all** dialog (`editor.save_all`).
- 2D canvas controls (while the 2D canvas has focus, 3D level-viewport hotkeys are suspended):
  - Middle-drag / right-drag pans; scroll wheel zooms toward the pointer.
  - Left-click picks vertices, edges, triangles, islands or the whole mesh (Shift extends, Ctrl
    removes), synchronized with 3D modeling selection.
  - Left-drag on selected elements moves them interactively in one coalesced undo step; left-drag
    on empty canvas box-selects.
  - `F` frames selection, `A` frames all, `1`–`5` switch selection level, `+`/`-` zoom, Arrow keys
    pan (Shift+Arrow nudges selected UVs), `Enter` applies the numeric transform.
  - Marked seams draw as thick high-contrast strokes in both the 2D UV view and the 3D viewport.

## `editor.uv_open`

Opens a `.model.ron` (editable) or `.glb`/`.gltf` (read-only) asset in the UV editor panel, or
converts an open read-only mesh into an editable model document.

| Parameter | Meaning and default |
|---|---|
| `path` | Project-relative `.model.ron`, `.glb` or `.gltf` path. |
| `asset` | Alias for `path`. |
| `convert` | When `true`, converts an open read-only mesh into an editable model document. |

```json
{"method": "editor.uv_open", "params": {"path": "assets/models/crate.model.ron"}}
```

Returns `{ path?, channel_count?, read_only, open?, converted? }`.

## `editor.uv_status`

Inspects all UV channels, islands, marked seams, 2D view settings, read-only state and 3D checker
preview state on the open document.

| Parameter | Meaning and default |
|---|---|
| `channel` | Optional UV channel index to list islands for; defaults to the active channel. |

```json
{"method": "editor.uv_status", "params": {"channel": 0}}
```

Returns `{ doc, document_path, open, read_only, active_channel, channel_count, channels, seams, seam_count, checker_preview, checker_tiles, view, selection, projection_gizmo, islands, last_warning }`.

## `editor.uv_stats`

Computes UV diagnostics for `channel` (default active channel): island count, exact pairwise 2D
triangle overlap area, overlapping triangle count, mean/max normalized stretch deviation
(degenerate 3D triangles excluded), 1001-based UV tiles used, bowtie vertex count, flipped triangle
count and mean texel density.

| Parameter | Meaning and default |
|---|---|
| `channel` | Optional UV channel index (default active channel). |

```json
{"method": "editor.uv_stats", "params": {"channel": 0}}
```

Returns `{ channel, island_count, overlap_area, overlapping_triangles, mean_stretch, max_stretch, tiles_used, bowtie_count, flipped_triangles, mean_texel_density }`.

## `editor.uv_view`

Updates UV editor view state, active UV channel, 3D modeling checker preview and 2D UV selection.
View state never adds an undo entry.

| Parameter | Meaning and default |
|---|---|
| `open` | Open or close the docked `Panel::UvEditor` beside the 3D viewport. |
| `active_channel` | Select which UV channel (`0..channel_count`) is inspected, edited and previewed. |
| `checker_preview` | Toggle the live numbered UV checker on the modeling preview mesh. |
| `checker_tiles` | Checker cells per UV unit (`1..=128`, default `8`). |
| `center` | 2D UV view center `[u, v]`. |
| `zoom` | 2D UV view zoom (`0.1..=64`). |
| `grid_subdivisions` | Grid subdivisions per UV unit (`1..=64`). |
| `show_grid` | Show grid lines in the 2D view. |
| `show_rulers` | Show numbered coordinate rulers along canvas edges. |
| `snap_to_grid` | Snap interactive UV transforms to grid intersections. |
| `show_seams` | Highlight marked seam edges in 2D and 3D. |
| `show_checker_backdrop` | Draw a checker backdrop behind tile 1001 in the 2D view. |
| `show_stretch` | Tint triangles by area stretch (blue = squashed, red = stretched). |
| `show_overlap` | Highlight overlapping UV triangles. |
| `tile_background` | Tile the backdrop across surrounding UV tiles. |
| `background_texture` | Optional texture asset path behind tile 1001. |
| `select_mode` | 2D selection mode: `vertex`, `edge`, `triangle`, `island` or `mesh`. |
| `select_vertices` | UV vertex indices to select. |
| `select_edges` | UV edge pairs `[[a, b], ...]` to select. |
| `select_triangles` | UV triangle indices to select. |
| `select_islands` | UV island ids to select. |
| `clear_selection` | Clear the 2D UV selection before applying new selection fields. |
| `projection_gizmo` | Show or hide the interactive 3D UV projection gizmo cage and handles in the 3D viewport. |
| `projection_mode` | 3D projection gizmo shape: `planar`, `box` or `cylinder`. |
| `projection_origin` | 3D projection gizmo center `[x, y, z]` in object space. |
| `projection_rotation` | 3D projection gizmo XYZ Euler rotation `[rx, ry, rz]` in degrees. |
| `projection_scale` | 3D projection gizmo extents `[sx, sy, sz]` in metres (`>= 1e-4`). |
| `projection_fit` | Normalize projected UVs to `[0, 1]^2` while dragging 3D projection handles (`false` allows shifting across tiles `1001`, `1002`, ...). |

```json
{"method": "editor.uv_view", "params": {"open": true, "show_stretch": true, "show_overlap": true, "projection_gizmo": true, "projection_mode": "planar"}}
```

Returns `{ open, active_channel, checker_preview, checker_tiles, view, selection, projection_gizmo }`.

## `editor.uv_channel`

Adds, copies, deletes or promotes a UV channel on the open modeling document as one undo step.
Deleting channel 0 (the render channel) is refused with `uv_invalid_channel`.

| Parameter | Meaning and default |
|---|---|
| `op` | Required. `add`, `copy`, `delete` or `set_render`. |
| `source` | `copy`: UV channel index to duplicate (default active channel). |
| `channel` | `delete` / `set_render`: UV channel index. |
| `init` | `add`: `zero` (default), `box` (tri-planar box projection) or `unwrap` (auto unwrap). |

```json
{"method": "editor.uv_channel", "params": {"op": "set_render", "channel": 1}}
```

Returns `{ op, channel, channel_count, active_channel }`.

## `editor.uv_edit`

Runs one UV editing operation on the open modeling document as one undo step. When vertices split
along chart or seam boundaries, every UV channel splits in lockstep.

| Parameter | Meaning and default |
|---|---|
| `op` | Required. `mark_seams`, `clear_seams`, `seams_from_islands`, `cut`, `sew`, `split_triangles`, `split_bowties`, `auto_unwrap`, `unwrap`, `project`, `projection_gizmo_drag`, `pack`, `align`, `distribute`, `straighten`, `transform` or `set_uvs`. |
| `channel` | Target UV channel index (default active channel). |
| `edges` | `mark_seams` / `clear_seams` / `cut` / `sew`: array of `[a, b]` vertex index pairs. |
| `triangles` | `split_triangles` / `project`: triangle indices. |
| `all` | `clear_seams`: clear every marked seam when `true`. |
| `method` | `auto_unwrap` / `unwrap`: `fast` (atlas generator), `foil` (the generator's [foil backend](atlas.md#backends)), `angle` (normal-cone) or `conformal` (LSCM). |
| `angle_limit_deg` | `auto_unwrap`: maximum normal deviation in degrees (`1..=180`, default `66`). |
| `margin` | `auto_unwrap` / `pack`: gutter padding in UV units (`0..=0.25`, default `0.01`). |
| `margin_px` | `pack`: optional gutter in pixels at `texture_size`. |
| `texture_size` | `pack`: reference texture resolution in pixels (default `1024`). |
| `pack_mode` | `pack`: `repack` (default, non-overlapping + uniform density), `fit` (group scale to tile) or `stack` (each island independently fills tile). |
| `rotate` | `pack`: rotate islands to minimize bounding area (default `true`). |
| `rescale` | `pack`: equalize texel density by 3D surface area (default `true`). |
| `allow_mirror` | `pack`: mirror flipped islands; emits `tangent_flip_warning` when applied. |
| `keep_tile` | `pack`: pack each island inside its current UV tile. |
| `all_if_none` | `pack`: pack all islands when selection is empty (default `true`). |
| `fit` | `project`: normalize projected UVs to `[0, 1]^2` (default `true`). |
| `mode` | `project`: `planar`, `box`, `cylinder`. `align`: `left`, `right`, `center_h`, `bottom`, `top`, `center_v`. `distribute`: `horizontal`, `vertical`, `horizontal_centers`, `vertical_centers`. |
| `anchor` | `align`: `selection` (default), `tile` or `last_selected`. |
| `to_bounds` | `align`: legacy alias for `anchor: "tile"`. |
| `islands` | Island ids for `split_bowties`, `unwrap`, `pack`, `align`, `distribute` or `transform`. |
| `vertices` | Vertex indices for `align`, `straighten`, `transform` or `set_uvs`. |
| `translate` | `transform`: `[du, dv]` offset (or target pivot when `absolute: true`). |
| `rotate_deg` | `transform`: counter-clockwise rotation in degrees. |
| `scale` | `transform`: `[su, sv]` scale factors. |
| `pivot` | `transform`: explicit `[u, v]` pivot. |
| `pivot_mode` | `transform`: `selection` (default), `island_centers`, `origin` or `custom`. |
| `absolute` | `transform`: move pivot directly to `translate` instead of adding a relative delta. |
| `uvs` | `set_uvs`: array of `[u, v]` coordinate pairs matching `vertices` or all mesh vertices. |
| `origin` | `project`: explicit 3D projection frame center `[x, y, z]`. |
| `rotation` | `project`: explicit 3D projection frame XYZ Euler degrees `[rx, ry, rz]`. |
| `projection_scale` | `project`: explicit 3D projection frame extents `[sx, sy, sz]`. |
| `handle` | `projection_gizmo_drag`: 3D handle id (`center`, `move_x`, `move_y`, `move_z`, `rotate_x`, `rotate_y`, `rotate_z`, `scale_x`, `scale_y` or `scale_z`). |
| `delta` | `projection_gizmo_drag`: handle drag amount (metres for move/scale, degrees for rotate). |

```json
{"method": "editor.uv_edit", "params": {"op": "auto_unwrap", "method": "fast", "margin": 0.01}}
```

Returns `{ op, channel, vertices, triangles, islands, seams, report }`.

## `editor.uv_save`

Saves the open modeling document atomically to a `.model.ron` file (`modeling-document` v2,
persisting UV0, every extra UV channel and canonical seam edges). Saving is not an edit and adds no
undo entry.

| Parameter | Meaning and default |
|---|---|
| `path` | Required. Project-relative path inside `assets/` ending in `.model.ron`. |

```json
{"method": "editor.uv_save", "params": {"path": "assets/models/crate.model.ron"}}
```

Returns `{ path, format_version, saved_channels, extra_channels_omitted }`.

## `editor.preview_material`

Sets or clears an editor-only UV preview override on any mesh entity in the open level (works for
all level meshes, not only open model documents). Never modifies saved materials, entity components
or the level dirty flag, and stays off the undo stack.

| Parameter | Meaning and default |
|---|---|
| `entity` | Target entity id (integer bits); omitted when `mode` is `clear_all`. |
| `mode` | Required. `original`, `checker` (numbered checks), `texture`, `multi_tile` (1001-based UDIM tile set) or `clear_all`. |
| `density` | `checker`: cells per UV unit (`1..=128`, default `8`). |
| `texture` | `texture`: project-relative texture asset path. |
| `tiles` | `multi_tile`: object mapping 1001-based tile ids (`"1001"`, `"1002"`, ...) to project-relative texture asset paths. |
| `pattern` | `multi_tile`: project-relative `<UDIM>` or `1001` tile path pattern (e.g. `assets/textures/crate.<UDIM>.png`) to discover sibling tiles automatically. |
| `channel` | UV channel index (`0` or `1`, default `0`). |

```json
{"method": "editor.preview_material", "params": {"entity": 4294967296, "mode": "multi_tile", "tiles": {"1001": "assets/textures/crate.1001.png", "1002": "assets/textures/crate.1002.png"}, "channel": 0}}
```

Returns `{ entity?, mode, channel?, tile_count?, tiles?, active_overrides }`.

Multi-tile materials are not remapped in the full forward pass on Adreno devices, where the tile set
is sampled as one texture. The Forward-Lite path remaps them on every device.

## Error codes

| Code | When |
|---|---|
| `uv_no_document` | Any UV method called with no open modeling document. |
| `uv_read_only` | Editing an imported mesh opened read-only before converting it to a model document. |
| `uv_invalid_channel` | A requested channel index is out of range, or deleting channel 0 was attempted. |
| `uv_bad_selection` | An empty or out-of-range vertex, edge, triangle or island selection, a pair that is not a mesh edge, `distribute`/`straighten` with fewer than 3 elements, or `pack` with empty selection and `all_if_none: false`. |
| `uv_invalid_input` | An unknown `op`, `init`, `method`, `mode`, `pack_mode`, `anchor`, `pivot_mode`, `select_mode` or preview mode; a non-finite or out-of-range number; mismatched `uvs` length; an empty mesh on `auto_unwrap`; or a bad asset/model path. |
| `uv_limit_reached` | Adding or copying a channel past 8 UV channels, or splitting seams past `MAX_VERTICES`. |
| `uv_io_error` | Reading or writing `.model.ron` or decoding a preview texture failed. |
| `path_outside_project` | `path` or `texture` resolves outside the project root. |

## Walkthrough: unwrap, pack, inspect and save

```json
{"method": "editor.uv_open", "params": {"path": "assets/models/crate.model.ron"}}
{"method": "editor.uv_edit", "params": {"op": "auto_unwrap", "method": "fast", "margin": 0.01}}
{"method": "editor.uv_edit", "params": {"op": "pack", "pack_mode": "repack", "rescale": true, "rotate": true, "margin": 0.01}}
{"method": "editor.uv_stats", "params": {"channel": 0}}
{"method": "editor.uv_save", "params": {"path": "assets/models/crate.model.ron"}}
```

## Tests

- `cargo test -p regia_asset_pipeline --test modeling_document`: `modeling_document_v1_round_trips`,
  `model_export_round_trips_multiple_uv_channels_and_validates_inputs`.
- `cargo test -p regia_asset_pipeline --test format_corpus`: `modeling_document_corpus_round_trips_and_refuses_the_future`.
- `cargo test -p regia_editor --lib uv_editor`: all 9 part-a tests plus
  `uv_ac2_cut_edge_loop_increases_islands_and_sew_restores_bit_identical`,
  `uv_ac3_sew_border_edge_warns_and_leaves_document_hash_unchanged`,
  `uv_ac4_split_bowties_eliminates_both_bowtie_vertices`,
  `uv_ac5_auto_unwrap_fast_zero_overlap_and_inside_tile_1001`,
  `uv_ac6_conformal_unwrap_lowers_distorted_cylinder_stretch_by_golden_margin`,
  `uv_ac7_repack_uniform_density_zero_overlap_and_stack_touches_bounds`,
  `uv_ac8_align_min_u_and_distribute_gaps_to_1e_6`,
  `uv_ac9_channels_round_trip_v2_refuse_delete_0_and_migrate_v1`,
  `uv_ac10_level_entity_checker_preview_never_dirties_and_clears`,
  `uv_ac11_every_tool_is_one_undo_step_and_full_undo_restores_byte_for_byte`,
  `uv_panel_renders_islands_channels_and_stays_zero_work_on_idle_frames`.
- `cargo test -p regia_editor --test uv_editor_agent`:
  `uv_editor_channels_seams_unwrap_pack_align_distribute_and_save_through_dispatcher`,
  `uv_editor_view_and_checker_preview_stay_off_undo_stack`,
  `uv_editor_part_b_open_stats_preview_and_v2_round_trip`,
  `kib_editor_model_uv_multi_tile_preview_1001_1002`,
  `kib_editor_model_uv_projection_gizmo_handles_and_undo`.
- `cargo test -p regia_render --lib uv_tiles`:
  `kib_editor_model_uv_tile_coords_and_validation`,
  `kib_editor_model_uv_pack_and_sample_tiles_1001_1002_no_bleed`,
  `kib_editor_model_uv_discover_udim_pattern_and_refusals`.
- `cargo test -p regia_render --test kib_editor_model_uv_tiles`:
  `kib_editor_model_uv_runtime_gpu_samples_tiles_1001_1002_and_matches_cpu`.
- `cargo test -p regia_editor --lib kib_editor_model_uv`:
  `kib_editor_model_uv_channels_0_to_7_v1_migrate_save_export_undo`,
  `kib_editor_model_uv_projection_gizmo_draw_drag_cancel_and_undo`,
  `kib_editor_model_uv_runtime_and_editor_matching_multi_tile_samples`.
