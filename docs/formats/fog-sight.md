# `.sight.ron`: fog sight table (`fog-sight`, v1)

Library: `regia_detsim::fog_sight` (`from_ron_str`, `to_ron_string`, `migrate_bytes`).
The agent wrapper is `regia_agent::fog_sight`. Decision: ADR-10405 (KI-GP-019).

A `.sight.ron` holds one team's sight radii: the class radii (`unit_m`, `on_foot_m`, `building_m` and
the matching eye heights) and one row per kind. It is the file around `SightTable`. The table the
fog step already compiles is unchanged; this file is how a project stores it.

Version 1 is the first published shape. A file with `format_version: 0`, or with no version field,
migrates by stamping version 1. A newer version is refused before the typed parse, and the error
names the version. The version is the top-level RON number (`1_2` is 12, `0x2` is 2). A comment,
a string, and a nested field are not the version. A missing field is stamped after the struct's
`(`, not a `(` inside a comment. Unknown fields are refused. A radius that is negative or not finite
fails with `fog_sight_invalid`.

```ron
(
    format_version: 1,
    unit_m: 150.0,
    on_foot_m: 60.0,
    building_m: 200.0,
    kinds: [(kind: "scout", radius_m: 80.0)],
)
```

| Field | Meaning |
|---|---|
| `format_version` | `1`. `0` or a missing field migrates to 1. Any higher value is refused. |
| `unit_m`, `on_foot_m`, `building_m` | Default sight radius in meters for that class. |
| `unit_eye_m`, `on_foot_eye_m`, `building_eye_m` | Eye height in meters. Omitted means 0. |
| `kinds` | One row per kind: `kind`, `radius_m`, and optional `stealth`, `detector_m`, `remember`. |

`regia upgrade-project` knows the suffix `.sight.ron`. A file with no `format_version` is version 0
and is planned; `--write` rewrites it to version 1.

`fog.status` reports counts by default. `include_hidden: true` adds `hidden_ids` (the entity ids
the viewer cannot see, sorted). It never adds a kind or a position. The server's `net` block stays
counts only.
