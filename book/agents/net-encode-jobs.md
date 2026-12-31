# Net encode jobs (agents)

`net.encode_jobs` (ADR-16441) reports the per-client snapshot and delta encode of the last host tick.
Each client is one job. The jobs run on the `regia_core::tasks` compute pool and commit in client
index order, so the bytes match a serial encode for any worker count.

The method is read-only. It opens no socket and changes no replication state.

## Where the report comes from

An ECS server stores the report on `ServerReplication` (`set_encode_workers`, `set_encode_budget_ns`,
`encode_jobs`). `set_encode_workers(0)`, the default, keeps today's scheduling: one chunk on the
calling thread when no `NetInterest` is installed, and `dense::worker_chunk` when one is. Any larger
count runs one job per connection.

A game-owned replication lives outside the ECS world. `ExternalReplication::set_send_workers` is
still the worker count (`0` is one worker per compute-pool thread). `set_encode_budget_ns` is the
budget. After a send, `publish_encode_jobs(label, tick, &mut NetEncodeJobs)` stores that send's
report. At most 16 labels are kept. Publishing a new label past that cap returns `false` and stores
nothing. Publishing an existing label refreshes it.

`ExternalConfig` has no thread-count field. `FrameRenderer::set_encode_threads` is the GPU command
encoder and is not this API.

## Budget

`budget_ns` of `0` is unlimited. `over_budget` stays `0`.

A positive budget never skips a client. A job whose wait, measured from the start of the batch
until that job starts, is already at least the budget is counted in `over_budget` and still runs.
The packets stay the serial bytes.

The budget applies to the ranking and encode phase. Relevance jobs are not budgeted. `work_ns` is
the time inside a job. `wait_ns` is the time from the batch start until the job starts. `wall_ns`
is the batch, start to finish. `work_ns` and `wait_ns` on the report are sums over the samples.

## Calling it

<!-- ignore-reason: the world and the published resource are the host's -->
```rust,ignore
// Every published label, plus the ECS host report (zeros when the world has no server replication).
let all = agent.call("net.encode_jobs", json!({}))?;

// One published label.
let one = agent.call("net.encode_jobs", json!({ "replication": "world" }))?;
```

The same call as a request:

```json
net.encode_jobs {"replication": "world"}
```

`{}` and `null` both mean every label. Any other key, or a `replication` that is not a non-empty
string, is `encode_jobs_bad_params`. A params value that is not an object is `F0002` from the
dispatcher, before this method runs. A `replication` string that was not published is
`encode_jobs_unknown`.

The result is one host object and a `replications` array. Samples are in client index order
(`index` `0` is the earliest client).

```json
{
  "host": {
    "workers": 4,
    "jobs": 8,
    "budget_ns": 0,
    "work_ns": 120000,
    "wait_ns": 40000,
    "wall_ns": 50000,
    "over_budget": 0,
    "samples": [{ "index": 0, "work_ns": 15000, "wait_ns": 0, "over_budget": false }]
  },
  "replications": [
    {
      "label": "world",
      "tick": 12,
      "publishes": 1,
      "workers": 4,
      "jobs": 2,
      "budget_ns": 0,
      "work_ns": 80000,
      "wait_ns": 10000,
      "wall_ns": 40000,
      "over_budget": 0,
      "samples": [{ "index": 0, "work_ns": 30000, "wait_ns": 0, "over_budget": false }]
    }
  ]
}
```

## Errors

| Code | When |
|---|---|
| `encode_jobs_bad_params` | A key other than `replication` is set, or `replication` is not a non-empty string. A params value that is not an object is `F0002`. |
| `encode_jobs_unknown` | `replication` names a label that `NetEncodeJobs` does not hold. `{}` lists the labels that are held. |

## Checking it

- `cargo test -p regia_net --lib encode_jobs`: the same bytes at 1, 2, 4 and 8 workers, a zero budget
  marks nothing, a positive budget counts waits and still returns every result.
- `cargo test -p regia_net --lib host_encode_bytes_match_across_worker_counts`: the ECS host gather's
  section and packet bytes match across worker counts 0, 1, 2, 4 and 8, with and without `NetInterest`.
- `cargo test -p regia_net_soak --test ext_encode_identity`: the pinned serial bytes, the same bytes at
  worker counts 0, 1, 2, 3, 4 and 8, and the same bytes under a 1 ns budget.
- `cargo test -p regia_agent_world --lib net_encode_jobs`: an idle world, a published label, an unknown label
  and bad params.
- `cargo run --release -p regia_net --no-default-features --example net_host_encode_bench -- 64`:
  median milliseconds per tick at that client count, serial (`send_tick`) against 4 jobs, plus the
  encode-job report and `/proc/loadavg`. Pass `128` or `256` the same way. The example does not fail
  on a timing difference.
