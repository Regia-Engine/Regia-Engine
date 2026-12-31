# Multirotor audio

Generic real-time procedural sound synthesis for multirotor aircraft and jet-boosted drones (ADR-15930).
Put `regia_audio::RotorAudio` and `regia_audio::RotorAudioInputs` on an entity with a `Transform`
(`AudioEmitter` and `RotorAudioInputs` are added automatically via `#[require]` when omitted) and add
`regia_audio::RotorAudioPlugin` alongside `AudioPlugin`.

## Inputs

`RotorAudioInputs` is a plain `Copy` struct and ECS component so any flight controller or gameplay loop
can drive the synthesizer without coupling to audio internals:

- `rotor_count`: active rotor entries (`0..=8`).
- `rotors[i]`: `{ rpm, load }` — shaft speed in revolutions per minute (`>= 0`) and normalized aerodynamic/electrical
  load (`0.0..=1.0`).
- `jet_boost`: normalized thruster / jet-boost drive (`0.0..=1.0`; `0` is silent).
- `airspeed_mps`: airspeed through the surrounding air in m/s (`>= 0`).

## Synthesis model

Each fixed step (`FixedUpdate`), `rotor_audio_step` advances the pure, allocation-free `RotorAudioModel`
through fixed-step one-pole smoothers. Each audio block, `RotorSynthCore` renders directly inside the
kira mixer thread with per-sample one-pole smoothing on every frequency, amplitude, brightness, and
spatial parameter so rapid RPM or load changes never produce zipper noise:

- **Blade-pass tones.** Per active rotor, fundamental `f_BPF = (rpm / 60) * blades` plus band-limited
  harmonics `h * f_BPF` (`h = 1..=harmonics`). Higher load raises both amplitude and spectral brightness
  (flatter harmonic roll-off exponent `h^-sigma` and a rising TPT state-variable low-pass cutoff).
- **Electric motor whine.** Per active rotor, brushless electrical commutation fundamental
  `f_elec = (rpm / 60) * (pole_count / 2)` (even `pole_count` in `2..=64`) plus configured harmonic orders
  (default `[1, 2, 3, 4, 6]`), scaling in amplitude and brightness with load.
- **Multi-rotor beating.** Every rotor keeps independent `f64` continuous phase accumulators. Summing
  rotors at slightly different RPMs produces natural acoustic beating at `|f_BPF,i - f_BPF,j|`.
- **Jet-boost layer.** Two-band turbulent mixing noise (low-mid rumble bandpass + high-frequency exhaust
  hiss bandpass) plus an optional turbine spool tone whose level and filter centers sweep upward with
  `jet_boost`.
- **Air-wake layer.** Two-stage cascaded bandpass broadband noise whose level and Strouhal center
  frequency rise smoothly with `airspeed_mps` above `min_speed_mps`.
- **Spatialization.** Each active drone plays on its entity's existing `AudioEmitter` track through
  `Audio::start_rotor_emitter`, receiving distance attenuation, stereo panning, binaural HRTF, occlusion
  low-pass, spectral occlusion, zone/portal routing, medium air absorption, and Doppler pitch shift.
- **CPU telemetry.** Each live voice records lock-free render timing (`blocks_rendered`,
  `frames_rendered`, `avg_ns_per_sample`, `avg_us_per_frame_16ms`, `last_us_per_frame_16ms`,
  `peak_us_per_frame_16ms`, `cpu_load_percent`).

Built-in presets (`RotorAudioConfig::by_preset`): `quadcopter` (4 rotors, 2 blades, 14 poles),
`hexacopter` (6 rotors, 3 blades, 14 poles), and `boosted_drone` (4 rotors, 3 blades, 14 poles, higher
reference RPM, jet-boost and high-speed air-wake tuned for 140+ m/s flight).

## `audio.rotor_audio`

`{ entity? }`. Returns `{ plugin, budget: { max_voices, max_distance } | null, counts: { active, silent },
digest, drones, rejected }`.

Each drone entry reports `entity`, `name`, `active`, `distance`, `voice_live`, `steps`, `voices_started`,
`voices_stopped`, `problem`, `digest`, `inputs`, `params` (`active_rotors`, `rpm_spread`, `beat_hz_min`,
`beat_hz_max`, `total_level_db`, per-rotor `shaft_hz`, `blade_pass_hz`, `electrical_hz`, `blade_amplitude`,
`blade_level_db`, `blade_brightness`, `blade_rolloff_exponent`, `blade_cutoff_hz`, `motor_amplitude`,
`motor_level_db`, `motor_brightness`, `jet_boost`, `air_wake`), and `cpu` (`blocks_rendered`,
`frames_rendered`, `sample_rate`, `avg_ns_per_sample`, `avg_us_per_frame_16ms`, `last_us_per_frame_16ms`,
`peak_us_per_frame_16ms`, `cpu_load_percent`).

## `audio.rotor_audio_set`

`{ entity?, preset?, blades?, pole_count?, rotor_count?, rotors?, jet_boost?, airspeed_mps?, remove?, budget? }`.
Attaches, configures, drives (`RotorAudioInputs`), or removes (`remove: true`) multirotor audio on `entity`,
and/or updates `RotorAudioBudget { max_voices?, max_distance? }`. Returns `{ entity, changed, budget }`.

```json
{"method": "audio.rotor_audio_set", "params": {"entity": 4294967297, "preset": "quadcopter", "rotors": [{"rpm": 6000, "load": 0.7}, {"rpm": 6060, "load": 0.7}, {"rpm": 5970, "load": 0.7}, {"rpm": 6030, "load": 0.7}]}}
```

## `audio.rotor_audio_probe`

Offline (no world or audio device needed): settles the model at the requested configuration and drive
inputs and returns `{ name, config, params, render, digest }`.

Params: `{ preset?, blades?, pole_count?, rotor_count?, rpm?, load?, rotors?, jet_boost?, airspeed_mps?,
render_ms? }`. When `render_ms > 0` (up to 500 ms), also renders PCM offline through `RotorSynthCore` at
48 kHz and populates `render: { frames, sample_rate, rms_db, peak_db, spectral_centroid_hz, cpu }`.

```json
{"method": "audio.rotor_audio_probe", "params": {"preset": "boosted_drone", "blades": 3, "pole_count": 14, "rotors": [{"rpm": 6000, "load": 0.8}, {"rpm": 6060, "load": 0.8}], "jet_boost": 0.5, "airspeed_mps": 90, "render_ms": 50}}
```

## Error codes

| Code | When |
|---|---|
| `rotor_audio_bad_config` | A configuration value is out of range or invalid (for example an odd `pole_count`, zero `blades`, or inverted roll-off). |
| `rotor_audio_bad_input` | A drive input, `rotors` array length (`1..=8`), or budget field is non-finite, fractional where an integer is required, or out of range. |
| `rotor_audio_no_plugin` | `RotorAudioPlugin` is not installed in the running app (`audio.rotor_audio_set`). |
| `rotor_audio_unknown_preset` | `preset` is not one of `quadcopter`, `hexacopter`, or `boosted_drone`. |
| `F0003` | No such entity. |

## Tests

- `regia_audio` unit tests (`rotor_audio::tests`, `rotor_audio::synth::tests`): config validation,
  deterministic parameter digest, non-finite input sanitization, TPT SVF unity bandpass gain and sweep
  stability, soft ceiling linearity and bound.
- `crates/regia_audio/tests/rotor_audio.rs`: spectral blade-pass frequency `(rpm / 60) * blades` and
  electrical whine `(rpm / 60) * (pole_count / 2)`, load raising level and spectral centroid, four-rotor
  beating envelope depth and beat frequency, zero zipper noise across fast 60 Hz RPM/load/boost/airspeed
  jumps, jet-boost and air-wake level and band scaling, spatialization through `AudioEmitter` (distance,
  panning, Doppler shift, occlusion low-pass, CPU telemetry), and `RotorAudioPlugin` budget & despawn.
- `crates/regia_audio/tests/rotor_audio_alloc.rs`: zero steady-state heap allocations in
  `RotorAudioModel::step` and `RotorSynthCore::render_mono`.
- `crates/regia_agent/tests/audio_rotor.rs`: end-to-end JSON-RPC verification of `audio.rotor_audio_set`,
  `audio.rotor_audio`, and `audio.rotor_audio_probe`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
audio.rotor_audio {}
audio.rotor_audio_set { "entity": 4294967297, "preset": "quadcopter", "rotors": [{ "rpm": 6000, "load": 0.7 }, { "rpm": 6060, "load": 0.7 }] }
audio.rotor_audio_probe { "preset": "quadcopter", "rpm": 6000, "load": 0.8, "render_ms": 20 }
```
