# Create prefab from selection

The Outliner's row menu **Create prefab from selection…** turns entities of the open level into a
prefab: their subtrees are written to a new `.prefab.ron` at the current scene format version, and
they are replaced by one linked instance of it, every entity at the same world transform. An agent
does the same with `editor.create_prefab`. Both paths call `regia_editor::prefab_create::create_prefab`,
so the edit is **one entry** on the editor's undo stack (`editor.undo` / `editor.redo`). Spec 19 § 2
Outliner, ADR-5615 § 2, ADR-7468.

## `editor.create_prefab`

Params: `entities` (entity ids; absent = the editor selection), `path` (required: the new file,
project-relative under `assets/`, the `assets/` prefix optional, ending in `.prefab.ron`).

Returns `{ path, asset, instance, entities, replaced, undo_depth, retargeted }`: the project-relative file, the
prefab's asset id (its new `.meta`), the instance (the entity that carries `PrefabInstance`; it becomes
the selection), how many entity records the file holds, the top-level entities it replaced, the
undo depth afterwards, and how many entity references moved to the instance (below).

```json
{ "method": "editor.create_prefab", "params": { "entities": [4294967301], "path": "props/crate.prefab.ron" } }
```

### Which entity is the prefab's root

- **One top-level entity** (an entity whose ancestor is also given travels with that ancestor): it is
  the prefab's root. Its record keeps its components with an identity `Transform`; the instance takes
  the entity's local `Transform` and its place under the entity's parent.
- **Several**: a new root entity named after the file (`crate.prefab.ron` → `crate`) is the prefab's
  root, the members hang under it with their transforms relative to the centroid of their world
  positions, and the instance sits at that centroid under the members' common parent (the scene root
  when they differ), like Outliner ▸ Group.

The members' scene guids become the prefab's local ids. A prefab instance inside the selection (its
root selected) stays a nested instance in the new file. Instances of the new prefab respawn from the
file like any other (`editor.open_prefab` edits it, live reload updates them).

### Entity references

A component field that holds an entity (a joint's `connected`, a chase camera's `target`, a field set with the
Inspector's entity eyedropper) and named one of the members, from an entity outside the selection or from another
member, names the instance's entity for that member afterwards (ADR-8593). A member's reference to an entity outside
the selection is kept. Undo points the references back at the restored members and redo at the new instance again.
Scene files store entity fields as raw ids, so the references inside the written `.prefab.ron` hold for this
session only (as in level files).

### Sequence bindings by guid

A sequence binding that names a member by guid (`Binding::Guid`, the member's scene guid) names the guid of that
member's entity in the instance afterwards: the instance-derived guid, which the saved instance spawns again when the
level loads, so the binding survives save and reload (ADR-13419, closing the guid half of KI-ED-032). The rewrite
covers every open binding table and the project's other files that hold the RON form `Guid("...")`: other
`*.level.ron` files, `*.ron` under a `*.level.d` layer folder, and `*.render_job.ron` (the same file set as
`editor.seq_binding_edit` op `rewrite_guid`, [Sequence curves panel](seq-curve-panel.md)). The open levels' own files
are not opened: the next level save writes them from the rewritten tables. A binding to an entity outside the selection
is kept. The rewrite is part of the Create prefab undo step: undo puts the old guids back in the tables and the old
bytes back in the files, redo rewrites them again. A file that would change and is read-only (or cannot be read or
written) refuses the whole create with `prefab_create_refs_io`: the selection is back as it was, nothing in the
binding files changed, and the written `.prefab.ron` stays.

### Undo

Undo despawns the instance and brings the original entities back with their guids, parents, level and
place among their siblings, so a level saved after the undo is byte-identical to one saved before the
create. Redo places the same instance again. The written `.prefab.ron` and its `.meta` stay on disk
(an undo does not delete files).

### Refusals

Nothing is written or replaced. `data.reason` names the cause:

| `data.reason` | Meaning |
|---|---|
| `path_outside_project` | `path` is absolute, has `..`, a drive or UNC prefix, or leads out of the project through a symlink (ADR-1816). |
| `prefab_create_bad_path` | The file name does not end in `.prefab.ron`, has nothing before it, or names a `.variant` file. |
| `prefab_create_exists` | A file (or its `.meta`) already exists at `path`. |
| `prefab_create_internal` | A given entity lives inside another prefab instance (it has `PrefabLink`): select that instance's root, or call `editor.prefab_break_link` first. |
| `prefab_create_busy` | Prefab edit mode or play-in-editor is running. |
| `prefab_create_io` | Writing the file or its `.meta` failed. |
| `prefab_create_scene` | The selection did not snapshot, bake or instantiate as a prefab. |
| `prefab_create_refs_io` | A project file that binds a member by guid would change and is read-only, cannot be read, or failed to write (the message names it). The create is undone; the `.prefab.ron` stays. |
| `hierarchy_no_entities`, `hierarchy_entity_missing`, `hierarchy_entity_internal`, `hierarchy_feed_owned`, `hierarchy_cycle`, `hierarchy_no_guid` | The [hierarchy edits](hierarchy.md)' own refusals (also in `data.hierarchy_error`). |

## In the editor

Right-click a row (the selection when the row is part of it) ▸ **Create prefab from selection…**. The
dialog offers `assets/prefabs/<name>.prefab.ron` after the first entity's name; edit it and press
**Create prefab**. A refusal shows under the field with its reason; **Cancel** closes the dialog.
`editor.actions { panel: "outliner" }` lists both controls with `editor.create_prefab` as their agent
path.

Tests: `cargo test -p regia_editor --lib prefab_create` (`created_prefab_loads_back_through_the_runtime_loader`,
`level_resaves_with_the_link_and_undo_restores_its_bytes`, `several_entities_get_a_new_root_at_their_centroid`,
`refusals_write_nothing`, `create_prefab_through_the_agent_method`,
`entity_references_follow_the_members_through_create_undo_and_redo`,
`create_prefab_moves_guid_bindings_to_the_instance_and_they_survive_reload`,
`a_read_only_guid_binding_file_rolls_back_create_without_an_undo_entry`).

## The prefab a model import generates (read-only)

Every model import (`.glb`, `.gltf`, `.fbx`, `.obj`, `.ply`, `.stl`, `.usd`, `.usda`, `.usdc`, `.usdz`) writes a
`prefab/model` sub-asset beside the `model` sub-asset: the read-only prefab of that model
([format](../../docs/formats/model-prefab.md), P-166, ADR-10191 (5), ADR-13582). It instantiates as one root entity
named for the source's stem with an identity `Transform` and a `MeshSource` that draws the whole model, as the model
does when it is dropped into a level.

`editor.open_prefab { path }` with a model source as `path` opens that prefab in prefab edit mode, **read-only**:
`editor.prefab_mode` answers `read_only: true`, the prefab is never dirty, `editor.save_prefab` is refused with
`data.reason` `prefab_read_only` and `editor.close_prefab { save: true }` closes without writing. The source must have
been imported (its `.meta` exists); the prefab's id is the `.meta`'s `prefab/model` entry, else the id the import
derives for it.

## `editor.prefab_from_model`

Create prefab from: writes the scene the read-only prefab instantiates as a new, editable `.prefab.ron` with its own
`.meta` id and a fresh root guid. The open level is not changed.

Params: `source` (required: the project-relative model source under `assets/`, already imported), `path` (the new
file under `assets/`, ending in `.prefab.ron`; default `assets/prefabs/<stem>.prefab.ron`), `open` (default `false`:
`true` also opens the new prefab in prefab edit mode, closing the read-only one first when it is open).

Returns `{ path, asset, root, opened }`: the project-relative file, the new prefab's asset id, its root entity's guid,
and whether it was opened.

```json
{ "method": "editor.prefab_from_model", "params": { "source": "assets/models/crate.glb", "open": true } }
```

Refusals write nothing (`invalid_params`); `data.reason` names the cause:

| `data.reason` | Meaning |
|---|---|
| `path_outside_project` | `source` or `path` is absolute, has `..`, or leads out of the project (ADR-1816). |
| `prefab_from_model_bad_source` | `source` is not a model source, or was never imported (no `.meta`). |
| `prefab_from_model_bad_path` | `path` does not end in `.prefab.ron`. |
| `prefab_from_model_exists` | A file (or its `.meta`) already exists at `path`. |
| `prefab_from_model_io` | Writing the file or its `.meta`, or opening it (`open: true`), failed. |

### Model prefabs in the editor

The Content Browser's context menu on a model source has **Open generated prefab** (`editor.open_prefab`) and
**Create prefab from model** (`editor.prefab_from_model`). While the read-only prefab is open, the prefab bar says it
is read-only and has **Close** (`editor.close_prefab`) and **Create prefab from**, which also opens the copy in place
of the read-only prefab. Both menu and bar write to the first free `assets/prefabs/<stem>.prefab.ron`,
`<stem>_2.prefab.ron`, … (a path whose file or `.meta` exists is taken). `editor.actions { panel: "content_browser" }` and `{ panel: "shell.prefab" }` list them.

Tests: `cargo test -p regia_editor --lib model_prefab` (`the_generated_scene_draws_the_whole_model`, `the_free_path_skips_taken_files_and_orphan_metas`,
`the_prefab_id_is_the_meta_entry_else_the_derived_one`, `the_generated_prefab_opens_read_only_and_never_saves`,
`the_banner_create_opens_an_editable_copy`, `create_prefab_from_writes_an_editable_prefab`),
`cargo test -p regia_editor --test agent_parity_shell`.
