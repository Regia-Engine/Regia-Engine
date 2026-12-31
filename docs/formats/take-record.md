# `take-record` (version 1)

One live-captured take, written by `capture.stop`
([real-time live capture](../../book/agents/live-capture.md)) to `<take stem>.take.json` beside the take:
`takes/flight.mkv` gets `takes/flight.take.json`. The type is `regia_media::take_record::TakeRecord`
(ADR-16647).

The file is pretty-printed JSON (`serde_json`, two-space indent, a trailing newline). Fields that repeat a fact
of the `capture.stop` reply have the reply's name. Every field below is always written; readers ignore fields
they do not know. The file has no `format` key: `record_version` identifies it.

| Field | Type | Meaning |
|---|---|---|
| `record_version` | `u32` | 1. Zero or a higher version is refused. |
| `engine_version` | string | Version of the engine that wrote the take. |
| `project_id` | string | `[project] id` of the project manifest; empty when the app has none. |
| `scene` | string | Id of the level that was current at `capture.start`, else its `input_level`; empty when there was neither. |
| `started_utc` | string | Start time, RFC 3339 UTC, whole seconds. |
| `duration_ms` | `f64` | Media duration. |
| `path` | string | The take, relative to the record's folder, `/` separators. |
| `bytes` | `u64` | Size of the take; 0 after an encoder error. |
| `sha256` | string | SHA-256 of the take, 64 lowercase hex digits; empty after an encoder error. |
| `status` | string | `ok` or `failed`. |
| `error_code` | string or null | Protocol code of a failed take: `capture_frames_dropped`, `capture_encode_failed` or `capture_io`. |
| `container` | string | `matroska` or `webm`. |
| `codec`, `backend` | string | Video codec and encoder backend, as `capture.stop` reports them. |
| `width`, `height` | `u32` | Picture size in pixels. |
| `fps_num`, `fps_den` | `u32` | Frame rate as a fraction. |
| `pacing` | string | `realtime` or `fixed`. |
| `color` | object | `{ primaries, transfer, matrix, range }`: the video track's color tags. Live capture writes `bt709`, `srgb`, `bt709`, `limited`. |
| `hud` | bool | Whether the HUD is in the picture. |
| `frames_captured`, `frames_encoded`, `dropped_frames` | `u64` | Frame counts. |
| `drops` | object | `{ readback_ring, encoder_queue, readback_error, pacing, audio_samples }` (`u64`): drops by cause. |
| `failure_report` | object or null | `{ code, summary, dropped_frames, dropped_audio_samples, drops, events, events_truncated, hint }`. An `events` row is `{ frame_index, pts_ms, cause, detail }`; `cause` is `readback_ring`, `encoder_queue`, `readback_error`, `pacing_gap` or `audio_ring`. |
| `audio` | bool | Whether the take has an audio track. |
| `audio_codec`, `audio_mode` | string | Audio codec (`none` without audio) and source (`live_tap`, `offline_pump`, `disabled`). |
| `audio_sample_rate`, `audio_channels` | `u32` | Audio format; 0 without audio. |
| `av_sync_offset_ms`, `max_av_sync_offset_ms` | `f64` | Last and largest measured audio/video offset. |
| `input_recording` | object or null | `{ path, sha256, steps, tick_rate_hz, seed, has_world_snapshots }`: the `.frec` saved with the take. `path` is relative to the record's folder; `demo.play` restores the start state only when `has_world_snapshots` is true. Null without `record_inputs`, or when the `.frec` could not be saved. |

**Limits.** A reader refuses a file over 4 MiB and a `failure_report` with more events than the writer keeps
(`regia_media::live_capture::MAX_DROP_EVENTS`). `path` values are data from a file anyone could have written:
resolve them against the record's folder and confine them before opening.

**When it is written.** After the container is final, for failed takes too. The record is written to a temporary
file and renamed, so a reader never sees half of one. The encoder also renames its output only on success, so after
an encoder error a file at `path` belongs to an earlier take; that is why `bytes` is 0 and `sha256` is empty then.
Takes that differ only in their extension share one record, which names its take in `path`. When the record itself
cannot be written, the take stands and the reply says so in `take_record_error`.

**Versions.** 1 is the first version; there is nothing to migrate from. `regia upgrade-project` recognizes
`*.take.json` files that have a `record_version` and reports their version. Corpus: `take-record/v1.json`
(`crates/regia_agent/tests/fixtures/format-corpus/`); fuzz target `take_record_json`.

**Example.** `crates/regia_agent/tests/fixtures/format-corpus/take-record/v1.json` (`TakeRecord::example()`).
