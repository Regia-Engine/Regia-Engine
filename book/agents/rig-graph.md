# Rig Graph (agents)

A **Rig Graph** is an editor posing document: named **controls** bound to the joints and chains of
one skeleton, a small **constraint** stack, an optional **mirror** setup and named **pose
presets** (spec 104). It is editor-only in v0.8: nothing here runs in a shipping game. This page
covers the solve library, `regia_animation::rig_graph` (work item R-01, ADR-10752), and the error codes
every later surface reports. The `.riggraph.ron` file format, the Rig Graph panel and the
`riggraph.*` agent methods are added by the format, editor and agent changes (spec 104 § 13); the
agent methods are under [Agent methods](#agent-methods) below.

## Library in one paragraph

`RigGraphDocument` holds the document by joint *names*. `validate()` runs the checks that need no
skeleton; `compile(&skeleton)` runs them again, resolves every name once and runs the skeleton
checks, giving a `CompiledRigGraph`. `solve(&compiled, &pose, &inputs)` (or `solve_into` with a
reused `RigSolveScratch`) runs one pass: **FK** inputs in input order (rotation always; translation
only for the skeleton root or an `Fk` binding with `translate: true`), then **IK** chains in
document order (`TwoBone` through `ik::solve_two_bone_into`, `Fabrik`/`Ccd` through
`chain_ik::solve_chain`, defaults 16 iterations and 1e-4 m), then enabled **constraints** in listed
order (`Point`, `Orient`, `Parent`, `Aim`, each with `weight` and `maintain_offset`; a constraint on
an effector or pole re-solves its chain at most once a pass), then **mirror-follow** when
`RigInputs::mirror_follow` is set. The pass is deterministic: the same inputs give the same bits.
The report lists the moved joints, each chain's residual (meters), the chains solved to a mirrored
goal, and ignored inputs.

## Modes (no pop)

`CompiledRigGraph::set_mode` never writes the pose. FK → IK returns the effector's current world
transform as its seeded target; a solve to that target leaves the pose bit for bit (a chain already
within tolerance of its target, with no moved pole and no rotation change, is not re-solved). IK → FK
returns the chain's joints, which keep their solved rotations; an effector input in FK mode is
ignored. Holding an FK control at its current transform writes nothing. The 64-bit pose hash
(`rig_graph::pose_hash`, the same FNV-1a as the editor recorder's) is unchanged across both switches.

## Mirror

With `mirror: Some((axis, pairs))` the joint partner of `j` is the joint named `swap(name(j))`:
every token of `pairs` replaced by the other token of its pair, all at once, and a token matches
only as a delimited segment (bounded by the start or end of the name or by `_`, its own leading or
trailing `_` included), so `hand_left` is not the partner of `hand_right` under `("_l", "_r")`. A
name with no matching token is its own partner. `JointMirror::mirror_pose` gives joint `j` the
reflected local TRS of its partner by sign flips only (`X`: translation x, rotation y and z), so
mirroring twice returns the input bit for bit, signed zeros and NaN payloads included.
Mirror-follow solves a moved effector's partner chain to the reflected target; a centerline chain
(its own partner) is never followed.

## Error codes

All lowercase; `RigGraphError::code()` returns them and `rig_graph::RIG_GRAPH_ERROR_CODES` lists
them. "Load" codes come from `validate()` (and so from the file loader); "compile" codes need the
skeleton and come from `compile(&skeleton)` only.

| Code | When | From |
|---|---|---|
| `duplicate_control` | two controls share a name | load |
| `duplicate_chain` | two chains share a name | load |
| `duplicate_chain_span` | two chains share the same root and tip | load |
| `duplicate_binding` | a chain has a second `IkEffector` or a second `IkPole` control | load |
| `duplicate_constraint` | two constraints share a name | load |
| `duplicate_pose` | two pose presets share a name | load |
| `unknown_chain` | an `IkEffector`/`IkPole` names a chain the document lacks | load |
| `unknown_control` | a constraint's `on` or `target` names no control | load |
| `cyclic_constraint` | the constraint graph (control → its targets, disabled constraints included) has a cycle, or a control constrains itself | load |
| `bad_setting` | `iterations` outside 1..=256, `tolerance` not finite and positive, `weight` outside [0, 1] or NaN | load |
| `bad_mirror` | an empty mirror token or one used twice (load); a swapped joint name missing from the skeleton, a swap that does not map back, a partner map that breaks the hierarchy, partner controls that do not bind mirrored joints or chains with the same binding and space kind, or a `mirror_of` that is not the derived partner (compile) | load, compile |
| `unknown_joint` | a space, `Fk`, chain or preset joint is not in the skeleton | compile |
| `chain_not_a_chain` | a chain's tip is not a descendant of its root (or equals it) | compile |
| `chain_not_two_bone` | a `TwoBone` chain does not cover exactly three joints | compile |
| `unknown_constraint` | a constraint name does not resolve (`CompiledRigGraph::constraint_index`) | lookup |
| `unknown_preset` | a preset name does not resolve (`CompiledRigGraph::preset_index`) | lookup |

The agent methods add `rig_not_open`, `invalid_document` and `solve_diverged` (spec 104 § 9); see
[Agent methods](#agent-methods).

## Tests

`crates/regia_animation/tests/rig_graph.rs`: a two-bone arm reaches within 1 mm on the pole side,
FABRIK and CCD spines solve bit-identically twice, constraints apply in listed order with the rest
offset held, the mirror involution over 1,000 seeded poses of the demo biped, the spec 104 § 5.5 test
vector bit for bit, the world-space mirror within 1e-5, mirror-follow solving exactly the partner arm,
FK/IK switching with an unchanged pose hash, presets, a Parent constraint, a pole-only re-solve, ignored
inputs, and one refusal per error code. `crates/regia_animation/tests/rig_graph_alloc.rs`: a warm solve pass
(FK, two-bone, FABRIK, an Aim constraint and mirror-follow) allocates nothing.

## File format (`.riggraph.ron` v1)

Work item R-02 (ADR-10751) adds the file: registry `rig-graph`, page `docs/formats/riggraph-ron.md`.
`RigGraphDocument::from_ron_str(text)` loads a document and takes no skeleton. It reads
`format_version` first and accepts only 1; any other version is refused with
`no migrator from riggraph.ron vN`. It then refuses unknown fields at any depth, including inside
offsets and joint limits, and runs `validate()`. `RigGraphDocument::to_ron_string()` writes the
canonical text, so an unchanged document re-saves byte for byte. `RigGraphLoadError::code()` returns
the `validate()` code for a refused document, or `invalid_document` for text that is not a v1
document (syntax, a missing, wrong-typed or unknown field, or the version). So `invalid_document`
already comes from the loader before the agent change lands. The compile codes (`unknown_joint`,
`chain_not_a_chain`, `chain_not_two_bone`, the skeleton half of `bad_mirror`) never come from the
loader. `regia upgrade-project` lists a v1 file as up to date and leaves it byte for byte.
The `<name>.riggraph.layout.ron` sidecar is editor-only and not part of the format. Tests:
`crates/regia_animation/tests/rig_graph_format.rs` (canonical round trip, one bad fixture per load
code, unknown fields at every depth, the version refusals, the skeleton codes kept on `compile`).

## Editor panel and viewport

Work item R-03 (ADR-10769, spec 104 § 7) adds the **Rig Graph** panel (View ▸ Panels ▸ Rig Graph, command
`window.open_rig_graph`, layout id `rig_graph`). It opens one `.riggraph.ron` through
`RigGraphDocument::from_ron_str` and saves through `to_ron_string`: the editor has no parser or
solver of its own. The document compiles against the preview rig: the Animation editor's rig when
one is loaded (`editor.anim_rig`), otherwise the built-in demo biped. **New** starts a document with
two-bone arm chains, IK hand effectors (`hand_l_ik`, `hand_r_ik`), an FK chest control and a
`_l`/`_r` mirror when the rig has the demo biped's joint names, otherwise an empty one.

- **Working pose.** Starts at the bind pose; never written into level entities. The pose row shows
  its 64-bit hash (`rig_graph::pose_hash`, the recorder's function). **Reset pose** returns to the
  bind pose; **Mirror pose** mirrors the whole pose through the document's mirror setup;
  **Mirror follow** sets `RigInputs::mirror_follow` for the panel's solves.
- **Source and presets.** The source row seeds the working pose from the bind pose (**Reset
  pose**) or from a clip of the preview rig at a time (**Time -**/**Time +** in 0.1 s steps, then
  **Seed <clip>**: the bind pose with the clip sampled over it, spec 104 § 3's `Clip` source). The
  preset row saves the working pose under a name (`PosePreset::capture`, every joint's local TRS,
  recording the source), and **Apply <name>** / **Delete <name>** use or remove it
  (`CompiledRigGraph::apply_preset`). Presets are document edits: the file is dirty until saved.
- **Controls and inspector.** One row per control (Enter or Space selects it). The inspector shows
  the binding, **FK**/**IK** mode buttons (`CompiledRigGraph::set_mode`: the pose hash does not
  change), and six nudge buttons: an IK effector or a pole moves 0.05 m along the axis, an FK
  control turns 10° about it.
- **Viewport.** An orthographic front or side view of the posed skeleton with every control drawn
  at its place (an IK effector or pole at the target it was moved to); the selected control's mirror
  partner draws tinted. View modes **Controls**, **Bind skeleton** (the bind skeleton under the pose,
  no controls) and **Both**; each control row's **Show <name>** box hides it from drawing and picking
  (view state: not in the document, not undoable). The chains and constraints are listed read-only
  under the controls. Press on an effector or pole
  and drag: each pointer move runs one solve pass from the pose the drag started at, and the release
  pushes one undo entry. With keyboard focus (Tab), the arrow keys move the selected control in the
  view plane (Shift+Up/Down along the depth axis), and Enter or Space selects the next control.
- **Undo.** Each gesture (drag, nudge, mode switch, mirror, reset, clip seed, preset save, apply or
  delete) is one entry on the shared undo
  stack holding the document, the pose and the targets, so `editor.undo` returns the previous pose
  hash. An entry made before another document was opened does nothing.
- **Screenshot.** `editor.capture_panel { panel: "rig_graph", width?, height? }` renders the panel
  offscreen.

The panel's status line reports refusals by code: the loader's and compile codes above, and
`rig_not_open`, `invalid_document` (also a rig that opened but does not compile against the preview
rig), `unknown_control`, `bad_mirror` (no mirror setup), `bad_setting` (a turn asked of a moving
control or a move of a turning one), and three file codes:

| Code | When |
|---|---|
| `bad_path` | the path is not a `.riggraph.ron`, or a new document has no path to save to |
| `open_failed` | the file cannot be read |
| `save_failed` | the write failed |
| `unknown_clip` | a Clip seed names a clip the preview rig does not have |

The `riggraph.*` agent methods below drive this panel headless (work item R-04, ADR-10790). Tests:
`regia_editor --lib rig_graph_panel` (`panel_loads_via_from_ron_str`, `viewport_shows_the_effector`,
`panel_undo_restores_the_pose`, `keyboard_operates_the_panel`, `a_new_document_poses_the_preview_rig`,
`presets_and_the_clip_seed_are_one_undo_step_each`, `view_modes_and_hidden_controls_change_what_the_viewport_draws`)
and `regia_editor --test rig_graph_panel_capture` (the offscreen capture at the asked size, changed by a
moved effector; it skips without a Vulkan adapter).

## Agent methods

Work item R-04 (ADR-10790, spec 104 § 9). The editor serves nine `riggraph.*` methods over the Rig Graph
panel's own state (the open document, its compiled form and the working pose), so an agent edit and a
panel edit are the same edit. The prefix is `riggraph` (ADR-10625); there is no `editor.rig_*` method,
and any other prefix is refused with the protocol's unknown-method error. Outside the editor (a game
runtime) these methods are not registered and answer the same unknown-method error. A `.riggraph.ron`
also opens from a Content Browser double click, an Output Log asset link and `editor.open_asset` (open
kind `rig_graph`), all through `riggraph.open`.

Every mutating call is **one undo entry** on the shared stack, so `editor.undo` reverts it (a `mode`
switch over a list of controls is one entry for the whole list). Document edits go through the
format's own `validate()`: an edit that would not load again is refused with the loader's code. When
the open document compiles against the preview rig, an edit that would break that compile is refused
with the compile code too (`unknown_joint`, `chain_not_a_chain`, `chain_not_two_bone`, `bad_mirror`);
a document that opened without compiling accepts edits so it can be repaired, and `riggraph.state`
reports the compile error. A refused call changes nothing. Unchanged joint and document writes
leave revision and undo history unchanged, including writes of existing values.

Vectors are `[x, y, z]`, quaternions `[x, y, z, w]`; positions and rotations given to `riggraph.solve`
are in rig space (the skeleton-root frame). Pose hashes are the 64-bit `rig_graph::pose_hash` as 16
lowercase hex digits (the panel's pose row and the recorder use the same function). Document records
(`controls`, `chains`, `constraints`, `mirror`) are shown in the format's own field names, with enum
variants as objects (`{ "IkEffector": { "chain": "ArmL" } }`, `{ "Joint": { "joint": "hand_l",
"offset": { "translation": [0, 0, 0], "rotation": [0, 0, 0, 1], "scale": [1, 1, 1] } } }`).

### `riggraph.open`

Params: `path` (a `.riggraph.ron`, project-relative or absolute under the project or the temp
directory), `create` (start a new document, the panel's **New**; `path` is then where it saves),
`rig` (`"selected"`, the default: the Animation editor's rig when one is loaded, else the demo biped;
`"demo"`: the demo biped, refused with `bad_setting` while the Animation editor has a rig loaded,
because the panel's clip seeds follow that rig). A glTF rig is loaded with `editor.anim_rig` first and
then opened with `"selected"`. Returns `{ path, skeleton, joints, valid, error, counts: { controls,
chains, constraints, presets }, pose_hash, dirty }`; `valid` is false and `error` is `{ code, message
}` when the document loads but does not compile against the rig. The working pose starts at the bind
pose. Opening replaces the open document (undo entries of the old one then do nothing). Creating
without a path clears the panel Save path; saving then requires an explicit destination.

### `riggraph.state`

Params: `joints` (`true` adds the rig's `joints: [{ name, parent }]`). Returns `{ path, dirty,
revision, skeleton, valid, error, mirror, mirror_follow, controls, chains, constraints, presets,
source, pose_hash, selected }`. Each control carries its document fields plus `index`, `target` (where
an IK effector or pole was last moved, or null), `position` (where the viewport draws it), `translates`
(it moves rather than turns) and `hidden` (its Show box is off). Each preset is `{ name, source,
joints }` (the joint count). `source` is `"Bind"` or `{ "Clip": { "clip", "time" } }`.

### `riggraph.control`

Params: `op`, plus per op:

- `add { name, control }`: `control` is an object of control fields; `binding` and `space` are
  required, `shape` defaults to `"Box"`, `size` to 0.05 and `mode` to IK for an `IkEffector` or
  `IkPole` binding, else FK. Fields the format does not know are refused (`invalid_document`).
- `remove { name }`.
- `rename { name, to }`: constraints that name the control (`on` or `target`) follow the rename.
- `set { name, fields }`: a shallow merge over the control's fields (`shape`, `size`, `color`,
  `space`, `binding`, `mode`, `mirror_of`); `name` is not allowed here (use `rename`).
- `mode { controls | name, mode }`: `mode` is `"fk"` or `"ik"`; every listed control switches without
  moving the pose (the runtime's `set_mode`: FK → IK seeds the effector's target at the tip, IK → FK
  drops it), one undo entry for the list, the pose hash unchanged.

Returns `{ revision, controls, valid, error, pose_hash }`.

### `riggraph.chain`

Params: `op` (`add`, `remove`, `set`), `name`, `root`, `tip`, `solver` (`"two_bone"`, `"fabrik"`,
`"ccd"`), `iterations` (1..=256), `tolerance` (meters, > 0), `limits` (the Anim Graph `ChainIK` node's
limits shape). `add` needs `root`, `tip` and `solver`; `set` changes only the fields given, and `null`
clears `iterations`, `tolerance` or `limits` back to the defaults. Returns `{ revision, chains, valid,
error, pose_hash }`.

### `riggraph.constraint`

Params: `op` (`add`, `remove`, `set`), `name`, `on` (the constrained control), `kind` (`"point"`,
`"orient"`, `"parent"`, `"aim"`), `target` (the target control), `axis` (aim: the aiming axis in the
control's frame, default `[0, 0, -1]`), `up` (aim: the axis kept toward rig +Y, or `null`), `weight`
(0..=1, default 1), `enabled` (default true), `maintain_offset` (default false). `add` needs `on`,
`kind` and `target`. Returns `{ revision, constraints, valid, error, pose_hash }`.

### `riggraph.mirror`

Params: `axis` (`"x"`, `"y"`, `"z"`: the mirror plane's normal), `pairs` (`[["_l", "_r"], ...]`,
tokens matched as delimited name segments, see [Mirror](#mirror)), `clear` (`true` removes the setup).
Spec 104 § 9 had no way to author the mirror setup; this method is the one addition to its planned
names (ADR-10790). Returns `{ revision, mirror, valid, error }`.

### `riggraph.pose`

Params: `op`, plus per op:

- `get { joints? }`: `joints` is a list of joint names (default every joint); returns
  `{ pose_hash, source, joints: [{ name, translation, rotation, scale }] }`, the joint shape
  `editor.sample_into` returns (local TRS).
- `set { joint, translation?, rotation?, scale? }`: writes one joint's local TRS.
- `bind` or `reset`: the bind pose; the targets clear and the source becomes `Bind`.
- `clip { clip, time }`: seeds from a preview-rig clip at `time` seconds (the panel's Clip seed).
- `graph { params?, advance? }`: seeds from the Anim Graph preview's evaluation of the graph open in
  the Animation editor: `params` (`{ name: value }`, as `editor.anim_preview` takes them) are set,
  then the preview advances `advance` seconds (0..=60) in fixed 60 Hz steps at speed 1.0, whatever
  the preview's speed slider says (the slider keeps its value), so the same inputs give the same
  seed. It is the same evaluator `editor.anim_preview` runs, so the seeded pose hash equals the
  preview's for the same inputs. A graph that cannot evaluate, or a preview rig with a different
  joint count, is `bad_setting`. The source shows as the bind pose (a preset stores Bind or Clip only).
- `mirror`: mirrors the whole working pose through the mirror setup (`bad_mirror` without one).
- `preset { preset, name, to? }`: `preset` is `"apply"`, `"save"` (the working pose's every joint,
  over its source), `"rename"` (to `to`) or `"delete"`.

Every op but `get` returns `{ pose_hash, source }`. `snapshot` (seed from a running game's pose) is
not served yet: it answers `bad_setting` (see Known issues).

### `riggraph.solve`

The headless drag. Params: `control`, `translation` (target position, rig space; required for a
control that moves: an IK-mode effector or a pole), `rotation` (target rotation, rig space; required
for an FK control, optional for an effector), `steps` (1..=64, default 1), `mirror_follow` (sets the
panel's **Mirror follow** toggle before solving; it stays set). The move is cut into `steps` equal
sub-steps from where the control is (linear for the position, slerp for the rotation, the last step
exactly the target), each running one solve pass. A moving control (an IK effector or pole, whose
target is absolute) warm-starts each step from the step before; an FK control's input is read
against its rest place (a `World`-space control does not follow its joint), so each FK step solves
from the pose the call started at, as a panel drag does from the drag's start. Returns `{ pose_hash, moved,
residual_m, mirrored_chains, steps }`: `moved` is every joint whose local TRS bits changed, `residual_m`
the control's chain's final tip distance in meters (`null` for an FK control), `mirrored_chains` the
chains solved to a mirrored goal. One undo entry for the whole call.

A step that moves any joint farther than 1 m (model space) is refused with `solve_diverged`, and the
pose, the targets and the undo stack are left as they were: use more `steps`.

### `riggraph.save`

Params: `path` (save as; default where the document was opened). Writes the canonical text through
the format's writer, atomically; an unchanged document re-saves byte for byte. Returns `{ path, bytes,
dirty }`.

### Agent error codes

Every refusal is `F0002` with `data.reason` set to one of these (lowercase ascii, `_`). The format's
codes keep the meaning of the [Error codes](#error-codes) table above.

| Code | When |
|---|---|
| `rig_not_open` | a method other than `riggraph.open` before any document is open |
| `invalid_document` | the file is not a v1 document; a `control` object with a missing, wrong or unknown field; a pose or solve call while the open document does not compile against the rig |
| `duplicate_control`, `duplicate_chain`, `duplicate_chain_span`, `duplicate_binding`, `duplicate_constraint`, `duplicate_pose` | the edit or preset save would duplicate a name, a span or a binding |
| `unknown_control` | a control name the document lacks (`remove`, `rename`, `set`, `mode`, `solve`), or a constraint naming one |
| `unknown_chain` | a chain name the document lacks, or a binding naming one |
| `unknown_constraint` | a constraint name the document lacks |
| `unknown_joint` | a joint the rig lacks (a chain, a binding, `pose get` or `pose set`) |
| `unknown_preset` | a preset name the document lacks |
| `chain_not_a_chain`, `chain_not_two_bone` | a chain edit that would not compile against the rig |
| `cyclic_constraint` | a constraint edit that makes the constraint graph cyclic |
| `bad_setting` | a missing or malformed parameter, an unknown `op`, `mode`, `solver`, `kind`, `axis` or `rig`, `steps` outside 1..=64, a negative or non-finite clip time, a solve without the `translation` or `rotation` the control needs, an out-of-range `iterations`, `tolerance` or `weight` |
| `bad_mirror` | a mirror setup that does not fit the rig, or a pose mirror without one |
| `solve_diverged` | a solve step moved a joint more than 1 m |
| `bad_path` | not a `.riggraph.ron` path, or no path to open or save to |
| `path_outside_project` | the path leaves the project and the temp directory (`..`, a symlink out, another drive) |
| `open_failed` | the file cannot be read |
| `save_failed` | the write failed |
| `unknown_clip` | a clip the preview rig does not have |

### Example: build an arm rig and pose it

The calls in order (each line one request, then the interesting part of its answer):

```
riggraph.open { "path": "rigs/biped.riggraph.ron", "create": true, "rig": "demo" }
riggraph.chain { "op": "add", "name": "Spine", "root": "pelvis", "tip": "chest", "solver": "fabrik" }
riggraph.control { "op": "add", "name": "chest_ik", "control": {
  "space": { "Joint": { "joint": "chest", "offset": { "translation": [0, 0, 0], "rotation": [0, 0, 0, 1], "scale": [1, 1, 1] } } },
  "binding": { "IkEffector": { "chain": "Spine" } } } }
riggraph.state {}
  -> hand_l_ik's position is about [0.2, 1.02, 0.0] (New already made ArmL, ArmR, hand_l_ik, hand_r_ik, chest_fk and the _l/_r mirror)
riggraph.solve { "control": "hand_l_ik", "translation": [0.25, 1.15, -0.1], "steps": 4, "mirror_follow": true }
  -> residual_m under 0.001, mirrored_chains ["ArmR"], moved lists both arms' joints
riggraph.pose { "op": "preset", "preset": "save", "name": "reach" }
riggraph.save {}
editor.undo {}        (reverts the preset save; a second undo reverts the solve)
```

Re-opening the saved file gives the same controls, chains, constraints and presets; the working pose
starts at the bind pose again, and `riggraph.pose { "op": "preset", "preset": "apply", "name": "reach" }`
returns the solved pose hash.

### Agent tests

`cargo test -p regia_editor --lib riggraph_`, all through the agent dispatcher (`call_local`) with the
editor's methods installed: `riggraph_open_get_edit_round_trip` (open a temp file, read a control,
write it, read it back in the session and from the saved file, and an unchanged re-save is byte for
byte), `riggraph_unknown_method_is_rejected` (the draft prefix and `editor.rig_*` spellings are
unknown methods; the nine `riggraph.*` methods are registered), `riggraph_builds_and_poses_a_rig_end_to_end`
(open → chain → control → mirror → solve with mirror-follow → pose mirror → preset → save → re-open, the
preset restoring the solved hash), `riggraph_error_codes_fire_through_the_dispatcher` (every code in the
table once), `riggraph_undo_reverts_each_edit_class` and `riggraph_graph_seed_matches_the_anim_graph_preview`
(the seeded pose hash equals the Anim Graph preview's evaluated pose for the same params and steps, in
a second world that never saw the Rig Graph, with the preview's speed slider at 0.5 left untouched).
Review regressions pin refused-solve state preservation, clearing an unsaved document's Save path,
and unchanged-write revision/undo behavior. Additional checks cover repeated values across document
edits, the panel New helper, and an active drag plus the next solve after a refusal (ADR-10858).

### Known issues

- `riggraph.pose` `snapshot` (seed from a running game's pose) is not served yet; it answers
  `bad_setting`. Seed from a clip, the Anim Graph preview (`graph`) or a preset instead.
- `riggraph.pose` `graph` uses the Anim Graph open in the Animation editor; spec 104 § 9's `graph`
  parameter (a graph path) is not taken: open the graph with `editor.anim_open` first.
- `rig: "gltf"` is not a value of `riggraph.open`: load the glTF rig in the Animation editor
  (`editor.anim_rig`) and open with `"selected"`.
