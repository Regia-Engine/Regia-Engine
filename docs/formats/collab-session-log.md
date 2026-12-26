# `.regia/collab/sessions/<epoch>.jsonl` (`collab-session-log`, format_version 1)

Spec: `docs/specs/127-live-co-editing.md` §§ 6.5, 11 (ADR-10314, ADR-15621).

Opt-in host-only export of a co-editing session log, written atomically under `<project>/.regia/collab/sessions/<epoch>.jsonl`. The format registry matches the project-relative path pattern `/.regia/collab/sessions/*.jsonl` and then the header `kind`, so another `.jsonl` file in the project is not this format (ADR-15621). Line 1 is a JSON header object (`ExportHeader`); each following line is one JSON [`LogRow`] object. Property values, spawn parameters, and asset bytes are never written — metadata and asset hashes only. Registered in `cargo xtask check-formats` as `collab-session-log` (guarded through `regia_core::editor_formats`). Fuzz target `editor.collab_session_log` (`regia_editor::baseline_fuzz`); corpus fixture `crates/regia_agent/tests/fixtures/format-corpus/collab-session-log/`.

```json
{"format_version":1,"kind":"regia.collab.session_log","epoch":7,"project":"arena","level":"main","seq":1,"first":1,"rows":1}
{"seq":1,"author":1,"method":"editor.spawn","affected":["00000000-0000-0000-0000-000000000001"],"outcome":"committed","undo_of":null}
```

## Header fields (line 1)

| Field | Meaning |
|---|---|
| `format_version` | `1`. A newer version is refused. |
| `kind` | Constant `"regia.collab.session_log"`. |
| `epoch` | 64-bit session epoch. |
| `project` | Project folder name. |
| `level` | Open level id. |
| `seq` | Latest commit sequence at export time. |
| `first` | Oldest sequence present in the exported rows (`null` when empty). |
| `rows` | Number of row lines following the header. |

## Row fields (lines 2+)

| Field | Meaning |
|---|---|
| `seq` | Commit sequence; never decreases. An asset row (`method` `"editor.collab_assets"`) carries the sequence the next document commit will take and does not take a sequence number of its own, so it can be one past the header's `seq`. |
| `author` | Participant id that authored the commit. |
| `method` | Replicated agent method name (or `"editor.collab_assets"`). |
| `affected` | Sorted entity GUID strings whose revisions advanced. |
| `outcome` | `"committed"`, `"undo"`, or `"asset:<path>:<blake3>"`. |
| `undo_of` | Compensated request id for undo/redo commits, else `null`. |

Version 1 is the initial persisted export. It has no earlier source version to migrate. A future shape change requires a version bump and an upgrade-project migrator.
