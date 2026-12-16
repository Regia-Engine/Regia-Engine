# Feel tolerance spec: `.feeltol.ron` v1

ADR-14443. New file family `feel-tolerance`: how far a run may drift from a reference run before its feel
counts as changed. Reader and writer: `regia_feel::FeelTolerance` (`from_ron_str`, `to_ron_string`);
consumer: `regia_feel::compare(before, after, &tolerance)` over two [feel recordings](feel-recording-v1.md).
Fuzz target `feel_tolerance_parse`; corpus `feel-tolerance/v1.feeltol.ron`. The spec is a test input, so
`regia upgrade-project` does not plan it in v1.

## v1

RON, at most 1 MiB; the writer refuses a spec whose canonical text would be longer (RON writes every
number in full decimal, so extreme values grow), so it never writes a file the reader refuses. `format_version` is read before the typed parse, so a newer file is refused by its
version (`feel_tolerance_version`) even when its fields have changed. Unknown fields are refused at every
depth, including inside enum variants (`feel_tolerance_invalid`; the message names the field).

```ron
(
    format_version: 1,
    alignment: LagSearch(max_lag_s: 0.25),   // or SameTicks, or Resample(hz: 120.0)
    window: Some((0.0, 10.0)),               // optional: compare only this time span (after alignment)
    channels: {                              // per-sample checks, in this order
        "speed": (abs: 0.05, rel: 0.02, rms: Some(0.03)),
        "yaw": (abs: 0.01, rel: 0.0),
    },
    metrics: [
        (name: "speed_peak", kind: Peak, channel: "speed", abs: 0.1, rel: 0.05),
        (name: "speed_t90", kind: TimeToThreshold(threshold: 18.0, rising: true), channel: "speed", abs: 0.05, rel: 0.0),
        (name: "speed_settle", kind: SettleTime(band: 0.4, target: 20.0), channel: "speed", abs: 0.1, rel: 0.0),
    ],
)
```

**Alignment.** How the two runs' samples are paired before anything is measured:

- `SameTicks`: both recordings have the identical `t` column; anything else is an error.
- `Resample(hz)`: both are linearly interpolated onto the grid `start + k / hz` over the span both cover.
- `LagSearch(max_lag_s)`: both have the same ticks and the same `tick_hz`. Every whole-tick lag in
  `±round(max_lag_s × tick_hz)` (capped at one less than the row count) is tried on the first channel of
  `channels`, and the lag with the smallest **mean** squared difference over the overlapping samples wins
  (the mean, because each lag overlaps a different number of samples). Ties go to the smaller `|lag|`, then
  to the negative lag. A positive lag means the second run is late. The second run is shifted onto the first
  run's time axis. `LagSearch` needs at least one channel.

**Channels.** A map from channel name to `(abs, rel, rms)`; the authored order is kept and duplicate names
are refused. At most 256. Each aligned sample passes when `|after − before| <= abs + rel × |before|`. The
channel passes when every sample passes, or, with `rms: Some(limit)`, when the root-mean-square difference
is at most `limit` even though some samples failed.

**Metrics.** At most 1024, unique names of 1–128 bytes without control characters, each on one channel.
A metric is computed on both runs and passes when `|after − before| <= abs + rel × |before|`; when neither
run has a value (a threshold never crossed) it passes, when only one does it fails. Kinds:

| Kind | Value |
|---|---|
| `Peak` | largest sample |
| `Min` | smallest sample |
| `Final` | last sample |
| `TimeToThreshold(threshold, rising)` | seconds from the first sample to the first crossing, linearly interpolated |
| `SettleTime(band, target)` | seconds until the signal enters `target ± band` for the last time, the band-edge crossing interpolated (0 if never outside; none if it ends outside) |
| `Overshoot(target)` | how far the signal passes `target`, as a fraction of the step from the first sample to `target` (none when the step is 0) |
| `Integral` | trapezoidal integral over time |
| `MeanOver(from_s, to_s)` | mean of the linearly interpolated signal over the span; the span must lie inside the data |

All numbers are finite; `abs`, `rel`, `rms` and `max_lag_s` are non-negative, `hz` and `band` positive;
a window and a `MeanOver` span run forwards. Every channel and metric must name a channel of both
recordings with the same unit, checked when the runs are compared.

**Fingerprint.** `regia_feel::feel_tolerance_schema_fingerprint()` states the document shape and limits;
`cargo xtask check-formats` hashes it into `format-hashes.ron`.
