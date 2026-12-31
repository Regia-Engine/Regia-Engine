# Audio editor tools (agents)

`audio.editor_tools` exercises Regia's audio editor tooling without requiring a live audio output
device: pitch-preserving WSOLA shuttle (`0.25x..=4x`, forward or reverse) and J/K/L stepping,
declicked forward/reverse scrub windows, and 32-bit IEEE float WAV headroom preservation above
0 dBFS.

Timeline waveforms (`editor.seq_waveform`) and timeline J/K/L shuttle (`editor.seq_transport`)
complement this surface inside the editor's Sequence Curves panel.

## Method: `audio.editor_tools`

`audio.editor_tools { operation, ... }` (read-only, permission `read`). MCP tool
`audio_editor_tools`.

### Operation `shuttle`

Renders a test tone through `regia_audio::shuttle_render` (reusing WSOLA from
`regia_audio::timestretch`) at a signed speed in `[-4, -0.25]` or `[0.25, 4]`, measures its
fundamental frequency, and optionally traces a J/K/L key sequence through `ShuttleState`.

```json
{
  "method": "audio.editor_tools",
  "params": {
    "operation": "shuttle",
    "speed": 2.0,
    "preserve_pitch": true,
    "hz": 440.0,
    "secs": 1.0,
    "jkl": ["l", "l", "l", "k", "j", "j"]
  }
}
```

Result:

```json
{
  "operation": "shuttle",
  "speed": 2.0,
  "reverse": false,
  "preserve_pitch": true,
  "sample_rate": 48000,
  "hz": 440.0,
  "measured_hz": 440.1,
  "pitch_error": 0.0002,
  "frames": 24000,
  "jkl_speeds": [1.0, 2.0, 4.0, 0.0, -1.0, -2.0]
}
```

### Operation `scrub`

Extracts a scrub grain via `regia_audio::scrub_window`. With `reverse: true`, plays the window
ending at `cursor_frame` (or `cursor_secs`) in reverse order (`cursor - 1` down to
`cursor - len`), zero-padded past frame 0 and faded over `fade_secs`.

```json
{
  "method": "audio.editor_tools",
  "params": {
    "operation": "scrub",
    "samples": [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
    "sample_rate": 100,
    "cursor_frame": 6,
    "window_secs": 0.04,
    "fade_secs": 0.0,
    "reverse": true
  }
}
```

Result:

```json
{
  "operation": "scrub",
  "reverse": true,
  "sample_rate": 100,
  "frames": 4,
  "peak": 0.6,
  "first_sample": 0.6,
  "last_sample": 0.3,
  "preview": [0.6, 0.5, 0.4, 0.3]
}
```

### Operation `float_wav_roundtrip`

Records finite `f32` audio (either explicit `samples` or a test tone at `gain_db`, default
`+6.0` dBFS) into `FloatTakeRecorder`, encodes as 32-bit IEEE float WAV
(`WAVE_FORMAT_IEEE_FLOAT = 3`), reopens via both `decode_wav_f32` and
`SoundAsset::from_bytes_static_with_limits`, and reports peak headroom and bit-exactness.

```json
{
  "method": "audio.editor_tools",
  "params": {
    "operation": "float_wav_roundtrip",
    "gain_db": 6.0,
    "channels": 1,
    "sample_rate": 48000,
    "frames": 1024
  }
}
```

Result:

```json
{
  "operation": "float_wav_roundtrip",
  "channels": 1,
  "sample_rate": 48000,
  "frames": 1024,
  "format_tag": 3,
  "bits_per_sample": 32,
  "recorded_peak": 1.9952,
  "recorded_peak_dbfs": 6.0,
  "reopened_peak": 1.9952,
  "reopened_peak_dbfs": 6.0,
  "sound_asset_peak": 1.9952,
  "max_abs_diff": 0.0,
  "bit_exact": true
}
```

## Timeline waveforms and shuttle (`editor.seq_waveform`, `editor.seq_transport`)

- `editor.seq_waveform` decodes native source PCM at the source sample rate (never resampled
  playback), caches base peaks atomically under `.regia/derived/waveforms/<hash>.wpeak`,
  discards and rebuilds truncated or corrupt cache files, and returns `status`, `rms`,
  `cache_hits`, and `cache_discards`. Pass `allow_error: true` to inspect a settled decode
  failure (`{ status: "failed", settled: true, error }`) instead of receiving
  `seq_waveform_no_sound`.
- `editor.seq_transport` steps shuttle speed on repeated `play` (`1x -> 2x -> 4x`) or `reverse`
  (`-1x -> -2x -> -4x`) calls, and accepts `{ op: "shuttle", speed }` for signed speeds in
  `-4..=4` (`0` pauses).

## Errors

| Code | Meaning |
|---|---|
| `audio_editor_bad_op` | Missing, unknown or out-of-range operation or parameter in `audio.editor_tools`. |
| `shuttle_speed` | Shuttle speed is non-finite or outside `0.25..=4.0` in magnitude. |
| `shuttle_empty` | Shuttle or scrub received an empty PCM buffer. |
| `shuttle_channels` | Shuttle or scrub requires 1 or 2 interleaved channels in complete frames. |
| `shuttle_window` | Scrub `window_secs` is outside `(0, 2]` or `fade_secs` is negative/non-finite. |
| `shuttle_sample_rate` | Sample rate is 0 or exceeds 384,000 Hz. |
| `seq_transport_bad_speed` | `editor.seq_transport` `shuttle` received an out-of-range speed. |
