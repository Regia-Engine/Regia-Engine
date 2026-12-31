# Mesh-map sidecar (v1)

New family (ADR-15461), suffix `.meshbake.ron`, registry `meshbake`. The baker writes this
file next to the baked maps. The runtime does not read it. `mesh.bake_status` uses it to
decide whether the recorded high-mesh hash is stale.

## Layout

One field per line. A blank line or a `#` comment is skipped. The writer emits this order:

```
version 1
mesh <low-mesh path>
high <high-mesh path>
high_hash <u64>
map <kind> <file name>
range <kind> <low> <high>
```

`version` must be 1. `mesh`, `high` and `high_hash` are required and may appear once.
Each `map` line names a map kind and a file name relative to the sidecar directory. A
`range` line is written for a height map: the distances its samples 0 and 1 stand for
(ADR-16813). `<kind>` must have a `map` line, and `low` must be below `high`. An unknown field, a
repeated field, or any other version is an error. There is no older version to migrate.
