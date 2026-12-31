# ECS-free prediction driver (agents)

<!-- index: Prediction driver -->
<!-- index: PredictionDriver | see: Prediction driver -->

`regia_net::predict_driver` is client prediction and server reconciliation without the ECS (ADR-16136). It is in the
core build (`default-features = false`). The ECS path, with its four-step loop, is
[Net prediction](net-prediction.md). The driver follows the same rules for one predicted body: one state the game
steps, one input per tick.

This page adds no agent method. The driver is an object the game owns, and `PredictionDriver::stats` returns its
counters to the game. A game that wants them on the agent protocol publishes them through its own surface. There
are no error codes: every call returns a value. A state the driver cannot use returns a `Reconcile` that says so.

## What the game supplies

`PredictedSim` has these items:

| Item | Role |
|---|---|
| `type State: Clone` | The predicted state, one per tick. Keep it a plain value: the driver clones it into its ring. |
| `type Input: Clone + Default` | One tick's input. `Default` is the input of a tick the client never sent (see `catch_up`). |
| `step(&mut self, state, tick, input, first_run)` | One fixed step. `first_run` is false on a re-run after a correction. Fire one-shot effects (sounds, particles) only on the first run. |
| `matches(&self, predicted, server)` | Whether a prediction stands. Compare bits for a deterministic step, or use a tolerance. |
| `error_m(&self, predicted, server)` | The size of a mismatch in metres, for `max_error_m` and `last_correction_m`. |
| `pose(&self, state)` | The pose to draw `(Vec3, Quat)`. The visual offset is the jump in this pose. |
| `checksum(&self, state)` | Optional. `PredictionDriver::checksum(tick)` returns it for a held tick, for desync reports. |

## The loop

<!-- ignore-reason: a sketch over the game's own driver, state and input; the compiled loop is examples/predict_driver.rs -->
```rust,ignore
let mut driver = PredictionDriver::new(MyGame, DriverSettings::default(), MyState::default());
// The first server state starts the driver at its tick.
driver.start(server_tick, &server_state);
// Each fixed step: predict the next tick with this tick's input, and send the input stamped with it.
let tick = driver.predict(&input);
// Each server state, in arrival order (stale and duplicated ones are dropped):
match driver.on_server_state(tick, &state) { /* Confirmed, Corrected { .. }, Reset { .. }, ... */ }
// Each fixed step, after the ticks: decay the offset; draw `driver.drawn_pose()`.
driver.advance_visual();
```

When the client's clock steps forward by more than one tick, call `catch_up(to)`. It runs the skipped ticks with the
default input, as the ECS start does. `examples/predict_driver.rs` runs this loop with no sockets:
`cargo run -p regia_net --no-default-features --example predict_driver -- --delay 8 --loss-every 50`.

## The reconcile

| The server's state for tick `t` | Result | Counted in |
|---|---|---|
| `t` older than the newest state taken | `Stale` | `stale` |
| `t` equal to it | `Duplicate` | `duplicates` |
| The prediction for `t` matches | `Confirmed` | `confirmed` |
| A mismatch at most `resim_depth` ticks back | `Corrected { resim_ticks, error_m }`: move to the server's state and re-run the held ticks after `t` | `corrections`, `resim_ticks` |
| A mismatch deeper than `resim_depth` | `Reset { cleared: false }`: the same re-run while the ring holds the inputs | `resets` |
| `t` past the ring, or ahead of the client | `Reset { cleared: true }`: the history restarts from the server's state, and the drawn pose snaps | `resets`, `cleared`, `snaps` |

`resim_ticks_last` and `max_resim_ticks` are the re-run lengths. The jump in the drawn pose goes into the visual
offset. A jump over `snap_distance_m`, or a rotation over 90 degrees, snaps instead. The offset decays toward zero with
a half-life of `smooth_half_life_ms`, and no step moves it more than `max_correction_speed_mps × step_ms`. `max_pop_m`
is the largest step the offset took.

## Settings

`DriverSettings::default()` matches `PredictionSettings::default()` for the shared values: `resim_depth` 32,
`smooth_half_life_ms` 40, `snap_distance_m` 2, and `max_correction_speed_mps` 5. `history_ticks` is 128, the input
history of the ECS path. `step_ms` is the fixed step, 1000/60 by default. Set it from the game's real tick rate,
because the offset decay depends on it.

## Memory

The ring has `history_ticks` slots and is allocated once in `new`. Predicting, reconciling, re-running and decaying
allocate nothing (`tests/predict_driver_alloc.rs` counts 0 allocations over 4,000 ticks with corrections and resets).
The driver stores states and inputs with `Clone::clone_from`. A `State` or `Input` that owns heap memory allocates
only when its `clone_from` does, so a `Vec` that reuses its buffer settles to no allocation.

## Not covered

Several entities, predicted spawns, moving bases, teleports and time dilation stay on the ECS path
([Net prediction](net-prediction.md)). A game with several predicted bodies can put them in one `State`. For
lockstep rollback of every player's inputs, use `RollbackLog` ([Net rollback](net-rollback.md)).

## Tests

- `cargo test -p regia_net --no-default-features --lib predict_driver`: the reconcile rules on a 1-D body.
- `cargo test -p regia_net --test predict_driver_loss`: a 60 Hz server and client over a conditioned loopback with
  loss, jitter, reordering and duplication, plus a determinism run. The connection drops datagram duplicates and
  adaptive input redundancy covers random loss, so the harness adds what reaches a game anyway: the server resends
  the previous state every 7th send, a reordered state is held past the 33 ms state interval, and the heavy-loss runs
  drop the whole up link for 150 ms every second while the script runs. One run of each:

  | Run | States | Server ticks without the input | Corrections | Resets | Stale | Duplicates | Longest re-run | Largest offset step | Snaps |
  |---|---|---|---|---|---|---|---|---|---|
  | Internet link (2 % loss, 20 ms jitter, 120 ms round trip) | 673 | 0 | 0 | 0 | 3 | 96 | 0 | 0 | 0 |
  | 10 % loss and outages | 630 | 156 | 82 | 0 | 9 | 81 | 15 ticks | 0.017 m (cap 0.083 m) | 0 |
  | The same at `resim_depth` 2 | 630 | 156 | 0 | 82 | 9 | 81 | 15 ticks | 0.017 m | 0 |
- `cargo test -p regia_net --test predict_driver_alloc`: no allocation per tick.
- `cargo test -p regia_framework --features net --test net_hover_driver_parity`: net_hover's step through the driver
  beside the ECS path on the same runs. It checks states, corrections, resets, snaps, error and visual offset bit for
  bit.
- `cargo bench -p regia_net --bench predict_driver`: one reconcile that re-runs 8 or 30 ticks, for one body and for
  64 bodies in one state. On an Apple M5 laptop (release, `--no-default-features`):

  | State | Re-run 8 ticks | Re-run 30 ticks | One predicted tick |
  |---|---|---|---|
  | One body | 42 ns | 169 ns | 7.2 ns |
  | 64 bodies | 286 ns | 856 ns | 26.8 ns |
