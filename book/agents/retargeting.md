# Retargeting editor (`editor.retarget_*`)

Spec: `docs/specs/85-retarget-crowds.md` § 2.5 (ADR-7801). The Retarget panel (a tab of the bottom group of the default layout,
panel id `retarget`) maps one rig's bones onto another's by body chain, aligns chains to a reference pose, previews a source
clip on both rigs side by side and bakes clips for the target. The panel and these methods edit the same state.

The map is saved as an ordinary `.retarget.ron` setup (format v3, `docs/formats/retarget-ron.md`): both sides as
`Explicit` role → joint maps, each chain's alignment as the `rest_offset_deg` of every role in the chain, and the IK
goals list. The
preview and the batch use the runtime `Retargeter` built from that setup, so a game that loads the file plays what
the panel shows.

To check a retarget on placed rig entities instead, use `anim.retarget_check`
([Retargeting on real content and crowds](retarget-crowds.md)).

## Open two rigs

A rig is a built-in name or a project file:

- `demo`: the editor's procedural biped (six clips);
- `fixture:source`: a Mixamo-style rig in an A-pose, facing −Z, with a tail and four clips (`Wave`, `Stride`,
  `Nod`, `Turn`);
- `fixture:target`: a game-style rig in a T-pose, facing +Z, with an upper-arm twist joint and a tail;
- a `.glb`/`.gltf` (its first skin and its clips) or a `.bvh` (default import settings; its one clip).

```json
{"method": "editor.retarget_open",
 "params": {"source": "fixture:source", "target": "fixture:target"}}
→ { "open": true,
    "source": { "name": "fixture:source", "joints": 24, "clips": ["Wave", "Stride", "Nod", "Turn"],
                "naming": { "setting": "auto", "convention": "namespaced_camel", "score": 1.0,
                            "tied": [], "twist": [], "unmapped": [...] } },
    "target": { "name": "fixture:target", "joints": 26, "naming": { ... } },
    "chains": [ { "chain": "root", "label": "Root", "mapped": 0, "roles": 1,
                  "rest_offset_deg": [0, 0, 0], "rows": [] }, ... ],
    "other": [], "path": null, "dirty": false, "clip": "Wave", "batch_job": null }
```

The map starts empty. Pass `setup` (a `.retarget.ron` path) to open with a saved map: each side's role source
(`Guess`, `ByName`, `Profile`, `Explicit`, plus overrides) is resolved against its skeleton into an explicit map.

## Auto-map

```json
{"method": "editor.retarget_auto_map", "params": {}}
→ { ...state..., "by_chain": ["chest", "head", "hips", ...], "by_name": ["tail_1", "tail_2"] }
```

The rules, in order:

1. **By chain.** Each skeleton's roles come from its [bone naming convention](#bone-naming). Roles the convention
   leaves open are guessed from joint names (the rules in
   [Retargeting on real content and crowds](retarget-crowds.md#roles)). Every role both rigs have is paired. The
   humanoid roles group into seven chains, and finger roles (`leftIndexProximal`) list under "Other":

   | Chain | Roles |
   |---|---|
   | `root` | `hips` |
   | `spine` | `spine`, `chest`, `upperChest` |
   | `head` | `neck`, `head` |
   | `left_arm`, `right_arm` | `leftShoulder`, `leftUpperArm`, `leftLowerArm`, `leftHand` (and right) |
   | `left_leg`, `right_leg` | `leftUpperLeg`, `leftLowerLeg`, `leftFoot`, `leftToes` (and right) |

2. **By name.** Each target joint still unmapped pairs with the first unmapped source joint whose name matches
   after dropping a `namespace:` prefix, case and every character that is not a letter or a digit
   (`mixamorig:Tail1` ↔ `tail_1`). The pair becomes a custom role named after the target joint, listed under
   "Other".

Twist, IK, end and helper joints never take a humanoid role. Auto-map replaces the map and keeps the rest offsets
of roles that are still mapped.

### Bone naming

A convention says how a tool names its bones, so a rig from that tool maps without work by hand (ADR-16886):

| Id | Example joint |
|---|---|
| `auto` | Detect the convention from the joint names (the default). |
| `namespaced_camel` | `rig:LeftForeArm` |
| `snake_side_suffix` | `lowerarm_l` |
| `spaced_side_letter` | `Bip01 L Forearm` |
| `side_prefix_snake` | `left_forearm` |

A `.glb`/`.gltf` rig takes the `bone_naming` of its import settings
([Import settings](import-settings.md#bone-naming)). To choose one for the open rigs, name it in the call:

```json
{"method": "editor.retarget_auto_map",
 "params": {"source_naming": "auto", "target_naming": "snake_side_suffix"}}
→ { ...state..., "by_chain": ["chest", "head", "hips", ...], "by_name": ["tail_1", "tail_2"] }
```

The state's `source.naming` and `target.naming` say what each choice came to:

- `setting` is the chosen id; `convention` is the one in use, or `null` when none was recognized.
- `score` is the share of the required humanoid roles the convention names a joint for, 0 to 1.
- `tied` lists the conventions that fit equally well. Detection then picks none of them: name one.
- `twist` lists the twist joints, and `unmapped` the other joints without a role.

In the panel, **Source bone naming** and **Target bone naming** are the same choice, each with its score beside it.
The next **Auto-map** uses it.

## Edit the map

```json
{"method": "editor.retarget_map_set", "params": {"role": "leftHand", "target": "hand_l"}}
{"method": "editor.retarget_map_set", "params": {"role": "tail_2", "source": null}}
{"method": "editor.retarget_map_set", "params": {"chain": "left_arm", "rest_offset_deg": [0, 0, -10]}}
{"method": "editor.retarget_map_set", "params": {"chain": "left_arm", "align": "t_pose"}}
→ { ...state..., "changed": ["align"] }
```

- `role` with `source` and/or `target` sets that side's joint, or clears it with `null`. A role may be any name;
  humanoid role names list under their chain, others under "Other".
- `chain` with `rest_offset_deg` sets the chain's rest-pose alignment: XYZ Euler degrees, object space, written to
  every role of the chain.
- `chain` with `align` (`t_pose` or `a_pose`) computes that offset. With it, the target's aim bone points along the
  reference direction while the source stands in its bind pose:
  - arms out to the target's sides (level for a T-pose, 45° down for an A-pose);
  - legs straight down;
  - spine and head straight up.

  The aim bones are upper arm → forearm, thigh → shin, spine → chest and neck → head. The root has none.

Without an offset, the runtime's own rest correction already turns each target bone onto the source's bind
direction, so a T-pose target driven by an A-pose source shows the A-pose at rest. Align a chain when the target
should show the reference pose instead.

## Preview

```json
{"method": "editor.retarget_preview", "params": {"clip": "Stride", "time": 0.3}}
→ { "clip": "Stride", "time": 0.3, "duration": 1.0, "playing": false,
    "facing_yaw_deg": 180.0, "translation_scale": 0.9, "mapped_joints": 24,
    "source_root": [x, y, z], "target_root": [x, y, z],
    "chains": [ { "chain": "spine", "source_dir": [0, 1, 0], "target_dir": [0, 1, 0], "angle_deg": 0.0 }, ... ] }
```

The source clip is sampled on the source rig at `time` and retargeted with the current map. For each chain the
result gives the aim bone direction on both rigs (the source's turned by the facing yaw) and the angle between
them: near 0 for a chain without an offset, the offset's angle for an aligned chain. `playing: true` plays the
panel's preview; the panel draws both rigs side by side, the source turned to face the same way as the target.

## Solver and planted feet

```json
{"method": "editor.retarget_map_set", "params": {"solver": "WholeBody", "foot_plant": true}}
→ { ...state..., "solver": "WholeBody", "foot_plant": true, "changed": ["solver", "foot_plant"] }
{"method": "editor.retarget_preview", "params": {"clip": "Stride", "time": 0.3, "compare": true}}
→ { ..., "solver": "WholeBody", "foot_plant": true,
    "comparison": { "transfer": { "foot_slide": ..., "joint_limit_hits": ..., "hand_reach_error_max": ...,
                                  "hand_reach_error_mean": ..., "planted_frames": ... },
                    "whole_body": { ... } } }
```

- `solver` is `Transfer` (default: bone directions, joint by joint) or `WholeBody` (hips and joints solved together so
  that hands and feet reach their scaled places and no joint leaves its range).
- `foot_plant` holds each foot where it lands and eases it back after it lifts.
- Both are saved in the map. The batch, a BVH import that names the file, and `RetargetSetup::build` use them. With
  either one on, the preview shows a frame of the bake.
- `compare: true` measures both solvers on the preview clip. The fields are explained in
  [Compare the solvers](retarget-crowds.md#compare-the-solvers).

In the panel, these are the **Solver** list, the **Hold planted feet** checkbox and the **Compare solvers** button.

## Save

```json
{"method": "editor.retarget_save", "params": {"path": "assets/anim/mixamo-to-guard.retarget.ron"}}
→ { "path": "...", "text": "(\n    format_version: 3, ..." }
```

The file is written atomically. Without `path` the map goes back to the file it was opened from or last saved to.
A BVH import that names the file (see [Write the map into a BVH import](#write-the-map-into-a-bvh-import)) follows it:
the next cook bakes the saved map.

## Retarget clips (batch)

```json
{"method": "editor.retarget_batch",
 "params": {"out_dir": "cooked/retargeted", "clips": ["Wave", "Stride"], "wait": true}}
→ { "job": "retarget_batch:1", "done": true,
    "result": { "written": [".../Wave.cooked", ".../Stride.cooked"], "count": 2, "cancelled": false } }
```

Each selected source clip (all of them when `clips` is absent) is baked with `Retargeter::retarget_clip` and
written as `<out_dir>/<clip>.cooked`. That file is a cooked-file container holding the compressed
`regia_animation::AnimationClip` payload, the same encoding the cook writes for a retargeted BVH clip
(`retarget/<name>`). Characters other than letters, digits, `-`, `_` and `.` in a clip name become `_`.

The batch is an editor job (`retarget_batch:<n>`):

- `agent.job_status` and the background-task row show its progress.
- `editor.cancel_job { id }`, `agent.job_cancel` and the panel's Cancel button stop it.
- Clips are staged in a hidden folder and moved into `out_dir` only after every clip is baked. A cancelled
  batch writes no clip and leaves no partial file; a move that fails part way removes the clips it had
  already moved, so a failed batch leaves none either.
- Without `wait`, the call returns at once with the job id.

A baked clip's end pose matches the runtime `Retargeter`'s pose for the same map within the cook's compression
tolerances (`CompressionSettings::default()`: 0.005 rad, 5 mm). The test
`a_baked_clips_end_pose_matches_the_runtime_retargeter_for_the_same_map` prints the measured worst error.

## Write the map into a BVH import

```json
{"method": "editor.retarget_open", "params": {"source": "assets/anim/legs.bvh", "target": "rigs/guard.glb"}}
{"method": "editor.retarget_save", "params": {"path": "assets/retarget/legs.retarget.ron"}}
{"method": "editor.retarget_write_bvh", "params": {}}
→ { "path": "assets/anim/legs.bvh", "settings": "(retarget: Some((target: \"rigs/guard.glb\", skin: 0, bone_map: {...}, setup: Some(...))))",
    "cooked": 3, "skipped": 0, "errors": [],
    "target": "rigs/guard.glb", "skin": 0,
    "bone_map": { "Hips": "Pelvis", "LegA": "Right", "LegB": "Left" }, "skipped_roles": ["spare"],
    "setup": "assets/retarget/legs.retarget.ron", "unsaved_edits": false }
```

A BVH clip has no skin of its own. The cook retargets it onto the skin named by the `retarget` field of its
`.meta` import settings and writes the result as the sub-asset `retarget/<clip>`. Without a bone map, that
retarget pairs the two skeletons by guessed humanoid roles, which fails or crosses limbs on joints with
unusual names. `editor.retarget_write_bvh` writes the panel's map into that field, so the cooked clip pairs
exactly the joints the panel pairs:

- `bvh` is the source `.bvh` under `assets/` (default: the open source rig when it is a file).
- `target` is the `.glb`/`.gltf` the clip is retargeted to (default: the open target rig when it is a file).
- `skin` is the target file's skin index (default 0).
- Every map row with both a source and a target joint becomes one pair (source joint → target joint). Rows with
  one side unmapped are left out and listed in `skipped_roles`.
- `setup` is the `.retarget.ron` file the cook bakes under: chain rest offsets, skipped roles, scales and IK goals.
  By default it is the file the panel's map was opened from or last saved to, when that file is in the project, else the
  one the settings already name. `null` writes the joint pairs alone.
- Save the map first. The cook reads the file, not the panel, so `unsaved_edits: true` means the panel holds edits the
  bake does not have. Unsaved edits of the joint pairs are refused (`retarget_bvh_bad_setup`), because the pairs and the
  file would disagree.
- A setup the settings already name, and the panel does not own, is kept without a check; the cook reports a bad one
  in `errors`.
- The other import settings are kept. The BVH is checked with its current settings, as the cook imports it.
- The write is one undo entry: undo puts the `.meta` back, redo writes it again. The project is cooked after
  the write; `cooked`, `skipped` and `errors` are the cook's counts and failures, as in `editor.set_import_settings`.

In the panel, **Write to BVH import** sits next to **Save map** and is enabled when the source rig is a `.bvh`
file. The status line reports the pair count, or the refusal, and says when the panel has unsaved edits.

After the write the cook follows the files: an edit of the setup, the target or the BVH bakes `retarget/<clip>` again,
and a target or setup that no longer fits is a cook error that leaves the last good clip in place
([BVH import](bvh-import.md#playing-it-on-a-project-character-retarget)).

### BVH write errors

Errors are `invalid_params` with `data.reason`:

| Reason | When |
|---|---|
| `retarget_not_open` | No source and target rig are open. |
| `retarget_bvh_empty_map` | No map row has both a source and a target joint. |
| `retarget_bvh_joint_reused` | One joint is on two rows of the same side (the import pairs each joint once). |
| `retarget_bvh_not_bvh` | `bvh` is missing (the source rig is not a file), is not a `.bvh` under `assets/`, or does not import. |
| `retarget_bvh_bad_target` | `target` is missing, is not a `.glb`/`.gltf` in the project, does not import, has no skin `skin`, or `skin` is not a non-negative integer. |
| `retarget_bvh_joint_missing` | A mapped joint is not in the BVH (source) or in the target skin. |
| `retarget_bvh_bad_setup` | `setup` is not a path or `null`, or the setup file cannot be read, does not parse, does not fit the BVH or the target skin, or pairs other joints than the panel. |
| `retarget_bvh_io` | The `.meta` cannot be written; nothing changed. |
| `asset_not_imported` | The BVH has no `.meta` yet (cook the project first). |
| `asset_settings_invalid` | The BVH's current settings do not parse, or the written settings would not. |

`path_outside_project` follows the document-path rule below.

## Errors

Errors are `invalid_params` with `data.reason`:

| Reason | When |
|---|---|
| `retarget_not_open` | No source and target rig are open. |
| `retarget_bad_rig` | `source`/`target` is missing, not a built-in, or does not load (not `.glb`/`.gltf`/`.bvh`, no skin). |
| `retarget_unknown_role` | An empty role name. |
| `retarget_unknown_joint` | A joint the rig on that side does not have, or a value that is not a name or `null`. |
| `retarget_unknown_chain` | A chain other than `root`, `spine`, `head`, `left_arm`, `right_arm`, `left_leg`, `right_leg`. |
| `retarget_bad_offset` | `rest_offset_deg` is not three finite numbers. |
| `retarget_bad_pose` | `align` is not `t_pose` or `a_pose`. |
| `retarget_cannot_align` | The root, or a chain whose aim bones are not mapped on both rigs (an arm also needs the target's left and right legs or arms). |
| `retarget_nothing_to_set` | `editor.retarget_map_set` got no role edit, chain edit, `solver` or `foot_plant`. |
| `retarget_bad_solver` | `solver` is not `Transfer` or `WholeBody`. |
| `retarget_bad_foot_plant` | `foot_plant` is not true or false. |
| `retarget_build_failed` | The map does not build a retargeter (no shared role, or a joint that is gone). |
| `retarget_unknown_clip` | The source rig has no such clip, or no clips at all. |
| `bone_naming_unknown` | `source_naming` or `target_naming` is not a bone naming id. |
| `retarget_io` | A file cannot be read or written, or `path`/`out_dir` is missing. |
| `retarget_busy` | A batch is already running. |
| `job_start_failed` | The batch's worker thread could not start. |
| `bad_setup` | A `setup` file does not parse, has another `format_version`, or names an unknown built-in profile. |

Paths follow the editor's document-path rule (project-relative, or absolute under the project or the temp
directory): `path_outside_project` otherwise. The panel's rig paths, Save path and output folder follow the
same rule and show the refusal in the panel's status line.

## Limits

- Only a BVH import retargets in the cook. The clips of a `.glb`/`.gltf` source have no retarget import setting: bake
  them with the batch, or load the `.retarget.ron` at runtime with `RetargetSetup::from_ron_str` and
  `RetargetSetup::build`.
- Crowds are out of scope for the panel (see spec 85 § 3).

## IK goals

A retarget keeps the target's bone lengths and scales only the hips. On a target whose legs or arms have other
proportions, planted feet then slide or sink and two hands on a prop drift apart. IK goals fix this at bake
(ADR-8476). Each goal is an `[upper, lower, end]` chain of roles mapped on both rigs. After the pose transfer, the
two-bone solver puts the chain's end where the source put it, times the translation scale:

- `Contacts` (feet): the goal holds still while the source end is planted, at the target's own ankle height.
- `ScaledWorld` (hands on a prop, a weapon grip): the goal follows the source on every frame.

The goals are saved in the map's `ik_goals` list. The batch bakes them, and `anim.retarget_check` reports them
([IK goals in the check](retarget-crowds.md#ik-goals)).

```json
{"method": "editor.retarget_goal_set", "params": {"preset": "feet", "preview": true}}
{"method": "editor.retarget_goal_set",
 "params": {"roles": ["rightUpperArm", "rightLowerArm", "rightHand"], "mode": "ScaledWorld", "weight": 1.0}}
{"method": "editor.retarget_goal_set", "params": {"index": 2, "mode": "Contacts"}}
{"method": "editor.retarget_goal_set", "params": {"index": 2, "remove": true}}
→ { ...state..., "ik_goals": [ { "roles": ["leftUpperLeg", "leftLowerLeg", "leftFoot"], "mode": "Contacts",
                                 "weight": 1.0 }, ... ],
    "goal_preview": true, "changed": ["preset", "preview"],
    "checks": [ { "roles": [...], "mode": "Contacts", "weight": 1.0, "resolved": true, "max_residual": 0.0001,
                  "mean_residual": 0.00003, "planted_frames": 16, "planted_slide": 0.0002 }, ... ] }
```

- `preset` appends `feet` (`Contacts` goals on both legs) or `hands` (`ScaledWorld` goals on both arms).
- `roles`, `mode` and `weight` add a goal, or change goal `index` when it is given. A new goal needs `roles`; its mode
  defaults to `ScaledWorld` and its weight to 1.
- `remove: true` removes goal `index`.
- `preview` sets the panel's "Preview with goals" toggle. With it on, `editor.retarget_preview` (which also takes
  `goals`) shows the bake with the goals solved, sampled at the preview time. With it off, it shows the plain pose
  transfer.
- `checks` has, per goal, the residual and planted slide on the preview clip (empty without a clip). The fields are
  those of [`clip.goals` in the check](retarget-crowds.md#ik-goals).

In the panel, the goals list sits under the preview: role pickers for the three joints, the mode, the weight, a
Remove button, and below each goal its residual and planted slide.

### Goal errors

| Code | Meaning |
| --- | --- |
| `retarget_bad_goal` | `roles` is not three distinct, non-empty role names, `mode` is not `ScaledWorld` or `Contacts`, `weight` is outside `0..=1`, or `preset` is not `feet` or `hands`. |
| `retarget_unknown_goal` | There is no goal at `index`, or `remove` has no `index`. |
| `retarget_not_open` | No rigs are open. |
