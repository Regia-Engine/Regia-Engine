# Simulation-driven sound emitters and event hooks

`regia_framework::sim_event_audio::SimEventAudioPlugin` (feature `client`, opt-in: add after `AudioPlugin`) connects simulation state to data-driven sound cues through the `SimEventAudioBank` resource and deterministic fixed-step models in `regia_audio::sim_sounds`. Every cue name, threshold, curve, bus, and per-step budget lives in data (`SimEventAudioBank`, RON `format_version: 1`) so any project can supply its own assets without engine-side hooks. ADR-15931 holds the design and equations. The names, units, ranges and defaults that sounds are authored against are in [Contracts for sounds and models](film-contracts.md).

## Fire sound emitter

Attach `FireSoundEmitter` (with `Transform`) to any fire entity. Each fixed step, `SimEventAudioPlugin` resolves the fire's effective diameter (`fire_size_m`) and local crossflow air speed (`airspeed_m_s`) from its `FireVfxBinding`:

- `FireVfxBinding::Manual`: uses the component's `fire_size_m` and `airspeed_m_s` fields directly.
- `FireVfxBinding::VfxInstance { instance_id, size_scale }`: reads the live `VfxScene` instance's bounding radius and combines its motion with `SceneWind` (plus gusts) and `WindAutoSources`.
- `FireVfxBinding::EffectInputs { size_input, airspeed_input }` (`airspeed_input` is optional): reads named float inputs from `EffectInputDrive` (`.vfx.ron` v9 inputs), with optional `SceneWind` crossflow fallback.
- `FireVfxBinding::FireLight { index, radius_to_size }`: derives fire diameter from a `FireLights` entry's live flicker-scaled radius and adds local `SceneWind` crossflow.

From `(fire_size_m, airspeed_m_s)`, `FireSoundModel` drives a continuous roar loop (roar level in dB scales logarithmically with fire size and crossflow air speed; roar pitch shifts inversely with fire size from puffing frequency scaling and rises with flow velocity) and emits deterministic inhomogeneous-Poisson crackle one-shots whose rate rises with fire size and air speed.

## Cooling-metal tick emitter

Attach `CoolingTickEmitter` (with `Transform`) to a hot body (such as a cooling hull, exhaust, or structure). Each fixed step, `CoolingTickModel` advances temperature by exact exponential Newton cooling with `time_constant_s` toward `ambient_temp_c` (when `auto_cool` is true; otherwise external simulation code updates `temperature_c` directly). Both tick rate (Hz) and tick pitch fall monotonically as temperature drops toward `stop_temp_c`, and tick emission stops completely once `temperature_c <= stop_temp_c`. Tick arrival times are sampled from a deterministic per-entity Poisson process seeded from the emitter's seed.

## Simulation event hooks

All four hooks run deterministically in `FixedUpdate` (`SimEventAudioSet::Hooks`), respect per-source cooldowns and per-step voice caps, and log every triggered cue into `SimEventAudioState::recent()` (ring buffer of 128 `SimEventRecord` entries):

- **Air wake (`air_wake`)**: fires when a fast body passes near the listener. Automatic sources come from `CameraBody` entities, `AirWakeSource` components, and fast `WindAutoSources` vehicles; simulation code can also write `AirWakeEvent` messages directly. Level and pitch scale with body speed and wake gust magnitude.
- **Creature startle (`startle`)**: fires when a loud or fast `StartleStimulator` (or `StartleStimulus` message, or fast `CameraBody` / `AirWakeSource`) approaches an idle `StartleableCreature` within range. Loudness attenuates with inverse-square distance (`-20 * log10(distance)`). When loudness or body speed exceeds the creature's thresholds, the creature transitions to `CreatureStartleState::Fleeing`, moves away on subsequent fixed steps, emits `CreatureStartled`, and plays its configured flee cue (defaulting to `bank.startle.default_cue`). ADR-1502 `Bird` entities are also observed automatically: when a `Bird` transitions from perched to startled/flushed, its flee cue plays at the bird's position.
- **Shock shake (`shock_shake`)**: consumes `ShockArrived` messages emitted by `ShockShakePlugin` (ADR-1502) on the exact fixed step a delayed blast or sonic shock arrives at the camera/listener, playing the `bank.shock_shake` cue scaled by arrival energy and wave kind (`blast`, `seismic` or `airblast`).
- **Limb-bend creaks (`limb_creak`)**: enables bend reporting on `regia_render::foliage_dynamics::FoliageDynamicsRuntime` at `bank.limb_creak.bend_threshold_rad` (leaving zero overhead when no bank or plugin is active) and also consumes explicit `LimbBendEvent` messages. Limbs bending past the threshold with angular rate above `min_bend_rate_rad_s` play a data-driven creak cue whose level scales with bend excess/stress and whose pitch scales inversely with limb radius.

## Inspect live state

`audio.sim_events` returns the live `SimEventAudioBank`, fixed-step counters and recent event log (`state`), and sorted summaries of all live `fires`, `cooling` emitters, and startleable `creatures`.

```json
{ "method": "audio.sim_events", "params": {} }
→ { "bank": { "format_version": 1, "enabled": true, "air_wake": { ... }, "startle": { ... }, "shock_shake": { ... }, "limb_creak": { ... } },
    "state": { "step": 120, "stats": { "steps": 120, "fire_crackles": 4, "cooling_ticks": 6, "air_wake_cues": 1, "startle_cues": 1, "shock_cues": 1, "limb_creak_cues": 2, "voices_started": 15, "dropped_by_budget": 0, "cooled_down": 0 }, "recent": [ ... ] },
    "fires": [ ... ],
    "cooling": [ ... ],
    "creatures": [ ... ] }
```

## Configure the bank

`audio.sim_events_set` replaces the live `SimEventAudioBank` from validated RON (`ron`), toggles master `enabled`, and/or clears counters and the recent ring (`reset_stats`).

```json
{ "method": "audio.sim_events_set", "params": { "ron": "(format_version: 1, enabled: true, air_wake: (cue: \"air_wake_whoosh\"))", "enabled": true, "reset_stats": false } }
→ { "before": { ... }, "after": { ... } }
```

## Probe fire and cooling models offline

`audio.fire_probe` evaluates `FireSoundSpec` for `fire_size_m` and optional `airspeed_m_s`, and optionally runs `steps` fixed steps of duration `dt_s` with deterministic `seed` without mutating world state.

```json
{ "method": "audio.fire_probe", "params": { "fire_size_m": 2.5, "airspeed_m_s": 40.0, "steps": 120, "dt_s": 0.0166667, "seed": 7 } }
→ { "active": true, "fire_size_m": 2.5, "airspeed_m_s": 40.0, "roar_db": 4.2, "roar_pitch": 1.15, "crackle_hz": 12.8, "steps": 120, "crackles_fired": 24, "crackle_steps": [ ... ] }
```

`audio.cooling_probe` evaluates exponential cooling and deterministic random tick timing from `initial_temp_c` over `steps` steps of duration `dt_s` with optional `seed`, `ambient_temp_c`, `stop_temp_c`, `reference_temp_c`, and `time_constant_s`.

```json
{ "method": "audio.cooling_probe", "params": { "initial_temp_c": 450.0, "steps": 600, "dt_s": 0.0166667, "seed": 9, "ambient_temp_c": 20.0, "stop_temp_c": 55.0, "reference_temp_c": 500.0, "time_constant_s": 12.0 } }
→ { "initial_temp_c": 450.0, "final_temp_c": 206.9, "active": true, "initial_rate_hz": 5.3, "final_rate_hz": 1.4, "initial_pitch": 1.38, "final_pitch": 1.02, "steps": 600, "ticks_fired": 28, "tick_steps": [ ... ] }
```

## Trigger a simulation sound event

`audio.trigger_sim_event` queues one `kind` (`air_wake`, `startle`, `shock_shake`, or `limb_creak`) into the live world so fixed-step tests and playtests can verify cue routing deterministically.

- Common parameters: `kind` (required), `position` (`[x, y, z]`), `source_id` (integer).
- `air_wake`: `speed_m_s` (0..=5000), `gust_m_s` (0..=500).
- `startle`: `velocity` (`[vx, vy, vz]`), `loudness_db` (-120..=60).
- `shock_shake`: `energy` (0.01..=1000).
- `limb_creak`: `bone` (0..=65535), `bend_rad` (0..=3.2), `bend_rate_rad_s` (0..=100), `stress_ratio` (0..=10), `radius_m` (0.002..=2).

```json
{ "method": "audio.trigger_sim_event", "params": { "kind": "limb_creak", "position": [0.0, 2.0, 0.0], "source_id": 4, "bone": 2, "bend_rad": 0.35, "bend_rate_rad_s": 0.45, "stress_ratio": 0.6, "radius_m": 0.08 } }
→ { "queued": "limb_creak", "source_id": 4, "bone": 2 }
```

## Error codes

| Code | When |
|---|---|
| `F0013` | No `Audio` resource in the app (`audio.sim_events`, `audio.sim_events_set`, `audio.trigger_sim_event`). |
| `sim_sound_bad_param` | A parameter is missing, of the wrong type, non-finite, or outside its allowed range. |
| `sim_sound_name` | A required bus or name field in a spec or bank is empty. |
| `sim_sound_not_installed` | `SimEventAudioPlugin` or `SimEventAudioBank` is not installed in this app. |
| `sim_sound_parse` | The `ron` text passed to `audio.sim_events_set` could not be parsed. |
| `sim_sound_unknown_kind` | The `kind` passed to `audio.trigger_sim_event` is not `air_wake`, `startle`, `shock_shake`, or `limb_creak`. |
| `sim_sound_value` | A numeric field in a spec or bank is non-finite or out of range. |
| `sim_sound_version` | The `format_version` of a `SimEventAudioBank` RON document is not 1. |

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the sections above document each parameter's range and meaning.

```json
audio.sim_events {}
audio.sim_events_set { "enabled": true, "reset_stats": false }
audio.fire_probe { "fire_size_m": 2.0, "airspeed_m_s": 25.0, "steps": 60, "seed": 7 }
audio.cooling_probe { "initial_temp_c": 450.0, "steps": 120, "time_constant_s": 10.0, "seed": 7 }
audio.trigger_sim_event { "kind": "startle", "position": [0.0, 1.0, 0.0], "velocity": [120.0, 0.0, 0.0], "loudness_db": 18.0, "source_id": 1 }
```
