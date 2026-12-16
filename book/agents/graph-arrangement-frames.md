# Arrange graph nodes and tint comment frames

Use `editor.graph_clipboard { kind, action: "auto_arrange" }` in a free-position graph
canvas. `kind` is `material`, `logic`, `anim`, `procedural`, `state_tree` or `behavior_tree`.
Use `action: "select"` with `nodes` to choose a subset, or clear the selection with an
empty array to arrange the whole graph. The Auto-arrange nodes toolbar button runs the
same command and is reachable with keyboard focus.

Sources form columns before their consumers. Nodes in a cycle share a column. Existing
vertical order and stable IDs resolve ties. Unselected nodes, frame bounds and nodes held
by pinned frames keep their positions. Animation arrangement uses the current pose scope.
Procedural note frames stay in place. Requests support up to 4,096 nodes and 65,536 wires.
Each changed arrangement creates one global undo entry; an unchanged result adds none.
The camera pipeline diagram has a fixed semantic layout and does not expose this button.

Material comment controls provide a theme palette and editable Red, Green and Blue channels.
Use Tab to reach a channel, Enter to edit it, and type an integer from 0 through 255.
Frame tint is a user choice and survives save/reopen in the existing layout sidecar.

`editor.matgraph_annotate` accepts these frame operations:

| Parameter | Use |
|---|---|
| `op` | `comment_set` to edit a frame, `comment_pin` to change its session pin |
| `index` | Existing comment index |
| `color` | Optional sRGB `[red, green, blue]` integer channels, each 0..255, for `comment_set` |
| `text` | Optional title for `comment_set` |
| `rect` | Optional `[[min_x, min_y], [max_x, max_y]]` for `comment_set` |
| `min`, `max` | Alternative to `rect`; supply both |
| `move_nodes` | With new bounds, carry nodes and all nested frames by the top-left displacement |
| `pinned` | Required boolean for `comment_pin`; protects contents during arrangement |

A nested frame has both corners inside its parent and different bounds. Membership is
captured before a move, so children and their nodes move once even with several nested
frames. Resizing keeps contents in place. A pinned frame cannot be dragged by its own header,
but it travels with its nodes when a parent frame moves. Pins are session view state and add
no undo entry.
Tint and carrying edits use the editor's global undo stack. No saved-format version changes.

```text
editor.graph_clipboard { "kind": "material", "action": "select", "nodes": [] }
editor.matgraph_annotate { "op": "comment_pin", "index": 0, "pinned": true }
editor.graph_clipboard { "kind": "material", "action": "auto_arrange" }
editor.matgraph_annotate { "op": "comment_set", "index": 0, "color": [60, 120, 180] }
editor.matgraph_annotate { "op": "comment_set", "index": 0, "rect": [[100, 200], [600, 700]], "move_nodes": true }
editor.undo {}
```

`graph_clipboard_refused` reports invalid arrangement geometry, graph-size limits, a missing
selection, an unopened/read-only graph, or an unsupported fixed diagram. `F0002` reports
invalid annotation parameters, missing comments or an RGB channel outside 0..255.
`matgraph_edit_refused` reports a document annotation edit that cannot be applied.

For `selection` and `auto_arrange`, the response includes `positions`, an array of
`[node_id, [x, y]]` pairs in stable ID order. This lets an agent inspect arrangement even
on a hierarchy canvas whose document has no position fields.
