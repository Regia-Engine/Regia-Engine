# Mesh-map batch manifest (v1)

New family (ADR-16813), registry `meshbakebatch`, JSON. `regia bake-mesh-maps` and
`mesh.bake_batch` read the manifest and write the report. The runtime reads neither.

## Manifest

```json
{
  "format": "meshbakebatch",
  "version": 1,
  "out_dir": "baked",
  "defaults": { "maps": ["normal", "height"], "resolution": 2048, "format": "unorm16" },
  "items": [
    { "name": "crate", "low_path": "crate_low.obj", "high_path": "crate_high.obj" },
    {
      "name": "door",
      "low_path": "door_low.obj",
      "high_path": "door_high.obj",
      "settings": { "match_by_name": true }
    }
  ]
}
```

| Field | Required | Meaning |
|---|---|---|
| `format` | yes | `"meshbakebatch"` |
| `version` | yes | `1` |
| `out_dir` | yes | Output root. Item `name` writes to `<out_dir>/<name>/` |
| `defaults` | no | Settings of every item |
| `items` | yes | 1 to 4096 mesh pairs, baked in this order |
| `items[].name` | yes | Directory name: ASCII letters, digits, `_`, `-` and `.`, not starting or ending with `.`. Two names must differ in more than case |
| `items[].low_path`, `items[].high_path` | yes | OBJ files |
| `items[].settings` | no | Settings that replace the defaults, key by key |

Relative paths start at the manifest's directory. A path with `..` or a NUL byte is an
error. So are an unknown field, an unknown setting and a file above 16 MiB.

Settings have the names and the meaning they have in `mesh.bake_maps`
(`book/agents/mesh-map-bake.md`): `ao_distance`, `ao_rays`, `cage_path`,
`curvature_radius`, `device`, `format`, `front`, `height_range`, `high_suffix`,
`low_suffix`, `maps`, `match_by_name`, `max_ray_distance`, `padding`, `ray_direction`,
`rear`, `resolution` (1 to 8192), `skew`, `thickness_distance`, `world_from_object`.

## Report

The report has the same `format` and `version`, then `baked`, `failed` and `items`. An item
holds `name`, `status` (`baked` or `failed`), `code` and `message` (null when baked),
`device`, `covered_texels`, `missed_texels`, `height` (`{ range, measured }` or null), `parts`
(`{ matched, unmatched_low, unmatched_high }` or null), `link` (the sidecar) and `outputs`
(`{ kind, path, blake3 }`). Output paths are relative to `out_dir` and use `/`. The report
has no time and no absolute path.

There is no older version to migrate.
