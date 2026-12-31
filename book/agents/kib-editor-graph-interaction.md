# Graph canvas interaction

The node canvases share one wire curve, one Alt-cut, and one rule for what a box or a note drag
contains. This page does not add an agent method. Drive the edits with the methods the panels
already register.

## Wire under the pointer

A default snarl canvas strokes a quintic (`graph_kit::bezier5`). Logic-graph hover uses that
curve, not the straight run between the pins. The reach grows when the view is zoomed out. While
the pointer is over a node, hover reports no wire.

The same polyline is what an Alt-drag cuts. `graph_kit::interaction::plan_cut` returns each crossed
wire once, in the order the host listed them. The host pushes its existing disconnect as one undo
step labeled `cut wires`:

| Canvas | Edit |
|---|---|
| Logic | `editor.logic_edit` ops `disconnect` |
| Procedural | one rewire that removes the crossed edges |
| Material | one unwire of the crossed pins |
| Animation blend | one unwire in the open scope (`editor.anim_canvas_layout` is unchanged; the cut is the panel undo step) |
| DSP mixer | `editor.dsp_edit` op `remove_modulation` for each crossed modulation, one undo labeled `cut wires` |

The DSP snarl stays disabled, so its pins stay out of the tab order. The stroke is read from the
canvas rect. Only modulation wires are cut. Signal and send wires are mixer topology and stay.
The patch canvas consumes the same gesture and cuts nothing.

Rig Graph posing (`riggraph.gesture`) moves a pose in the level viewport. The posing document
stores controls, chains, constraints, poses and a mirror map. It has no pins and no wires, and a
control has no asset field. Adding either would change a frozen format, so this page does not
add them. Camera transition arcs stay a list.

## Splice and relink

Placing a node from the graph menu onto a wire splices that node into the wire: the old edge
goes away, the new node's first input takes the old source, and its first output drives the old
consumer. Kinds with no input are not spliced. Releasing a Command-drag on a different pin
relinks that one wire. Both are one undo step (`splice node`, `relink wire`). A release that
misses every pin keeps the existing pick-up, which disconnects the wire.

| Canvas | Splice | Relink |
|---|---|---|
| Logic | `editor.logic_edit`: add the node, disconnect the old edge, connect both ends | disconnect the old edge and connect the new pair |
| Procedural | one edit: add the node, disconnect, connect both ends | one rewire |
| Material | one edit: add the node and move the wire | one edit that moves the wire, including onto the surface sink |
| Animation blend | one edit in the open scope | one connect or set-output, which detaches the old end |

The DSP canvas does not splice. A modulator has an output and no input, so there is no pin to
land the upstream wire on. It does not relink from the pointer, because the snarl stays disabled.
Remove or retarget a modulation with `editor.dsp_edit`.

## Notes, folded points and box select

A procedural note's header drag moves the note and every other node whose position lies inside
the frame before the drag, including a folded reroute. A point drag already on one of those nodes
wins. Resizing the note, including from the left or the top, is view state and is not an undo step.

A shift-drag selects a note when the rectangle overlaps the note's frame, and a folded point when
the point lies inside the rectangle, edges included. The snarl nodes inside the same drag stay
selected. A drag that hits nothing does not clear the selection.

## Logic drop

`editor.logic_drop` asks the shared drop verdict before it edits.

| Payload | Result |
|---|---|
| `*.seq.ron` or `*.cue.ron` on the canvas or on an action node | the asset op, one undo step |
| any other asset | `drop_asset_filter`, no new node |
| a visible entity with `EntityGuid`, on empty canvas | the entity op |
| a hidden entity | `drop_entity_not_found` |
| a live entity with no `EntityGuid` | `no_guid` |
| a GUID that names no entity in this scene | still drops (the graph may run in another scene) |
| an entity dropped on a node | `not_an_asset_target` |
| no logic graph open | `no_graph_open` |

The sequence timeline already used this verdict; it is unchanged. The blend-space grid already
drops a clip onto a cell; that grid is unchanged. The rows below are the graph canvases.

| Canvas | Accepts | Edit, one undo step |
|---|---|---|
| Material | a texture, or `*.matfunc.ron` | a texture declaration plus `TexCoord` and `Sample`, or a file function plus `Call`. An instance refuses: the message starts with `read-only: ` |
| Procedural | a mesh | one `spawn.mesh` whose `entries` list holds that mesh at weight 1 |
| DSP mixer | `*.audiopatch.ron` | one patch-parameter modulator. The asset name is the path under `assets/` with `.audiopatch.ron` removed. The parameter is the first one in the file. The modulator name is `patch_` plus that asset name, with any character that is not a letter or digit replaced by `_`, and `_2`, `_3`, … when the name is taken |
| Animation blend graph | `*.cooked` | one clip node in the open scope. The clip name is the file name with `.cooked` removed |

Anything outside the filter is `drop_asset_filter` and writes nothing. A payload that is not an
asset is `drop_incompatible_payload`.

| Code | When |
|---|---|
| `patch_unreadable` | the DSP drop's path is not a project file, or the text does not parse |
| `no_parameter` | the audio patch declares no parameter |
| `procgen_not_open` | no procedural graph is open |
| `procgen_read_only` | a procedural variant is open, so the graph itself is not edited |
| `unknown_node_type` | the procedural registry has no `spawn.mesh` |

The DSP patch canvas does not take the drop, so a payload released there stays available. Rig
Graph posing has no asset field on a control, and this page does not add one.

## Behavior tree drag

On the behavior-tree canvas, releasing a node drag on a different row emits one `editor.bt_edit`
op:

| Drop | Op |
|---|---|
| onto a sibling (same parent) | `reorder` with `from` and `to` in that parent's child list |
| onto any other node | `connect` with `parent` the target and `child` the dragged node |
| onto itself | `same_node` (no op) |
| a root, or a node that is not in any parent's list | `not_a_child` |
| an index past the arena | `bad_node` |

`apply` refuses a cycle with `would_cycle` and leaves the tree as it was. The inspector
**Move up**, **Move down**, **Disconnect** and **connect under** controls emit the same ops.
The outline list is still a list.

## Animation state machine

Alt-click on a transition deletes it. Command-drag of one end relinks that end onto the state
under the pointer. Both are one undo step. While the drag is held, a state that would accept the
end is marked green and a state that would not is marked red.

`transition_verdict` codes, all lowercase:

| Code | When |
|---|---|
| `missing_state` | an end names no state (`from` omitted means Any, which is allowed) |
| `same_state` | both ends are the same state |
| `duplicate` | the machine already has that pair |

The keyboard **Connect** on the States list still adds a transition. No new method is registered
for this canvas.
