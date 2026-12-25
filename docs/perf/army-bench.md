# Army bench: many-unit CPU baseline (ADR-16070)

Evidence only: no test asserts these numbers. The `army200_*` rows in `docs/perf/budgets.ron` record the same
measurements as `Unbudgeted`. How to run the bench is described in `book/agents/army-bench.md`. Commands (release build):

```text
cargo run --release -p army_bench -- --headless --units 200 --json out.json
cargo run --release -p army_bench -- --offscreen --units 200 --json out.json
cargo run --release -p army_bench -- --offscreen --units 200 --unique-meshes
cargo run --release -p army_bench -- --offscreen --units 200 --rebuild-meshes 200
```

The scene: a 2 km heightfield, 300 static boxes, and two teams of units in five chassis types. Three types use a convex
hull and two a compound shape. Every unit has a turret, a barrel and four wheels as child entities (hierarchy depth 3,
7 entities per unit). Every tick, every unit:

- steers toward a waypoint;
- looks for the nearest enemy within 300 m (`DetSpatial`);
- checks a 60 degree lock-on cone;
- casts a line-of-fire ray against the terrain and the props (`regia_physics`).

14 Lua mods (one VM each) give the orders. Shots start one-shot sounds, a blast and an expanding ground ring. A server
sends snapshots to 8 synthetic peers. Each run is 300 warm-up ticks and 1200 measured ticks at a fixed 60 Hz step. Drawn
modes are 1920x1080 at `DesktopHigh` and measure one `App::update`. The state hash is the same in every run with the
same unit count, in every mode and at every worker count tried. Since ADR-16150 routed the sample's math through
`det_math`, it is 200 units `12c8d59fdc12d381`, 400 units `848b0bcdce71b3ec` (headless, x86-64); the tables below
were taken before that, when it was 200 units `e62c207da324f2b2`, 400 units `f4f18290502da78c`. The tables under
"Results: base `f260d4e72d`" were taken before ADR-16087, when the hash was
`b423fa8c42d7a318` / `54f50a00e7203dee`. ADR-16087 moved the script order drain to `PreUpdate`, which changed the
simulation's order but not its cost.

Read the numbers with these limits in mind:

- Both hosts were shared with other builds during these runs (the load is given with each table), so values from
  different tables do not compare. Compare rows within one table.
- Spans add a small cost of their own.
- System times include the spans inside them, so do not add the two together.
- Engine sounds are one-shots, rings are billboard sprites, and the meshes are low-poly.
- By default every unit part shares its mesh and material, so every draw is instanced. That is the renderer's best case.

## The contract shape (ADR-16087)

`--contract army200|army400` runs a battle shaped like a partner game's benchmark contract:

- eight groups, each with four static defenders;
- one script VM whose per-tick query mix follows the contract (nearest object, nearest enemy, radius);
- terrain probes from the host;
- shots that fly and are swept every tick against craft (grid segment query) and the world (ray);
- craft that go down when hit and come back after a down time;
- 14 snapshot recipients at 20 Hz;
- static props that bring the collision bodies to the contract's count.

The run warms up through tick 1200 and measures ticks 1201-2400 as two 600-tick windows. A window is admitted when both
its peak and its mean of live craft are at least 95 % of the craft count. Bench 1 is `--headless`; bench 2 is
`--offscreen` (or windowed) at 1280x720 in `--style detailed` or `--style classic`.

```text
cargo run --release -p army_bench -- --headless --contract army200 --json out.json
cargo run --release -p army_bench -- --headless --contract army400 --json out.json
cargo run --release -p army_bench -- --offscreen --contract army200 --style classic --json out.json
cargo run --release -p army_bench -- --headless --contract army200 --check-order
```

The contract battle ends on the same state hash on every target: army200 `933b3132a7d2d1ff`, army400
`853d501caa20d7ba` at tick 2400, on x86-64 Linux and on Apple Silicon macOS (ADR-16150). The sample's scene,
simulation and script use the pinned deterministic math (`regia_detsim::math` for trig, the `regia_core::math::det`
quaternion helpers for headings and wheel spin), and its Lua goal picker uses only the host's seeded `math.random`.
Before ADR-16150 the hashes were `e3d091a60bd27c33` / `d90b149e0e3c77d8` on x86-64 and `3c7d0fba4ddf470e` /
`dd5e19b72d8539bb` on macOS. The results sections below that quote the old x86-64 values were measured before that
change. A Lua mod that calls `math.sin`, `math.cos`, `math.exp`, `math.log` or `^` gets the platform C library's
result, so a modded battle can still differ between macOS and Linux.

### Census: contract against bench (window 1 / window 2, min / mean / max or mean)

The bench's census is the same in every run (the simulation is deterministic), so one run gives it.

| Row | contract 200 | bench 200 | contract 400 | bench 400 |
|---|---|---|---|---|
| live craft, window 1 | 189 / 193.5 / 199 | 190 / 195.7 / 200 | 290 / 369.0 / 386 | 387 / 393.2 / 399 |
| live craft, window 2 | 189 / 194.8 / 198 | 188 / 194.9 / 199 | 384 / 391.1 / 398 | 385 / 390.4 / 395 |
| shots in flight, window 1 | 20 / 101.2 / 172 | 76 / 99.7 / 123 | 29 / 454.6 / 1511 | 140 / 175.6 / 203 |
| shots in flight, window 2 | 48 / 81.4 / 123 | 74 / 99.0 / 126 | 48 / 107.7 / 200 | 118 / 141.7 / 183 |
| collision bodies (mean) | 311.3 / 347.0 | 347 / 347 | 523.2 / 594.0 | 594 / 594 |
| script queries per tick | 84.7 | 84.7 | 116.3 | 116.3 |
| terrain probes per tick | 38.7 | 39 | 69.2 | 69 |
| contact pairs (mean) | 8.9 / 3.1 | 238.0 / 246.5 | 66.9 / 11.1 | 469.7 / 508.0 |
| collision candidate pairs (mean) | 234.7 / 106.8 | not comparable | 745.4 / 406.5 | not comparable |

How to read the table:

- Live craft and bodies match within a few units. The contract's 400 run still ramps up in window 1; the bench starts
  full.
- Shots in flight match in the mean at 200 units. They do not reproduce the contract's spikes: its 400 run peaks at
  1511 in window 1.
- Script queries split as in the contract: 35.7 / 45.5 / 3.5 per tick at 200 and 65.7 / 47.0 / 3.5 at 400 (nearest
  object / nearest enemy / radius).
- Terrain probes are whole numbers per tick.
- The bench's craft are ground vehicles, so every craft has a ground contact pair. Contact pairs therefore do not
  compare with the contract's.
- The contract's collision candidate pairs and narrow tests are counts from its collision phase. The bench's grid query
  candidates (about 31-33 thousand per tick at 200, 75-94 thousand at 400) are a different measure.

### Inputs the contract does not measure (NM), with the bench's defaults

| Input | Default |
|---|---|
| query radius of the script's radius query | 60 m |
| shot speed, life, radius | 90 m/s, 250 ticks, 0.3 m |
| craft hit radius, damage per hit, hit points | 2 m, 10, 100 |
| down time before a craft comes back | 60 ticks |
| target range and lock-on cone | 300 m, 60 degrees |
| formation orders and group goals | the contract script (`samples/army_bench/src/scripts.rs`) |
| defender placement | four per group, 12 m apart, 40 m in front of the group's base (260 m from the center) |
| terrain probe placement | height-field samples at the craft positions in turn, from the host |
| static props | sized so that bodies match the contract (347 at 200, 594 at 400) |
| snapshot cadence | every 3 ticks (20 Hz) to 14 recipients |
| classic style | unlit, no shadows |

At other craft counts each per-tick rate (script queries, terrain probes, bodies) follows the line through the 200 and
400 points, and scales in proportion below 200.

### Order checks

`--check-order` reruns the battle at serial (twice) and at 1, 2, 4 and 8 workers in child processes and compares a
digest per tick for each service. In headless runs the draw list reports NOT RUN.

Full-length runs on the build server (release build, 2400 ticks per run; every run's spatial and transform reference checks had
zero mismatches):

| Service | Rule | army200 | army400 |
|---|---|---|---|
| scheduler | ordered commits | PASS | PASS |
| spatial | nearest ties keep source order; candidates keep submitted order | PASS | PASS |
| collision | response writes in serial order; identical contacts | PASS | PASS |
| lua | host VM then ascending participants; callback and command order; shared random draws | PASS | PASS |
| draw list | pass order; zero steady-state unchanged-mesh uploads | NOT RUN (headless) | NOT RUN (headless) |
| transforms | parent before child; identical bits | PASS | PASS |
| audio | same voices, ties and onsets | PASS | PASS |
| effects | same births, expiry and random sequence | PASS | PASS |
| snapshot | byte-identical states and deltas | PASS | PASS |

The draw list's rule is checked in drawn runs through `renderer_cache.steady_mesh_uploads`, which was 0 in every
offscreen run below. Before ADR-16087 the check found the scheduler and lua rows failing at tick 1: the bench read the
script's orders inside `FixedUpdate`, where the script plugin's tick has no public set to order against, and the two
executors placed the read on different sides of it.

The tick times printed by the check's child runs (p50, host load 25-45):

| Battle | serial | serial again | 1 worker | 2 workers | 4 workers | 8 workers |
|---|---|---|---|---|---|---|
| army200 | 8.4 ms | 8.9 ms | 10.1 ms | 9.7 ms | 9.7 ms | 10.2 ms |
| army400 | 20.6 ms | 19.7 ms | 23.5 ms | 21.6 ms | 22.5 ms | 22.1 ms |

On these battles the multi-threaded executor costs more than it gains. The single script VM, which one thread runs,
takes a large share of the tick. Where the extra cost goes is in the next section.

### Executors compared (ADR-16098)

the test machine, release builds, headless, 2 interleaved rounds per cell at load 28-62 (other changes' builds). "Overhead" is the
tick's mean minus the summed mean time of its 107 systems: the time the tick spends outside any system (executor
bookkeeping, hand-offs between threads, waiting). It is far steadier than the tick times, which the host load moves by
up to a factor of two between runs of one binary. The deterministic-parallel rows come from a second build (this tree
merged with the opt-in executor of ADR-16078) run after the others at a busier load: compare their overhead with the
other rows, not their tick times. Medians (tick p50 / overhead, ms):

| Battle | executor | serial | 1 worker | 2 workers | 4 workers | 8 workers |
|---|---|---|---|---|---|---|
| army200 | single-threaded (default) | 7.1 / 0.24 | | | | |
| army200 | multi-threaded | | 8.0 / 1.50 | 9.6 / 1.57 | 8.4 / 2.21 | 9.1 / 1.32 |
| army200 | deterministic parallel | 7.7 / 0.29 | 8.5 / 0.46 | 17.8 / 1.33 | 7.9 / 0.36 | 12.0 / 0.75 |
| army400 | single-threaded (default) | 17.4 / 0.33 | | | | |
| army400 | multi-threaded | | 18.6 / 2.07 | 18.2 / 1.97 | 19.1 / 1.93 | 18.5 / 2.35 |
| army400 | deterministic parallel | 20.8 / 0.50 | 18.7 / 0.68 | 19.7 / 0.66 | 18.0 / 0.52 | 16.8 / 0.40 |

Every run of every executor ended on the contract hash (`e3d091a60bd27c33`, `d90b149e0e3c77d8`, before ADR-16150) with
every window admitted. The five contract runs above (single-threaded) had an overhead of 0.13-0.36 ms.

What the numbers and the schedule census show:

- **The multi-threaded executor adds 1.3-2.4 ms a tick outside the systems, and the systems get no faster.** The summed
  system time stays within the host's noise at every worker count (army400: 17.9 ms serial, 17.5-18.8 ms with 1-8
  workers). With one worker, where nothing can run in parallel, the overhead is already 1.5-2.1 ms: it is the cost of
  handing each system to a pool task and waking the executor when it ends, the cost ADR-10791 measured on the Steam Deck
  and on phones. The schedules run about 130 systems a tick, so the hand-off costs on the order of 10 microseconds per
  system on this loaded host.
- **The battle's work is one serial chain.** `lua_mods_tick` (half the tick at 400 craft) is an exclusive system, as
  are the net plugin's `apply_system`, `predict_system` and `send_system`; `FixedUpdate` has 48 systems, 15 of them
  exclusive (the four above among them). Each exclusive system waits for every other system to finish, so the fixed
  step runs as a row of short stretches, and what can overlap inside them is small next to the script VM.
- **The deterministic-parallel executor refuses every schedule of this battle and runs it single-threaded.** It rejects
  a schedule with any conflicting pair of systems that has no order between them, and this battle has many: 116 in
  `FixedUpdate`, 70 in `Update`, 57 in `PostUpdate`, 33 in `PreUpdate`, 3 in `Last` (and 32 in `Startup`). Most pairs in
  `FixedUpdate` put an exclusive system (`lua_mods_tick`, the net systems) next to the physics sync and step systems or
  the bench's own steps with no order between them. Refused, it costs about what the single-threaded executor costs
  (0.3-0.7 ms), and its tick times follow the host load, not the worker count.
- **Nothing in the executor setting is at fault.** The default is already single-threaded (ADR-10791), and the
  multi-threaded executor is `bevy_ecs`'s. The structural causes (the one script VM, the exclusive net systems, the
  unordered pairs between plugins) belong to the crates that own those systems; pinning the orders changes the serial
  order of the systems and with it the recorded state hashes, so it is a change of its own (ADR-16098 lists it).

For this battle, run the single-threaded executor. A many-unit game gains from more threads only once the script work
is split across VMs (the default bench shape runs 14) and the plugins' pairs are ordered so the deterministic executor
admits the fixed step.

## Results: contract calibration (ADR-16087)

the build server (Threadripper 3990X, 64 cores), release build at `samples/army_bench` with ADR-16087, CPUs 0-63, RTX 5090
card 0 under the build machines card lock. The host was much quieter than for the base tables: load 24-43 for the headless runs
and 29-56 for the drawn runs, against 137-227 before.

### Bench 1: headless tick, median of 5 runs (p50 / p95 ms)

| Row | army200 | army400 |
|---|---|---|
| whole tick | 7.6 / 9.9 | 16.6 / 21.9 |
| window 1 (ticks 1201-1800): tick mean, p95 | 7.4, 9.3 | 17.8, 21.9 |
| window 2 (ticks 1801-2400): tick mean, p95 | 8.1, 10.0 | 16.9, 22.2 |
| per-run means | 6.6, 7.6, 7.8, 8.1, 8.4 | 16.7, 17.2, 17.3, 17.8, 18.9 |
| guard: median of three per-run means < 16.7 ms | holds (7.8) | fails (17.3) |
| Lua (`lua_mods_tick`, one VM) | 3.5 / 4.0 | 8.7 / 10.0 |
| physics (`step_physics`) | 1.4 / 1.6 | 2.8 / 3.3 |
| AI (`target`) | 0.95 / 1.0 | 2.1 / 2.6 |
| `propagate_transforms` | 0.61 / 0.81 | 1.3 / 1.6 |
| net send (`send_system`, every third tick) | 0.03 / 1.8 | 0.04 / 3.8 |
| state hash at tick 2400 (before ADR-16150) | `e3d091a60bd27c33` | `d90b149e0e3c77d8` |

Every window of every run is admitted. At 400 craft the one script VM takes half the tick: the contract's script query
mix runs in a single VM, and nothing else in the tick comes close. The default shape (14 VMs, `--units`) on the same
host and in the same session: 200 units 6.5 / 8.2 ms, 400 units 12.5 / 15.2 ms (median of 3).

### Bench 2: offscreen frame at 1280x720, `DesktopHigh` (p50 / p95 ms)

| Row | army200 detailed | army200 classic | army400 detailed | army400 classic |
|---|---|---|---|---|
| runs | 5 | 5 | 3 | 3 |
| whole frame | 15.3 / 18.5 | 14.0 / 16.9 | 30.3 / 35.9 | 26.3 / 32.4 |
| GPU (hitch report, p50) | 2.2 | 1.25 | 5.1 | 2.0 |
| render CPU (`draw_offscreen`) | 5.9 / 7.1 | 4.1 / 4.8 | 11.0 / 12.5 | 6.0 / 7.1 |
| Lua | 3.9 / 4.4 | 3.9 / 4.5 | 9.1 / 10.2 | 9.5 / 10.6 |
| physics | 1.6 / 1.8 | 1.7 / 2.0 | 3.0 / 3.4 | 3.2 / 3.9 |
| draws (drawn, culled) | 1,706, 96 | 1,706, 96 | 2,904, 345 | 2,904, 345 |

The contract's bench 2 bar (frame p95 under 16.7 ms) is not met at 200 craft in either style on this host. Classic
style is just over it.

### Bench 2 windows: army200 offscreen, median of 3 runs (whole-frame ms)

A later set, after offscreen runs began recording windows, on the same card at a busier host (load 46-64). Read it
against itself, not against the table above.

| Row | detailed | classic |
|---|---|---|
| whole frame p50 / p95 | 19.3 / 25.6 | 14.9 / 19.1 |
| window 1 (ticks 1201-1800): frame mean, p95 | 19.0, 23.8 | 15.1, 18.9 |
| window 2 (ticks 1801-2400): frame mean, p95 | 20.7, 26.7 | 15.4, 19.5 |
| per-run means | 18.0, 19.8, 24.6 | 14.8, 17.7, 15.3 |
| admitted | every window | every window |

The drawn windows' census (live craft, shots in flight, contacts, queries, probes) and state hashes match the headless
windows tick for tick: drawing does not change the battle.

### Windowed under Xvfb (not a display number)

The windowed mode ran once on the build server card 0 under `xvfb-run` at 1280x720, detailed style: frame p50 / p95 72.3 /
99.5 ms, GPU 4.1 ms, of which `present` took 47.5 ms p50. Xvfb has no display hardware; presenting copies each frame
into the X server on the CPU, so this run shows only that the windowed path runs to the end with the contract battle
(same state hash, `e3d091a60bd27c33`, before ADR-16150). A windowed number on a real display (the test machine 5080) is
owed.

This run also showed that the windowed mode on a host with no audio device fell back to the audio plugin's offline
backend, which nobody mixed: voices never ended, and from the 64th on every sound was rejected with a warning (3,896
warnings in the run). The windowed mode now mixes the offline backend once per frame, outside the measured frame time,
as the headless and offscreen modes do, and records the contract windows. The rerun at load 38-49: frame p50 / p95
54.0 / 59.5 ms (`present` 35.3 ms p50), both windows admitted, the same census and hashes as the headless windows, and
no rejected sounds. An offscreen run of the same build kept its hash and timings (15.6 / 18.5 ms).

### Contract runs on the test machine (ADR-16098)

the test machine (Ryzen 9 9950X3D, 16 cores), release build of this tree, headless, 5 interleaved runs per battle (army200 and
army400 alternate). The host was not quiet: other builds held the load at 28-50 for the whole set, so read this table
against itself.

| Row | army200 | army400 |
|---|---|---|
| whole tick p50 / p95 (median of 5) | 6.9 / 12.5 | 15.6 / 22.7 |
| window 1 (ticks 1201-1800): tick mean, p95 | 8.5, 13.3 | 17.1, 23.5 |
| window 2 (ticks 1801-2400): tick mean, p95 | 7.2, 10.2 | 16.1, 21.1 |
| per-run means | 6.7, 7.5, 7.9, 8.0, 10.0 | 15.4, 15.6, 16.3, 18.4, 18.6 |
| guard: median of per-run means < 16.7 ms | holds (7.9) | holds (16.3) |
| Lua (`lua_mods_tick`, one VM) | 2.3 / 3.9 | 6.0 / 7.7 |
| physics (`step_physics`) | 1.4 / 2.8 | 3.2 / 4.7 |
| AI (`target`) | 0.85 / 1.2 | 2.0 / 2.4 |
| `propagate_transforms` | 0.69 / 1.5 | 1.8 / 2.7 |
| state hash at tick 2400 (before ADR-16150) | `e3d091a60bd27c33` | `d90b149e0e3c77d8` |
| admitted | every window | every window |

The army400 guard holds by 0.4 ms at this load, and one run's window 2 p95 reached 37 ms, so the margin is within the
host's noise. `cargo check -p army_bench --target x86_64-pc-windows-gnu` passes with no warnings.

The windowed run on a real display could not be taken: the test machine has no display attached (every DRM connector reads
disconnected and no compositor runs, only Xvfb), and an Xvfb run measures the X server's CPU copy, not presenting (see
above). The windowed number stays owed on a host with a monitor attached.

### Host load against the card

The default 200-unit offscreen run from the base tables (1920x1080, 14 VMs, 8 peers) was rerun on the same the build server card
0, median of 5, at load 44-50: **13.2 / 18.9 ms**, GPU 1.6 ms. The same run gave 38.5 / 49.0 ms at load 137-227, and
14.7 / 19.2 ms on the quiet the test machine 5080. The card's time hardly changes (1.5-1.6 ms), so the factor of almost three
comes from the host's CPU load, not from the card.

## Results: batched script queries (ADR-16097)

`--script batch` (the default) asks the contract's query mix through `regia.query_batch`: one index build and one batch
per query kind each tick. `--script per-unit` runs the earlier script, with one question per unit in Lua. Both scripts
give the same orders, so the state hash is unchanged: army200 `e3d091a60bd27c33`, army400 `d90b149e0e3c77d8` (before
ADR-16150) in every run below.

```text
cargo run --release -p army_bench -- --headless --contract army400 --script batch --json out.json
cargo run --release -p army_bench -- --headless --contract army400 --script per-unit --json out.json
```

the test machine (Ryzen 9 9950X3D, 16 cores), release build, load 30-41, the two scripts interleaved, median of 5 runs
(p50 / p95 ms):

| Row | army200 batch | army200 per-unit | army400 batch | army400 per-unit |
|---|---|---|---|---|
| Lua (`lua_mods_tick`, one VM) | 1.19 / 1.65 | 2.26 / 3.31 | 1.66 / 3.07 | 6.02 / 7.50 |
| whole tick | 6.67 / 9.84 | 7.30 / 11.29 | 11.81 / 19.26 | 16.38 / 22.82 |

The batch runs are noisy on a shared host: army400's per-run Lua p95 went from 2.6 to 4.2 ms. Five more batch runs of
the same binary, at load 22-36, gave army400 1.39 / 2.05 and army200 0.76 / 1.65. Over all ten runs the army400 median
is 1.60 / 2.71 ms. the build server's per-unit figure (8.7 / 10.0, above) is from a different host and does not compare.

A variant that ran batches below 64 queries per worker on the calling thread was measured against these, interleaved:
army400 Lua p95 1.68-2.85 against 0.98-2.97, worse in four of five pairs. It was not kept: the contract's batches of
about 40 queries still gain from the pool.


- Rows within one table compare. They were taken on one host, in one session, under the same load.
- The base tables' the build server numbers (load 137-227) and this section's the build server numbers (load 24-56) do not compare:
  the same binary runs about three times faster on the quieter host.
- The partner's v0.9.1 profile (p50 39 ms at 200 units) was taken on the build server under heavy load. It compares with the
  base the build server table, not with this section and not with the test machine.
- The test machine 5080 numbers (base tables) and this section's the build server numbers were taken at different loads on different
  CPUs. Read them as two hosts, not as a regression or an improvement.
- The guard (median of three per-run means) and the 16.7 ms bars hold only for a stated host and load. The nightly
  record below runs on one host so that its rows compare with each other.

## Nightly record

`scripts/bench/army-nightly.sh` runs bench 1 at army200 three times. It appends one JSON line to
`target/army-nightly/record.jsonl` (or the path given as its argument) with:

- the median of the per-run means and the median p95;
- the median p95 and mean of each window;
- whether the guard holds;
- the commit, the date and `"gating": false`.

It never fails on numbers. `docs/ci/nightly-jobs.toml` lists it as job `army200-nightly` (status planned). It becomes a
gate only after the nightly host and its load are fixed and a separate decision sets the bar.

## Results: base `f260d4e72d`

### Headless tick, the test machine (Ryzen 9 9950X3D, 16 cores), load 25-66, median of 7 interleaved runs (p50 / p95 ms)

| Row | 200 units | 400 units |
|---|---|---|
| whole tick | 4.5 / 6.4 | 11.1 / 18.5 |
| Lua (`lua_mods_tick`, 14 VMs) | 1.2 / 2.2 | 2.9 / 5.1 |
| physics (`regia_physics` systems) | 1.1 / 1.6 | 2.7 / 4.4 |
| net send, 8 peers (`send_system`) | 0.73 / 1.0 | 1.8 / 3.2 |
| AI: nearest + cone + line of fire (`target`) | 0.57 / 0.73 | 1.5 / 1.9 |
| `propagate_transforms` | 0.40 / 0.67 | 1.2 / 2.3 |
| audio (`regia_audio` systems) | 0.09 / 0.18 | 0.25 / 0.44 |
| effects (`regia_vfx` systems) | 0.07 / 0.12 | 0.16 / 0.26 |

With `--interest` the state hash does not change and net bytes fall by two thirds (200 units: 70.8 MB to 23.5 MB over
the run). At this peer count the tick time did not improve beyond the noise of this host.

### Offscreen frame, the test machine RTX 5080, load 23-55, median of 5 interleaved runs (p50 / p95 ms)

| Row | 200 | 400 | 200 `--unique-meshes` | 200 `--rebuild-meshes 200` |
|---|---|---|---|---|
| whole frame | 14.7 / 19.2 | 31.5 / 51.0 | 29.7 / 48.3 | 25.4 / 50.4 |
| GPU (hitch report) | 2.4 | 6.0 | 5.9 | 5.8 |
| render CPU (`draw_offscreen`) | 5.4 / 7.8 | 12.0 / 20.1 | 17.7 / 29.2 | 13.8 / 26.0 |
| `finish_segment` | 1.6 / 2.8 | 2.1 / 3.7 | 11.3 / 23.0 | 2.0 / 5.3 |
| `submit` | 0.85 / 1.5 | 1.1 / 3.4 | 4.2 / 8.9 | 1.2 / 4.5 |
| `draw_list` | 0.42 / 0.63 | 0.91 / 1.3 | 2.0 / 3.5 | 2.2 / 5.4 |
| `mesh_upload` | none | none | none | 1.5 / 4.6 |
| `shadow_plan` | 1.2 / 1.7 | 2.7 / 4.8 | 1.3 / 2.3 | 2.1 / 5.2 |
| Lua | 2.0 / 3.9 | 4.8 / 8.2 | 2.5 / 5.6 | 2.6 / 6.7 |
| physics | 1.8 / 2.2 | 3.7 / 6.8 | 2.0 / 4.1 | 1.9 / 5.2 |
| `propagate_transforms` | 1.1 / 1.4 | 2.3 / 3.2 | 1.3 / 1.8 | 1.2 / 4.1 |

Draws in the last frame: 1,699 at 200 units and 3,071 at 400, with 65 and 93 culled. The draw count is the same with
`--unique-meshes`, but every draw then has its own mesh and material: no two draws can share an instance batch.

### the build server (Threadripper 3990X, 64 cores), RTX 5090 (card 0, locked), load 137-227, median of 3 runs (p50 / p95 ms)

| Row | headless 200 | headless 400 | offscreen 200 | offscreen 400 |
|---|---|---|---|---|
| whole tick or frame | 17.2 / 21.7 | 34.9 / 41.9 | **38.5 / 49.0** | 64.8 / 90.8 |
| GPU (hitch report) | - | - | 1.5 | 2.2 |
| render CPU (`draw_offscreen`) | - | - | 17.4 / 23.9 | 26.8 / 40.8 |
| `finish_segment` | - | - | 4.6 / 8.1 | 5.8 / 9.3 |
| `shadow_plan` | - | - | 3.3 / 4.4 | 6.4 / 9.6 |
| `submit` | - | - | 2.6 / 4.9 | 2.6 / 4.6 |
| `draw_list` | - | - | 1.7 / 2.3 | 2.9 / 4.4 |
| `instance_lists` | - | - | 1.7 / 2.6 | 3.3 / 5.8 |
| Lua | 4.2 / 6.7 | 8.7 / 12.1 | 4.5 / 7.4 | 8.3 / 12.6 |
| physics (`step_physics`) | 3.6 / 4.6 | 7.5 / 9.4 | 3.9 / 5.1 | 7.1 / 9.8 |
| net send | 3.0 / 3.8 | 6.2 / 7.6 | 3.3 / 4.2 | 6.0 / 8.5 |
| `propagate_transforms` | 1.9 / 2.3 | 4.1 / 4.8 | 2.3 / 2.8 | 4.1 / 5.3 |
| AI (`target`) | 1.5 / 1.8 | 3.4 / 4.0 | 1.6 / 1.8 | 3.2 / 4.0 |
| audio | 0.53 / 0.76 | 1.0 / 1.4 | 0.69 / 1.0 | 0.97 / 1.6 |
| effects | 0.29 / 0.45 | 0.50 / 0.70 | 0.50 / 0.75 | 0.70 / 1.1 |

## Compared with the partner game's profile

The partner's profile was taken on the build server with one RTX 5090 on v0.9.1: p50 39 ms and p95 48.5 ms at 200 units, p95
73 ms at 400, GPU 1.4 ms. The bench on the same host gives the same whole frame at 200 units. The split is different:

| Row at 200 units, the build server | partner | bench | Reading |
|---|---|---|---|
| render CPU | 22 | 17.4 | Close. The partner's `draw_list` (8.5) and `mesh_upload` (3.4) fit unshared meshes and per-frame uploads (see `--unique-meshes` and `--rebuild-meshes` above). |
| physics | 7.5 | 3.9 | `step_physics` is counted twice in the span table (`#[instrument]` and an inner span of the same name), so the partner's 7.5 is about 3.75. The two agree. |
| `propagate_transforms` | 2.0 | 2.3 | Agree. |
| Lua | 8.8 | 4.5 | The partner's scripts do about twice the work of the bench's. |
| AI | 7.0 | 1.6 | The partner game queries more often or more expensively than three queries per unit per tick. |
| audio | 2.8 | 0.7 | More sounds or longer voices in the game. |
| effects | ~3 | 0.5 | More or heavier effects in the game. |
| net send | not listed | 3.3 | The bench sends to 8 peers every tick. |

The same workload is 2.6 times faster on the test machine (14.7 ms p50 frame) as on the build server under load. A large part of the
partner's total therefore comes from the host: 64 Zen 2 cores shared with 140-230 runnable threads.
