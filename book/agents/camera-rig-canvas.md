# Camera rig node canvas

The Cameras panel's Rig graph tab uses the shared graph_kit canvas. The asset's
ordered node lists define evaluation. Moving a card changes its session layout;
connecting a subtree handle to an insertion socket changes evaluation order.
There are no arbitrary value wires. Group and When nodes own nested lists.

`agent.guide {"topic":"camera-rig-canvas"}` discovers these editor methods:

| Method | Permission | Parameters |
|---|---|---|
| `editor.camera_canvas_get` | read | `asset?` (defaults to the selected camera asset) |
| `editor.camera_canvas_edit` | edit_scene | `asset?`, `session`, `revision`, `op`, operation fields below |
| `editor.camera_canvas_preview` | edit_scene | `asset?`, `session`, `revision`, `op`, operation fields below |

The snapshot includes `asset`, opaque `session`, monotonically advancing semantic
`revision`, selected `rig`, `selected_path`, `nodes`, `links`, `view`, `preview`
and work `counters`. Each node has `rig`, `path`, evaluation `index`, canonical
`kind`, `parent`, graph-space `position`, drawn `rect`, `collapsed`, typed `form`,
`issues` and `disabled`. A path is an array of child indices, with at most 64
entries. Refresh the snapshot after every semantic edit, undo or redo. Refused
and no-op operations leave semantic revision unchanged.

Before drawing, `view.ready` is false and hit rectangles are null. Once drawn,
`rect` values are `[x,y,width,height]` in window content logical points;
`view.pixels_per_point` supplies the scale for a pixel capture. `view.window`
identifies the floated OS window where supported. `view.frame_epoch` tracks
framing and `view.layout_generation` tracks session layout invalidation.
`editor.camera_rig_graph` retains its legacy logical overview and automatic
layout; use the new snapshot for pointer automation.

The canvas fits its cards, centered, at a zoom from 0.75 to 1.0; a rig too tall
for that starts at the top edge, so cards near the bottom can have a clipped or
null `rect` until you scroll or frame them. Once you pan, zoom (pointer scroll or
pinch over the canvas background), drag a card or frame one, the view stays where
you left it through edits, undo/redo and Escape, so `rect` values from before an
edit remain valid for unchanged cards after the next draw. Changing
`appearance.ui_scale`, moving the panel to another OS window, switching rig or
asset, Frame all and `reset_layout` fit the canvas again: re-read the snapshot.

Canvas edit operations:

| `op` | Additional fields | Behavior |
|---|---|---|
| `asset_edit` | `edit` | Existing `editor.camera_panel_edit` payload without nested `asset`; canvas edits use global undo. |
| `move_subtree` | `rig`, `path`, `parent`, `index` | Same-rig subtree move; `parent:[]` means root. |
| `select`, `frame` | `rig`, `path?` | Select/frame a node, or the rig when path is absent. Framing expands ancestors. |
| `set_position` | `rig`, `path`, `position:[x,y]` | Session-only position; finite coordinates bounded to ±1,000,000. |
| `set_collapsed` | `rig`, `path`, `collapsed` | Session-only descendant visibility. |
| `reset_layout` | `rig` | Restore automatic layout. |

Move destinations address the **pre-edit** tree. `index` is an insertion slot
from zero through the destination list length. In `[A,B,C,D]`, moving B to slot
3 produces `[A,C,B,D]`; slots 1 and 2 are no-ops. A later destination container
follows its index shift after removal. A subtree cannot contain itself. The
entire candidate is validated before one global undo command is committed.
The legacy `move_node` operation keeps its final-index semantics.

Preview operations:

| `op` | Additional fields |
|---|---|
| `reset` | `seed?` (unsigned integer, default 0 on a new session) |
| `refresh_scene` | none; retains overrides |
| `run`, `pause` | none |
| `step` | `steps` in 1..=600; pauses and stays paused |
| `mode` | `value:"preview"` or `"live_driver"`; live mode requires `entity` |
| `set_param`, `set_var` | `name`, typed `value` |
| `set_input` | `slot`, `value:[x,y]` |

Preview has a private evaluator and captured target/spline data, with a separate
render world. It uses fixed 1/60-second steps and an explicit seed. Run advances
one step per visible editor update. Paused/hidden Preview and Live driver mode
do no automatic evaluation. Reset clears overrides and tick without evaluating.
Refresh captures scene data and retains overrides. Reset copies each named
target and the selected drive target from the entity's physics body pose when
it has a body, otherwise from its transform, and copies solid colliders into
the same private snapshot. A collider is captured on the entity that holds it;
the snapshot does not walk from a child collider up to a parent body. A sphere cast matches that snapshot; any other
shape is tested as a bounding sphere. An empty collision-layer list hits every
captured solid, and a listed name hits solids on that layer. A world with
neither a physics world nor a solid collider keeps the no-physics diagnostic.
Preview steps stay fixed at 1/60 second.
Unresolved Hook directors cannot run in Preview. Invalid working copies retain
the last good pose and become stale. Trace data belongs to `evaluated_revision`;
`source_revision` is the current document revision. Preview operations never
change asset bytes, dirty history, edit transforms or play-world state. The
`overrides` object reports local `params`, `variables` and `inputs` maps. Scalars
use JSON booleans/numbers, vector values use `[x,y,z]`, and yaw/pitch variables
use `{"yaw":number,"pitch":number}`. Parameter names use JSON strings. The
virtualized Preview overrides controls use these same methods.

Errors use `data.reason` (lowercase ASCII, digits and underscores):

| Reason | Meaning |
|---|---|
| `camera_canvas_stale_revision` | Session/revision mismatch; current values are in error data. |
| `camera_canvas_cycle` | Destination is the moved node or its descendant. |
| `camera_canvas_bad_value` | Unknown operation/field, malformed path, invalid mode, coordinate or step count. |
| `camera_canvas_preview_unavailable` | Unbound/stale preview, hidden canvas, unresolved Hook, mismatched live driver or incompatible mode. |
| `camera_unknown_asset`, `camera_unknown_rig` | Asset or rig does not exist. |
| `camera_panel_unknown_node`, `camera_panel_not_a_group` | Missing node or non-container destination. |
| `camera_panel_bad_index` | Insertion slot is out of bounds. |
| `camera_asset_invalid` | Structural candidate or preview asset has validation errors. |
| `camera_bad_value`, `camera_unknown_name` | Invalid typed override or missing parameter/variable/input. |
| `camera_panel_nothing_to_undo`, `camera_panel_nothing_to_redo` | Global history has no corresponding step. |
| `graph_clipboard_refused` | Clipboard action could not insert its candidate; the canvas call record includes the reason. |

`asset_edit` also reuses the typed form errors documented in
[Gameplay panels](editor-gameplay-panels.md), including `camera_panel_bad_kind`,
`camera_panel_no_field`, `camera_panel_name_taken` and
`camera_panel_rig_in_use`, `camera_panel_structure_field`,
`camera_panel_unknown_transition` and `bad_op`. Malformed legacy edit payloads
can also return the dispatcher's standard invalid-params error.

Example calls (substitute session and revision from each fresh snapshot):

```json
{"method":"editor.camera_canvas_get","params":{}}
{"method":"editor.camera_canvas_edit","params":{"session":"<session>","revision":1,"op":"asset_edit","edit":{"op":"add_node","rig":"follow","kind":"Group"}}}
{"method":"editor.camera_canvas_get","params":{}}
{"method":"editor.camera_canvas_edit","params":{"session":"<session>","revision":2,"op":"move_subtree","rig":"follow","path":[2],"parent":[4],"index":0}}
{"method":"editor.camera_canvas_preview","params":{"session":"<session>","revision":3,"op":"reset","seed":42}}
{"method":"editor.camera_canvas_preview","params":{"session":"<session>","revision":3,"op":"step","steps":60}}
```

Poll `editor.camera_canvas_get` until `view.ready` before pointer actions.
Changing UI scale fits the cards into the new logical viewport. Session card
positions remain unchanged and no history entry is added.
Use `play.wait_until` and `play.expect` to check that captured scene targets
remain unchanged while comparing revision, tick, pose and history from snapshots. Capture
screenshots as evidence without changing golden images. The named
`camera_rig_canvas` integration tests cover projection, global undo, layout,
subtree moves, stale rejection and equal-seed 600-step preview isolation.
