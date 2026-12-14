# Tick profile

`regia_detsim::profile::TickProfiler` records one nanosecond sample per system per tick, plus the
whole tick, into a fixed ring. It is a separate struct. It does not read or write simulation
state, so turning it on cannot move a desync hash. The names are the same
`regia_detsim::hash::Systems` list the hash uses: one list names both.

```rust
use regia_detsim::hash::Systems;
use regia_detsim::profile::{HostClock, ProfileSettings, TickProfiler};

const SYSTEMS: Systems<2> = Systems::new(["move", "ai"]);

fn profile_one_tick(tick: u64) -> regia_detsim::profile::ProfileReport {
    let mut profiler = TickProfiler::new(SYSTEMS, HostClock::probe(), ProfileSettings::default())
        .expect("ring");
    profiler.begin_tick();
    profiler.begin("move").expect("move");
    // step the move system, then:
    profiler.end("move").expect("move");
    profiler.begin("ai").expect("ai");
    // step the ai system, then:
    profiler.end("ai").expect("ai");
    profiler.end_tick(tick);
    profiler.report()
}
```

`TickProfiler::enter` returns a guard that ends the system when dropped. `begin` and `end` stay
on the thread that opened the tick. A second `begin` of a system that is already open is ignored.
An unknown name returns `unknown_system`.

The whole-tick time is the clock from `begin_tick` to `end_tick`, not the sum of the systems, so
a system that nests others is not added twice into the tick total. Each system's own time is
inclusive: it includes work it calls.

## Clock

`HostClock::probe` reads per-thread CPU time when the operating system has it:

| OS | Call |
|---|---|
| Linux, Android | `clock_gettime(CLOCK_THREAD_CPUTIME_ID)` |
| macOS | `clock_gettime` with the thread CPU clock |
| Windows | `GetThreadTimes` (user plus kernel, 100 ns units), but see below |

The probe also reads the thread clock's step (its resolution): `clock_getres` on Linux, Android
and macOS, and on Windows the clock interrupt interval (`GetSystemTimeAdjustment`), which is the
unit `GetThreadTimes` charges in: about 15.6 ms by default. A clock whose step is above
`MAX_THREAD_CLOCK_STEP_NS` (250 µs) would read a short system as 0 or one whole step, so the
profiler uses monotonic wall time instead (ADR-10139). In practice Windows reports `"wall"`.
`HostClock::thread_step_ns` returns the step the probe read; `select_clock` and
`HostClock::from_probe` make the same choice from given numbers.

If the thread clock call fails, the profiler uses a monotonic elapsed clock and says so. Reports use
`clock: "thread_cpu"` or `clock: "wall"`. Tests inject samples with `ManualClock` so a quantile
does not depend on a real timer. The clock is not read from a lockstep step function.

Thread CPU time is the time this thread actually ran. A wall clock also counts time the operating
system gave to other threads, so a busy machine stretches every system by the same wait and hides
which system was over budget.

## Ring, quantiles, budgets

The ring defaults to 3600 ticks (60 s at 60 Hz) and can be set from 1 to 1 048 576. `begin`,
`end` and `end_tick` allocate nothing after `TickProfiler::new`. `report` allocates a fresh
answer. A host that publishes every tick calls `report_into(&mut report, &mut scratch)` instead:
it writes the same answer into the rows, names and over-budget entries `report` already holds and
sorts in `scratch`, so after the first report it allocates nothing unless more ticks are over
budget than in any earlier call (ADR-10139). `publish_into(&mut Option<ProfileReport>)` does the
same for a stored report; a sim run by `ThreadedSimHost` overrides
`FixedStepSim::tick_profile_into` with it, and the host hands its stored report back every step.

Quantiles are nearest rank on the samples the ring still holds: the 1-based rank is
`ceil(percent * n / 100)`, the value is the sample at that rank (NIST/SEMATECH e-Handbook of
Statistical Methods § 7.2.6.2). Integer arithmetic is `(n * percent).div_ceil(100)`. For two
samples, p50 is the lower one and p99 is the higher one. An empty ring reports 0.

The default budget is 4.0 ms (4 000 000 ns) for the whole tick and for each system. A sample is
over budget only when it is strictly greater. `over_budget` lists every retained tick that
exceeded the tick budget or any system budget, oldest first, with every system's nanoseconds.
The ring drops a tick, including an over-budget one, once a newer tick overwrites it.

A tracing span `detsim_system` (field `system`) is entered while an INFO subscriber is installed.
With no subscriber the tick path does not touch that slot, and the profiler stays `Send`.

## Agent method

A sim host stores `FixedStepSim::tick_profile` after each step. An ECS game that does not run
the host inserts `regia_framework::sim_host::DetTickProfile`. The host's report wins when both
exist.

| Method | Tool | Permission | Mutating | Params | Errors |
|---|---|---|---|---|---|
| `sim.tick_profile` | `sim_tick_profile` | read | no | `count` integer, optional | `no_tick_profile`, `bad_count` |

```json
sim.tick_profile { "count": 10 }
→ { "clock": "thread_cpu", "samples": 3600, "tick_budget_ns": 4000000,
    "system_budget_ns": 4000000,
    "systems": [{ "system": "move", "budget_ns": 4000000, "p50_ns": 800000,
                  "p90_ns": 1200000, "p99_ns": 2100000, "max_ns": 3000000 }],
    "tick": { "p50_ns": 2500000, "p90_ns": 3200000, "p99_ns": 3900000, "max_ns": 5100000 },
    "over_budget": [{ "tick": 1200, "total_ns": 5100000,
                      "systems": [{ "system": "move", "ns": 3000000 }] }] }
```

`samples` is how many ticks the ring still holds. `count` keeps the newest over-budget ticks
(1 to 3600). Omit `count`, or pass null, to return every over-budget tick the ring still holds.
Fewer than `count` returns all of them. A non-integer `count` is rejected by the shared parameter
gate as `F0002` (`wrong_type`) before this method runs.

| Code | When |
|---|---|
| `no_tick_profile` | No host report and no `DetTickProfile` resource. |
| `bad_count` | `count` is present and is not an integer from 1 to 3600. |
| `F0002` | `count` is not an integer (shared type gate). |

Read p99 against the budget, and also read `over_budget`: a single slow tick can sit past p99
and still be the one that missed the frame.

## Editor view

The editor's Profiler window has a **Lockstep** tab (ADR-8562). It shows the same report as
`sim.tick_profile`: one row per system in the profiler's list order (idle systems too), each with a
p99 bar against the whole-tick budget line, p50, p99 and max in milliseconds, and the row in red when
its p99 is over its budget; then the whole-tick row; then the over-budget ticks the ring holds,
newest first, each with its slowest system. It reads the edit world's sim host or `DetTickProfile`,
else play's (copied by the editor loop only while the tab is shown). Below the rows, a toggle per
part of the deterministic-index debug draw (Grid, Occupancy, Candidates, Contacts, Queries) sets the
same switch as `sim.det_debug_draw`; the agent parity rows `profiler.lockstep_*` name that method.
Selecting the tab is view-only; the data is `sim.tick_profile`.

The model is `regia_editor::profiler_model::lockstep_view` (pure, tested headless:
`cargo test -p regia_editor --lib lockstep_profile_view_shows_every_system_row`).

## AI counters (KI-GP-011)

The lockstep AI, crowd and path code keeps work counters beside its state: `PerceptionIndex::stats`,
`TeamRosters::stats`, `TargetSelector::report`, `AiCore::cadence_report`, a contact pass's
`ContactStats`, `FlowCache::stats` and the `PathRequests` counters. None of them is simulation
state. A game publishes them for agents by copying them into the
`regia_framework::sim_host::DetAiCounters` resource after each tick (ADR-10140):

```rust
use regia_framework::sim_host::{DetAiCounters, PathQueueCounters};

fn publish(counters: &mut DetAiCounters, tick: u64, index: &regia_detsim::ai::PerceptionIndex,
           queue: &regia_nav::det::requests::PathRequests) {
    counters.tick = tick;
    counters.perception = Some(index.stats());
    counters.path_queue = Some(PathQueueCounters::from_queue(queue));
}
```

The struct is `#[non_exhaustive]`: start from `DetAiCounters::default()` and assign the fields you
have. A field left `None` (or an empty `cadence`) is answered as `null` (or `[]`), never as a row of
zeros. A sim that runs on `ThreadedSimHost` copies the counters into the resource from its publish
path on the main thread; the host does not forward them by itself.

`sim.ai_counters {}` answers:

```json
{
  "tick": 42,
  "perception": { "refreshes": 3, "linear_fallbacks": 0, "queries": 120, "candidates": 360,
                  "los_calls": 90, "scan_pairs": 4000 },
  "rosters": { "builds": 3, "rows_read": 300, "members": 100, "teams": 2 },
  "targets": { "tick": 42, "units": 100, "picks": 25, "scores_evaluated": 200,
               "candidates_seen": 210, "forced_repicks": 1, "kept_targets": 74 },
  "cadence": [{ "channel": 0, "tick": 42, "due": 30, "ran": 25, "carried": 5, "max_wait": 2 }],
  "contacts": { "pairs": 12, "pushes": 9, "capped_pushes": 1, "rams": 0 },
  "flow_cache": { "hits": 5, "misses": 2, "evictions": 0, "invalidated": 1 },
  "path_queue": { "pending": 1, "ready": 0, "last_tick": { "requests": 0, "served": 0, "...": 0 },
                  "totals": { "requests": 1, "served": 0, "...": 0 } }
}
```

`path_queue.last_tick` and `totals` carry `requests`, `served`, `carried`, `cancelled`,
`cache_hits`, `expansions`, `coarse_expansions`, `work` and `graph_repairs`. When the resource is
present, `sim.tick_profile` also returns the same object under `ai_counters`, so one call reads the
timings and the work counts of the same ticks (`candidates / scan_pairs` is the work the perception
index saved; `cadence[].carried` is the units a channel's cap pushed to a later tick).

| Code | When |
|---|---|
| `no_ai_counters` | The app has no `DetAiCounters` resource (`NOT_FOUND`). |

Read-only and pure: the call never changes the counters or the simulation.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
sim.ai_counters
```
