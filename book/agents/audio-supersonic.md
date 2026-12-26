# Supersonic and retarded-time audio

Causal retarded-time acoustic propagation, supersonic Doppler beyond Mach 1, N-wave double sonic
booms and kilometer-scale ISO 9613-1 atmospheric air absorption (`docs/specs/16-audio.md` § 3h,
ADR-15929).

Standard emitters without `AudioSupersonic` keep their instantaneous subsonic Doppler behavior
unchanged. Attaching `AudioSupersonic` opts an emitter into causal retarded-time propagation:

- **Silence ahead of the Mach cone**: while `t - tau < ||x_l(t) - x_s(tau)|| / c` for every past
  emission time `tau`, no acoustic wave has reached the listener yet (`cone_state: "ahead"`).
- **Double N-wave sonic boom at cone crossing**: when the Mach cone sweeps past the listener, the
  engine synthesizes a smooth zero-DC N-wave double boom (nose shock followed by tail shock spaced
  by `body_length_m / speed_mps`), delayed by the true propagation distance and low-pass filtered
  for ISO 9613-1 air absorption, and emits a `SonicBoomEvent` ECS message.
- **Time-reversed approaching playback inside the cone**: once inside the Mach cone
  (`cone_state: "inside"`), two causal emission roots arrive simultaneously: an earlier receding
  branch (`d(tau)/dt > 0`, `time_reversed: false`) and a later approaching branch whose acoustic
  wavefronts arrive in reverse chronological order (`d(tau)/dt < 0`, `time_reversed: true`).
  Branches fade in and out with 12 ms raised-cosine envelopes so cone crossings produce zero clicks.
- **Far silent flashes**: any distant impulse or supersonic trajectory that decelerates to subsonic
  speed works without special cases because emission time and propagation delay come straight from
  the retarded-time equation.

All three methods require `regia_audio::AudioPlugin`.

## `audio.supersonic_state`

Inspects live Mach-cone state, active forward and time-reversed retarded branches, predicted boom
arrival timing, shock gap and recent `SonicBoomEvent` records for one entity or every tracked
supersonic source.

```json
{ "method": "audio.supersonic_state", "params": {} }
```

```json
{ "method": "audio.supersonic_state", "params": { "entity": 4294967301 } }
```

Parameters:

- `entity` (optional integer): entity id carrying `AudioSupersonic`; omit to list all tracked
  sources and `recent_booms`.

Result without `entity`:

- `now_secs`: current audio clock time in seconds.
- `speed_of_sound`: active medium speed of sound in m/s.
- `airborne`: whether the active medium carries airborne sound (`false` in vacuum).
- `sources`: array of per-entity query records (each with `config` when `AudioSupersonic` is
  present).
- `recent_booms`: recent `SonicBoomEvent` records (`entity`, `emission_time_secs`,
  `arrival_time_secs`, `delay_secs`, `delay_ms`, `shock_gap_secs`, `shock_gap_ms`,
  `emission_position`, `propagation_distance_m`, `speed_mps`, `mach_number`, `mach_angle_deg`,
  `overpressure_pa`, `amplitude`, `pan`, `air_cutoff_hz`).

Result with `entity`:

- `entity`, `name`, `now_secs`, `cone_state` (`"subsonic"`, `"ahead"`, `"on_cone"` or `"inside"`),
  `speed_mps`, `mach_number`, `mach_angle_deg` (`arcsin(1 / M)` when supersonic, else `null`),
  `heard_now`, `arrival_time_secs`, `time_until_arrival_secs`, `boom_arrival_time_secs`,
  `shock_gap_secs`, `arrivals` (active retarded roots with `emission_time_secs`, `delay_secs`,
  `delay_ms`, `emission_position`, `distance_m`, `doppler_ratio`, `playback_rate`, `time_reversed`,
  `gain`, `pan`, `air_cutoff_hz`, `absorption_1khz_db`, `absorption_4khz_db`), `last_boom` and
  `config`.

## `audio.arrival_time`

Queries exact acoustic arrival time, Mach-cone state and ISO 9613-1 air absorption for either a
tracked entity or an analytic hypothetical source (supersonic flyby, far silent flash, or moving
listener).

```json
{
  "method": "audio.arrival_time",
  "params": {
    "position": [-2000, 0, 1000],
    "velocity": [600, 0, 0],
    "body_length_m": 60
  }
}
```

```json
{
  "method": "audio.arrival_time",
  "params": {
    "position": [0, 3000, -4000],
    "velocity": [0, 0, 0],
    "emission_time_secs": 1.0,
    "listener_position": [0, 0, 0],
    "listener_velocity": [0, 100, -100],
    "temperature_c": 15,
    "relative_humidity_pct": 40,
    "pressure_kpa": 101.325
  }
}
```

Parameters:

- `entity` (optional integer): tracked entity id; takes precedence over `position`.
- `position` (array `[x, y, z]`, meters): source world position (required when `entity` is
  omitted).
- `velocity` (optional array `[vx, vy, vz]`, m/s): source world velocity (default `[0, 0, 0]`).
- `body_length_m` (optional number, `0..=1000`, default `15`): body length in meters for double
  sonic boom shock spacing `body_length_m / speed_mps`.
- `emission_time_secs` (optional number): emission timestamp on the audio clock in seconds for an
  impulsive source or distant flash; computes the exact moving-listener spherical wavefront arrival
  time (`arrival_time_secs` and `time_until_arrival_secs`).
- `listener_position` (optional array `[x, y, z]`, meters): overrides the active listener position
  for the query.
- `listener_velocity` (optional array `[vx, vy, vz]`, m/s): overrides the active listener velocity
  for the query.
- `temperature_c` (optional number, `-60..=60`, default `20`): ambient air temperature in degrees
  Celsius for ISO 9613-1 absorption.
- `relative_humidity_pct` (optional number, `0..=100`, default `50`): relative humidity in percent
  for ISO 9613-1 absorption.
- `pressure_kpa` (optional number, `1..=200`, default `101.325`): static atmospheric pressure in
  kPa for ISO 9613-1 absorption.

Result: the same query object returned by `audio.supersonic_state` (`entity`, `name`, `now_secs`,
`cone_state`, `speed_mps`, `mach_number`, `mach_angle_deg`, `heard_now`, `arrival_time_secs`,
`time_until_arrival_secs`, `boom_arrival_time_secs`, `shock_gap_secs`, `arrivals`, `last_boom`).

## `audio.set_supersonic`

Attaches, updates or removes `AudioSupersonic` on an entity. All parameters are validated before
mutating the world.

```json
{
  "method": "audio.set_supersonic",
  "params": {
    "entity": 4294967301,
    "enabled": true,
    "body_length_m": 20,
    "boom_gain": 1.0,
    "boom_max_distance_m": 25000,
    "velocity_override": [600, 0, 0],
    "max_history_secs": 60,
    "temperature_c": 20,
    "relative_humidity_pct": 50,
    "pressure_kpa": 101.325
  }
}
```

```json
{ "method": "audio.set_supersonic", "params": { "entity": 4294967301, "remove": true } }
```

Parameters:

- `entity` (required integer): target entity id.
- `enabled` (optional boolean, default `true`): toggles retarded-time and sonic-boom handling.
- `body_length_m` (optional number, `0..=1000`, default `15`): body length in meters setting the
  nose-to-tail shock gap `body_length_m / speed_mps`.
- `boom_gain` (optional number, `0..=10`, default `1.0`): linear gain multiplier for synthesized
  N-wave sonic booms (`0` silences the boom while still recording `SonicBoomEvent`).
- `boom_max_distance_m` (optional number, `0..=200000`, default `25000`): maximum propagation
  distance in meters at which a sonic boom synthesizes audio.
- `velocity_override` (optional `[vx, vy, vz]` array or `null`): explicit world velocity in m/s,
  or `null` to derive velocity from frame-to-frame entity transforms.
- `max_history_secs` (optional number, `1..=300`, default `60`): trajectory history window in
  seconds (must cover the longest acoustic travel time `distance / c` needed in the scene).
- `temperature_c` (optional number, `-60..=60`): per-source ISO 9613-1 temperature override.
- `relative_humidity_pct` (optional number, `0..=100`): per-source ISO 9613-1 relative humidity
  override.
- `pressure_kpa` (optional number, `1..=200`): per-source ISO 9613-1 pressure override.
- `remove` (optional boolean, default `false`): removes `AudioSupersonic` from the entity so it
  reverts to standard subsonic Doppler.

Result: `{ entity, created, removed, config }`.

## Errors

- `F0013`: no `Audio` resource in this app (`AudioPlugin` is absent).
- `F0003`: the requested `entity` does not exist.
- `F0002` (`INVALID_PARAMS`): missing `entity` and `position`, non-finite or out-of-range numeric
  parameter, malformed `[x, y, z]` vector, or calling `audio.supersonic_state` on an entity that
  does not carry `AudioSupersonic`.

## Verifying a supersonic flyby

1. Attach `AudioSupersonic` to the moving emitter via `audio.set_supersonic` with its physical
   `body_length_m` and a `max_history_secs` larger than `max_distance / 343`.
2. Before the Mach cone crosses the listener, call `audio.supersonic_state { "entity": <id> }`:
   `cone_state` is `"ahead"`, `heard_now` is `false`, `arrivals` is empty, and
   `boom_arrival_time_secs` predicts the exact crossing timestamp.
3. Step simulation past `boom_arrival_time_secs` and call `audio.supersonic_state`: `cone_state`
   is `"inside"`, `heard_now` is `true`, `arrivals` contains both a forward (`time_reversed: false`)
   and a time-reversed (`time_reversed: true`) branch, and `recent_booms` records the double boom
   with `shock_gap_secs` equal to `body_length_m / speed_mps`.
4. For a distant silent flash at time `t0` and world position `P`, call `audio.arrival_time` with
   `position`, `emission_time_secs` and optional `listener_velocity` to inspect the exact arrival
   time and kilometer-scale ISO 9613-1 high-frequency attenuation before the sound reaches the
   camera.
