# Profiler (agents)

The frame profiler records how long each `tracing` span takes per frame (fed by the logging layer; `DefaultPlugins`
installs it). With call-tree capture on, it also records which span ran inside which, and builds a flame graph: the
per-frame mean time of every span position over a window of frames. The main view's GPU pass times come from the
renderer when the device has timestamp queries and GPU timing is on. Design:
`docs/specs/83-prefab-profiler-volumes.md` § 4 (ADR-2323, ADR-9740). With the timeline on, it also records each
span's thread, start, end and nesting depth: [the per-thread timeline](#the-per-thread-timeline) (ADR-7325). The editor shows the same data in the Profiler
window (View → Profiler), writes captures with its Capture button, and reads other processes over this protocol
(see [The editor's Profiler window](#the-editors-profiler-window)).

## Methods

| Method | Permission | What it does |
|---|---|---|
| `profiler.set_capture { flame?, timeline? }` | edit_scene | Turns call-tree capture (`flame`) and the per-thread timeline (`timeline`) on (`true`) or off; at least one is required. Both off by default: each costs one record per span exit while on (at most 65,536 call-tree edges and 8,192 timeline spans per frame). |
| `profiler.frame { frames?, depth?, max_nodes?, since_frame?, entities?, format? }` | read | The CPU call tree over the newest `frames` (1–300, default 60), cut at `depth` (1–32, default 8) and `max_nodes` (1–5000, default 2000), the ten costliest spans, the GPU passes, and the ECS system counts (`systems` interned, `systems_over_cap` past the 2,048-slot cap). `since_frame` (a frame number) adds `frame_times`, every retained frame from that number on, so a poller sees every frame; `entities` (1–200) adds the ECS counts with that many component types ranked. Optional `format: "csv"` adds the frame-history table as inline CSV without writing a file (ADR-15790). |
| `profiler.capture { path, frames?, depth?, max_nodes?, timeline? }` | edit scene | Writes the same data as a capture file (below) to `path`, relative to the asset server's project root and ending in `.rprof.json`; with `timeline` (default: when the profiler's timeline is on) the window's per-thread timeline too, at most 200,000 spans. A symlink that leaves the project is refused before the file is written. |
| `profiler.compare { a, b, top? }` | read | Compares two capture files (project-relative, `.rprof.json`): per span, matched by its path from the root, the inclusive and self ms of `a` and `b` and `b - a`, largest change first (the first `top` rows, 1–5000, default 50); GPU passes likewise. Deterministic: the same files give the same bytes. |
| `profiler.timeline { frame?, frames?, threads?, max_spans?, format? }` | read | The per-thread timeline of one retained frame (`frame`, a number from an earlier answer; default the newest): per thread its spans with start and end in ns from the frame's start and the nesting depth. `frames` (1–300, default 1) lays that many consecutive frames, ending at `frame`, on one [time axis](#the-per-thread-timeline): the spans keep their place on the axis and the `frames` list gives each frame's start offset. `threads` keeps the named threads; `max_spans` (1–100,000, default 5,000) cuts the list. Optional `format: "csv"` adds the answered spans as inline CSV without writing a file (ADR-15790). Needs the timeline on. |
| `profiler.counters { names?, since_mark?, modules?, format? }` | read | The telemetry counter listing of this process (every counter name a game reports through `regia::telemetry::counters::counter`, the engine's `core.*` counters, and how many names past the board's cap were dropped), the samples of up to 16 named counters, the marks recorded at or after mark number `since_mark` (trace marks, level loads, a host's own kinds) each with the frame it was noted on, and with `modules` one sample of the audio, physics, ui and rendering module metrics (the [module tabs](#the-editors-profiler-window)' tables). Optional `format: "csv"` adds the counter summaries as inline CSV without writing a file (ADR-15790). The editor's Profiler window polls it every fourth poll of a PIE process or a dev build (about once a second) for its Monitors, module tabs and History marks. |
| `profiler.range_table { start_ms?, end_ms?, frame_range?, frame?, frames?, mode?, include_empty_frames?, clip_to_range?, sort?, descending?, group?, filter?, threads?, limit?, format? }` | read | Aggregates spans over a multi-frame timeline range (`start_ms` / `end_ms` or inclusive `frame_range`, over up to `frames` 1–300 ending at `frame`, default all retained frames) into one row per span name with `count`, `inclusive_total_ms`, direct-child `exclusive_total_ms`, `min_ms`, `max_ms`, `mean_ms`, deterministic lower-middle `median_ms`, and `longest`/`shortest` instances. `mode` is `instance` (default, optional `clip_to_range`) or `frame` (whole intersecting frames, optional `include_empty_frames`). Supports `sort` (`name`, `count`, `inclusive`, `exclusive`, `min`, `max`, `mean`, `median`), `descending`, `group` (`flat`, `thread`, `category`, `count_decade`), `filter`, `threads`, and `limit` (1–5,000, default 200). Optional `format: "csv"` adds the returned rows as inline CSV without writing a file (ADR-15790). Uses the same pure function as the editor panel. Needs the timeline on. |
| `profiler.find { query, exact?, case_sensitive?, thread?, min_ms?, max_ms?, start_ms?, end_ms?, frame_range?, frame?, frames?, direction?, from?, wrap?, limit? }` | read | Searches spans across the multi-frame timeline by substring (`query`, case-insensitive unless `case_sensitive: true`, whole-name when `exact: true`), combining optional `thread`, `min_ms`, `max_ms`, and range (`start_ms`, `end_ms`, `frame_range`) conditions with all-of logic over up to `frames` (1–300) ending at `frame`. Steps in start-time order by `direction` (`next`, `prev`, `first`, `last`) from optional cursor `from` (`{ thread, start_ns, end_ns, depth }`) with optional `wrap` (default `false`), listing up to `limit` (1–5,000, default 50) matches. Needs the timeline on. |
| `profiler.call_trees { span, depth?, start_ms?, end_ms?, frame_range?, frame?, frames?, threads?, clip_to_range? }` | read | Caller and callee trees for span name `span` over the same multi-frame range as `profiler.range_table` (`start_ms`, `end_ms` or `frame_range`, up to `frames` 1–300 ending at `frame`). `depth` is 1–32 (default 8). `threads` keeps named threads. `clip_to_range` trims each counted duration to the overlap. A caller's inclusive time is the selected span's time attributed through that caller, not the caller's own duration. Callee inclusive time is the callee's own duration. Needs the timeline on. |
| `profiler.export { table, format?, path?, confirm?, start_ms?, end_ms?, frame_range?, frame?, frames?, mode?, include_empty_frames?, clip_to_range?, sort?, descending?, group?, filter?, threads?, names?, max_spans? }` | edit_scene | Writes one table as RFC 4180 CSV (`mutating: true`, ADR-15790). `table` is `frame_history`, `span_table`, `monitors` or `timeline_spans`. `format` defaults to `csv`; any other value is `bad_format`. `path` is a project-relative file ending in `.csv` (default `captures/profiler/<table>.csv`). `confirm` writes a table of more than 1,000,000 rows; without it the answer is an estimate and the file is not written. `span_table` takes the same range and sort arguments as `profiler.range_table`. `monitors` takes `names`. `timeline_spans` takes `frame`, `frames`, `threads`, `max_spans` (default the full retained window), and keeps spans that intersect `start_ms`/`end_ms` or `frame_range`. The file write is not a document edit. |
| `profiler.advise { frames?, target_ms?, top?, verify?, verify_frames? }` | read | Ranks likely causes from the frames the profiler already kept. See [What to change first](#what-to-change-first). `verify: true` measures up to three settings changes and needs `edit_scene`. |

Results:

- `profiler.set_capture`: `{ flame, timeline, frames_recorded }`.
- `profiler.frame`: `{ flame_enabled, timeline_enabled, frames_recorded, frames, frame_ms, nodes, truncated, systems,
  systems_over_cap, cpu: [{ name,
  inclusive_ms, self_ms, calls, children }], top: [{ name, ms }], gpu: [{ pass, ms }] }`. `cpu` lists spans most
  inclusive first (ties by name); `truncated` counts the nodes the limits left out; `top` is the flat per-span
  average (it does not need call-tree capture); `gpu` is empty without timestamps (lavapipe, or timing off).
  `systems` counts the ECS systems interned; `systems_over_cap` the distinct names past the 2,048-slot cap —
  those still appear by name in the timeline and the flame, only the per-slot counters stay capped.
  With `since_frame` the answer adds `frame_times: [{ number, ms, spans: [{ name, ms }] }]` (every retained frame
  numbered `since_frame` or later, oldest first: its wall time and five costliest spans) and `newest_frame`. A poller
  passes `0` first, then the last row's `number + 1`; a `newest_frame` behind its cursor means the process restarted
  (start again at 0). With `entities` it adds `entities: { entities, archetypes, components: [{ name, entities }], archetype_rows: [{ entities, components }] }`:
  spawned entities, archetypes and the component types held by the most entities (ties by name), counted over the
  archetype table — the same count as the editor's in-process Entities tab. `archetype_rows` lists the largest
  non-empty archetypes (at most `entities` and 20), most entities first (ties by component names), each with its sorted
  component type names; the Entities tab lists ten of them under the per-type counts, for every source (KI-ED-099).
- `profiler.capture`: `{ path, frames, nodes, truncated, gpu_passes, timeline_spans, timeline_truncated, bytes }`.
- `profiler.timeline`: `{ frame, first_frame, newest_frame, frame_ns, frame_ms, dropped, spans, truncated, frames: [{ number,
  frame_ns, start_ns, span_ns, dropped }], threads: [{ index,
  name, spans: [{ name, start_ns, end_ns, depth }] }] }`. `first_frame` and `newest_frame` bound the frame numbers
  still retained; `dropped` counts the spans past the profiler's per-frame cap; `truncated` the spans `max_spans` cut.
  With `frames` > 1 the span times are offsets on the strip's combined axis (frame k's first span starts at or after
  frame k-1's last end) and each `frames` row carries that frame's `start_ns` on it.
- `profiler.counters`: `{ names, dropped_names, series: [{ name, samples: [{ frame, value }], total }], unknown, marks:
  [{ seq, name, kind, frame, at_ns }], next_mark, newest_frame, modules? }`. `unknown` lists the asked names that never
  reported; `next_mark` is the `since_mark` of the next call (a poller passes `0` first). `frame` numbers are this
  process's frame profiler's (`newest_frame` is its newest); a process without a profiler answers `null` frames.
  `modules` is `{ audio, physics, ui, rendering }`, each `{ <metric key>: value | null }` keyed like
  `editor.profiler_modules`' `metrics`, so a reader with more or fewer metrics still maps them.
- `profiler.compare`: `{ frame_ms_a, frame_ms_b, frame_ms_delta, total_spans, spans: [{ path, inclusive_a,
  inclusive_b, inclusive_delta, self_a, self_b, self_delta, calls_a, calls_b, presence }], gpu: [{ pass, ms_a, ms_b,
  delta }] }`. `path` is the list of span names from the root; `presence` is `both`, `only_a` (the span went away) or
  `only_b` (it is new). Rows sort by the absolute inclusive change, then the absolute self change, then the path; every
  number is rounded to the microsecond. The diff is `regia_telemetry::profile_compare::compare`, a pure function.
- `profiler.range_table`: `{ first_frame, newest_frame, strip_frames, strip_duration_ms, range_ns, range_ms, clipped,
  mode, include_empty_frames, clip_to_range, sort, descending, group, frames_in_range, total_spans_in_range,
  total_rows, rows: [{ name, group, threads, count, frames_present, inclusive_total_ms, exclusive_total_ms, min_ms,
  max_ms, mean_ms, median_ms, longest, shortest }] }`. `clipped` is `true` when the requested range extended past
  retained history; `median_ms` uses the deterministic lower middle for even counts; `exclusive_total_ms` subtracts
  direct children only.
- `profiler.find`: `{ query, total, index, label, wrapped, match, matches }`. `label` is `"k of n"` (1-based) when a
  match is selected or `"0 of n"` when none is selected; `match` is `null` when no span matches or stepping past an
  end with `wrap: false`.
- `profiler.call_trees`: `{ first_frame, newest_frame, strip_frames, clipped, span, depth, range_ns, callers, callees }`.
  `callers` and `callees` are trees `{ name, count, inclusive_ms, exclusive_ms, children }`. Children are most
  inclusive first, then by name. `clipped` is `true` when a frame range extended past retained history. `range_ns`
  is `[start, end]` on the strip axis. Compare names and counts, not exact milliseconds.
- `profiler.export`: `{ table, rows, csv?, path?, confirm_required?, estimate_bytes? }` (`edit_scene`, mutating; ADR-15790). `rows` is the number of CSV
  data rows. `csv` is the file text when the table is under the confirm threshold. A larger table sets
  `confirm_required` and `estimate_bytes` and omits `csv` until `confirm` is true, and then writes the file without
  inlining the text. `profiler.frame`, `profiler.timeline`, `profiler.counters` and `profiler.range_table` stay
  `read` (`mutating: false`), accept optional `format: "csv"` for inline CSV only (no `path`, no `confirm`, no file
  write), keep their JSON fields, and do not replace an existing `rows` array (`csv_rows` is added instead); call
  `profiler.export` to write a file. `timeline_spans` keeps spans that intersect `start_ms`/`end_ms`
  or `frame_range` (absent bounds use the start of the strip and its end). The editor export uses the panel's
  selected range and visible threads. A cell whose text starts with `=`, `+`, `@`, a tab, a carriage return, or
  a `-` that is not a plain decimal (`-1.250` stays a number) is stored with a leading `'`.

Times are wall clock and differ between runs: compare shapes and orders of magnitude, never exact values.

## Error reasons (`data.reason`)

| Reason | Code | When |
|---|---|---|
| `no_profiler` | F0003 | No frame profiler is installed (an app without `DefaultPlugins` and without `regia::frame_profiler()` as a layer). |
| `bad_flame` | F0002 | `flame` is missing or not a boolean. |
| `bad_frames` | F0002 | `frames` is not an integer in 1–300 (`profiler.frame`, `profiler.capture`, `profiler.timeline`, `profiler.range_table`, `profiler.find`). |
| `bad_depth` | F0002 | `depth` is not an integer in 1–32. |
| `bad_max_nodes` | F0002 | `max_nodes` is not an integer in 1–5000. |
| `bad_path` | F0002 | `path` is missing, absolute, contains `..`, or does not end in `.rprof.json`. |
| `no_project_root` | F0003 | No asset server, so no project root to write under. |
| `path_outside_project` | F0002 | `path` is lexically allowed, but a symlink resolves outside the project. Nothing is written. |
| `write_failed` | F0001 | The file could not be written. |
| `path_outside_project` | F0002 | The path escapes the project through a symlink or violates the project path rules; `data.path_reason` names the rule. |
| `golden_path_denied` | F0002 | The capture path names a protected golden directory; the shared request path resolver refuses it. |
| `bad_top` | F0002 | `profiler.compare`: `top` is not an integer in 1–5000. |
| `bad_capture` | F0002 / F0003 | `profiler.compare`: a file is not a capture (or a newer `format_version`), or cannot be read. |
| `bad_timeline` | F0002 | `timeline` is not a boolean. |
| `timeline_off` | F0003 | `profiler.timeline` while the timeline is off (or before a frame was recorded). |
| `bad_frame` | F0002 | `profiler.timeline`: `frame` is not an integer, or that frame left the history. |
| `bad_threads` | F0002 | `profiler.timeline`: `threads` is not an array of names. |
| `bad_max_spans` | F0002 | `profiler.timeline`: `max_spans` is not an integer in 1–100,000. |
| `bad_since_frame` | F0002 | `profiler.frame`: `since_frame` is not a non-negative integer. |
| `bad_entities` | F0002 | `profiler.frame`: `entities` is not an integer in 1–200. |
| `bad_names` | F0002 | `profiler.counters`: `names` is not an array of at most 16 counter names. |
| `bad_since_mark` | F0002 | `profiler.counters`: `since_mark` is not a non-negative integer. |
| `bad_modules` | F0002 | `profiler.counters`: `modules` is not a boolean. |
| `bad_range` | F0002 | `profiler.range_table` or `profiler.find`: `frame_range`, `start_ms`, `end_ms`, `min_ms` or `max_ms` is invalid. |
| `bad_mode` | F0002 | `profiler.range_table`: `mode` is not `instance` or `frame`. |
| `bad_sort` | F0002 | `profiler.range_table`: `sort` is not one of `name`, `count`, `inclusive`, `exclusive`, `min`, `max`, `mean` or `median`. |
| `bad_group` | F0002 | `profiler.range_table`: `group` is not `flat`, `thread`, `category` or `count_decade`. |
| `bad_limit` | F0002 | `profiler.range_table` or `profiler.find`: `limit` is not an integer in 1–5,000. |
| `bad_query` | F0002 | `profiler.find`: `query` is missing or empty. |
| `bad_direction` | F0002 | `profiler.find`: `direction` is not `next`, `prev`, `first` or `last`. |
| `bad_from` | F0002 | `profiler.find`: `from` is missing `thread`, `start_ns`, `end_ns` or `depth`. |
| `bad_span` | F0002 | `profiler.call_trees`: `span` is missing, empty or only whitespace. |
| `bad_call_depth` | F0002 | `profiler.call_trees`: `depth` is not an integer in 1–32. |
| `bad_format` | F0002 | `format` is not `csv` (`profiler.export`, or `format` on `profiler.frame`, `profiler.timeline`, `profiler.counters`, `profiler.range_table`). |
| `bad_table` | F0002 | `profiler.export`: `table` is missing, or not `frame_history`, `span_table`, `monitors` or `timeline_spans`. |

The stable protocol codes are `F0001` (internal write failure), `F0002` (invalid parameters),
and `F0003` (missing profiler or project root). The dispatcher's limit check (`frames` in 1..=300)
rejects an out-of-range frame window with `F0002` before the handler runs, so the answer is the same
with or without an installed profiler and carries the `limit` it broke (the handler's `bad_frames`
reason applies only when `frames` is not a number):

```json
{"jsonrpc":"2.0","id":7,"method":"profiler.frame","params":{"frames":0}}
→ {"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"`frames` must be in 1..=300 (got 0)","data":{"code":"F0002","hint":"agent.schema lists each method's params and limits","limit":{"kind":"range","max":300.0,"min":1.0,"param":"frames"}}}}
```

## The capture file (`profile-capture` v2, `.rprof.json`)

```json
{
  "format_version": 2,
  "frames": 60,
  "frame_ms": 8.1,
  "cpu": [{ "name": "render", "inclusive_ms": 6.0, "self_ms": 1.0, "calls": 1.0, "children": [] }],
  "truncated": 0,
  "gpu": [{ "pass": "shadows", "ms": 0.9 }],
  "folded": "render 1.0\n",
  "timeline": [{ "number": 41, "frame_ns": 8100000, "dropped": 0, "threads": [
    { "index": 0, "name": "main", "spans": [{ "name": "render", "start_ns": 100000, "end_ns": 6100000, "depth": 0 }] }
  ] }],
  "timeline_truncated": 0
}
```

`folded` is the tree as folded stacks (`a;b;c <self ms>` per line) for flame-graph tools. `timeline` (v2, ADR-7325)
is the per-thread timeline of the captured frames, empty when the timeline was off. A file without `format_version`
(v0) or at v1 reads as v2 with no timeline; a newer one is refused; `regia upgrade-project` re-writes v0 and v1 files
at v2. Captures are diagnostics: the engine never loads them. Format page: `docs/formats/profile-capture-v2.md`.

## The per-thread timeline

`profiler.set_capture { timeline: true }` makes every span exit append its thread, name, start, end and depth to a
buffer of its own thread (reused frame to frame, so a warmed-up frame allocates nothing), up to 8,192 spans a frame
over all threads; later exits that frame are counted in `dropped`. The profiler folds the buffers into its 300-frame
history at the end of each frame. Depth counts the recorded spans open around a span on the same thread (bevy's
scheduling spans are not recorded; an ECS system span is, named by its system). Off, a span exit does no timeline
work. A full history at the cap holds about 118 MB, so leave it off when not looking.

```json
{"method":"profiler.set_capture","params":{"timeline":true}}
{"method":"play.step","params":{"frames":2}}
{"method":"profiler.timeline","params":{"threads":["main"],"max_spans":200}}
{"method":"profiler.set_capture","params":{"timeline":false}}
```

### The multi-frame strip

`profiler.timeline { frames: N }` (1–300) answers N consecutive retained frames — the strip ends at
`frame` (or the newest) and reaches back N−1 frames further — laid on **one** time axis: each
frame's spans are shifted past the extents of the frames before it, so frame k's first span
starts at or after frame k-1's last end, and threads of the same name share their rows across
frames. Each `frames` row carries that frame's number and `start_ns` on the axis; the editor's
Timeline tab draws a boundary line and the frame number at each start and names the frame a
hovered bar belongs to (`editor.profiler_timeline { frames }` answers the same layout).

```json
{"method":"profiler.timeline","params":{"frames":4,"max_spans":20000}}
```

### Timeline range table and search

The Timeline tab draws a frame strip for the retained frames, a virtualized range timer table, and a span search. Drag the strip to fill the table; click one frame, or Shift-click to extend the frame run. The table lists every span in the range with count, inclusive and exclusive totals, min, max, mean and median. Sorting, grouping, per-instance or per-frame aggregation, and the name filter use the same options as `editor.profiler_range_table`. Search uses the same query as `editor.profiler_find`, with next and previous and optional wrap. A minimum or maximum of `0` in the duration fields means that bound is unset. Range, zoom, search and highlight are view state and stay off the undo stack. `editor.profiler_range_table`, `editor.profiler_select` and `editor.profiler_find` return the same rows and matches the tab shows.

ECS systems past the frame profiler's 2,048-slot cap (`MAX_SYSTEMS`) are not lost either: each
keeps its own name in the timeline and the flame records and is timed by name in the frame
table, only the aggregated per-slot counters stay capped — `profiler.frame`'s `systems_over_cap`
counts them.

## Example: where does a frame go

Workflow: enable call-tree capture, step a fixed number of frames, inspect the bounded summary,
save a project-relative capture, then turn capture off.

```json
{"method":"profiler.set_capture","params":{"flame":true}}
{"method":"play.step","params":{"frames":60}}
{"method":"profiler.frame","params":{"frames":60,"depth":4}}
{"method":"profiler.capture","params":{"path":"captures/before.rprof.json"}}
{"method":"profiler.set_capture","params":{"flame":false}}
```

The stock editor installs the same process profiler in its minimal edit app and logging
layer, including `--headless --no-gpu`. CPU flame capture does not require a renderer.

## The editor's Profiler window

The window (View → Profiler) has a **Source** picker, a Capture / Open / Set A / Set B row, six tabs, and six more
(Audio, Physics, UI, Rendering, Monitors, Loads; ADR-8141). Its agent
twins are editor methods (they need the editor; a game has the `profiler.*` methods above):

| Method | Permission | What it does |
|---|---|---|
| `editor.profiler_state { top? }` | read | What the window shows for its source: `{ source: { kind, label, address, process }, status, message, frame_ms, frames, top: [{ name, ms }], cpu, gpu: [{ pass, ms }], history: { frames, median_ms, hitch_threshold_ms, hitches: [{ index, ms, spans }] }, frozen, entities: { entities, archetypes, components: [{ name, entities }], archetype_rows: [{ entities, components }] }, memory: { subsystems, owners, top_gpu, assets_by_type, heap, gpu }, opened, compare: { a, b } }`. `top` 1–200, default 10. |
| `editor.profiler_source { kind, address?, token? }` | edit_scene | Chooses the source; answers like `editor.profiler_state`. |
| `editor.profiler_capture_slot { slot, path? }` | edit_scene | Opens a `.rprof.json` (project-relative or absolute) into `view` (shown instead of the live tree), `a` or `b` (the Compare sides); no `path` clears the slot. Answers `{ view, a, b, diff }`, `diff` as `profiler.compare` when both sides are set. |
| `editor.profiler_timeline { frame?, frames?, zoom?, pan?, width?, max_bars? }` | edit_scene | The Timeline tab for its source, laid out in a view (default the tab's own; `zoom` 1–10,000, `pan` 0–1, `width` in points): `{ status, held, frame, frame_ms, dropped, spans, visible_spans, window_ns, frames: [{ number, frame_ns, start_ns, span_ns, dropped }], threads: [{ name, first_row, rows }], rects, merged_rects, bars: [{ label, thread, row, depth, x, width, start_ns, end_ns, count }], layout_cache: { builds, hits } }`. `bars` lists the first `max_bars` (1–100,000, default 200); `held` is the frame a click holds, or null; `frame` holds one (a `frame` outside the history fails `profiler_no_timeline` and leaves the hold as it was). `frames` (1–300, default the tab's, initially 1) lays that many consecutive frames on one strip axis — the answer's `frames` list each with its start offset, the boundary the panel draws. Sub-pixel bars merge within one strip frame only, so no merged bar crosses a boundary. A frame held from a process or dev-build source is read once and stays shown after the process's 300-frame history has moved past it (KI-ED-102). |
| `editor.profiler_range_table { start_ms?, end_ms?, frame_range?, frame?, frames?, mode?, include_empty_frames?, clip_to_range?, sort?, descending?, group?, filter?, threads?, limit? }` | edit_scene | Computes the Profiler panel's range timer table for the active source (or opened capture) through `regia_telemetry::range_analysis::compute_range_table`, returning the same rows as `profiler.range_table` (`source`, `strip_frames`, `strip_duration_ms`, `range_ns`, `range_ms`, `clipped`, `mode`, `include_empty_frames`, `clip_to_range`, `sort`, `descending`, `group`, `frames_in_range`, `total_spans_in_range`, `total_rows`, `rows`). |
| `editor.profiler_select { start_ms?, end_ms?, frames?, clear_range?, clear_selection?, span?, jump?, jump_scope?, isolate?, highlight?, plot_span?, auto_fit?, follow_selection?, depth_clamp?, color_mode? }` | edit_scene | Reads or updates the Profiler timeline selection state: frame or time range (`frames`, `start_ms`, `end_ms`, `clear_range`), span selection/isolation/highlight (`clear_selection`, `isolate`, `highlight`), per-frame series overlay (`plot_span`), frame-strip toggles (`auto_fit`, `follow_selection`), depth clamping (`depth_clamp`: `compact`, `normal`, `full`), bar coloring (`color_mode`: `name`, `duration`), and jump-to-extreme (`span`, `jump`: `longest` or `shortest`, `jump_scope`: `range` or `overall`), scrolling `view` to frame the target. |
| `editor.profiler_find { query, exact?, case_sensitive?, thread?, min_ms?, max_ms?, inside_range?, direction?, wrap?, select?, frames?, limit? }` | edit_scene | Searches spans on the Profiler panel's multi-frame timeline (substring or `exact`, optional `case_sensitive`, `thread`, `min_ms`, `max_ms`, `inside_range`) and steps by `direction` (`next`, `prev`, `first`, `last`) with optional `wrap`; when `select` is true (default), selects and frames the match in `view`. |
| `editor.profiler_call_trees { span, depth?, start_ms?, end_ms?, frame_range?, frame?, frames?, threads?, clip_to_range? }` | edit_scene | Caller and callee trees for `span` on the panel's timeline or an opened capture, using the same aggregation as `profiler.call_trees`. Sets the highlighted span. `depth` is 1–32 (default 8). `start_ms`, `end_ms` and `frame_range` select the range; `frame` and `frames` choose the strip; `threads` keeps named threads; `clip_to_range` trims durations to the overlap. Answers `{ source, span, depth, range_ns, clipped, callers, callees }`. Errors: `profiler_bad_span`, `profiler_bad_call_depth`, `profiler_bad_frames`, `profiler_bad_threads`, `profiler_bad_range`, `profiler_no_timeline`. |
| `editor.profiler_capture_menu { action, path?, label?, dest?, launch? }` | edit_scene | The Profiler capture menu. `action` is `snapshot`, `bookmark`, `screenshot`, `list`, `rename`, `delete`, `open`, `reveal` or `note_stop`. `path` is `captures/<name>.rprof.json` (screenshots are `captures/shots/<name>.png`). `label` is 1–80 characters. `dest` is the new path for `rename`. `launch` defaults to false: `reveal` returns the path and does not open a file browser unless `launch` is true. Snapshot leaves recording on. Bookmarks and screenshots are frame-strip markers (view state, off the undo stack). A screenshot with no presented frame is an 8×8 solid PNG. Rename and delete are one file-only undo step each and do not mark the level dirty. List returns at most 50 recent captures. Errors: `profiler_bad_action`, `profiler_bad_path`, `profiler_bad_label`, `profiler_no_project`, `profiler_no_profiler`, `profiler_capture_exists`, `profiler_write_failed`, `profiler_reveal_failed`. |
| `editor.profiler_freeze { frame? }` | edit_scene | The History tab's freeze click: freezes history frame `frame` (an index into the shown history, as the bars and hitch rows number them) — the panel highlights the bar and shows that frame's spans, and `editor.profiler_state` reports it as `frozen`. While a frame is frozen the history takes in no new frames (the frozen index and the hitch rows keep naming the same frames); an absent `frame` unfreezes and the history resumes. Answers `{ frozen, history: { frames } }`; out of range is `profiler_bad_frame`. |
| `editor.profiler_units { percent? }` | edit_scene | The **% of frame** toggle of the Flame and Timeline tabs: `percent: true` shows span times as percent of the frame, `false` as ms; absent keeps it. Answers `{ percent, frame_ms, shares: [{ name, ms, percent }], total_percent }`: the source's top-level spans and `(outside spans)` (the rest of the frame), whose percentages sum to 100. `frame_ms` is the frame time, or the root spans' sum when larger. |
| `editor.profiler_modules { module, metric?, sample?, clear_sample? }` | edit_scene | Shows a module tab (`audio`, `physics`, `ui` or `rendering`) and answers `{ module, source, counters_error, samples, metrics: [{ key, label, source, summary: { last, min, max, avg, count } }], chart: { metric, values, points }, selected: { index, metric, value, values } \| null }` over its history (one sample per repaint for `edit` and `pie`, one per `profiler.counters` answer for `process` and `remote`; up to 300). `source` is the source kind the history was sampled from; `counters_error` is why a process refused `profiler.counters`, or null. `metric` picks the charted metric by key; `sample` (0..`samples`, oldest first) inspects that point on the chart (answering every metric's value at that sample in `selected`); `clear_sample: true` clears the inspected point. |
| `editor.profiler_monitors { add?, remove?, filter?, sample?, clear_sample? }` | edit_scene | Shows the Monitors tab: `{ source, counters: [name], dropped_names, shown: [{ name, summary, samples, total }], selected: { index, samples, values: [{ name, value, frame, sample_index }] } \| null, counters_error }`, read from this editor's counter listing for `edit` and `pie` and from the process's `profiler.counters` answers for `process` and `remote`. `add` charts a counter (at most 8; the oldest leaves), `remove` takes it off, `filter` narrows the list (case-insensitive). `sample` (0..`max_samples`, oldest first along the longest plotted series) inspects that point on the chart; `clear_sample: true` clears it. |
| `editor.profiler_loads { sort?, descending?, limit?, timeline? }` | edit_scene | Shows the Loads tab: `{ sort, descending, timeline, span_ms, recorded, dropped, uploads_applied, rows_total, rows: [{ id, path, kind, bytes, read_ms, decode_ms, upload_ms, total_ms, refs, source, ok, start_ms, end_ms, renderer_upload_ms, uploaded_at_ms }] }`, sorted by `asset`, `kind`, `size`, `read`, `decode`, `upload`, `total` (the default) or `refs`; `limit` 1–10,000 (default 100). `timeline: true` shows the timeline view and lists rows in start order, `false` the table; absent keeps the tab's view. `start_ms`, `end_ms` and `uploaded_at_ms` are ms after the earliest start (`uploaded_at_ms` is null without a renderer upload); `span_ms` is the earliest start to the latest end; `uploads_applied` counts renderer uploads added to rows. |
| `editor.profiler_marks {}` | read | The marks drawn on the History graph: `{ source, history: { frames }, marks: [{ index, kind, label, frame }] }`, `kind` `trace`, `level_load` or `hitch`, `index` into the shown history. |

Sources (`kind`):

- `edit`: the editor's own spans. Play frames run inside `pie_frame`, `pie_step` (stepping) and `pie_client_frame` (each
  client world of a several-client session), and every picture the editor draws of the play world (a viewport pane or
  the play window) runs inside `pie_render` (ADR-8594); the edit source is the tree without those subtrees, and its
  frame time is the frame minus their time.
- `pie`: those subtrees, as roots. ECS systems that a multi-threaded schedule runs on a worker thread are filed under the
  play span too: the editor sets a flame context around each play frame (`regia_core::profiling::flame_context`), and
  a root span ending on a compute task-pool thread inside it goes under it. Work on the async-compute and IO pools
  (asset imports, network polls) stays in the edit source even while a play frame runs (ADR-7427). Entity counts are
  the play world's.
- `process` (`address`: `server` or `client <k>`): a child of a separate-process PIE session
  ([PIE with several clients](pie-net.md)). Each child advertises its own endpoint in
  `build/pie/<session>/agent/server` (or `client-<k>`) through `REGIA_AGENT_DIR`; a dedicated server gets `--agent`. A
  child built without the `agent` feature never answers and stays `disconnected`.
- `remote` (`address`: `ws://127.0.0.1:<port>` or `127.0.0.1:<port>`, `token`: the app's `.regia/agent/token`): a dev
  build running on this machine. Other hosts are refused: the token never leaves the machine.

A process or remote source whose polling worker panicked while storing a poll shows `status: "disconnected"` with a
`message` starting `the profiler worker panicked` (ADR-7427), in the panel and in `editor.profiler_state`. To start a
new worker, call `editor.profiler_source` with the source (it always restarts it); in the panel, click the picker's
selected entry while its link is disconnected (ADR-7493), or press **Connect** again for a dev build.

A process or remote source is read by a worker thread: it connects with `regia_agent`'s client, turns call-tree
capture on (`profiler.set_capture`), then every 250 ms reads `profiler.frame` (the 60-frame tree, and with its
`since_frame` cursor every frame that ended since the last poll, for the history) and every fourth time
`memory.report` and the ranked entity counts (`profiler.frame { entities: 20 }`). A build older than these
parameters answers with one sample per poll and entity totals only. `status` is `connecting`, `connected` or
`disconnected` (`message` holds the error; the worker retries every second). The editor reads the worker's last
result without waiting, so a slow or dead process never holds a frame. In-process sources report `live` (`pie` reports
`no_session` while nothing plays).

Tabs:

- **Flame**: the call tree, width ∝ inclusive time, and the GPU passes; an opened capture replaces the live tree.
- **Timeline**: one frame — or a strip of up to 300 — of the per-thread timeline (ADR-7325, ADR-7409, ADR-15101): a
  block of rows per thread (named on the right), one row per nesting depth, a bar per span at its start and
  end. The **Frames** control (1–300, default 1) lays that many consecutive frames on one time axis with a
  boundary line and the frame number at each frame start; zoom and pan cover the whole strip, ◀ ▶ step it by
  one frame and a hover names the frame a bar belongs to. The wheel (or a pinch) zooms about the pointer, a
  drag pans, and a click holds the shown frame (Live follows the newest again). A double-click isolates the
  bar under the pointer. Bars narrower than a pixel next to each other merge into one bar labelled with the
  count, so a row draws at most one bar per pixel column; the layout is kept while the frame and the view are
  unchanged. Above the bars, the frame strip, range timer table and span search share
  `editor.profiler_range_table`, `editor.profiler_select` and `editor.profiler_find`. Colors come from theme
  tokens. Record
  timeline turns the in-process profiler's timeline on. `pie` shows the spans inside the play spans' time,
  `edit` the rest; a process or remote source is read by the same worker, which polls `profiler.timeline`
  only while this tab is shown (and turns the process's timeline on the first time).
- **History**: the frame times of the profiler's 300 retained frames (a process source: every frame too, read through
  `profiler.frame`'s `since_frame` cursor). A frame slower than twice the median (and at least 4 ms) is a hitch,
  listed with its five costliest spans. Click a bar or a hitch to freeze that frame and see its spans
  (`editor.profiler_freeze { frame? }` does the same from outside, and `editor.profiler_state` reports the frozen
  index). While frozen the graph takes in no new frames; **Unfreeze** resumes it.
- **Entities**: spawned entities (the same number as `memory.report` `ecs.entities`), archetypes and the 20 components
  held by the most entities. A process source shows the same ranking, from `profiler.frame { entities }` (a build
  older than that parameter: the totals only).
- **Memory**: `memory.report` of the source: every category (subsystem) with its current and peak heap and GPU bytes,
  owners and `assets_by_type`; named snapshots and their diff; allocation queries with expandable logical callstacks
  between two marks; and the GPU resource browser with previews. See
  [Memory snapshots and the GPU resource browser](#memory-snapshots-and-the-gpu-resource-browser) and
  [Allocation queries with callstacks](#allocation-queries-with-callstacks).
- **Compare**: Set A and Set B open two captures; the table lists every span's change and the flame view of B is colored
  by it (grey unchanged, red slower, green faster).
- **Audio**, **Physics**, **UI**, **Rendering** (modules, P-307): a chart of one metric over the history (the
  **Chart** buttons pick it; Tab, then Space) and a table of every metric's last, min, max and average. The values
  are counters each subsystem keeps, sampled once per repaint from the shown in-process world (the edit world, or
  the play world for `pie`). A `process` or `remote` source charts that process's modules: its worker asks
  `profiler.counters { modules: true }` every fourth poll (about once a second), one sample per answer, read from
  the process's world by the same tables; a process that refuses the method shows why under the table:

  | Module | Metric (key) | Source |
  |---|---|---|
  | Audio | `voices`, `virtual_voices` | `Audio::real_voice_count`, `virtual_voice_count` |
  | Audio | `streaming`, `starved`, `underruns` | `Audio::stream_stats()` |
  | Audio | `mix_load` (Mix time, percent of the block) | `Audio::mix_load()`: the mixer's render time for its last block over the block's play time (on a device the audio library's per-callback measurement, offline the renderer's own timing; above 100 the output underruns; nothing before the first block). ADR-10217 (5) |
  | Physics | `step_ms` | `PhysicsWorld::stats().last_step_ms` (wall time of the last rapier step) |
  | Physics | `bodies`, `contacts` | `PhysicsWorld::stats()` `bodies`, `contact_pairs` |
  | Physics | `islands` | distinct persistent islands of the dynamic bodies (rapier's island manager) |
  | Physics | `active_bodies` | `PhysicsWorld::islands.num_active_bodies()` |
  | Physics | `queries`, `query_ms` | `PhysicsWorld::query_stats()`: scene queries of the last completed frame (each query of a batch counts) and the time callers spent in them |
  | UI | `nodes` | `UiLayoutStats::nodes_walked` (the last layout run) |
  | UI | `layout_ms` | the frame profiler's `ui_layout` span in the last frame (0 when not recorded) |
  | UI | `draw_batches` | `SharedUiRenderer::batch_count` |
  | Rendering | `gpu_ms`, `passes` | `GpuTimings::frame_ms`, the timed passes (more than 0 ms) |
  | Rendering | `draws`, `pipeline_switches` | `FrameDrawCounts::total()` |
  | Rendering | `meshes_drawn`, `meshes_culled` | `DrawStats::drawn`, `culled` |
  | Rendering | `graph_pipelines`, `pipelines_created` | `GraphPipelineStats::ready`, the process's pipeline creations |

  Every metric of an in-process source is also listed as the telemetry counter `<module>.<key>` (for example
  `physics.step_ms`), so Monitors can graph it next to others. Click or drag on the module chart to inspect a sample
  (or use **Prev sample**, **Next sample**, **Clear point**, or Left/Right/Home/End/Escape with the chart focused):
  a cursor line, curve dot, inline value badge and **Point** table column show every metric's value at that sample,
  and the selection stays pinned to the sample as new samples arrive until it leaves the 300-sample history.
- **Monitors** (P-312): every named counter of the telemetry counter listing, filtered by name; Space (or a click) on a
  row puts the counter on the chart or takes it off (up to eight, each in a theme data color), and the table gives
  last, min, max and average. Click or drag on the Monitors chart (or use **Prev sample**, **Next sample**, **Clear
  point**, or Left/Right/Home/End/Escape with the chart focused) to inspect any point: a vertical cursor line, curve
  dots, inline readout and **Point** table column show every plotted counter's value (and frame number when recorded)
  at that right-aligned slot (`n/a` when the point lies before a shorter counter's earliest sample). The listing holds
  the engine's built-in counters and gauges as `core.<name>`, the module metrics, and a game's own counters:
  `regia::telemetry::counters::counter("enemies_alive", n as f64)` keeps the newest 300 samples of the name (and
  records it in a trace's `counters` stream). The listing keeps at most 512 names (`dropped_names` counts samples of
  further names). A `process` or `remote` source lists that process's counters instead, from its `profiler.counters`
  answers (every fourth poll): the charted names (at most 8, within the method's 16) are asked for by name, so their
  samples carry the process's frame numbers.
- **Loads** (P-314): the editor asset server's per-asset load times, one row per asset (its newest load): read,
  decode and upload ms, cooked bytes, source (`pak` or `cache`), live strong handles. Upload is the loader's prepare
  step for a counted load (`load::<T>`). A typed load (`load_mesh`, `load_texture`, ...) has no prepare step; its GPU
  upload happens in the renderer when the mesh is first drawn. The renderer reports that upload
  (`regia_asset::load_times::note_upload`), and the server adds it to the asset's row on its next update. The row's
  upload then includes it, and `renderer_upload_ms` shows that part alone. A cooked model loaded through `regia_render::load_cooked_models` links
  its meshes to the load (`regia_render::link_mesh_upload`). Each header button sorts by its column (again: the other
  way). `AssetServer::load_times()` reads the same table (at most 4,096 rows; the oldest load leaves first).

  The **Table** and **Timeline** buttons switch the view. The timeline draws one row per load in start order, on one
  clock for the whole process: a bar from the load's start to the server's finish (read, decode and any prepare step;
  the alert color when the load failed), and under it a second bar for the renderer upload, ending when that upload
  ended. **Span** is the time from the earliest start to the latest end. Only the visible rows are laid out, and
  hovering a row (or reading its accessible name) gives its times in ms.

**Marks** (P-318): the History graph draws a line and a marker at the bar of every trace mark
(`trace.mark`, `regia::telemetry::trace::mark`), level load (`LevelLoaded`) and hitch; hovering the bar names them,
and the **Marks** list under the graph (Tab, then the arrow keys; Enter or Space freezes that mark's frame) reads the
same labels. The Timeline tab draws a
line at the mark's `at_ns` offset from the start of the frame it was recorded in, clamped to that frame's span. A `process` or `remote`
source's marks come from its `profiler.counters` answers (the newest 256, read from the last answer's `next_mark`
on) and sit on the bar of the process frame they were noted on: the worker keeps the frame number of every history
bar it read. For an in-process source, each mark carries the profiler frame it was recorded in (the frame profiler the panel reads, attached
when the panel opens; 0 before that).

The window reads its source once per repaint, inside one `profiler_panel` span.

Editor error codes (`data.code`, invalid parameters):

| Code | When |
|---|---|
| `profiler_bad_kind` | `kind` is not `edit`, `pie`, `process` or `remote`. |
| `profiler_bad_process` | `kind: process` without `address` `server` or `client <k>`. |
| `profiler_bad_address` | `kind: remote` with an address that is not `ws://127.0.0.1:<port>`. |
| `profiler_no_token` | `kind: remote` without `token`. |
| `profiler_no_session` | `kind: process` while no separate-process PIE session runs (or `server` of a listen session). |
| `profiler_worker_failed` | The polling thread could not start. |
| `profiler_bad_top` | `top` is not an integer in 1–200. |
| `profiler_bad_slot` | `slot` is not `view`, `a` or `b`. |
| `profiler_bad_capture` | The file cannot be read or is not a capture. |
| `profiler_no_timeline` | `editor.profiler_timeline` while the source's timeline is off, has no frame yet, or no longer holds the asked `frame` (`data.status` in the message: `timeline_off`, `no_profiler`, `no_frame`, `disconnected`, `refused`). |
| `profiler_bad_max_bars` | `max_bars` is not an integer in 1–100,000. |
| `profiler_bad_frames` | `editor.profiler_timeline`, `editor.profiler_range_table`, `editor.profiler_find`: `frames` is not an integer in 1–300. |
| `profiler_bad_frame` | `editor.profiler_timeline`: `frame` is not an integer. `editor.profiler_freeze`: `frame` is not an integer, or not in the shown history. |
| `profiler_bad_percent` | `editor.profiler_units`: `percent` is not a boolean. |
| `profiler_bad_module` | `editor.profiler_modules`: `module` is not `audio`, `physics`, `ui` or `rendering`. |
| `profiler_bad_metric` | `editor.profiler_modules`: `metric` is not one of the module's metric keys. |
| `profiler_bad_counter` | `editor.profiler_monitors`: `add` or `remove` is not a string. |
| `profiler_unknown_counter` | `editor.profiler_monitors`: `add` names a counter that never reported. |
| `profiler_bad_sample` | `editor.profiler_modules` or `editor.profiler_monitors`: `sample` is not an integer in range, `clear_sample` is not a boolean, or both `sample` and `clear_sample: true` were passed. |
| `profiler_bad_sort` | `editor.profiler_loads`: `sort` is not a column key. |
| `profiler_bad_limit` | `editor.profiler_loads`: `limit` is not an integer in 1–10,000. |
| `profiler_bad_timeline` | `editor.profiler_loads`: `timeline` is not a boolean. |
| `profiler_bad_range` | `editor.profiler_range_table`, `editor.profiler_select` or `editor.profiler_find`: invalid range, `threads`, `min_ms`, `max_ms`, `depth_clamp`, `color_mode`, `jump` or `jump_scope`. |
| `profiler_bad_mode` | `editor.profiler_range_table`: `mode` is not `instance` or `frame`, or boolean flag invalid. |
| `profiler_bad_group` | `editor.profiler_range_table`: `group` is not `flat`, `thread`, `category` or `count_decade`. |
| `profiler_bad_query` | `editor.profiler_find`, `editor.profiler_select` or `editor.profiler_range_table`: missing or non-string query/span/filter parameter. |
| `profiler_bad_direction` | `editor.profiler_find`: `direction` is not `next`, `prev`, `first` or `last`. |

```json
{"method":"editor.pie_net_config","params":{"mode":"dedicated","clients":1,"separate_processes":true}}
{"method":"editor.play","params":{}}
{"method":"editor.profiler_source","params":{"kind":"process","address":"server"}}
{"method":"editor.profiler_state","params":{"top":5}}
{"method":"editor.profiler_capture_slot","params":{"slot":"a","path":"captures/before.rprof.json"}}
{"method":"editor.profiler_capture_slot","params":{"slot":"b","path":"captures/after.rprof.json"}}
```

## Memory snapshots and the GPU resource browser

The Profiler's **Memory** tab has three views (ADR-8142, ADR-13705), switched at its top: **Categories and snapshots**, **Allocation queries**, and **GPU resources**.

**Categories and snapshots.** One row per category (engine subsystem): live heap bytes and their peak since start-up
(the `regia_core::memory` ledger; both `-` without the tagging allocator), GPU bytes of the allocations labeled for it
and the highest GPU bytes seen while the editor ran. **Take snapshot** records, under the name in the field (empty:
`Snapshot <n>`), the category rows, the entity count of every archetype and of every component, and the loaded count
and bytes of every asset kind. The list keeps the 32 newest; Up and Down move through it, **Diff from** and **Diff to**
pick the focused snapshot as a side (by default the two newest are compared). The diff lists the categories that
changed, most heap plus GPU growth first, and, as the object-leak view, the archetypes, components and asset kinds
whose counts changed, most growth first: N entities spawned between two snapshots read as exactly `+N` in their
archetype. **Export JSON** writes the focused snapshot to `captures/memory/<name>.json` under the project (a report:
the editor never reads it back). In-process sources (`edit`, `pie`) are snapshotted from this editor's world and
process; a `process` or `remote` source from the last `memory.report` the tab read from it, without archetype and
component rows.

**GPU resources.** Every texture and render target of the renderer's registry (`seeing.list_resources`; a render
target is one with `RENDER_ATTACHMENT` usage) with its format, usage, size, mips, layers and bytes, and every other live
GPU allocation of the allocator report by label, with its bytes and count: `buffer` when the renderer's buffer table
knows the label (`regia_render::list_buffers`; the row shows the newest buffer's usage flags, such as
`COPY_DST | VERTEX`), otherwise `allocation` (a buffer created outside the renderer's tracked device, or a texture
created without registering). Each with its owner (the engine subsystem of its label) and memory category, largest first.
Up and Down step through the list; the selected texture's preview follows: the chosen mip and layer copied back from
the GPU (`regia_render::read_texels`), point-sampled to at most 256 texels on its longer side, all channels or one as
gray, values clamped to 0–1 (sRGB formats show as stored). **Previous mip** and **Next mip** step the mip, the channel
buttons pick RGBA, R, G, B or A, **Live preview** reads it again every 30 frames and **Refresh preview** once (with the list, which is otherwise
read again every 30 frames). A
preview needs a render device and a target created while debug readback was on (the agent plugin turns it on);
multisampled and depth-stencil targets list without a preview.

| Method | Permission | What it does |
|---|---|---|
| `editor.memory_snapshot { action, name?, a?, b?, path? }` | edit_scene | `take` records a snapshot of the Profiler's source (`name` 1–64 bytes, default `Snapshot <n>`): `{ snapshot }` with `name`, `index`, `source`, `heap_tracked`, `heap_live_bytes`, `heap_peak_bytes`, `gpu_allocated_bytes`, `entities`, `categories: [{ name, heap_bytes, heap_peak_bytes, heap_allocations, gpu_bytes }]`, `archetypes` and `components: [{ name, entities }] \| null`, `assets: [{ kind, loaded, bytes }] \| null`. `list`: `{ snapshots: [{ name, index, source, entities, heap_live_bytes, gpu_allocated_bytes }], diff: { a, b } \| null }`. `diff` compares `a` with `b` (both absent: the tab's sides, else the two newest) and makes them the tab's sides: `{ diff: { a, b, heap_bytes, gpu_bytes, entities, categories: [{ name, heap_bytes, heap_allocations, gpu_bytes }], archetypes, components, assets: [{ name, a, b, delta, bytes }] \| null } }`, only changed rows, most growth first. `export` writes snapshot `name` as JSON to `path` (project-relative, ending in `.json`; default `captures/memory/<name>.json`): `{ path }`. |
| `editor.gpu_resources { action, top?, label?, mip?, layer?, channel?, max_size?, pixels? }` | read | `list`: `{ backend, total_bytes, count, resources: [{ label, kind, format, usage, width, height, layers, mips, bytes, count, owner, category, previewable }] }`, largest first, the first `top` (1–5000, default 200); `kind` is `texture`, `render_target`, `buffer` or `allocation` (`usage` is set for a `buffer` row too). `preview` reads mip `mip`, layer `layer` of texture `label`, point-sampled to at most `max_size` (1–256, default 64) on its longer side, channel `rgba`, `r`, `g`, `b` or `a`, and shows it in the panel: `{ label, mip, layer, channel, width, height, source_width, source_height, pixels: [[r, g, b, a]] \| null }` (`pixels: true` answers the RGBA8 pixels, row-major). |

Error codes (`data.code`):

| Code | When |
|---|---|
| `memory_bad_action` | `action` is not `take`, `list`, `diff` or `export`. |
| `memory_bad_name` | A snapshot name that is empty, longer than 64 bytes or has control characters. |
| `memory_name_taken` | `take` with the name of a snapshot in the list. |
| `memory_unknown_snapshot` | No snapshot of that name (or `diff` with only one of `a`, `b`, or fewer than two snapshots). |
| `memory_no_report` | A `process` or `remote` source before the tab read its first `memory.report`. |
| `memory_bad_path` | `export` with an absolute path, `..`, or a path not ending in `.json`. |
| `memory_no_project` | `export` while no project is open. |
| `memory_write_failed` | The file could not be written. |
| `gpu_bad_action` | `action` is not `list` or `preview`. |
| `gpu_bad_top` | `top` is not a non-negative integer. |
| `gpu_label_required` | `preview` without `label`. |
| `gpu_bad_subresource` | `mip` or `layer` is not a non-negative integer. |
| `gpu_bad_max_size` | `max_size` is not an integer in 1–256. |
| `gpu_bad_channel` | `channel` is not `rgba`, `r`, `g`, `b` or `a`. |
| `gpu_no_device` | `preview` in an editor without a render device (headless). |
| `resource_not_found`, `resource_not_copyable`, `format_unsupported`, `subresource_out_of_range`, `readback_failed` | The resource inspector refused or failed the preview ([the resource inspector](resource-inspector.md)). |

```json
{"method":"editor.memory_snapshot","params":{"action":"take","name":"before load"}}
{"method":"editor.memory_snapshot","params":{"action":"take","name":"after unload"}}
{"method":"editor.memory_snapshot","params":{"action":"diff","a":"before load","b":"after unload"}}
{"method":"editor.gpu_resources","params":{"action":"list","top":20}}
{"method":"editor.gpu_resources","params":{"action":"preview","label":"hdr color","channel":"a","max_size":32}}
```

## Allocation queries with callstacks

With the allocation trace on, every memory snapshot of an in-process source (`edit`, `pie`) carries the live traced
allocations: each one's size, subsystem, owner and callstack, plus the trace's mark when the snapshot was taken. A
callstack is the allocating thread's open memory scopes and call frames, outermost first: subsystem names (`assets`),
owner names (`assets.loader`) and call-frame names that code opens with `regia_core::memory::frame` or
`scoped_frame`. It is a logical path, not a native backtrace (ADR-13385). A query then compares two snapshots:

- `live`: the allocations made after `a` was taken that are still live in `b` (the leak view).
- `growth`: per group, the live bytes and count in `a` and in `b` and their change; unchanged groups are left out.

Both group by `callstack` (key: the frames joined by ` > `; `unscoped` when no scope was open; a path deeper than 16
ends in ` > …`), `owner` (`unowned` when none) or `subsystem`, largest first (most bytes for `live`, most growth for
`growth`), ties by key.

Core bookkeeping can use `regia_core::memory::untraced` to exclude its own allocations. It restores the previous
suppression state on normal return and during unwinding, including when a caller catches a panic.

Frame keys escape each literal `\`, `>` or `…` with a backslash; a real single frame named `unscoped` has key
`\unscoped`. The final unescaped ` > …` marks truncation, including `unscoped > …` for an empty truncated path.
Owner keys prefix a backslash when the real name equals `unowned` or begins with a backslash: real owner
`\unowned` has key `\\unowned`, and no owner has key `unowned`. Returned `frames` and captured table records
expose the original names.

The trace needs the tagging allocator (`regia_core::memory::TaggingAllocator`) as the process's global allocator;
`status` answers `tracking: false` without it, and snapshots then carry an empty table. It records the first
`capacity` live sampled allocations and counts the rest as `dropped`; a query over a snapshot with dropped records
answers `incomplete: true`. Turning the trace on again starts an empty table. The snapshot's own work is left out of
the trace. A `process` or `remote` source carries no table. The `take` answer of `editor.memory_snapshot` leaves the
table out; `export` writes it as `allocations: { mark, dropped, sample_every, min_bytes, callstacks: [{ frames,
truncated }], records: [{ seq, bytes, subsystem, owner, callstack }] }`.

**Memory tab query view (ADR-13705).** Switching the Memory tab to **Allocation queries** shows:

- **Trace controls and status**: **Start trace** / **Stop trace** toggles `regia_core::memory::arm_trace` /
  `disarm_trace` and **Take snapshot** records a mark directly from the view. The status line reports live traced
  records, capacity, dropped count and current mark; when the tagging allocator is absent, a warning notes that
  snapshots carry empty tables.
- **Mark pickers and query controls**: **Mark A** and **Mark B** pick the earlier and later snapshots (shared with the
  Memory tab's diff sides), **Swap marks** exchanges them, **Mode** switches **Live (leaks)** and **Growth**, and
  **Group by** switches **Callstack**, **Owner** and **Subsystem**.
- **Caching and background worker**: results are cached by snapshot session index, shared `Arc<AllocationTable>`
  identity and query settings without copying records. Queries scanning more than 4,096 records run on a background
  worker thread with a progress bar and cancel automatically if parameters change. All query and UI cache work runs
  inside `regia_core::memory::untraced` so inspecting allocations does not pollute an active trace.
- **Virtualized call-path list and keyboard navigation**: the result list lays out only visible rows (`ScrollArea::show_rows`).
  `Up` and `Down` move through rows, `Enter` or `Space` selects a group and toggles its call-path frames, `Right`
  expands a collapsed callstack group, and `Left` collapses an expanded group (or returns focus from a frame row to its
  parent group). **Expand frames** / **Collapse frames**, **Expand all**, and **Collapse all** provide button controls.
  Selection and expansion state are keyed by the escaped `group.key` so literal separators or fallback names never
  collide, while display rows and expanded frames show the raw unescaped names. Query view state is view-only and never
  pushes onto the editor's undo stack.

| Method | Permission | What it does |
|---|---|---|
| `editor.memory_allocations { action, on?, capacity?, min_bytes?, sample_every?, a?, b?, kind?, group_by?, top?, open?, select?, expand?, collapse?, expand_all? }` | edit_scene | `trace` with `on: true` starts the trace (`capacity` 1–1048576 live records, default 65536; `min_bytes`, default 0, skips smaller allocations; `sample_every`, default 1, keeps one in that many of the rest), `on: false` stops it and empties the table. `trace` and `status` answer `{ trace: { armed, tracking, capacity, min_bytes, sample_every, records, dropped, mark } }`. `query` compares `a` with `b` (both absent: the Memory tab's diff sides, else the two newest), `kind` `live` (default) or `growth`, `group_by` `callstack` (default), `owner` or `subsystem`, the first `top` groups (1–1000, default 50): `{ query: { a, b, kind, group_by, group_count, delta_bytes, delta_count, incomplete, groups: [{ key, frames?, a_bytes, a_count, b_bytes, b_count, delta_bytes, delta_count }] } }` (`frames` for `callstack` only; `group_count` before the `top` cut). `view` reads or updates the Memory tab's **Allocation queries** view: `open: true` switches to it, `a`, `b`, `kind`, `group_by`, `top` update its query settings, `select` selects a group by escaped `group.key` (empty clears), `expand` and `collapse` (empty collapses all) toggle call-path frame rows by escaped `group.key`, and `expand_all` expands or collapses every callstack group; answers `{ view: { active, a, b, kind, group_by, top, selected, expanded, running, progress, cache: { builds, hits, worker_runs }, query, error } }`. |

Error codes (`data.code`):

| Code | When |
|---|---|
| `memory_bad_action` | `action` is not `trace`, `status`, `query` or `view`. |
| `memory_bad_trace` | `trace` without a boolean `on`, or `capacity`, `min_bytes` or `sample_every` not an integer in range. |
| `memory_bad_kind` | `kind` is not `live` or `growth`. |
| `memory_bad_group` | `group_by` is not `callstack`, `owner` or `subsystem`. |
| `memory_bad_top` | `top` is not an integer in 1–1000. |
| `memory_bad_view` | `view` parameter `open`, `select`, `expand`, `collapse` or `expand_all` has the wrong JSON type. |
| `memory_unknown_snapshot` | No snapshot of that name, only one of `a` and `b` in `query`, or fewer than two snapshots. |
| `memory_no_allocations` | A snapshot taken with the trace off, or from a `process` or `remote` source. |
| `memory_bad_order` | `live` with `a` taken after `b`. |

```json
{"method":"editor.memory_allocations","params":{"action":"trace","on":true,"min_bytes":256}}
{"method":"editor.memory_snapshot","params":{"action":"take","name":"before load"}}
{"method":"editor.memory_snapshot","params":{"action":"take","name":"after unload"}}
{"method":"editor.memory_allocations","params":{"action":"query","a":"before load","b":"after unload","kind":"live","group_by":"callstack","top":20}}
{"method":"editor.memory_allocations","params":{"action":"query","kind":"growth","group_by":"owner"}}
{"method":"editor.memory_allocations","params":{"action":"view","open":true,"a":"before load","b":"after unload","kind":"live","group_by":"callstack","select":"assets > assets.loader > decode","expand":"assets > assets.loader > decode"}}
{"method":"editor.memory_allocations","params":{"action":"trace","on":false}}
```

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
editor.profiler_find {"query": "render", "direction": "next"}
editor.profiler_freeze
editor.profiler_loads {"limit": 100}
editor.profiler_marks
editor.profiler_modules {"module": "audio"}
editor.profiler_monitors
editor.profiler_range_table {"mode": "instance", "sort": "inclusive"}
editor.profiler_select {"depth_clamp": "normal", "color_mode": "name"}
editor.profiler_task_graph {"frame": 1, "max_nodes": 2000}
editor.profiler_timeline {"frames": 3}
editor.profiler_units
profiler.compare {"a": "captures/before.rprof.json", "b": "captures/after.rprof.json"}
profiler.counters
profiler.find {"query": "render", "direction": "next"}
profiler.range_table {"mode": "instance", "sort": "inclusive"}
editor.profiler_export {"table": "frame_history", "format": "csv"}
editor.log_counts
profiler.export {"table": "frame_history", "format": "csv"}
profiler.call_trees {"span": "render", "depth": 8}
editor.profiler_call_trees {"span": "render", "depth": 8, "frames": 3}
editor.profiler_capture_menu {"action": "list"}
editor.profiler_capture_menu {"action": "bookmark", "label": "spike"}
```

## Task dependency view

`editor.profiler_task_graph` is read-only. It answers one frame's task links, the critical path and the per-core context switches (`regia_editor::task_graph`, ADR-15118). It does not move the Timeline tab's held frame and does not poll a process source. Edit and play read the in-process profiler. A process or dev-build source uses a timeline snapshot the panel already holds.

| Param | Kind | Required | Meaning |
|---|---|---|---|
| `frame` | integer | no | Retained frame number. Absent reads the newest in-process frame, or the held snapshot for a process source. A non-integer, or a number missing from the history, is `profiler_bad_frame`. |
| `max_nodes` | integer | no | Most spans kept, 1–8192, default 2000, in thread-index order then span order. Outside that range is `profiler_bad_max_nodes`. |
| `waits` | array | no | Predecessor edges, at most 8192. Each object has `predecessor_thread`, `predecessor_span`, `successor_thread` and `successor_span`. A missing span, a span that names itself, a non-array, or a longer list is `profiler_bad_waits`. A wait whose predecessor ends after the successor starts is still returned and is not a critical-path edge. |
| `core_runs` | array | no | Per-core slices, at most 8192. Each object has `core`, `thread`, `start_ns` and `end_ns`, with the end at or after the start. A bad object or a longer list is `profiler_bad_core_runs`. Absent or empty means no core is inferred. |

`profiler_no_timeline` is the same code as `editor.profiler_timeline`: the timeline is off, no profiler is installed, no frame is recorded yet, or a process source holds no timeline snapshot.

The answer is `{ frame, truncated, cycle, schedule_recorded, critical_path_ns, critical_path: [{ thread, span }], nodes: [{ thread, span, name, thread_name, depth, start_ns, end_ns, exclusive_ns, layer, order, core }], links: [{ from: { thread, span }, to: { thread, span }, kind, on_critical_path }], switches: [{ core, at_ns, from_thread, to_thread }] }`. `kind` is `contains`, `follows` or `waits`. `cycle` true means a depth-first back edge was dropped and `critical_path` is empty; that is a result, not a refused call. Two zero-length spans at one timestamp on the same thread are one `follows` link, from the lower span index to the higher, and do not set `cycle`. `core` is null when no run overlaps the span. The call does not edit a document, so it stays off the undo stack. The Timeline tab draws those links for the frame it is showing. `contains`, `follows` and `waits` can be hidden, and a critical-path-only toggle keeps the longest chain. The link list is virtualized. Arrow keys move the selection while a link row has focus. Down on the last row stays there. When the list shrinks past the selection, Up lands on the last remaining row and Down on the first. Per-core rows and context-switch marks use the same switches and each node's core. Colors and row height come from the theme and the interface scale. The toggles and the selection are view state and stay off the undo stack. Waits and core runs are still not recorded by the frame profiler. The tab shows them when its view holds a list; otherwise it shows that no core schedule was recorded.

## CSV export and log tab counts (ADR-15116)

`editor.profiler_export { table, format?, path?, confirm? }` (`edit_scene`, mutating; ADR-15790) writes one Profiler table without opening the panel. `table` is `frame_history`, `span_table`, `monitors`, `timeline_spans` or `gpu_memory`. `format` defaults to `csv`. `path` is project-relative and must end in `.csv`; absent writes `captures/profiler/<table>.csv`. `confirm` writes a table of more than 1,000,000 rows. The answer is `{ table, rows, csv?, path?, confirm_required?, estimate_bytes? }` and `rows` is the row count. `span_table` and `timeline_spans` use the panel's current range, sort, filter and thread list. `timeline_spans` keeps only spans that intersect the selected range on the visible threads. `monitors` exports the charted counters. `gpu_memory` exports every GPU resource row, largest first.

`format`, `path` and `confirm` attach CSV to the `edit_scene` panel methods (`editor.profiler_range_table`, `editor.profiler_monitors`) and leave their JSON fields in place; `editor.gpu_resources` stays `read` and accepts `format: "csv"` for inline CSV only (ADR-15790):

- `editor.profiler_range_table` (`edit_scene`) exports the rows that answer already lists (`span_table`).
- `editor.profiler_monitors` (`edit_scene`) exports the charted counters. A bad `format` refuses before `add` or `remove` changes the chart.
- `editor.gpu_resources` (`read`) with `action` `list` and `format: "csv"` attaches the rows `top` keeps as inline CSV without writing a file (use `editor.profiler_export { table: "gpu_memory" }` to write a file). `preview` ignores a valid `csv` request. A bad `format` refuses before either action.

Each of those tables has an **Export CSV** button. The Timeline tab also has **Export span CSV** for the spans in the selected range. Ctrl+S (Cmd+S) exports the focused table when the pointer is inside that table and no text field is focused; otherwise the key stays with Save. A table over the threshold shows the estimate and **Export anyway**. Export writes a file. It is not a document edit and stays off the undo stack.

Error codes (`data.code`): `profiler_bad_format`, `profiler_bad_table`, `profiler_bad_path`, `profiler_bad_flag` (`confirm` is not a boolean), `profiler_no_project`, `profiler_write_failed`.

`editor.log_counts { mark_read?, clear? }` answers `{ warnings, errors, phrase }`. `phrase` is the tab's screen-reader description: `0 warnings, 0 errors` when both are zero, otherwise the sides above zero joined with a comma, warnings first (`2 warnings, 1 error`). The dock tab label stays `Output Log` at zero and otherwise appends the phrase in parentheses. Counts include every warning and error ingested since the last read, including collapsed repeats and lines the filter hides. Focusing the Output Log tab, or opening the log drawer, marks them read. `mark_read` zeros them on the next editor frame. `clear` drops the kept lines and zeros the counts; the Clear button does that immediately. A non-boolean flag is `log_bad_flag`. Counts are view state and stay off the undo stack.

## What to change first

`profiler.advise` ranks causes a caller can act on. It reads the in-memory profiler (the same frames `profiler.frame` keeps), the newest GPU pass sample, and the settings values those rules name. It does not write a capture file. `profile-capture` stays v2.

The Profiler window's Advise tab calls the same function with `verify` left false and lists one line per cause. It does not change a setting. Measure a change with the agent method.

| Param | Kind | Required | Meaning |
|---|---|---|---|
| `frames` | integer | no | Frames to read, 30–300, default 240. |
| `target_ms` | number | no | Frame budget in milliseconds, 0.01–1000, default 16.67. |
| `top` | integer | no | Most causes to return, 1–32, default 8. |
| `verify` | boolean | no | Measure the top settings changes and revert them. Default false. Needs `edit_scene`. |
| `verify_frames` | integer | no | Frames in each verify window, 30–480, default 240. |

A missing key is fine. A key of the wrong JSON kind, or a number outside its range, is `profiler_advise_bad_params` (JSON-RPC `-32602`). Fewer than 30 kept frames, including a process with no profiler, is `profiler_no_frames` (`-32001`). A second verify while one is running, or a verify started with no reply channel, is `profiler_verify_busy` (`-32600`). `verify: true` without `edit_scene` is `F0012` and does not start a session.

The answer is `{ frames, frame_ms: { p50, p95 }, target_ms, bound, causes, unexplained_ms, notes }`. `bound` is `gpu`, `cpu`, `present`, `balanced` or `unknown`. Each cause is `{ rank, id, area, evidence, text, change, estimate, confidence }` plus the optional fields below. `area` is `render`, `cpu` or `present`. `estimate` is `modeled` until a verify writes `measured`. `change` is either `{ method, params }` (an agent call the caller may make) or `{ doc }` (a guide anchor).

`saving_ms` is `{ low, high }` in milliseconds. It is an estimate, not a promise: `low` and `high` are the band the rule's model allows. A rule that cannot model a steady saving omits `saving_ms` and is ranked after every cause that has one. Ranking uses `saving_ms.high`. When the frame p50 is already inside `target_ms`, the same order is kept and `notes` says so. A cause whose area is `render` in a `cpu` frame, or `cpu` in a `gpu` frame, is reported with `confidence: low`. `unexplained_ms` is the frame p50 minus the milliseconds some cause claimed. A pass, span, wait or cascade is claimed once, even when two rules could name it.

`spike_ms` is set by `pipeline_create_in_frame` and is not a steady saving. `measured_ms`, `frame_ms_before` (`{ p50 }`) and `frame_ms_after` (`{ p50 }`) appear after a verify that recorded both windows. `verify_skipped` is `not_revertible` when a dry run cannot write the previous value back (the change is not applied) or `not_enough_frames` when a window stays under 30 kept frames (an applied change is still reverted).

| Rule id | What it reads | Saving |
|---|---|---|
| `gpu_pass_resolution` | A pass whose cost tracks pixels, on a GPU-bound frame | That pass's mean milliseconds times `(1 - next_scale² / scale²)` for the next lower step on the ladder 1.0, 0.75, 0.67, 0.5, 1/3. When the pass time correlates with pixel area at 0.8 or more, the center is the slope times the area change and the band is ±10% (`confidence: high`). Otherwise the band is ±25%. The costliest such pass other than screen-space GI is one `graphics.render_scale` cause. Pass timestamps overlap, so the rule does not add them. |
| `gpu_feature_off` | An optional pass that is not still able to step down in resolution (a GI probe pass, or a pixel pass already at the lowest step) | High is the pass mean. Low is half of it, because removing a pass can move cost elsewhere. |
| `shadow_cascades` | Shadow pass time and, when present, per-cascade sun times | The farthest cascade (index 3) when that split exists: high is its mean, low is half. Without the split the cause has `confidence: low` and no `saving_ms`. |
| `pipeline_create_in_frame` | Frames flagged as creating a pipeline | No `saving_ms`. `spike_ms` is the slowest flagged frame. `change.doc` is `book/agents/hitches.md#pipeline-creates`. A live window has no per-frame create flag, so this rule stays silent there. |
| `cpu_span_per_entity` | A span whose time correlates at 0.8 or more with an entity count | Per-entity slope times the mean count above 1000. The live profiler does not store a count per frame, so the rule runs on a planted series. |
| `cpu_main_thread_wait` | Wait spans (`present`, `acquire`, `swapchain`, or a name containing `wait`) on a CPU-bound frame, plus the newest acquire wait | High is the wait mean. Low is 0, because the work behind the wait may not move. Present wait is not added into this cause. |
| `present_bound` | The frame is waiting on vsync or the swapchain | No `saving_ms`. The answer contains only this cause. |

`post` and `water` run after the upscale, at the output size, so they are not resolution causes. Screen-space GI, while quarter gather is off, is its own `gpu_pass_resolution` cause. The suggested call is `render.set_ssgi_gather` with `step` 4 (linear scale 0.5). Step 2 clears that override. `graphics.shadow_quality` is the suggested write for a cascade cause when the current quality is a finite value above 0; otherwise that cause links this guide.

`verify: true` takes the top causes whose `change` is a settings call, at most three. For each one it records `verify_frames` frames, applies the change, waits 30 frames, records again, and reverts. Both windows run in this process. Frames recorded while a pipeline is created, or while texture streaming is held, are dropped. The call replies when the last window closes. The schema row stays `read` and `mutating: false`; the handler checks `edit_scene` itself.

```json
profiler.advise { "frames": 40, "target_ms": 16.67, "top": 8 } → {
  "frames": 40,
  "frame_ms": {"p50": 22.0, "p95": 22.0},
  "target_ms": 16.67,
  "bound": "gpu",
  "causes": [
    {"rank": 1, "id": "gpu_pass_resolution", "area": "render",
     "evidence": {"pass": "forward", "ms_mean": 8.0, "share": 0.364, "scale": 0.75},
     "text": "forward averages 8.0 ms (36% of a 22.0 ms frame) and scales with pixel count. The next graphics.render_scale step is 0.75.",
     "change": {"method": "settings.set", "params": {"path": "graphics.render_scale", "value": 0.75}},
     "saving_ms": {"low": 2.625, "high": 4.375}, "estimate": "modeled", "confidence": "medium"}
  ],
  "unexplained_ms": 14.0,
  "notes": []
}
```

The numbers above are the model's band for one 8 ms forward pass at scale 1.0 stepping to 0.75 (`8 * (1 - 0.75²) = 3.5`, then ±25%, so 2.625 to 4.375). A measured `measured_ms` replaces that band's role: read it together with `frame_ms_before` and `frame_ms_after`. A miss outside the band is a model limit, not a second card.
