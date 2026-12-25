# Compile budget and graph readiness

Call `render.pipeline_warm {}` to inspect `compile_budget`. On an eight-CPU Linux host
with a visible 2500 MiB cgroup v2 limit, the startup defaults are two boot queue workers,
two graph workers, and at most one additional fork helper per queue job. The default scratch
allowance is 625 MiB. Eight CPUs without that limit can fund six boot workers.

| Field | Meaning |
|---|---|
| `effective_memory_bytes` | Smaller of detected physical RAM and the visible OS memory ceiling, or null if neither is available. |
| `scratch_budget_bytes`, `max_workers` | Compile scratch allowance and resulting process-wide limit on concurrent compiles of warm threads. Allow 256 MiB per compile, with a floor of one compile. A frame-path compile takes one slot beyond the limit while warm threads hold every slot, so `peak_compiles` can read `max_workers + 1`. |
| `queue_workers`, `graph_workers`, `fork_helpers` | Queue target, thread target per graph cache, and maximum additional helpers for a fork tree in this queue. |
| `live_queue_workers`, `live_graph_workers` | Live workers in this queue and live graph threads across all renderers in the process. |
| `active_fork_helpers`, `peak_fork_helpers` | Current and peak additional helpers shared across warm trees. A full allowance runs new branches inline. |
| `active_compiles`, `waiting_compiles`, `peak_compiles`, `reserved_scratch_bytes` | Current reservations, waiting compiles, peak concurrency and the current estimated scratch reservation. |
| `peak_compile_rss_growth_bytes` | Largest observed increase in process RSS during contiguous compile activity. Includes allocations by other threads and retained results. Null when no sample is available. |

A host can install `regia_render::CompileBudget` once, before creating its renderer or queue.
A supplied worker count also survives the first scene on a default queue. One worker is
supported. A graph worker can compile while a warm job waits for it. An explicit
`PipelineWarmQueue::new(n)` or `set_threads(n)` survives the first scene. `set_mode` opts back
into mode-based sizing. A queue-specific count limits forks originating in its jobs. Install a
process budget to also limit standalone forks and graph workers. Each graph pool inherits the
host worker count. `REGIA_MATGRAPH_WORKERS` can select a smaller graph pool.

For a complete loading screen, submit every required graph and target via
`FrameRenderer::prewarm_material_graphs` and call `settle_material_graphs` on the loading path.
Check `render.permutations {}.graphs` for the expected ready sets, zero pending and zero failed.
A growing cumulative fallback draw count indicates that earlier frames drew a substitute.
`render.scene_ready {}` reports presentation separately. A frame can be presented while a graph
is pending. Hosts with their own renderer read `FrameRenderer::material_graph_stats()`.

To reproduce the Linux sizing numbers, build the fixture with
`cargo test -p regia_render --test compile_budget --no-run`. Set `fixture` to the executable path
Cargo prints. On a systemd host where CPUs 0–7 are available, run the binary in a fresh scope.

```sh
systemd-run --user --scope -p MemoryMax=2500M -- taskset -c 0-7 "$fixture" \
  --ignored --exact cgroup_2500_mib_on_eight_cpus --nocapture
```

To check a cold draw with swap disabled, add `-p MemorySwapMax=0`. The Regia
`regia_matgraph` integration test `runtime_paths::prewarmed_graphs_build_nothing_on_the_frame_thread`
compares every settled pixel against an inline reference and checks the fallback and pipeline counters.
Use three available CPUs to select one automatic worker for that test. Read `memory.peak`,
`memory.swap.peak` and `memory.events` inside the scope before it exits.

The existing `render.pipeline_warm` error for an absent render plugin is `F0011`.
