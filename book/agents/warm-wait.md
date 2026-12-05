# Waiting for a warm tier with a bound (agents)

A loading screen that waits for `PipelineWarmQueue::is_tier_ready(WarmTier::Map)` waits for every job of that tier
and every earlier tier. If one of them does not return (a driver compile that takes minutes, a job that never ends),
the screen never clears and nothing says why. ADR-10962 gives the host and the agent a way to see which job holds a
tier and to stop waiting.

## Host API (`regia_render`)

| call | what it returns |
|---|---|
| `queue.try_wait_tier(tier, timeout)` | `Ok(())` once `tier` and every earlier tier are ready, or `Err(WarmTierTimeout)` after `timeout`. The error's `Display` names the tier, how long it waited, the worker count (or that the queue was never started or has no live worker), and every job of those tiers still running or queued, with its age: ``warm tier `map` not ready after 30.0 s (3 workers); running [map] vfx context (#4) for 31.2 s; queued [map] level (#5) for 29.0 s`` |
| `queue.stalled(tier, older_than)` | The oldest job of `tier` or an earlier tier that has been running longer than `older_than`, as a `WarmJobSnapshot` (`id`, `tier`, `label`, `running`, `age`). A queued job counts only when no worker can run it (the queue was never started, or has no live worker). `None` while the tier is ready or every job runs within the bound |
| `queue.jobs()` | Every running job (oldest first), then every queued job (tier order) |

The queue keeps working after an `Err` or a `Some` from `stalled`: wait again, or go on without the tier and log the
label. The engine never cancels a job that is inside a driver compile (it cannot be interrupted).

<!-- ignore-reason: a fragment of a game's loading code: `queue`, `start_match` and the loading screen are the game's -->
```rust,ignore
match queue.try_wait_tier(WarmTier::Map, Duration::from_secs(60)) {
    Ok(()) => start_match(),
    Err(timeout) => {
        tracing::warn!("{timeout}");
        // Keep the loading screen and show `timeout.jobs`, or start without the warm.
    }
}
```

## Agent protocol

`render.pipeline_warm` lists the queue's jobs in `jobs: [{ id, tier, label, state: running|queued, ms }]` (`ms` is
the time since the job started running, or since it was queued). A tier whose `jobs_done` stays below `jobs_total`
shows its jobs there.

```json
{"id":1,"method":"render.pipeline_warm","params":{}}
```

```json
{"jobs":[{"id":4,"tier":"map","label":"vfx context","state":"running","ms":31240.0}], "...": "..."}
```

## The effects context on a slow backend

`VfxRuntimePlugin` builds the effects context (`VfxGpu`, about 40 compute and render pipelines) as a Map-tier job
named `vfx context`. When it is not back after 30 s, it logs one warning with the queue's state and keeps waiting.
Before ADR-10962 it built a second context on the main thread at that point. On DX12 under load (partner report, RTX 3080 Ti)
that froze the frame for 97-124 s while the worker went on compiling its own copy. Now the main thread builds a
context only when the job has left the queue without one, or the queue has stopped.

The context's compute pipelines also compile side by side now: on an RTX 3080 Ti with DX12 one context takes
10.1-10.2 s instead of 17.0-18.5 s (Vulkan: under 2 s either way).

## Errors

None new: `try_wait_tier` returns a Rust error value, and `render.pipeline_warm` adds a field only.

## No frame-thread fallback, and a quit that does not wait for a compile (ADR-10990)

A slow warm is never handed to the frame thread by default. `GameFrameWarm::frame_thread_fallback` is `false`: past
`GameFrameWarm::timeout` (15 s) the watchdog logs the queue's state once (and once more when the warm built nothing
for `progress_grace`) and keeps waiting while the warm queue has live workers. The window keeps pumping events and
presenting the splash, loading screen or UI meanwhile, so a quit during a DX12 cold load is answered at once. Before,
the watchdog abandoned a running warm after at most 30 s and the stand-in renderer compiled the rest on the frame
thread (a partner game: 85-124 s with the window "not responding").

```rust
use regia_render::GameFrameWarm;

// A loading screen's "continue anyway": the next tick gives the warm up as v0.7 did.
fn continue_anyway(warm: &mut GameFrameWarm) {
    warm.frame_thread_fallback = true;
}
```

On DX12 (`GameFrameWarm::warm_every_new_scene_on_dx12`, default on) every new scene that appears on a scene-less
window is warmed this way, not only a large one: a small first scene drawn at once used to compile its whole pipeline
set on the frame thread (a minute on a cold shader cache).

`REGIA_GAME_WARM_FALLBACK=1` sets it at start-up. A queue with no live worker cancels a queued warm either way.
`render.pipeline_warm`'s `game_frame` object reports `frame_thread_fallback` and `timeout_s`.

The effects context job (`vfx context`) that leaves a live queue without a context (it panicked, or a host's queue
dropped it) is queued again twice before the main thread builds it; during a quit (the queue shutting down) nothing is
built. The precipitation's warm compiles its pipelines without the lock the frame takes each frame.

A quit does not wait for a compile in flight: the warm queue's and the material-graph workers are
`GpuWorkerBuilder::abandoned_at_exit`. The clean exit waits `CleanExitSettings::compile_wait` (500 ms) for them, then
goes on; the device step does not join them, and the end of the process ends as a deliberate exit (no exit handlers
beside a thread in the driver) instead of waiting. Every cache file a compile writes is written atomically (a
temporary file renamed into place), so nothing half-written is left. The exit log says so:

```text
regia exit: 1 pipeline warm worker(s) still compiling after 500 ms; abandoned (the exit does not wait for them, CleanExitSettings::compile_wait)
regia exit: 1 GPU worker(s) still running after 0 ms: regia-pipeline-warm-0 (pipeline compile, abandoned); ending the process with code 0 without process-exit handlers (ADR-287)
```

`regia_render::last_gpu_exit_report()` has `compiles_abandoned`.

## Install-time builds on the warm queue (ADR-11028)

Two install paths that compiled pipelines on the frame thread now build on a map-tier warm job whenever the app's
warm queue has live workers (every windowed app); a quit abandons them after `CleanExitSettings::compile_wait` like
any warm job:

- The showcase's terrain in every windowed app (`showcase --window`, not only the demo): the window presents the
  scene without its terrain until the job lands. Read `render.pipeline_warm` (map tier) for its progress; the windowed
  `--exit-after-frames N` counts frames only once the terrain is in.
- `WaterPlugin`'s water renderer: `water.state` reports `renderer_building: true` and `renderer: false` until it
  lands; methods that need the renderer answer `F0003` "the water renderer is still being built" meanwhile. Wait with
  `wait_until` on `water.state` `renderer` being `true`.

A game's own terrain should go through `regia_terrain::prepare_terrain` (a map-tier job; `TerrainPreparation::take`
installs it without a compile). Headless apps without warm workers keep building both inline on their first update.
