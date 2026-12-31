# Audio patch panel

The editor opens a `.audiopatch.ron` file in the **DSP Graph** dock (ADR-10464, ADR-15103). Opening
shows the layers, the parameter bindings and the version stored in the file. Editor only. Opening
changes no format and it does not write the file.

The asset-open dispatcher kind is `audio_patch`. `editor.open_asset` on that suffix answers
`panel` `"DSP Graph"` and queues the DSP Graph dock. `editor.audio_patch_open` fills the same
edit-world resource. `editor.audio_patch_state` reads it. `editor.audio_patch_edit` writes the
open file.

## What an open shows

`editor.audio_patch_open` takes one parameter, `path`: a project-relative path ending in
`.audiopatch.ron` (`assets/…`, or a path the dispatcher prefixes with `assets/`). The answer is:

```json
{ "open": true, "path": "assets/audio/rover.audiopatch.ron", "read_only": true, "wrote": false,
  "migrated": false, "version": 2, "engine_version": 2, "name": "rover", "bus": "Sfx",
  "parameters": [ { "name": "speed", "min": 0.0, "max": 1.0,
                    "binding": { "component": "Rover", "field": "speed", "scale": 1.0, "offset": 0.0 } } ],
  "layers": [ { "name": "motor", "kind": "loop", "problem": null, "sound": "audio/motor.ogg",
                "keys": [], "one_shot": null, "granular": null } ],
  "bindings": [ { "parameter": "speed", "component": "Rover", "field": "speed", "scale": 1.0, "offset": 0.0 } ],
  "body_error": null }
```

`version` is the file's `version` field. `engine_version` is the patch version this engine reads. The
two can differ. The inspector does not call the loader that migrates an older file or rejects a newer
one, so a version 1 file stays version 1 and a newer file stays at the version it names. `migrated` is
always false and `wrote` is always false. When the version was read and the body does not match the
struct, `body_error` carries the RON error and `version` is still the peeked version.

`kind` on a layer is `loop`, `keys`, `one_shot` or `granular`, or null when the layer names none of
those sources or more than one. `problem` is the diagnosis in that case.

`editor.audio_patch_state` takes no parameters and answers the same object. With nothing open it
answers `{ "open": false }`. After a failed open it answers `{ "open": false, "error": { "code", "message" } }`
and does not keep the previous file. Its MCP tool is `editor_audio_patch_state`. The tool
`audio_patch_state` is `audio.patch_state` (spawned patches); sharing that name drops this method
from MCP (ADR-5628).

## Editing the open file

`editor.audio_patch_edit` takes two optional parameters.

- `upgrade` (boolean). When true, an older stored version is written through the current serializer
  before the ops run. When omitted, it is false.
- `ops` (array, at most 32). Each entry is `set_parameter` (`index`, and at least one of `min`,
  `max`, `smoothing_secs`) or `set_layer` (`index`, and at least one of `volume_db`, `name`).

A successful answer is `{ "wrote": true, "version": <n>, "undo_depth": <n> }`. The write is one
entry on the editor's global undo stack. Consecutive edits of the same parameter or the same layer
coalesce. An `upgrade` with an empty `ops` list is its own entry. `editor.audio_patch_open` and
`editor.audio_patch_state` still answer `read_only: true`, `wrote: false` and `migrated: false`.

Pan, zoom and selection on the canvas are view state. They are not written into the file and they
are not undo entries. `editor.dsp_edit` does not write the patch file.

When the open patch stores an older version and the body can be edited, the DSP Graph dock shows
Upgrade patch. Activating that control calls `editor.audio_patch_edit` with `upgrade` true and no
ops. That write is its own global undo entry. A file already at the current serializer, and a body
this build cannot edit, do not show the control.

## What it does not do

Opening never writes `.audiopatch.ron`. An older file stays at its stored version until
`editor.audio_patch_edit` is called with `upgrade` true. Changing a value on a patch that is already
playing is `editor.set_property` on the entity that carries `AudioPatchSource` (the playing-entity
id, not this file).

## Errors

Agent `data.code` is `F0002`, or `F0003` when the code ends in `_not_found`. The stable code is
`data.reason`:

| `data.reason` | When |
| --- | --- |
| `audio_patch_no_project` | No project is open. |
| `audio_patch_bad_path` | `path` is missing, empty, absolute, or not a `.audiopatch.ron` path. A path that escapes the project is the shared path refusal (`F0002`) instead. |
| `audio_patch_not_found` | The file is not there. |
| `audio_patch_unreadable` | The file could not be read, or it is not UTF-8. |
| `audio_patch_parse` | The text has no `version` field (or the top level is not a RON map). |
| `audio_patch_too_large` | The file is larger than 8 MiB. The inspector does not read it. |
| `audio_patch_not_open` | `editor.audio_patch_edit` ran with no patch open. |
| `audio_patch_not_editable` | The open body has no source, a `body_error`, a future version, or a migration failure. |
| `audio_patch_needs_upgrade` | The stored version is older and `upgrade` is not true. The file is untouched and no undo entry is pushed. |
| `audio_patch_unchanged` | The migrated definition equals the open source. No write and no undo entry. |
| `audio_patch_bad_op` | `upgrade` is not a boolean, `ops` is not an array, an op is unknown or missing a field, more than 32 ops were sent, or a present field has the wrong JSON type. |
| `audio_patch_bad_index` | `index` is not an integer in range, including a negative index. |
| `audio_patch_bad_value` | A number is not a finite f32, or a layer name is empty. |
| `audio_patch_io_failed` | The file could not be written, or it changed on disk since it was opened or saved. No undo entry is pushed. After a change on disk the DSP Graph panel asks which copy to keep. |

A body that has a version and does not deserialize is not `audio_patch_parse`: the open succeeds and
`body_error` is set. Shape errors (`audio_patch_bad_op`) are reported before the open check.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.audio_patch_open {"path": "<path>"}
editor.audio_patch_state
editor.audio_patch_edit {"upgrade": true, "ops": [{"op": "set_parameter", "index": 0, "max": 2.0}]}
```
