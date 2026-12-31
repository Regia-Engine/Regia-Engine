# Real-time live capture

Record one continuous take in real time at final film resolution (such as 2560x1440 or 3840x2160) with
synchronized game audio, an asynchronous GPU readback ring that never stalls rendering, a dedicated
encoder thread, a per-cause drop counter with a hard failure report, and optional simultaneous `.frec`
input recording for deterministic higher-quality offline re-render. Decision: ADR-15934.

Live capture requires `RenderPlugin` (`RenderDevice` and `LiveCaptureBridge`). Audio capture uses
`AudioPlugin` (`Audio`); simultaneous input recording uses `InputRecordingPlugin` (and `DemoWorldPlugin`
when full tick-0 / periodic world keyframe snapshots are desired).

## Starting, inspecting and stopping a take

```json
capture.start {
  "out": "saved/takes/take01.mkv",
  "width": 2560,
  "height": 1440,
  "fps": 60,
  "codec": "auto",
  "audio": true,
  "record_inputs": true
}
→ { "state": "recording", "path": ".../saved/takes/take01.webm", "codec": "av1_nvenc",
    "container": "webm", "backend": "ffmpeg_pipe_av1_nvenc", "audio": true,
    "audio_codec": "opus", "audio_mode": "live_tap", "audio_sample_rate": 48000,
    "width": 2560, "height": 1440, "fps_num": 60, "fps_den": 1, "pacing": "realtime",
    "ring_depth": 4, "queue_depth": 32, "gpu_i420": true, "fail_on_drop": true,
    "input_recording": { "enabled": true, "path": ".../saved/takes/take01.frec",
      "has_world_snapshots": true, "actions": ["Thrust"], "seed": 0, "tick_rate_hz": 60 } }

capture.status {}
→ { "state": "recording", "active": true, "frames_captured": 1800, "frames_encoded": 1796,
    "dropped_frames": 0, "drops": { "readback_ring": 0, "encoder_queue": 0, "readback_error": 0,
      "pacing": 0, "audio_samples": 0 },
    "ring_depth": 4, "ring_in_flight": 2, "ring_peak": 3, "gpu_i420_active": true,
    "capture_cpu_ms_avg": 0.42, "capture_cpu_ms_max": 1.15,
    "encoder_queue_depth": 1, "encoder_queue_peak": 3, "encoder_queue_capacity": 32,
    "audio_samples_captured": 1440000, "audio_sample_rate": 48000,
    "av_sync_offset_ms": 0.0, "max_av_sync_offset_ms": 4.2,
    "encode_ms_avg": 1.8, "encode_ms_max": 5.4, "bytes_written": 52428800,
    "duration_ms": 30000.0, "encoder_error": null }

capture.stop {}
→ { "ok": true, "status": "ok", "error_code": null, "path": ".../saved/takes/take01.webm",
    "frames_captured": 3600, "frames_encoded": 3600, "dropped_frames": 0,
    "failure_report": null, "input_recording": { "enabled": true, "steps": 3600, ... },
    "take_record": ".../saved/takes/take01.take.json", "take_record_error": null }
```

- `out` is confined under the same output roots as `render.out_start` (project root, system temp dir,
  and `.regia/agent.toml` `output_roots`; no `..` and no symlink escape). If `out` has no extension,
  the extension for the resolved codec (`.mkv` or `.webm`) is appended.
- `width` and `height` must be even integers in `16..=8192`. When omitted, they default to the primary
  window's physical size (rounded down to even) or `1920x1080`.
- `fps` (default `60`) and optional `fps_den` (default `1`) set the rational target frame rate (for
  example `fps: 60000, fps_den: 1001` for 59.94 fps; effective rate must be `<= 1000` fps).
- `hud` (default `true`) controls whether window overlays/HUD are composited during offscreen capture.
- When the primary SDR window's physical size matches `(width, height)`, live capture taps the rendered
  window texture directly before `present()` with zero extra scene draw; otherwise (or in headless
  mode) it renders offscreen at `(width, height)`.

## Asynchronous GPU readback ring and GPU I420 packing

- `ring_depth` (`2..=16`, default `4`) sets the number of `MAP_READ | COPY_DST` staging buffers in
  `regia_render::AsyncReadbackRing`.
- Every frame polls completed mappings with non-blocking `PollType::Poll`, drains ready buffers in FIFO
  order into pooled CPU `Vec<u8>` allocations (`FrameBufferPool`), and enqueues the new frame into the
  next free staging slot. The render thread never calls a blocking `Wait` during capture.
- When `gpu_i420` is `true` (default), a compute pass (`live_capture_i420.wgsl`) packs RGBA8/BGRA8
  frames into tightly packed BT.709 limited-range I420 on the GPU before PCIe readback (2.67x smaller
  readback: 5.53 MiB at 2560x1440, 12.44 MiB at 3840x2160) with zero CPU color conversion.
- When all `ring_depth` slots are occupied, the frame is dropped immediately without stalling and
  counted in `drops.readback_ring`.

## Royalty-free codecs and containers

Following Spec 50 § 1 and ADR-1593, live capture accepts only royalty-free containers (`.mkv`, `.webm`)
and codecs. Patent-pooled codecs (`h264`, `hevc`, `h265`, `prores`, `dnxhr`, `aac`, `mp3`) are refused
with `capture_codec_patented`, and non-royalty-free containers (`.mp4`, `.mov`, `.avi`, `.ts`) are
refused with `capture_container_unsupported`.

| `codec` | Container | Video | Audio | Backend |
|---|---|---|---|---|
| `auto` | `.webm` / `.mkv` | Picks `av1_nvenc` -> `ffv1` (`<= 1440p`) -> `raw_mkv` | Per resolved codec | Automatic |
| `av1_nvenc` | `.webm` | Visually lossless AV1 (`constqp 16`, BT.709) | Opus 256 kbps | `ffmpeg` Matroska pipe (desktop) |
| `ffv1` | `.mkv` | Lossless FFV1 v3 (`slices 16`, CRC-32, BT.709) | Lossless `pcm_s16le` | `ffmpeg` Matroska pipe (desktop) |
| `vp9` | `.webm` | Visually lossless VP9 (`realtime`, CRF 18, BT.709) | Opus 256 kbps | `ffmpeg` Matroska pipe (desktop) |
| `raw_mkv` | `.mkv` | Lossless `V_UNCOMPRESSED` I420 (BT.709) | Lossless `A_PCM/FLOAT/IEEE` | Pure Rust in-process (all platforms) |
| `av1_sw` | `.webm` | In-process AV1 (`rav1e`) | In-process Opus | Pure Rust (`media-encode` feature) |

All pipe backends spawn `ffmpeg` as a separate process over stdin (ADR-267 non-copyleft boundary; no
GPL/LGPL linkage) and rename the `.part` file atomically on clean completion.

## Synchronized game audio

- On desktop hosts with hardware audio (`audio_mode: "live_tap"`), `regia_audio` installs a lock-free
  SPSC ring tap on the main output track after the limiter. The audio thread never allocates or blocks;
  ring overflows increment `drops.audio_samples`.
- On headless hosts (`audio_mode: "offline_pump"`), the capture controller pumps `Audio::render_offline`
  using an exact rational sample accumulator locked to the captured video frame count (zero cumulative
  drift over long takes).
- The encoder thread interleaves 20 ms stereo audio packets with video blocks in monotonic presentation
  order and reports `av_sync_offset_ms` and `max_av_sync_offset_ms`.

## Drop counter and hard failure report

Drops are tracked across five independent failure points in `drops`:

- `readback_ring`: GPU staging ring full (all `ring_depth` slots in flight).
- `encoder_queue`: bounded encoder-thread queue full (`queue_depth` frames pending).
- `readback_error`: GPU buffer map or render error.
- `pacing`: real-time wall-clock frame interval exceeded `1.5x` the target period (`pacing: "realtime"`).
- `audio_samples`: stereo frames dropped by the audio capture tap ring or audio channel.

When `fail_on_drop` is `true` (default) and any video frame or audio sample drops (or the encoder fails),
`capture.stop` returns:

- `ok: false`
- `status: "failed"`
- `error_code: "capture_frames_dropped"` (or `"capture_encode_failed"`)
- `failure_report: { code, summary, dropped_frames, dropped_audio_samples, drops, events, events_truncated, hint }`

`capture.status` preserves `last_report` after stop so automation can inspect the failure report at any
time.

## Take record

`capture.stop` writes `<take stem>.take.json` beside the take and returns its path in `take_record`. The
record keeps the reply's facts under the reply's names and adds what is needed to use the take after the
engine exits: `sha256` and `bytes` of the video, `started_utc`, `engine_version`, `project_id`, `scene`, the
`color` tags, and the `.frec` input recording with its own hash. Paths inside it are relative to its folder.
Every field: `docs/formats/take-record.md`.

- Failed takes get a record too, with `status: "failed"`, the `error_code` and the `failure_report`.
- After an encoder error there is no finished video: `bytes` is `0` and `sha256` is empty.
- When the record cannot be written, the take stands: `take_record` is `null` and `take_record_error` says why.
- `capture.stop` reads the whole video once to hash it. For large `raw_mkv` takes (about 750 MB per second of
  2160p60 video), pass a longer request `timeout_ms`.
- Takes that differ only in their extension share one record, which names its take in `path`.

## Simultaneous input recording and deterministic offline re-render

Pass `record_inputs: true` to `capture.start` to record player-0 action values per fixed step into a
`.frec` file (default `<out stem>.frec`, or confined `input_path`) while capturing live. Optional
`input_seed` (default `0`), `input_actions` (defaults to all `InputConfig` actions), and `input_level`
populate the `.frec` header. When `DemoWorldPlugin` is installed, tick 0 and periodic world keyframe
snapshots (`input_keyframe_interval`, default `60` steps) are embedded in the `.frec` file.

To re-render the exact recorded take offline at higher quality (for example 4K with supersampling,
Cinematic profile, or 16-bit EXR):

```json
demo.play { "path": "saved/takes/take01.frec", "start": "render_out" }
→ { "queued": false, "pending": 0, "armed": true, "start": "render_out", "steps": 3600 }

render.out_start {
  "out": "saved/renders/take01_hq",
  "width": 3840,
  "height": 2160,
  "fps": 60,
  "frames": 3600,
  "supersample": 2,
  "warmup_frames": 0
}
```

`demo.play { start: "render_out" }` holds the recording until `render.out_start` finishes arming and
warmup, restores the tick-0 snapshot (when present), clears the `FixedTime` accumulator, and begins
`InputRecorder` playback on step 0 so frame 0 aligns with step 0 and repeated re-renders produce
identical `frame_hashes`.

## Errors

| Code | JSON-RPC | Meaning |
|---|---|---|
| `capture_already_running` | `-32602` | `capture.start` called while a live capture session is active. |
| `capture_not_running` | `-32001` | `capture.stop` called while no live capture session is active. |
| `capture_no_renderer` | `-32004` | World lacks `RenderDevice` or `LiveCaptureBridge` (`RenderPlugin`). |
| `capture_audio_unavailable` | `-32004` | `audio: true` requested without `AudioPlugin`. |
| `capture_codec_patented` | `-32602` | Patent-pooled or proprietary codec refused (Spec 50 § 1). |
| `capture_codec_unknown` | `-32602` | Unrecognized `codec` value. |
| `capture_container_unsupported` | `-32602` | Non-royalty-free container extension or extension mismatched with codec. |
| `capture_encoder_unavailable` | `-32004` | Chosen encoder backend unavailable on this host or feature set. |
| `capture_encoder_start` | `-32603` | Encoder thread or subprocess failed to start. |
| `capture_bad_size` | `-32602` | Odd width/height or outside `16..=8192`. |
| `capture_bad_fps` | `-32602` | Zero, non-integer, or `> 1000` fps. |
| `capture_bad_audio_rate` | `-32602` | Audio sample rate outside `8000..=192000` Hz. |
| `capture_bad_ring_depth` | `-32602` | `ring_depth` outside `2..=16`. |
| `capture_bad_queue_depth` | `-32602` | `queue_depth` outside `2..=180`. |
| `capture_bad_pacing` | `-32602` | `pacing` not `"realtime"` or `"fixed"`. |
| `capture_bad_params` | `-32602` | Invalid `input_path` extension or encoder setting. |
| `capture_inputs_unavailable` | `-32004` | `record_inputs: true` requested without `InputRecordingPlugin`. |
| `capture_inputs_busy` | `-32602` | `InputRecorder` already recording or playing. |
| `capture_io` | `-32603` | Directory, media file, or `.frec` write failed. When only the `.frec` failed at `capture.stop`, the video is still finished and its take record says `failed` with this code. |
| `capture_frames_dropped` | `-32603` | Hard failure code in `capture.stop` report when frames or audio dropped. |
| `capture_encode_failed` | `-32603` | Hard failure code in `capture.stop` report on encoder thread/subprocess error. |
