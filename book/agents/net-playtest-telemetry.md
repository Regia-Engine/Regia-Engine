# Collecting data from a playtest (agents)

A multiplayer playtest is easier to diagnose when the server, relay and clients record what happened while it ran. Regia's
playtest recorder (`regia_net::playtest`, ADR-16174) is opt-in and off by default. While it runs it writes one
compact row per second, plus an event for each connect, disconnect and other session change, to a bounded ring of
`.rgnt` files in a local folder. **It sends nothing anywhere.** Collecting the folder and sharing it is up to the
person running the test.

## What is recorded

**Server**, one row per second:

| Column | Meaning |
|---|---|
| `ticks`, `overruns` | Fixed ticks run in the second; of those, ticks whose step took longer than the tick period. |
| `tick_ms_p50`, `tick_ms_p95`, `tick_ms_max` | Step time of those ticks, milliseconds. |
| per client `peer`, `addr_hash` | The session's peer id; a keyed hash of its address (see Privacy). |
| per client `rtt_ms`, `rtt_p95_ms`, `jitter_ms` | Round trip, its 95th percentile, and jitter as the transport measures them. |
| per client `loss_out`, `loss_in` | Loss of what this end sent and of what it received, 0 to 1. |
| per client `bytes_in`, `bytes_out` | Bytes per second received from and sent to the client. |
| per client `update_age_ms` | Age of the newest state the client acknowledged; `4294967295` when the host does not know it. |
| per client `queue_delay_ms`, `send_queue`, `inputs_late` | Send queue delay and depth, and inputs that arrived after their tick. |

**Server events:** `connect`, `disconnect` (with the reason code), `kick` (a local disconnect with a reason such as
`kicked` or `banned`), `reconnect`, `refused` (with the refusal code), `resync` (a lockstep seat or the host),
`desync` (the tick the checksums parted), `migration`, and `mark` (free text, for example `tap_full: N events
dropped`).

**Relay**, one row per second: open sessions, bytes and packets forwarded, drops, and the 32 busiest sessions (by
hashed key) with their bytes, packets and drops. Events: `relay_open`, `relay_close` (with a reason).

**Client**, one row per second: round trip, jitter, loss each way, prediction corrections, snaps and rubber-band
corrections, frames and frame time p50/p95/max. Events: `snap` with the error distance.

## Privacy

- No address is stored in clear. Each address is hashed with BLAKE3 under a key drawn at random when the recorder
  starts and never written down, so the same client has the same hash inside one run and the hashes of two runs
  cannot be matched to each other or reversed by trying addresses.
- Free text (labels, marks, reasons) is clipped to 256 bytes. Do not put player names in a label.
- The recorder writes local files only. Uploading logs anywhere needs the install-time consent described in the
  logging pages; this recorder does not upload.

## Bounded disk

A run writes `ROLE-RUNID-SEQ.rgnt` files (`server-…`, `relay-…`, `client-…`) and rotates to a new file when one
reaches `max_file_kb` (default 8192, that is 8 MiB). It keeps at most `max_files` files per run (default 16) and
deletes the oldest. A run therefore never holds more than `max_file_kb × max_files` (128 MiB by default). A server
with 40 clients writes about 1.8 KiB a second (measured by `playtest_cost_at_40_clients`), so the default ring
holds roughly 20 hours. An IO error (full disk,
folder removed) stops the recorder writing and shows in `status.error`; the game keeps running.

## Cost

When the recorder is off, a server tick pays one atomic load. When it is on, the server adds a percentile buffer
push per tick and one row per second; the cost per tick at 40 clients is measured by the `playtest_cost_at_40_clients` test (see
the release fragment for the numbers on the reference machine). The recorder only reads counters the transport and
host already keep, so simulation state and wire bytes are the same with it on or off
(`recorder_on_and_off_give_the_same_wire_bytes`).

## Agent methods

A dedicated server host (`ServerHost`) has a recorder switch (`PlaytestControl`) and inserts it into an ECS game's
world. A relay or client process inserts its own `regia_net::playtest::PlaytestControl` resource.

| Method | Params | Result |
|---|---|---|
| `net.telemetry_start` | `folder` (project-relative, default `saved/playtest`), `label`, `max_file_kb` (4 to 65536), `max_files` (1 to 1024) | `{ folder, role, max_run_bytes, status }` |
| `net.telemetry_stop` | none | `{ stopped, status }` (`stopped` is false when nothing ran) |
| `net.telemetry_flush` | none | `{ status }` |
| `net.telemetry_status` | none | `{ running, role, status, last_stopped }` |
| `net.telemetry_summary` | `folder` (project-relative, default `saved/playtest`) | `{ folder, summary, table }` |

`status` is `{ role, run_id, dir, records, events, bytes, files, error }`. Starting while a recorder runs closes the
old run first; its status moves to `last_stopped`.

### Examples

A dedicated server's `PlaytestControl` answers these. `folder` in the result is the path the call passed.
`status.dir` is that folder resolved under the project. `max_run_bytes` is `max_file_kb × 1024 × max_files`
(8 MiB × 16 = 134217728 with the defaults). `files` stays empty until the first record, and `error` is `null`
until an IO failure stops the writer. `role` is `server`, `relay` or `client`.

```json
net.telemetry_start { "folder": "saved/playtest", "label": "soak", "max_file_kb": 8192, "max_files": 16 }
→ { "folder": "saved/playtest", "role": "server", "max_run_bytes": 134217728,
    "status": { "role": "server", "run_id": "0123456789abcdef", "dir": "/work/game/saved/playtest",
                "records": 0, "events": 0, "bytes": 0, "files": [], "error": null } }
net.telemetry_status {}
→ { "running": true, "role": "server",
    "status": { "role": "server", "run_id": "0123456789abcdef", "dir": "/work/game/saved/playtest",
                "records": 0, "events": 0, "bytes": 0, "files": [], "error": null },
    "last_stopped": null }
net.telemetry_flush {}
→ { "status": { "role": "server", "run_id": "0123456789abcdef", "dir": "/work/game/saved/playtest",
                "records": 1, "events": 1, "bytes": 1800, "files": ["server-0123456789abcdef-00000.rgnt"],
                "error": null } }
net.telemetry_stop {}
→ { "stopped": true,
    "status": { "role": "server", "run_id": "0123456789abcdef", "dir": "/work/game/saved/playtest",
                "records": 1, "events": 1, "bytes": 1800, "files": ["server-0123456789abcdef-00000.rgnt"],
                "error": null } }
net.telemetry_status {}
→ { "running": false, "role": "server", "status": null,
    "last_stopped": { "role": "server", "run_id": "0123456789abcdef", "dir": "/work/game/saved/playtest",
                      "records": 1, "events": 1, "bytes": 1800,
                      "files": ["server-0123456789abcdef-00000.rgnt"], "error": null } }
net.telemetry_summary { "folder": "saved/playtest" }
→ { "folder": "saved/playtest",
    "summary": { "runs": [{ "role": "server", "run_id": "0123456789abcdef", "label": "soak",
                            "start_unix_ms": 0, "files": 1, "first_seq": 0, "seconds": 0,
                            "events": 1, "truncated_files": 0 }],
                 "skipped": [],
                 "minutes": [{ "minute": 0, "server_seconds": 0, "peak_clients": 0, "ticks": 0,
                               "tick_ms_p95": 0.0, "tick_ms_max": 0.0, "overruns": 0,
                               "rtt_ms_mean": 0.0, "rtt_ms_p95_max": 0.0, "loss_max": 0.0,
                               "jitter_ms_max": 0.0, "bytes_in": 0, "bytes_out": 0,
                               "update_age_ms_max": 0, "send_queue_max": 0, "relay_seconds": 0,
                               "peak_sessions": 0, "relay_bytes": 0, "relay_drops": 0,
                               "client_seconds": 0, "corrections": 0, "snaps": 0, "rubber_bands": 0,
                               "frame_ms_p95": 0.0, "frame_ms_max": 0.0, "connects": 0,
                               "disconnects": 0, "kicks": 0, "resyncs": 0, "desyncs": 0,
                               "migrations": 0, "reconnects": 0, "refused": 0 }],
                 "worst": [{ "metric": "tick_ms_max", "minutes": [] },
                           { "metric": "tick_ms_p95", "minutes": [] },
                           { "metric": "overruns", "minutes": [] },
                           { "metric": "rtt_ms_p95", "minutes": [] },
                           { "metric": "loss", "minutes": [] },
                           { "metric": "churn", "minutes": [] },
                           { "metric": "desyncs", "minutes": [] },
                           { "metric": "relay_drops", "minutes": [] },
                           { "metric": "frame_ms_max", "minutes": [] },
                           { "metric": "corrections", "minutes": [] }],
                 "reasons": [] },
    "table": "runs\n  role    run              files  seconds  events trunc  label\n  server  0123456789abcdef     1        0       1     0  soak\n\nworst minutes\n  tick_ms_max   longest server tick              -\n  tick_ms_p95   highest p95 server tick          -\n  overruns      server ticks over their period   -\n  rtt_ms_p95    highest client p95 RTT           -\n  loss          highest client loss              -\n  churn         disconnects and kicks            -\n  desyncs       desyncs and resyncs              -\n  relay_drops   relay drops                      -\n  frame_ms_max  longest client frame             -\n  corrections   client prediction corrections    -\n\nminutes\n   min  cli tickp95 tickmax  over  rttavg  rttp95 loss%     kB_in    kB_out  sess  relay_kB drops  corr   frm95  frmmax con dis kik dsy\n     0    0    0.00    0.00     0     0.0     0.0   0.0         0         0     0         0     0     0    0.00    0.00   0   0   0   0\n" }
```

`net.telemetry_stop` with nothing running returns `"stopped": false` and `"status": null`.
`net.telemetry_flush` then returns `telemetry_not_running`. A folder that does not read returns
`telemetry_folder_unreadable`.

`summary` holds `runs` (role, run id, label, files, records, seconds), `skipped` (files that failed to decode, with
the reason), `minutes` (one row per role and minute: worst tick time, p95 tick time, overruns, worst client p95
round trip, worst loss, connects plus disconnects, desyncs, relay drops, worst frame time, corrections), `worst`
(the five worst minutes per metric) and `reasons` (disconnect, kick and refusal reasons with counts). `table` is the
same text `regia net telemetry-summary FOLDER` prints.

### Error codes

| Code | When |
|---|---|
| `telemetry_bad_params` | Params are not an object, have an unknown key, an empty string, or a size out of range. |
| `telemetry_no_recorder` | The process has no `PlaytestControl` resource. |
| `telemetry_not_running` | `net.telemetry_flush` while no recorder runs. |
| `telemetry_folder_unreadable` | `net.telemetry_summary` could not read the folder. |
| `path_outside_project` | `folder` is absolute or leaves the project. |

## Command line

`regia net telemetry-summary FOLDER [--json]` summarizes a folder of `.rgnt` files collected from any number of
machines (it searches four folder levels deep, so one subfolder per machine works). Exit 0 summarized, 1 the folder
could not be read. A truncated last record (a process killed mid-write) is kept up to the last whole record; a file
that is not an `.rgnt` file is listed under skipped.

## File format

`.rgnt` (version 1): the magic `RGNT`, a `u16` version, a `u16` header length and a postcard `FileHeader` (role, run
id, sequence number, start time in Unix milliseconds, label), then records, each a `u32` little-endian length and a
postcard `Record` (`Server`, `Relay`, `Client` or `Event`). Records are at most 4 MiB. Readers refuse other
versions.
