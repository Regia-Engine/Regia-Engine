# Animator viewport tools (agents)

Work item v09-c59, phase A (ADR-11447, ADR-11679). Three helpers for keying a character: **motion trails** (the path of
chosen joints over a frame range), the **tween** (a breakdown key between the previous and next keys)
and **selection sets** (named, colored groups of controls). The math is in
`regia_animation::anim_tools`; the editor state is `regia_editor::anim::viewport_tools`; the runtime
method is `regia_agent::anim_trail`. Animation layers (phase B) and onion-skin ghosts plus trail
dragging (phase C) are later changes.

## Motion trails

A trail point is the joint's **exact** position at that frame: the clip is sampled over the bind pose
(`AnimationClip::sample_pose`, the animation path's own sampler) and composed by the skeleton's forward
kinematics (`Skeleton::globals`). Frame `f` is at time `f / fps`, with `fps` the clip's `sample_rate`
(30 when it is not a positive number). A point's `key` is true when one of the joint's own tracks has a
key within half a frame. A trail covers at most 10,000 frames and 64 joints per call.

Clip sampling is pure in time. A graph animator is not: state machines, transitions, inertialization and
sync groups carry state from frame to frame. So a trail never runs the graph; it evaluates one named clip
of the animator. In model (rig) space (`space: "model"` and `editor.anim_trail`), the trail is the clip's
raw motion, root travel included. In world space (`anim.trail` with `space: "world"`), each frame pins root
motion with the clip's `RootMotionMode` before multiplying by the entity's `GlobalTransform` so the trail
matches the runtime evaluator's skinned mesh instead of double-counting root travel (ADR-11679).

The editor caches the last trail per Animation editor revision: a key edit, its undo and its redo each
bump the revision, so the next request evaluates again, and an unchanged request reuses the result.

### `anim.trail`

Params: `entity` (a rig with an `Animator` and a `SkinnedMesh`), `bones` (joint names, 1 to 64),
`from` (first frame, default 0), `to` (last frame, inclusive; default the clip's last frame — refuses
`bad_range` when `from` is past the clip end or `from..=to` exceeds 10,000 frames, never clamping silently),
`clip` (the animator's clip; required when a graph animator has more than one clip), `space` (`"world"`,
the default: root-motion-pinned pose through the entity's `GlobalTransform`, refusing `bad_setting` when
`GlobalTransform` is absent; or `"model"`, raw unpinned clip motion). Changes nothing.

Returns `{ entity, clip, fps, from, to, space, bones: [{ name, joint, points: [{ frame, time, position:
[x, y, z], key }] }] }`.

```json
{"method": "anim.trail", "params": {"entity": 4294967301, "bones": ["hand_l"], "from": 0, "to": 59}}
```

### `editor.anim_trail`

The same trail for the Animation editor's preview rig, in rig (model) space. Params: `bones`, `clip`
(default: the Clip panel's clip), `from`, `to` (omitted `to` uses the clip's real last frame and refuses
`bad_range` if `from > to` or the range exceeds 10,000 frames; the Rig Graph panel surfaces that refusal on
its toast). Returns `{ clip, fps, from, to, computes, bones }`;
`computes` is how many times the editor's cache evaluated a trail (a cache hit does not count).

MCP names are `anim_trail` for runtime entity trails and `editor_anim_trail` for preview-rig
trails. The editor name is distinct because built-in MCP tool names take precedence over editor
extensions. Tween and selection sets use `anim_tween` and `anim_selection_set`.

## Tween

`editor.anim_tween { t, controls?, clip?, time? }` writes, on every joint of the selected controls, a key
at `time` (default: the Clip panel's playhead) on clip `clip` (default: the Clip panel's clip). For each
animated channel with a key before and a key after the time, the new key blends the two: translation and
scale linearly (`a + (b − a) t`), rotation by slerp (`det_slerp`, the clip sampler's own). `t = 0` is the
previous key, `t = 1` the next; `t` in −1..=2 (−100 % to 200 %), and outside 0..=1 the key overshoots
along the same arc. A key already at the time (within 0.1 ms) is replaced, and its neighbors are the keys
beyond it. A static channel, or one without keys on both sides, is left alone. The whole call is **one
undo entry** (`editor.undo` restores the clip exactly).

Omitting `controls` uses the tool selection (see selection sets); when that selection is empty, the
selected Rig Graph control or Clip panel joint is used. Explicit `controls: []` refuses with
`nothing_selected`. A control name is a control of the open
Rig Graph document (an FK control keys its joint; an IK effector or pole keys its chain, root to tip) or a
joint of the preview rig.

Returns `{ clip, time, t, keys: [{ joint, name, translation, rotation, scale }], skipped, revision }`:
`keys` lists what was written per joint (`null` for a channel left alone), `skipped` the joints with no
channel to tween.

Joint key edits stay in the editor session: the `.animedit.ron` sidecar (frozen v1) has no joint-key
field, so they are not saved yet (see Known issues).

```json
{"method": "editor.anim_rig", "params": {"source": "demo"}}
{"method": "editor.anim_tween", "params": {"t": 0.5, "controls": ["forearm_l"], "clip": "Wave", "time": 0.4}}
{"method": "editor.undo", "params": {}}
```

## Selection sets

`editor.anim_selection_set { action, name?, controls?, color? }`, per preview rig (the demo biped
when no preview rig is loaded):

- `create { name, controls, color? }`: every control must resolve (see above); duplicates are dropped;
  `color` is `[r, g, b]` 0..=255, default the next palette color.
- `delete { name }`.
- `select { name }`: the tool selection becomes exactly the set's controls, and the Rig Graph panel
  selects the first of them that is one of its controls.
- `list`.

Every action returns `{ sets: [{ name, color, controls }], selection }`. Sets are view state: not undoable,
and kept in memory for phase A (not saved).

## Error codes

A missing entity or animator is `F0003`. Every other refusal is `F0002` with `data.reason`:

| Code | When |
|---|---|
| `no_skeleton` | `anim.trail` on an entity without a `SkinnedMesh` |
| `unknown_joint` | a bone name the skeleton (or the preview rig) lacks |
| `unknown_clip` | a clip the animator or the preview rig does not have |
| `clip_required` | `anim.trail` on a graph animator with more than one clip and no `clip` |
| `bad_range` | `from` after `to` (including `from` past the clip end when `to` is omitted), a frame that is not a whole number >= 0, a non-finite or overflowing clip frame count when `to` is omitted, or more than 10,000 frames |
| `bad_setting` | a missing or malformed parameter: `bones` empty or over 64, `t` outside −1..=2, a time below 0, an unknown `space` or `action`, `space: "world"` on an entity without `GlobalTransform`, a bad `color`, no clip to use |
| `no_rig` | `editor.anim_trail` or `editor.anim_tween` before `editor.anim_rig` loaded a preview rig |
| `nothing_selected` | `editor.anim_tween` with no controls to use (tool selection, selected control or joint) |
| `unknown_control` | a control name that is neither a Rig Graph control nor a preview-rig joint |
| `no_neighbor_keys` | no selected joint has a channel with a key before and after the time (nothing changed) |
| `duplicate_set` | `create` with a name in use |
| `unknown_set` | `delete` or `select` of a set that does not exist |
| `empty_set` | `create` without controls |
| `bad_set_name` | an empty or missing name, or one over 64 characters |

## Tests

- `cargo test -p regia_animation --test anim_tools`: `motion_trail_matches_evaluated_pose` (every point of a
  60-frame trail equals a direct evaluation bit for bit, model and world space, key flags every 10 frames),
  `motion_trail_invalidates_on_key_edit` (the cache reuses an unchanged revision; a tween moves the child's
  trail only between the neighbor keys; restoring the clip gives the original trail exactly),
  `tween_half_is_midpoint` (50 % is slerp(q0, q1, 0.5) within 1e-6, 120 % is 1.2 of the arc, refusals change
  nothing), `selection_set_selects_controls`.
- `cargo test -p regia_editor --lib viewport_tools`: the same rows through the editor (one undo entry per
  tween, `editor.undo` restores the trail exactly, a Rig Graph effector keys its chain) and
  `anim_tools_agent_roundtrip` (the three methods answer what the Rust API computes; every code above).
- `cargo test -p regia_agent_sim --lib anim_trail`: `anim_tools_agent_roundtrip` for `anim.trail` (world and
  model space against `motion_trails`, the refusal codes).

- `cargo test -p regia_editor --test rig_graph_panel_capture animation_motion_trail`: drives the
  preview rig and selection sets through agent methods, then compares pixels inside the captured
  posing viewport with the motion trail on and off. No golden is used. Set `REGIA_GPU_STRICT=1`
  to require Vulkan and `REGIA_RIG_GRAPH_SHOTS` to retain the captures.

## Known issues

- Joint key edits and selection sets are not saved (phase B adds the saved forms).
- The editor evaluates trails on the calling thread behind the cache; a background worker comes with trail
  dragging (phase C).
- The tween keys joint TRS channels only; named float curves and tangent-aware (spline) tweening are not
  covered.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.anim_selection_set {"action": "create"}
editor.anim_trail {"bones": [], "from": 4294967301, "to": 4294967301}
```
