# Mesh map bake

`mesh.bake_maps`, `mesh.bake_batch`, `mesh.bake_status` and `mesh.bake_cancel` bake
tangent-space maps from a high mesh onto a low mesh. The baker lives in the asset
pipeline. The runtime does not link it. The editor installs `MeshBakeHook` (`agent_bake`,
`agent_bake_batch` and `agent_stale`). A build that does not install the hook returns
`mesh_bake_no_pipeline`. The editor Mesh maps panel (panel id `mesh_maps`, next to the
terrain tools) sends the same calls. `regia bake-mesh-maps` runs a batch without the
editor.

The low mesh is rasterized in UV space. Texel `(x, y)`, with `y` counted from the top,
maps to UV `((x + 0.5) / width, (y + 0.5) / height)`, so V = 0 is the top (glTF 2.0).
Each covered texel casts a cage ray at the high mesh. A miss is a covered texel whose
ray misses the high mesh. A UV gutter is not a miss. Padding copies the nearest hit
into misses and gutters after the miss list is recorded.

Tangent frames are MikkTSpace. A geometric frame is used when that fit fails. Normal
and bent-normal values are stored as `n * 0.5 + 0.5` in every format.

```json
{"method":"mesh.bake_maps","params":{"low":{"positions":[[0,0,0],[1,0,0],[0,1,0]],"uvs":[[0,0],[1,0],[0,1]],"indices":[0,1,2]},"high":{"positions":[[0,0,0.1],[1,0,0.1],[0,1,0.1]],"indices":[0,1,2]},"maps":["normal"],"resolution":8,"padding":0,"wait":true,"device":"cpu"}}
```

`wait: true` joins the worker and returns the finished bake. Omitted, the call returns
`{ job, state: "running" }` at once. One bake runs at a time. A second call while the
worker is still running is `mesh_bake_running`. A batch counts as that one bake.

## Maps

`maps` is required (1..=16 names):

| Name | Channels | Stored value |
|---|---|---|
| `normal` | 3 | High shading normal in the low tangent frame |
| `ambient_occlusion` (`ao`) | 1 | Visibility, `1` minus cosine-weighted occlusion |
| `curvature` | 1 | `0.5 + 0.5 * clamp(κ, -1, 1)`. Radius `0` stores flat |
| `thickness` | 1 | Hit distance along the reversed normal, divided by `thickness_distance`. No hit stores `1` |
| `world_position` | 3 | High hit after `world_from_object`. Float is raw; unorm is the high-mesh bounds |
| `object_position` | 3 | High hit in the input space. Same packing as world position |
| `material_id` | 1 | High triangle id. Float is the id; unorm is `id / 255` |
| `vertex_color` | 4 | High vertex color. Missing colors store zero |
| `bent_normal` | 3 | Average unoccluded cosine-weighted direction, in the low tangent frame |
| `height` | 1 | Signed distance from the low surface to the high hit along the cage ray, positive outside. Float is the distance; unorm is the height range mapped to `0..1` |

`format` is `unorm8` (PNG, RGBA, alpha 255), `unorm16` or `float`. Omitted uses
`float`. 16-bit and float files start with the 16-byte header `MBK1`, then little-endian
`u32` width, height and channel count, then the payload. `out_dir` writes
`<kind>.png` or `<kind>.mbk` and a `.meshbake.ron` sidecar. Without `out_dir`, the
agent returns map descriptions and coverage statistics. It discards the pixels
after processing each band and writes no files.

A bake to `out_dir` writes finished rows to temporary files. Canceling while
tracing leaves previous results in place. Once all bands are complete, the
baker renames each output separately. After an I/O error during publication,
check the output files before using them together.

### Height range

`height_range: [low, high]` sets the distances that a unorm height map stores as `0` and
`1`. Values outside it are clamped. Omitted, it is the span the cage rays can reach:
`-rear` to `front`, or to the longest offset of a user cage. The result has
`height: { range, measured }`, where `measured` is the smallest and largest baked
distance (null when no ray hit), and the sidecar records the range. To use the full
precision of `unorm8`, bake once, read `measured`, and pass it as `height_range`.
To get a distance back from a sample `s`, compute `low + s * (high - low)`.

## Parameters

Relative file arguments start in the project directory. An absolute path must
stay inside the project or the system temporary directory. The agent rejects
parent components and symlinks that lead outside the allowed roots. A request
that names a `goldens` directory directly fails with `F0002` and
`data.reason = golden_path_denied`. The worker checks file manifests before
running any item and reports `mesh_bake_bad_params` for disallowed paths within
the manifest. File manifests have a 16 MiB limit and may contain at most 4096 items.

Pass `low` or `low_path`, and `high` or `high_path`. An inline object is the mesh.
The path is read as OBJ only when that object is omitted. When both are set, the
path is the sidecar label (`high_path`, or `mesh_path` for the low mesh). An inline
mesh needs `positions` (`[[x, y, z], ...]`). Optional: `normals`,
`uvs`, `indices`, `colors`, `material_ids`, and `parts` (names) with `triangle_parts`
(one part index per triangle). When `indices` is omitted and the
position count is a multiple of 3, the indices are `0..n`. Empty normals are filled
with area-weighted geometric normals. Empty UVs get a planar projection.

`cage` is `"auto"` or a mesh object with the same vertex count as the low mesh.
`cage_path` reads that mesh from an OBJ file instead; give one of the two.
Auto starts `front` along the low normal and travels back through the surface by
`rear`. A user cage shoots from the interpolated cage position toward the low
position. `max_ray_distance` `> 0` caps that length; `<= 0` leaves the cage segment
uncapped. Omitted values: resolution 64 (1..=4096; a batch goes to 8192), front 0.05,
rear 0.5, max ray 0, padding 4 (0..=512), `ao_rays` 64 (0..=4096), `ao_distance` 10,
`curvature_radius` 0.1, `thickness_distance` 4. `world_from_object` is a column-major
4×4 of 16 finite numbers (identity when omitted). A mesh has at most 2,000,000
triangles.

`device` is `cpu` (default) or `gpu`. `gpu` opens a headless device and traces every ray
of the bake in a compute shader: the primary hits, ambient occlusion, bent normals,
curvature and thickness. The CPU path is the reference. Both paths use the same samples,
shading and encoding, so what differs is the rounding of the device. A GPU bake that
cannot run is an error (`mesh_bake_no_device` or `mesh_bake_gpu`). It never falls back to
the CPU.
`mesh_path` is the low-mesh path recorded in the sidecar (omitted uses `low`).

Paths reject an empty string, a NUL byte and `..`. A value outside a contract range
is `F0002`. A bad name, a non-finite number, or a missing mesh is
`mesh_bake_bad_params`.

### Parts matched by name

With `match_by_name: true` a ray from one low part only hits the high part of the same
name, so parts that touch do not bleed into each other. This also holds for occlusion,
bent normals, curvature and thickness: a part is only occluded by its own high part.

An OBJ part is an `o` object, or a `g` group when the file names no object. The names are
compared in lower case, without a trailing counter such as `.001` and without the suffix:
`Bolt_low` matches `bolt_high` and `bolt_high.001`. `low_suffix` and `high_suffix` replace
`_low` and `_high`. They need `match_by_name`. The result has
`parts: { matched, unmatched_low, unmatched_high }`. A low part without a counterpart hits
every high part. When no part matches at all, the bake fails with `mesh_bake_bad_params`.

```json
{"method":"mesh.bake_maps","params":{"low_path":"door_low.obj","high_path":"door_high.obj","maps":["normal","height"],"resolution":2048,"format":"unorm16","match_by_name":true,"ray_direction":"averaged","skew":{"edge_distance":0.02},"out_dir":"baked/door"}}
```

### Averaged rays and skew correction

`ray_direction` is `shading` (default) or `averaged`. Rays along the shading normal split
at a hard edge and leave a gap there. `averaged` averages the normals of every face at a
position, which closes the gap, but the rays then lean across a flat face and slant the
details on it. `skew` turns such a ray back to the low mesh's normal:

| `skew` field | Default | Meaning |
|---|---|---|
| `base` | `mesh` | Normal of a corrected ray: `mesh` (interpolated shading normal) or `triangle` (face normal) |
| `edge_protection` | `true` | Keep the averaged ray next to a hard edge, where a straight ray opens a gap |
| `edge_distance` | 0.03 | Distance from a hard edge over which the ray turns straight, 0..=1 of the low mesh's bounding-box diagonal |
| `edge_contrast` | 0.5 | `0` turns over the whole distance, `1` switches at half of it |
| `map_path` | none | Grayscale PNG in the low mesh's UVs that scales the correction per texel: white corrects fully, black not at all |

`skew: {}` uses the defaults. `skew` needs `ray_direction: "averaged"`, and both need the
auto cage: a user cage already sets the ray of every vertex. The tangent frame always
uses the shading normal, so the finished normal map fits the mesh in either mode.

## Result

A finished bake returns:

```json
{"job":"mesh_bake:1","state":"done","running":false,"done":64,"total":64,"device":"cpu","resolution":8,"covered_texels":32,"missed_texels":0,"missed":[],"maps":[{"kind":"normal","width":8,"height":8,"channels":3,"format":"float"}],"height":null,"parts":null,"stale":false,"outputs":[],"reason":null}
```

`missed` is `[[x, y], ...]` and is capped at 4096 coordinates. `missed_texels` is the
full count. `outputs` is `[{ kind, path }]` when `out_dir` was set, otherwise `[]`.
`height` and `parts` are null unless the bake had a height map or matched parts.
`reason` is null on success and the error code when the job was cancelled or failed.
`message` then says what was wrong.

`mesh.bake_status` with no bake running returns `{ state: "idle", running: false, stale: false }`
even if `job` is set. A parameter of the wrong JSON type is `invalid_params` in every state. While a
bake is running it returns `job`, `state`, `running`,
`done`, `total` and `stale`. Pass `link` plus `high_hash` (a decimal `u64` string) or
`high_path` to compare the sidecar's recorded high mesh. `stale` is true when the
FNV-1a 64 of the high positions differs. `mesh.bake_cancel` asks the live bake to
stop. With no bake it returns `mesh_bake_no_job`. `job` is the numeric suffix, or
the string `mesh_bake:<n>`.

Poll a running bake, then stop it:

```json
{"method":"mesh.bake_status","params":{"job":1}}
```

```json
{"method":"mesh.bake_cancel","params":{"job":1}}
```

A baked sidecar gives its state by path:

```json
{"method":"mesh.bake_status","params":{"link":"baked/door/door_low.meshbake.ron","high_path":"door_high.obj"}}
```

## Batch

`mesh.bake_batch` runs every bake of a manifest, one after the other. Pass the manifest as
an object (`manifest`) or as a JSON file (`manifest_path`). Relative paths start at the
manifest file's directory, or at the project directory for an inline manifest.
For example, if `manifest_path` is `jobs/doors.json`, the input `door.obj`
inside it resolves to `jobs/door.obj`. A top-level `report_path` of `report.json`
still writes to the project root.

```json
{"method":"mesh.bake_batch","params":{"manifest":{"format":"meshbakebatch","version":1,"out_dir":"baked","defaults":{"maps":["normal"],"resolution":8},"items":[{"name":"crate","low_path":"crate_low.obj","high_path":"crate_high.obj"}]},"wait":true}}
```

`defaults` and the `settings` of an item take the settings of `mesh.bake_maps`, except the
mesh, output and `wait` parameters. An item setting replaces the default of the same name.
`resolution` goes to 8192. A cage comes from `cage_path`. Item `name` writes to
`<out_dir>/<name>/`. The names must be plain directory names and differ in more than case.
An unknown field or setting is an error. The format is described in
`docs/formats/meshbakebatch.md`.

The result has `baked`, `failed` and `report`. Each entry of `report.items` has the
status, the texel counts, `height`, `parts`, the sidecar and the files with their BLAKE3
hashes, all relative to `out_dir`. An item that fails has a `code` and a `message`, and the
other items still bake. `report_path` also writes the report to a file. The report holds no
time and no absolute path: the same meshes and manifest give the same report and the same
files on the CPU. `mesh.bake_status` and `mesh.bake_cancel` work on a batch as on a single
bake, with `done` and `total` in texels over all items. A cancelled batch keeps the items
that were finished.

`regia bake-mesh-maps bake.json --report report.json` runs the same batch from a shell. It
prints a line per item, or the report with `--json`, and ends with an error when an item
failed.

## Sidecar

`.meshbake.ron` is version 1, one record per line:

```
version 1
mesh <low path>
high <high path>
high_hash <u64>
map <kind> <file name>
range height <low> <high>
```

The `range` line is only written for a height map.

The runtime does not read it. A later `mesh.bake_status` reports `stale` when the
high mesh's position hash no longer matches `high_hash`.

## Errors

| Code | When |
|---|---|
| `mesh_bake_bad_params` | Missing mesh, unknown map or format, non-finite value, bad path, bad cage, no matching part, `skew` without averaged rays, a bad batch manifest |
| `mesh_bake_too_large` | More than 2,000,000 triangles, or a mesh that the GPU cannot bind |
| `mesh_bake_running` | A bake is already running |
| `mesh_bake_no_device` | `device` is `gpu` and no headless Vulkan device opened |
| `mesh_bake_cancelled` | Cancel was requested between texels |
| `mesh_bake_gpu` | The compute dispatch or the readback failed |
| `mesh_bake_io` | A texture or the sidecar could not be written or read |
| `mesh_bake_failed` | The worker stopped for another reason |
| `mesh_bake_no_job` | Status or cancel named a job that is not running |
| `mesh_bake_no_pipeline` | This build has not installed `MeshBakeHook`. The editor installs it. A sidecar check with `link` needs it too |
| `F0002` | A value is outside a contract range or the wrong JSON type |

`mesh.bake_maps` and `mesh.bake_batch` need the Assets permission. `mesh.bake_status` is Read.
`mesh.bake_cancel` needs Assets.
