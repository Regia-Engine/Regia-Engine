# Virtual geometry (agents)

Virtual geometry is the cooked **meshlet** path: at cook time the asset pipeline builds a cluster
hierarchy over a mesh (`regia_asset_pipeline::meshlet_cook`), and at runtime the visibility buffer
culls and draws those clusters (`docs/specs/27` § 4.2 stage 3). A mesh opts in with `meshlets: true`
in its glTF `.meta` settings; `regia cook` then writes one `.fmlt` sub-asset per primitive.

The editor turns that flag on for many meshes at once:

- **Object ▸ Enable Virtual Geometry** converts every eligible mesh in the current selection.
- **Tools ▸ Rendering ▸ Convert Scene to Virtual Geometry** converts every eligible mesh in the
  open level.

Both go through the same agent method, `editor.enable_virtual_geometry`.

## Eligibility

A mesh is converted when it is:

1. a glTF/GLB source (not a built-in primitive),
2. imported once (it has a `.meta`),
3. at least `threshold` triangles (default `10000`),
4. not skinned (the visibility path draws rigid opaque meshes), and
5. not already converted (`meshlets` is not already `true`).

Anything else is listed under `skipped` with a reason: `builtin`, `below_threshold`, `skinned`,
`already_converted`, `not_imported`, `unreadable`, or `empty`.

## The method

Send parameters as a named object; positional arrays are not supported.

```json
editor.enable_virtual_geometry { "entities": [1, 2], "all": false, "dry_run": true, "threshold": 10000 }
```

| Param | Default | Meaning |
|---|---|---|
| `entities` | the selection | Entity ids to convert. |
| `all` | `false` | Convert every mesh source in the level (overrides `entities` and the selection). |
| `dry_run` | `false` | Report the eligible and skipped lists without writing anything. |
| `threshold` | `10000` | Minimum triangle count (`0` converts every non-empty eligible mesh). |

The answer is:

```json
{
  "converted": [{ "path": "assets/props/rock.glb", "triangles": 24832 }],
  "skipped": [{ "path": "assets/props/lamp.glb", "reason": "skinned" }],
  "dry_run": false,
  "threshold": 10000,
  "job": "virtual_geometry:3"
}
```

With `dry_run: false` the `.meta` writes land as **one undo step** (`edit.undo` restores the old
`.meta` bytes), and the meshlet cook runs in the background as job `virtual_geometry:<n>` — poll
`agent.job_status`, the editor never blocks on it.

## Error codes

| Code | Meaning |
|---|---|
| `invalid_params` | Parameters are an array, string, number, or boolean, or a supplied field has the wrong type. |
| `virtual_geometry_cook_running` | A virtual-geometry background cook is already running; poll `agent.job_status` until it finishes before starting another conversion. |
| `virtual_geometry_cook_failed` | The background meshlet cook failed or reported per-asset cook errors (returned as the failed job's error reason). |
