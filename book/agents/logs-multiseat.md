# Multi-seat logs: merge, RSS trend and desync bisect

Three offline tools read the session logs of every seat of one match (ADR-14448). They open only the files named on
the command line, never run their contents, and change nothing. They have no agent protocol method: an agent runs the
CLI and reads its `--json` output.

```sh
regia logs merge host=host.jsonl c1=client1.jsonl --from-tick 100 --to-tick 140 --grep desync
regia logs rss-trend host=host.jsonl c1=client1.jsonl --leak-mb-per-10min 50 --warmup-min 5 --json
regia net desync-bisect host=host.jsonl c1=client1.jsonl c2=client2.jsonl --context 5 --json
```

## Inputs and seat names

Each input is one seat's log: Regia's session JSONL (`{"t_ms","wall","level","target","msg","fields"}` per line) or
plain text lines. A seat is named in this order:

1. `NAME=PATH` names it directly (`NAME` is letters, digits, `.`, `_` or `-`; an argument that is itself an existing
   file is read as a path).
2. Otherwise, when every file sits in its own folder, the folder name (`host/session.jsonl` → `host`).
3. Otherwise the file name without its extension, cut to a leading `seatN` (`seat1-session.jsonl` → `seat1`).
4. Otherwise `seat<index>` by argument position.

Two seats with the same name are refused with `logs_seat_name`. Each file is read whole, up to `--max-bytes`
(256 MiB) per file and `--max-files` (64) files.

A line's tick is the JSON field `tick` (in `fields`, `fields.data`, or the top level), or the text `tick N`, `tick=N`
or `tick: N` in the message. A line's wall time is the JSON `wall` field or a leading ISO 8601 stamp; an offset is
applied and a stamp without one is UTC.

## `regia logs merge`

One timeline of every seat's lines, each prefixed `[seat] `: lines with a tick first, ordered by tick, then wall time
(a line with a stamp before one without), then seat order, then file order; then lines with only a wall time, by time;
then the rest in input order. Blank lines are skipped.

| Option | Meaning |
|---|---|
| `--grep RE` | Keep lines whose raw text matches the regular expression (case-sensitive) |
| `--from-tick N`, `--to-tick N` | Keep ticked lines in the inclusive range; lines without a tick are kept |
| `--output PATH` | Write the timeline to a file instead of stdout |
| `--json` | Print `{schema:"regia.logs.merge/1", ok:true, seats:[{name, lines}], kept, lines:[{seat, tick, wall, text}]}` |

Exit 0 on success, 2 on bad input (`logs_merge_range` when `--from-tick` is after `--to-tick`, `logs_merge_grep` for
a bad expression, `logs_input_*` for unreadable files).

## `regia logs rss-trend`

Fits a least-squares line through each seat's resident memory over time, after a warmup, and flags a seat whose slope
is above the limit. Samples are the `rss_bytes` of `regia::frame_summary` lines (`fields.data.memory.rss_bytes`), or a
`fields.memory.rss_bytes` or `fields.rss_bytes` field on any line. The time axis is `t_ms` when it never goes back, else the wall time.

| Option | Meaning |
|---|---|
| `--leak-mb-per-10min N` | The slope limit in MiB per 10 minutes (default 50); a slope equal to it is not a leak |
| `--warmup-min M` | Ignore the first `M` minutes of each seat (default 5) |
| `--json` | Print `{schema:"regia.logs.rss_trend/1", ok:true, leak_mb_per_10min, warmup_min, leak, seats:[{name, samples, samples_used, span_min, first_mb, last_mb, slope_mb_per_10min, leak}]}` |

A seat with fewer than two sample times after the warmup has `slope_mb_per_10min: null` and is not a leak. Exit 0 when
no seat leaks, 1 when one does, 2 on bad input (`logs_rss_none` when no seat has a sample, `logs_rss_settings` for a
negative or non-finite setting).

## `regia net desync-bisect`

Finds the first tick whose state hash differs between seats. Hashes come from the lockstep per-tick hash line (target
`regia::net::tick_hash`, fields `seat`, `tick`, `hash`; turn it on with `LockstepSeat::set_tick_hash_log` and
`LockstepHost::set_tick_hash_log`, see [Networking](../user-guide/networking.md#when-there-is-no-desync-bundle)), a JSON
`hash` or `state_hash` field next to a tick, or text such as `tick 120 hash 0x1f2e`. Hashes compare without case,
`0x` or leading zeros; a later hash for the same tick on the same seat replaces the earlier one.

Every tick that at least two seats hashed is compared across the seats that have it; a tick some seats lack counts as
partial. The report names the divergent tick, the last tick before it where the seats agreed, each seat's hash, the
seats without a hash at that tick, and each seat's ticked lines from `tick - N` to `tick + N` (at most 400 lines per
seat, then `truncated: true`).

| Option | Meaning |
|---|---|
| `--context N` | Ticks of log on either side of the divergence (default 5) |
| `--json` | Print `{schema:"regia.net.desync_bisect/1", ok:true, diverged, seats:[{name, hashed_ticks}], compared_ticks, partial_ticks, divergence:{tick, last_agreed_tick, hashes:[{seat, hash}], missing} or null, context:[{seat, truncated, lines:[{tick, text}]}]}` |

Exit 0 when the seats agree, 1 on a divergence, 2 on bad input (`net_bisect_seats` for fewer than two seats,
`net_bisect_no_hashes` when a seat has no hash line, `net_bisect_no_common` when no tick was hashed by two seats).

Every command's error output with `--json` is `{ok:false, error:{code, message}}`, and messages pass through the same
privacy scrub as log reports.
