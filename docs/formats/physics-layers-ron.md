# config/physics.ron: physics collision layers v2

Library: `regia_physics::layers` (`LayerFile::{parse, load, to_ron, migrate_v1, id_of, name_of, next_free_id,
remove_layer}`, `LayerEntry`, `PhysicsLayers::from_file`, `LAYER_FILE_FORMAT_VERSION`). Editor: the Project Settings
layer matrix and `editor.physics_layers_get` / `editor.physics_layers_edit` (`book/agents/physics-layers.md`).
Spec: `docs/specs/15-physics.md` § 3. Decision: ADR-10531 (stable ids, KI-ED-083), ADR-7233 (the matrix editor).

The project's collision layers: up to 32 named layers, a symmetric collision matrix and a query matrix. Each layer
has a stable `id` (0 to 31): its bit in the collision masks and the number a collider stores
(`CollisionLayer::index`). Pairs name layers by name.

```ron
(
    format_version: 2,
    layers: [
        (id: 0, name: "world"),
        (id: 1, name: "player"),
        (id: 3, name: "debris"),
    ],
    // symmetric: one direction enables both
    collides: [("world", "world"), ("world", "player"), ("world", "debris")],
    // (query layer, seen layer)
    queries: [("player", "world")],
)
```

| Field | Meaning |
|---|---|
| `format_version` | 2. A file without the field is version 1 (below). Any other value fails with `LayerConfigError::UnsupportedVersion` ("physics layer config has version 3, but this engine reads version 2 ..."). |
| `layers` | `(id, name)` entries, at most 32. Ids are `0..=31` (`LayerIdOutOfRange` otherwise) and unique (`DuplicateLayerId`). Ids need not be contiguous: a removed layer leaves a gap. |
| `collides` | `(a, b)` layer-name pairs that generate contacts and events. Symmetric. A name that is not a layer fails with `UnknownLayer`. |
| `queries` | `(query layer, seen layer)` pairs: queries belonging to the first layer see colliders on the second. |

Unknown fields are refused (`deny_unknown_fields`). The version word is read before the typed parse, so a newer
file is refused with the version message even when its shape changed.

**Ids are stable.** Removing a layer never renumbers the others, so every other layer's colliders keep naming
their layer. A collider whose id no layer has (a removed layer) collides with nothing and no query sees it. The
editor refuses to remove a layer while a saved level, level directory or prefab under `assets/` (prefab instance
overrides included) or an entity of the open level names its id (`layer_in_use`). A new layer takes one past the
highest id in use; once id 31 is taken, the lowest free id.

## Version 1 and the migration

Version 1 (v0.7.0 and earlier) has no `format_version` field and lists layers by name; a layer's index was its
list position:

```ron
(
    layers: ["world", "player", "debris"],
    collides: [("world", "world")],
    queries: [],
)
```

`LayerFile::parse` reads it and migrates in memory (`LayerFile::migrate_v1`): each layer's id is its old list index.
That is the index every collider saved under version 1 already stores, so no level, prefab or script changes. The
file stays version 1 on disk until something writes it: the editor's first layer matrix edit writes version 2
(`to_ron`). `layer_file_migration_sources()` is `[1]`. `regia upgrade-project` has no row for this file yet (owed to
the format batch 3 freeze); the runtime and the editor read version 1 either way.

Registered in `cargo xtask check-formats` as `physics-layers`; corpus `physics-layers/v1.ron` and `v2.ron`; fuzz
target `physics-layers`.
