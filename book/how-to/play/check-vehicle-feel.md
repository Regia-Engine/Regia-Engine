# Check vehicle feel

<!-- index: Feel -->
<!-- index: Vehicle feel -->
<!-- index: Feel recording -->
<!-- index: Feel parity -->

You tuned a vehicle, changed a physics setting or upgraded the engine, and want to know whether the vehicle still
drives the same. Record the same scenario before and after, say how far each number may move, and compare. This
page is the procedure. The reference is [Feel recordings and comparison](../../agents/feel.md); the design is
ADR-14443 (the formats) and ADR-14792 (the harness).

## 1. Record before the change

For the engine's built-in scenarios, use the command line:

```text
regia feel record --scenario hover-accel --out feel/hover-accel.before.feelrec
```

The scenarios are `hover-accel`, `hover-coast`, `hover-turn`, `car-accel`, `car-skidpad` and `car-bump-strip`.

For your own vehicle in your running game, add `FeelPlugin`, insert a `FeelRecorder` with one probe per channel
you care about (speed, yaw rate, lateral acceleration), drive the same inputs each time, and record through the
agent protocol:

```json
{ "method": "feel.record", "params": { "start": { "scenario": "hover-accel" } } }
{ "method": "feel.record", "params": { "stop": { "out": "feel/hover-accel.before.feelrec" } } }
```

Drive with scripted input (`play.inject_input`, `play.step`) rather than by hand, so both runs see the same inputs
on the same ticks.

## 2. Say what may change

Write `feel/hover-accel.feeltol.ron`. Name the numbers a driver notices and give each a limit:

```ron
(
    format_version: 1,
    alignment: SameTicks,
    channels: { "speed": (abs: 0.05, rel: 0.01) },
    metrics: [
        (name: "time_to_cruise", kind: TimeToThreshold(threshold: 27.0, rising: true), channel: "speed", abs: 0.0, rel: 0.02),
        (name: "top_speed", kind: Peak, channel: "speed", abs: 0.0, rel: 0.01),
    ],
)
```

Keep each limit above the run-to-run spread you measure (run the before case twice, on two machines if you can) and
below the change you would notice.

## 3. Record after the change and compare

```text
regia feel record --scenario hover-accel --out feel/hover-accel.after.feelrec
regia feel compare feel/hover-accel.before.feelrec feel/hover-accel.after.feelrec --tol feel/hover-accel.feeltol.ron
```

The command exits 0 when every metric and channel is within its limit and 1 when one is not, printing the failing
ones first. An agent calls `feel.compare` with `before`, `after` and `tolerance` and reads `pass` and `metrics`.

## 4. Keep the numbers from moving silently

Commit the before recording and the tolerance next to a test that compares a fresh run against them, as the engine
does for its own vehicles in `crates/regia_physics/tests/feel_parity.rs`. When a feel change is intended, write down
why (an ADR or a changelog entry), then re-record the baseline. Never widen a limit to make a failing run pass.

See also: [Live tuning](../../user-guide/editor-guide/live-tuning.md) (change the feel while the game runs),
[Vehicle tuning](../../user-guide/editor-guide/vehicle-tuning.md).
