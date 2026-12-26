# Sequence path-track authoring (Phase B)

Author motion-synthesis paths directly inside the editor's Sequence Timeline over the runtime
`regia_animation::motion_synthesis` service (ADR-15747, completing phase B of ADR-10991 /
[Motion synthesis](motion-synthesis.md)).

A path track is a `.seq.ron` Vec3 track on the property `anim.synth_path` (no `.seq.ron` format
change). In the Sequence Timeline it renders as a dedicated **path lane** with a span ribbon,
speed-profile sparkline (highlighting segments that exceed the loaded database's top speed plus
`speed_margin`), and verb-cue markers, plus a collapsible **Path synthesis** section for editing
speed profiles, the project-editable typed verb table, saved `.synth.ron` constraint assets, and
running deterministic preview or cooked-clip synthesis.

Every authoring edit validates on a clone before mutating live state and records a single undo
entry (`editor.undo` / `editor.redo`), restoring both path-lane configuration and sequence track
changes together.

## Runtime types (`regia_animation::motion_synthesis`)

- **`SpeedProfile` and `SpeedPoint { progress, speed }`**: piecewise-linear target speed (m/s)
  over normalized ground arc length (`0.0..=1.0`). `SpeedProfile::retime_path` integrates
  `dt = ds / mean_speed` deterministically in `f64`, splitting long segments at interior profile
  knots so resulting segment speeds match the profile directly and infeasible speeds are refused by
  `synthesize` with `synth_infeasible`. An empty profile preserves existing timestamps.
- **`VerbTable`, `VerbEntry { verb, tag, default_speed }`, and `VerbCue { time, verb }`**:
  project-editable typed verb table (version `1`) mapping lowercase ASCII verb names to
  motion-database tags and optional default speeds. Defaults ship `walk`, `run`, `crouch`, and
  `turn`. `VerbTable::to_ron` / `VerbTable::from_ron` round-trip standalone `.ron` verb tables.
- **`SynthConstraintAsset` (`.synth.ron`, version `1`)**: versioned RON asset capturing `name`,
  `database`, optional `sequence` / `track`, embedded `path` waypoints, `speed_profile`,
  `verb_table`, timed `verbs`, explicit `poses`, `seed`, and `settings`.
  `SynthConstraintAsset::compile_request` validates the asset, retimes the path (or a live
  sequencer override path) through `speed_profile`, resolves every `VerbCue` through `verb_table`
  into `KeyPoseTarget::Tag`, and returns a `SynthRequest`. `synthesize_with_constraints` compiles
  and runs `synthesize` deterministically.

## Agent workflow

Path-track authoring extends the established `editor.seq_track_edit` and `editor.seq_timeline_state`
methods (no duplicate interface).

### 1. Add a path track

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "add",
  "kind": "path",
  "name": "hero_path",
  "binding": "hero",
  "time": 0.5,
  "end": 4.5,
  "value": [0.0, 0.0, 6.0]
}}
```

Inspect active path lanes on the timeline:

```json
{"method": "editor.seq_timeline_state", "params": {}}
```

`rows[i].path_lane` is `true` for `anim.synth_path` tracks, and `path_lanes` summarizes every path
lane's speed profile, verb table, verb cues, constraint asset path, and last synthesis report.

### 2. Configure database, speed profile, verb table, and verb cues

Every path operation calls `editor.seq_track_edit` with `"op": "path"` and `"action"`:

| `action` | Parameters | Undo | Behavior |
|---|---|---|---|
| `state` | `track?` | No | Return full path-lane state, compiled point count, segment speeds, and last report. |
| `set_config` | `track?`, `asset?` (database), `name?` (clip), `payload?` (output `.cooked`), `value?` (`{ seed?, constraint_path?, verb_table_path?, settings? }`) | Yes | Update synthesis configuration after validation. |
| `set_speed_profile` | `track?`, `value` (`[{ progress, speed }]`) | Yes | Replace speed profile knots (`[]` clears). |
| `add_speed_point` | `track?`, `value` (`{ progress, speed }`) | Yes | Insert or replace one speed knot in sorted order. |
| `remove_speed_point` | `track?`, `key` (index) | Yes | Remove speed knot at `key`. |
| `set_verb_table` | `track?`, `value` (`[{ verb, tag, default_speed? }]` or `{ version?, entries }`) | Yes | Replace typed verb table (refuses if cues become unknown). |
| `set_verb` | `track?`, `name` (verb), `payload` (tag), `value?` (default speed) | Yes | Upsert one typed verb entry. |
| `remove_verb` | `track?`, `name` (verb) | Yes | Remove verb entry (refuses if unknown or referenced by a cue). |
| `reset_verbs` | `track?` | Yes | Reset verb table to `walk`, `run`, `crouch`, `turn`. |
| `add_verb_cue` | `track?`, `name` (verb), `time?` (clip-relative seconds; default playhead) | Yes | Add a timed verb cue (validated against active verb table). |
| `remove_verb_cue` | `track?`, `key` (index) | Yes | Remove verb cue at `key`. |
| `set_poses` | `track?`, `value` (`[{ t, clip, frame } \| { t, tag }]`) | Yes | Replace explicit key poses. |
| `save_constraint` | `track?`, `asset?` (`.synth.ron`) | No | Atomically save validated `.synth.ron` including live sampled path waypoints. |
| `load_constraint` | `track?`, `asset` (`.synth.ron`), `on?` (apply path keys, default `true`) | Yes | Validate and load `.synth.ron`; optionally updates track keys in the same undo entry. |
| `save_verb_table` | `track?`, `asset?` (`.ron`) | No | Atomically save standalone typed verb table. |
| `load_verb_table` | `track?`, `asset` (`.ron`) | Yes | Validate and load standalone typed verb table. |
| `preview` | `track?` | No | Compile constraints over live path track and run runtime synthesis without writing files. |
| `synthesize` | `track?`, `payload?` (`.cooked`), `on?` (place clip section, default `false`) | If `on` | Run synthesis, write `.cooked` atomically via `write_new_temp`, and optionally place a clip section at `path_offset`. |

Example configuring speed profile, verb, cue, save, and synthesis:

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "set_config",
  "track": "hero_path",
  "asset": "anim/hero.motiondb.ron",
  "name": "hero_intro",
  "value": { "seed": 7 }
}}
```

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "set_speed_profile",
  "track": "hero_path",
  "value": [{ "progress": 0.0, "speed": 1.5 }, { "progress": 1.0, "speed": 1.5 }]
}}
```

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "set_verb",
  "track": "hero_path",
  "name": "stealth",
  "payload": "crouch",
  "value": 1.0
}}
```

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "add_verb_cue",
  "track": "hero_path",
  "time": 2.0,
  "name": "stealth"
}}
```

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "save_constraint",
  "track": "hero_path",
  "asset": "anim/synth/hero_intro.synth.ron"
}}
```

```json
{"method": "editor.seq_track_edit", "params": {
  "op": "path",
  "action": "synthesize",
  "track": "hero_path",
  "payload": "anim/synth/hero_intro.cooked",
  "on": true
}}
```

## UI and agent parity

All Path synthesis controls in `seq_timeline` are registered in `editor.actions { "panel": "seq_timeline" }`
(`seq.path_add_track`, `seq.path_speed_add`, `seq.path_speed_remove`, `seq.path_speed_clear`,
`seq.path_verb_set`, `seq.path_verb_remove`, `seq.path_verb_reset`, `seq.path_cue_add`,
`seq.path_cue_remove`, `seq.path_save_constraint`, `seq.path_load_constraint`, `seq.path_preview`,
`seq.path_synthesize`), all mapped to `editor.seq_track_edit`.

## Error codes

All refusals leave the sequence, path-lane config, files on disk, and `UndoStack` unchanged:

- `seq_path_not_path_track`: target track is not a Vec3 track on `anim.synth_path` or `transform.position`.
- `seq_path_bad_action`: unknown `action` for `op: "path"`.
- `seq_path_bad_path`: path is not project-relative, contains `..`, or lacks the required extension (`.synth.ron`, `.ron`, `.cooked`).
- `seq_path_no_database`: no motion database asset path is configured on the path lane.
- `seq_track_locked`: attempting to overwrite a locked path track's waypoints during `load_constraint`.
- `synth_constraint_version`: `.synth.ron` or `.ron` verb table declares an unsupported format version.
- `synth_constraint_parse`: malformed RON syntax or unknown field.
- `synth_constraint_invalid`: invalid clip name, pose/cue count, or out-of-range time.
- `synth_constraint_io`: file read/write failure or file exceeds the 16 MiB cap.
- `synth_bad_speed_profile`: non-finite, out-of-range, non-monotonic speed knots, or retimed path exceeds synthesis bounds.
- `synth_bad_verb_table`: invalid verb/tag identifier, duplicate verb, out-of-range speed hint, or attempting to remove a verb used by an active cue.
- `synth_unknown_verb`: cue references a verb absent from the active verb table.
- Runtime synthesis codes from [Motion synthesis](motion-synthesis.md) (`synth_path_track`, `synth_infeasible`, `synth_unknown_tag`, `synth_unknown_clip`, `synth_bad_frame`, `synth_bad_request`, `synth_bad_path`, `unknown_database`, `database_not_playable`, `synth_write_failed`).
