# Stages in one window

A game whose menu, match and results screen are different apps (each built from data the one
before it chose) runs them as *stages* of one process: one event loop, one OS window, one GPU
device (ADR-11184). Between two stages the world, its schedules and its plugins are dropped and
the next stage is built, while the window, its surface, the GPU device and queue (with the pipeline
cache), the audio output (music keeps playing), the gamepads and the agent connection stay. There
is no second window and no gap on screen. A request first lets the old stage run its loading
frames (one by default): `PendingStage::next()` is `Some` then, and the game draws its loading
screen. The surface is never dropped, so that last presented frame stays on screen while the next
stage builds, until the next stage's first frame replaces it.

| Method | Permission | What it does |
|---|---|---|
| `stage.current` | read | The stage, the changes so far, the pending request, the window facts, the last change. |
| `stage.request` | play | Ask for the next stage by name; the change runs at the end of this frame. |

## Starting a staged game

```rust
use regia::prelude::*;
use regia::app::stage::RequestStage;

fn stage(name: &str, app: &mut App) {
    match name {
        // The menu's plugins; here it asks for the match at once.
        "menu" => {
            app.add_systems(Update, |mut next: MessageWriter<RequestStage>| {
                next.write(RequestStage::new("match"));
            });
        }
        // The match's plugins, built from what the menu chose; then the results.
        _ => {}
    }
}

fn main() {
    let _exit = regia::run_stages("menu", stage);
}
```

`stage(name, app)` gets an app that already has the engine's plugins; it adds the stage's own.
A system asks for the next stage with `RequestStage::new("match")`. Every world has
`CurrentStage { name, changes }`. On Android the entry point is
`regia::android_main!(stages: "menu", my_game::stage);`. A dedicated-server build runs the first
stage only.

What a change does, in order: the old world's `StageCarry` takes out what plugins registered
(device, surfaces, audio, gamepads, the agent server), the old world drops resource by resource
(timed; `CleanExitSettings::world_drop_deadline` applies), its plugins drop, the primary window
gets an entity in the new world, the carried items go in, the stage function builds the app, its
plugins finish, and the runner replays the launch's `Started` + `Resumed` on it and draws its
first frame at once. The window keeps its size, mode and cursor state; a stage that wants another
title changes the primary window's `Window` component. The first diff retains the pre-swap
OS state, so changes made in the new stage's build or Startup still apply. Voices bound to the old world's entities
fade out over 50 ms; everything else on the audio output keeps playing.

## `stage.current`

```json
{}
→ { "staged": true, "stage": "match", "changes": 3, "pending": null, "loading_frames_left": 0,
    "windows_created": 1, "window_id": 94371232,
    "last_change": { "teardown_ms": 4.1, "build_ms": 11.8, "entities_dropped": 412,
                     "carried": ["regia_platform::window_os::WindowHandles", "regia_render::device::RenderDevice", "..."] } }
```

`windows_created` counts the OS windows the runner made in this process: a staged game stays at
1, and `window_id` never changes. `last_change` is `null` before the first change. In an app that
was not started with `run_stages`, `staged` is `false` and the other fields are `null` or 0.

## `stage.request`

```json
{ "stage": "match" }
→ { "requested": "match", "from": "menu", "loading_frames": 1 }
```

`loading_frames` (0..=600, default 1) is how many more frames the old stage runs, with the request
in `PendingStage`, before the change; 0 changes at the end of this frame. The request is the
game's own `RequestStage`; when a game writes one in the same frame, the last one wins. A request
for the stage already pending (a game that writes it every frame) leaves the countdown running. Read
`stage.current` (or `wait_until` on its `changes`) to see the change: this connection stays open
across it, with its `agent.hello` identity, and the `since` cursors of `events.read` and
`agent.changes` stay valid (their numbering continues in the next stage).

Refusals are `F0002` errors with `data.reason`:

| Reason | When |
|---|---|
| `stage_driver_absent` | The app was not started with `regia::run_stages`. |
| `stage_name_invalid` | The name is empty, longer than 128 bytes, or has a control character. |

## Showing the window only once it has drawn

`regia::platform::WindowReveal` (a resource inserted before the window opens) creates the window
hidden: `AfterFirstFrame` shows it at the end of its first frame, which has rendered and
presented into it; `Hidden` keeps it hidden until the game sets another value. Desktop only: on
Wayland a window has no hidden state and appears with its first frame anyway.

The runner waits for `PrimaryWindowPresented`: the engine renderer acknowledges a successful
primary-surface present, including boot splashes. A custom renderer calls
`PrimaryWindowPresented::note()` after presenting. An update that skips rendering leaves the
window hidden (ADR-11289). With frame generation enabled, the first primary image presents
through the ordinary path before the asynchronous presenter takes over.

## Checking it

- `cargo test -p regia_app --lib stage` and `cargo test -p regia_app --test stage_cycles`: 50
  changes, the carried item is one object, each stage's world and plugins drop, the live heap is flat.
- `cargo test -p regia_render --test stage_carry`: 50 changes on one device, no live wgpu object added.
- `cargo test -p regia_audio --lib a_stage_change_keeps_the_output_and_its_mix` and
  `cargo test -p regia_input --test stage_carry`: the output is never reopened; a held pad button stays held.
- `cargo run -p regia --example stage_cycle -- --cycles 50` (Linux without a desktop:
  `xvfb-run -a ...`): 50 changes in one window with suspend/resume drills next to them; prints one
  JSON line and exits 0 when the window count stayed 1, its id never changed, and the leak measure
  and GPU allocator bytes stayed flat. The leak measure (`leak_measure` in the JSON) is resident
  memory, except on Windows, where it is the private commit (`regia_platform::private_commit_bytes`),
  and on macOS and iOS, where it is the physical footprint (`regia_platform::memory_footprint`,
  `"phys_footprint"`; ADR-12340): the working set is grown and trimmed by the OS, so it can hide or
  invent growth, and on Apple silicon it leaves out the GPU and IOSurface memory the footprint
  counts. The bar is the measure's slope from change 10 on, at most 256 KiB per change
  (`leak_slope_bytes_per_change`, `leak_flat`). `leak_estimator` names how the slope is read:
  `"least_squares"` for resident memory and private commit, `"block_theil_sen"` for the footprint
  (ADR-12424): the samples are split into an odd number of consecutive blocks of at least 50 changes
  (one block in a fifty-change run), each block's slope is the median of the slopes between every
  pair of its samples (Theil-Sen), and the bar is the median of the block slopes. Some footprint
  samples carry 100-150 MB of drawable memory that a surface recreation has not released yet, which
  moves a least-squares slope by about 1 MB per change between runs of one build, and a window
  resized mid-run steps the footprint once by hundreds of megabytes; the medians ignore both and
  still read a per-change leak, which raises every block, at its full size. `leak_least_squares_bytes_per_change` always
  reports the least-squares slope for comparison. `rss_slope_bytes_per_change` and `rss_flat` are
  always reported for information; `commit_bytes` and `footprint_bytes` hold the per-change samples
  (null where not reported). On macOS and iOS the `vm_*_bytes` arrays hold the parts of each
  footprint sample from `regia_platform::vm_accounting` (`task_info(TASK_VM_INFO)`): `internal`,
  `compressed`, `purgeable_volatile`, `purgeable_nonvolatile`, `graphics_footprint`,
  `graphics_compressed`, `media_footprint` and `footprint_peak`.
  On Windows run `--cycles 300`: private commit warms up until about change 100 and then levels
  off, so fifty changes measure the warm-up rather than a trend (same bar from change 10, ADR-12340).
  On macOS and iOS run `--cycles 300` too (ADR-12424): the footprint's parts move in bounded steps
  (one ~28 MB drawable more or less in the graphics ledger; ~7 MB steps of native CPU memory while
  the machine is busy) that are larger than fifty changes' whole allowance of 10 MiB, so a fifty-change
  run passes or fails on where those steps happen to land. 300 changes make five blocks of 58, so a
  step inside one or two blocks leaves the median on the trend; the `vm_*_bytes` arrays show which
  part moved.

The fixture fills the profiler's 300-frame history before changing stages and reports live
Rust heap, profiler name counts and live GPU objects alongside RSS. For investigation only,
`--diagnostic-no-profiler` disables profiler recording; `--diagnostic-no-tracing` disables
tracing too. Both modes always fail acceptance, even if memory remains flat.

A stage change releases pooled CPU shader composers. The device's compiled pipeline cache
and warm queue stay carried. A worker that finishes a composition started before teardown
discards its old scratch instead of returning it to the new stage's pool (ADR-11289).
`cargo test -p regia --test stage_composer_cache` checks this boundary; the renderer's
`shader_lib::tests` also cover a worker returning after an empty-pool release and unchanged
composed shader output.

## Waiting across replacement

The `Stage` resource predicate exposes the same snapshot as `stage.current`:

```json
play.wait_until { "condition": { "resource": "Stage", "path": "changes", "op": "gte", "value": 3 } }
play.expect { "assertions": [{ "condition": { "resource": "Stage", "path": "windows_created", "op": "eq", "value": 1 } }] }
```

Pending waits keep their reply channels and absolute deadlines across the world replacement.
Their conditions are evaluated against the new world. The game's Time and step state remain
world-local. `stage_connection` checks both Stage predicates and a wait queued before teardown.

Stage teardown retires dead CPU material identity references after the old world's strong
owners drop; a material still carried by a host keeps its identity. After an ordinary frame
and idle startup warm/deferred work, the renderer drains submitted GPU work and releases CPU
composer scratch and dead identities once more (ADR-11304). A recreated surface is cleaned
once after its own ordinary frame; later frames of that surface do not repeat the work. Live GPU pipeline caches and
profiler history remain intact.

On Linux/glibc these cold boundaries ask the allocator to return whole free arena pages.
Other platforms keep their usual allocator policy. Custom runners can call
`regia_platform::reclaim_stage_memory()` at their own completed teardown/startup boundary.
The old-world part is included in `stage.current`'s teardown time; startup cleanup appears
in the frame profiler. Later ordinary frames do no reclamation.

On Linux/glibc, `regia::run_stages` also pins the allocator's trim and mmap thresholds to
glibc's initial 128 KiB before it builds the app (ADR-11415), so the freed blocks of each
replaced world return to the OS instead of staying at the top of every thread's arena. The
earlier this happens the better: a host that installs `StageDriver` itself should call
`regia_platform::stages::configure_stage_allocator()` at the top of `main` (the runner calls it
again at start, which changes nothing). Setting any `MALLOC_*` variable or a `glibc.malloc.*`
entry in `GLIBC_TUNABLES` keeps your own tuning instead.

On macOS the vendored Metal backend permits one initial drawable attempt while the
window is hidden (ADR-11342). Reveal still waits for a real primary present. Later
occluded acquisitions are refused normally, including after a visible window is minimized;
a replacement surface gets one new initial attempt. A failed attempt never acknowledges
presentation or reveals the window. `WindowReveal::Hidden` still keeps it hidden.
An acquire before attaching the Metal layer to a window consumes the same initial attempt;
attaching the already-used surface does not reset it.

<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
stage.current
```
