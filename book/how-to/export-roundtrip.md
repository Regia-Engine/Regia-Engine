# Export round-trip check

<!-- index: Export round-trip -->
<!-- index: glTF validator -->
<!-- index: export-roundtrip -->

`cargo xtask export-roundtrip` writes one sample triangle three ways, reads each file back with the engine's importers, and, when the programs are installed, runs them as separate processes. It is a nightly check. It is not part of the merge gate.

The sample is the triangle `(0, 0, 0)`, `(1, 0, 0)`, `(0, 1, 0)`.

| Format | File | Re-import | External programs |
|---|---|---|---|
| `gltf` | `tri.glb` | glTF importer, axes kept | `gltf-validator` or `gltf_validator`, then `f3d` |
| `obj` | `tri.obj` | OBJ importer, axes kept | `f3d` |
| `usd` | `tri.usda` | USD importer, when this build includes it | `usdchecker`, then `f3d` |

USD is `skip` with code `usd_not_present` when the asset pipeline was built without the USD importer. The other two formats always run.

## What a pass means

Re-import must contain at least one triangle whose positions span that sample, or the same triangle after the importer's turn about Y (`(x, y, z)` becomes `(-x, y, -z)`). A mismatch is `reimport_mismatch`.

`f3d` is asked to write a PNG (`--output`, `--resolution 32,32`). The check compares that PNG with a CPU picture of the same triangle that the command writes as `reference.png`. Both pictures must show a subject against the corner color. A blank picture, or a picture that was not written, is `render_mismatch`. The pixels are not required to match: the two renderers do not share a camera.

`gltf-validator` and `usdchecker` are passed the exported file. Exit 0 is a pass. Any other exit is `tool_failed`.

A program that is not on `PATH` and not in `--tools-dir` is `skip`, code `tool_missing`, note `tool missing`. That does not fail the format. The format fails only when the export, the re-import, or a program that did run fails.

## Command

```sh
cargo xtask export-roundtrip --out target/export-roundtrip/report.json
```

| Flag | Meaning |
|---|---|
| `--out FILE` | Write the JSON report. Without it, the JSON is printed. |
| `--work DIR` | Keep the exported files in this directory. The default is a temporary directory, removed at the end. |
| `--tools-dir DIR` | Look here before `PATH` for `gltf-validator`, `gltf_validator`, `f3d` and `usdchecker`. |
| `--no-path` | Do not search `PATH`. |
| `--keep` | Leave the temporary work directory in place. |

The command exits 0 when no format is `fail`. A `skip` is not a failure. The nightly job is `export-roundtrip` in `docs/ci/nightly-jobs.toml` (`daily 04:40`, manual, not blocking).

## JSON report

`version` is `1`. `formats` is `gltf`, then `obj`, then `usd`. Each row has `format`, `status` (`pass`, `skip` or `fail`), `code`, `note` and `tools`. Each tool row has `tool`, `status`, `code` and `note`.

## Error codes

Codes are lowercase ASCII, digits and `_`.

| Code | Where | Meaning |
|---|---|---|
| `ok` | format or tool | The check matched. |
| `tool_missing` | tool | The program is not installed. Note is `tool missing`. Status is `skip`. |
| `tool_failed` | tool | The program exited non-zero, or it could not be started. |
| `tool_timeout` | tool | The program did not exit within 20 seconds. |
| `render_mismatch` | tool | `f3d` exited 0 and the picture is missing or blank. |
| `reimport_mismatch` | format | The file did not read back as the sample triangle. |
| `export_failed` | format | The sample file could not be written. |
| `usd_not_present` | format | This build has no USD importer. Status is `skip`. |

Nothing here is a `regia` agent method. The codes are the report's, documented on this page.
