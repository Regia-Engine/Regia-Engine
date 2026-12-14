# Animation canvas layout

Use `editor.anim_canvas_layout` to group pose nodes with comment frames or route a wire through
ordered canvas points during the current animation editing session. The method requires editor
edit permission. Use `editor.anim_graph` to find node IDs, named inputs and output nodes.

Omit `scope` for the root canvas or send `{"machine": 3, "state": "Idle"}` for a state's pose graph.
All coordinates are `[x, y]` in canvas points.

| `op` | Parameters |
|---|---|
| `get` | `scope` (optional). |
| `add_frame` | `title`, `min`, `max`. Both sides must span at least 40 canvas points. |
| `set_frame` | `frame` (the ID), plus any of `title`, `min`, `max`. Omitted fields keep their values. |
| `remove_frame` | `frame` (the ID). |
| `set_reroute` | `wire` and `points`. Use an empty array to clear the wire's points. |

For a node input the wire identity is `{"child": 2, "parent": 4, "input": "a"}`, where the child
produces the pose and the parent input consumes it. For the canvas output use `{"child": 2}`.
Points are listed in the order the wire passes through them from source to destination.

```json
{"method":"editor.anim_canvas_layout","params":{"op":"add_frame","title":"Locomotion","min":[-120,-60],"max":[240,180]}}
```

The result contains `scope`, `frames` and `reroutes`. Each frame has `id`, `title`, `min` and `max`.
Each reroute has `wire` and `points`. An `add_frame` result also gives the new ID in `frame`.
A `get` result carries `applied: false` and leaves the change log alone.
Invalid parameters, missing frames or scopes, and wires outside the requested canvas return the
standard invalid-params error (`F0002`, JSON-RPC `-32602`).

Annotation edits leave the graph's dirty state and undo history intact. A removed wire or scope
loses its annotations. Reopening or creating a graph clears the session layout.

## On the canvas

The animation graph canvas runs on the shared graph canvas kit (`regia_editor::graph_kit`), the same kit the
procedural graph canvas and extension graph editors use.

- **Add a node:** right-click the canvas and type in **Search nodes**. Matches rank by how closely they fit the typed
  letters (`blnd` finds Blend). Enter adds the top match.
- **Frames:** **Frame selection** fits a frame around the selected nodes. Drag a frame's header to move it with the
  nodes inside it (one undo entry for the node moves). Drag an edge or a corner to resize it, and double-click the
  header to rename it.
- **Wire guides:** with a node selected, **Add wire guide** puts a point halfway along the next of its outgoing
  wires that has none, and **Clear wire guides** removes the points from all of them. On the canvas, drag a point to
  move it, double-click it to add a point after it, and right-click it to remove it.
- **Keyboard:** the **Frames** list under the canvas holds a row per frame with its title, x and y fields and a
  remove button, so frames and guides can be made and edited without a pointer.
- **Badges:** a node with unwired inputs shows a count badge. The breadcrumb row shows an error badge when the
  preview fails and a warning badge when the graph does not validate, each followed by the message.
- **Preview:** the selected node shows a preview slot that says why there is no preview when the graph cannot play.

Frames and wire guides are session layout. They never reach the undo stack, and a frame move only adds an undo entry
for the nodes it carries.

## Procedural graphs

The procedural graph canvas draws a graph's `note` nodes as frames, titled with the note text, and a `reroute`
that sits inside a wire as a point on that wire. The saved graph is unchanged: notes and reroutes stay document
nodes, and `procgen.graph` lists them as before. Dragging a note's frame header or a reroute point moves that node
(an undo entry, as a node drag is). A frame resize is view state and stays off the undo stack. A reroute that feeds
several inputs shows as a shared point on each of their wires. A reroute stays a canvas node when it cannot sit
inside a wire: unconnected, wired on one side only, fed by more than one wire, or on a loop of reroutes.
Double-click a note's header to select it and edit its text in the settings panel.

## Extension graph editors

An extension builds a graph editor from the same parts. The engine's example, `extensions/hello_panel`, adds the
**Hello graph** panel (`hello_panel.graph`, docked with the viewport). It holds a small arithmetic graph with a
frame, a search menu, a count badge on nodes with unwired inputs and an error badge when nothing reaches the output.
`editor.extension_panel {"id": "hello_panel.graph"}` returns the panel's text, which includes `Result: 5` for the
starting graph.
