# .vehicleaudio.ron: vehicle sound v2

Library: `regia_audio::vehicle_audio` (`VehicleAudioDef::{from_ron, to_ron, validate, migrate_to_latest,
placeholder, placeholder_turbo}`, `VehicleAudioModel`, `vehicle_audio_schema_fingerprint`, `vehicle_audio_migration_sources`).
ECS: `regia_framework::vehicle_audio::{VehicleAudio, VehicleAudioBoost}`. Agent: `audio.vehicle_audio_set { ron }`,
`audio.vehicle_audio_probe { ron }`. Guide page: `book/agents/vehicle-audio.md`. Decisions: ADR-3271, ADR-17355 (v2).

A `.vehicleaudio.ron` describes how a vehicle sounds: engine loops recorded at known engine speeds (an
on-load and an off-load set), an optional whine, tire squeal, rolling noise per surface, suspension bumps,
wind and the gear-change one-shot. v2 adds boost, a turbo layer that follows it, crackle and a blow-off when the
throttle lifts, and one-shots on any input that rises fast; all of them are off by default. Only `format_version`, `name` and `engine.on_load` are required; every
other field has the default shown below.

```ron
(
    format_version: 2,
    name: "hatchback",
    bus: None,                       // default "World"
    engine: (
        on_load: [
            (rpm: 1000.0, sound: "car/on_1000.ogg"),
            (rpm: 2500.0, sound: "car/on_2500.ogg"),
            (rpm: 4500.0, sound: "car/on_4500.ogg", gain_db: -1.0),
        ],
        off_load: [(rpm: 1000.0, sound: "car/off_1000.ogg"), (rpm: 4000.0, sound: "car/off_4000.ogg")],
        volume_db: 0.0,
        off_load_db: -4.0,
        min_pitch: 0.5,
        max_pitch: 2.0,
        throttle_weight: 0.6,
        peak_torque_nm: 300.0,
        redline_rpm: 7000.0,
        limiter: (margin_rpm: 120.0, cut_db: -14.0, rate_hz: 16.0, min_throttle: 0.5),
        shift: Some((sound: "car/shift.ogg", gain_db: -6.0, dip_db: -8.0, dip_secs: 0.12, on_downshift: false)),
        on_load_slot: Exhaust,
        off_load_slot: Engine,
    ),
    whine: Some((sound: "car/whine.ogg", recorded_rpm: 5000.0, gain_curve: [(1000.0, -40.0), (7000.0, -16.0)], off_load_share: 0.4)),
    tires: (
        squeal: Some((sound: "car/squeal.ogg", gain_db: -8.0, slip_angle_peak_deg: 8.0, slip_ratio_peak: 0.12,
                      threshold: 0.6, full: 1.6, pitch_spread: 0.15)),
        rolling: [
            (surface: "default", sound: "car/roll_asphalt.ogg", gain_curve: [(0.0, -100.0), (1.0, -40.0), (30.0, -18.0)], pitch_per_mps: 0.01),
            (surface: "gravel", sound: "car/roll_gravel.ogg", gain_curve: [(0.0, -100.0), (1.0, -30.0), (30.0, -12.0)]),
        ],
        bump: Some((sound: "car/bump.ogg", gain_db: -6.0, rate_threshold_mps: 0.6, full_rate_mps: 3.0, cooldown_secs: 0.15)),
    ),
    wind: Some((sound: "car/wind.ogg", gain_curve: [(0.0, -100.0), (5.0, -50.0), (40.0, -14.0)], pitch_per_mps: 0.005)),
    smoothing: (rpm_secs: 0.03, load_secs: 0.08, gain_secs: 0.05, tire_secs: 0.06),
    emitters: (engine: (0.0, 0.3, -1.4), exhaust: (0.4, -0.25, 2.1)),
    // v2
    boost: (spool_up_secs: 0.6, spool_down_secs: 0.25, from_rpm: 1500.0, full_rpm: 3500.0),
    turbo: Some((sound: "car/turbo.ogg", gain_curve: [(0.0, -100.0), (0.1, -44.0), (1.0, -16.0)],
                 pitch_curve: [(0.0, 0.6), (1.0, 1.4)], slot: Engine)),
    lift: (from: 0.5, to: 0.15, within_secs: 0.3, on_shift: false),
    crackle: Some((sounds: ["car/pop_1.ogg", "car/pop_2.ogg"], gain_db: -4.0, level_spread_db: 9.0, rate_hz: 22.0,
                   fade_secs: 1.2, min_rpm: 2000.0, seed: 1, slot: Exhaust)),
    blow_off: Some((sound: "car/blow_off.ogg", gain_db: -8.0, min_boost: 0.3, full_boost: 1.0, cooldown_secs: 0.4, slot: Engine)),
    rate_triggers: [
        (input: "throttle", sound: "car/punch.ogg", gain_db: -8.0, rate_per_sec: 4.0, full_rate_per_sec: 0.0,
         window_secs: 0.04, cooldown_secs: 0.5, slot: Engine),
    ],
)
```

| Field | Meaning |
|---|---|
| `format_version` | 2 is current; 1 is migrated on load. Any other value fails with `vehicle_audio_version`. |
| `name` | Not empty. |
| `bus` | Bus of every voice; default `World`. |
| `engine.on_load`, `engine.off_load` | Loops with the rpm they were recorded at, strictly rising, at most 8 per set; `on_load` needs at least one, an empty `off_load` lets the on-load set play alone. A layer plays at `rpm / recorded rpm` clamped to `min_pitch..=max_pitch` (0.05..=1 and 1..=8). |
| `engine.volume_db`, `off_load_db` | Engine level, and the off-load set's extra level (−100..=24 dB). |
| `engine.throttle_weight`, `peak_torque_nm` | Load target = `throttle_weight × throttle + (1 − throttle_weight) × clamp(torque / peak_torque_nm, 0, 1)`. |
| `engine.redline_rpm`, `limiter` | The rev limiter cuts to `cut_db` at `rate_hz` within `margin_rpm` of the redline with at least `min_throttle`. |
| `engine.shift` | One-shot per upshift (and per downshift with `on_downshift`), with a dip of the engine to `dip_db` for `dip_secs`. |
| `engine.on_load_slot`, `off_load_slot` | `Engine` or `Exhaust` (a `Wheel` slot fails with `vehicle_audio_value`). |
| `whine` | A loop at `rpm / recorded_rpm`, level `gain_curve(rpm)` dB, `off_load_share` of it off load. |
| `tires.squeal` | Level `gain_db` × the squeal amount, which is 0 at or below `threshold` of combined slip `√((|α|/slip_angle_peak_deg)² + (|κ|/slip_ratio_peak)²)` and 1 at `full` (> `threshold`). |
| `tires.rolling` | Per surface (`default` is the fallback, else the first): level `gain_curve(contact speed m/s)` dB, pitch `1 + pitch_per_mps × speed`. |
| `tires.bump` | One-shot when a wheel compresses faster than `rate_threshold_mps`, louder up to `full_rate_mps`, once per `cooldown_secs`. |
| `wind` | Level `gain_curve(chassis speed m/s)` dB. |
| `smoothing` | One-pole time constants in seconds (0 = none, at most 10). |
| `emitters` | Chassis-space offsets in meters (forward −Z, up +Y). |
| `boost` | How boost (0..1) spools: one-pole time constants for building and falling (0..=10 s). Its target is the game's value (`VehicleAudioInputs::boost`, `VehicleAudioBoost`), else `load × smoothstep(from_rpm, full_rpm, rpm)`. |
| `turbo` | A loop at `gain_curve(boost)` dB and pitch `pitch_curve(boost)`. It does not follow rpm; `whine` still does. |
| `lift` | A throttle lift: the throttle was at `from` or more and falls to `to` or less within `within_secs`. The throttle cut of a gear change counts only with `on_shift`. |
| `crackle` | Random pops after a lift with density `rate_hz × (1 − t / fade_secs)²` pops per second, `t` seconds after it, above `min_rpm`; opening the throttle past `lift.to` ends them. Each picks one of `sounds` (1 to 8) at `gain_db` or up to `level_spread_db` quieter. The pattern depends only on `seed`, the number of the lift and the fixed step. |
| `blow_off` | A one-shot at a lift with boost above `min_boost`, louder up to `full_boost`, once per `cooldown_secs`. |
| `rate_triggers` | At most 8. Each plays its one-shot when `input` (`throttle`, `rpm`, `engine_torque`, `speed` or `boost`) starts to rise faster than `rate_per_sec` input units per second, measured over `window_secs`, once per `cooldown_secs`. With `full_rate_per_sec` above `rate_per_sec` faster rises are louder; 0 plays every hit at `gain_db`. |

Every v2 `slot` is `Engine` or `Exhaust`.

Level curves are `(x, dB)` points with strictly rising `x` and levels at most 24 dB; a bad point fails with
`vehicle_audio_value` naming it (`whine.gain_curve[1]`). Sound names starting `placeholder:` are generated in
code (`book/agents/vehicle-audio.md`); every other name is looked up in `SoundAssets`, and a missing one leaves
its layer silent (reported as `missing_sounds`).

## Migration

v1 → v2 (ADR-17355): a v1 file loads with every v2 field off and sounds as it did (`crates/regia_audio/tests/vehicle_audio_v1.rs`
pins its levels, pitches, one-shots and digest). `regia upgrade-project` rewrites the `format_version` number only, so
comments and layout stay. A v1 file that already names a v2 field is left alone with a message: v1 ignored that field, so
raising the version would switch it on.
