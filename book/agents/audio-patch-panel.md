# Audio patch panel

The editor's read-only **Audio Patch** inspector (ADR-10464, plan KI-ED-042). It opens a `.audiopatch.ron`
file and shows the layers, the parameter bindings and the version stored in the file. Editor only.
It changes no format and it does not write the file.

The asset-open dispatcher kind is `audio_patch`. The row has no dock tab (`panel` is null), the same
shape as a data asset: `editor.audio_patch_open` fills an edit-world resource, and `audio_patch_panel`
draws it when a shell calls that function. This change does not add a `Panel` variant.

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

## What it does not do

The inspector never writes `.audiopatch.ron`. Changing a value on a patch that is already playing is
`editor.set_property` on the entity that carries `AudioPatchSource` (the playing-entity id, not this
file). Saving an edited document back to disk is out of scope.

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

A body that has a version and does not deserialize is not `audio_patch_parse`: the open succeeds and
`body_error` is set.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.audio_patch_open {"path": "<path>"}
editor.audio_patch_state
```
