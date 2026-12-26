# Schedule executor

Every schedule of a Regia app (`First`, `PreUpdate`, `FixedUpdate`, `Update`, `PostUpdate`, `Last`,
`Extract`, `Render`, ...) runs on one of three executors (ADR-4933, ADR-16078):

- `multi_threaded`: each system runs as a task on the compute pool, in parallel with the systems
  whose data access does not conflict. The main thread waits for the schedule to end.
- `single_threaded`: the systems run one after another on the thread that runs the schedule (the
  main thread), in the same order their `.before`/`.after`/`.chain()` edges give.
- `deterministic_parallel`: systems whose access does not conflict run in parallel waves,
  and the world after every run is the one `single_threaded` gives for the same schedule order.
  Schedules with ambiguous system pairs are refused and run single-threaded. The rules a game follows
  are in [Deterministic parallel schedules](deterministic-parallel.md).

On desktop Linux, Windows and macOS a new app requests `deterministic_parallel` (ADR-16525). Its
thread count is `min(available_parallelism - 1, 4)` and at least 1. A stored `0` is not that cap:
`0` means the engine compute pool, which is what `executor.set` with `"threads": 0` and
`ScheduleExecutorSetting::new` still mean. Android, iOS and a Steam Deck (`SteamDeck=1`, or a Linux
board whose product name is Jupiter, Galileo, or contains "Steam Deck") stay `single_threaded`. On
those machines the pool-wake cost exceeds the overlap (ADR-4933, ADR-10791: the showcase on a Steam
Deck took 3.8 ms a frame in the non-render phases on `multi_threaded` and 2.3 ms on one thread, with
the systems' own time equal).

`REGIA_SCHEDULE_EXECUTOR` overrides that for every new app: `single_threaded`, `multi_threaded`,
`deterministic_parallel`, or `default` (the platform choice). `single_threaded` is the opt-out. A
host can also call `App::set_schedule_executor(ScheduleExecutor::SingleThreaded)` before the first
update. Systems still fan out inside themselves (`regia_core::tasks::par_chunks`, `scope`).

| Method | Permission | What it does |
|---|---|---|
| `executor.get` | read | The executor the schedules run on, a request waiting for the next frame, and the resolved default (`platform_default`). |
| `executor.set` | play | Ask for `multi_threaded`, `single_threaded`, `deterministic_parallel` or `default` (the resolved default). Optional `threads`. `default` with no `threads` restores the desktop cap. |

## Read it

```json
{ "executor": "deterministic_parallel", "requested": "deterministic_parallel", "pending": false,
  "platform_default": "deterministic_parallel", "switched_schedules": 14, "switches": 1,
  "deterministic_parallel": { "threads": 4, "applied_threads": 4, "schedules": [], "rejected": [] } }
```

`platform_default` is the resolved default for this process: `deterministic_parallel` on a desktop,
`single_threaded` on Android, iOS and a Steam Deck, or whatever `REGIA_SCHEDULE_EXECUTOR` names.
`threads` in that object is the requested deterministic width. A desktop app stores the cap (here 4
on a machine with at least 5 hardware threads). `0` appears only when a host asked for the compute pool.

- `executor` is what the schedules run on now; `requested` is what the next frame installs.
  `pending` is `true` between an `executor.set` and the next frame.
- `switched_schedules` counts the schedules the setting installed its executor on. It is `0` while the
  app runs on the multi-threaded executor every schedule was created with: a `multi_threaded` request
  never replaces an executor a test or a tool installed. The desktop default installs
  `deterministic_parallel` on every schedule on the first frame, so a test that installs the
  multi-threaded executor itself must also request it (`App::set_schedule_executor`).
- `switches` counts how many changed requests were applied.
- `deterministic_parallel` describes the deterministic executor: `threads` is the requested thread
  count, `applied_threads` the one in use, `schedules` one entry per schedule it runs (`mode`:
  `pending`, `parallel`, `serial_conditions`, `serial_unknown_system` or `serial_stepping`; `systems`,
  `waves`, `widest_wave`, `pool_systems`, `work_us`, `wait_us`, `commit_us`, `parallel_jobs`),
  `jobs` (each system's `work_us`, `wait_us` and `pooled` on the latest run), and `rejected` the
  schedules it refused. Each refused entry's `pairs` are objects `{ "a", "b", "conflicts", "exclusive" }`:
  short system names sorted so `a` <= `b`, the conflicting component or resource short names, and
  `exclusive: true` with an empty `conflicts` list when one system takes the whole world.
  See [Deterministic parallel schedules](deterministic-parallel.md).

## A/B on a device

Switch, let a few frames pass, then measure the window with `play.hitch_report` or `pacing.trace`:

```sh
regia agent call executor.set '{ "executor": "multi_threaded" }'
regia agent call play.wait_until '{ "condition": { "resource": "Time", "path": "frame", "op": "gte", "value": <now + 120> }, "timeout_ms": 30000 }'
regia agent call play.hitch_report '{ "seconds": 8, "warmup_s": 1 }'
regia agent call executor.set '{ "executor": "default" }'
```

A switch takes effect between two frames. The first frame on a new executor builds its executor
state again (one allocation per schedule), so leave it out of the window you measure.

## Errors

`executor.set` answers `invalid_params` (JSON-RPC -32602, `F0002`) when `executor` is missing, is not a
string, or names something other than `multi_threaded`, `single_threaded`, `deterministic_parallel`
or `default`, and when `threads` is present but is not an integer from 0 to 256.

## From a host

```rust,wrap
use regia_app::{App, ScheduleExecutor};

let mut app = App::new();
app.set_schedule_executor(ScheduleExecutor::SingleThreaded); // opt out of the desktop default
```

`ScheduleExecutor::resolved_default()` is what a new app requests. `platform_default()` is the
compile-time choice (deterministic parallel on desktop, single-threaded on Android and iOS) and does
not read the Steam Deck or `REGIA_SCHEDULE_EXECUTOR`. `ScheduleExecutorSetting` is the resource the
app reads before each frame.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
executor.get
```
