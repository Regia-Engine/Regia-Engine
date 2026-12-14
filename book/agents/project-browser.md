# Project browser: tags, thumbnails, search (agents)

The project browser is the editor's start page when no project is open (spec 19 § 6). Each recent project is a row:
a thumbnail, its name, its path (the button that opens it), when it was last opened, the engine version that opened
it, and its tags. A search box and tag chips filter the list. ADR-7856. A project whose folder has gone stays listed,
marked Missing, until it is removed; pinned projects are listed first (ADR-13622).

## What the editor stores

`recent_projects.txt` keeps the list of paths, unchanged. Everything else is in a sidecar next to it,
`recent_projects_meta.ron`, version 1, keyed by project path:

```ron
(
    version: 1,
    projects: {
        "/home/me/games/forest": (tags: ["demo", "mobile"], last_opened: 1763200000, engine_version: "0.2.23", pinned: true),
    },
)
```

Tags are lowercase, have no spaces (a space becomes `-`), no comma and no colon, at most 32 characters, at most 16 per
project. A missing sidecar reads as empty. A sidecar with a newer `version` is read as empty and never
overwritten (`recent_meta_unsupported`). Removing a project from the list drops its sidecar entry too.
A sidecar that exists but cannot be read or does not parse (torn by a crash, or a typo from a hand edit) is shown as
no tags and is never overwritten either: opening a project leaves it alone, and a tag edit or Remove from list is
refused with `recent_meta_unreadable` (the recent list is not changed) until the file is fixed or deleted.
`pinned` is written only for a pinned project; a file without it reads as unpinned.

## Missing and pinned projects

The list keeps the 12 most recently opened unpinned projects plus every pinned one. A project whose folder is gone (or
no longer holds a project manifest) stays on the list and its row says **Missing**: its path button is disabled and
Enter does not open it. **Remove missing projects**, shown above the list while any project is missing, takes all of
them off; Remove from list works on one. **Pin** on a row lists the project above the unpinned ones, newest first in
each group, and opening other projects never pushes it off the list; **Unpin** puts it back by date. Pins live in the
sidecar, so they persist across sessions.

## Quick settings

Before any project opens, the browser's collapsible **Quick settings** section offers the editor language
(`appearance.language`), theme (`appearance.theme`), UI scale (`appearance.ui_scale`: 100, 125, 150 or 200 %) and
default layout (`layout.restore`: Saved layout or Built-in layout). Every choice writes the preference through
`EditorPreferences::set`, persists the user preferences file and applies in the same frame, without touching the undo
stack. On a first run (no preferences file yet) the section starts open; once a preferences file exists it starts
folded. Every control has a spoken name. Agents write the same keys through `editor.prefs_set`.

## Thumbnails

A row shows, first match wins: the manifest's `[project] icon = "<path under the project>"`, `icon.png` at the project
root, then the last viewport capture saved under the project's `.regia/` folder (`project_thumbnail.png`, 128 px box,
aspect kept). A path that leaves the project is ignored. With none, the row shows the project's initial.

## Search and filters

Words match the name or the path (case-insensitive, every word must match). `tag:name` terms require that tag. The
chips under the box add tags the same way; a project must hold every chosen tag.

## `editor.recent_projects { query?, tag? }`

```json
{"method": "editor.recent_projects", "params": {"query": "tag:mobile forest"}}
```

Answers `{ projects: [paths], entries: [{ path, name, tags, last_opened, engine_version, thumbnail, missing, pinned }],
tags: [every tag in use] }`, pinned projects first and newest first within each group, filtered like the browser.
`missing` is true when the folder is gone; `pinned` when the project is pinned. `last_opened` is Unix seconds (`null` for a project the sidecar
does not know), `thumbnail` the picture's path or `null`. `projects` keeps the old shape (paths only). A `query` or
`tag` that is not a string is `invalid_params`.

## `editor.recent_projects_edit { path, tags? | remove? | pinned? }`

Sets a recent project's whole tag list (`tags`, replaces the old one), takes it off the list (`remove: true`, the
folder is untouched; a missing project can be removed too), or pins or unpins it (`pinned: true|false`). One of the
three per call; more than one, or a `pinned` that is not a boolean, is `invalid_params`. Answers `{ tags }`,
`{ removed: true }` or `{ pinned }`. To do what Remove missing projects does, call `remove: true` for each entry whose
`missing` is true.

```json
{"method": "editor.recent_projects_edit", "params": {"path": "/home/me/games/forest", "pinned": true}}
```

Error codes (lowercase `data.reason`): `recent_not_found` (not in the recent list), `recent_tag_invalid` (too long, a
comma, a colon, a control character, or more than 16 tags), `recent_meta_unsupported`, `recent_meta_unreadable`
(the sidecar exists but does not read or parse; nothing is written), `recent_write_failed`.

## Keyboard

Every control is a focusable widget, so Tab reaches all of them. Up and Down move the highlighted row, Enter opens it
(from the search box, or when nothing else has focus). The highlighted row shows a tag field: type a tag and press
Enter or **Add tag**. Pin (or Unpin), Show in file manager and Remove from list are buttons per row, each with a spoken
name that includes the project's name. Everything scales with Preferences ▸ Appearance ▸ UI scale and takes its colors from the
theme.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.recent_projects_edit {"path": "<path>"}
```
