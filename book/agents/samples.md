# Samples browser (agents)

**Help ▸ Samples…** (palette: `help.samples`) lists the starting points that ship with the editor and copies one
into a folder you choose. It works offline: every template is built from sources bundled in the editor, and the
samples and extension examples come from the engine checkout the editor runs from (`REGIA_ENGINE_DIR`, or the
checkout around the executable; ADR-10544). Without a checkout (an installed or downloaded editor) only the project
templates are listed, and a template's copy pins the published engine: every engine dependency is the public
repository at the tag the editor was released with (`git:<repository>#2026.12.24` for a weekly, `#v<version>` for a
build without a release tag; ADR-16875), the source `regia new` pins outside a checkout, and no `Cargo.lock` is seeded (ADR-13129). The same holds for New Project in the project browser and for
`editor.new_project`. Set `REGIA_ENGINE_DIR` to an engine checkout to list its samples and point new projects at it.

A copy never edits the sample in place. **Open** copies the selected entry into `<folder>/<name>` and, when the copy
is a project (it has a project manifest), opens the copy as the editor's project.

## What is listed

| Kind | Id | Source | Description |
|---|---|---|---|
| `template` | `template/<id>` | `blank`, `first_person`, `third_person`, `top_down`, `net_game` | built into the editor |
| `sample` | `sample/<dir>` | `samples/<dir>/` of the checkout | `[package] description` of its `Cargo.toml`, else the first paragraph of `README.md` |
| `extension` | `extension/<id>` | `extensions/<id>/` of the checkout | `name` and `description` of its `regia-plugin.toml` |
| `extension_sample` | `extension_sample/<extension>/<dir>` | `<extension>/samples/<dir>/` of a loaded extension | first paragraph of `<dir>/README.md` |

A picture named `preview.png` in a sample's folder is its preview; without one the row shows the name's initial.
The `quick` template is not offered: it is one crate with no game library, which Play in the editor needs (ADR-13129);
use `regia new --template quick`.

A copy leaves out `target/`, `.git/`, `Saved/` and the editor's per-project state folder, and skips symbolic links.
A sample that uses the engine workspace's shared dependencies (`version.workspace = true`, `regia = { workspace = true }`,
`[lints] workspace = true`) gets those resolved in the copy: the `Cargo.toml` files of the copy take the workspace's
values and point the engine crates at the checkout by absolute path, so the copy builds on its own wherever the checkout
exists. Comments in a rewritten manifest are not kept. If the rewrite fails the copy keeps its manifests as they were
(it still opens for editing assets and levels) and the editor log says why.

## Extension samples

An extension bundles samples by putting folders under `samples/` next to its manifest. No manifest field is needed.
The Extensions panel lists them under the selected extension, each with an **Open sample** button that copies the
sample into the folder named in **Copy into** (the Samples window shares that folder).

## `editor.samples { action, id?, parent?, name?, open?, extension? }`

```json
{"method": "editor.samples", "params": {"action": "list"}}
{"method": "editor.samples", "params": {"action": "create", "id": "template/third_person", "parent": "/home/me/games", "name": "forest", "open": true}}
```

`action: "list"` answers `{ samples: [{ id, kind, name, description, project, preview, extension }], engine_checkout }`
(`extension` names the extension that bundles an `extension_sample`; `extension: "<id>"` as a parameter lists only that
extension's samples). `action: "create"` needs `id` and `parent` (made when missing), takes `name` (the new folder's
name; the project name for a template; default the sample's own name) and `open`, and answers
`{ root, project, opened, warning }`.

Error codes (lowercase `data.reason`): `unknown_sample` (not in the list), `sample_name_invalid` (empty, a separator, a
leading dot, padding), `sample_destination_exists` (the folder exists and is not empty), `sample_destination_inside_source`
(the chosen folder is inside the sample), `sample_source_missing` (the sample's folder is gone), `sample_copy_failed` (a
write failed; what was written is removed), `sample_template_failed`, `sample_open_failed` (the copy was made but did not
open; it stays). A missing or non-string parameter is `invalid_params`.

## Keyboard

Every control is a focusable widget, so Tab reaches all of them. Up and Down move the selection, Enter in the Folder or
Name field is **Open**, and the palette command `help.samples` opens the window. **Browse…** opens an OS folder dialog;
an agent passes `parent` instead. Everything scales with Preferences ▸ Appearance ▸ UI scale and takes its colors from
the theme.

## Project thumbnails

Closing the editor (window close, Save and exit, `quit.request`) and **Save all** save the main viewport's last presented
Lit perspective frame as the project's picture (`project_thumbnail.png` under the project's `.regia/` folder, 128 px box;
one GPU readback, no renderer is built, ADR-8886). The project browser's rows show it (`editor.recent_projects`'
`thumbnail`) unless the project has an `icon`. When no viewport frame was presented this session (a headless run, the
CPU pane path), **Save all** renders the perspective view in its game look instead, and a close does so only when the
project has no picture yet, so a close never waits for a render after the first. A folder without `Regia.toml` is not
a project: nothing is written into it. Without a render device nothing is saved and the close is not held up.
