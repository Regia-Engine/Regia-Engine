# `.rgnt` — playtest telemetry (binary)

Owner: `regia_net::playtest::format` (ADR-16174). Registry name: `playtest-telemetry`. Current `format_version`: **1**.

What a game server, a relay or a game client measured about its network once a second, plus the moments in between
(connects, disconnects with their reason codes, kicks, migrations, resyncs, desyncs, snaps, operator marks). Written by
the opt-in recorder `regia_net::playtest::PlaytestControl` into a ring of files under one folder; read by
`regia_net::playtest::format::decode`, `regia_net::playtest::summarize_dir`, `regia net telemetry-summary` and the
`net.telemetry_summary` agent method. The book page is
[Collecting data from a playtest](../../book/agents/net-playtest-telemetry.md).

The file holds no address in clear: a client address is stored as a 64-bit keyed BLAKE3 hash under a key drawn at random
when the run starts and never written, so two files of one run agree on a client and two runs do not. Free text (labels,
marks, reasons) is clipped to a fixed length.

## Layout

All integers little-endian.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | magic `b"RGNT"` |
| 4 | 2 | `format_version` (u16) |
| 6 | 2 | header body length `h` (u16, at most 4096) |
| 8 | h | header body, postcard |
| 8 + h | 4 + n | one record: `n` (u32, at most 4 MiB), then the record, postcard; repeated to the end of the file |

Header body, in order: `role` (server, relay or client), `run_id` (u64, shared by every file of one run), `seq` (u32,
the file's place in the run's ring), `start_unix_ms` (u64, `0` when unknown), `label` (string).

A record is one of:

- `Server`: `t_ms`, `ticks`, `tick_ms_p50`, `tick_ms_p95`, `tick_ms_max`, `overruns`, then one row per client:
  `peer`, `addr_hash`, `rtt_ms`, `rtt_p95_ms`, `jitter_ms`, `loss_out`, `loss_in`, `bytes_in`, `bytes_out`,
  `update_age_ms` (`u32::MAX` when unknown), `queue_delay_ms`, `send_queue`, `inputs_late`.
- `Relay`: `t_ms`, `sessions`, `bytes_forwarded`, `packets_forwarded`, `drops`, then the busiest sessions:
  `session_hash`, `bytes`, `packets`, `drops`.
- `Client`: `t_ms`, `rtt_ms`, `jitter_ms`, `loss_out`, `loss_in`, `corrections`, `snaps`, `rubber_bands`, `frames`,
  `frame_ms_p50`, `frame_ms_p95`, `frame_ms_max`.
- `Event`: `t_ms` and one of `connect{peer, addr_hash}`, `disconnect{peer, reason}`, `kick{peer, reason}`,
  `migration{reason}`, `resync{peer, tick}`, `desync{peer, tick}`, `relay_open{session_hash}`,
  `relay_close{session_hash, reason}`, `snap{error}`, `mark{text}`, `reconnect{peer}`, `refused{reason}`.

## Reading rules

- The version is read before anything else; `0` or a version newer than the reader is refused with an error naming it.
- A record whose length runs past the end of the file ends the read without an error and sets `truncated`: a process
  that stopped mid-write leaves every whole record before it readable.
- A record length over 4 MiB, or a record that does not decode, is an error naming the record's index.

## Versions

| Version | Change |
|---|---|
| 1 | First version. |

Corpus: `crates/regia_agent/tests/fixtures/format-corpus/playtest-telemetry/`, checked by
`crates/regia_net/tests/format_corpus.rs`.
