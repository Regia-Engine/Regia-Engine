# BVH motion-capture import (`editor.bvh_inspect`)

Motion-capture libraries ship as Biovision hierarchy (`.bvh`) files. Regia cooks one to the animation formats it
already has (ADR-2532): the file's **skeleton** is the primary output (`regia_animation::Skeleton`) and its
**clip** is the sub-asset `clip/<name>` (`regia_animation::AnimationClip`). A BVH has no mesh, so nothing else is
written. Drop `hero_walk.bvh` under `assets/` and `regia cook` (or the editor import) does the rest. No cooked format
is added, so there is no new format version and no migrator.

## What is read

`HIERARCHY` with `ROOT`, `JOINT` and `End Site`, each with `OFFSET` and (except end sites) `CHANNELS`, then `MOTION`
with `Frames:`, `Frame Time:` and one line of values per frame. Channels are `Xposition`, `Yposition`, `Zposition`
(each at most once per joint) and up to three of `Xrotation`, `Yrotation`, `Zrotation` in **any order**.

- Rotations are degrees and compose in the order the file lists them, first channel outermost:
  `CHANNELS 3 Zrotation Xrotation Yrotation` is `Rz * Rx * Ry` (column vectors).
- A joint's local translation is its `OFFSET` plus its position channels.
- A joint with no channels stays at its `OFFSET`.
- `End Site`s are dropped unless `end_sites: true` (they become joints named `<parent>_end`).
- Files with several `ROOT`s keep all of them.

## Settings

The `.meta` `settings` string is RON; every field is optional.

| Field | Default | Meaning |
| --- | --- | --- |
| `unit` | `Meters` | Unit of the file's lengths: `Meters`, `Centimeters`, `Millimeters`, `Inches`, `Feet`. |
| `unit_scale` | `1.0` | Extra factor after `unit` (must be positive). |
| `up_axis` | `Y` | `Z` turns the roots -90 degrees about X so +Z becomes +Y. |
| `keep_forward` | `false` | `false` bakes the project's 180 degree yaw into the roots, as the glTF importer does (ADR-009). |
| `root_motion` | `None` | `XZ`, `XYZ` or `Yaw`: tags the first root as the clip's root-motion joint, like the glTF path. |
| `rotation_tolerance_degrees` | `0.05` | Key reduction error bound for rotations. `0` keeps every key. |
| `translation_tolerance` | `0.0005` | Key reduction error bound for translations, meters. `0` keeps every key. |
| `end_sites` | `false` | Keep `End Site`s as joints. |
| `clip_name` | file stem | Name of the clip. |
| `retarget` | none | See below. |
| `limits` | see below | Hard caps on untrusted input. |

Key reduction drops a key while the curve without it stays within the tolerance of the original keys
(Ramer-Douglas-Peucker over time, per curve); a curve that never leaves tolerance of its first key becomes a constant.

Limits (`limits`): `max_file_bytes` 256 MiB, `max_joints` 1,024, `max_frames` 1,000,000, `max_channels` 8,192 per
frame, `max_depth` 256.

Example, a library in centimeters, Z-up, with root motion:

```ron
(unit: Centimeters, up_axis: Z, root_motion: XZ, rotation_tolerance_degrees: 0.1)
```

## Playing it on a project character (`retarget`)

```ron
(
  unit: Centimeters,
  retarget: Some((
    target: "assets/characters/guard.glb",
    skin: 0,
    bone_map: {"Hips": "pelvis", "Spine": "spine_01"},
    setup: Some("assets/retarget/mocap_to_guard.retarget.ron"),
  )),
)
```

The cook reads the target's skin and also writes `retarget/<name>` (the clip retargeted by the existing retargeter,
`docs/specs/85-retarget-crowds.md`) with `retarget/skeleton/<first joint>`, a copy of the target skeleton the
retargeted clip depends on. `bone_map` is source (BVH) joint to target joint. Leave it empty and both skeletons'
humanoid roles are guessed from joint names, as the retarget setup does. Targets are `.glb`/`.gltf` files.

`setup` (optional, `.meta` v4, ADR-14068) names a project-relative `.retarget.ron` file, and the cook bakes the clip
under it: rest offsets, skipped roles, translation and root-motion scales, IK goals (ADR-16675). The baked clip is what
the runtime `Retargeter` gives for the same file. [The retarget panel](retargeting.md) saves the file and
`editor.retarget_write_bvh` writes the path.

- The setup decides which joints pair. `bone_map` may be empty beside it; when it is not, it must pair the same joints,
  and the cook refuses a difference.
- The bytes of the target and of the setup are cook inputs, so editing either recooks the clip, also in the editor's
  live cook.
- The cook refuses a setup that is missing, outside the project or malformed, or that names a joint the BVH or the
  target skin does not have (`bvh_retarget`, naming the setup). The clip cooked before stays until the import cooks again.

The same `.meta` v4 schema contains the per-clip `lossless_clip_names` list. Upgrading a v3
sidecar removes that ignored list to preserve its previous cook behavior; a v4 sidecar retains it
(ADR-13956, ADR-14068).

## Agent method: `editor.bvh_inspect`

Read-only. Give exactly one of `path`, `text` or `sample: "fixture"`, and optionally `settings` (the RON text). `path` is
relative to the project, or absolute under the project or the temp dir ([Request paths](safety.md#request-paths),
ADR-7388); any other path is `path_outside_project`.

```json
{"method": "editor.bvh_inspect", "params": {"path": "assets/hero_walk.bvh", "settings": "(unit: Centimeters)"}}
```

Reply: `{ clip, joints, roots, joint_names, duration_seconds, sample_rate, tracks, keys_before, keys_after,
root_motion, meters_per_unit, retarget, retarget_setup, retarget_bake }` (`retarget` is the target path and
`retarget_setup` the setup path the settings name, or null; `retarget_bake` is described below). Try it without a file:

```json
{"method": "editor.bvh_inspect", "params": {"sample": "fixture", "settings": "(unit: Centimeters, root_motion: XZ)"}}
```

### Trying a solver on the import (offline)

With a `retarget` in the settings, `solver`, `foot_plant` and `compare` bake the clip onto the target in memory and
report on the result. Nothing is written.

- `solver`: `Transfer` (the default: bone directions, joint by joint) or `WholeBody` (hips and joints solved together
  so that hands and feet reach their scaled places).
- `foot_plant`: hold each foot where it lands. Contacts come from the clip's foot marks, or from the foot's height and
  speed when it has none, which is the case for a BVH.
- Each one replaces what the setup file says. `compare: true` alone keeps the setup's choice.

```json
{"method": "editor.bvh_inspect",
 "params": {"path": "assets/hero_walk.bvh", "solver": "WholeBody", "foot_plant": true,
            "settings": "(unit: Centimeters, retarget: Some((target: \"assets/characters/guard.glb\")))"}}
→ { ..., "retarget_bake": { "solver": "WholeBody", "foot_plant": true, "tracks": 24, "duration_seconds": 2.4,
      "comparison": { "transfer":   { "foot_slide": ..., "joint_limit_hits": ..., "hand_reach_error_max": ...,
                                      "hand_reach_error_mean": ..., "planted_frames": ... },
                      "whole_body": { ... } } } }
```

`comparison` has the same numbers for both solvers on this clip; the fields are explained in
[Compare the solvers](retarget-crowds.md#compare-the-solvers). `retarget_bake` is null when none of the three options
is given.

To keep the choice, put it in the setup the import names: `editor.retarget_map_set` sets `solver` and `foot_plant`, and
`editor.retarget_save` writes them ([Solver and planted feet](retargeting.md#solver-and-planted-feet)). The next cook
bakes `retarget/<name>` with them.

### Playing captured motion live

Poses that arrive while the game runs go through a live session instead of an import. Both rigs are entities with a
`SkinnedMesh`; the poses are local rotations in the source rig's joint order.

```json
{"method": "anim.retarget_live_start",
 "params": {"source": 4294967310, "target": 4294967311, "solver": "WholeBody", "foot_plant": true}}
→ { "session": 1, "source_joints": ["Hips", ...], "target_joints": ["pelvis", ...], "mapped_joints": 20,
    "solver": "WholeBody", "foot_plant": true, "latency_frames": 1 }
```

Then one `anim.retarget_live_push` per captured frame and `anim.retarget_live_stop` at the end. All three are described
in [Retarget live poses](retarget-crowds.md#retarget-live-poses).

### Error codes

`data.bvh_error` holds one of these (lowercase; the cook reports the same text and code):

| Code | Cause |
| --- | --- |
| `bvh_bad_params` | Wrong combination of `path`/`text`/`sample`, `settings` is not a string, or inline `text` is over 16 MiB; `solver` is not `Transfer` or `WholeBody`, `foot_plant` or `compare` is not a boolean, or one of them is given without a `retarget` in `settings`. |
| `bvh_io` | The file cannot be read. |
| `bvh_too_large` | The file is over `max_file_bytes`. |
| `bvh_syntax` | A malformed statement in `HIERARCHY` (the message carries the line number): bad `OFFSET`, unexpected token, unbalanced braces, missing `MOTION`, a non-finite number. |
| `bvh_channels` | A bad `CHANNELS` line: wrong count, unknown or repeated channel, more than three rotations. |
| `bvh_duplicate_joint` | Two joints share a name. |
| `bvh_motion` | `Frames:`/`Frame Time:` missing or invalid, or a frame line with the wrong number of values, or the wrong number of frame lines. |
| `bvh_limit` | Joints, frames, channels or nesting past `limits`. |
| `bvh_bad_settings` | The settings RON does not parse or a number is out of range. |
| `bvh_retarget` | The retarget target cannot be read, has no such skin, or no roles pair; or the setup cannot be read, does not fit, or disagrees with `bone_map` (the cook, and `editor.bvh_inspect` with `solver`, `foot_plant` or `compare`). |

## Fuzzing

`import.bvh` is in `fuzz.targets` in the editor (parse, convert, reduce keys, retarget onto itself).
