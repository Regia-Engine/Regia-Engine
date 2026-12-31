# `Regia.toml` `[perf_budget]` table

The frame-time budget of a game's recorded input (ADR-16866). Rust: `regia_framework::perf_budget::PerfBudget`. Read by
the agent method `play.replay_budget` and by `cargo xtask replay-budget`; the running game does not use it otherwise.

```toml
[perf_budget]
replay = "tests/replays/first-level.regiademo"
p95_ms = 16.6
p99_ms = 25.0
max_ms = 50.0
warmup_frames = 120
settings = "medium"
resolution = [1920, 1080]
```

| Key | Default | Meaning |
|---|---|---|
| `replay` | required | The recording, `.regiademo` or `.frec`, relative to the project. |
| `p95_ms` | none | Most milliseconds the 95th percentile frame may take. |
| `p99_ms` | none | Most milliseconds the 99th percentile frame may take. |
| `max_ms` | none | Most milliseconds any frame may take. |
| `warmup_frames` | `120` | Leading frames that are replayed but not measured. The recording must be longer. |
| `settings` | the game's own | Render profile preset applied for the run and put back after it (`render.set_profile` lists them). |
| `resolution` | `[1920, 1080]` | Width and height of the offscreen views. A windowed game keeps its window size. |

At least one limit is required. A limit is a finite number above 0, and a frame time equal to it passes. Percentiles
are nearest-rank: the smallest measured time with at least that share of the frames at or below it. A frame's time is
the larger of its CPU and GPU times (`book/agents/replay-budget.md`).

The table is optional, so manifests without it read as before: no version bump and no migrator. Unknown keys inside it
are an error, because a misspelled limit would be a check that never fails. A wrong table answers `budget_invalid`.

This is not `docs/perf-budgets.ron` (`perf-budgets-ron.md`), the engine's own registry of measured numbers.
