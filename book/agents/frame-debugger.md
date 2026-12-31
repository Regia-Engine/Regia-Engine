# Frame Debugger

Open **View → Frame Debugger**, or run `editor.command` with `run` set to
`view.toggle_frame_debugger`. **Capture frame** records the main viewport's active
pane on its next render and holds that picture until **Resume** or another capture.
Closing the inspector keeps the captured picture; Resume releases it. Captures are
transient view state: no asset writes, format changes, or undo entries.

Tab reaches Capture frame, Resume and the pass list. Up/Down moves through passes;
Enter/Space selects a pass. The panel uses the editor's appearance scale and theme.

A pass that records its draws (`shadows`, `depth_prepass`, `visbuffer_resolve`,
`subsurface_draws`, `forward` and `oit_accum`) lists them below its counters. Tab reaches
**Previous draw**, **Next draw**, the draw list and, when the selected draw's pass can replay
it, the partial image and **Replay this draw**. Up/Down moves through draws and
Enter/Space selects one. Selecting a draw, from the list or with the step buttons, shows its
record (including its stable identity and intermediate target attachments) and selects its
entity in the Outliner.

## Methods

`editor.frame_capture` (MCP `frame_capture`) requires `action`:

- `start`: request the next active main viewport pane frame. Repeating start while
  pending keeps the request. The headless host needs a subsequent viewport render,
  for example `editor.capture_viewport`, before the request completes. Optional
  `passes` (an array of built-in pass names from `render.graph` steps, such as
  `"depth_prepass"` or `"forward"`) limits the pass-boundary copies to the record sites
  that recorded one of them; omitted or empty copies after every pass. Optional
  `budget_bytes` (a nonnegative integer, default 268435456 = 256 MiB) caps the staging
  bytes of those copies. Optional `source` is `viewport` (the default) or `play_window`:
  the separate play window of an in-process play session (Play in a separate window). Its
  next render is captured and the play window keeps showing that frame until Resume; the
  play world keeps running. A play-window capture's draws name the play world's objects, so
  no entity of the edited level is resolved or selected for them. With no play window open
  the start is refused with `capture_no_play_window`. The panel shows **Capture play window**
  while one is open. Optional `replay` (a draw's 16-character hex `identity` from an earlier
  capture of the same scene) asks the captured frame to replay that one draw into a scratch
  target and keep the image (see [Single-draw replay](#single-draw-replay)); a malformed
  identity is refused with `frame_draw_identity`.
- `state`: return `state` (`idle`, `pending`, `frozen`, `failed`), `open`, `frame`,
  `passes`, `recorded`, `selected`, `completed`, `copies`, `staging_bytes`,
  `pass_copies`, `skipped`, `request` (`passes`, `budget_bytes`, `replay`), `draws`,
  `draw_selected`, `replay`, `source`, `error` and `limitations`. `pane` is the requested pane while pending.
  `draws` lists the captured frame's draw records in recording order (see
  [Draws](#draws)); each pass row's `draws` holds the indices of its own.
- `resume`: cancel a pending request or release the snapshot and resume live rendering.

```json
{"method":"editor.frame_capture","params":{"action":"start"}}
```

```json
{"method":"editor.frame_capture","params":{"action":"start","passes":["depth_prepass","forward"],"budget_bytes":8388608}}
```

```json
{"method":"editor.frame_capture","params":{"action":"start","replay":"0000000000000001"}}
```

```json
{"method":"editor.capture_viewport","params":{"width":320,"height":240}}
```

```json
{"method":"editor.frame_capture","params":{"action":"state"}}
```

`editor.frame_pass` (MCP `frame_pass`) requires `index`, a nonnegative integer into
`passes`. It selects that row and returns its metadata plus `targets` and `skipped`
(the pass's declared outputs that have no image, each with `resource` and `reason`). Each target
has `checkpoint`, `after_pass`, `resource`, `version`, `frame`, `width`, `height`,
`format`, `encoding`, `png_base64` and `unavailable`. Decode `png_base64` as a PNG;
it is null when the target could not be copied. No file is written.

```json
{"method":"editor.frame_pass","params":{"index":0}}
```

`editor.frame_draw` (MCP `frame_draw`) selects one draw record of the capture. Give one of
`index` (a nonnegative integer into the state's `draws`), `step` (`next` or `previous`,
moving from the selected draw and holding at the ends; with none selected, `next` takes the
first and `previous` the last), or `identity` (the 16-character lowercase hexadecimal
`identity` string of a draw from `draws`, stable across captures of the same scene). The
draw's pass becomes the selected pass row. With `select` true (the default) the draw's entity
becomes the Outliner selection, as selecting the draw in the panel does; `select: false` only
reads the record. It returns the draw's record plus `selected_entity` and `pass_targets` (the
pass's copied output target indices).

```json
{"method":"editor.frame_draw","params":{"index":0}}
```

```json
{"method":"editor.frame_draw","params":{"step":"next"}}
```

```json
{"method":"editor.frame_draw","params":{"identity":"0123456789abcdef"}}
```

```json
{"method":"editor.frame_capture","params":{"action":"resume"}}
```

The three methods require read permission and leave scene content unchanged. Pass image
encoding is a heavy protocol operation; state reads do not encode any image.
The host installs their schemas and dispatch handlers through `AgentExtension`.
`agent.schema` includes their parameter shapes, examples and error contracts.

## What the capture measures

The rows follow `FrameRenderer::graph_report().graph.order`, the same public report
as `render.graph`. Temporary capture observers are removed from that list and from
the renderer before the request completes. Rows retain versioned `inputs`, `outputs`,
`declared_pipelines`, `recorded`, `gpu_ms`, `draw_count`, `pipeline_switches`, and
`bind_group_switches`. Pipeline keys describe permitted pipelines, not the actual
binding of each draw. Null counts mean the renderer does not count that pass;
its existing counters cover mesh draws, not every terrain, sky or extension draw.
Without pass copies (`pass_copies` false, checkpoint-only captures), `subsurface_draws`
and `oit_accum` report `draw_count: null` and `forward` reports the raw sum of the
opaque and translucent counters. With pass copies (`pass_copies` true, draw recording
active), `subsurface_draws` and `oit_accum` report `draw_count` equal to their recorded
draws, and `forward`'s `draw_count` subtracts those recorded draws per bucket
(`opaque` minus `subsurface_draws`, plus `translucent` minus `oit_accum`);
`pipeline_switches` and `bind_group_switches` on `subsurface_draws` and `oit_accum`
remain `null`, while `forward` keeps the folded switch counters. GPU timing is from the
captured frame after the offscreen readback; unsupported or untimed rows are null.

Checkpoint copies happen at the public before-blended, after-opaque, after-transparent,
before-post, after-post and overlay slots (`checkpoint` starts with `frame_capture_`). They are
associated only with the last recorded pass before that checkpoint, never with an
earlier resource writer.

Pass-boundary copies (ADR-7860) happen inside the renderer, on the captured frame only,
right after each built-in record site: for every frame target the site's passes declare
as a write (`color`, `depth` or `output`), the image at that moment is copied into a
capture-owned buffer. The target's `checkpoint` and `after_pass` are the site's last pass
that wrote that resource, and `version` is that pass's declared write (`depth#1`). A site
records several passes at once (the forward pass with its transparency composite, SSGI
with SSR), so the image is the state after the site's last writer; earlier passes of the
same site have no separate image. Declared writes that are not frame targets
(`shadow_atlas`, `clusters`, `ao`, `velocity`, ...) are listed in `skipped` with
`capture_internal`. A depth target can be written again inside the forward pass even
though the graph uses the same resource name. A selected row with neither kind of copy
returns an empty `targets` array and `targets_unavailable` of `pass_outputs_skipped` (it
has `skipped` entries) or `no_checkpoint_for_pass_output`.

The copies are read-only: they never change pass order or any pass result, and the
live targets are never handed out. A frame with a full capture is byte-identical to the
same frame without one, and so is the frame after it.

Display targets preserve their RGBA8 bytes (BGRA is reordered). Float color previews
use `linear_clamp`: undo pre-exposure, apply the checkpoint's exposure when supplied,
clamp to 0–1 and encode with power 1/2.2. They do not reproduce the full post stack.
Depth previews use `depth_ramp`: stored depth 0 is black and 1 is white, without
linearizing distance. These conversions affect only the preview, never the viewport.

The forward renderer has no albedo G-buffer. Its `base_color` debug mode is available
through `editor.capture_viewport { debug_view: "base_color" }`. A capture of that
mode contains its actual output; there is no second debug render inside capture.

## Draws

A capture also records its frame's draws one by one (ADR-8224, ADR-11559), in the draw loops
of `shadows` (`counted: "shadow"`), `depth_prepass` (`depth_prepass`, including phase 2 and
MSAA), `visbuffer_resolve` (`visbuffer_resolve`), `subsurface_draws` (`opaque`), `forward`
(`opaque`, `glass_front_layer` and `translucent`), and `oit_accum` (`translucent`).
Each record has `index`, `identity` (a 16-character lowercase hexadecimal digest deterministic
across captures of the same scene and independent of frame index or array position, computed
from pass, counted bucket, target, target attachments, pipeline, mesh/material keys, sorted
object keys, indirect flag and per-key occurrence within the frame), `pass` (the graph row's
name), `counted`, `pass_index`, `draw_in_pass`, `draws_in_pass`, `pipeline` (the name the draw
loop gives the pipeline it bound: `standard`, `standard_double_sided`, `material_graph`,
`mask_decals`, `lightmap`, `thin_film`, `glass_front`, `glass_multiply`, `transmit_add`,
`blend`, `shadow`, `shadow_instanced`, `visbuffer_material_depth`, `visbuffer_shade`,
`subsurface`, `oit`, ...; `*_instanced` for a GPU-driven or instanced batch), `mesh` and
`material` (the renderer's cache keys), `objects` (the object keys drawn: one for a direct
draw, every member of a GPU-driven or instanced batch), `entities` and `entity` (the objects
that name an entity of the edited level, which extracts each mesh entity with its entity id as
the object key), `entity_name`, `vertex_count`, `index_count`, `instance_count` (for an
indirect draw, the CPU count before GPU culling), `indirect`, `target` (the primary target
image written by the draw: `shadow_cascade_0`..`shadow_cascade_3`,
`shadow_cascade_0_static`..`shadow_cascade_3_static`, `shadow_atlas`, `depth`, `msaa_depth`,
`vis_material_depth`, `hdr_color`, `msaa_color`, `glass_front_transmittance`, `oit_accum`, or
`output`), `targets` (all attachment images written by the pass in attachment order: color
attachments, then the resolve image when the pass resolves, then depth when stored, e.g.
`["msaa_color", "hdr_color", "msaa_depth"]`,
`["hdr_color", "subsurface_light", "subsurface_albedo", "depth"]`,
`["oit_accum", "oit_revealage"]`, or `["glass_front_transmittance", "glass_front_depth"]`),
`target_intermediate` (boolean: true when the draw targets an intermediate image rather than
only the display `output`), `target_after_slot` and `target_before_slot` (the public
`GraphSlot` extension checkpoints bracketing the draw's pass, e.g. `null` and `"before_blended"`),
and `partial_image` with `partial_image_unavailable` (see
[Single-draw replay](#single-draw-replay)).

A pass row's `draw_details` is `recorded` for those passes and `not_recorded` for the rest,
whose draws are counted only or not mesh draw loops; `partial_images` is `replay_on_request`
when the pass's draws on this frame can be replayed, `draw_replay_unsupported` for another
recording pass, and `no_draw_records` otherwise. Editor additions (the backdrop sky, proxy
cubes) are draws whose objects name no entity.

## Single-draw replay

A pass that implements replay can produce the partial image of one draw: its target as it was
right after that draw, with only the pass's draws up to and including that one (ADR-12474,
ADR-14117). Replay is per pass. `depth_prepass` implements it for its phase-1 draws on a
single-sample, single-layer frame (direct and instanced draws, after the XR eye mask). That
image is the prepass depth target, `resource: "depth"`, `encoding: "depth_ramp"` (near is dark,
the cleared far plane is white), at the target's size. `forward` implements it for its opaque
draws on the same kind of frame (direct and instanced). That image is the color target the
draw names: `resource: "hdr_color"`, `encoding: "linear_clamp"` on a linear HDR frame, otherwise
`resource: "output"`, `encoding: "display"`. The replay clears that color to the frame's configured forward clear
and depth to 1, then draws the opaque draws up to and including the requested one. Glass,
translucent, and every other forward bucket stay unsupported. HDR partial previews use the
same exposure/pre-exposure conversion as pass-boundary previews. Resume releases the cached
partial preview texture (ADR-15395).

1. Capture once and pick a draw's `identity` from `state.draws`.
2. Capture again with `editor.frame_capture { action: "start", replay: "<identity>" }` and
   render the viewport. On the captured frame, right after the pass, the renderer records one
   extra render pass into a capture-owned scratch target: it clears it, replays the pass's
   logged encoder calls up to and including that draw, and copies the scratch to staging. The
   live targets, the other passes and the pass copies are unchanged. The copy counts against
   `budget_bytes`. For a play-window capture, include `source: "play_window"` again; the panel
   button preserves the captured source. If that window has closed, the kept capture remains
   available and no viewport capture is requested.
3. `state.replay` holds `identity`, `draw` (the draw's index in this capture, or null),
   `unavailable` (null or a code) and `width`/`height`. `editor.frame_draw` on that draw returns
   `partial_image` (`pass`, `resource`, `frame`, `width`, `height`, `format`, `encoding`,
   `png_base64`) with `partial_image_unavailable` null.

Identities are deterministic, so an identity from the previous capture names the same draw
when the scene is unchanged. Every other draw's `partial_image` is null and
`partial_image_unavailable` says why:

| Code | Meaning |
|---|---|
| `draw_replay_not_requested` | The draw's pass replays, but this capture replayed another draw or none. Capture again with `replay` set to its identity. |
| `draw_replay_not_found` | (`state.replay.unavailable`) No draw of this capture has the requested identity. |
| `draw_replay_unsupported` | The draw's pass has no replay on this frame. This is pass-specific: `shadows`, `visbuffer_resolve`, `subsurface_draws`, forward glass and translucent draws, and `oit_accum` do not replay, nor do `depth_prepass` phase-2 draws, multisampled frames or layered targets. Forward opaque draws on a single-sample single-layer frame do replay. |
| `capture_budget` | (`state.replay.unavailable`) The replay copy did not fit in `budget_bytes`. |

`limitations` lists `draw_replay_pass_specific` for a capture with draw records. Without a
`replay` request no replay pass, scratch target or copy is made; the passes that replay keep
their logged calls only on the frame a capture records. When the selected draw can be replayed
and this capture did not replay it, the panel explains that and shows **Replay this draw**.
That button calls `editor.frame_capture` `start` with `replay` set to the draw's identity. It
is view state: it does not push an undo command. When the capture already holds the partial
image, the panel shows it (accessible name "Partial image of this draw") above the same button.
`editor.frame_draw` still returns `partial_image` with `png_base64`.

Records are made only on the main-view frame a capture copies. Every other frame opens the
renderer's draw log off: one flag test per draw loop, no record and no allocation
(`regia_render::draw_log_counters` proves it).

## Limits and errors

Draw records cover `shadows`, `depth_prepass`, `visbuffer_resolve`, `subsurface_draws`,
`forward` (including `glass_front_layer`) and `oit_accum`; terrain, sky, post-processing and
extension draws are not recorded one by one. Pass-internal resources are not copied
(`limitations` lists `pass_internal_resources_not_copied` for a capture with pass copies).
Split-screen capture is refused as a failed capture; independent viewport instances are not
capture sources, and a play window is one only for an in-process play session (an
out-of-process launch renders in another process). The scene renderer is frozen; editor
overlays remain interactive. A GPU-device replacement releases the frozen frame; capture again
on the new device.

Each capture permits at most 256 MiB of checkpoint staging buffers, and the pass copies
at most `budget_bytes`. When the pass copies reach the budget, the capture keeps what
fits and lists every later output in `skipped` with `capture_budget`. With capture off
there are no observer passes, target copies, allocations, barriers or readback polls
from this feature: the renderer's per-site hook is one empty check.
The snapshot's `copies` and `staging_bytes` expose the capture cost. Renderer hosts
must collect a session immediately after its submitted frame: collecting before any
main view or after a later frame returns an error and removes the observers.

| Code | Meaning |
|---|---|
| `frame_capture_action` | Missing or invalid action (use start, state or resume), or a `source` other than viewport or play_window. |
| `capture_no_play_window` | `source: "play_window"` with no play window open; nothing was requested. |
| `capture_unknown_pass` | `passes` is not an array of built-in pass names; nothing was requested. |
| `frame_capture_budget` | `budget_bytes` is not a nonnegative integer; nothing was requested. |
| `frame_capture_missing` | No completed capture; render the pending viewport first. |
| `frame_pass_index` | Missing, fractional, negative or out-of-range pass index. |
| `frame_draw_index` | `editor.frame_draw` got none or more than one of `index`, `step` or `identity`, an out-of-range index, a capture with no draws, or a non-boolean `select`. |
| `frame_draw_identity` | `editor.frame_draw` `identity` is not a 16-character lowercase hex string, or no recorded draw in the capture has that identity; or `editor.frame_capture` `replay` is not a 16-character lowercase hex string (nothing was requested). |
| `frame_image_encode` | The captured target could not be encoded as PNG. |
| `capture_multisampled` | Target is multisampled; no single-sample copy is exposed. |
| `capture_format` | Target format has no preview conversion. |
| `capture_not_copyable` | Target was not created with COPY_SRC. |
| `capture_budget` | Copy would exceed the capture staging limit. |
| `capture_internal` | The declared write is a pass-internal resource, not a frame target. |
| `pass_outputs_skipped` | The pass's outputs are all in `skipped`. |
| `no_checkpoint_for_pass_output` | No copy or public checkpoint observes this pass. |

The last seven codes are target availability reasons, not failed RPCs. A render or
map failure ends the capture in `failed`, with its diagnostic in `error`; observers
are still removed. No stale frame is reported as a successful capture.

## Verification

`regia_editor --lib frame_debugger` covers keyboard activation at three UI scales (the
pass list, and the draw list with Next draw), Replay this draw and the partial image at
1.5 scale, closed-panel work counts, pending/resume
state, draws listed under their pass with their entities, draw selection and stepping
selecting the entity, and error contracts. `regia_render --lib frame_stats` captures three
meshes and checks three opaque draw records with their object, mesh and material keys, and
that unarmed or armed-then-cancelled frames push no record and match a never-armed
renderer's counted device calls; `regia_editor --test frame_debugger`'s
`frame_debugger_three_meshes_list_three_opaque_draws_and_select_their_entities` does the
same through the dispatcher with three mesh entities.
`regia_editor --test frame_debugger` drives the real dispatcher and renderer: graph
order equals `render.graph`, checkpoint PNGs match the frozen viewport, another pane
cannot overwrite the kept GPU picture, and Resume returns to live rendering.
`regia_render --test frame_capture_checkpoints` compares against control renders and
counts the off path; `--test frame_capture_pass_hooks` checks that a full pass capture
leaves the frame byte-identical, that six frames with no request run no hook, copy or
staging allocation and match a never-requested renderer's counted GPU work, the budget
and the pass filter; `--test pass_timestamps_graph` checks the graph's timing ownership.
No golden image is created or re-blessed.
