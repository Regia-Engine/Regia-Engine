# Replay budget (`play.replay_budget`)

A perf test for your game: replay an input recording, measure every replayed frame, and fail when the frame times are
over a budget (ADR-16866).

## Add a perf test to a game

1. Record a play session of a representative stretch, longer than the warmup (120 frames by default). Use
   `demo.record_start` and `demo.record_stop` ([recorded demos](demo.md)). A recording that starts with a world
   snapshot is also checked for desyncs.
2. Put the file in the project, for example `tests/replays/first-level.regiademo`.
3. Declare the budget in `Regia.toml`:

   ```toml
   [perf_budget]
   replay = "tests/replays/first-level.regiademo"
   p95_ms = 16.6
   p99_ms = 25.0
   max_ms = 50.0
   warmup_frames = 120
   settings = "medium"
   ```

4. Run it. From an engine checkout:

   ```sh
   cargo xtask replay-budget --project path/to/my_game --out target/perf/report.json
   ```

The command exits with 0 when the replay is within budget. It exits with a nonzero code when a limit is exceeded, the
replay desyncs, or the run fails. Set the limits on the machine that runs the test: frame times from two machines do
not compare. Start with limits a little above what the machine measures, then lower them as the game gets faster.

Every key of the table is in `docs/formats/regia-toml-perf-budget.md`.

## Call the method

```json
{"jsonrpc":"2.0","id":1,"method":"play.replay_budget","params":{"replay":"tests/replays/first-level.regiademo","budget":{"p95_ms":16.6,"max_ms":50},"timeout_ms":600000}}
```

| Parameter | Meaning |
|---|---|
| `replay` | The recording, relative to the project. Omit it to use the budget's own `replay`. |
| `budget` | An object with the keys of the `[perf_budget]` table. Omit it to use the project's table. With neither, the run measures and always passes. |
| `timeout_ms` | How long the connection waits for the answer. Set it: a replay is often longer than the default 30000 ms. |

The answer comes when the replay has ended:

<!-- not-a-request -->
```json,ignore
{
  "format": "regia-replay-budget", "version": 1, "passed": true, "exceeded": [],
  "budget": { "replay": "tests/replays/first-level.regiademo", "p95_ms": 16.6, "p99_ms": null, "max_ms": 50.0,
              "warmup_frames": 120, "settings": null, "resolution": [1920, 1080] },
  "replayed_frames": 1800,
  "work": { "frames": 1680, "p50_ms": 6.1, "p95_ms": 8.9, "p99_ms": 10.2, "max_ms": 14.7 },
  "cpu":  { "frames": 1680, "p50_ms": 3.2, "p95_ms": 4.4, "p99_ms": 6.0, "max_ms": 14.7 },
  "gpu":  { "frames": 1680, "p50_ms": 6.1, "p95_ms": 8.9, "p99_ms": 9.8, "max_ms": 10.4 },
  "worst": [ { "frame": 812, "work_ms": 14.7, "cpu_ms": 14.7, "gpu_ms": 7.0,
               "spans": [ { "name": "fixed_update", "ms": 11.9, "source": "cpu" } ] } ],
  "run": { "adapter": "...", "backend": "vulkan", "build": "release", "headless": true,
           "resolution": [1920, 1080], "tick_rate_hz": 60.0, "hashes_checked": true }
}
```

The numbers above show the shape; they are not a measurement.

- **`work`** is what the budget judges: per frame, the larger of the CPU and GPU times. CPU time leaves out the frame
  cap, the event loop's sleep and the swapchain waits, so vsync does not count.
- **`gpu`** is `null` on a device without timestamps. Those frames are judged by CPU time.
- **Percentiles** are nearest-rank, so each is the time of a frame that ran.
- **`worst`** has the five slowest frames, slowest first. `frame` is the index in the recording, from 0 and counting
  the warmup. `spans` are its most expensive CPU spans and GPU passes. CPU spans include their children.
- **`hashes_checked`** is `false` for a recording that holds inputs alone. It plays from the game's current state.

Each frame plays one recorded step, so a slow machine does not skip steps and the replay does not run in real time.
The render preset, the clock and the offscreen draw are put back when the run ends.

## Errors

| Code | Meaning |
|---|---|
| `budget_exceeded` | A limit was exceeded. The message has the numbers, and `data.report` is the full report. |
| `replay_desync` | The world differed from the recording at a keyframe. `data.tick` is the step. The frame times are not judged. |
| `replay_not_found` | No file at that path in the project. |
| `replay_unplayable` | The file does not load, is not longer than the warmup, or was recorded at another fixed rate; or the game has no input recorder. |
| `replay_stalled` | Playback stopped before the last step, for example because the game is paused. |
| `budget_invalid` | The budget has no replay or no limit, or a wrong or unknown key. |
| `F0017` | A replay is already being measured, or the game is recording. |

## The command

`cargo xtask replay-budget` builds the project's game in the `release` profile, starts it with
`REGIA_SESSION_RENDER=offscreen` (no window, but a GPU device), waits until no pipeline is compiling, calls the method
and writes the report to `--out`. The game's log goes beside it.

| Option | Meaning |
|---|---|
| `--project DIR` | The game project (default: the current folder of the engine checkout). |
| `--exe FILE` | Run this build instead of building. It needs the engine's `agent` feature, which shipping profiles leave out. |
| `--bin NAME`, `--profile NAME` | Which binary to build, and how. |
| `--replay FILE` | Another recording than the table's. |
| `--out FILE` | The JSON report (default `target/replay-budget/report.json`). |
| `--start-s N`, `--timeout-s N` | How long the game may take to start and warm up (180), and the replay (1800). |
| `-- ARGS` | Arguments for the game, for example one that skips its title screen. |

When the run fails before it can measure, the report file has `"passed": false` and an `error` with `code` and
`message` in place of the statistics.
