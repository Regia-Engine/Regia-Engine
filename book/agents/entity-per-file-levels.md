# Entity-per-file levels

ADR-14901, ADR-15014. Code: `regia_editor::level_storage`, `regia_scene::level_dir`, `regia_editor::vcs`.
Format: `level-dir` v2 (`docs/formats/level-dir.md`, ADR-14432). Spec: `docs/specs/37-per-entity-levels-layers-instances.md` § 3.

A level directory (`<name>.level.d/`) stores each placed entity in its own `.entity.ron` file under
`entities/<shard>/`, so two authors editing different entities touch different files and git merges
without conflict. With **readable entity names** (`EntityNaming::Readable`), each file is named
`<slug>-<32hex>.entity.ron` (falling back to `<32hex>.entity.ron` for unnamed entities), so `git status`
and the Revision Control panel name the changed entities directly.

## Storage modes

| Mode | On-disk layout | Entity file name |
|---|---|---|
| `file` | `<name>.level.ron` | Single file for the whole level |
| `dir_readable` | `<name>.level.d/` (`entity_naming: Readable`) | `entities/<2hex>/<slug>-<32hex>.entity.ron` |
| `dir_guid` | `<name>.level.d/` (`entity_naming: Guid`) | `entities/<2hex>/<32hex>.entity.ron` |

- **Default preference:** `vcs.level_entity_files` (`file`, `dir_readable`, or `dir_guid`; default
  `file`). New `.level.d/` directories saved by the editor inherit the naming policy of this
  preference. Existing directories always preserve the `entity_naming` stored in their `level.ron`.
- **Byte-for-byte round trips:** saving an unchanged `.level.d/` touches zero files; converting
  `dir_readable -> file -> dir_readable` reproduces identical bytes for every entity file and
  `level.ron`.
- **Per-entity revision state:** when the open level is a `.level.d/` directory, the Outliner's
  Revision column reads the git status of each entity's own `.entity.ron` file (cached per VCS poll
  with no per-frame disk scan), so untouched entities stay clean while edited entities show their
  status.
- **Metadata sidecars:** converting between `.level.ron` and `.level.d/` moves `<name>.level.ron.meta`
  to `<name>.level.d.meta` (and back), keeping the level's asset GUID intact.
- **Layer files:** converting between the two forms folds the level's `<name>.<layer>.layer.ron` files
  into the output and removes them; they are listed in `deleted`.

## `editor.level_storage`

Inspects a level's storage layout, entity naming policy, editor dirty set, and per-entity git changes.
Read-only (`Read` permission).

```json
{ "method": "editor.level_storage", "params": { "path": "assets/levels/arena.level.d", "refresh_vcs": true } }
```

| Param | Type | Required | Meaning |
|---|---|---|---|
| `path` | string | no | Project-relative level path (`.level.ron` or `.level.d`); omit to inspect the open level. |
| `refresh_vcs` | boolean | no | Run `git status` synchronously before building `changed_entities` (default `false`: read cached status). |

Result:

```json
{
  "path": "assets/levels/arena.level.d",
  "form": "dir",
  "entity_naming": "readable",
  "mode": "dir_readable",
  "default_mode": "dir_readable",
  "entities": 2,
  "files": 3,
  "header_dirty": false,
  "dirty_entities": [],
  "header_changed_in_vcs": false,
  "changed_entities": [
    {
      "path": "assets/levels/arena.level.d/entities/ab/guard_tower_1-ab120000000000000000000000000001.entity.ron",
      "orig_path": null,
      "level_dir": "assets/levels/arena.level.d",
      "guid": "ab120000-0000-0000-0000-000000000001",
      "slug": "guard_tower_1",
      "entity_name": "Guard Tower #1",
      "state": "modified",
      "staged": "unmodified",
      "unstaged": "modified"
    }
  ]
}
```

## `editor.level_storage_set`

Converts a saved level between `file`, `dir_readable`, and `dir_guid` losslessly (`Assets` permission).
Refuses levels with unsaved editor changes (`level_dirty`) so in-memory edits are never lost. When the
converted level is the open level, updates its open path, restarts dirty tracking, invalidates the
Content Browser index, and queues a VCS refresh. Not an undo step (storage layout is a file-format
setting, not a scene edit).

```json
{ "method": "editor.level_storage_set", "params": { "mode": "dir_readable", "path": "assets/levels/arena.level.ron", "set_default": true } }
```

| Param | Type | Required | Meaning |
|---|---|---|---|
| `mode` | string | yes | Target storage layout: `file`, `dir_readable`, or `dir_guid`. |
| `path` | string | no | Project-relative level path (`.level.ron` or `.level.d`); omit to convert the open level. |
| `set_default` | boolean | no | Also set the `vcs.level_entity_files` preference to `mode` (default `false`). |

Result: `{ path, form, entity_naming, mode, default_mode, changed, written, deleted, unchanged }`.

## Errors

| Code | When |
|---|---|
| `no_project` | No project is open in the editor. |
| `no_open_level` | `path` was omitted and no level is open. |
| `level_untitled` | `path` was omitted and the open level has never been saved. |
| `level_dirty` | `editor.level_storage_set` on a level with unsaved editor edits; save first. |
| `prefab_open` | A prefab is open in isolated prefab edit mode; close it before converting the level. |
| `prefab_in_place` | A prefab is open in place; close it before converting the level. |
| `level_not_found` | Neither `<stem>.level.ron` nor `<stem>.level.d/` exists at `path`. |
| `ambiguous_level_form` | Both `<stem>.level.ron` and `<stem>.level.d/` exist on disk; remove one first. |
| `invalid_mode` | `mode` is missing or not one of `file`, `dir_readable`, `dir_guid`, or an optional parameter has the wrong type. |
| `path_outside_project` | `path` is absolute, uses `..`, or escapes the project root through a symlink. |
| `level_io_error` | Reading, writing, or moving files failed; the source form is left untouched on write failure. |
| `locked_by_other` | Another user holds a git LFS lock on the level path or, for a conversion, on a file inside the level folder. |

## Editor UI and accessibility

- **World Settings → Level storage (`regia_editor::level_storage::level_storage_row`):** switches the open level between `Single file (.level.ron)`, `One file per entity (readable names)`, and `One file per entity (GUID names)` through `convert_level_storage` (same path as `editor.level_storage_set`). Layout state is cached per open-level path and storage revision with zero per-frame disk I/O. Converting a level with unsaved edits shows an inline confirmation offering **Save and convert** (`editor.save_level` followed by `editor.level_storage_set`) or **Cancel** without touching the undo stack for the layout change itself.
- **Editor Preferences → Revision control → Default level storage:** exposes `vcs.level_entity_files` with localized readable labels (`Single file (.level.ron)`, `One file per entity (readable names)`, `One file per entity (GUID names)`), matching `editor.prefs_set`.
- **File → Save level as…:** pre-fills `untitled.level.d` when `vcs.level_entity_files` is `dir_readable` or `dir_guid` (and `untitled.level.ron` when `file`); explicit `.level.ron` paths remain honored.
- **Content Browser context menu (`.level.ron`):** offers **Convert to one file per entity** (`editor.level_storage_set { mode: "dir_readable" }`).
- **Revision Control panel (`regia_editor::vcs::panel`):** displays changed `.entity.ron` rows as `<entity name> (<level>)` (using live entity names cached once per VCS poll, falling back to the readable filename slug or short GUID, with the short GUID and full file path on hover) and `Level header (<level>)` for `<level>.level.d/level.ron`. Stage, Unstage, Discard, and Diff operate on the underlying file path. Both Staged and Changes lists are virtualized (`ScrollArea::show_rows`) so per-frame cost stays bounded on large entity change lists.
- **Outliner Revision column:** shows each entity's own `.entity.ron` revision state and displays an entity-file tooltip (`Saved in entity file: <state>`) for `.level.d/` levels.
- **Keyboard and accessibility:** every control is reachable with `Tab`/`Enter`/`Space`, carries a localized `tr!` string and AccessKit name, uses theme tokens only, and scales with `appearance.ui_scale`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.level_storage {"refresh_vcs": true}
editor.level_storage_set {"mode": "dir_readable", "set_default": true}
```
