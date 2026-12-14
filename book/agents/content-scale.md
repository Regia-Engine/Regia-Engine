# Content scale proof (agents)

The content scale proof (CT-32, ADR-8684) runs the content tools on generated inputs of three
sizes and records what each run did. Every row keeps its deterministic work counters apart from
time. Tests assert the counters. Elapsed time, allocations and peak RSS come only from the
release sample (see [Content tools performance](../user-guide/content-tools-performance.md)).

| Workload | Sizes | Tool | `work` counts |
|---|---|---|---|
| `geometry` | 10^4, 10^5, 10^6 triangles | robust glTF coincidence lint | `candidate_pairs` (bound: 4 per triangle) |
| `closure` | 10^3, 10^4, 10^5 assets (5 edges each) | closure chunk assignment | `closure_expansions` (bound: one per asset per walk), `edges` (one per edge per walk) |
| `terrain` | 1M, 4M, 16M samples | terrain JSON import + 512 x 512 overview | `samples_charged` (bound: the source's samples; retained bytes at most 2 per sample) |
| `package_stream` | 0.1, 1, 8 GiB | package hygiene scan (`regia_cli`) | `matcher_work`; charged memory at most the policy's `max_memory_bytes` |
| `log` | 1k, 10k, 100k events | two peer logs, bounded async writer | `lines_accounted` (written + dropped == offered); queued records and bytes stay at the bound |
| `warm_lint` | 16, 128, 1000 sources | second source-lint scan of unchanged sources | `warm_source_parses` (bound: 0) |

## Methods

All four are editor methods with `read` permission (read-only sessions can call them).

- `asset.content_scale_start {tier?, workloads?, sizes?, limits?}` starts one plan on a worker
  thread and returns `{ok, state: "running", job, rows}`. `tier` is 0, 1 or 2 (default 0).
  `workloads` lists ids from the table. `sizes` maps an id to a size, for example
  `{"closure": 500}`; a size must be between 1 and the largest tier. `limits` is a `ScaleLimits`
  object (`max_elements`, `max_work`, `max_charged_bytes`, `max_decodes`). A row over any limit
  is `incomplete` with `content_scale_limit`, never complete. Only one job runs at a time; a
  second start is `content_scale_busy`. The finished report goes to
  `build/content-scale/report.json` through an atomic write. The editor's package-stream row is
  `unverified`: package hygiene lives in `regia_cli`, so the sample measures it.
- `asset.content_scale_status {id?}` answers without waiting. While a job runs it returns
  `running` with `done`/`total` rows. Afterwards it returns `done` or `cancelled` with the
  report `identity`, `complete` and each row's `status` and `code`. With no job it returns
  `idle` and `content_scale_idle`.
- `asset.content_scale_cancel {id?}` asks the job to stop. The job checks before every row and
  inside the terrain import and the glTF lint, so it stops after at most one bounded work unit.
  Rows that had not started become `cancelled` (`content_scale_cancelled`).
- `asset.content_scale_read {path?}` is read-only. It loads a report (default
  `build/content-scale/report.json`), recomputes its identity and returns
  `{ok, path, identity, complete, report}`. A missing file gives `content_scale_idle`.

## Events and the wait/expect recipe

The editor's job tick (and every method above) publishes `content_scale` agent events:

- progress: `{job, state: "running", done, total}`;
- the end: `{job, state: "done" | "cancelled", identity, complete, rows, path, code?}`.

1. `asset.content_scale_start { "workloads": ["closure", "terrain"], "sizes": { "closure": 200, "terrain": 1024 } }`
   returns the `job` id.
2. `play.wait_until` with the condition
   `{ "events_contain": { "kind": "content_scale", "contains": "\"state\":\"done\"" } }`
   (a `timeout_ms` of 60000 is enough for tier 0).
3. `asset.content_scale_status {}` returns `identity`, `complete` and the row statuses.
4. `play.expect` with an assertion whose condition is
   `{ "events_contain": { "kind": "content_scale", "contains": "<identity from step 3>" } }`.
5. `asset.content_scale_read {}` returns the verified report with the same `identity`.

To check a cancellation, call `asset.content_scale_cancel {}` after step 1. Then wait for
`content_scale_cancelled` in the events instead of `"state":"done"`.

`crates/regia_editor/tests/content_scale_jobs.rs` runs this recipe. It checks progress, a
cancellation at a row boundary and the identity that status, the event and the read-only report
agree on.

## Report

`regia.content_scale.v1` has these fields:

- `identity`: the BLAKE3 hash of every row's deterministic part (workload, size, status, code,
  counters). The log rows leave out their queue peak, drops and written bytes, because those
  depend on writer scheduling.
- `hosts`: the hosts that produced the rows.
- `rows`: each with `counters` and an optional `measurement` (`elapsed_ns`, `min_ns`,
  `p50_ns`, `p90_ns`, `p99_ns`, `max_ns`, `allocations`, `allocated_bytes`, `peak_rss_bytes`,
  `sample_unit`).
- `matrix`: the audit's proposed budgets for the N150 laptop, the Steam Deck and the test Pixel
  9 Pro. Each cell has `status` `met`, `missed`, `unverified` (with the command that measures
  it) or `unsupported` (desktop tooling on the phone).

Timing never changes the identity. A measurement field that the host cannot provide is `null`;
it is never filled with an estimate.

## Codes

| Code | Meaning |
|---|---|
| `content_scale_params` | Unknown field, bad tier, unknown workload, size out of range, bad limits, empty plan, unknown job id. |
| `content_scale_busy` | A job is already running. |
| `content_scale_io` | The worker could not start, or a scratch or report file could not be written or read. |
| `content_scale_idle` | No job and no report yet (a status or read answer, not an error). |
| `content_scale_cancelled` | The row or job was stopped by a cancel. |
| `content_scale_limit` | A counter crossed a configured limit or the workload's own bound; the row is incomplete. |
| `content_scale_report` | The report file is malformed or another schema. |
| `content_scale_identity` | The report's stored identity does not match its rows. |
| `path_outside_project` | `path` is absolute or leaves the project. |

A row that a tool refused keeps that tool's code with status `failed`. Examples:
`gltf_lint_limit`, `height_source_limit_samples`, `package_hygiene_limit`, `chunk_no_entry`.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

Host methods outside the runtime schema (the `agent-examples` check does not read this block):

```text
asset.content_scale_cancel
asset.content_scale_read
asset.content_scale_start
asset.content_scale_status
```
