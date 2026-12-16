# Graph placement and variables

The Material Graph's **Placement keys** menu edits four session bindings. Hold a bound
letter and primary-click empty canvas to place that node at the pointer: V = constant
(`Float`), A = add (`Add`), M = multiply (`Mul`), T = texture sample (`Sample`).
A rebind takes a letter from its previous kind; that kind becomes unbound. Binding changes
stay off undo and are reset when the material tab is recreated. Command modifiers, multiple
held placement letters, focused text controls, existing nodes and read-only instances do
not place nodes. The existing keyboard Add-node controls provide an alternative.

`editor.matgraph_key_click { key?, kind?, at? }` returns `bindings` and `node`. With no
arguments it reads the map. Pass `key` and `kind` to rebind, or `key` and finite canvas
`at: [x,y]` to place one node with one global undo command. Bind and place are separate calls.

The Logic Graph Variables tab offers draggable **Read name** buttons and keyboard **Read**
and **Write** buttons, which use the last canvas pointer position. Drop a variable on empty
canvas to read it; hold Shift at release to write it. A world-board row is a container;
choose a `board/key` variable. **Previous variable** and **Next variable** scroll the virtualized
list and focus its Read button, providing keyboard access to off-screen rows. Read creates a presence-test condition (`Has`), and Write
creates an assignment action (`logic::SetBlackboard`) with the variable's declared default.
An undeclared entity key's write starts with a reference to its current value. The action's
value input can then be changed. These nodes join ordinary event-condition-action chains.

`editor.logic_variable_node { scope, name, mode, at }` mirrors the drop, returning `node`.
`scope` is `local`, `entity` or `world`; `name` is a variable name (`board/key` for world);
`mode` is `read` or `write`; `at` is finite canvas `[x,y]`. Each call is one global undo step.

Each action data-input row on the canvas and in the inspector offers **Promote input**.
`editor.logic_promote_input { node, input, name? }` performs that same command: declare a
local with the input's literal type/value (or its referenced variable's declared default)
and replace the binding with a read of that local. `node` identifies the action and `input`
is its parameter name. Optional `name` must be a fresh local name; omission selects a fresh
name based on the input. The reply's `key` names the new local. Undo restores both the
binding and the declarations together. Flow pins order the chain and hold no data value.

New graphs show dimmed **On start** and **Each tick** event hints. Wiring a hint's output,
clicking **Use event**, or using the keyboard buttons above the canvas makes it an ordinary
event in one undo command. An equivalent authored event also hides its hint; hints are placed below
existing node anchors. `editor.logic_starter { event, to?, add?, at? }` mirrors this: `event` is `start`
or `tick`. Optional `to` wires the hint into an existing node in the same undo command.
Alternatively, `add` is a single `add_condition` or `add_action` operation, with finite
`at: [x,y]` for its placement; the command creates the event, target and wire together.
The gesture assigns fresh ids and the target position, overriding those in `add`.
`to` and `add` are mutually exclusive; `at` requires `add`. The reply is `node` (the event)
and `target` (the connected node, or null). Each tick uses the graph's fixed simulation step, with no
timer jitter. `editor.logic_state` lists unused hints separately as `starters`, each with
`event`, `dimmed` and `at`; authored `nodes` and `rules` exclude hints. `editor.logic_save`
hides remaining hints after successful writes. Reopening a graph adds no hints.

Errors use `F0002` with lowercase `data.reason`:

| Reason | Meaning |
|---|---|
| `bad_params` | Missing or incorrectly typed parameter, combined bind/place request, or incompatible starter targets. |
| `bad_key` | A binding key is not one ASCII letter. |
| `bad_kind` | A binding kind is not Float, Add, Mul or Sample. |
| `unbound_key` | No placement kind is bound to the requested letter. |
| `bad_position` | `at` is not two finite numbers. |
| `no_graph_open` | The appropriate graph is not open. |
| `bad_scope` | Unknown variable scope. |
| `bad_mode` | Mode is not read or write. |
| `unknown_variable` | No such variable row. |
| `bad_variable` | A world-board container was chosen instead of a variable. |
| `unknown_node` | The action node does not exist. |
| `bad_input` | No such action data binding, or a referenced value has no declared default. |
| `duplicate_name` | The proposed local name already exists. |
| `bad_name` | The proposed local name is empty or contains a slash. |
| `bad_value` | The new default is invalid, including a nonfinite float. |
| `too_many_locals` | The graph is at its local declaration limit. |
| `bad_event` | Starter event is not start or tick. |
| `hint_unavailable` | The graph has no unused hint for that event. |
| `edit_failed` | Material placement or node creation was refused; the message explains why. |

Existing logic operation errors (for example a bad wire target) are documented in
[Logic Graph](logic-graph.md). Failed gestures leave document history unchanged.

```text
editor.matgraph_key_click { "key": "V", "at": [64.0, -32.0] }
editor.logic_variable_node { "scope": "local", "name": "health", "mode": "read", "at": [80.0, 40.0] }
editor.logic_promote_input { "node": 3, "input": "value" }
editor.logic_starter { "event": "start" }
```

Named acceptance tests in `regia_editor --test logic_graph_editor`:
`mat17_editable_key_click_places_at_cursor_and_undoes`,
`log12_variable_read_write_placement_and_input_promotion_are_single_undo_steps`, and
`log13_new_graph_hints_disappear_on_save_and_used_event_survives`.
