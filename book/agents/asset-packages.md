# Asset packages: export with dependencies, import package

Spec addendum § 8.9, ADR-7788. A package is a folder: some assets of a project with every asset they use,
at the same project-relative paths (`assets/...`) and with their `.meta` sidecars (so asset ids stay), plus
the manifest `.regia_assetpkg.ron` v1 at the top (the format page is the repository's
`docs/formats/assetpkg-ron.md`). Another Regia project imports the folder.
A package can also be one archive file (`.fpak`, ADR-15234): the same files and manifest stored in the
engine's existing pack format, keyed by path, so an archive export imported elsewhere writes every file
byte for byte.

In the editor: an asset's context menu **Export with dependencies…** (with several assets selected,
**Export selection with dependencies…** in a selected row's menu or the selection bar) opens the export window:
the package's file tree, one include checkbox per file, then **Export to folder…** or **Export to archive…**.
The Content Browser toolbar's **Import package…** menu picks a **Package folder…** or a **Package archive…**
and opens the import window: each packaged file in its folder tree next to the project path it lands at, an
include checkbox, a path or id clash marked with a per-file choice (overwrite, skip, rename), and damaged files
marked (left out by default). Both windows read the package on a worker thread; the export or import itself runs
as the background job `package:<n>` (View ▸ Asset Jobs). Package import and export write files, not document
edits, so they are not on the undo stack; the window's checkboxes and choices are view state.

The dependency closure follows the references the project's text assets make: a RON asset (level, prefab,
material, ...) that names another asset's path (with or without `assets/`) or its asset id, and a `.gltf`'s
external buffers and images (`uri`). A longer path that merely contains an asset's path does not count.

## `editor.export_package`

Mutating (`Permission::Assets`). Params: `paths` (required, project-relative assets under `assets/`),
`dest` (required, an allowed request path outside the project: a missing or empty folder, or a missing file
ending `.fpak` for an archive), `exclude` (optional, closure paths to leave out; a root left out is not
exported, and leaving out every root is `pkg_bad_params`).

```json
{ "method": "editor.export_package", "params": { "paths": ["assets/props/crate.prefab.ron"], "dest": "/tmp/crate-package" } }
```

Returns `{ dest, archive, manifest: ".regia_assetpkg.ron", roots, assets: [{ path, id, bytes }] }`.

## `editor.import_package`

Mutating (`Permission::Assets`). Params: `package` (required, the package folder or `.fpak` archive),
`cook` (default `true`), `exclude` (optional, packaged paths to leave out), `choices` (optional, packaged path
→ `"overwrite"`, `"skip"` or `"rename"`), `on_clash` (optional, the choice for a clashing file `choices` does
not name; `"refuse"`, the default, keeps the whole-package refusal).

A file clashes when its path already exists (`kind: "path"`) or its id is already used by a project asset
(`kind: "id"`, `existing` names that asset). Overwrite replaces the file at the same path (`pkg_bad_choice`
when the id belongs to another project path); skip leaves it out; rename writes it at a free path
(`crate_2.glb`) and, when its id is in use, with a new id (references to it are not rewritten). The import
is refused as a whole, copying nothing, when a clash has no choice or an included file's length or hash does
not match the manifest (`damaged`). A failed write restores every file written so far.

```json
{ "method": "editor.import_package", "params": { "package": "/tmp/crate.fpak", "cook": false, "choices": { "assets/props/crate.glb": "skip" } } }
```

Returns `{ imported, refused, clashes: [{ path, kind, existing }], damaged, cooked, skipped: [{ path, reason }],
overwritten, renamed: [{ from, to, new_id }] }`; `reason` is `excluded` or `clash`.

## `editor.package_plan`

Read-only (`Permission::Assets`). What the import or export windows show, without writing anything. Pass
exactly one of `package` (an import plan of the package folder or archive into the open project) or `paths`
(an export plan: the dependency closure of those assets).

```json
{ "method": "editor.package_plan", "params": { "package": "/tmp/crate.fpak" } }
```

Returns `{ kind: "import", archive, roots, files: [{ path, dest, id, bytes, damaged, clashes: [{ kind, existing }] }] }`
or `{ kind: "export", files: [{ path, id, root }] }`.

## Errors

Errors carry `data.pkg_error`:

| Code | When |
|---|---|
| `pkg_bad_params` | `paths` empty or not strings, `dest` or `package` missing; `exclude` or `choices` names a path outside the closure or package, or `exclude` leaves out every root; `editor.package_plan` without exactly one of `package` and `paths` |
| `pkg_bad_choice` | `overwrite` chosen for a file whose id another project asset uses |
| `pkg_bad_archive` | a `.fpak` package does not open, or holds a path outside `assets/` and the manifest |
| `pkg_bad_path` | an export path, or a manifest entry, is not a plain path under `assets/` |
| `pkg_missing` | an export path does not exist |
| `pkg_dest_not_empty` | `dest` exists and is not empty, or the `.fpak` file exists |
| `pkg_bad_dest` | `dest` is inside the project |
| `pkg_no_manifest` | the package folder or archive has no readable `.regia_assetpkg.ron` |
| `pkg_bad_manifest` | the manifest does not parse (or has unknown fields) |
| `pkg_version` | the manifest's `format_version` is newer than this build reads |
| `pkg_too_large` | the manifest is larger than 16 MiB |
| `pkg_io` | a read, copy or write failed (an import removes what it had copied); the background job fails with it when its worker thread cannot start |
| `pkg_clash` | (the background job only) the package was refused; the job's error lists the first clash |

A path outside the agent's allowed roots answers `path_outside_project` before any of these.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.import_package {"package": "<package>"}
```
