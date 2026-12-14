# Physics layer matrix (editor)

ADR-7233, ADR-10531 (stable ids). Code: `regia_editor::physics_matrix`; the file is `config/physics.ron`
(`regia_physics::LayerFile`, spec 15 § 3, format page `docs/formats/physics-layers-ron.md`).

The project's collision layers are edited in **Edit ▸ Project settings… ▸ Physics layers (config/physics.ron)** and by
two editor agent methods. Up to 32 named layers, each with a stable **id** (0 to 31); a collider picks one by id
(`Collider::layer`, `CollisionLayer::new(id)`). The **collision matrix** is symmetric (the section shows its lower triangle); the
**query matrix** says which layers a query belonging to a layer (`QueryFilter::from_layer`) sees.

Every change rewrites the file at once in canonical RON (comments are lost; the file is created when missing) and is
one undo step (`editor.undo`). The file is written at format version 2 (`format_version: 2`, `layers: [(id, name)]`);
a version 1 file (no version field, layers by name) is read with each id equal to its old list index and is rewritten
at version 2 by the first change. Layers are written in id order; pairs canonically: a collision pair with the lower
layer id first, then sorted; query pairs sorted by (query layer, seen layer). A game loads the file the editor wrote unchanged:

<!-- ignore-reason: a fragment of an App setup function (it needs `app` and a `?`-returning caller); LayerFile::load and PhysicsLayers::from_file are covered by regia_physics' layer tests -->
```rust,ignore
let file = regia_physics::LayerFile::load("config/physics.ron".as_ref())?;
app.insert_resource(regia_physics::PhysicsLayers::from_file(&file)?);
```

Colliders store a layer's stable *id*, so a layer can be renamed freely, and **any** layer can be removed, the middle
ones included: the other layers keep their ids, so their colliders keep their layer (no renumbering, no scene
rewrite). A removed layer's id leaves a gap; a new layer takes one past the highest id in use (once id 31 is taken,
the lowest free id). Removal is refused with `layer_in_use` while anything names the layer's id: a `Collider` or
`CollisionLayer` in a saved level (`.level.ron`, `.level.d`), prefab (`.prefab.ron`), prefab variant
(`.variant.ron`), or level variant (`.levelvariant.ron`) under `assets/` (prefab instance/variant overrides,
added components, added children/entities and prefab-instance record edits included) or, for the agent method,
an entity of the open level, saved or not. The answer's `error.data.uses` lists them (`[{ file, entity, component }]`; `(open level)` for
unsaved entities). Move them to another layer (or delete them), save, and remove again. The section has a remove
button per layer (`Remove <name>`); it checks the saved files, and a removal the open level's entities still name is
rolled back when the shell records the undo step (a `layer_in_use` warning in the log). A scene that does not parse is
skipped with a warning. Variant references are checked directly, even when their base asset cannot be resolved.
Duplicate layer names in an existing config are refused as `physics_config_invalid`.

This is the project's one physics-layers editor (ADR-7267): `editor.project_settings_get` `pages.physics` is the
`editor.physics_layers_get` result.

## `editor.physics_layers_get`

```json
{}
→ { "path": "config/physics.ron", "exists": true, "max_layers": 32,
    "layers": ["world", "props"],
    "ids": [0, 1],
    "collides": [["world", "world"], ["world", "props"]],
    "queries": [["world", "world"], ["props", "world"]] }
```

`ids[i]` is the stable id of `layers[i]` (layers in id order; a removed layer leaves a gap, e.g. `[0, 2, 3]`).
Without the file it returns the engine default (one self-colliding `default` layer, id 0) with `exists: false`.

## `editor.physics_layers_edit`

```json
{ "edits": [
    { "op": "rename_layer", "from": "default", "to": "world" },
    { "op": "add_layer", "name": "props" },
    { "op": "set_collides", "a": "props", "b": "world", "on": true },
    { "op": "set_query", "from": "props", "seen": "world", "on": true } ] }
→ the editor.physics_layers_get result after the edits
```

Ops: `add_layer { name }` (a fresh id), `remove_layer { name }` (any layer nothing names; its pairs go too, the other
ids stay), `rename_layer { from, to }`
(pairs follow), `set_collides { a, b, on }` (symmetric), `set_query { from, seen, on }`. The batch applies in order,
all or nothing, and is validated the way the runtime builds the table; a refused batch writes nothing. An empty
`edits` array writes nothing and adds no undo step.

Error codes (in `error.data.code`):

| Code | When |
|---|---|
| `bad_physics_edit` | `edits` is not an array, an unknown `op`, a missing or mistyped field (`on` must be a boolean) |
| `bad_layer_name` | a name that is empty, longer than 64, has leading or trailing spaces, or a character other than letters, digits, `_`, `-`, `.` and inner spaces |
| `duplicate_layer` | adding or renaming to a name that exists |
| `unknown_layer` | a pair or op names a layer that does not exist |
| `layer_in_use` | removing a layer a saved level, prefab or variant under `assets/`, or an entity of the open level, still names (`data.uses`: `[{ file, entity, component }]`) |
| `too_many_layers` | a 33rd layer (or no free id) |
| `physics_config_invalid` | the existing file cannot be read, parsed or built (it is never overwritten) |
| `physics_config_write` | the file could not be written |
| `no_project` | no project is open |

Verify a change in a running game the way the runtime sees it: load the file as above and drop a body on one layer
onto a collider on the other (`crates/regia_editor/tests/physics_matrix.rs` does exactly this), or ask
`physics.raycast` from a layer.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.physics_layers_edit {"edits": [{}]}
editor.physics_layers_get
```
