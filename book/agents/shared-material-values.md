# Shared material values (agents)

Project-wide and level-scoped shared material parameter sets (`.matparams.ron`, `MAT-07`,
ADR-14897). A shared parameter set holds up to 64 named scalar, vector, or color entries that many
materials read through `Node::SharedParam` without duplicating per-instance parameters.

Editing a default value in the editor or updating a runtime entry from game code writes only the
changed slots into the renderer's shared uniform table (`@group(2) @binding(9)`, 16 KiB) on the
next frame, with zero shader recompilation, zero pipeline creation, and zero GPU uploads on steady
frames.

## Scopes

Each registered set carries a reset scope:

- `project` (default): one live copy per running game; runtime overrides persist across level
  reloads.
- `level`: runtime overrides reset back to the `.matparams.ron` asset defaults whenever a level
  loads or reloads (`LevelLoaded`). Levels can bind sets with the `LevelSharedParamSet` component.

## Binding limits

- Up to 64 entries per `.matparams.ron` set (`MAX_SHARED_PARAMS`).
- Up to 4 distinct shared parameter sets read by any single material graph
  (`MAX_SHARED_PARAM_SETS_PER_MATERIAL`). Reading a fifth set fails compile with a diagnostic
  naming the offending node.
- Shared values are visual-only; deterministic gameplay simulation never reads them back from the
  renderer.

## Runtime methods

These methods operate on the live `SharedMaterialValues` resource and `RuntimeRenderer` in both
standalone games and the editor.

### `render.shared_value_get`

Parameters:
- `set` (string, optional): registered set key (project-relative `.matparams.ron` path or set
  name). Omit to list all registered sets.
- `entry` (string, optional): entry name within `set`. Omit to list every entry in `set`.

Returns `{ sets?, set?, scope?, entry?, entries?, slot?, value?, default?, overridden?, upload_count }`.

```json
{ "method": "render.shared_value_get", "params": {} }
{ "method": "render.shared_value_get", "params": { "set": "assets/materials/weather.matparams.ron" } }
{ "method": "render.shared_value_get", "params": { "set": "assets/materials/weather.matparams.ron", "entry": "tint" } }
```

### `render.shared_value_set`

Parameters:
- `set` (string, required): registered set key.
- `entry` (string, required): entry name within the set.
- `value` (any, required): float, 2/3/4-element float array, or tagged `ParamValue` object
  (`{"Float": 0.5}`, `{"Color": [0.0, 1.0, 0.0]}`, `{"Vec2": [...]}`, `{"Vec3": [...]}`,
  `{"Vec4": [...]}`) matching the entry's declared type.

Returns `{ set, entry, before, after }`. Updates every reading material on the next rendered frame
without creating a pipeline.

```json
{
  "method": "render.shared_value_set",
  "params": {
    "set": "assets/materials/weather.matparams.ron",
    "entry": "tint",
    "value": [0.0, 1.0, 0.0]
  }
}
```

### `render.shared_value_reset`

Parameters:
- `set` (string, required): registered set key.

Resets every runtime override in `set` back to its declared asset defaults. Returns
`{ set, reset, entry_count }`.

```json
{
  "method": "render.shared_value_reset",
  "params": { "set": "assets/materials/weather.matparams.ron" }
}
```

## Editor methods

Every mutating editor call pushes one command onto the editor's single global undo stack
(`editor.undo` / `editor.redo`).

### `editor.shared_values_create`

Parameters:
- `path` (string, required): project-relative (`assets/...`) or absolute `.matparams.ron` path.
- `name` (string, optional): display name of the set.
- `description` (string, optional): short description.
- `entries` (array, optional): initial declarations `[{ name, value, category?, tooltip?, range? }]`.
- `scope` (string, optional): `"project"` (default) or `"level"`.

Creates the file atomically, opens it in `SharedValuesEditor`, and registers it live. Returns
`{ path, key, name, scope, entries, revision }`.

```json
{ "method": "editor.shared_values_create", "params": { "path": "assets/materials/weather.matparams.ron", "name": "Weather", "scope": "project" } }
```

### `editor.shared_values_open`

Parameters:
- `path` (string, required): project-relative or absolute `.matparams.ron` path.

Opens the set and registers it live. Returns `{ path, key, name, scope, entries, revision }`.

```json
{ "method": "editor.shared_values_open", "params": { "path": "assets/materials/weather.matparams.ron" } }
```

### `editor.shared_values_state`

Parameters:
- `ron` (boolean, optional): include serialized `.matparams.ron` text.

Returns `{ path, key, name, description, scope, dirty, revision, entries, ron? }`.

```json
{ "method": "editor.shared_values_state", "params": { "ron": true } }
```

### `editor.shared_values_edit`

Parameters:
- `op` (string, required): `"add"`, `"set_default"`, `"set_meta"`, `"rename"`, `"reorder"`,
  `"delete"`, or `"set_scope"`.
- `name` (string, optional): entry name (required by all ops except `set_scope`).
- `to` (string, optional): new entry name (`rename`).
- `value` (any, optional): default value (`add`, `set_default`).
- `category` (string, optional): editor grouping label (`add`, `set_meta`).
- `tooltip` (string, optional): editor tooltip (`add`, `set_meta`).
- `range` (object, optional): `{ min, max, step }` clamping range or `null` to clear (`add`,
  `set_meta`).
- `index` (integer, optional): target zero-based slot index (`reorder`).
- `scope` (string, optional): `"project"` or `"level"` (`set_scope`).
- `merge_key` (string, optional): coalescing undo key for continuous slider drags (`set_default`).

Behavior notes:
- `set_default` pushes the updated value live into `SharedMaterialValues` and `RuntimeRenderer`
  with zero material graph compiles.
- `rename` updates the entry in the set and rewrites every referencing `Node::SharedParam` across
  open material graph tabs and project `.matgraph.ron` files in one undoable command.
- `delete` removes the entry and converts every referencing `Node::SharedParam` into a constant
  node carrying the entry's last default value in one undoable command; undo restores both the
  entry and every `SharedParam` node.

Returns `{ op, key, scope, dirty, revision, updated_nodes?, converted_nodes?, entries }`.

```json
{ "method": "editor.shared_values_edit", "params": { "op": "add", "name": "tint", "value": [1.0, 1.0, 1.0], "category": "Weather" } }
{ "method": "editor.shared_values_edit", "params": { "op": "rename", "name": "tint", "to": "sky_tint" } }
```

### `editor.shared_values_save`

Parameters:
- `path` (string, optional): save-as path (defaults to the open set's path).

Writes the `.matparams.ron` file atomically. Returns `{ path, key, dirty }`.

```json
{ "method": "editor.shared_values_save", "params": {} }
```

### `editor.shared_value_refs`

Parameters:
- `set` (string, optional): project-relative or absolute `.matparams.ron` path (defaults to the
  open set).
- `entry` (string, optional): filter references to one entry name.

Scans open material graph tabs and project `.matgraph.ron` files (bounded by `SCAN_LIMIT`).
Returns `{ set, entry, count, references: [{ graph, path, node, set_alias, entry, ty, open_tab }] }`.

```json
{ "method": "editor.shared_value_refs", "params": { "set": "assets/materials/weather.matparams.ron", "entry": "sky_tint" } }
```

## Error codes

| Code | Meaning |
|---|---|
| `shared_value_unknown_set` | No registered shared material value set matches `set`. |
| `shared_value_unknown_entry` | The set has no entry matching `entry` or entry id. |
| `shared_value_type_mismatch` | The supplied value type does not match the entry's declared scalar/vector/color type. |
| `shared_value_non_finite` | A value component was `NaN` or infinite. |
| `shared_values_edit_refused` | An editor set edit failed validation (bad name, duplicate, full set, out-of-range default, or unknown entry). |
| `shared_values_save_failed` | Atomic write of `.matparams.ron` failed, or the file changed on disk since it was opened or saved (nothing is written; save to another `path` to keep the edits). |
| `shared_values_not_open` | No `.matparams.ron` asset is open in `SharedValuesEditor`. |

## Editor panel

The dock panel id is `shared_material_values`. It edits the open `.matparams.ron` set: the set
name and description, project or level scope, and one row per entry (name, type, default,
category, tooltip, minimum, maximum, step, order). Level scope is a runtime choice. The file
does not store it. A level-scoped set also has one level entity that names the set path.

Keyboard, when no text field has focus: Arrow Up and Arrow Down move the selected row. The
first Arrow Down with nothing selected selects the first row. Delete asks to remove the
selected entry. Escape closes that confirmation even while a text field has the keyboard.

Delete of an entry that no material reads removes it at once. Delete of an entry that
materials read opens a confirmation in the panel. Confirm converts those nodes to constants
that keep the last default, as one undo step. Cancel leaves the entry. The agent call
`editor.shared_values_edit` with `op: "delete"` removes the entry without that confirmation.

A slider or color edit of a default is one coalesced undo step. The merge key is
`shared-default:<entry>`. Releasing the pointer seals the step. The same edit writes the live
uniform table, so every material that reads the entry sees the new value without a graph
compile. The panel keeps entry names, text drafts, and the reference list between frames, and
copies them again only when that list or the names change. Header edits (name and description)
coalesce under the merge key `shared-header`.

Renaming an entry rewrites that name on every material that reads this set, in one undo step.
Readers store the name; there is no second id. A new name that is already an entry in the same
set is refused (`shared_values_edit_refused`) and no reader changes. A reader of a different
set keeps its name, whether that set resets with the project or with the level. Opening the
same set again does not drop the undo step: undo still restores the entry name and every
rewritten reader.

The material graph canvas draws a shared-value node: the set, the entry, a live swatch, and a
control that opens this panel. The inspector lists the sets the open graph reads. Content
Browser creates a `.matparams.ron` (`shared_material_values`) and opens one into this panel.
The material filter includes that suffix. The shared-value node is found by the words
"Shared value" in the node search. It is not in the default node palette; the graph's
"Shared value" action adds one.
