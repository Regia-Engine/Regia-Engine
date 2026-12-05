# `.vislog`: visual-log recording (binary)

Owner: `regia_framework::visual_log_file` (KI-ED-105 (b), ADR-10212 § 6, ADR-10532). Registry name `visual-log`.
Current `format_version`: **1**.

A `.vislog` is a saved copy of the development visual log (`regia_framework::visual_log::VisualLog`, feature
`visual-log`): the ring's limits, its dropped-entry count, every retained frame (empty frames included) with the
per-entity lines and texts in recording order, and the name each entity had when the file was written. The
in-memory ring stays the live log. The editor writes a recording with `editor.visual_log { save }` and scrubs one
with `editor.visual_log { open }` ([book/agents/visual-log.md](../../book/agents/visual-log.md)).

Entity ids are the full `Entity::to_bits` values of the session that recorded them. They identify entities inside
the recording; they are not stable across runs, so the names are what ties an entry to a scene object later.

## Layout

All integers little-endian.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic `b"RVLG"` |
| 4 | 4 | `format_version` (u32) |
| 8 | 8 | payload length `n` (u64) |
| 16 | n | payload: postcard of `VisualLogRecording` |
| 16 + n | 4 | CRC-32 (IEEE) of the payload |

`VisualLogRecording` (postcard, fields in this order):

```text
frame_limit: u32                 // 1..=4096, the ring's retained-frame limit
entry_limit: u32                 // 1..=1024, the ring's entries per frame
dropped:     u64                 // entries the ring had refused
frames:      Vec<RecordedFrame { number: u64, entries: Vec<RecordedEntry> }>
names:       Vec<RecordedName { entity: u64, name: String }>

RecordedEntry { entity: u64, shape: RecordedShape }
RecordedShape = Line(RecordedLine { from: [f32; 3], to: [f32; 3] })     // variant 0
              | Text(RecordedText { at: [f32; 3], text: String })      // variant 1
```

## Rules

A payload is canonical; the reader refuses anything else (`visual_log_invalid`), so decoding and encoding again
gives the same bytes:

- at most `frame_limit` frames, numbers strictly ascending (gaps allowed);
- at most `entry_limit` entries per frame;
- every `entity` round-trips through `Entity::try_from_bits` (decode, then `to_bits` returns the same bits). Index 0 is valid: its low 32 bits are `0xFFFFFFFF`. The rejected low-32 pattern is 0, the invalid index value `u32::MAX`;
- every coordinate finite; texts at most 512 UTF-8 bytes;
- names strictly ascending by `entity`, 1 to 256 UTF-8 bytes, only for entities that have entries.

Files larger than 256 MiB are neither written nor read (`visual_log_too_large`).

## Errors

Each error has a lowercase agent code (`VisualLogFileError::code`):

| Code | When |
|---|---|
| `visual_log_io` | The file cannot be read or written, or the path is not a regular file. |
| `visual_log_too_large` | Over 256 MiB, or a declared payload over it. |
| `visual_log_truncated` | Shorter than the 16-byte header (with a magic prefix) or than `16 + n + 4`. |
| `visual_log_corrupt` | Wrong magic, bytes after the checksum, checksum mismatch, or a payload postcard cannot read. |
| `visual_log_unsupported_version` | `format_version` 0 (never existed). |
| `visual_log_newer_version` | `format_version` newer than this build (2 and up today). |
| `visual_log_invalid` | A readable payload that breaks a rule above. |

## Versions

Versions go through one migrator slot (`check_version` / `migrate_payload`): version 1 is read as is; version 0 and
every newer version are refused before the payload is touched. A future version 2 adds its `1 -> 2` step to the
slot and to `visual_log_migration_sources`. `regia upgrade-project` lists `.vislog` files and never rewrites them.

| Version | Change |
|---|---|
| 1 | First version (ADR-10532). |

Corpus: `crates/regia_agent/tests/fixtures/format-corpus/visual-log/v1.vislog` (the fuzz-target fixture). Fuzz target:
`visual-log` (`regia_agent::fuzz_targets`).
