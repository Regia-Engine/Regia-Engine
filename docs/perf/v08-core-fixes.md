# v0.8 core performance fixes (ADR-10796)

Baseline: `0c5ed812f6`. Record measurements before changing each path. Timing is
observational, never a wall-clock test assertion. Compare identical inputs in
interleaved A/B processes (at least five of each); report medians and raw samples.

| Finding | Baseline work / measurement | Target | Verification |
|---|---|---|---|
| Joint dirtying / propagation snapshot | Every evaluated joint takes three mutable dereferences; every tracked transform is copied into snapshot scratch | No change tick for equal TRS; retain attachment transforms and direct-call propagation semantics | `core_perf` joint ticks, propagation stats, scene tests |
| Windows pacing | Condvar timeout and sleep use OS default timer resolution | Scoped 1 ms resolution across runner/pacer lifetime; paired release; Linux unchanged | N150 interleaved sleep overshoot; Linux control |
| Audio sync | Two fresh vectors, emitter strings cloned every frame | Reuse frames and emitter storage, borrow emitter components | Audio sync micro and spatial tests |
| Animation / PostUpdate | Serial rigs; visibility → audio → UI chain | Independent rigs parallel; only demonstrated data edges retained | Event ordering, app schedule tests, animation micro |
| Socket resolution | Name clone and joint-name scan per socket per frame | Warm sockets reuse names and resolved indices; edits and removals invalidate | Socket micro, socket-space tests |
| Morph publication | Deferred insert on every evaluated rig, including empty morphs | Preserve initial membership; no repeated inserts for warm rigs, including empty output | Morph presence/insertion count and node-morph tests |
| Force fields | Body table sorted and collider ancestry walked each fixed step | Cache membership until relevant component changes/removals | Field tests, det scenarios, fixed-step micro |
| Lag compensation | OwnerCache resource remove + insert per server tick; INFO span on clients | Keep the cache component installed, no client span | Lagcomp tests and structural counters |
| UI pointer | Full mask scan then candidates × ancestor depth | Reject bounds before ancestor walks, mask scan only for actual candidates | Pointer-claims, screens and clip-mask tests |
| Text | Hash every stable span before current-cache check | No text/color hash when component and locale unchanged | Text tests, stable long-text micro |

The socket cache retains no `Arc<Skeleton>`: component change ticks and the
non-dereferenced Arc address invalidate it, preserving `Arc::get_mut` for a sole
owner. Parallel animation stages effects per rig and drains them in the same
query traversal order; it does not use thread-arrival order for commands.

Base runtime check: Bevy 0.20 `remove_resource` retains the resource entity, so
resource identity already passes on the base. The remaining churn is the cache
component's removal/insertion. `resource_scope` also takes that component; the
lagcomp fix moves only its value out of the installed component temporarily.

Desktop `start_vsync_thread` returns `None`, so ordinary Windows frames use the
software cap in `regia_app`. The Windows window runner owns a timer request as
well as `DisplayPacer`; Linux waits are untouched. The timing micro exercises
both sleep and the condition-variable wait primitive with the request off/on.

## Regression evidence

The base advances an unchanged joint's tick from 59 to 82; the fixed regression
keeps it unchanged. An `Insert<OwnerCache>` observer counts two insertions over
two base records and zero with the fix. Resource entity identity already passes
on the base and is not used as evidence of a performance improvement.

The targeted fixed checks pass: stable joint ticks, no repeated morph insertion,
ordered notify publication, socket cache reuse/edit/removal, sole-owned skeleton
editing, field membership invalidation across inactive steps, and no lagcomp
cache-component reinsertion. Native Apple Silicon checks pass for all eight
crates with deployment target 13.0; no signing is involved.

The unchanged `ik_edges::two_bone_refuses_broken_chains` test fails on the base
as well as the lane: a standalone probe linked to production dependencies from
`0c5ed812f6` reproduces the pose mutation. The solver blob is
`fbdcde6f030e01c2b1087dc5b1578c78b025c9f2` and the test blob is
`152588ac411b51a80cddd5cf2f496ee497560ec8` in both revisions. Neither is edited;
the acceptance failure remains visible rather than changing its assertion.

The observational examples are `regia_scene::propagate_bench`,
`regia_app::post_update_bench`, `regia_animation::core_eval_bench`, and
`regia_platform::frame_sleep_bench`. The graph example isolates evaluation from
application/propagation and prints an output-bit checksum. Ignored `core_perf`
tests cover the other fixtures. Run each baseline/fixed process five times in
alternating AB/BA order; never use a timing threshold as a test assertion.

## Paired observations

Five processes per revision, interleaved AB/BA, on the build server's Threadripper 3990X,
with affinity 112-119 (eight logical CPUs), idle scheduling in Regia's farm
share, Rust 1.99, and the workspace dev/test profile (engine opt-level 1,
dependencies opt-level 3). These are shared-host observations, not release-build
or uncontended throughput claims. Raw samples are retained with the work report.

| Fixture | Base median | Lane median | Scope |
|---|---:|---:|---|
| 128 idle rigs, 4096 joints, sockets | 1266.211 us/frame | 1197.732 us/frame | Combined application paths; equal joint ticks stop advancing |
| 8192 stable transform roots | 1892.335 us/frame | 1545.233 us/frame | Snapshot scan; zero recomputed roots on both sides |
| Socket joint-name lookups / 120 frames | 15360 | 0 | Same crowd fixture, 128 sockets |
| Morph Insert events / 120 frames | 15360 | 0 | Separate production-dependency observer probe; initial membership stays 128 |
| No-socket observer probe | 1240.736 us/frame | 1241.704 us/frame | Effectively flat; do not infer a timing win from insert counts |
| 512 field bodies, full frame | 672.030 us/frame | 578.318 us/frame | Whole physics app |
| 512 field bodies, isolated system | 115.837 us/step | 105.728 us/step | Stable body membership |
| Empty server lagcomp | 7.325 us/tick | 6.494 us/tick | 1000 ticks per process |
| 256-body server lagcomp | 200.188 us/tick | 193.195 us/tick | 1000 ticks per process |
| 2048 off-pointer nodes, ancestry depth 64 | 11038.191 us/frame | 1665.620 us/frame | Bounds rejection before ancestor walks |
| 32 stable texts, 118784 bytes | 1008.290 us/frame | 889.931 us/frame | No shaping work needed |
| Three synthetic PostUpdate consumers | 2944.266 us/frame | 2996.551 us/frame | No demonstrated timing win under this host load; checksums match |
| Audio, 256 named emitters | 365.280 us/frame | 241.391 us/frame | Final borrowed path, including live-entity collection |
| Audio allocations / 120 frames | 126189 (14718696 bytes) | 2949 (531096 bytes) | Exact counts in every final process |
| Isolated graph evaluation, 128 rigs | 677.636 us/frame | 524.066 us/frame | Both rotation-bit checksums 8151942918607938341 |
| Isolated graph evaluation, 1024 rigs | 8475.186 us/frame | 6111.926 us/frame | Both rotation-bit checksums 3148855658179863333 |

The Linux timing control retains an 8.333 ms median 120 Hz software-cap interval
with the pacer lifetime off or on (8333228 to 8333078 ns). Linux makes no timer
resolution request. Shared-host p99 jitter is variable; the control is not proof
of a tail-latency improvement. The isolated graph fixture uses opt-level 1 for
both production dependency trees.

Native Windows (ADR-10860): `frame_sleep_bench` built for x86_64-pc-windows-gnu on
the test machine, run on the N150 min-spec laptop (Windows 11), five alternating pairs
of the same binary, no flag (no 1 ms request) versus `--pacer` (the display pacer
holds the request). Medians of five processes, 1000 waits each; raw log
`<scratch>`.

| N150 measurement | Default resolution | 1 ms request |
|---|---|---|
| Condvar 8.333 ms timeout overshoot p50 / p99 | 7832700 / 8226400 ns | 860700 / 1721700 ns |
| `thread::sleep` 8.333 ms overshoot p50 / p99 | 590300 / 1082800 ns | 336600 / 900500 ns |
| 120 Hz software cap interval p50 / p99 | 8333300 / 8378600 ns | 8333300 / 8348300 ns |
| 120 Hz software cap jitter p99 | 227233 ns | 85933 ns |

The complete scoped run reports 10103 passing, five failing, and 65 ignored
tests across 513 harness summaries. All five failures reproduce on the base:
the IK probe above; exact baseline production-dependency tests for deleted mixer
snapshots, music resume sync, and reflected LevelSettings postcard; and the
unchanged vendor Kira file's hash-pin mismatch. Scoped UI image comparisons and
the pinned 500-body/four-field and worker-count physics digests pass. Strict
all-target clippy and rustdoc pass for all eight changed crates; the latest
native Apple Silicon library check also passes.

After the final private audio iterator change, the complete audio rerun reports
1197 passing, the same three inherited audio failures, and four ignored tests.
Android runtime compilation passes with NDK 28 (`cargo ndk -t arm64-v8a check -p
regia`). No image or deterministic trace pin has been changed.

### Race pin: inherited (ADR-10860)

`every_scene_matches_its_pinned_trace_in_this_build` fails for `race` from frame
80 on the integration base 0c5ed812f6 too, with the same message. Traces written
with `REGIA_BLESS=1` in throwaway copies of the base and the change head are
byte-identical for race, ragdoll and smoke (every checkpoint of 240 frames), so
the lane changes no simulated state; the committed pin is stale on the base. No
pin is changed here. The extra-observer hypothesis was tested (the observers
were merged into one) and did not change the trace.

The physics_lab and traversal agent-protocol dogfood checks pass (two tests),
and `cargo xtask det-scan` passes. The regression bars for the counters are the
`docs/perf/budgets.ron` rows `audio_emitter_sync_allocs`, `morph_weight_inserts`,
`socket_joint_lookups` and `field_body_table_rebuilds` (`perf_count` tests; ADR-10860).

## Reproduction

Build on an authorized build-machine host, through its build wrapper. Preserve each
revision's executable before changing source; interleave processes rather than
including compilation in a measurement. The ignored micros use filter
`core_perf --ignored --nocapture` with these package/test targets:

| Package | Integration test |
|---|---|
| regia_animation | core_perf |
| regia_audio | core_perf |
| regia_physics | force_fields |
| regia_net | lag_compensation |
| regia_ui | pointer_claims |
| regia_ui | text_edge_cases |

For example, `cargo test -p regia_audio --test core_perf -- core_perf --ignored
--nocapture`. Build the observational examples with `cargo build -p <package>
--example <name>`; run the executable from `target/debug/examples/`. The Windows
comparison runs `frame_sleep_bench` and `frame_sleep_bench --pacer` on the same
N150, alternating five pairs. The guard is absent on Linux, making those flags
a control on that host.
