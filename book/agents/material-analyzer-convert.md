# Material analyzer and preset-to-graph conversion

Two Material panel tools (ADR-13386). The **material analyzer** groups a project's preset materials
(`.material.ron`) by shared base and parameter set, so materials that could become instances of one material
are easy to see. **Convert to graph** turns a preset material into an editable material graph (`.matgraph.ron`)
that draws the same surface.

The comparison uses the preset material as loaded by the renderer. The Material panel's existing
preview omits texture maps, emissive strength, and the hard-surface block; the converted graph's
preview shows those inputs. See the release fragment's Known issues.

Both are on the Material panel's toolbar: **Convert to graph** (enabled when a material is open) and **Analyze
materials…** (opens the Material analyzer window).

## Converting a preset material to a graph

The toolbar converts the values currently shown in the Material panel, including unsaved edits.
The agent method reads the file at `path`; save the panel before calling it when those edits should
be included.

`editor.material_convert_to_graph` reads a `.material.ron`, builds a graph that draws the same surface, writes it
atomically and opens it in the material graph editor ([material graph editor](material-graph-editor.md)).
`opened` is `true` when the graph was opened.

```json
editor.material_convert_to_graph { "path": "assets/props/brass.material.ron" }
→ { "source": "assets/props/brass.material.ron", "path": "assets/props/brass.matgraph.ron",
    "nodes": 10, "params": ["base_color", "opacity", "metallic", "roughness", "emissive", "emissive_strength"],
    "textures": [], "lost": [], "exact": true, "opened": true }
```

| Param | Type | Meaning |
|---|---|---|
| `path` | string, required | The source `.material.ron` (project-relative, `assets/…`). |
| `target` | string | The `.matgraph.ron` to write. Default: `<stem>.matgraph.ron` beside the source. |
| `overwrite` | boolean | Replace an existing target. Default `false`: an existing target is refused. |

What the graph carries:

- **Factors become graph parameters** that a material instance can override: `base_color`, `opacity`,
  `metallic`, `roughness` (category Surface) and `emissive`, `emissive_strength` (category Emissive).
- **Maps become texture samples.** The base color and emissive maps sample in sRGB, the ORM and normal maps
  linearly. The base color map multiplies the color and opacity factors, a packed ORM map gives occlusion (red)
  and scales roughness (green) and metallic (blue), and the normal map is unpacked into the normal output. A direct tangent-space `UnpackNormal`
  output retains filtered normal-map variance in roughness when the frame enables specular anti-aliasing. A slot
  path under `assets/` becomes the graph's `assets/<path>`.
- **Vertex color** multiplies the base color and authored coverage, as the preset path does. Opaque materials
  with a color map or a non-unit opacity retain that coverage without changing their blending mode.
- **Shading:** the alpha mode (with the mask cutoff), clearcoat, anisotropy (its direction becomes a rotation) and
  the hard-surface multi-scatter and specular-occlusion switches.

`lost` lists what a graph cannot carry, one `{ key, detail }` per part, and `exact` is `true` when it is empty.
The keys are `detail`, `parallax`, `edge_wear`, `transmission`, `thin_film`, `subsurface`, `weather`, `layers`,
`double_sided`, `cull_front`, `depth_write`, `queue_offset`, `parent`, `ior`, `custom_shader`, `clearcoat_normal_map`, `texture_asset:<slot>` (a slot that names an asset
id rather than a path) and `texture_path:<slot>` (a path the graph cannot reference: rooted, or with `..` or `:`).
Parent inheritance is reported as lost: the graph uses only the source file's local values.
Depth-write overrides and draw-queue offsets are not carried. The source file is never changed.

Converting creates a new file and changes no open document, so it adds no undo entry (like creating an asset in
the Content Browser). Delete the graph file to remove it.

Errors:

| Code | Meaning |
|---|---|
| `material_convert_not_material` | `path` is not a `.material.ron`. |
| `material_convert_unreadable` | The source does not parse. |
| `material_convert_exists` | The target exists and `overwrite` is not `true`. |
| `material_convert_bad_target` | The target does not end in `.matgraph.ron`. |
| `material_convert_failed` | The graph did not serialize or write. |

A missing or non-regular source uses the shared not-found error (`F0003`); a path outside the
project uses the shared invalid-params error (`F0002`, with reason `path_outside_project`).

## Analyzing the project's materials

`editor.material_analyze` scans every `.material.ron` under `assets/` on a background job (with progress and
cancel in the Jobs list) and groups them.

```json
editor.material_analyze { "op": "run", "open": true }
→ { "state": "running", "job": "job-7", "progress": null, "report": null, "error": null, "open": true,
    "opened": null }
```

Poll `editor.material_analyze` with `op` `status` (or `agent.job_status` with the job id) until `state` is `done`:

```json
{ "op": "status" }
→ { "state": "done", "job": null, "progress": null, "open": true, "error": null, "opened": null,
    "report": { "scanned": 3, "grouped": 2, "truncated": false,
      "groups": [ { "base": "standard",
                    "parameter_set": ["base_color_map", "alpha:opaque"],
                    "members": ["assets/walls/brick_a.material.ron", "assets/walls/brick_b.material.ron"],
                    "differing": ["roughness"], "duplicates": [] } ],
      "unreadable": [ { "path": "assets/broken.material.ron", "error": "…" } ] } }
```

| Param | Type | Meaning |
|---|---|---|
| `op` | string | `status` (default), `run` (start a scan) or `open` (open a listed member). |
| `path` | string | For `open`: a member path from the report. |
| `open` | boolean | Show or hide the Material analyzer window. |

How materials are grouped:

- **Base:** the shader (`standard`, or `custom:<id>` for a custom shader) and the parent (` parent:<id>`).
- **Parameter set:** which texture slots are filled; which optional blocks are present (`clearcoat`,
  `clearcoat_normal_map`, `anisotropy`, `hard_surface` with `detail`, `parallax` and `edge_wear`, `transmission`,
  `thin_film`, `weather`, `subsurface`, `transmission_roughness`); the overlay layer count (`layers:<n>`); and
  the render state (`alpha:<mode>`, `cull:<mode>`, `depth_write:<bool>`, `orm_unpacked`).

A group needs two or more members. Groups are listed largest first. `differing` names the fields whose values
differ between the members: the parameters an instance of one shared material would override. `duplicates`
lists members that are equal in every field but their name; one of them can replace the rest. `unreadable`
lists files that did not read or parse. A scan reads at most 20,000 materials (`truncated` is then `true`) and
skips files larger than 4 MiB, folders starting with `.`, and `target`, `dist` and `build`.
Symbolic links, including an `assets/` root that is a symbolic link, are not followed. Texture paths and
asset IDs remain distinct when reporting differing fields.

To open a member in the Material panel:

```json
{ "op": "open", "path": "assets/walls/brick_b.material.ron" }
→ { "state": "done", "opened": { "path": "assets/walls/brick_b.material.ron", "kind": "material",
    "queued": true }, "report": { "scanned": 3, "grouped": 2 }, "job": null, "progress": null, "error": null,
    "open": true }
```

In the window each member row is a button that opens that material, and **Analyze** scans again. The list is
virtualized: only the visible rows are drawn. Analyzing reads files and changes nothing, so it adds no undo entry.

Errors:

| Code | Meaning |
|---|---|
| `material_analyze_no_project` | No project is open. |
| `material_analyze_busy` | A scan is already running. |
| `material_analyze_failed` | The scan's worker did not start, or the scan failed. |
| `material_analyze_bad_params` | `op` is not `status`, `run` or `open`; `open` is not a boolean; or `open` has no `path`. |
| `material_analyze_not_listed` | The `path` for `open` is not a member of a group in the last report. |
