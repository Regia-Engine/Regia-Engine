# Graph clipboard

Use `editor.graph_clipboard` to select nodes and transfer them within or between graph documents.
The desktop canvas supports Shift-drag for box selection and Shift-click to toggle a node.
The same actions are available from the graph toolbar and standard platform clipboard shortcuts.
Use Ctrl+D or Cmd+D to duplicate. Cut, paste and duplicate each create one entry on the global
editor undo stack. Selection, copy and switching graph tabs are view operations.

## Parameters

| Parameter | Purpose |
|---|---|
| `kind` | `logic`, `anim`, `state_tree`, `behavior_tree`, `material`, `procedural` or `camera` |
| `action` | `selection`, `select`, `select_all`, `box_select`, `copy`, `cut`, `paste`, `duplicate`, `tabs`, `new_tab`, `switch_tab`, or `close_tab` |
| `nodes` | Node IDs for `select`. Use numeric IDs for logic, animation, behavior tree and procedural graphs, names for material and state tree graphs, or `[rig_index, [node_path]]` pairs for camera graphs. Send an empty array to clear the selection. |
| `rect` | Two corners `[x0, y0, x1, y1]` in graph units. `box_select` includes nodes whose top-left point is in the box. |
| `at` | Cursor position `[x, y]` in graph units for `paste`, default `[0, 0]`. The camera graph uses the closest ordered node slot. |
| `text` | Opaque clipboard text returned from `copy` or `cut`. Omit it from `paste` to use the editor's current graph clipboard. |
| `tab` | Tab ID returned by `tabs` or `new_tab`, required for `switch_tab` and `close_tab`. |

Node operations return `{ selected, text }`. The `text` field contains the clipboard payload after
copy or cut. Paste and duplicate select the inserted nodes. Internal wires follow their new IDs.
A named state transition to a node outside the selection is dropped. An animation state machine or
camera group carries its owned nodes. Camera nodes are inserted in pipeline order. Destination
parameters and task registrations come from the destination document and project.

Logic, animation, state tree and behavior tree have graph tab commands. `new_tab` starts an empty
document and retains the current one. `switch_tab` activates an existing document. For a saved
destination, use the editor's Open action in the new tab. Tab actions return
`{ tabs: [{ id, path, active, dirty }] }`. Save a tab before closing it when it has unsaved edits.
Use the material, procedural or camera editor's existing document controls for those graph kinds.

## Transfer a logic graph fragment

```text
editor.graph_clipboard { "kind": "logic", "action": "box_select", "rect": [0, 0, 480, 300] }
editor.graph_clipboard { "kind": "logic", "action": "copy" }
editor.graph_clipboard { "kind": "logic", "action": "new_tab" }
editor.graph_clipboard { "kind": "logic", "action": "paste", "at": [200, 100] }
editor.logic_state {}
editor.undo {}
```

`graph_clipboard_refused` reports an unopened graph, an empty or incompatible fragment, invalid
positions or node IDs, an edit rejected by its document, or a tab that cannot be switched or
closed. `F0002` reports an invalid method parameter. Clipboard requests use scene-edit permission.

`auto_arrange` arranges selected nodes, or all nodes when selection is empty, in source-to-consumer
columns as one undo command. See [Graph arrangement and frames](graph-arrangement-frames.md) for
supported canvases, pins, nested movement and tint controls.
