# Baking from the editor

The editor's **Bake** panel holds the open level's GI boxes, their quality and the state of the running bake. Four agent methods
drive the same state, so what an agent sets is what the panel shows. A bake writes a `.bake.ron` description and
runs `regia bake-gi` on it ([Baking GI from meshes](baked-gi-bake.md)); the result is a `.fgiv` volume
([Baked GI volumes](baked-gi.md)) that the level can name ([Baked GI from the level](baked-gi-maps.md)). The user
side is [The Bake panel](../user-guide/bake-panel.md). Design: ADR-1098.

## `editor.bake_get`

Read-only. Returns the state:

- `volumes`: the level's boxes in description order, each `center`, `size`, `spacing`, `min`, `max`, `counts` (probes
  per axis), `probes`, `valid`, `error` (an error code or null). Each box is one detail brick of the bake.
- `selected`: the index of the box the panel's fields edit, from 0; `volume` is that box.
- `probes`: the probes of all boxes together.
- `saved`: whether the level's description (`desc`) holds exactly these boxes.
- `volumes_error`: why the description's boxes cannot be used, or null.
- `quality`: `draft`, `normal`, `high`, or null when the counts differ from every preset.
- `settings`: `rays_per_probe`, `samples`, `max_bounces`, `seed`, `filter`.
- `sun`: the sun used when the level has no directional light.
- `show_gizmo`, `assign`, `running`.
- `job`: while a bake runs, `phase`, `dry_run`, `stage`, `done`, `total` (the last progress line), else null.
- `last`: the last finished bake: `phase` (`succeeded`, `failed`, `cancelled`), `dry_run`, `volume` (the file, for
  a real success), `code` and `message` (a failure), `summary` (the JSON `regia bake-gi` printed), `assigned`.
- `desc` and `out`: the files a bake would write (null without an open project).

## `editor.bake_set`

Changes the boxes and options. All parameters are optional. A `filter`, `show_gizmo`, `assign`, `save`,
`fit_selection` or `fit_level` that is not a JSON boolean is skipped, not an error (the two fits run only when they are
exactly `true`). Number fields are checked as they are read. Every field is read into a copy first: the
boxes and the trace settings are validated and `out` is checked before anything is stored, so a call that
returns an error (a bad number, a spacing that fails validation, a rejected `out`, a refused `save`) changes nothing,
`sun_toward` and `sun_illuminance` included.

| Param | Meaning |
|---|---|
| `volumes` | Replaces the level's boxes: at least one of `{ center, size, spacing? }` or `{ min, max, spacing? }`, metres; the spacing defaults to 2. |
| `select` | The index of the box the next four parameters change, from 0 (default: the selected box; box 0 of a new `volumes` list). |
| `center`, `size` | The selected box, `[x, y, z]` in metres. |
| `spacing` | The selected box's probe spacing, 0.05 to 64 m; with `fit_level`, the spacing asked for every box. |
| `fit_selection`, `margin` | Fit the selected box around the selected entities' positions plus `margin` (default 2 m) first. `center`, `size` and `spacing` in the same call then override it. |
| `fit_level`, `margin` | Replaces the list with one box around each group of the level's static meshes, each grown by `margin` (default 2 m; touching ones merge), and selects the first. The placement of `layout.auto_bricks` in `regia bake-gi`. `spacing` (default: the selected box's) coarsens until the boxes hold at most 262,144 probes; read the one used from `volumes`. Refused together with `volumes`, `select`, `fit_selection`, `center` or `size`. |
| `quality` | `draft`, `normal` or `high`. |
| `rays_per_probe`, `samples`, `max_bounces`, `seed`, `filter` | The trace settings (limits 1..4096, 1..1024, 1..32). |
| `sun_toward`, `sun_illuminance` | The sun for a level without a directional light. |
| `save` | Also write the boxes to the level's description, without baking. |
| `show_gizmo` | Draw the boxes in the viewport. |
| `assign` | Name the volume in the level when a bake succeeds. |
| `out` | Volume file, project-relative or absolute; null restores `assets/maps/<level>.fgiv`. |

Returns the state of `editor.bake_get`. It is refused with `bake_busy` while a bake runs.

## `editor.bake_start`

Writes `<project>/bake/<level>.editor.bake.ron` and starts `regia bake-gi`. Params: `dry_run` (validate and lay
out the probes; no GPU, no file), `wait` (block until the bake ends; use it for dry runs and small bakes, not for a
long bake), `assign`. Without `wait` it returns at once with `running: true`; poll `editor.bake_get` until
`running` is false and read `last`. The description holds the level's first `DirectionalLight` as the sun (else the
panel's sun), every `GiMobility::Static` entity with a glTF `MeshSource` as an occluder, and one detail brick for
each box, in list order. `regia bake-gi <desc>` on the same file bakes the same bricks.

## Where the boxes are kept

The boxes are the `layout.bricks` of `<project>/bake/<level>.editor.bake.ron`, with their exact corners and spacing.
The panel reads them when the level opens and again when the file changes on disk, unless the list has unsaved changes.
`editor.bake_set { save: true }`, `editor.bake_start` and the panel's **Save boxes** write the file. A saved box comes
back with the corners it was given: `min` and `max` are stored, and `center` and `size` are derived from them. Only the
boxes are read back; the trace settings, the seed and hand-written parts of the file (`auto_bricks`, interiors, terrain
layers) are not, and the next save writes the panel's own description. Keep a hand-written description under
another name. A file that does not parse, holds no brick or holds one the panel would refuse sets `volumes_error`, and
every write is refused with `bake_volumes_unreadable` until it is repaired, renamed or deleted.

## `editor.bake_cancel`

Kills the running bake. No volume is written. Returns the state; `last.phase` is `cancelled`.

## Errors

Every refusal is an invalid-params error with the code in `data.bake_error`.

| Code | Meaning |
|---|---|
| `bake_volume_invalid` | An empty `volumes`, a `select` past the list, a non-finite or out-of-range centre, size, spacing or `margin` (the message names the box, `volume 1`, from 0), or more than 4,194,304 probes in all boxes together. |
| `bake_volumes_unreadable` | The level's description cannot be read or its boxes are refused; the file is kept as it is. |
| `bake_level_empty` | `fit_level` in a level without a static mesh file. |
| `bake_level_not_loaded` | `fit_level` while a static mesh is not loaded (the message names it): its size is not known. The list is kept; try again when it has loaded. |
| `bake_settings_invalid` | A zero or too large ray, sample or bounce count. |
| `bake_busy` | A bake runs; cancel it first. |
| `bake_not_running` | `editor.bake_cancel` with nothing running. |
| `bake_no_project` | No project is open. |
| `bake_write_failed` | The description or the output folder cannot be written. |
| `bake_spawn_failed` | The `regia` executable cannot be started. Build it next to the editor (`cargo build -p regia_cli`). |
| `bake_selection_empty` | `fit_selection` with nothing selected. |

A bake that starts and fails reports in `last`: `code` is the command's own code (`bake_desc_invalid`,
`bake_layout`, `bake_mesh_load`, ... in [Baking GI from meshes](baked-gi-bake.md)), or `bake_failed` when it printed
none (the `message` then holds the last lines of its stderr, for example "no GPU adapter for the bake").

## Verify with the agent

```json
{ "method": "editor.bake_set", "params": { "fit_selection": true, "spacing": 1.0, "quality": "draft" } }
{ "method": "editor.bake_start", "params": { "dry_run": true, "wait": true } }
{ "method": "editor.capture_viewport" }
{ "method": "editor.bake_start", "params": { "assign": true } }
{ "method": "editor.bake_get" }
```

Two boxes with their own spacing, saved without baking:

```json
{ "method": "editor.bake_set", "params": { "save": true, "volumes": [
  { "min": [-32, 0, -32], "max": [32, 12, 32], "spacing": 4 },
  { "center": [6, 1.5, 2], "size": [8, 3, 6], "spacing": 0.5 } ] } }
```

Boxes over the whole level, then a dry run of them:

```json
{ "method": "editor.bake_set", "params": { "fit_level": true, "spacing": 2.0, "save": true } }
{ "method": "editor.bake_start", "params": { "dry_run": true, "wait": true } }
```

`fit_level` measures each model as a whole, `layout.auto_bricks` each of its parts: they agree for models of one part and
for models that are not rotated, and otherwise the box here can be a little larger.

The dry run proves the description loads and shows the layout in `last.summary.plan`. The capture shows the green
boxes, with the probe lattice on the selected one's floor. After the real bake succeeds, `level.get_baked_gi` reports the named volume.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.bake_cancel
```
