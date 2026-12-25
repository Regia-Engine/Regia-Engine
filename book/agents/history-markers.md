# History markers

History markers let users and agents save named points across every open level and every dirty or
open asset document at once, then restore all of them together in one undo transaction. Markers
live in `<project>/.regia/history/markers.ron` (version 1, editor-local state) and link to
`marker` version copies under `<project>/.regia/history/`.

**Agent workflow guideline:** create a marker with `editor.history_mark` before making a large
multi-entity or multi-document edit so the owner can return to the prior state in one step. When
the preference `agents.mark_before_plan` (default `true`) is enabled, approving a hosted agent
plan automatically creates a marker named after the plan's first step.

## Methods

| Method | Permission | What it does |
|---|---|---|
| `editor.history_mark { name, note? }` | `edit_scene` (hosted callers allowed) | Writes a `marker` version of every open level (host and beside-host) and every dirty or open asset document, records the current undo entry id, author and UTC time in `.regia/history/markers.ron`, and returns `{ id, name, note, utc_unix_ms, undo_entry, author, versions, documents }`. |
| `editor.history_markers { action: "list" }` | `read` | Lists markers newest first: `{ markers: [{ id, name, note, utc_unix_ms, undo_entry, author, versions, incomplete }], skipped_newer_version, read_error, git_available }`. Duplicate names are allowed. |
| `editor.history_markers { action: "rename", marker, name }` | owner-only (`edit_scene`) | Renames a marker (1–64 bytes, non-blank, no control characters). Refused for hosted callers with `session_owner_only`. |
| `editor.history_markers { action: "delete", marker }` | owner-only (`edit_scene`) | Removes the marker record and deletes its `marker` version files that no other marker references. Refused for hosted callers with `session_owner_only`. |
| `editor.history_markers { action: "restore", marker, confirm: true }` | owner-only (`edit_scene`, co-editing host-only) | Restores every document in the marker through the per-document version restore path (first saving each document's unsaved edits as a `before_restore` version) inside **one undo transaction**, so one `editor.undo` returns all restored documents to their pre-restore state. |

## Restore behavior and limits

- **Confirmation required.** Calling `restore` without `confirm: true` fails with
  `marker_confirm_required`.
- **Documents created after the marker.** Any currently open level or asset document not captured
  by the marker is left untouched and listed in the restore result under `not_in_marker`.
- **Files outside editor documents.** Game Rust code and raw source files on disk are not covered
  by history markers; the restore result sets `outside_history: true`, and when the project is a
  Git repository it sets `git_available: true` and `vcs_hint: "editor.vcs_*"`.
- **Retention.** `marker` versions are exempt from per-target `history.keep_autosaves` and
  `history.keep_saves` counts. Under `history.max_mb`, `marker` versions are pruned last, after
  every `autosave`, `save` and `before_restore` version. If a marker's version files were pruned
  or removed, `list` flags `incomplete: true` and `restore` refuses with `marker_incomplete`.
- **Co-editing.** In a live co-editing session, guests may create local markers with
  `editor.history_mark`, while only the host may run `restore` (a guest receives
  `session_owner_only`).
- **Forward compatibility.** If `.regia/history/markers.ron` carries an unknown newer `version`,
  the editor skips it with a warning, reports `skipped_newer_version` in `list` and the Undo
  History panel, and refuses to overwrite it.

## Errors

| Code | When |
|---|---|
| `marker_bad_name` | Name is missing, blank, over 64 bytes, or contains control characters (or note exceeds 512 bytes or contains disallowed control characters) |
| `marker_not_found` | `marker` id does not match any saved marker |
| `marker_confirm_required` | `restore` was called without `confirm: true` |
| `marker_incomplete` | One or more version files referenced by the marker are missing or were pruned |
| `marker_bad_action` | Unknown `action` value on `editor.history_markers` |
| `marker_version_unsupported` | `.regia/history/markers.ron` is a newer format version and will not be overwritten |
| `session_owner_only` | Hosted caller attempted `rename`, `delete`, or `restore`, or a co-editing guest attempted `restore` |
| `transaction_active` | An undo transaction is currently open when calling `restore` |
| `no_project` | No project is open |

<!-- example-calls (ADR-16448) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`).

```json
editor.history_mark {"name": "Before lighting pass", "note": "Baseline warm sun"}
editor.history_markers {"action": "list"}
editor.history_markers {"action": "rename", "marker": "m-1734700000000-1", "name": "Warm sun baseline"}
editor.history_markers {"action": "restore", "marker": "m-1734700000000-1", "confirm": true}
editor.history_markers {"action": "delete", "marker": "m-1734700000000-1"}
```
