# Missing references on open (`editor.missing_references`)

Opening a level or a prefab whose references name files that are not in the project opens the
**Missing references** dialog (ADR-13301). It lists each missing reference once, with its kind and
the entities that hold it, and offers:

- **Fix**: the asset picked in the list below the rows replaces the selected reference;
- **Fix all of this kind**: the same pick replaces every listed reference of the selected row's kind;
- **Open anyway**: the dialog closes, the document stays open with each missing asset drawn as
  the loader's placeholder, and the list goes to the log.

The dialog opens from every open a person or an agent starts: a double click in the Content
Browser, a level dropped on the viewport, File ▸ Recent, the level switch after the Save all
dialog, `editor.open_asset`, `editor.open_level` and `editor.open_prefab`. A reload after a file
change (a Fix, an undo, an edit in another program) does not open it again.

What counts as a reference:

- a string whose text is an asset id reference `asset:<id>` that no `.meta` under `assets/`
  carries; in a prefab instance's `prefab` field its kind is `prefab`, elsewhere `asset`;
- a string that reads as a project path to an asset (a relative path whose extension is an asset
  type the content search knows, or a `.ron` document) that exists neither under the project root
  nor under `assets/`. The two spellings of one file (`assets/meshes/x.gltf` and `meshes/x.gltf`)
  are one row, listed with the `assets/` prefix; its kind is the search type (`mesh`, `texture`, …)
  or, for other files, the compound suffix (`.anim.ron`, `.cue.ron`, …).

Map keys (component type names) and the `guid`, `parent` and `name` fields are never references.
The owner of a reference is the `name` of the entity whose fields hold it (its `guid` when it has
no name), or the document itself for a level setting.

**Fix** goes through the Content Browser's retarget step (`editor.retarget_references`): every
project text asset that names the missing reference is rewritten, not only the open document, and
the whole Fix (or Fix all) is **one** undo step. The open level or prefab reloads from the
rewritten file. A path reference takes an existing asset of its own kind; an `asset:<id>`
reference takes an asset with a `.meta` (a prefab or variant for a prefab instance), whose id
replaces the old one.

## `editor.missing_references`

Read-only (`Permission::Read`). Params:

- `path` (optional): a level or prefab (project-relative) to scan without opening it; the answer
  then has `dialog: false`. Omitted, the answer describes the open dialog.

```json
{ "method": "editor.missing_references", "params": {} }
```

```json
{
  "dialog": true,
  "file": "assets/levels/yard.level.ron",
  "prefab": false,
  "missing": [
    { "reference": "assets/meshes/gone.gltf", "kind": "mesh", "owners": ["Crate A", "Crate B"] },
    { "reference": "asset:0b9e2f6a-1e42-4c11-8d5a-3c2f7e10d0aa", "kind": "prefab", "owners": ["Lamp"] }
  ]
}
```

With no dialog open and no `path`: `{ "dialog": false, "file": null, "prefab": false, "missing": [] }`.

## `editor.missing_references_fix`

Mutating (`Permission::Assets`). The dialog's **Fix**, or **Fix all of this kind** with `all`.
Params:

- `from` (required): a missing reference of the open dialog, as listed (a bare path without the
  `assets/` prefix also matches);
- `to` (required): the replacement asset (project-relative, under `assets/`);
- `all` (optional, default `false`): give every listed reference of `from`'s kind the same pick.

```json
{ "method": "editor.missing_references_fix", "params": { "from": "assets/meshes/gone.gltf", "to": "assets/meshes/crate.gltf", "all": true } }
```

```json
{ "fixed": ["assets/meshes/gone.gltf", "assets/meshes/lost.gltf"], "rewritten": ["assets/levels/yard.level.ron"], "remaining": 1, "closed": false }
```

`fixed` lists the references pointed elsewhere, `rewritten` the files whose text changed,
`remaining` how many missing references the document still has; the dialog closes (`closed`)
when none remain. `editor.undo` reverts the whole call in one step.

## `editor.missing_references_open_anyway`

The dialog's **Open anyway** (`Permission::EditScene`; it changes no file). Closes the dialog and
writes one warning line per missing reference to the log.

```json
{ "method": "editor.missing_references_open_anyway", "params": {} }
```

```json
{ "file": "assets/levels/yard.level.ron", "logged": ["asset:0b9e2f6a-1e42-4c11-8d5a-3c2f7e10d0aa"] }
```

## Errors

Refusals are `F0002` (`invalid_params`) with `data.reason`:

| `data.reason` | When |
|---|---|
| `missing_refs_no_dialog` | Fix or Open anyway with no dialog open |
| `missing_refs_unknown_reference` | `from` is not a row of the open dialog |
| `missing_refs_kind_mismatch` | `to` is not of the row's kind (a prefab instance's id needs a `.prefab.ron` or `.variant.ron`) |
| `missing_refs_unsaved` | the document has unsaved edits (save or undo them first; a reload would drop them) |
| `missing_refs_prefab_in_place` | the prefab is open in place inside a level; open it on its own to fix it |
| `missing_refs_unreadable` | `editor.missing_references { path }` names a file that is not RON |
| `project_not_open` | no project is open |
| `path_outside_project` | `path` or `to` is outside `assets/` |
| `retarget_target_missing`, `retarget_target_no_id`, `retarget_nothing`, `retarget_write_failed` | the retarget step's refusals (`book/agents/content-browser.md`) |

A `path` that does not exist is `F0003` (`not_found`).

## The dialog

The dialog is keyboard reachable: Tab moves through the rows, the **Filter** field (focused when
the dialog opens), the replacement list and the buttons. With a missing-reference row focused,
Up and Down move focus (scrolling off-screen rows into view), and Enter or Space selects that
reference. Elsewhere, Up and Down move the picked replacement and Enter is **Fix**. Escape is
**Open anyway**. The replacement list offers assets with the missing
file's name first, then every asset of the row's kind, and draws at most 400 at once (the filter
narrows the rest).

Known limits: a Fix rewrites every project file that names the reference, like the retarget step
it uses. A prefab open in place inside a level is refused; open it on its own to fix it.
