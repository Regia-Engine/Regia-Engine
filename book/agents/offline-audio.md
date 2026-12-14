# Offline audio checks and one-shot synthesis

`audio.offline_tools` works without an audio device or mixer. It requires play permission and
is a heavy request. It adds no asset format.

```json
{"method":"audio.offline_tools","params":{"operation":"levels","samples":[0,0.5,-1,0],"channels":1,"sample_rate":48000}}
```

For `levels`, give `samples` (interleaved PCM, at most 65536 samples) or a project-relative
`path` to a WAV or another supported sound. Files use the existing bounded sound decoder and
are measured as stereo playback frames, including duplicated mono. `channels` and `sample_rate`
apply only to inline samples. Peak is linear sample peak, preserving overs above 1; use the LUFS
meter for true peak and perceived loudness. `clipped_samples` counts magnitude >= 1.
A silent frame has every channel at or below `silence_threshold` (linear, default 0.001).
Results include frame count, rate, peak, per-channel peaks, RMS, clipped samples, total silent
frames and leading/trailing/longest silent runs. Silence durations are frame counts / sample rate.

```json
{"method":"audio.offline_tools","params":{"operation":"one_shot","settings":{"seed":17,"start_hz":440,"end_hz":55,"noise_mix":0.7},"out_dir":"build/sfx"}}
```

`one_shot` mixes a linear frequency sweep and seeded white noise under a linear attack/release
envelope. Defaults: 48000 Hz, 12000 frames, seed 0, 220 to 55 Hz, noise mix 0.5, gain 0.8,
attack 240 frames, release 11760 frames. First and last samples are zero. Settings accept only
known fields. Rates are 8000..192000, frequencies strictly between zero and Nyquist, gain and
noise mix in [0,1], envelope lengths 1..frames, duration 2 frames..10 seconds. Integer seeds and
deterministic oscillator math reproduce the same samples. It has no loop seam crossfade.
The response includes settings and levels. Optional `out_dir` writes an atomic mono PCM16 WAV
with a settings-derived filename; it obeys the same confined output roots as loopgen.

Errors: `F0002` for invalid operation, settings, PCM, thresholds, decode failure or rejected
paths (message prefix `audio_tool_params` for audio validation); `F0003` for a missing project
file; `F0001` for output IO. A levels call never repairs, normalizes or overwrites its input.

Tests: `cargo test -p regia_audio --test offline_tools`; agent dispatch coverage and
`audio::offline_tool_tests` exercise the protocol without an audio plugin.
