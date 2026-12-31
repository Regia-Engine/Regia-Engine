# Modeling mode (agents)

The **Modeling** editor mode edits a polygon-modeling document in the viewport: select vertices, edges or faces,
extrude, bevel, loop cut, delete, and move, rotate or scale the selection (spec 127 § 8, ADR-10879). Every edit calls
the `regia_gen::edit` kernel and is one entry on the editor's undo stack. The document's saved form is `.model.ron`
(`modeling-document` v2, with transparent v1 migration; [Content formats](../reference/formats.md)).

## Turning it on

The mode id is `modeling`. Switch to it with the mode strip, or from an agent:

```json
{"method": "editor.workspace_set", "params": {"id": "level", "mode": "modeling"}}
```

`editor.workspace_list` then reports `"mode": "modeling"`. Leaving the mode cancels a running drag. With the mode off,
or with no modeling document open, the mode does no work per frame.

`editor.model_new`, `editor.model_status`, `editor.model_select`, `editor.model_edit`, `editor.model_close` and
`editor.model_export` open, report, select, edit, close and export a document
([Polygon-modeling documents and GLB export](polygon-modeling.md)).
A host can also open a document with `regia_editor::modeling::open_document` and `ModelingDocument::open` (a
`.model.ron` path) or `ModelingDocument::seed` (a primitive), and drives the mode with the same keys a user presses
(`regia_editor::modeling::handle_key`).

## Keys

The keys work over the hovered or focused perspective pane while the mode is on. A focused text field keeps them.

| Key | Action |
|---|---|
| `1`, `2`, `3` | Vertex, edge, face selection mode. Each mode keeps its own selection. |
| `]`, `[` | Select the next or previous element of the mode (wraps). `Shift` adds it to the selection. |
| `Ctrl+A`, `Alt+A` | Select every element of the mode; clear the selection. |
| `Q`, `W`, `E`, `R` | Select, Move, Rotate, Scale tool. |
| `Ctrl+E`, `Ctrl+B`, `Ctrl+R` | Extrude, Bevel, Loop Cut tool. |
| `Enter` | Apply the active tool with its typed value (Extrude distance, Bevel width and segments, Loop Cut count). |
| `+`, `-` | Change the active tool's value. `.` and `,` change the bevel segments. |
| Arrows, `Page Up`, `Page Down` | Nudge the selection with Move, Rotate or Scale by the tool's step. |
| `X`, `Y`, `Z` | Constrain Move, Rotate or Scale to a world axis (press again to clear). |
| `Delete` | Delete the selected faces (face mode) or vertices (vertex mode). |
| `Escape` | Cancel a running drag; otherwise return to Select. |

The tool strip in the pane's corner holds the same choices as buttons and the typed values as fields (Tab reaches
them).

## Pointer

- **Click** selects the element under the pointer in the current mode: the face hit by the ray, the nearest visible
  vertex or edge within the pick radius (10 logical pixels times `appearance.ui_scale`). `Shift` adds, `Ctrl` removes,
  a plain click on nothing clears.
- **Drag** with Move, Rotate or Scale transforms the selection about its pivot (the mean of its distinct positions).
  The whole drag is one undo entry. The result is exactly `regia_gen::edit::transform_selection` of the drag's start
  with the gizmo matrix; untouched vertices keep their bits.
- **Loop Cut**: hover an edge to preview it, click to cut at the pointer's position along it (several cuts are evenly
  spaced).
- Alt with the pointer leaves the camera's orbit alone.

Changing the tool never changes the selection. An edit keeps the selection where the elements still exist, and undo
restores the selection the edit started from.

## Error codes

A refused action leaves the document unchanged and shows its code on the tool strip's status line
(`ModelingMode::last_error`). The `editor.model_*` methods report the same codes.

| Code | When |
|---|---|
| `model_no_document` | No modeling document is open. |
| `model_bad_selection` | The selection does not fit the tool: Extrude without selected faces or boundary edges, Bevel without selected edges, Loop Cut with no selected or hovered edge, Delete in edge mode, a gizmo with nothing selected, or faces whose normals cancel. |
| `model_invalid_input` | The kernel refused an input: an interior edge for an edge extrude, a zero offset, a delete that would empty the document, a non-finite result. |
| `model_bevel_too_wide` | The bevel width flips an adjacent face. |
| `model_cut_not_closed` | A plane cut does not close. |
| `model_limit_reached` | An op would pass a document limit (vertices, triangles, bevel segments, loop cuts, ring length). |
| `model_read_failed` | A `.model.ron` file does not read or parse. |

## Tests

`cargo test -p regia_editor --lib modeling`: `modeling_mode_selects_a_face`, `gizmo_transform_matches_kernel`,
`tool_extrude_uses_kernel`, `keyboard_selects_and_changes_tools`, `keyboard_nudge_is_one_kernel_transform`,
`idle_modeling_does_no_per_frame_work`, `pick_radius_scales_and_vertices_are_depth_tested`,
`gizmo_matrix_fixes_the_pivot`, `documents_load_through_the_saved_format`, and through the real viewport pane
`modeling_mode_takes_keys_and_clicks_through_the_viewport_pane`.

The review regressions are included in that command: eight `modeling_review_*` cases cover document undo/redo
isolation, preview replacement, deleted hover, perspective loop-cut placement, saved dirty-state cancellation,
Alt release and the second perspective pane. Additional `modeling_*` cases cover stationary hover across undo/redo,
tool/mode-switch cancellation, perspective parameter round trips and preservation of unrelated level history.

A press belongs to the perspective pane where it began, including its release outside that pane.
Alt cancels an existing modeling drag before handing navigation to the camera. Escape, tool switches and leaving
Modeling restore both the original geometry and its saved/dirty state. Opening another document keeps unrelated
level history; commands from the previous modeling document have no effect on the replacement.

Mesh edits clear hover without forcing a pick for a stationary pointer; the next pointer move establishes fresh
hover. `modeling_mesh_edit_does_not_repick_a_stationary_pointer` checks this with the pick counter and fixed frames.
