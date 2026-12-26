# Gaussian splats

Import a plain 3DGS `.ply`, a `.gltf` or `.glb` with `KHR_gaussian_splatting`, or an `.spz` file through
the asset cooker, then load its typed `.fckd` file with `splat.load {"path":"relative/path.fckd"}`. All
sources cook to the same asset. A raw `.gsplat` payload is also accepted. Paths must
stay inside the project. PLY import supports ASCII and binary files in either endian order,
log scales, logit opacity, WXYZ rotations, and complete SH bands through degree three. Compressed
PLY variants are not supported. Source coordinates are preserved; import scale must be one and
up-axis must be Y.

glTF import reads splat primitives (`mode` points, kernel `ellipse`) with degree zero through three and applies
node transforms. Coordinates stay in glTF axes; set `forward` or `scale` in the `.meta` sidecar to change them.
A file that lists the extension in `extensionsRequired` without a valid splat primitive is an error, and so is a
file that mixes splats with ordinary geometry. SPZ import reads versions 1 to 4, degree zero through three, and
takes no settings. A file may hold 512 MiB and one million splats.

## Check a source file (`editor.splat_inspect`)

The editor method `editor.splat_inspect` runs the importer a cook would run and writes nothing. Give `path` (a
`.ply`, `.gltf`, `.glb` or `.spz` file in the project or temp directory) or `sample: "fixture"`, a built-in glTF
capture with seven splats of degree one. `settings` takes the importer settings as RON, as in the sidecar.

```json
{"method": "editor.splat_inspect", "params": {"path": "assets/captures/garden.spz"}}
```

| Field | Meaning |
|---|---|
| `format` | `ply`, `gltf` or `spz` |
| `count`, `degree` | Splats and SH degree of the asset a cook would write |
| `version` | SPZ file version; null for other formats |
| `color_space` | glTF `colorSpace`; null for other formats. Coefficients are stored unchanged |
| `antialiased` | SPZ flag: the capture was trained with antialiasing |
| `warnings` | Parts of the file that were left out |

A refusal carries its code in `data.splat_error`:

| Code | Meaning |
|---|---|
| `splat_bad_params` | `path`, `sample` or `settings` is missing or has the wrong type |
| `splat_gltf_invalid` | Malformed glTF, or splat data outside the extension's rules |
| `splat_gltf_unsupported` | Kernel, color space, compression or node transform the importer does not read |
| `splat_spz_invalid` | Truncated or malformed SPZ |
| `splat_spz_unsupported` | SPZ version or degree the importer does not read |
| `splat_limit` | File size or splat count over the limit |
| `splat_settings` | Settings the format does not take |
| `splat_io` | File cannot be read, or its extension is not a splat source |

A 3DGS PLY reports the PLY importer's `ply_*` codes ([PLY import](mesh-image-import.md)). Both new readers are
fuzz targets in the editor: `import.gltf_splat` and `import.spz` ([Fuzzing](fuzzing.md)).

## Load and draw a capture

`splat.load` returns `{ "job": "splats:N" }` immediately. Poll `agent.job_status` until `done`
or `failed`; `agent.job_cancel` cancels publication. A failed or cancelled load preserves the
previous capture. One load may run at a time. The capture renders in world space.

`splat.inspect {}` returns:

| Field | Meaning |
|---|---|
| `count`, `degree` | Resident records and SH degree; degree is null without a capture |
| `enabled` | Explicit boolean override, or null for profile defaults |
| `max_splats` | Count budget; the stable prefix of the asset is admitted |
| `rendered_count` | Last admitted GPU record count, before visibility rejection |
| `sort_ms`, `raster_ms` | Last completed GPU timestamp measurements; null if unavailable or pending |
| `loading` | Whether a load worker is pending |

Use `splat.set {"enabled":true,"max_splats":10000}` to opt in and limit the draw. A zero budget
or `enabled:false` disables rendering. `enabled:null` restores profile defaults: off on Mobile,
on on desktop, with an initial budget of 100,000. These settings are runtime-only.

The forward pass projects covariance ellipses, evaluates view-dependent SH, sorts front to back
on the GPU and rasterizes tiles. Opaque mesh depth rejects farther splats; nearer splats blend
over the mesh plate. Composition happens in linear HDR before the existing tonemapper. It needs
a single-sample HDR target. Overlapping translucent meshes follow sorted-alpha ordering limits;
the pass does not write a hard depth surface for a translucent capture. There is no training path.

For an automated check, load a capture, wait for its job, set a fixed budget, call `splat.inspect`,
then use `play.expect` / `play.wait_until` with a resource predicate such as
`{"resource":"Splats","path":"count","op":"eq","value":10000}` and
`seeing.screenshot {"target":"offscreen","width":64,"height":48}` on a fixed camera. The numerical
lavapipe test compares 10,000 synthetic records against the CPU reference without blessing an image.

Stable refusal codes of `splat.load` and `splat.set`:

| Code | Meaning |
|---|---|
| `splat_bad_param` | Invalid path type, toggle or count budget |
| `splat_busy` | A load is already pending |
| `splat_io` | File cannot be read or is not regular |
| `splat_thread` | Worker cannot start or disconnected |
| `splat_type` | FCKD payload has another asset type |
| `splat_header` | Bad magic, reserved field or short header |
| `splat_version` | Unsupported capture version |
| `splat_limit` | Count or file limit exceeded |
| `splat_length` | Truncated records or trailing data |
| `splat_checksum` | Integrity mismatch |
| `splat_invalid_record` | Nonfinite or out-of-range capture data |

Missing project files use the shared `F0003` code. Dispatcher range/size violations use the shared `F0002` code. Project-path refusals also use the shared `path_outside_project` reason. See
`docs/formats/gaussian-splat.md`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.splat_inspect { "sample": "fixture" }
splat.load { "path": "cooked/garden.fckd" }
splat.inspect
splat.set { "enabled": true, "max_splats": 10000 }
```
