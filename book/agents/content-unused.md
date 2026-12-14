# Unused and recently opened assets (`editor.content_unused`, `editor.content_recent`)

The Content Browser's Filter menu has two state chips for cleanup work (ADR-12785):

- **Unused** (`is:unused`): assets nothing references that are not an entry level or a package root. The answer is
  the orphan validator's (`orphaned_assets`, see [Asset validators](asset-validators.md)), run with the project's
  `config/validation.ron`, so the chip and a validator run never disagree. Roots are the project's scene assets, the
  UI layouts tagged as roots and the `roots` globs of the validation file; references follow the asset registry's
  dependency lists. The run happens on a worker thread; the browser shows "Finding unused assets…" until it
  finishes and runs again only when the content index or the asset registry changes.
- **Recently opened** (`is:recent`): the last 20 assets opened this session (from the browser or through
  `editor.open_asset`), newest first. It is view state: not saved, not on the undo stack.

With the Unused chip on, a bar under the list offers **Delete unused… (N)**, counting the rows in view that are
unused. It asks first: a window lists the paths (the first 50, then how many more), **Delete** deletes the assets
and their `.meta` files, **Cancel** or Escape closes it. The delete is one undo step ("Delete N unused assets");
undo puts every file back with its bytes. A file that cannot be read or deleted stops the whole delete and puts back
what was already deleted.

When the validator cannot judge (the project has no roots, or `config/validation.ron` does not parse), the chip
lists nothing and the bar says why (`not_validated`).

## `editor.content_unused`

Mutating (permission `assets`). Params:

- `folder` (optional): only assets under this folder, such as `assets/props`;
- `delete` (optional, default false): delete the listed assets and their `.meta` files in one undo step;
- `confirm` (optional, default false): required with `delete`. Without it the call deletes nothing and answers
  `needs_confirmation: true`.

The call waits for the worker, so its answer is the current one.

```json
{ "method": "editor.content_unused", "params": { "folder": "assets/props" } }
{ "method": "editor.content_unused", "params": { "delete": true, "confirm": true } }
```

Returns `paths` (project-relative, sorted), `count`, `validator` (`"orphaned_assets"`), `not_validated` (null, or why
nothing could be judged), `runs` (validator runs so far; a repeat call with nothing changed does not run again), and
with `delete`: `needs_confirmation`, `deleted` (the paths removed) and `undo` (the undo step's description). Then
`editor.undo` restores the files and `editor.redo` deletes them again.

Errors (`data.code`): `unused_no_project` (no project open), `unused_nothing` (nothing to delete),
`unused_too_many` (more than 2000 assets in one delete), `unused_read_failed` (a file could not be read before the
delete), `unused_delete_failed` (a file could not be deleted; the files already deleted are restored).

The same set filters the browser: `editor.content_filter { "states": ["unused"] }` or the search word `is:unused` in
`editor.content_index`.

## `editor.content_recent`

Read-only, no params. Returns `paths` (newest first) and `limit` (20). `editor.content_filter { "states":
["recent"] }` or `is:recent` filters the browser to them.

## Verify

`cargo test -p regia_editor --test content_unused`: `unused_filter_matches_the_orphan_validator`,
`delete_unused_confirms_and_undoes_in_one_step`, `recent_filter_lists_the_last_opened_assets`.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
editor.content_recent
```
