# Sound, rotor, hover, drone and tree-break contracts

Sounds and models are authored against the names on this page. Until the alpha, a name, unit or default here changes only with a line in the weekly release notes. The test `film_contracts` in `regia_agent` reads these tables and fails when one of them and the code disagree, in either direction.

How to read the tables:

- Each table has an identifier in an HTML comment above it. The test uses it to find the table.
- **Range** in the bank and spec tables is what `validate()` accepts. A value outside it is refused with `sim_sound_value`. `>stop_temp_c..=10000` means above the value of that other field. `non-empty` text is refused when it is blank; `any` text may be empty, which plays nothing.
- **Range** in the other tables says which values occur, or what an input is clamped to.
- `optional` marks a field that may be absent. `-` marks a value without a unit.
- Lengths are in meters and positions are in world space, right-handed, +Y up.

One word is used in two places. The **air-wake cue** (`air_wake` in the event sound bank) is a one-shot for a body that passes the listener. The **air-wake layer** (`air_wake` in a rotor configuration) is the broadband noise of a running rotor. They share no fields. Speed through the air is `airspeed` in the hover drive, `airspeed_mps` in the rotor inputs and `airspeed_m_s` in the fire emitter; all three are meters per second.

## Sound hooks

`SimEventAudioPlugin` turns simulation events into cues. The [simulation event sounds](sim-event-audio.md) page explains the behavior and the agent methods. The cue is looked up by name: a cue of the live mixer, then a cue asset, then a sound asset. A name that resolves to nothing is logged with `started: false` and is not an error, so a project may leave a hook without a recording.

### Event kinds

`kind` in the event log of `audio.sim_events`.

<!-- contract: event_kinds -->
| Name | When it fires |
|---|---|
| `fire_crackle` | A burning `FireSoundEmitter` draws a crackle from its seeded random process. |
| `cooling_tick` | A `CoolingTickEmitter` above its stop temperature draws a tick. |
| `air_wake` | A fast body passes the listener and its wake gust peaks. |
| `startle` | An idle creature is startled into fleeing, or a perched bird is flushed. |
| `shock_shake` | A shock wave reaches the listener, after its travel time. |
| `limb_creak` | A limb bends past the threshold at more than the minimum rate. |

### Bank

`SimEventAudioBank`, RON. Every section may be left out and then has its defaults.

<!-- contract: bank -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `format_version` | integer | - | `1..=1` | `1` | Version of the RON format. Another value is refused with `sim_sound_version`. |
| `enabled` | bool | - | - | `true` | Master switch for the four hooks. |
| `air_wake` | struct | - | - | `AirWakeSoundConfig` | Air-wake cue, below. |
| `startle` | struct | - | - | `StartleSoundConfig` | Startle cue, below. |
| `shock_shake` | struct | - | - | `ShockSoundConfig` | Shock cues, below. |
| `limb_creak` | struct | - | - | `LimbCreakConfig` | Limb creak cue, below. |

### Air wake

Section `air_wake`. Sources are camera bodies with a wake, `AirWakeSource` components, fast vehicles of `WindAutoSources`, and `AirWakeEvent` messages. When more sources pass in one step than the cap allows, the loudest play.

<!-- contract: air_wake -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `enabled` | bool | - | - | `true` | Switch for this hook. |
| `cue` | text | - | `any` | `air_wake_whoosh` | Cue of the pass. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus. |
| `min_speed_m_s` | number | m/s | `0..=5000` | `12` | Slower bodies are silent. |
| `min_gust_m_s` | number | m/s | `0..=500` | `1.5` | Weaker gusts are silent. |
| `reference_gust_m_s` | number | m/s | `0.1..=500` | `15` | Gust that plays at 0 dB. |
| `reference_speed_m_s` | number | m/s | `0.5..=5000` | `50` | Body speed that plays at pitch 1. |
| `db_per_doubling` | number | dB | `0..=24` | `6` | Level gained per doubling of the gust. |
| `min_db` | number | dB | `-100..=12` | `-30` | Quietest level. |
| `max_db` | number | dB | `min_db..=18` | `0` | Loudest level. |
| `pitch_range` | range | ratio | `0 < low <= high <= 8` | `(0.7, 1.8)` | Limits of the pitch. |
| `front_window_s` | number | s | `0.001..=10` | `0.25` | Time after the front of the wake arrives in which the cue may start. |
| `cooldown_steps` | integer | steps | `any` | `30` | Fixed steps before the same source may play again. |
| `max_per_step` | integer | - | `any` | `4` | Cues per fixed step. |
| `min_distance_m` | number | m | `0.01..=10000` | `3` | Distance with full level. |
| `max_distance_m` | number | m | `min_distance_m..=100000` | `250` | Silent beyond. |

### Creature startle

Section `startle`. The cue is the creature's own `flee_cue`, else the entry of `per_kind_cues` for its kind, else `default_cue`.

<!-- contract: startle -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `enabled` | bool | - | - | `true` | Switch for this hook. |
| `default_cue` | text | - | `any` | `creature_startle` | Cue of a kind without an entry. |
| `per_kind_cues` | map | - | `any` | `{"bird": "bird_startle"}` | Creature kind to cue name. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus. |
| `volume_db` | number | dB | `-100..=12` | `0` | Level. |
| `pitch_range` | range | ratio | `0 < low <= high <= 8` | `(0.92, 1.08)` | A seeded pitch is drawn from it. |
| `min_distance_m` | number | m | `0.01..=10000` | `3` | Distance with full level. |
| `max_distance_m` | number | m | `min_distance_m..=100000` | `160` | Silent beyond. |
| `cooldown_steps` | integer | steps | `any` | `60` | Fixed steps before the same bird may play again. A `StartleableCreature` has its own. |

### Shock

Section `shock_shake`. The cue plays when `ShockArrived` fires, so the delay of the wave is already in it. An empty `seismic_cue` or `airblast_cue` falls back to `blast_cue`.

<!-- contract: shock_kinds -->
| Name | When it fires |
|---|---|
| `blast` | A wave with one combined front arrives. Plays `blast_cue`. |
| `seismic` | The ground wave arrives. Plays `seismic_cue`. |
| `airblast` | The pressure wave in the air arrives, after the ground wave. Plays `airblast_cue`. |

<!-- contract: shock_shake -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `enabled` | bool | - | - | `true` | Switch for this hook. |
| `blast_cue` | text | - | `any` | `shock_blast` | Cue of a combined front, and the fallback. |
| `seismic_cue` | text | - | `any` | `shock_seismic` | Cue of the ground wave. |
| `airblast_cue` | text | - | `any` | `shock_airblast` | Cue of the air wave. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus. |
| `reference_amplitude` | number | m | `0.00001..=100` | `0.2` | Shake amplitude that plays at 0 dB. |
| `db_per_doubling` | number | dB | `0..=24` | `6` | Level gained per doubling of the amplitude. |
| `min_db` | number | dB | `-100..=12` | `-30` | Quietest level. |
| `max_db` | number | dB | `min_db..=18` | `0` | Loudest level. |
| `pitch_range` | range | ratio | `0 < low <= high <= 8` | `(0.72, 1.15)` | Pitch falls from high to low with distance. |
| `reference_distance_m` | number | m | `1..=100000` | `1000` | Distance scale of the pitch. |
| `spatialize` | bool | - | - | `false` | `true` places the cue at the blast, `false` plays it around the listener. |
| `min_distance_m` | number | m | `0.01..=10000` | `20` | Distance with full level, when placed. |
| `max_distance_m` | number | m | `min_distance_m..=100000` | `8000` | Silent beyond, when placed. |

### Limb creak

Section `limb_creak`. Bends come from the foliage dynamics and from `LimbBendEvent` messages.

<!-- contract: limb_creak -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `enabled` | bool | - | - | `true` | Switch for this hook. |
| `cue` | text | - | `any` | `limb_creak` | Cue of the creak. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus. |
| `bend_threshold_rad` | number | rad | `0..=3.2` | `0.15` | Smaller bends are silent. |
| `min_bend_rate_rad_s` | number | rad/s | `0..=100` | `0.02` | Slower bends are silent. |
| `reference_bend_rad` | number | rad | `0.01..=3.2` | `0.45` | Bend that plays at 0 dB without stress. |
| `stress_weight` | number | - | `0..=4` | `0.5` | Share of the stress ratio in the level. |
| `db_per_doubling` | number | dB | `0..=24` | `6` | Level gained per doubling of the bend. |
| `min_db` | number | dB | `-100..=12` | `-30` | Quietest level. |
| `max_db` | number | dB | `min_db..=18` | `0` | Loudest level. |
| `reference_radius_m` | number | m | `0.002..=2` | `0.08` | Limb radius that plays at pitch 1. Thicker limbs play lower. |
| `pitch_range` | range | ratio | `0 < low <= high <= 8` | `(0.6, 1.6)` | Limits of the pitch. |
| `cooldown_steps` | integer | steps | `any` | `30` | Fixed steps before the same limb may play again. |
| `max_creaks_per_step` | integer | - | `any` | `4` | Cues per fixed step. |
| `min_distance_m` | number | m | `0.01..=10000` | `2` | Distance with full level. |
| `max_distance_m` | number | m | `min_distance_m..=100000` | `80` | Silent beyond. |

### Fire

`FireSoundSpec`, on the component `FireSoundEmitter`. `roar_sound` is a loop that runs while the fire is larger than `min_size_m`; `crackle_cue` is a one-shot. A roar sound that does not resolve is tried again every 30 steps.

<!-- contract: fire -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `roar_sound` | text | - | `any` | `fire_roar` | Looping sound. |
| `crackle_cue` | text | - | `any` | `fire_crackle` | One-shot cue. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus of both. |
| `min_distance` | number | m | `0.01..=10000` | `3` | Distance with full level. |
| `max_distance` | number | m | `min_distance..=100000` | `140` | Silent beyond. |
| `rolloff` | enum | - | - | `Log { db_per_doubling: 6 }` | Distance curve. |
| `min_size_m` | number | m | `0..=1000` | `0.05` | A fire of this diameter or less is silent. |
| `reference_size_m` | number | m | `0.001..=1000` | `1` | Diameter at which the base values hold. |
| `base_roar_db` | number | dB | `-100..=12` | `-12` | Roar level at the reference size in still air. |
| `size_db_per_doubling` | number | dB | `0..=24` | `6` | Roar level gained per doubling of the diameter. |
| `reference_airspeed_m_s` | number | m/s | `0.1..=1000` | `10` | Air speed scale. |
| `airspeed_db_per_doubling` | number | dB | `0..=24` | `4.5` | Roar level gained per doubling of the air speed. |
| `max_airspeed_boost_db` | number | dB | `0..=48` | `18` | Most the air speed may add. |
| `min_roar_db` | number | dB | `-120..=12` | `-60` | Quietest roar. |
| `max_roar_db` | number | dB | `min_roar_db..=18` | `6` | Loudest roar. |
| `size_pitch_exponent` | number | - | `0..=1.5` | `0.35` | How fast the pitch falls with size. |
| `airspeed_pitch_scale` | number | - | `0..=2` | `0.22` | How fast the pitch rises with air speed. |
| `pitch_range` | range | ratio | `0 < low <= high <= 8` | `(0.45, 2.2)` | Limits of the roar pitch. |
| `base_crackle_hz` | number | Hz | `0..=200` | `2.5` | Crackles per second at the reference size in still air. |
| `size_crackle_exponent` | number | - | `0..=3` | `0.75` | How fast the rate rises with size. |
| `airspeed_crackle_scale` | number | - | `0..=5` | `0.35` | How fast the rate rises with air speed. |
| `max_crackle_hz` | number | Hz | `0..=400` | `40` | Highest rate. |
| `max_crackles_per_step` | integer | - | `0..=64` | `4` | Crackles of one fire per fixed step. |
| `crackle_volume_offset_db` | number | dB | `-60..=24` | `-4` | Crackle level relative to the roar. |
| `crackle_pitch_jitter` | number | ratio | `0..=0.5` | `0.15` | Seeded pitch spread. |
| `db_epsilon` | number | dB | `0..=12` | `0.2` | Smaller level changes are not sent to the voice. |
| `pitch_epsilon` | number | ratio | `0..=1` | `0.005` | Smaller pitch changes are not sent to the voice. |

<!-- contract: fire_emitter -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `spec` | struct | - | - | `FireSoundSpec` | The table above. |
| `binding` | enum | - | `Manual`, `VfxInstance`, `EffectInputs`, `FireLight` | `Manual` | Where size and air speed come from. |
| `fire_size_m` | number | m | 0 or more | `1` | Diameter. Written by the binding when it is not `Manual`. |
| `airspeed_m_s` | number | m/s | 0 or more | `0` | Air speed across the fire. |
| `use_world_airspeed` | bool | - | - | `false` | With `Manual`: take the air speed from the entity's motion and the local wind. |
| `seed` | integer | - | any | `1` | Seed of the crackles. |
| `enabled` | bool | - | - | `true` | Switch for this fire. |

### Cooling metal

`CoolingTickSpec`, on the component `CoolingTickEmitter`. Ticks slow down and drop in pitch as the metal cools, and stop at `stop_temp_c`.

<!-- contract: cooling -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `cue` | text | - | `any` | `metal_cool_tick` | One-shot cue. |
| `bus` | text | - | `non-empty` | `World` | Mixer bus. |
| `min_distance` | number | m | `0.01..=10000` | `1.5` | Distance with full level. |
| `max_distance` | number | m | `min_distance..=100000` | `45` | Silent beyond. |
| `rolloff` | enum | - | - | `Log { db_per_doubling: 6 }` | Distance curve. |
| `ambient_temp_c` | number | °C | `-273.15..=2000` | `20` | Temperature the metal cools toward. |
| `stop_temp_c` | number | °C | `ambient_temp_c..=5000` | `55` | No ticks at or below. |
| `reference_temp_c` | number | °C | `>stop_temp_c..=10000` | `500` | Temperature of the hot rate and pitch. |
| `time_constant_s` | number | s | `0.05..=86400` | `45` | Time to lose 63 % of the excess heat. |
| `min_rate_hz` | number | Hz | `0..=100` | `0.15` | Ticks per second just above the stop temperature. |
| `max_rate_hz` | number | Hz | `min_rate_hz..=200` | `7.5` | Ticks per second at the reference temperature. |
| `rate_cap_hz` | number | Hz | `max_rate_hz..=400` | `18` | Highest rate when hotter still. |
| `rate_exponent` | number | - | `0.05..=4` | `1.35` | Curve of the rate. |
| `min_pitch` | number | ratio | `0.1..=4` | `0.72` | Pitch just above the stop temperature. |
| `max_pitch` | number | ratio | `min_pitch..=6` | `1.45` | Pitch at the reference temperature. |
| `pitch_cap` | number | ratio | `max_pitch..=8` | `1.85` | Highest pitch when hotter still. |
| `pitch_exponent` | number | - | `0.05..=4` | `0.85` | Curve of the pitch. |
| `pitch_jitter` | number | ratio | `0..=0.5` | `0.04` | Seeded pitch spread. |
| `volume_db` | number | dB | `-100..=12` | `-6` | Level when hot. |
| `cool_level_drop_db` | number | dB | `0..=60` | `10` | Level lost by the time the ticks stop. |
| `max_ticks_per_step` | integer | - | `0..=64` | `4` | Ticks of one emitter per fixed step. |

<!-- contract: cooling_emitter -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `spec` | struct | - | - | `CoolingTickSpec` | The table above. |
| `temperature_c` | number | °C | any | `500` | Current temperature. |
| `auto_cool` | bool | - | - | `true` | `false` leaves `temperature_c` to the game. |
| `seed` | integer | - | any | `1` | Seed of the ticks. |
| `enabled` | bool | - | - | `true` | Switch for this body. |

### Creature and source components

<!-- contract: startleable_creature -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `kind` | text | - | any | `bird` | Key into `per_kind_cues`. |
| `flee_cue` | text | - | any | empty | Cue of this creature. Empty uses the bank. |
| `distance_m` | number | m | 0 or more | `18` | Any body this close startles it (`proximity`). |
| `alert_distance_m` | number | m | 0 or more | `90` | Reach of the closing-speed test. |
| `closing_speed_m_s` | number | m/s | 0 or more | `12` | Closing speed that startles it (`fast_approach`). |
| `loudness_threshold_db` | number | dB | any | `-24` | Received level that startles it (`loud`). |
| `gust_m_s` | number | m/s | 0 or more | `2` | Wake gust that startles it (`wake`). |
| `flee_speed_m_s` | number | m/s | 0 or more | `12` | Escape speed. |
| `climb_speed_m_s` | number | m/s | 0 or more | `4` | Upward part of the escape. Use 0 for ground animals. |
| `flee_duration_s` | number | s | 0 or more | `4` | Time until it is idle again. |
| `cooldown_steps` | integer | steps | any | `60` | Fixed steps before it can be startled again. 0 uses the bank's `startle.cooldown_steps`. |
| `seed` | integer | - | any | `1` | Seed of the cue variation. |
| `state` | enum | - | `Idle`, `Fleeing` | `Idle` | Written by the engine. |

<!-- contract: startle_stimulator -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `loudness_db` | number | dB | any | `-100` | Level at 1 m. The default is silent, so only motion startles. |
| `min_speed_m_s` | number | m/s | 0 or more | `8` | Slower motion does not startle. |
| `velocity_override` | optional | m/s | any | `None` | Velocity of a body without a `Velocity` component. |
| `max_range_m` | optional | m | 0 or more | `None` | Hard limit of the reach. |
| `enabled` | bool | - | - | `true` | Switch for this source. |

<!-- contract: air_wake_source -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `wake` | struct | - | - | `WakeShape` | Radius, speed ramp and reach of the wake. |
| `velocity_override` | optional | m/s | any | `None` | Velocity of a body without a `Velocity` component. |
| `enabled` | bool | - | - | `true` | Switch for this source. |

### Messages

Write the first three to drive a hook from game code. Read `CreatureStartled` and the log records to follow what happened.

<!-- contract: air_wake_event -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `source_id` | integer | - | any | Stable identifier for the cooldown and the seed. |
| `position` | vec3 | m | any | Where the body passes. |
| `speed_m_s` | number | m/s | 0 or more | Speed of the body. |
| `gust_m_s` | number | m/s | 0 or more | Peak gust at the listener. |

<!-- contract: startle_stimulus -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `source_id` | integer | - | any | Stable identifier of the source. |
| `position` | vec3 | m | any | Where it is. |
| `velocity` | vec3 | m/s | any | Its velocity. Zero for a sound that does not move. |
| `loudness_db` | number | dB | any | Level at 1 m. |
| `max_range_m` | optional number | m | 0 or more | Hard limit of the reach. |

<!-- contract: limb_bend_event -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `source_id` | integer | - | any | Stable identifier of the plant. |
| `bone` | integer | - | 0 to 65535 | Limb of the plant. |
| `position` | vec3 | m | any | The bending joint. |
| `bend_rad` | number | rad | 0 or more | Bend. |
| `bend_rate_rad_s` | number | rad/s | 0 or more | Rate of the bend. |
| `stress_ratio` | number | - | 0 or more | Stress over strength. 1 breaks. |
| `radius_m` | number | m | above 0 | Radius of the limb. |

<!-- contract: creature_startled -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `entity` | entity | - | - | The creature. |
| `step` | integer | - | 0 or more | Fixed step of the event. |
| `kind` | text | - | any | Kind of the creature. |
| `cause` | enum | - | see below | What startled it. |
| `position` | vec3 | m | any | Where the creature was. |
| `stimulus_position` | vec3 | m | any | Where the source was. |
| `flee_direction` | vec3 | - | unit length | Direction of the escape. |
| `cue` | text | - | any | Cue asked for. |
| `started` | bool | - | - | Whether a voice started. |

<!-- contract: startle_causes -->
| Name | When it fires |
|---|---|
| `proximity` | A source came within `distance_m`. |
| `fast_approach` | A source closed in within `alert_distance_m` at `closing_speed_m_s` or more. |
| `loud` | The received level reached `loudness_threshold_db`. |
| `wake` | The wake gust reached `gust_m_s`. |

<!-- contract: sim_event_record -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `kind` | enum | - | the event kinds above | Which hook. |
| `step` | integer | - | 0 or more | Fixed step of the event. |
| `source_id` | integer | - | any | Source of the sound. |
| `cue` | text | - | any | Cue or sound asked for. |
| `position` | optional vec3 | m | any | Where it plays. Absent for a sound around the listener. |
| `volume_db` | number | dB | any | Level asked for. |
| `pitch` | number | ratio | above 0 | Source playback ratio. |
| `seed` | integer | - | any | Seed of the variation. |
| `started` | bool | - | - | Whether a voice started. |
| `detail` | text | - | any | For people to read. The text is not a contract. |

### Counters

`SimEventAudioStats`, in `state.stats` of `audio.sim_events`. They count from the start of the app or the last `reset_stats`.

<!-- contract: stats -->
| Name | What it counts |
|---|---|
| `steps` | Fixed steps the plugin ran. |
| `fire_crackles` | Crackles of all fire emitters. The roar loop is not counted. |
| `cooling_ticks` | Ticks of all cooling emitters. |
| `air_wake_cues` | Air-wake cues asked for, with or without a voice. |
| `startle_cues` | Startle cues asked for, with or without a voice. |
| `shock_cues` | Shock cues asked for, with or without a voice. |
| `limb_creak_cues` | Limb creaks asked for, with or without a voice. |
| `voices_started` | Events of any kind that started an audible voice. |
| `dropped_by_budget` | Air wakes and limb creaks skipped by the cap per step. |
| `cooled_down` | Air wakes and limb creaks skipped by the cooldown. Startles are not counted here. |

## Rotor

Write `RotorAudioInputs` into the drive of a `RotorAudio` entity, at any rate up to once per frame. The synthesizer smooths the values. See [rotor audio](rotor-audio.md) for the layers and the agent methods. A drone made with `drone.spawn` writes them itself.

<!-- contract: rotor_audio_inputs -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `rotor_count` | integer | - | `0..=8` | `0` | Rotors in use. |
| `rotors` | list | - | 8 entries | all 0 | One `RotorDriveInput` per rotor, in the order of the vehicle's rotors. |
| `jet_boost` | number | - | `0..=1` | `0` | Drive of the boost layer. |
| `airspeed_mps` | number | m/s | `0..=2000` | `0` | Speed through the air. |

<!-- contract: rotor_drive_input -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `rpm` | number | rpm | `0..=100000` | `0` | Shaft speed. |
| `load` | number | - | `0..=1` | `0` | Share of the largest torque. |

A value outside the range is clamped, and one that is not finite counts as 0. The presets of `RotorAudioConfig::by_preset`:

<!-- contract: rotor_presets -->
| Name | Rotors | Blades | Reference speed (rpm) | Motor poles | Boost gain (dB) | Wake gain (dB) | Wake reference (m/s) | Wake limit (m/s) |
|---|---|---|---|---|---|---|---|---|
| `quadcopter` | 4 | 2 | 6000 | 14 | -5 | -8 | 120 | 200 |
| `hexacopter` | 6 | 3 | 4800 | 14 | -5 | -8 | 120 | 200 |
| `boosted_drone` | 4 | 3 | 8000 | 14 | -3 | -6 | 140 | 220 |

All three play on the bus `World` unless `bus` names another.

## Supersonic

Add `AudioSupersonic` to an entity with a sound. The [supersonic audio](audio-supersonic.md) page has the model and the agent methods. **The boom has no cue name**: the engine synthesizes it from the fields below and plays it on the bus of the entity's `AudioEmitter`, or on `World` without one. To play a recording instead, set `boom_gain` to 0 and start a cue when `SonicBoomEvent` arrives. The event still fires at a gain of 0.

<!-- contract: audio_supersonic -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `enabled` | bool | - | - | `true` | Switch for this entity. |
| `body_length_m` | number | m | 0 or more | `15` | Length of the body. Sets the gap between the two shocks. |
| `boom_gain` | number | - | 0 or more | `1` | Linear gain of the synthesized boom. |
| `boom_max_distance_m` | number | m | 0 or more | `25000` | No boom sound beyond. |
| `velocity_override` | optional | m/s | any | `None` | Velocity to use instead of the motion of the transform. |
| `max_history_secs` | number | s | above 0 | `60` | Flight path kept for sounds still on their way. |
| `atmosphere` | optional | - | - | `None` | Air for the absorption. `None` is 20 °C, 50 % humidity, 101.325 kPa. |

`SonicBoomEvent` fires in the frame in which the shock front reaches the listener:

<!-- contract: sonic_boom_event -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `entity` | entity | - | - | The body. |
| `emission_time_secs` | number | s | 0 or more | Audio time at which the shock left the body. |
| `arrival_time_secs` | number | s | 0 or more | Audio time at which it reached the listener. |
| `delay_secs` | number | s | 0 or more | Travel time. |
| `shock_gap_secs` | number | s | 0.002 or more | Time between the nose shock and the tail shock. |
| `emission_position` | vec3 | m | any | Where the shock left the body. |
| `propagation_distance_m` | number | m | 0 or more | Distance it traveled. |
| `speed_mps` | number | m/s | above the speed of sound | Speed of the body when the shock left it. |
| `mach_number` | number | - | above 1 | The same as a Mach number. |
| `mach_angle_rad` | number | rad | 0 to π/2 | Half-angle of the Mach cone. |
| `overpressure_pa` | number | Pa | 0 or more | Peak pressure at the listener. |
| `amplitude` | number | - | 0 or more | Linear level of the synthesized boom. |
| `pan` | number | - | -1 to 1 | Left to right. |
| `air_cutoff_hz` | number | Hz | above 0 | Low-pass frequency from the air absorption. |

`cone_state` in the agent methods:

<!-- contract: mach_cone_states -->
| Name | When it applies |
|---|---|
| `subsonic` | The body is slower than sound and no shock is on its way. |
| `ahead_of_cone` | The shock has not arrived. The body is silent. |
| `on_cone` | The shock is passing the listener. |
| `inside_cone` | The shock has passed. The body is heard. |

## Hover

`HoverDrive` turns four inputs into the controls of a hull's sound. The [hover drive](hover-drive-audio.md) page has the patch and the plugin. Inputs outside the range are clamped, and one that is not finite counts as 0.

<!-- contract: hover_drive_input -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `energy` | number | - | `0..=1` | `0` | Drive energy available. |
| `thrust` | number | - | `0..=1` | `0` | Thrust asked for. |
| `load` | number | - | `0..=1` | `0` | Mechanical load. |
| `airspeed` | number | m/s | 0 or more | `0` | Speed through the air. |

<!-- contract: hover_drive -->
| Name | Type | Unit | Range | Default | Meaning |
|---|---|---|---|---|---|
| `energy` | number | - | `0..=1` | `0` | The input in use. |
| `thrust` | number | - | `0..=1` | `0` | The input in use. |
| `load` | number | - | `0..=1` | `0` | The input in use. |
| `airspeed` | number | m/s | 0 or more | `0` | The input in use. |
| `spool` | number | - | `0..=1` | `0` | Smoothed drive speed. |
| `pitch` | number | ratio | `0.5..=2` | `0.5` | Source playback ratio. |
| `loudness` | number | - | `0..=1` | `0` | Linear source level. |
| `brightness` | number | - | `0..=1` | `0` | Weight of the high frequencies. |

`pitch` is the **source playback ratio**: 1 plays the recording as recorded, 2 plays it an octave higher. It does not contain the Doppler shift. What the listener hears is `pitch` times the Doppler ratio of the listener.

### Who hears the hull

| Listener | How the hull is heard |
|---|---|
| A seated pilot (first-person camera of that hull) | Directly: full level by the patch, centered, with no Doppler shift, wherever the camera moves in the seat. |
| A chase, overhead or free camera | In space: distance, direction and Doppler shift from the camera. |
| Any camera cut | The estimate of the listener's velocity starts again at 0, so the jump makes no Doppler sweep. |

## Tree breaks

`FoliageFractureEvent` is written once for each part that breaks, in the frame in which it breaks. The [blowdown](foliage-blowdown.md) page explains when trees break.

<!-- contract: foliage_fracture_event -->
| Name | Type | Unit | Range | Meaning |
|---|---|---|---|---|
| `entity` | optional entity | - | - | The plant. Absent for a tree of a `BlowdownForest`. |
| `forest_instance` | optional integer | - | 0 or more | Index in the `BlowdownForest`. Absent for a plant entity. |
| `instance_key` | integer | - | any | Stable key of the plant, the same on every machine. |
| `bone` | integer | - | 0 to 65535 | Joint that broke. 0 is the root of the trunk. |
| `is_trunk` | bool | - | - | `true` for the trunk, `false` for a limb. |
| `position` | vec3 | m | any | Where it broke. |
| `size_m` | number | m | above 0 | Diameter at the break. |
| `mass_kg` | number | kg | 0 or more | Mass of the part that came off. |
| `species` | text | - | any | Species or preset name. |
| `direction` | vec3 | - | unit length | Direction of the force. Straight up for a forced break. |
| `overload` | number | - | 0, or 1 or more | Stress over strength when it broke. **0 marks a forced break**, one that a game or tool asked for. |
| `tick` | integer | - | 0 or more | Simulation tick of the break. |
| `seed` | integer | - | any | Seed for sound and debris variation. |

- **Same seed, same event.** The event depends on the plant, the bone and the tick, not on the frame rate.
- **Sound cap.** At most 64 breaks per frame make a sound: trunks before limbs, then the highest overload. The events themselves have no cap.
- **Debris is server-side.** Only the authority spawns it, within the `DebrisBudget`, or 16 forest parts per frame without one.
- **A client does not receive this event.** It receives `FoliageBreaksMessage` with the broken bones of each plant, all of them on a late join, and the debris as replicated bodies. Drive client effects from those.
- **Over the agent protocol**, `foliage.blowdown_state` returns the latest breaks in `recent_events`, oldest first: 16 by default, up to 256 with `events_limit`. `instance_key` and `seed` are 64-bit integers; a reader that stores numbers as doubles loses their low digits.

`totals` of `foliage.blowdown_state`:

<!-- contract: blowdown_totals -->
| Name | What it counts |
|---|---|
| `fractures_emitted` | Events written. |
| `debris_budget_dropped` | Debris bodies the budget refused. |
| `forest_debris_spawned` | Debris bodies of forest trees. |
| `audio_fx_sent` | Breaks handed to the break sounds. |

## Drone model

A drone is drawn with the procedural airframe unless a model is attached with `regia_framework::drone::rig_model::attach_drone_rig`. The model is a normal glTF import; its node and clip names bind it, and there is no extra file or setting. Load it with `CookedModelLodsOptions::node_local`, so that each mesh keeps its node.

<!-- contract: drone_rig_names -->
| Name | What it binds |
|---|---|
| `rotor_` | Prefix of a rotor node, followed by the rotor's index: `rotor_0`, `rotor_1` and so on, without leading zeros. |
| `folded` | Clip whose last key is the pose with folded arms. |
| `deployed` | Clip whose last key is the pose with the arms out. |
| `_LOD` | Suffix of a level of detail, followed by its number: `hull_LOD0`, `rotor_0_LOD1`. |

**Rotors.** There is one node per rotor of `MultirotorConfig::rotors`, in that order. Its origin is the hub. The blades and everything below the node turn about the node's local +Y axis: counter-clockwise seen from above for `ccw`, a positive angle about +Y, and the other way for `cw`. Model the node with +Y along the shaft and without a mirrored scale.

<!-- contract: drone_rotors_quad_x -->
| Name | Place (forward is -Z) | X (m) | Y (m) | Z (m) | Spin | Sign about +Y |
|---|---|---|---|---|---|---|
| `rotor_0` | front right | 0.269 | 0.040 | -0.269 | ccw | + |
| `rotor_1` | rear left | -0.269 | 0.040 | 0.269 | ccw | + |
| `rotor_2` | front left | -0.269 | 0.040 | -0.269 | cw | - |
| `rotor_3` | rear right | 0.269 | 0.040 | 0.269 | cw | - |

<!-- contract: drone_rotors_hex_x -->
| Name | Place (forward is -Z) | X (m) | Y (m) | Z (m) | Spin | Sign about +Y |
|---|---|---|---|---|---|---|
| `rotor_0` | front right | 0.220 | 0.040 | -0.381 | ccw | + |
| `rotor_1` | right | 0.440 | 0.040 | 0.000 | cw | - |
| `rotor_2` | rear right | 0.220 | 0.040 | 0.381 | ccw | + |
| `rotor_3` | rear left | -0.220 | 0.040 | 0.381 | cw | - |
| `rotor_4` | left | -0.440 | 0.040 | 0.000 | ccw | + |
| `rotor_5` | front left | -0.220 | 0.040 | -0.381 | cw | - |

The positions are those of the flight model. The node of the model decides where the rotor is drawn.

**Arms.** `folded` and `deployed` are animation clips; a clip with one key is a pose. `pose_drone_arms` plays one to a progress of 0 to 1. The arms start deployed. Without a `deployed` clip the model as authored is the deployed pose. Without a `folded` clip the arms do not fold: the call returns `false` and nothing moves. The clip may move a rotor's node while the rotor turns.

**Levels of detail** use the importer's naming, `<name>_LOD<n>` ([glTF conventions](../../docs/formats/gltf-conventions.md)). Every rotor needs its level 0, and its other levels bind to the same rotor.

**Errors.** A model that does not fit is refused as a whole, and the drone keeps the model it had. The message names the node or clip.

<!-- contract: drone_rig_errors -->
| Name | When it happens |
|---|---|
| `drone_rig_missing_rotor` | A rotor of the drone has no node. |
| `drone_rig_extra_rotor` | A node has an index the drone does not have. |
| `drone_rig_duplicate_rotor` | Two nodes bind the same rotor at the same level of detail. |
| `drone_rig_bad_rotor_name` | The index has a leading zero or is too large. |
| `drone_rig_node_transform` | A node is sheared, or a rotor node is mirrored. |
| `drone_rig_node_mesh` | A mesh cannot follow its node, for example a skinned one. |
| `drone_rig_arm_clip` | An arm clip appears twice or cannot pose the nodes. |
| `drone_rig_wrong_entity` | The entity is not a drone, or has no attached model. |

## Limits

<!-- contract: limits -->
| Name | Value | Meaning |
|---|---|---|
| `MAX_ROTORS` | 8 | Rotors of one rotor sound. |
| `SIM_EVENT_LOG_LEN` | 128 | Event sounds kept in the log. |
| `MAX_FRACTURE_AUDIO_PER_FRAME` | 64 | Tree breaks per frame that make a sound. |
| `DEFAULT_FOREST_DEBRIS_PER_FRAME` | 16 | Forest debris per frame without a `DebrisBudget`. |
| `FOLIAGE_FRACTURE_LOG_LEN` | 256 | Tree breaks kept for `foliage.blowdown_state`. |
| `MIN_SHOCK_GAP_SECS` | 0.002 | Shortest gap between the two shocks of a boom, in seconds. |
| `MAX_SUPERSONIC_TRACKED_SPEED` | 20000 | Fastest motion followed without `velocity_override`, in m/s. |
