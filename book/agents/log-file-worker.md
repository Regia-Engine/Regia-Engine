# Session file worker

Standard `regia_core::log::init` keeps session-file IO on a worker (ADR-11291).
The console, ring and optional telemetry JSON layer keep their independent policies.
The ring retains every emitted record subject to its existing capacity, including lines
collapsed or dropped from the file. Nothing here uploads logs.

Poll the existing method:

```json
{"method":"logs.read","params":{"limit":20}}
```

The result adds `file_writer`, null when standard file logging is not installed, otherwise:

| Field | Meaning |
|---|---|
| `offered` | Events offered, including oversized ones |
| `dropped` | Events dropped by a full or disconnected queue |
| `oversize` | Events dropped whole at the event-byte limit |
| `processed` | Accepted events handled, including capped or collapsed records |
| `repeated` | Identical events collapsed into a summary |
| `capped` | Output records omitted at a file cap; an event may count for both text and JSON |
| `failures` | Files disabled by IO failure, at most once per file |
| `archived`, `archive_failures` | Older-session compression results |

Snapshots are not transactions: do not assert equality between counters while producers run.
A quiet, explicitly flushed sink has `offered = processed + dropped + oversize`.
`processed` does not promise disk durability. A `file_write_failed` ring message at target
`regia_core::log::file_worker` reports each disabled file once, without recursively logging.
This is a diagnostic code, not a new RPC error. `logs.read` errors are unchanged.

Host integration:

`init_with_file_options(config, options)` configures the standard worker and returns the usual
flush guard. Options take effect only on the first initialization, when `config.file_dir` is set.

- `AsyncFileSink::create(dir, keep, AsyncFileOptions::default())` starts a dedicated worker
  and returns after file creation succeeds. The default queue holds 1024 events, each at
  most 64 KiB. The producer buffer enforces that bound before enqueue; oversized events drop whole.
  Caller field formatting and tracing's own formatting buffers can still allocate.
- Producers call `try_send`, dropping and counting a full queue. No producer opens, writes,
  flushes, syncs or compresses a file. Formatting, allocation and channel submission still cost CPU.
- Within five seconds of the first event, identical text and severity collapse, even with
  interleaved events. Numeric `t=` prefixes and formatter timestamps are ignored for comparison; the output retains them. The cache holds at most
  256 distinct events; eviction emits a pending summary. Expiry, flush and shutdown also emit
  `repeated N x: <original line>`. The first line remains visible immediately after worker handling.
- Each file has its own 64 MiB soft cap: a low-severity record that would exceed it drops;
  warn/error records and their summaries can exceed it. Queue and event-byte limits apply to
  all severities, so warnings can still drop under saturation.
- `AsyncFileOptions::jsonl` creates an optional JSONL file exclusively. Rows have `level`,
  captured `tick`, and `message` (the formatted event, escaped as one JSON string).
  The host chooses and retains this explicit path; session archival applies only to owned session names.
  This is separate from the richer `REGIA_JSON_LOG` telemetry schema.
- Dirty files sync at most once per second. A failed write, flush or sync disables only that
  output for the rest of the session. Other outputs keep working.
- `AsyncFileOptions::zstd` opts into older-session compression using an installed zstd executable.
  The worker skips live leased files, foreign names and existing archives, and advances archival
  one file at a time interleaved with the event queue so log writes and exit flushes do not stall
  behind compression. It stages an archive into a leased `.log.zst.pending` file (replacing any
  unleased stale leftover from an earlier killed run), syncs it, publishes without overwriting,
  then removes the original and unlinks the staging name. A failed or aborted compression keeps
  the original and removes the staging file. Both `.log.zst` archives and unleased
  `.log.zst.pending` leftovers count toward session retention (stale pending files are reclaimed
  before published logs). Default standard init leaves compression off; Android does not need an
  external compressor.

Use `flush_within(timeout)` off the frame thread before exiting; false means the queue could
not accept the barrier within the deadline, the disk failed, or the timeout expired. Success drains earlier accepted
events and summaries through OS writes; it does not override the sync throttle. `init` registers a C-runtime exit hook that runs `regia_core::log::flush()`, so `std::process::exit` keeps
the queued tail on Linux, Android, macOS and iOS; on Windows `init` also registers a PE TLS `DLL_PROCESS_DETACH` callback that drains queued session-file records directly on `ExitProcess` without waiting on terminated worker threads (ADR-17128; call `flush()` first if piped console stderr or the worker's pending `repeated N x` summaries must also drain).
No destructor can save queued events after an abrupt kill. The synchronous `FileSink` remains available when a host
explicitly requires per-event write-through. Both sinks lease their session files while allowing external readers (Windows uses a sharing-mode
lease; Unix uses an advisory lock), so retention
preserves other live sessions, even if that means exceeding the requested retention cap.

Verification: `cargo test -p regia_core --lib log::async_file::tests`; explicitly run the ignored
`zstd_archive_round_trip_and_retention` on a host with zstd. The ignored
`measure_log_storm_frame_cost` prints baseline and storm p50/p99 wall times without timing
assertions. `cargo run -p regia_core --example log_storm` compares formatting-only and queued
output with separate producer-thread CPU and wall quantiles, plus optional Linux scheduler counters. `cargo test -p regia_agent --test log_file_worker` drives worker events through `logs.read`,
`play.wait_until` and `play.expect`. The saturation test leaves the receiver undrained and proves producers drop/count
100,000 events without worker progress. This does not measure renderer/GPU frame times.
`cargo run --release -p regia_render --example log_storm_frames` measures renderer frame time:
it renders the lookdev hull close-up offscreen (GPU plus readback wait) in alternating blocks of
`quiet` (no subscriber), `format_only`, `queued_file` (this worker) and `sync_file` (the
write-through `FileSink`), 100 events per frame, and prints each mode's frame wall and frame-thread
CPU p50/p99 with the delta from `quiet`. It asserts nothing; compare `queued_file` with
`format_only` to separate the worker from the cost of formatting itself.
