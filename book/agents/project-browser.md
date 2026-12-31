# Project browser: tags, thumbnails, search (agents)

The project browser is the editor's start page when no project is open (spec 19 § 6). Each recent project is a
compact row: a favorite star, a thumbnail (or the name's initial), the name, the path (middle-shortened in the mono
font), when it was last opened, the engine version that opened it, and its tags. A search box and tag chips filter the
list. ADR-7856. A project whose folder has gone stays listed, marked Missing, until it is removed; pinned projects are
listed first (ADR-13622).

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
no longer holds a project manifest) stays on the list and its row says **Missing**: a double-click or Enter does not
open it, and its action column shows a banner saying the folder is gone. While any project is missing, a one-line
notice above the list says how many ("2 of 5 recent projects no longer exist.", or "None of your recent projects exist
anymore." when every entry is missing) next to **Remove missing projects**, which takes all of them off the list and
drops their sidecar entries in the same step; Remove from list works on one. **Pin** (the row's star, or the action
column) lists the project above the unpinned ones, newest first in each group, and opening other projects never pushes
it off the list; **Unpin** puts it back by date. Pins live in the sidecar, so they persist across sessions.

## Layout

A toolbar runs across the top: the product mark and **Projects**, then **New project**, **Import** and **Scan folder**,
the search box and a **Sort** menu (Last opened, Name, Path; pinned projects stay first in every order). When the
browser runs inside the editor, **Settings** opens the quick settings in a dialog. A status bar along the bottom shows
the engine version and **Open kit…**. The rows fill the space between and scroll; the toolbar stays put.

A click selects a row; a double-click or Enter opens it. Right-click opens a menu with Open, Show in file manager,
Rename and Remove from list. The selected project gets an action column on the right: its name and full path, then
**Open**, **Run**, **Rename**, **Duplicate**, **Show in file manager**, **Pin** or **Unpin**, **Remove from list**,
**Remove missing projects** (while any is missing) and its tags.

- **Rename** opens a name field in the column; **Save name** (or Enter) writes the new name into the manifest's
  `[project] name` line and keeps the rest of the file as it was. A name is 1 to 64 characters with no control
  characters; surrounding spaces are dropped. The folder is not renamed.
- **Duplicate** copies the project folder next to it as `<folder>-copy` (then `-copy-2`, …), names the copy
  "<name> copy", lists it first and selects it. Build output (`target`, `build`, `dist`), `.git` and the `.regia`
  folder are not copied.
- **Scan folder** looks for projects in the chosen folder and in folders up to two levels below it (hidden folders and
  build output are skipped, and a project's own subfolders are not searched) and adds every one not already listed
  to the end of the list.
- **New project** opens a dialog of three pages: a template card (Blank, First Person, Third Person; **More** adds Top
  Down and Net Game), the options (gameplay, starter content, platforms, agent seat), then the name, the parent folder
  with **Browse…** and the revision-control switch. A name that cannot make a project, or a folder that is taken, shows
  a banner under the fields and keeps **Create project** disabled. [Project creation](project-creation.md) describes
  each choice.

With no recent projects the list shows a short sentence and **New project** and **Import** buttons.

## Quick settings

**Settings** in the toolbar (or, on a first run with no preferences file yet, the panel shown above the list) offers the
editor language (`appearance.language`), theme (`appearance.theme`), UI scale (`appearance.ui_scale`: 100, 125, 150 or
200 %) and default layout (`layout.restore`: Saved layout or Built-in layout). Every choice writes the preference through
`EditorPreferences::set`, persists the user preferences file and applies in the same frame, without touching the undo
stack. Every control has a spoken name. Agents write the same keys through `editor.prefs_set`.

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

When a tool grant is added, removed or changed, `last_opened`, `engine_version` and `thumbnail` become `null` here for
every project opened up to then: what one grant let an agent learn is not carried to the next (ADR-16904). The project
browser still shows them, and a project opened later is listed whole again. The sidecar keeps the time of the change in
`agent_cleared_at`, which is written only once there was one. The order of the list does not change.

## `editor.recent_projects_edit { path, tags? | remove? | pinned? }`

Edits one recent project, one change per call. Besides `tags`, `remove` and `pinned` it takes
`rename`, `duplicate` and `scan`:

| Param | Does | Answers |
|---|---|---|
| `tags: [string]` | sets the whole tag list (replaces the old one) | `{ tags }` |
| `remove: true` | takes it off the list (the folder is untouched; a missing project can be removed too) | `{ removed: true }` |
| `pinned: bool` | pins or unpins it | `{ pinned }` |
| `rename: string` | writes the manifest's `[project] name` (trimmed, 1 to 64 characters) | `{ name }` |
| `duplicate: true` | copies the folder to the first free `<folder>-copy[-N]` and lists the copy first | `{ copy }` |
| `scan: true` | `path` is a folder (not a listed project): adds every project found up to two levels below it | `{ added: [paths] }` |

More than one of these, or a value of the wrong type, is `invalid_params`. To do what Remove missing projects does,
call `remove: true` for each entry whose `missing` is true (each call also drops that project's sidecar entry).

```json
{"method": "editor.recent_projects_edit", "params": {"path": "/home/me/games/forest", "pinned": true}}
{"method": "editor.recent_projects_edit", "params": {"path": "/home/me/games/forest", "rename": "Forest Demo"}}
{"method": "editor.recent_projects_edit", "params": {"path": "/home/me/games", "scan": true}}
```

Error codes (lowercase `data.reason`): `recent_not_found` (not in the recent list), `recent_tag_invalid` (too long, a
comma, a colon, a control character, or more than 16 tags), `recent_meta_unsupported`, `recent_meta_unreadable`
(the sidecar exists but does not read or parse; nothing is written), `recent_write_failed`, `recent_rename_invalid`
(empty after trimming, longer than 64 characters, or a control character), `recent_rename_failed` (the manifest is
missing, has no `[project]` table, or cannot be written), `recent_duplicate_failed` (no free name, or the copy failed;
nothing is listed), `recent_scan_failed` (`path` is not a readable folder).

## Keyboard

Every control is a focusable widget, so Tab reaches all of them. Up and Down move the selection and scroll it into
view; Enter opens it (from the search box, or when nothing else has focus). In the action column, type a tag and press
Enter or **Add tag**. Every button has a spoken name; icon-only buttons are named for what they do. Everything scales
with Preferences ▸ Appearance ▸ UI scale and takes its colors from the theme.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.recent_projects_edit {"path": "<path>"}
```
