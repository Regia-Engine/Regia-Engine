# History markers (`.regia/history/markers.ron`)

Spec: `docs/specs/146-agent-workflow-addenda.md` § 2.5–2.6, ADR-16448. Per project, editor-local
(`.regia/` is not under version control): named points in project history that link together
`marker` versions of every open level and every dirty or open asset document in `.regia/history/`,
alongside the top undo entry id, author and creation time. Registered in `cargo xtask check-formats`
and `regia upgrade-project` as `history-markers` (through `regia_core::editor_formats`, verified
against the editor types by `regia_editor`'s `user_formats` tests). Fuzz target
`editor.history_markers` (`regia_editor::baseline_fuzz`); corpus fixture
`crates/regia_agent/tests/fixtures/format-corpus/history-markers/` (loaded by
`crates/regia_editor/tests/format_corpus.rs`).

## Format (version 1)

```ron
(
    format_version: 1,
    markers: [
        (
            id: "m-1734700000000-1",
            name: "Before lighting pass",
            note: Some("Warm sun baseline"),
            utc_unix_ms: 1734700000000,
            undo_entry: Some(12),
            author: (
                kind: user,
            ),
            versions: [
                "0123456789abcdef/1734700000000-000001-marker.version",
            ],
        ),
    ],
)
```

## Fields

| Field | Type | Meaning |
|---|---|---|
| `format_version` | `u32` | Format version (`1`; `version` is also accepted as an alias on read). An unknown version fails strict parsing (`parse_markers_text`) and is skipped with a warning at editor load without overwriting the file. |
| `markers` | `[MarkerRecord]` | Recorded markers in creation order (at most 512). |
| `markers[].id` | `String` | Stable project-local marker identifier (1–64 bytes, unique within the file, no control characters). |
| `markers[].name` | `String` | Display name (1–64 bytes, non-blank, no control characters; duplicate names are allowed). |
| `markers[].note` | `Option<String>` | Optional note (at most 512 bytes). |
| `markers[].utc_unix_ms` | `u64` | Creation time in UTC Unix milliseconds. |
| `markers[].undo_entry` | `Option<u64>` | Top applied undo entry id at creation time, when the undo stack was non-empty. |
| `markers[].author` | `HistoryAuthor` | Who created the marker: `kind` (`user`, `agent`, `collaborator`, or `tool`), plus optional `client`, `session`, `turn`, and `participant`. |
| `markers[].versions` | `[String]` | Relative paths under `.regia/history/` in `<16 lowercase hex>/<ms>-<seq>-<source>.version` form. |

## Retention and compatibility

- Each referenced `.version` file uses the `marker` source token and is exempt from per-target
  `history.keep_autosaves` and `history.keep_saves` counts.
- Under `history.max_mb`, `marker` versions are pruned last, after every `autosave`, `save`, and
  `before_restore` version.
- If a marker's version file was pruned or removed, `editor.history_markers { action: "list" }`
  reports `incomplete: true` and `restore` refuses with `marker_incomplete`.
- Files outside the editor's documents (game Rust code, raw assets) are not stored in markers;
  use Git (`editor.vcs_*`) for project-wide source version control.
