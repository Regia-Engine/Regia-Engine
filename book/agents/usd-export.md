# USD crate export and import report

`editor.usd_export` writes a binary crate (`.usdc`). `editor.usd_import_report` reads a
`.usda`, `.usdc`, `.usd` or `.usdz` file, or inline `.usda` text, and reports meshes, skeleton
joint names, a clip duration, preview materials, unmapped MaterialX ids and how many transform
samples were authored. Inspect stays [`editor.usd_inspect`](fbx-import.md) and still converts
to glTF. A skinned mesh from that glTF conversion is still rigid in its bind pose.
To turn a `.glb` into a stage, use the command [`regia export usda`](export-usda.md).

The reader and the crate writer are the `openusd` 0.9.0 crate (MIT), feature `usd_import`
(ADR-3235, ADR-15569). Positions are meters, +Y up. One time code is one second.

## `editor.usd_export`

Assets permission (`assets`). The path is confined before the scene is parsed, so a path outside the
project is `path_outside_project` even when the scene fields are missing. The file name must
end with `.usdc`. The editor respects file locks, writes to a unique temporary file beside
the destination and renames it over the destination.

```json
{"method": "editor.usd_export", "params": {
  "path": "assets/prop.usdc",
  "meshes": [{
    "name": "Body",
    "points": [[0, 0, 0], [1, 0, 0], [0, 1, 0]],
    "counts": [3],
    "indices": [0, 1, 2],
    "material": "Paint"
  }],
  "materials": [{
    "name": "Paint",
    "diffuse": [0.8, 0.2, 0.1],
    "metallic": 0,
    "roughness": 0.4,
    "opacity": 1
  }],
  "xforms": [{
    "name": "World",
    "translation": [0, 0, 0],
    "samples": [
      {"time": 0, "translation": [0, 0, 0]},
      {"time": 1, "translation": [2, 0, 0]}
    ]
  }],
  "skeleton": {
    "name": "Rig",
    "joints": [
      {"name": "root", "rest": [0, 0, 0]},
      {"name": "root/tip", "rest": [0, 1, 0]}
    ],
    "samples": [
      {"time": 0, "translations": [[0, 0, 0], [0, 1, 0]]},
      {"time": 1, "translations": [[0, 0, 0], [0, 1.5, 0]]}
    ]
  },
  "skin": {
    "mesh": "Body",
    "joint_indices": [0, 1, 1],
    "joint_weights": [1, 1, 1],
    "element_size": 1
  },
  "materialx": [{
    "name": "SR",
    "type": "ND_standard_surface_surfaceshader",
    "base_color": [0.2, 0.3, 0.4],
    "metalness": 0,
    "roughness": 0.5,
    "opacity": 1
  }]
}}
```

| Field | Meaning |
|---|---|
| `path` | Required. Destination file. The name must end with `.usdc`. Confined to the project or the temp dir. |
| `meshes` | `{ name, points:[[x,y,z]], counts, indices, material? }`. `counts` is the corner count of each face. `indices` index `points`. `material` names a preview material. |
| `materials` | UsdPreviewSurface values: `{ name, diffuse:[r,g,b], metallic, roughness, opacity }`. Each number is required and finite. |
| `xforms` | Translate ops: `{ name, translation:[x,y,z], samples:[{ time, translation }] }`. Samples, when present, are what a round trip compares. |
| `skeleton` | One skeleton: `{ name, joints:[{ name, rest:[x,y,z] }], samples:[{ time, translations }] }`. A joint name uses `/` between a joint and its parent (`root/tip`). Parents come first. Rest poses are translations, so the matrix round trip stays exact. `null` is ignored. |
| `skin` | `{ mesh, joint_indices, joint_weights, element_size }`. `element_size` defaults to 1 and must be a positive integer. The two arrays have the same length, a multiple of `element_size`. `null` is ignored. |
| `materialx` | `{ name, type, base_color?, metalness?, roughness?, opacity? }`. `type` is the `info:id` token. A token that contains `standard_surface` is mapped on import. |

Result: `{ bytes, path }`. `bytes` is the crate size. `path` is the confined destination.

Names that are not `[A-Za-z_][A-Za-z0-9_]*` are rewritten (other characters become `_`, a
leading digit gains an `N`). A repeated name gains `_N`.

## `editor.usd_import_report`

Read-only. Give exactly one of `path` or `text`.

| Param | Meaning |
|---|---|
| `path` | A `.usda`, `.usdc`, `.usd` or `.usdz` file in the project or the temp dir. |
| `text` | Inline `.usda`, at most 16 MiB. Nothing outside the text is read. |
| `scale` | Uniform scale after the unit conversion to meters (default 1). |
| `meters_per_unit` | Overrides the stage's `metersPerUnit`. |
| `up_axis` | Overrides the stage's `upAxis`: `"Y"` or `"Z"`. |

```json
{"method": "editor.usd_import_report", "params": {"path": "assets/prop.usdc"}}
```

Result:

| Field | Meaning |
|---|---|
| `meshes` | `[{ name, points, faces }]`. `points` and `faces` are counts. |
| `skeleton_joints` | Joint names of the first skeleton, or `[]`. |
| `clip_duration` | Duration of that skeleton's translate clip, in seconds, or `null` when no samples were authored. |
| `materials` | Preview materials: `[{ name, diffuse, metallic, roughness, opacity }]`. |
| `unmapped_mtlx` | `info:id` values and node names that were not mapped. Sorted, with duplicates removed. |
| `node_sample_count` | How many translate samples the xforms hold. Two or more on one xform become a node-track clip. |

A stage with no mesh is still a successful report. The glTF cook of the same stage returns
`usd_no_mesh`.

## What the crate holds

Meshes (`points`, `faceVertexCounts`, `faceVertexIndices`), translate samples
(`xformOp:translate`, `xformOpOrder`), UsdPreviewSurface (`info:id`, `diffuseColor`,
`metallic`, `roughness`, `opacity`, `outputs:surface` connected to the shader), a skeleton
under `/World/Rig` (`joints`, translation-only `restTransforms` and composed `bindTransforms`),
skin weights (`primvars:skel:jointIndices`, `primvars:skel:jointWeights`, `elementSize`,
`skel:skeleton`, `skel:animationSource`) and skel-animation `translations`.

Import builds a `Skeleton` (parents from the joint path, local bind as translation, inverse
bind from the composed world bind), an `AnimationClip` of those translations, and a
`NodeAnimation` when an xform has at least two translate samples.

## MaterialX

`openusd-mtlx` 0.9.0 is not a published crate, so it is not a dependency. A shader whose
`info:id` contains `standard_surface` is mapped by writing a MaterialX 1.38 document
(`type="surfacemeshader"`, inputs `base_color`, `specular_roughness`, `metalness`, `opacity`)
and passing it to the existing MaterialX importer. These shading nodes are known and are not
listed as unmapped: `UsdPreviewSurface`, `UsdUVTexture`, `UsdTransform2d`,
`UsdPrimvarReader_float`, `UsdPrimvarReader_float2`, `UsdPrimvarReader_float3`,
`UsdPrimvarReader_float4`. Any other `info:id` is listed in `unmapped_mtlx`, together with a
`standard_surface` node the MaterialX importer refuses.

A round trip of a mesh, a skeleton and its translate samples through a binary crate matches
within `USD_EXCHANGE_TOLERANCE` (`1e-4`).

## Errors

USD failures are `invalid_params` with `data.usd_error` set to the code. A path the document
rule refuses is `path_outside_project` and has no `usd_error`.

| Code | When |
|---|---|
| `path_outside_project` | `path` is absolute outside the project and the temp dir, contains `..`, a drive letter, a UNC form, NUL, or a symlink that leaves those roots. Checked before the scene is parsed and before the `.usdc` suffix check on export. |
| `usd_bad_params` | Export: missing `path`, a name that does not end with `.usdc`, or a scene field that is not the shape above (a non-finite number, a vector that is not three numbers, a non-positive `element_size`, a joint list that is not an array). Import report: not exactly one of `path` or `text`, inline text over 16 MiB, or a bad `scale`, `meters_per_unit` or `up_axis`. |
| `usd_export_failed` | Authoring the stage or writing the crate failed. |
| `usd_io` | A file could not be read or saved, including when another user holds the file lock. |
| `usd_bad_settings` | A joint's parent is missing or does not come earlier, a skin's index and weight arrays disagree, or a skel sample does not have one translation per joint. Also the malformed `.meta` settings string of a file import. |
| `usd_limit` | A mesh has more vertices than the default cap (16,777,216), or another count cap was exceeded: 32 Mi animation keys (joints times time samples) in the clip, 128 Mi joint translations over all skeletons. |
| `usd_too_large` | A file over the per-file cap, or all files of one import over the total cap. |
| `usd_not_usd` | The root is neither a text layer, a binary crate nor a zip package. |
| `usd_parse` | A layer does not parse, the stage does not compose, or a mesh is malformed. |
| `usd_reference_cycle` | A sublayer, reference or payload cycle. |
| `usd_reference_too_deep` | A chain deeper than the reference-depth cap. |
| `usd_no_mesh` | Not returned by the exchange report. The glTF cook still returns it. |
| `usd_reader_failed` | The reader stopped on an internal error. The input is refused. |

`UsdError::Export` is new. Code that matches every `UsdError` variant must handle it.
