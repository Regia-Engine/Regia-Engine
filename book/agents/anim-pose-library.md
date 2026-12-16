# Pose library (agents)

ADR-13590 and ADR-14369. The pose library works on the Animation editor's preview rig and its clips. You can copy the
pose a clip plays at a time, paste it at another time or onto another character, save it as a named pose,
apply a saved pose fully or partly, and mirror left and right. The editor state is
`regia_editor::anim::pose_library`. The keys are written by the animation tools' own key writer
(`regia_animation::anim_tools::key_joint`), the same writer the tween and the Rig Graph's key-pose use.

## Clip panel

Open **Clip** and use **Pose library** below the timeline. **Copy pose** samples the current
frame. Scrub to another frame or switch preview rigs, then choose **Paste pose**. Set **Blend
amount** before pasting, applying or mirroring. **Mirror pasted pose** changes the paste
operation. **Mirror pose** mirrors the current frame. Both use the open Rig Graph's mirror setup.

With a Rig Graph document open, enter a **Pose name** and choose **Save pose**. Select a row
under **Saved poses**, then choose **Apply pose**. The list and clipboard also respond to
`editor.anim_pose`. Use `editor.capture_panel` with `panel: "anim_clip"` to inspect the panel.

Tab and Shift+Tab move between controls. Use Left and Right on the blend slider, Up and Down
in the saved-pose list and Enter or Space to activate a focused item.

## Poses as assets

A saved pose is a named **preset of the open Rig Graph document** (`.riggraph.ron`, spec 104 § 4). It holds
every joint's local rotation, translation and scale by joint name, plus where the pose came from (`Clip {
clip, time }`). Saving a pose is one undo entry on that document and makes it dirty; saving the document
(`riggraph.save`) writes the pose to disk. The `riggraph.pose` presets operations rename and delete saved
poses. No new file format is involved.

## The clipboard

`copy` takes the pose the clip plays at the time: the clip sampled over the bind pose, every joint. The
clipboard is view state. It lives in memory, is not saved and is not on the undo stack. It remembers the
rig, clip and time it came from. Paste matches joints **by name**, so a pose copied on one character
pastes onto another that shares joint names. Joints of the target the pose does not name come back as
`unmatched` and are left alone.

## Writing a pose

`paste`, `apply` and `mirror` key a pose into the clip at the time (default: the Clip panel's clip and
playhead):

- **Which joints.** The joints of `controls` (a Rig Graph control keys its joint, or its chain from root
  to tip; any other name is a joint of the preview rig). Without `controls`, the tool selection of
  `editor.anim_selection_set` takes precedence, followed by the highlighted Clip preview joint.
  With no selection, the operation targets every joint. An explicit `controls: []` refuses with
  `bad_setting`.
- **How much.** `blend` in 0..=1 (default 1) mixes the pose with what the clip already plays at that
  time: translation and scale linearly (`a + (b − a) w`), rotation by slerp. 0 leaves the clip as it
  is, 1 writes the full pose.
- **Keys.** Each channel whose value at the time changes gets a key there. A key within 0.1 ms is
  replaced. A constant channel becomes keyed and holds its old value at 0 and at the clip's end, so
  the rest of the clip plays as before.
- **Undo.** The whole call is **one undo entry** (`editor.undo` restores the clip exactly). A call that
  changes nothing (`pushed: false`) adds no entry.

Joint key edits stay in the editor session, like the tween's. The `.animedit.ron` sidecar (frozen v1)
has no joint-key field, so the keyed clip is not written back to its source file.

## Mirror

Mirroring maps each target joint to its partner through the setup's name token pairs. Example: with
`[["_l", "_r"]]`, `hand_l` pairs with `hand_r`, and a joint with no token, such as `pelvis`, is its own
partner. The target joint then takes the partner's local transform reflected through the plane whose
normal is `axis`. Scale is copied unchanged. The setup comes from `pairs` and `axis` when passed. If they
are not, it is the open Rig Graph document's mirror setup, and `axis` alone overrides that setup's plane.
With neither, the call refuses `no_mirror_setup`.

`mirror` mirrors the clip's own pose at the time onto the chosen joints. Choose both sides (for example
`["thigh_l", "thigh_r"]`) to swap them; choose one side to copy the other side onto it. Before writing, the
setup is checked against the preview rig's hierarchy: every partner must exist, partners must pair back,
and partners' parents must be partners. A setup that fails this check refuses `bad_mirror`. `paste` and
`apply` take `mirror: true` to write the pose mirrored.

## `editor.anim_pose`

Params:

| Param | Type | Meaning |
| --- | --- | --- |
| `action` | string | `"copy"`, `"paste"`, `"save"`, `"apply"`, `"mirror"` or `"list"`. |
| `name` | string | The saved pose (`save`, `apply`). |
| `blend` | number | 0..=1, default 1 (`paste`, `apply`, `mirror`). |
| `controls` | array | Control or joint names to write. Defaults to the tool selection, then the highlighted Clip preview joint, then all joints. |
| `mirror` | boolean | Write the pose mirrored (`paste`, `apply`; `mirror` always mirrors). |
| `axis` | string | Mirror plane normal `"x"`, `"y"` or `"z"`. |
| `pairs` | array | Mirror name token pairs, e.g. `[["_l", "_r"]]`. |
| `clip` | string | Clip name (default: the Clip panel's clip). |
| `time` | number | Seconds (default: the Clip panel's playhead). |

Every answer carries `{ action, revision, poses: [{ name, source, joints }], clipboard: null | { rig, clip,
time, joints } }`. `source` is `"bind"` or `{ clip, time }`; `joints` is a count. `revision` is the key
revision the motion trails use, bumped by every key edit, its undo and its redo. `copy` adds `{ clip, time }`
and `save` adds `{ name, source }`. `paste`, `apply` and `mirror` add `{ clip, time, blend, mirrored, keys:
[{ joint, name, translation, rotation, scale }], unmatched: [joint name], pushed }`. In `keys`, a channel
left alone is `null`.

```json
{"method": "editor.anim_pose", "params": {"action": "copy", "clip": "walk", "time": 0.2}}
{"method": "editor.anim_pose", "params": {"action": "paste", "clip": "walk", "time": 0.7, "blend": 0.5}}
{"method": "editor.anim_pose", "params": {"action": "save", "name": "Contact", "time": 0.2}}
{"method": "editor.anim_pose", "params": {"action": "apply", "name": "Contact", "controls": ["thigh_l"]}}
{"method": "editor.anim_pose", "params": {"action": "mirror", "controls": ["thigh_l", "thigh_r"], "pairs": [["_l", "_r"]]}}
```

The MCP tool name is `anim_pose`.

### Errors

Refusals are `F0002` with `data.reason`. Nothing changes on a refusal.

| `data.reason` | When |
| --- | --- |
| `empty_clipboard` | `paste` with nothing copied. |
| `no_mirror_setup` | Mirroring with no `pairs` and no mirror setup on the open Rig Graph document. |
| `no_matching_joints` | The pose names none of the chosen joints of the preview rig. |
| `bad_mirror` | The mirror setup pairs a joint with one the preview rig lacks, does not pair back, or breaks the hierarchy. |
| `rig_not_open` | `save` or `apply` with no Rig Graph document open. |
| `unknown_preset` | `apply` of a name the document has no saved pose for. |
| `duplicate_pose` | `save` of a name the document already has. |
| `unknown_joint` | `save` of a pose containing a joint absent from the open Rig Graph document's skeleton. |
| `no_rig` | No preview rig is loaded (`editor.anim_rig` first). |
| `unknown_clip` | The preview rig has no clip of that name. |
| `unknown_control` | A name is neither a Rig Graph control nor a joint of the preview rig. |
| `bad_setting` | A missing or unknown `action`, a missing `name`, no clip, a time outside the clip, `blend` outside 0..=1, an empty name or `controls` list, or a malformed `axis` or `pairs`. |

## Known issues

- Saved poses need an open Rig Graph document. A standalone pose asset file is not part of this format.
