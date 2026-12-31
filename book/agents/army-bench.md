# Army bench: many units on the CPU

`samples/army_bench` is a fixed many-unit battle that measures what a tick and a frame cost on the CPU. Use it to
compare two builds on one machine, or to see which system a many-unit game should look at first. Two teams drive over a
2 km heightfield with 300 static props; every unit is a dynamic body with a turret, a barrel and four wheels as child
entities. Each tick every unit steers, looks for the nearest enemy, runs a lock-on cone and casts a line-of-fire ray;
Lua mods give orders, shots start sounds, blasts and ground rings, and a server sends snapshots to synthetic peers.

The sample adds no agent-protocol methods of its own. Its JSON summary is what an agent reads back, and the engine's
own methods (`play.pause`, `play.step`, `physics.stats`, `physics.raycast`) work on it.

## Run it

```sh
cargo run --release -p army_bench -- --headless
cargo run --release -p army_bench -- --headless --units 400 --json army400.json
cargo run --release -p army_bench -- --offscreen --units 200 --png last.png
cargo run --release -p army_bench
```

| Flag | Default | Meaning |
|---|---|---|
| `--headless` | | The simulation tick only: no GPU, no window, a headless audio backend. |
| `--offscreen` | | The full frame into a texture: needs a GPU, no display. |
| (neither) | | The full frame in a window, with vsync off. The window is not resizable, so that a tiling window manager leaves it at `--size`. |
| `--vsync` | off | Windowed: present with vsync, to see whether a run holds the display's refresh rate. A frame time then includes the wait for the display. |
| `--units N` | 200 | Units over both teams, 2 to 10,000. |
| `--lua-vms N` | 14 | Lua mods, one VM each; 0 leaves the scripts out. |
| `--lua-parallel` | off | Opt Lua mods into parallel `on_tick` (`luamod.ron` v2 `parallel_tick: true`, ADR-16075); `--workers serial` keeps them serial. |
| `--clients N` | 8 | Net peers that get snapshots; 0 leaves the net layer out. |
| `--interest` | off | Use net interest management with a spatial profile. |
| `--unique-meshes` | off | Drawn modes: every unit part owns its mesh and material, so nothing can be instanced. |
| `--rebuild-meshes N` | 0 | Drawn modes: `N` units get a new chassis mesh every tick, each one a GPU upload. |
| `--seed N` | 1 | Seed of every random choice. |
| `--ticks N`, `--warmup N` | 1200, 300 | Measured ticks, and ticks run before them. |
| `--size WxH` | 1920x1080 | Render size. |
| `--hash` | off | Headless: print the state hash every 100 ticks. |
| `--json FILE` | none | Also write the summary to `FILE`. |
| `--png FILE` | none | Offscreen: write the last frame to `FILE`. |
| `--contract army200\|army400` | off | The partner contract's battle: 200 or 400 craft in eight groups with four static defenders each, shots in flight, 14 snapshot recipients at 20 Hz, warm through tick 1200 and two 600-tick windows (ticks 1201-1800 and 1801-2400). Drawn modes default to 1280x720. |
| `--script batch\|per-unit` | batch | With `--contract`: `batch` asks the script's query mix through `regia.positions` and `regia.query_batch` ([Query batches](lua-query-batch.md)); `per-unit` asks one question per unit in Lua. Both give the same orders and state hash; the JSON names the one used in `script`. |
| `--workers serial\|N` | engine default | `serial` runs every schedule on one thread; `N` sizes the compute pool to `N` workers. |
| `--query-workers N` | 1 | Targeting cone and line-of-fire batches: `1` runs them on the targeting system's thread; `N` runs them on a pool of `N` threads of their own plus that thread. The answers and the state hash are the same for every value; the JSON names it in `query_workers`. |
| `--style detailed\|classic` | detailed | Drawn modes: `classic` draws unlit materials with no shadows. |
| `--check-order` | off | Run the battle once per worker setting (serial twice, then 1, 2, 4 and 8) in child processes and compare the nine services' per-tick digests; prints PASS, FAIL or NOT RUN per service and exits 1 on a FAIL. |
| `--digest FILE` | none | Write one line per tick with the nine services' digests to `FILE`. |
| `--ai-rows FILE` | none | Write one CSV row per measured frame with `army_ai` and its stage spans to `FILE`. |

Exit codes: 0 done, 1 bad arguments or a failed run (the reason is on stderr).

## The output

A run prints a table, the summary JSON, and one line for scripts:

```text
army-bench tick units=200 lua=14 clients=8 interest=false: p50 4.787 ms p95 5.855 ms
```

The drawn modes say `frame` instead of `tick` and add `gpu_p50`. In the JSON:

- `timing` holds p50, p95, max and mean in milliseconds for the whole tick or frame, for each span and, in the headless
  and offscreen modes, for each ECS system and crate. The windowed mode has the system and crate tables only with
  `REGIA_TELEMETRY=off`, because the engine's telemetry otherwise reads the system times.
- `counts` holds the work done over the whole run: rays, cone hits, shots, orders, net bytes, live effects and voices.
- `draws` (drawn modes) says how many draws the last frame had and how many were instanced.
- `state_hash` covers the simulation state at the end.
- `windows` (with `--contract`) holds each 600-tick window: tick p50/p95/mean, then min/mean/max of live craft, shots in
  flight, shots fired, impacts, grid queries and candidates, rays, terrain probes, script queries and contact pairs, the
  body count, the state hash at the window's last tick and whether the window is admitted (peak and mean live craft at
  least 95 % of the craft count). Every mode records windows. In the offscreen and windowed modes `tick_ms`
  holds whole-frame times.
- `renderer_cache` (drawn modes) holds the renderer's mesh and material counts and uploads; `steady_mesh_uploads` counts
  mesh uploads during the measured frames, which is 0 for the default scene.

With `--contract`, one line per window follows the summary:

```text
army-bench contract units=200 window=1 ticks..1800: tick mean 4.912 ms p50 4.801 ms p95 5.902 ms; live ...; admitted yes
```

## Exact-order checks

`--check-order` turns each service's ordering rule into a digest per tick and compares the digests across worker
settings. The nine services are the spatial grid (nearest and lock-on results, plus a brute-force reference),
physics (world state and contact pairs), Lua (every emitted event in order), drawing (the draw counts), transforms
(the world transforms, plus a parent-before-child reference), audio (the rendered samples), effects (instances in
order), net (every datagram's bytes) and the simulation state hash. A service that the run does not exercise (drawing
in headless mode, for example) reports NOT RUN.

```sh
cargo run --release -p army_bench -- --headless --contract army200 --ticks 120 --warmup 0 --check-order
```

Read the timings with care:

- A system's time includes the spans inside it, and spans are summed over threads. Do not add the two tables together.
- The default scene shares its meshes and materials, which is the renderer's best case. Compare it with
  `--unique-meshes` and `--rebuild-meshes` before you conclude that a game's draw cost is the engine's.
- On a shared machine take the median of at least five runs, and alternate the two builds you compare.

## Checks

- Two runs with the same flags must print the same `state_hash`; `--interest` must not change it.
- `tests/agent_dogfood.rs` drives the battle over the agent protocol: pause, step, `physics.stats`, a ray at the ground.
- `tests/workload.rs` checks that every part of the workload really runs.
- `tests/workload.rs` also checks the contract battle (groups, defenders, shots in flight) at a small size, and
  `tests/order.rs` runs `--check-order` on a short battle.
- `scripts/bench/army-nightly.sh` records bench 1 at 200 craft every night (median of three runs, p95 per window); it
  records and does not gate.
- `tests/budget.rs` holds the two ignored release measurements behind the `army200_*` rows of `docs/perf/budgets.ron`.

Recorded numbers are in `docs/perf/army-bench.md`.

## Ordered targeting query batches (ADR-16160)

Every tick freezes the units' positions and directions, evaluates cones in fixed groups of 64,
then queues rays to the chosen targets. Rays use one shared physics index and fixed 64-ray
chunks. Targets, visibility flags and counters are applied in original unit order. The nearest
query, exact cone test, tie-breaking and firing order retain their scalar behavior.

By default the batches run on the targeting system's own thread. `--query-workers N` (N from 2)
runs them on a pool of N threads of their own, with the targeting thread claiming chunks too; the
pool is not the shared compute pool, so a batch waiting for its helpers never runs another
system's task. Measured on a busy shared host, that parallel path lowered the targeting median but
raised its 95th percentile by about 2 ms (helpers preempted mid-chunk hold up the join), which is
why it is off by default. The output is the same either way.

The sample has no new protocol method. Existing `play.pause`, `play.step`,
`physics.stats` and `physics.raycast` still inspect the same battle; `tests/agent_dogfood.rs`
drives those methods end to end. A nonempty line-of-fire batch increments
`physics.stats` `query_batches_last_frame`; its individual rays still count in
`queries_last_frame`. No new protocol error code is introduced.

For seeded batch versus scalar checks, run:

```text
cargo test -p army_bench --lib queries::tests
cargo test -p regia_physics --test query_batch ordered_ray_buffers
cargo test -p regia_physics --test ordered_ray_alloc -- --nocapture
cargo test -p regia_detsim --test ordered_in_place
cargo run --release -p army_bench -- --headless --contract army400 --check-order
cargo run --release -p army_bench -- --headless --contract army400 --query-workers 4 --check-order
```

The combined cone/ray wall span is `army_ai_query_batch`. The phase spans are `army_ai_cone_batch`, `army_ai_line_of_fire_batch` and
`physics_query_batch_ordered`; each in-place ordered work group carries an opt-in trace-level `par_chunk` span.
The batch spans on the caller measure wall time, while `par_chunk` totals sum across threads.
Caller-owned requests, results, spatial scratch and guard logs keep their high-water capacities.
On the default path a warm tick allocates nothing for the batches. With `--query-workers`, the scoped
task scheduler may still allocate; this is recorded separately by `ordered_ray_alloc`.
