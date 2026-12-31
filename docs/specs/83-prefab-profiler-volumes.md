# 83 — Prefab variants, post-volume remainder, in-editor profiler

Status: v0.3.x (b) work item `sprint-e4-prefab-profiler-volumes` (ADR-2323, proposed). Three small items from
`docs/master-plan.md` § 3.4 b and `docs/versions.md` (v0.3.x (b)): prefab variants, the remainder of post-process
volumes (`30-post-volumes-and-physical-camera.md`), and the in-editor frame profiler. No reviewed public spec exists
for these items; the Regia docs are the source (`14-scene-and-framework.md` A3 for prefabs, `30-…` for volumes,
`10-core.md` § 1.3 for the frame profiler). Algorithms are Regia's own; public sources are cited in
`docs/provenance.md`.

Agent pages: `book/agents/prefab-variants.md`, `book/agents/profiler.md`, and `book/agents/post-volumes.md`
(extended).

## 1. Purpose

- **Prefab variants.** A prefab defined as another prefab plus edits ("a red lamp is the lamp with a red light"). A
  change to the base shows up in every variant; the variant only stores what differs.
- **Post-volume remainder.** Two gaps left by ADR-1464: the physical camera's lens was not saved in scene files
  (set it in the editor, save, and it was gone), and volumes were invisible in the viewport. This change makes
  `PhysicalCamera` a reflected, versioned scene component and adds a `post_volumes` gizmo overlay.
- **In-editor profiler.** The frame profiler (`regia_core::profiling::FrameProfiler`) already records per-span CPU
  times and, with flame capture on, the span call tree (`FlameGraph`). The GPU timings (`GpuTimings`) already measure
  each render pass. Neither had an agent surface or a view. This change adds both, plus a capture file.

## 2. Prefab variants

### 2.1 Model

A variant names a **base** (a prefab or another variant) and carries the edit lists an instance record has
(`PrefabInstanceData`): field overrides, added and removed components, added and removed children. Instantiating a
variant:

1. resolves the chain `variant → … → template` (`PrefabLibrary::resolve`);
2. spawns the template's entities (as for a plain prefab);
3. applies each variant step's edits, **base-most first**, as a template-owned record: its added children are
   prefab-internal (`PrefabLink`, derived `EntityGuid`) and addressable by later steps and by the instance;
4. applies the instance's own record last.

So the instance wins over the variant, which wins over its own base. The base's local ids stay valid: an override
written against the base works on an instance of any variant of it. The instance root's `PrefabInstance::prefab` is
the variant's id. Variants never copy base values, so a re-registered base propagates without re-baking variants.
Variants may be nested inside prefabs and used in levels exactly like prefabs.

Limits: a chain longer than `MAX_VARIANT_CHAIN` (16) or a cycle is `SceneSpawnError::Invalid`; a missing step is
`PrefabNotLoaded(id)` (so a level instance waits as a `PendingPrefab`, the existing path); a variant naming itself is
refused at registration. A failed instantiation leaves nothing behind (the existing cleanup).

### 2.2 API (`regia_scene::prefab_variant`)

```rust
pub const PREFAB_VARIANT_FORMAT_VERSION: u32 = 1;
pub const PREFAB_VARIANT_SUFFIX: &str = ".variant.ron";
pub const MAX_VARIANT_CHAIN: usize = 16;
pub struct PrefabVariantFile { pub format_version: u32, pub base: PrefabInstanceData }
impl PrefabVariantFile { fn new(base: Guid); fn from_instance(&PrefabInstanceData); fn from_ron_str; fn to_ron_string; fn migrate; fn validate }
pub struct PrefabVariant { pub asset: Guid, pub base: Guid, pub edits: PrefabInstanceData }
pub struct ResolvedPrefab { pub template: Arc<PrefabTemplate>, pub chain: Vec<Arc<PrefabVariant>> }
impl PrefabLibrary { fn insert_variant; fn variant; fn resolve; fn variant_chain; fn dependent_variants }
```

`PrefabLibrary::contains` is true for variants too; `first_missing` follows variant bases.

### 2.3 File format `.variant.ron` (`prefab-variant` v1)

```ron
PrefabVariant(
    format_version: 1,
    base: (
        prefab: "asset:8b6f2a11-0000-4000-8000-000000000001",
        overrides: [(target: "…", component: "my_game::Lamp", path: ".intensity", value: 800.0)],
        removed_children: ["…"],
    ),
)
```

The `.meta` sidecar kind is `prefab_variant_ron`. Rules: a missing `format_version` loads as 1 (step `0 → 1`); a
newer version is refused before the body is parsed. The edit record types are the scene format's, so the
`prefab-variant` fingerprint (`prefab_variant_schema_fingerprint`) includes them: a scene-format change to
`PrefabInstanceData` also bumps this format. **Migration note:** a v2 adds its step to `PrefabVariantFile::migrate`
and its source to `prefab_variant_migration_sources`, re-records the hash (`cargo xtask check-formats --update`) and
teaches `regia upgrade-project` (suffix `.variant.ron`) to rewrite files.

### 2.4 Editor and agent surface

- `regia_editor::prefab_variant_edit`: `create_prefab_variant(world, base, variant, from_instance)` writes the
  file and its `.meta`, `register_prefab_file(world, path)` bakes a prefab or registers a variant (loading its
  chain's bases from the project by `.meta` id, and refusing a loop or an over-long chain as `chain_broken`), and
  `content::spawn_prefab_asset` accepts `.variant.ron`. A changed base re-instantiates the live instances of every
  dependent variant (`reload_prefab_file`); a base saved in prefab edit mode reaches them when the stashed level
  returns. Prefab edit mode refuses a variant by name (§ 9). Project import parses a `.variant.ron` before it enters
  the project, and asset search types it `prefab`.
- Agent (`book/agents/prefab-variants.md`): `editor.create_prefab_variant { base, path, from_entity? }`,
  `editor.prefab_variant { path }` (read: base, chain, edit counts), `editor.set_variant_override { path, target,
  component, field?, value? }` (edit: add, replace or, with `value` null, clear one override; then
  re-register and respawn). `editor.spawn_prefab` accepts a variant path. Error reasons are listed on the page.
- As built (ADR-7614), the UI: the Outliner's row menu on a prefab instance has *Create variant…* (a dialog for the
  file; `from_instance` is the row) and the Content Browser's menu on a `.prefab.ron` / `.variant.ron` has *Create
  variant…* (an empty variant); both run `create_prefab_variant`, which now records one undo step (the undo removes
  the file and its `.meta`; a redo writes the same bytes and id) for the agent method too. The Inspector
  (`inspector/variant.rs`, declared as `regia_editor::inspector_variant`) lists, under each component of an entity of
  a variant instance, the fields the variant overrides (from the registered variant, no disk read per frame), each with
  a marker and *Clear override*, which is `set_variant_override` with no value.

## 3. Post-volume remainder

### 3.1 `PhysicalCamera` in scene files (`physical-camera` v1)

`PhysicalCamera` (and `CameraExposureMode`, `DepthOfFieldMode`) derive `Reflect`; `PhysicalCamera` is registered as
a component with the pinned type path `regia_render::lens::PhysicalCamera`, so the editor inspector edits it and a
level save keeps it. It gains `format_version: u32` (`PHYSICAL_CAMERA_FORMAT_VERSION = 1`; a hand-written component
without it loads as v1; a newer one is ignored by the renderer with one warning, like `PostVolume`). Fingerprint
`physical_camera_schema_fingerprint`, migration sources `[0]`. A v2 follows the `PostVolume` rule (spec 30 § 6).

### 3.2 `post_volumes` gizmo overlay

A debug gizmo group `PostVolumeGizmos` (`"post_volumes"`, off by default) draws every enabled `PostVolume`: the
shape in a color keyed by priority, and the outer edge of the blend band dimmer. `Unbound` volumes draw nothing.
Turned on with `debug.set_gizmos { group: "post_volumes" }`.

The lines are the segments of `post_volume_outline` (spec 30 § 10, post-volume format v3), the data
`render.post_volume_gizmos` returns: box edges under the full entity transform, three great circles for a sphere,
and the bounded edges of a convex hull; the band is the shape with every face pushed out by the blend distance
(exact for a sphere). So the overlay and the agent's gizmo data are one set of segments (re-cut lane, ADR-2323).
The overlay additionally skips what contributes nothing to the blend (a disabled volume, a newer format, a box with
a zero extent, a sphere with a zero radius, an invalid hull).

### 3.3 Upgrading the embedded components

`regia upgrade-project` plans the `PostVolume` and `PhysicalCamera` components inside every `.level.ron` and
`.prefab.ron` as rows of their own (`post-volume`, `physical-camera`; the lowest version in the file, or the highest
when one is newer than the engine). `--write` migrates the file first and then its components (decode under the
registered type, `migrate`, encode, re-save) and keeps one `.bak` with the original bytes. A component newer than
the engine is never touched. Level directories (`.level.d`) are planned the same way, one row per format under the
directory's path (each entity file is parsed on its own, so a directory at mixed scene versions still lists its
components); `--write` upgrades the directory first, then migrates its components and writes the directory back,
which rewrites only the entity files that changed, with one `.bak` copy of the original directory.

## 4. In-editor profiler

### 4.1 Data

- **CPU:** the profiler's span table (`FrameProfiler::span_stats`) and flame graph (`FrameProfiler::flame_graph`, the
  per-frame mean over the newest N frames; capture is opt-in, `set_flame_enabled`).
- **GPU:** `GpuTimings::passes()` of the main view when GPU timing is on (`RenderSettings` GPU timing; lavapipe and
  devices without timestamp queries report none).
- **History:** `FrameProfiler::frame_times` and `frame_spans(index)` (ADR-9740): each retained frame's wall time and
  per-span totals, oldest first; read only when the panel or an agent asks.
- **Play context:** `regia_core::profiling::flame_context(name)` (ADR-9740): while its guard lives, a root span ending
  on a compute task-pool thread is filed under `name` in the flame tree. The editor sets it around each play frame
  (`pie_frame`, `pie_step`, `pie_client_frame`), so play systems on worker threads show under play. No cost with
  flame capture off. As built (ADR-7427): only the compute pool (`regia-compute (n)`, bevy's `Compute Task Pool (n)`)
  counts; roots on the async-compute pool (`regia-async`: editor imports, network polls) and the IO pool are their
  own roots. Contexts are a stack of live guards: guards may drop in any order or on any thread, the context is the
  newest live guard's name, and none once the last guard drops. A process source whose worker panicked while storing
  a poll reads `disconnected` with the reason (`the profiler worker panicked ...`), not `connecting`.
- **Entities and memory:** ECS counts (spawned entities, archetypes, components by entity count, walked over the
  archetype table) and `memory.report` (subsystems, owners, largest GPU allocations, and `assets_by_type`: loaded count
  and bytes per asset type from `AssetServer::memory_by_type`, computed on request; ADR-9740).

### 4.2 Capture file (`profile-capture` v1, JSON, `.rprof.json`)

```json
{ "format_version": 1, "frames": 60, "frame_ms": 8.1,
  "cpu": [ { "name": "frame", "inclusive_ms": 7.9, "self_ms": 0.2, "calls": 1.0, "children": [ … ] } ],
  "gpu": [ { "pass": "shadows", "ms": 0.9 } ], "folded": "frame;render 7.9\n…" }
```

Written atomically (temp file + rename). Readers refuse a newer `format_version`; a missing one is 1. A capture is a
diagnostic artefact, not content: it is not loaded by the engine, so a v2 needs only the reader step in
`ProfileCapture::from_json` (no `upgrade-project` step). Durations are milliseconds; nodes are sorted by inclusive
time then name, so two captures of the same data serialize byte-identically.

### 4.3 Surfaces

- Agent (`book/agents/profiler.md`): `profiler.set_capture { flame }`, `profiler.frame { frames?, depth?, max_nodes? }`
  (read: CPU tree, top spans, GPU passes), `profiler.capture { path, frames?, depth?, max_nodes? }` (writes the capture
  file). `frames` 1–300 (default 60), `depth` 1–32 (default 8), `max_nodes` 1–5000 (default 2000) (ADR-5815).
- Editor: a **Profiler** panel (View menu) with a frame-time line, a flame view (one row per depth, width ∝
  inclusive time, hover shows name/inclusive/self/calls), the GPU pass list, and a **Capture** button writing
  `captures/<timestamp>.rprof.json` under the project. The layout is a pure function (`flame_layout`) tested without a
  GPU.
- Editor, as built by ADR-9740 (`book/agents/profiler.md`): a **Source** picker: `edit` (every span outside play),
  `pie` (the `pie_frame` / `pie_step` / `pie_client_frame` subtrees, and since ADR-8594 the `pie_render` subtree of
  each picture the editor draws of the play world), `process` (a separate-process PIE child, spec 77
  § 10.4, which advertises its endpoint in `build/pie/<session>/agent/<role>` through `REGIA_AGENT_DIR`) and `remote`
  (a dev build at a loopback `ws://` address with its token). Process sources are read with `regia_agent`'s client on a
  worker thread (`profiler.set_capture`, `profiler.frame` with a `since_frame` history cursor, `memory.report` and the
  ranked entity counts every fourth poll, one poll per 250 ms; ADR-7849); a
  dropped connection shows `disconnected` and is retried each second; the editor frame never waits on it. A click on
  the picker's already-selected entry restarts the worker while its link is `disconnected` (ADR-7493) — the gesture
  ADR-7427's panicked-worker reason tells the user to make. Tabs:
  Flame; History (300 frames, hitches over twice the median and at least 4 ms listed with their top five spans, click
  to freeze a frame); Entities (total, archetypes, top 20 components); Memory (subsystems, owners, top GPU, asset
  types); Compare (§ 4.4). **Open**, **Set A** and **Set B** read `.rprof.json` files. The panel reads its source once
  per repaint inside one `profiler_panel` span. Agent twins: `editor.profiler_state`, `editor.profiler_source { kind,
  address?, token? }`, `editor.profiler_capture_slot { slot, path? }`.

### 4.4 Comparing captures (ADR-9740)

`regia_telemetry::profile_compare::compare(a, b)` is a pure function next to `ProfileCapture`: spans are matched by
their path from the root; each row holds the inclusive and self ms of both captures and `b - a`, with `presence`
`both`, `only_a` or `only_b`. Rows sort by the absolute inclusive change, then the absolute self change, then the path;
GPU passes by the absolute change, then the name. Every number is rounded to the microsecond (and `-0` to `0`), so one
pair of captures gives byte-identical JSON. Agent: `profiler.compare { a, b, top? }` (runtime-safe, read-only). The
editor's Compare tab lists the rows and colors the flame view of B by the inclusive change (grey unchanged, red slower,
green faster, scaled by the largest change).

### 4.5 Multi-frame timeline, range timer table and span search (ADR-14888)

- **Multi-frame history and memory bound:** `FrameProfiler` retains up to `HISTORY_FRAMES` (300) timeline frames of at
  most `MAX_TIMELINE_SPANS_PER_FRAME` (8,192) spans each (40 bytes per internal span record on 64-bit targets; measured
  98.30 MB payload / 98.70 MB retained capacity at the cap, strictly under the 118 MB budget, with `end_frame` capping
  buffer capacity growth at `MAX_TIMELINE_SPANS_PER_FRAME` and `FrameProfiler::timeline_memory_stats` reporting live and
  capacity bytes). `timeline_frames_window` and
  `timeline_frames_range` snapshot up to 300 retained frames under a single frame-state lock acquisition, and both
  `profiler.timeline` and `editor.profiler_timeline` accept `frames` in 1–300 (default 1).
- **Range timer table (`regia_telemetry::range_analysis::compute_range_table`):** aggregates every span intersecting a
  `TimeRange` on a `TimelineStrip` into one row per span name (or `(thread, name)` when grouped by thread) with count,
  inclusive total, direct-child exclusive total (subtracting only depth `d + 1` direct children on the same thread so
  recursive names count every instance without double-subtracting), min, max, mean, deterministic lower-middle median
  (`sorted[(n - 1) / 2]`), and longest/shortest `SpanRef` instances, all rounded to microseconds. Supports per-instance
  aggregation (optional `clip_to_range` trimming boundary-crossing spans) and per-frame aggregation (summing instances
  per intersecting whole frame, optional `include_empty_frames`), sorting by any column, substring filtering, and
  grouping (`flat`, `thread`, `category`, `count_decade`). Ranges touching evicted frames are clamped and flagged with
  `clipped: true`.
- **Span search (`search_spans`, `step_search`):** matches span names by case-insensitive substring by default (with
  `exact` and `case_sensitive` toggles) combined with optional `thread`, `min_ms`, `max_ms`, and time-range filters,
  ordered by start time. Stepping supports `next`, `prev`, `first`, and `last` (`next` from no selection picks earliest,
  `prev` picks latest; wrapping at ends is opt-in).
- **Shared model and editor state:** `profiler.range_table` and `profiler.find` in `regia_agent`, together with
  `editor.profiler_range_table`, `editor.profiler_select`, and `editor.profiler_find` in `regia_editor::profiler_range`,
  all invoke the same `regia_telemetry::range_analysis` functions. In the editor, `RangeTableWorker` computes ranges
  over 100 frames off the UI thread while keeping the last completed table visible with a busy flag, and
  `thread_strip_layout_clamped` adds compact/normal/full per-thread depth clamping.

The Timeline tab draws the retained strip as a frame strip above the per-thread bars. A drag on the frame strip sets the time range that fills the range timer table; a click selects one frame and Shift-click extends the frame range. The table lists each span with count, inclusive and exclusive totals, min, max, mean and median, and it is virtualized. Sorting, grouping, per-instance or per-frame aggregation, and a name filter use the same options as `editor.profiler_range_table`. Search steps matches with next and previous, optional wrap, and the same query as `editor.profiler_find`. Colors and sizes come from theme tokens. Range, zoom, search and highlight are view state and stay off the undo stack. GPU queue rows are not drawn on this tab until the strip carries GPU timings.

### 4.6 Task dependency view (ADR-15118)

One captured timeline frame can be read as a task graph (`regia_editor::task_graph`). The build does not change `FrameProfiler` or the per-span record. Nodes are the frame's spans. A node's id is the profiler's thread index and the span's position in that thread's span list. `max_nodes` defaults to 2,000 and is at most `MAX_TIMELINE_SPANS_PER_FRAME` (8,192). Spans past the cap are dropped in thread-index order, then span order, and the result sets `truncated`.

- **contains:** on one thread, the open span of greatest depth still below this span. The parent stack drops spans that have already ended and spans at a depth greater than or equal to this span. A `contains` link is shown and is not a critical-path edge.
- **follows:** on the same thread, the latest-ending other span whose end is at or before this span's start and that is not a `contains` ancestor. Ties take the higher span index. A `follows` link is a happens-before edge. When two spans each end at the other's start (two zero-length spans at one timestamp), only the edge from the lower span index to the higher one is kept, so the pair is not a cycle.
- **waits:** a caller-supplied predecessor, at most 8,192 of them. The edge runs from the predecessor to the successor. It is a path edge only when the predecessor's end is at or before the successor's start. An overlapping or backward wait is still shown. A wait whose endpoint was truncated is skipped. A wait that names an id absent from the frame is refused by `editor.profiler_task_graph` (`profiler_bad_waits`).

The critical path is the longest path on the DAG of `follows` edges plus time-eligible `waits`. Each node's weight is its exclusive duration: inclusive time minus the inclusive times of its direct `contains` children, saturating at 0 when those children overlap. The path uses `petgraph`'s topological sort. Ties prefer the higher weight, then fewer nodes, then the smaller node index. If an edge must be dropped to break a cycle, the dropped edge is a depth-first back edge, `cycle` is set, `critical_path` is empty, and the other links are still returned. An edge that does not close a cycle stays, including for layout ranks. `cycle` is a result flag, not a refused call.

Per-core scheduling is an input, not a recording. A core run is a core index, a thread index, and a start and end. At most 8,192 runs are accepted. Runs are ordered by core, start, thread, then end. A context switch is two consecutive runs on the same core with different threads, stamped at the later start (overlapping runs included). A span's core is the run of that span's thread with the largest overlap; ties take the lower core index. A zero-length touch is not an overlap. A span with no overlap has a null core. With no runs, `schedule_recorded` is false, switches are empty, and no core is inferred. A run whose end is before its start is refused (`profiler_bad_core_runs`).

Layout assigns an integer layer and order, not pixels. The layer is the earliest feasible rank on the dependency DAG (`follows` plus time-eligible waits), not on containment. Crossing reduction keeps the better of a barycenter sweep and a median sweep, then adjacent transposition while it reduces crossings. The median of four or more neighbor positions is rust-sugiyama 0.4.0's weighted central pair. Dummy vertices for edges that skip a layer stay internal. `order` is dense among the real nodes of a layer. When the edge list the transposition walks is longer than 4,096, transposition is skipped and the sweep order stands.

`editor.profiler_task_graph` is read-only. It does not move the Timeline tab's held frame and does not poll a process source. Edit and play read the in-process profiler. A process or dev-build source answers from a timeline snapshot the panel already holds, or `profiler_no_timeline` when none is held. `frame` absent reads the newest in-process frame, or the held snapshot. `max_nodes` outside 1..=8192 is `profiler_bad_max_nodes`. A missing frame is `profiler_bad_frame`. The build runs under the `profiler_task_graph` tracing span. The call does not edit a document, so it stays off the undo stack.

The Timeline tab draws this graph for the frame it is showing (`regia_editor::profiler_task_graph_ui`, ADR-15124). When several frames share the axis, the drawing uses the combined frame record. Four toggles hide `contains`, `follows` or `waits`, or keep only the longest chain. The link list, the layer canvas and the per-core rows are virtualized. Arrow keys move the selection while a link row has focus. Down on the last row stays there. An index past the end is not a row: Up lands on the last row and Down on the first. Colors come from theme tokens: the critical path uses `accents.active`, a `follows` link uses `widgets.link`, a `contains` link uses `muted`, a `waits` link uses `accents.select`, and a context-switch mark uses `accents.alert`. Surfaces use `panel`, `well` and `text`, and strokes use the focus-ring width. Row height and column width come from `interact_size`, so interface scale applies. The toggles and the selection are view state and stay off the undo stack. The tab does not record waits or core runs. With no core runs it shows that no core schedule was recorded for the frame. The paint sits in the `profiler_task_graph_paint` span and rebuilds the graph only when the frame, the waits or the core runs change.

### 4.7 Caller and callee trees, and capture management (ADR-15117)

Selecting a span in the range table shows who called it and what it called, aggregated over the active range. `regia_telemetry::call_tree::compute_call_trees` walks the same parent stack as the range table's direct-child exclusive time: spans on one thread sorted by start, then depth, then end; the parent is the open span whose depth is one less and whose interval contains the child's start. Callers are inverted from that chain. A caller's inclusive time is the selected span's time attributed through that caller, not the caller's own duration. Callee inclusive time is the callee's own duration. Exclusive time is inclusive minus the direct children's inclusive time, computed in nanoseconds before microsecond rounding. Children sort by inclusive time, then by name. Recursive names stay finite: each recorded instance is visited once and the walk stops at `depth` (1–32, default 8). Instances outside the range are dropped. A caller that starts before the range still counts when the selected instance intersects the range. `clip_to_range` trims each counted duration to the overlap. The same function backs `profiler.call_trees` and `editor.profiler_call_trees`. The trees are cached on the panel for the highlighted span, the range, the thread filter and the strip, so a steady repaint does not recompute them. Highlight, range and the cache are view state and stay off the undo stack.

The Profiler's capture menu manages `.rprof.json` files under the project's `captures/` directory. It does not change the frozen `profile-capture` document. Bookmarks and screenshots are markers on the frame strip (view state, off the undo stack), not fields of the capture file. A screenshot writes `captures/shots/<name>.png` and a marker at the selected time; with no presented frame the file is an 8×8 solid PNG so the marker still has a file. Snapshot while recording writes a capture and leaves timeline recording on. The menu lists recent captures (at most 50 names, refreshed when the menu opens or when list is asked, not every frame). Rename and delete are one file-only command each on the editor's global undo stack: they restore the previous bytes and path and do not mark the level dirty. After recording stops, the menu offers open and reveal for the capture written last. Reveal with `launch` false returns the path and does not open a file browser. Paths must stay inside `captures/` (screenshots inside `captures/shots/`); `..`, a non-capture suffix, and a symlink that leaves that directory are refused.

### 4.8 CSV export and log tab counts (ADR-15116)

Frame history, the range timer table, the charted monitors, the GPU resource list, and the timeline spans inside the selected range each have an Export CSV control. Ctrl+S exports the focused table when the pointer is inside it and no text field is focused. The file is RFC 4180: a header row, CRLF line endings, a `.` decimal mark, UTF-8, one row per visible table row in the current sort. Filtered rows are left out. Timeline-span columns are thread, name, depth, start in milliseconds from the capture start, duration, and frame. A table of more than one million rows reports a size estimate and waits for confirmation before it writes. The same exports run headless through `profiler.export` and `editor.profiler_export` (`format` `csv`). `profiler.export` of `timeline_spans` keeps spans that intersect `start_ms`/`end_ms` or `frame_range`. The GPU resource list is `editor.profiler_export` only. A field that starts with `=`, `+`, `@`, tab, CR, or a `-` that is not a plain decimal is stored with a leading `'`. The write is not a document edit and stays off the undo stack. Capture files stay JSON.

The Output Log dock tab shows the warning count and the error count ingested since the tab was last read. Opening the tab, opening the log drawer, or clearing the log resets both counts. The screen reader hears the same phrase as the tab's description. `editor.log_counts` reads those counts. They are view state and stay off the undo stack.

## 5. Determinism

- Variant resolution and edit order are fixed (chain base-most first, edits in file order); derived guids come from
  the instance root guid as for every prefab entity, so the same level gives the same guids.
- Volume gizmos read the same data the renderer blends; they change no frame (off by default; gizmos are not in
  render-out unless enabled).
- Profiler data is wall-clock and therefore not deterministic; tests check structure (names, nesting, ordering,
  round trips) and use injected spans, never time budgets.

## 6. Tests and acceptance

- `regia_scene::prefab_variant::tests`: file round trip, migration from a missing version, newer refused, nil base
  and nil targets refused; a variant spawns its base with its edits and follows a base change; chain order (base-most
  first) and the instance wins; variant added children are prefab-internal, addressable, and their guids
  deterministic; cycle, missing base, self base and over-long chains are reported and leave nothing behind;
  dependents and id replacement; a variant nested in a prefab.
- `regia_render`: `PhysicalCamera` reflect round trip through a scene file (spawn → snapshot → respawn equal),
  missing `format_version` loads as v1, the fingerprint names every field; the gizmo draws box/sphere/hull edges and band
  (the `post_volume_outline` segments), nothing for `Unbound`, disabled or degenerate volumes.
- `regia_telemetry` / `regia_agent`: capture JSON round trip and newer refusal; agent methods on a world with
  injected spans; error reasons; book page names every method and reason.
- `regia_editor`: `flame_layout` geometry (children inside parents, widths ∝ time, minimum width culling);
  create/spawn/edit a variant through the content functions and agent methods.

- ADR-9740: `regia_telemetry::profile_compare` (fixture deltas, order, byte-identical JSON, rounding);
  `regia_core::profiling` (`frame_times`/`frame_spans` by index, `flame_context` filing task-pool roots);
  `regia_asset` `tests/type_memory_ledger.rs` (per-type bytes vs the `assets` ledger within 64 KiB + 2 %, tagging
  allocator); `regia_agent` `profiler.compare` and `memory.report` `assets_by_type`; `regia_editor`: the play/edit
  split, history and hitches, entity counts equal `memory.report` `ecs.entities`, capture slots,
  `tests/profiler_sources.rs` (a play-only system span shows under `pie` and not `edit`; a dedicated-server PIE child
  started by `PieProcesses` is profiled over the protocol and the panel's top spans equal the child's
  `profiler.frame`; stopping shows `disconnected`), `tests/profiler_panel_span.rs` (one source read per repaint inside
  the `profiler_panel` span).
- `regia_editor::task_graph`: containment and follows links for one frame, the longest exclusive-time
  path, a wait cycle with an empty path, a node cap, and context switches from supplied core runs
  (`task_links_for_a_frame`, `critical_path_is_the_longest_path`,
  `a_cycle_in_wait_links_is_reported_and_has_no_critical_path`, `a_core_schedule_reports_context_switches`,
  `nested_containment_is_not_the_critical_path`, `a_node_cap_drops_later_spans_and_sets_truncated`).
  `editor.profiler_task_graph` returns those links (`editor_profiler_task_graph_returns_the_frames_task_links`)
  and refuses `max_nodes` 0 (`editor_profiler_task_graph_refuses_a_bad_max_nodes`).
- `regia_editor` tests `profiler_task_graph_ui`: the Timeline task-link panel shows a frame's links, the critical path and a context switch, keyboard toggles and arrow selection, at 100% and 200%, and a long list builds only the visible rows (`the_profiler_shows_task_links_for_a_frame`).

- ADR-15117: `regia_telemetry::call_tree` (callers and callees of one span, range filter, depth cap, recursion);
  `profiler.call_trees` refuses a missing span; `editor.profiler_call_trees` matches an opened capture;
  `editor.profiler_capture_menu` snapshots while recording stays on, stores bookmark and screenshot markers,
  lists, renames and deletes with file-only undo, and reveals without launching a file browser;
  `tests/profiler_timeline_ui` shows Callers and Callees after a span row is selected.

No golden images are added or changed.

## 7. Platforms

All code is platform-independent Rust. Linux, Windows and Android aarch64 build the runtime parts (`regia_scene`,
`regia_render`, `regia_telemetry`, `regia_agent`); the editor parts are desktop-only as always. The capture path is
project-relative; on Android `profiler.capture` writes under the app's writable data dir passed by the host (a
relative path is refused when no project root is known: `no_project_root`).

## 8. Performance budget

- Variant instantiation: one library lookup per chain step plus the edits; no per-frame cost.
- Gizmo overlay: off by default (its system does not run); on, O(volumes) line segments.
- Profiler: flame capture off by default; on, one record (the span's ancestor names) per span exit, capped at 65,536 per frame. The
  editor panel builds its layout once per repaint from at most 300 frames; `profiler.frame` caps the tree at a depth
  (default 8) and 2,000 nodes. Per-asset-type bytes, entity counts and the history are computed only when the panel
  or an agent asks (no per-frame cost); a process source costs one worker thread and four small requests per second
  on the profiled process.
- Task graph: built on demand for one frame, at most 8,192 spans, under the `profiler_task_graph` span. It does
  not scan the project and it does not run on the editor's per-frame tick. The panel paint is the
  `profiler_task_graph_paint` span. The link list, the layer canvas and the context-switch list build only
  the scroll window. The canvas draws a node only when it intersects the clip, and a link only when both ends
  were drawn, including when the frame is past 64 nodes.

## 9. Out of scope

Each row below is parked under O-SPECOUT (ADR-10625) unless it names a lane or says it is built:

- Prefab-edit mode for variants (editing a variant visually and diffing against the base): `enter_prefab_edit`
  refuses a `.variant.ron`; variant edits are authored through `create_prefab_variant` (from an instance) and
  `set_variant_override`.
- Lens-effect overrides by volumes (spec 30 § 8). Per-volume LUT blending and convex-hull volumes landed with
  post-volume v3 (spec 30 § 10).
- GPU timestamps per draw or per material. Capture comparison is built (§ 4.4, ADR-9740).
- **As built (ADR-7325)**: the per-thread timeline that ADR-9740 deferred. `FrameProfiler::set_timeline_enabled` (off
  by default; off, a span exit does no timeline work) records each exit's thread, name, start, end and depth into a
  reused per-thread buffer, at most 8,192 spans a frame (the rest counted as `dropped`), folded into the 300-frame
  history by `end_frame` (which now reuses its buffers: a warmed-up frame allocates nothing). `profile-capture` v2
  carries the window's timeline (`docs/formats/profile-capture-v2.md`; v0 and v1 read as v2 with none;
  `regia upgrade-project` re-writes them). Agent surface: `profiler.set_capture { timeline }`,
  `profiler.timeline { frame?, frames?, threads?, max_spans? }` (`timeline_off` while off), `profiler.capture { timeline? }`,
  `editor.profiler_timeline`. The panel's Timeline tab reads every source over the same paths as the other tabs (a
  process source's worker polls `profiler.timeline` only while the tab is shown); its geometry is the pure
  `thread_timeline_layout`; sub-pixel bars of a row merge into one bar with their count and the layout is cached by
  (data revision, view), shared with the `.regiatrace` view (`timeline_geometry`). **As built (ADR-7409)**: the
  multi-frame strip — a frame count of 1 to 8 (default 1) lays N consecutive retained frames on one time axis
  (`regia_telemetry::profile_capture::timeline_strip`): a boundary line and the frame number at each frame start,
  zoom and pan across the whole strip, ◀ ▶ step by one frame, a hover names the frame, and both timeline methods
  (`profiler.timeline`, `editor.profiler_timeline`) take `frames` and answer each frame with its start offset.
  ECS systems past `MAX_SYSTEMS` (ADR-7409) keep their own interned name in the timeline and flame records and are
  timed by name in the frame table; only the aggregated per-slot counters stay capped, and `profiler.frame` reports
  `systems_over_cap`. **As built (ADR-7849)**: a process or dev-build source's History tab holds every frame of the
  process, not one sample per poll — `profiler.frame { since_frame }` answers every retained frame from a frame-number
  cursor (`frame_times` rows with the wall time and the five costliest spans, plus `newest_frame`; a newest frame
  behind the cursor means the process restarted and the cursor starts again at 0); its Entities tab ranks component
  types like an in-process source (`profiler.frame { entities }`, counted by the same function,
  `regia_agent::profiler::entity_counts`); and freezing a history frame (the click or `editor.profiler_freeze`) stops
  the history's intake until it is unfrozen, so the frozen index and the hitch rows keep naming the same frames.
  `editor.profiler_timeline { frame }` holds the Timeline tab on a frame (the click's twin; ADR-7409). Not built:
  nothing of § 4 remains.

## 10. Ranked causes and estimated savings (ADR-16385)

Status: proposed, not built. Lane PROFADVISE.

**Problem.** `profiler.frame` lists the costliest spans and passes, and `play.hitch_report` says whether a frame is
CPU or GPU bound and where its spikes are. An agent still has to turn those numbers into "what to change", and agents
guess badly at that: they cut the largest number, not the one that can shrink. This section adds a method that ranks
likely causes, each with the evidence it read, a suggested change and an estimated saving, and can measure the saving
when the change is a setting.

**Method.** `profiler.advise { frames?: 240, target_ms?: 16.67, top?: 8, verify?: false, verify_frames?: 240 }`
(read permission; `verify: true` needs edit permission because it changes settings for the duration of the check):

```json
{"frames": 240, "frame_ms": {"p50": 21.4, "p95": 27.9}, "target_ms": 16.67, "bound": "gpu",
 "causes": [
   {"rank": 1, "id": "gpu_pass_resolution", "area": "render",
    "evidence": {"pass": "ssgi", "ms_mean": 5.1, "share": 0.24},
    "text": "SSGI costs 5.1 ms of a 21.4 ms GPU-bound frame and scales with pixel count",
    "change": {"method": "settings.set", "params": {"key": "<ssgi resolution key>", "value": "half"}},
    "saving_ms": {"low": 2.6, "high": 3.8}, "estimate": "modeled", "confidence": "medium"},
   {"rank": 2, "id": "pipeline_create_in_frame", "area": "render",
    "evidence": {"spikes": 3, "ms_max": 41.0},
    "text": "3 frames created pipelines during play; each spiked by up to 41 ms",
    "change": {"doc": "book/agents/hitches.md#pipeline-creates"},
    "saving_ms": {"low": 0.0, "high": 0.0}, "spike_ms": 41.0, "estimate": "modeled", "confidence": "high"}
 ],
 "unexplained_ms": 6.2, "notes": []}
```

`change` is an agent call the caller may make, normally `settings.set` on the settings registry; the key in the
example is a placeholder, and each rule names the real keys it suggests. A cause with no single call to suggest links
the guide section instead (`change.doc`).

**Rules.** Causes come from a fixed rule table in `regia_agent::profiler::advise`. Each rule reads only data the
profiler already has (§ 4.1, the hitch report, `memory.report`, ECS counts) and states its saving model:

| Rule | Reads | Saving model |
|---|---|---|
| `gpu_pass_resolution` | a pass that scales with pixels, GPU bound | pass ms × (1 − scale²) for the next lower quality step's resolution scale; low/high from the measured pass-to-pixel slope across frames when it varies, else ±25 % |
| `gpu_feature_off` | an optional pass (a post effect, a GI or reflection pass) | up to the pass's mean ms (high); low = 50 % of it, since removing a pass can move cost elsewhere |
| `shadow_cascades` | shadow passes, cascade count | the farthest cascade's share of the shadow pass when per-cascade timing exists; otherwise no estimate (`confidence: low`, no `saving_ms`) |
| `pipeline_create_in_frame` | hitch report pipeline creates | no steady saving; reports `spike_ms` instead |
| `cpu_span_per_entity` | a span whose time tracks an entity count across frames (correlation ≥ 0.8) | per-entity ms × the count above a stated budget |
| `cpu_main_thread_wait` | main-thread wait spans in a CPU-bound frame | the wait's mean ms as high, 0 as low (the work behind it may not move) |
| `present_bound` | `bound: present` | none: says the frame waits on vsync or the swapchain and that no engine change will show a saving |

A rule that cannot model a saving says so (`saving_ms` absent) and is ranked after the modeled ones. Ranking is by
`saving_ms.high` when the frame is above `target_ms`, and causes whose `area` is not the bound side (`cpu` causes in
a GPU-bound frame) are listed with `confidence: low`. `unexplained_ms` is the frame time no rule claimed. Rule ids are
Regia's own and are listed on the guide page; adding a rule is a minor change, removing one needs an ADR.

**Measured saving.** With `verify: true`, the method takes the top causes whose `change` is a settings call (at most
three), and for each: records `verify_frames` frames, applies the change, waits 30 frames, records again, reverts, and
reports `measured_ms` and `estimate: "measured"`. The runs are on the same device in the same process, so the
comparison is same-card. Frames recorded during a shader compile or a level stream are dropped. A change the settings
registry cannot revert exactly is never applied (`verify_skipped: "not_revertible"`). Measured numbers carry the frame
p50 before and after so an agent can see the noise.

**Error codes.** `profiler_no_frames` (fewer than 30 frames recorded), `profiler_advise_bad_params`,
`profiler_verify_busy` (another verify is running).

**Frozen format impact.** None. `profile-capture` v2 is unchanged; `profiler.advise` reads a capture only through the
in-memory profiler. A later change may add `advise` to the capture menu; that would be a v3 question and is not part of
this section.

**Agent-guide page.** New section "What to change first" in `book/agents/profiler.md`: the rule table, how to read
`saving_ms` (an estimate, not a promise), when to use `verify`, and a worked example; COVERAGE rows for the method and
each result key.

**Tests and acceptance.**

1. Unit: each rule on a synthetic history fires on its planted pattern and stays silent on a flat history.
2. Fixture: a sample with a planted 3 ms CPU system per 1,000 entities ranks `cpu_span_per_entity` first with a
   `saving_ms` range containing the planted cost.
3. GPU, on the test machine 5080: the forest scene at 1440p, GPU bound, ranks a resolution-scaled pass first; `verify:
   true` reports a `measured_ms` inside the modeled range or the contributor records the miss and widens the model in its
   ADR. The same run on a second card (the a test machine, once free for Regia lanes) is recorded, not gated.
4. Present bound: a vsync-locked light scene reports `present_bound` and no modeled saving.
5. Agent protocol: on a running sample, `profiler.advise` returns ranked causes; `verify: true` leaves every setting as
   it was (settings snapshot before and after compare equal).
6. Bench task (spec 23, "Agent benchmark v2"): an optimization task passes when the agent brings a fixture below
   `target_ms` without failing its visual check.

**Effort.** One lane, 6–9 h calendar on one work sessions, plus the test machine 5080 runs (1–2 h of card time through
`rig-slot.sh`): rule table 3 h, verify loop 2 h, tests and the guide section 2 h, build waits and card runs.
