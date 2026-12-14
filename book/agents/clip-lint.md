# Clip lint (`asset.clip_lint`)

Read one animation source or one cooked clip. Permission: `read`. Read-only sessions may call it.
The editor advertises the `clip_lint` capability. The call does not resample, retarget, or rewrite
the file. `rewrote_source` is always false.

`clip` and `channel` select which clip and which channel the lint examines. They do not move the
clip timeline and they do not change playback.

```json,ignore
{"jsonrpc":"2.0","id":1,"method":"asset.clip_lint","params":{"path":"assets/hero.glb","clip":"walk","channel":0}}
```

| Parameter | Meaning |
|---|---|
| `path` | Project-relative `.gltf`, `.glb`, or cooked `.fckd` path. Required. |
| `settings` | Optional object. Unknown fields are refused. |
| `clip` | Optional planned clip name, or the glTF animation name. Omit it to examine every clip. |
| `channel` | Optional channel index. Omit it to examine every channel. |

A file larger than 1 MiB returns `content_lint_limit` and names `asset.content_lint_start`.

## What the result means

`ok` means the lint finished. Findings can still be present. Each finding has `code`, `location`,
and `message`. `location` contains `clip/` and `channel/`. `channels` lists every examined channel,
including ones the importer will not deliver. `supported` is false for those. `work` counts
channels, keys, findings, and `allocations` (`channels + keys + findings`).

| Code | Meaning |
|---|---|
| `clip_range_out_of_range` | A split range is outside the duration of the channels the importer keeps. The check runs before the importer clamps the range. |
| `clip_key_sequence` | Input times are empty, non-finite, negative, or not increasing, or a key count does not match. |
| `clip_duration_keys` | A cooked duration or a cooked key count does not match its curve. |
| `clip_quaternion_nonfinite` | A rotation sample or a cubic tangent is non-finite. |
| `clip_quaternion_zero` | A rotation has length zero. Normalizing it is not safe. |
| `clip_quaternion_non_unit` | A cooked rotation is not a unit quaternion. A finite non-zero source rotation is normalized on import and is not this finding. |
| `clip_morph_incompatible` | A weights channel does not match the mesh morph targets. |
| `clip_skeleton_incompatible` | A joint index is outside `settings.joint_count` when that limit is set. |
| `clip_unsupported_target` | The channel's class is outside `settings.delivery`. The channel stays in `channels`. |
| `clip_loop_tolerance` | An opted-in class exceeds its rotation gap. Absent classes do not check. |
| `clip_root_motion_tolerance` | An opted-in class exceeds its root-motion gap, and a root-motion mode is set. |

## Settings

`settings.delivery` overlays the importer default. Omitted flags stay at that default: joint
transforms and morph weights on, plain-node transforms off. Set
`settings.delivery.plain_node_transform` to true when a later importer delivers transforms on
nodes that are not skin joints. The channel list does not change.

`settings.ranges` and `settings.clips` use the importer's split names. `settings.classes` is a
list of `{class_name, clips, loop_rotation_radians, root_motion_metres}`. A missing, null,
non-finite, or negative tolerance does not check that class. `settings.root_motion` is `none`,
`xz`, `xyz`, or `yaw`.

`settings.joint_count` and `settings.morph_target_count` are optional limits.
`settings.max_channels`, `settings.max_keys`, and `settings.max_findings` are budgets. Past a
budget the call is an error, not a short clean report.

## Errors

`data.reason` is `clip_lint_params`, `clip_lint_settings`, `clip_lint_limit`, `clip_unreadable`,
`content_lint_limit`, `content_lint_cancelled`, `content_lint_changed`, `gltf_unreadable`, or
`path_outside_project`.

## Source and cooked

A `.gltf` or `.glb` is a source. The geometry linter's `gltf_rig_*` rows stay as they are. This
method adds `clip_*` evidence. Those rows also appear on the source-lint report and in Problems.
Cook `Fail` does not stop on a `clip_*` warning by itself. `regia assets validate --strict` fails
on any unsuppressed warning.

A `.fckd` file is a cooked clip. Versions the cooked loader already reads stay readable. This
check does not bump cooked-clip. Cooked keys are already imported, so a cooked rotation must be
finite, non-zero, and unit.

Resampling, retargeting, and an artistic loop change stay manual. The linter does not write a
normalized quaternion back to the file.

## Workflow

Call `asset.clip_lint`, then `play.wait_until` and `play.expect` on a fact you stored from the
result. The lint itself does not publish a world component.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

Host methods outside the runtime schema (the `agent-examples` check does not read this block):

```text
asset.clip_lint {"path": "<path>"}
```
