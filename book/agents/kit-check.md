# Kit check: import a drop folder without touching the project

`kit.check` answers one question about a folder of delivered assets: what happens when this project
imports them? Every file goes through the normal cook in a scratch project under the system temp
directory. The report has one row per file with its kind, the import result, the messages, the
cooked size and the project budgets the file breaks. The project and the drop folder are only read,
and the scratch project is removed when the check ends. The editor advertises the `kit_check`
capability.

## `kit.check`

Permission: `read`. Tool name: `kit_check`.

| Parameter | Meaning |
|---|---|
| `folder` | The drop folder. Required. Project-relative, or absolute under the project, the temp directory or a configured output root. |
| `dry_run` | `true` lists the files with their kinds and source sizes at once. Nothing is copied or imported, and `result` is `null` in every row. Default `false`. |

```json
{"jsonrpc":"2.0","id":1,"method":"kit.check","params":{"folder":"drop/props","dry_run":true}}
```

Without `dry_run` the call answers a job:

```json,ignore
{"ok":true,"dry_run":false,"folder":"drop/props","job":"kit_check:1","files":3}
```

Poll it with `agent.job_status {id}`. When `state` is `done`, `result` is the report. A job that is
`done` means the check ran, not that the kit is good: read `result.ok`. `agent.job_cancel {id}`
stops the check between files, and the job ends as `cancelled`. One check runs at a time.

## The report

```json,ignore
{
  "format_version": 1,
  "ok": false,
  "clean": false,
  "dry_run": false,
  "folder": "/work/game/drop/props",
  "platform": "linux",
  "limits": {"triangles": 200000, "texture_size": 4096, "texture_power_of_two": false, "bones": 256},
  "totals": {"files": 3, "ok": 1, "warnings": 1, "errors": 1, "cooked_bytes": 91234},
  "assets": [
    {"path": "broken.glb", "kind": "mesh", "result": "error", "errors": ["..."], "warnings": [],
     "source_bytes": 24, "cooked_bytes": 0, "limits": []},
    {"path": "crate.png", "kind": "texture", "result": "ok", "errors": [], "warnings": [],
     "source_bytes": 5120, "cooked_bytes": 2900, "texture_size": [512, 512], "limits": []},
    {"path": "statue.glb", "kind": "mesh", "result": "warning", "errors": [], "warnings": [],
     "source_bytes": 9400000, "cooked_bytes": 88334, "triangles": 310000,
     "limits": [{"limit": "triangles", "value": 310000, "max": 200000}]}
  ],
  "errors": [],
  "warnings": []
}
```

| Field | Meaning |
|---|---|
| `ok` | No file failed to import. |
| `clean` | `ok`, and no warning and no broken budget. |
| `kind` | From the file name: `mesh`, `animation`, `texture`, `material`, `audio`, `video`, `font`, `map`, `buffer`, `data` or `other`. |
| `result` | `ok`, `warning` (imported with a warning or over a budget, or a file the engine does not import) or `error` (did not import). |
| `cooked_bytes` | Every cooked file made from this source, sub-assets included. The total counts a shared output once. |
| `triangles`, `texture_size`, `bones` | The largest mesh, texture and skin or skeleton of the file, measured on the cooked output. Absent when the file has none. |
| `limits` | The broken budgets: `triangles`, `texture_size`, `texture_power_of_two`, `bones`, each with `value` and `max`. |
| `imported_by` | For a glTF buffer or image: the kit's glTF files that read it. |
| `note` | Why a file that is fine has no cooked output of its own. |
| top-level `errors`, `warnings` | Messages that name no single file. |

## Budgets

The budgets are the `limits` of the project's `config/validation.ron`
([asset validators](asset-validators.md)): `mesh_triangle_budget` (200000),
`max_texture_dimension` (4096), `texture_power_of_two` (false) and `mesh_bone_budget` (256). A
project without the file gets those defaults. Texture size is the cooked size, so an import rule
that shrinks a texture counts.

## What the check does and does not see

- The project's import rules, import presets, LOD classes, audio settings, `[cook]` table and
  `[content.diet]` table apply. The shared cook cache and the overlay roots do not.
- The kit stands in for `assets/`. An import-rule glob matches the path inside the drop folder, and
  an asset the kit names but does not hold is missing, even when the project has it.
- `.meta` sidecars in the kit are used and get no row.
- A file no importer takes is a `warning`. If it is RON or JSON that does not parse, it is an `error`. One
  over 64 MiB is not parsed and gets a `warning` that says so.
- A symbolic link is not followed and is a `warning`.
- A folder with more than 20,000 files is refused before anything is copied.

## Errors

| Reason | Cause |
|---|---|
| `kit_check_params` | A missing, empty, mistyped or unknown parameter. |
| `kit_check_busy` | Another check is still running. |
| `kit_folder_missing` | The folder does not exist. |
| `kit_not_a_folder` | The path names a file. |
| `kit_folder_empty` | The folder holds no asset files. |
| `kit_too_many_files` | More than 20,000 files. |
| `kit_limits_invalid` | `config/validation.ron` does not read. |
| `kit_settings_invalid` | `Regia.toml` or an import settings file does not read. |
| `kit_io` | A file could not be read, copied or written. |
| `kit_cook_failed` | The import run itself stopped. |
| `path_outside_project` | The folder is outside the allowed roots. |

Folder and budget errors answer the call itself, before a job starts. The others can also end the
job as `failed`.

## Command line

```sh
regia assets kit-check drop/props --project . --json
regia assets kit-check drop/props --dry-run
```

`--json` prints the same report. Exit status: 0 when every file imports, 1 when one does not (with
`--strict` also on a warning or a broken budget), 2 when the folder or the project configuration
cannot be used. With `--json` the last case also prints `{"ok":false,"error":{"code":...,"message":...}}`.
`--platform` picks the platform to cook for; the agent method uses the host's.
