# Parallel engine services for large matches

A match with 200 to 400 active units relies on nine engine services that can each spread their per-tick work over
worker threads. For each one this page gives the Regia API, the order guarantee that keeps a parallel run identical
to a serial one, the contract bench that checks that guarantee, and the numbers on record.

## Run the contract benches

```sh
# All nine services at 200 and 400 units, every core, one table:
cargo xtask perf-contract

# Some services, a fixed worker count, JSON instead of a table:
cargo xtask perf-contract --only spatial,collision,snapshot --workers 4 --json

# Every option: --units 200,400  --workers N  --ticks 60  --warmup 10  --only <ids>  --seed N  --json
cargo xtask perf-contract --help
```

The benches live in the dev-only crate `regia_perf_contract` (ADR-16260). The bench id of each service is its row id
below (`scheduler`, `spatial`, `collision`, `lua`, `draw-list`, `transforms`, `audio`, `vfx`, `snapshot`). How a row
is measured:

- Each service builds two copies of the same seeded workload: a serial reference and a parallel copy that runs on
  `regia_core::tasks`' compute pool.
- Every tick both copies step, their output digests must be equal, and the copy that runs first alternates by tick,
  so cache warmth favors neither.
- The counts per tick come from the 200-unit and 400-unit match shapes (below), interpolated linearly for other
  `--units` values.
- After 10 warm-up ticks the bench times 60 ticks and reports the serial and parallel median and p95 (nearest rank),
  and the median speedup.
- A digest mismatch is a failed row: the table says `MISMATCH at tick N` and the command exits with code 1.

`cargo test -p regia_perf_contract` runs every service at both shapes with 1 and 4 workers for a few ticks and
checks parity, so a broken order guarantee fails a test, not only a bench.

## Match shapes

Counts per tick (60 Hz simulation, 20 Hz network send):

| Quantity | 200 units | 400 units |
|---|---:|---:|
| physics bodies | 347 | 594 |
| narrow-phase pair tests | 482 | 1882 |
| live shots | 101 | 108 |
| nearest-object queries | 36 | 66 |
| nearest-enemy queries | 46 | 47 |
| radius queries | 4 | 4 |
| aim queries | 73 | 135 |
| sight queries | 330 | 744 |
| transform nodes | 3218 | 4165 |
| rendered instances | 2903 | 3677 |
| distinct meshes | 251 | 292 |
| distinct materials | 106 | 139 |
| script VMs | 14 | 14 |
| snapshot recipients | 14 | 14 |
| snapshot budget per recipient per send | 6250 B | 6250 B |

## The nine services

"On base" means the API is in the engine now. "Lands with" names the lane that adds the batch or parallel entry
point; until it merges, the bench row runs a kernel of the same shape and checks the same order guarantee.

| Service (bench id) | Regia API | Order guarantee | What the bench runs |
|---|---|---|---|
| Job scheduler (`scheduler`) | On base: `regia_core::tasks::{init, TaskPoolOptions, ComputePool, scope, par_chunks, par_chunks_mut}`. Lands with work branch `detsim-ordered-par-map`: ordered parallel map and fold; with work branch `perf-det-parallel-schedule`: a deterministic parallel schedule executor. | `par_chunks` and `par_chunks_mut` return one result per chunk in chunk order, whatever order the workers finish in. The chunk size is the caller's, so the split does not depend on the worker count. | A light per-unit job: each unit reads last tick's positions, scores 16 candidates and proposes a velocity; proposals come back by unit index and commit serially. Mostly the cost of dispatch, wait and ordered collection. |
| Spatial queries (`spatial`) | On base: `regia_phys_core::spatial::{DetSpatial, BroadphaseConfig}`. Lands with work branch `perf-spatial-batch` and work branch `perf-ai-query-batch`: batched queries over one grid. | Nearest ties pick the lowest slot; candidate lists come back in ascending slot order; batch results are indexed by query order. | The shape's nearest, radius, aim and sight queries on `DetSpatial`. Queries take `&mut self`, so the parallel copy keeps one grid per worker lane. |
| Collision (`collision`) | On base: `regia_phys_core::narrow::convex::collide_hulls`, `regia_phys_core::narrow::{Hull, LocalManifold}`, `regia_phys_core::narrow::manifold::SatCache`. Lands with work branch `phys-collide-batch-r2`: a batched contact query that merges worker results in pair order. | Hulls are immutable during the pass; each pair keeps its own `SatCache`; results are merged in submitted pair order. | The shape's pair tests through `collide_hulls` with persistent `SatCache`s, on 14-vertex hulls. |
| Script VMs (`lua`) | On base: `regia_script_lua::{LuaMods, LuaLimits}` (one VM per mod, budgeted). Lands with work branch `perf-lua-parallel`: parallel mod groups; with work branch `net-lua-ecsfree-host`: a host without the ECS. | VMs tick in ascending mod id; a parallel group reads a frozen view and its writes replay in mod id, then call, order before the tick commits. | 14 isolated `mlua` VMs, each running a seeded per-unit update; outputs collected in VM order. |
| Draw list (`draw-list`) | On base: `regia_render::batch::{sort_opaque, sort_transparent, batch_instanced}`. Lands with the render CPU hotspot lanes (work branch `perf-render-cpu-hotspots-r3`) and work branch `perf-parencode-gate`: parallel encoding behind an adaptive gate. | Opaque draws sort by material then mesh, transparent draws back to front, ties by submission index; workers sort chunks and a k-way merge rebuilds the one serial order. | Sort-key build, chunk sort and merge, and instanced-draw cutting over the shape's instances, meshes and materials. |
| Transforms (`transforms`) | On base: `regia_scene::propagate::{propagate_transforms, PropagationMode}`. Lands with work branch `sprint-perf-transform-propagation-par`: propagation split by root. | A parent is resolved before its children; each node gets the same multiply sequence; roots are split in a fixed order. | The shape's nodes under one root per unit, up to three levels deep, propagated by root chunk. |
| Audio voices (`audio`) | On base: `regia_audio::spatial::{ListenerFrame, EmitterFrame, spatialize}` and `regia_audio::voices::VoiceManager`. Lands with work branch `perf-propagate-audio-r2`: parallel scoring. | Scores are computed in parallel; the selection under the voice cap is a stable sort by score, ties by submission index. | Score every unit, shot and one-shot source in parallel, then pick 32 real voices. |
| GPU effects (`vfx`) | On base: `regia_vfx` (`VfxScene`, `SpawnJob`). Lands with work branch `vfx-blasts-into-v10` and `sprint-perf-vfx-blasts`: blast presets and crowd caps. | Each emitter owns a seeded random stream, so births, expiry and draws do not depend on which worker steps it. | Per-emitter particle pools: expire, integrate, spawn into free slots. |
| Snapshots (`snapshot`) | On base: `regia_net::{SnapshotSchema, SnapshotEncoder, WorldSnapshot, EntitySnapshot}`. Lands with work branch `perf-net-delta-jobs`: per-recipient delta jobs; with work branch `perf-parencode-gate` for the gate. | The world snapshot is built once per send; each recipient's job reads it plus its own acknowledged baseline; packets come back in recipient order. | 14 `SnapshotEncoder`s, one per recipient, each encoding a delta against its acknowledged baseline under the 6250 B budget. |

## Contract bench numbers

The table comes from `perf_contract --units 200,400 --workers 4` in a release build, with 60 timed ticks after 10
warm-up ticks. All times are in ms. The run was pinned to four hardware threads (two cores) of a 32-thread Ryzen 9
9950X3D, and builds on that host stayed off those threads. Each cell is the median of three runs. The host's load
average stayed between 57 and 79 during the runs, but the build load ran on the other cores. All three runs matched
their serial reference on every tick.

| service | units | items/tick | serial med | serial p95 | parallel med | parallel p95 | speedup | parity |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| scheduler | 200 | 200 | 0.005 | 0.006 | 0.009 | 0.010 | 0.59x | ok |
| spatial | 200 | 489 | 0.313 | 0.345 | 0.246 | 2.510 | 1.27x | ok |
| collision | 200 | 482 | 0.133 | 0.158 | 0.091 | 0.219 | 1.46x | ok |
| lua | 200 | 14 | 0.506 | 0.533 | 0.277 | 2.952 | 1.83x | ok |
| draw-list | 200 | 2903 | 0.069 | 0.075 | 0.132 | 0.335 | 0.53x | ok |
| transforms | 200 | 3218 | 0.039 | 0.043 | 0.043 | 0.170 | 0.92x | ok |
| audio | 200 | 351 | 0.008 | 0.009 | 0.012 | 0.021 | 0.66x | ok |
| vfx | 200 | 126 | 0.032 | 0.034 | 0.036 | 0.096 | 0.88x | ok |
| snapshot | 200 | 14 | 2.109 | 3.623 | 2.150 | 3.494 | 0.98x | ok |
| scheduler | 400 | 400 | 0.011 | 0.012 | 0.015 | 0.019 | 0.72x | ok |
| spatial | 400 | 996 | 0.750 | 0.802 | 0.834 | 0.900 | 0.90x | ok |
| collision | 400 | 1882 | 0.538 | 0.571 | 0.500 | 0.710 | 1.08x | ok |
| lua | 400 | 14 | 1.070 | 1.177 | 0.649 | 3.348 | 1.65x | ok |
| draw-list | 400 | 3677 | 0.090 | 0.099 | 0.163 | 0.329 | 0.55x | ok |
| transforms | 400 | 4165 | 0.054 | 0.059 | 0.056 | 0.166 | 0.97x | ok |
| audio | 400 | 562 | 0.013 | 0.016 | 0.019 | 0.021 | 0.71x | ok |
| vfx | 400 | 135 | 0.034 | 0.038 | 0.037 | 0.130 | 0.90x | ok |
| snapshot | 400 | 14 | 3.539 | 5.965 | 2.758 | 4.747 | 1.28x | ok |

How to read the table:

- **Light services.** At these counts the scheduler, audio, vfx, transforms and draw-list kernels each cost under
  0.1 ms serially. That is about what one hand-off to the task pool and the wait for it cost, so splitting one of
  them alone does not pay. They gain when a tick runs several such jobs side by side on the pool.
- **Draw-list.** Its parallel path also pays for a k-way merge of the sorted chunks, so it is slower than the serial
  sort here.
- **Lua.** The 14 VMs are the clearest win, at 1.65x to 1.83x on four threads. Their p95 is high because one
  slow VM holds up the tick.
- **Spatial.** The parallel path builds one grid per worker, which costs as much as the queries at 400 units.
- **Snapshot.** Encoding for 14 recipients costs the most of the nine services. Its speedup varied between runs, from
  0.98x to 1.28x.

The run used only four threads, so these speedups are a floor, not a target. Run `cargo xtask perf-contract` with the
default worker count on an idle machine to see where each service tops out.

## Numbers on record from the owner lanes

These come from the work reports of the lanes named above, measured on shared, busy hosts. Compare numbers within a
row, not across rows. "Desktop" is a 32-thread workstation with an RTX 5080; "server" is a 64-core workstation
with an RTX 5090.

The combined trial merge of the perf lanes (work branch `perf-army-trial-merge`, desktop, load 58 to 60, medians of
5 rounds) gives the closest per-service view of a whole match. Times are p50 / p95 in ms per frame:

| Service | 200 units | 400 units |
|---|---|---|
| whole tick, headless | 2.81 / 4.29 | 6.57 / 9.29 |
| whole frame, offscreen | 5.77 / 7.36 | 11.02 / 13.90 |
| scheduler overhead (frame minus systems, mean) | 0.15 | 0.24 |
| spatial and AI queries | 0.65 / 0.74 | 1.47 / 1.69 |
| physics and collision | 0.96 / 1.17 | 2.08 / 2.42 |
| script VMs | 0.57 / 0.87 | 1.17 / 1.65 |
| render CPU (`render_into`) | 2.18 / 2.66 | 3.56 / 4.37 |
| transforms | 0.15 / 0.24 | 0.34 / 0.51 |
| audio | 0.105 / 0.148 | 0.19 / 0.25 |
| GPU effects, CPU side | 0.13 / 0.19 | 0.23 / 0.31 |
| snapshots and network | 0.04 / 1.19 | 0.07 / 2.40 |

At 400 units the trial merge's schedules ran single-threaded (the scheduler refused them as ambiguous), so its
400-unit scheduler row is not a parallel figure.

Per-work item serial-against-parallel numbers:

| Service | Measurement | Result | Host |
|---|---|---|---|
| scheduler | deterministic parallel schedule, 20,000 synthetic units (not a match shape) | 4.90 ms serial; 1.10 ms at 8 workers; 0.84 ms at 16 workers (5.83x), same world hash | desktop, load about 18 |
| spatial | batched queries, p50 serial / pool | 200: 0.437 / 0.430 ms; 400: 0.944 / 0.802 ms | server, load 76 to 84 |
| collision | batched contact queries | 5.5x at 1,000 queries and 7.1x at 10,000 with 8 workers | desktop, load 43 to 55 |
| collision | physics step, bodies at the 200 and 400 shapes (Fast mode, p50, 1 worker / 4 workers) | 200: 1.010 / 1.014 ms; 400: 2.037 / 1.251 ms | 4 pinned cores, load 4 to 6 |
| script VMs | 14 VMs, p50 / p95, serial and 4 workers | 200: 0.85 / 1.63 serial, 0.85 / 2.60 parallel; 400: 1.37 / 4.17 serial, 1.41 / 3.30 parallel | desktop, load 57 to 72 |
| script VMs | ECS-free host, 8 player and 1 referee VMs, p50 / p95 | 3.642 / 5.099 ms serial; 1.792 / 4.376 ms at 8 workers | 6 pinned idle cores |
| draw list | `render_into` p50 at 400 units | 3.60 ms shared meshes, 9.49 ms unique meshes (no 200-unit figure) | desktop, load about 58 |
| draw list | parallel encoding gate on shadow passes | +0.008 ms, no wasted fan-out | desktop |
| transforms | propagation at 200 units x 3 parts | 0.112 ms with change ticks (800 units: 0.361 ms) | server, load about 180, swings of 40 % |
| audio | 200-unit voice scoring and admission | 106 to 124 µs median | desktop, quiet |
| vfx | CPU cost per frame of 100 / 300 live effects (not unit counts) | 38 to 41 µs / 98 to 106 µs | desktop |
| snapshot | range delta per send, 14 recipients, serial / 8 workers | 200: 0.166 / 0.167 ms; 400: 0.336 / 0.326 ms; same bytes at 1, 2, 4 and 8 workers | desktop, load about 36 |
| snapshot | send system p95 | 200: 1.848 ms; 400: 3.942 ms | desktop, load about 76 |

No work report records any of these lanes as merged yet; each number belongs to its lane's branch.
