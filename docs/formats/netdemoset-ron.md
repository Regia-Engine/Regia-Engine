# `.netdemoset.ron` — a demo that spans level changes (RON)

Owner: `regia_net::recorder::demo_set` (spec 103 § 15.2, ADR-10868). Registry name `netdemo-set`. Current
`format_version`: **1** (format batch 3).

One [`.netdemo`](netdemo.md) holds one level: session travel ends a recording with `level_changed`. A demo that spans
level changes is this manifest, which lists the per-level recordings of one session in play order. Each listed file
stays a demo of its own. Read by `NetDemoSet::from_ron_str`, written by `NetDemoSet::to_ron_string` (canonical: an
unchanged set re-saves byte for byte, LF line ends). The player that plays a set as one timeline builds in v0.9; the
shape is frozen now so that it needs no format change after batch 3 (ADR-10625 point 1).

## Example

```ron
(
    format_version: 1,
    segments: [
        (
            file: "match-07/01-harbor.netdemo",
            level: "levels/harbor",
            first_tick: 10,
            last_tick: 1810,
            header_crc: 439041101,
        ),
        (
            file: "match-07/02-lighthouse.netdemo",
            level: "levels/lighthouse",
            first_tick: 1900,
            last_tick: 5400,
            header_crc: 1584361601,
        ),
    ],
)
```

## Fields

| Field | Type | Rule |
|---|---|---|
| `format_version` | u32 | `1`. Read before the typed parse: any other value is `netdemo_set_version`, naming it |
| `segments` | list | 1 to 4,096 rows, in play order |
| `segments[].file` | string | The recording, relative to this file's folder: `/`-separated, ends in `.netdemo` with a name before it, no `..`, `.` or empty part, no backslash, no `:` (drive), not absolute, at most 4,096 bytes; no file listed twice |
| `segments[].level` | string | The recording header's `level`, 1 to 4,096 bytes |
| `segments[].first_tick` | u32 | The recording header's `first_tick` |
| `segments[].last_tick` | u32 | The recording end chunk's `last_tick`; at least `first_tick` |
| `segments[].header_crc` | u32 | The CRC-32 of the recording's header body, as stored at file bytes 16..20 |

Every field is required. A field the format does not define is refused at any depth (`netdemo_set_parse`). The text
is at most 1 MiB, checked before parsing (`netdemo_set_invalid`).

## What a player checks (v0.9)

Each segment opens as a normal `.netdemo` (its own checks, `netdemo_*` codes). Its header must match the row: level,
`first_tick` and the header CRC; its end chunk's `last_tick` must match too, and every segment but the last ends with
`level_changed`. All segments share one view kind. The player resets the world between segments (spec 103 § 8.1).

## Errors

| Code | When |
|---|---|
| `netdemo_set_version` | `format_version` is missing, unreadable or not 1 |
| `netdemo_set_parse` | Not RON of this shape: syntax, a missing field, a wrong type, an unknown field |
| `netdemo_set_invalid` | A rule of the Fields table is broken (the message names the segment), or the text is over 1 MiB |
| `netdemo_set_write` | The canonical writer failed |

## Versioning

v1 is the first version; there is no migrator. `regia upgrade-project` recognizes `.netdemoset.ron`, checks a v1 file
and rewrites nothing, and refuses any other version with `no migrator from netdemoset.ron vN`. `cargo xtask
check-formats` holds the shape through `netdemo_set_schema_fingerprint`. A new field is a version bump with a
migrator; format batch 4 may not change it (ADR-10625 point 1).

## Fixture

`regia_net::recorder::demo_set::fixture_netdemo_set` builds the example above; the fuzz target `netdemoset` starts from
it, and the corpus file `crates/regia_agent/tests/fixtures/format-corpus/netdemo-set/v1.ron` is its frozen copy.

Upgrade command checks run in both dry-run and write modes, before any project mutation (ADR-10903).
A directory component may be named `.netdemo`; only the final component needs a recording basename.
These are validation corrections with no change to the v1 shape or fingerprint.
