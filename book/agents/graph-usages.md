# Find usages in animation, procedural, state tree and behavior tree graphs

The Animation graph, Procedural graph, State tree and Behavior tree panels each have a **Find usages**
section. Pick what the name is (the term), type the name and press **Find** (or Enter in the name field):
the section lists every file of that graph kind in the project that uses the name, one row per use, with
the node that uses it. Activating a row (click, or Tab to it and Enter) opens the file in its editor, selects
the node and brings it into view: the animation and procedural canvases pan to center the node, the state
tree's node view and the behavior tree's outline scroll to it. A search reads the kind's files once, when
asked; nothing is scanned per frame.

The Animation graph panel's Parameters list has a **Uses** button on each parameter (accessible name
"Find usages of parameter *name*"): it fills the section with that parameter and runs the search.

The Material graph editor's Find usages list (see [Material graph editor](material-graph-editor.md)) opens a
row at its first node the same way: the node is selected and the canvas centers it. A row whose use spans
several nodes lists each node as its own button.

## What each kind searches

| Graph | Term | Rows (`how`) | Row node |
|---|---|---|---|
| `anim` (`*.animgraph.ron`) | `param` | `declares` (the parameter list), `reads` (blend spaces, transitions, blend, additive, layer, IK and look-at targets and weights) | the node id, numbered as the editor numbers the graph on open |
| `procgen` (`*.pgraph.ron`) | `param` | `declares` (the graph's parameters), `binds` (a setting bound to the parameter; `detail` is the setting) | the node id |
| `procgen` | `graph` | `calls` (a `graph.call` or `graph.loop` node's `graph` setting) | the node id |
| `state_tree` (`*.statetree.ron`) | `key` | `reads` (enter conditions, transition conditions, utility keys), `writes` (the tree's state key, a state's on-enter keys) | the state name (none for the state key) |
| `state_tree` | `event` | `receives` (an `Event` transition trigger) | the state name |
| `state_tree` | `task` | `runs` (a state task, an ambient task) | the state name (none for an ambient task) |
| `behavior_tree` (`*.bt.ron`) | `key` | `reads` (condition and compare nodes, both sides) | the node index |
| `behavior_tree` | `task` | `runs` (leaf and service nodes) | the node index |
| `behavior_tree` | `state_tree` | `runs` (a state tree node's tree path) | the node index |

`x` and `entity/x` are one key. Paths (`graph`, `state_tree`) match when one ends with the other, so
`rocks.pgraph.ron` finds `tools/rocks.pgraph.ron`. A file that does not parse lists nothing.

## `editor.graph_find_usages { graph, term?, name, open? }`

The section's search. `graph` is `anim`, `procgen`, `state_tree` or `behavior_tree`; `term` one of the
graph's terms above (default: the first). The answer fills the panel's section.

Result `{ graph, term, name, usages: [{ index, path, node, how, detail }], files, opened? }`: `path` is
project-relative, `node` the row node above (`null` for a graph-level use), `detail` where in the node
(`look-at`, `blend alpha`, a setting name, `transition State("Alert")`, ...), `files` how many files of the kind
were read. `open: <index>` follows that row as a click does (the file opens in its editor, the node is
selected and the view pans to it, the panel is shown) and answers `opened: { path, node }`.

```json
{ "method": "editor.graph_find_usages", "params": { "graph": "anim", "name": "AimTarget", "open": 1 } }
```

| Reason | Meaning |
|---|---|
| `graph_usage_invalid` | `graph` missing or unknown, `term` not one of the graph's terms, `name` empty or not a string, `open` not a row index |
| `no_search` | a row opened before any search of the kind ran (the panel's rows; not through this method) |
| `usage_missing` | `open` names no row of the answer |
| `unsaved_changes` | `open` would replace another file of the kind that has unsaved changes: save it first |
| `open_failed` | the file could not be opened |
| `unknown_node` | the row's node is gone from the file (edited since the search) |

Both the search and `open` stay off the undo stack: they change what is shown, not a document.
