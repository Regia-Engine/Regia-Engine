# Feel recordings and comparison

`regia_feel` (ADR-14443) answers "does this change still feel the same?" mechanically. A game records the same
scenario before and after a change, a tolerance spec says how far each value may drift, and `compare` returns a
report with a pass/fail, the worst error per channel and the step-response metrics of both runs. Everything is
deterministic: the same two recordings and spec give byte-identical report JSON on every machine and thread count.

The crate has no ECS, GPU or platform code, so a test, a headless sim or a tool links it directly. On top of it
(ADR-14792): `regia_physics::feel` records the engine's own vehicle runs and a running game; the agent methods
`feel.compare` and `feel.record` and the CLI `regia feel compare` / `regia feel record` drive it from outside; and the
`feel_parity` test holds every built-in scenario to a blessed baseline. The task walk-through is
[Check vehicle feel](../how-to/play/check-vehicle-feel.md).

## Record a run

```rust,wrap
# fn speed_at(tick: u32) -> f64 { 20.0 * (1.0 - (-f64::from(tick) / 48.0).exp()) }
# fn yaw_rate_at(tick: u32) -> f64 { 0.3 * (f64::from(tick) / 60.0 * 1.7).sin() }
use regia_feel::{Channel, Recorder, Unit};

let mut rec = Recorder::new(vec![
    Channel::new("speed", Unit::MetersPerSecond),
    Channel::new("yaw_rate", Unit::RadiansPerSecond),
]);
rec.meta("game", "partner-game")?
    .meta("scenario", "hover-accel")?
    .meta("build", "0.9.0-dev")?
    .meta("tick_hz", "60")?;
for tick in 0..600u32 {
    let t = f64::from(tick) / 60.0;
    rec.push(t, &[speed_at(tick), yaw_rate_at(tick)])?;
}
let recording = rec.finish()?;
std::fs::write("hover-accel.before.feelrec", recording.to_text()?)?;
```

`push` refuses a wrong value count, a non-finite number and a time that does not increase, naming the row. The file
format is [`feel-recording` v1](../../docs/formats/feel-recording-v1.md): plain text, one row per tick, numbers in
their shortest exact decimal form so parse → write → parse is byte-exact. Units: `s`, `m`, `m/s`, `m/s2`, `rad`,
`rad/s`, `N`, `1`.

## Say what may change

A [`feel-tolerance` v1](../../docs/formats/feel-tolerance-v1.md) spec (`.feeltol.ron`):

```ron
(
    format_version: 1,
    alignment: LagSearch(max_lag_s: 0.1),
    channels: { "speed": (abs: 0.05, rel: 0.02, rms: Some(0.03)) },
    metrics: [
        (name: "top_speed", kind: Peak, channel: "speed", abs: 0.0, rel: 0.02),
        (name: "t90", kind: TimeToThreshold(threshold: 18.0, rising: true), channel: "speed", abs: 0.05, rel: 0.0),
        (name: "settle", kind: SettleTime(band: 0.4, target: 20.0), channel: "speed", abs: 0.1, rel: 0.0),
        (name: "overshoot", kind: Overshoot(target: 20.0), channel: "speed", abs: 0.01, rel: 0.0),
    ],
)
```

- **Alignment.** `SameTicks` needs identical time columns. `Resample(hz)` interpolates both runs onto one grid over
  the span both cover. `LagSearch(max_lag_s)` finds the whole-tick delay between the runs on the first channel
  (smallest mean squared difference; ties to the smaller then the negative lag) and compares them shifted by it, so
  a run that is only late by a few ticks still passes. The report states the alignment and the lag.
- **Channels.** Each aligned sample passes when `|after − before| <= abs + rel·|before|`; an `rms` limit lets a
  channel pass on its RMS error even when single samples exceed the per-sample limit.
- **Metrics.** `Peak`, `Min`, `Final`, `TimeToThreshold`, `SettleTime`, `Overshoot`, `Integral`, `MeanOver`, each
  computed on both runs and checked with its own `abs + rel·|before|`.

## Compare

```rust,wrap
let before = regia_feel::Recording::parse(&std::fs::read_to_string("hover-accel.before.feelrec")?)?;
let after = regia_feel::Recording::parse(&std::fs::read_to_string("hover-accel.after.feelrec")?)?;
let tol = regia_feel::FeelTolerance::from_ron_str(&std::fs::read_to_string("hover-accel.feeltol.ron")?)?;
let report = regia_feel::compare(&before, &after, &tol)?;
print!("{}", report.to_text());
assert!(report.pass, "{:?}", report.failing_metrics());
```

`report.to_json()` is the machine form (keys sorted, lists sorted by name, a trailing newline). `to_text()` leads
with the verdict and lists failing metrics, then failing channels, before the passing ones:

```text
feel compare: FAIL (1 of 4 metrics and 0 of 1 channels failed)
before: partner-game / hover-accel build 0.9.0-dev (600 rows)
after: partner-game / hover-accel build 0.9.0-dev+tune (600 rows)
alignment: lag_search lag 3 ticks (0.05 s), 597 samples, t 0..9.95
FAIL metric top_speed (peak of speed): before 19.9 after 20.9 delta 1 allowed 0.398
PASS metric overshoot (overshoot of speed): ...
PASS channel speed (m/s): max |err| 0.04 at t 2.5, rms 0.01
```

Errors are `FeelError` values with stable codes: `feel_recording_invalid` (with the line), `feel_recording_version`,
`feel_record_invalid` (with the row), `feel_tolerance_invalid`, `feel_tolerance_version`, `feel_compare_invalid`
(a missing channel, a unit mismatch, no overlap, different tick rates under `LagSearch`, an empty window).

## Record the engine's vehicles

`regia_physics::feel` turns the engine's own runs into recordings, widening every `f32` value to `f64` exactly:

- `from_handling_trace` (the hover handling rig, 60 Hz): channels `fwd`, `lat`, `speed` (m/s), `yaw_rate` (rad/s),
  `altitude` and `dist` (m).
- `from_proving_run` (the car proving ground, 10 Hz): `speed` (m/s), `rpm`, `gear`, `lateral_g`, then per wheel
  `wheel<i>.slip_ratio`, `wheel<i>.slip_angle`, `wheel<i>.load` and `wheel<i>.compression`.
- `run_scenario(name, build)` runs one of the built-in scenarios with the default hull and car:

| Scenario | What runs |
|---|---|
| `hover-accel` | full thrust from rest for 6 s |
| `hover-coast` | input released at cruise speed for 30 s |
| `hover-turn` | full thrust and full steer at cruise for 3 s, then the steer released for 3 s |
| `car-accel` | the proving launch on flat ground for 12 s |
| `car-skidpad` | the proving skid-pad circle for 15 s |
| `car-bump-strip` | the proving launch over the bump strip for 12 s |

## Record a running game

A game records its own vehicles with `FeelPlugin` and a `FeelRecorder` resource. The game registers each channel
as a name, a unit and a probe `fn(&World) -> f64`; nothing records until a recording is started, and the plugin
adds nothing else to the schedule, so an app that never records keeps its fixed schedule as it was.

```rust,wrap
# use regia_app::prelude::*;
# let mut app = App::new();
use regia_physics::feel::{FeelPlugin, FeelRecorder};

fn hull_speed(_world: &World) -> f64 { /* read the player's hull */ 0.0 }

let mut recorder = FeelRecorder::new("partner-game", "0.9.0-dev");
recorder.register("speed", regia_feel::Unit::MetersPerSecond, hull_speed)?;
app.insert_resource(recorder).add_plugins(FeelPlugin);
```

The recorder samples once per fixed tick, after the physics step. Row times are tick numbers times the fixed tick
length (`k / FixedTime::hz`), never the wall clock, so two runs of the same inputs give the same time column. Stopping
writes the `.feelrec` (through a temporary file and a rename).

## Agent methods

| Method | Params | Answers |
|---|---|---|
| `feel.compare` | `before`, `after`, `tolerance`: project-relative paths of two `.feelrec` files and a `.feeltol.ron` | the report JSON, as `report.to_json()` |
| `feel.record` | exactly one of `start: { scenario, channels? }` or `stop: { out }` | on start `{ scenario, channels, recording }`; on stop `{ out, scenario, rows, channels, duration_s }` |

```json
{ "method": "feel.compare", "params": { "before": "feel/hover-accel.feelrec", "after": "feel/hover-accel.after.feelrec", "tolerance": "feel/hover-accel.feeltol.ron" } }
{ "method": "feel.record", "params": { "start": { "scenario": "hover-accel", "channels": ["speed", "yaw_rate"] } } }
{ "method": "feel.record", "params": { "stop": { "out": "feel/hover-accel.after.feelrec" } } }
```

`feel.record` start without `channels` records every registered channel. `stop.out` must stay inside the project.
A failing comparison is a normal answer with `"pass": false`; errors are:

- `F0003`: a file named by `before`, `after` or `tolerance` does not exist.
- `feel_io`: a file cannot be read or written, or is over the size limit.
- `feel_recording_invalid`, `feel_recording_version`, `feel_tolerance_invalid`, `feel_tolerance_version`: a file
  does not parse.
- `feel_compare_invalid`: the two recordings cannot be compared under the spec.
- `feel_record_invalid`: start while a recording runs, stop with none running, an unknown channel or no channel.
- `feel_recorder_missing`: the app has no `FeelRecorder` (it did not add `FeelPlugin`).

## Command line

```text
regia feel record --scenario hover-accel --out hover-accel.feelrec
regia feel compare hover-accel.before.feelrec hover-accel.feelrec --tol hover-accel.feeltol.ron [--json]
```

`regia feel compare` prints the report (failing metrics and channels first, or the JSON with `--json`) and exits 0
when it passes and 1 when it fails; an unreadable or invalid file also exits 1 with its `[feel_*]` code on stderr.

## Parity baselines

`crates/regia_physics/tests/feel/` holds a blessed `<scenario>.feelrec` and a `<scenario>.feeltol.ron` per built-in
scenario; `cargo test -p regia_physics --test feel_parity` runs every scenario and compares it with its baseline.
Feel numbers never move silently: a change that moves a metric past its tolerance fails, naming the metric.

The tolerances name what a driver notices (time to cruise, top speed, coast distance, turn rate, sprint time, skid-pad
grip, suspension travel). Their limits sit above the run-to-run spread (zero between runs on one host; the cross-host
measurement is described in ADR-14792) and well under a 10 % change. To accept new feel numbers, write the ADR that explains them in
`tests/feel/BLESSED`, then run with `REGIA_FEEL_BLESS=1`. The bless refuses when the baselines already carry that ADR,
so an old ADR cannot cover a new change.

On a device (an Android phone through `adb`), the build machine's source path does not exist: push the test binary
and the `tests/feel` files, and point `REGIA_FEEL_DIR` at the pushed directory.

## Backend parity

The physics backend that replaces the current one must pass the same `feel_parity` scenarios against the same
baselines, unchanged: the baselines are the feel of the shipping backend. The current backend retires only when the
new one passes every scenario; a scenario that fails is either a bug in the new backend or a feel change that needs
its own ADR and re-bless, never a widened tolerance.

## Verify

- `cargo test -p regia_feel`: identical runs pass with zero error; one channel scaled by 1.05 fails exactly the
  metrics with `rel` under 5 % and names them; a 3-tick delay passes under `LagSearch` (lag 3) and fails under
  `SameTicks`; the report JSON is byte-identical over 100 runs and across 12 threads; parse → write → parse is
  byte-exact; the analytic metric tests (step, first-order lag, damped sine, ramp).
- `cargo test -p regia_agent --test fuzz_targets` (targets `feel_recording_parse`, `feel_tolerance_parse`) and
  `cargo test -p regia_agent --test format_corpus`.
- `cargo test -p regia_physics --test feel_parity`: every scenario matches its baseline; 10 % more thrust fails
  naming `time_to_cruise`, 10 % more coast drag fails naming `coast_distance`; the report JSON is the same on every
  run; the bless refuses an ADR the baselines already carry.
- `cargo test -p regia_cli --test feel_cli`: `regia feel compare` exits 0 on the same recording twice and 1 on a
  run with more thrust; the `--json` report is byte-identical across runs.
- `cargo test -p regia_agent --test feel_agent_smoke`: `feel.compare` and `feel.record` over the real protocol.
