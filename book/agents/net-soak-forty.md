# Forty-client replication soak

The CPU-only `regia_net_soak` integration suite `forty_clients` runs a dedicated
`server_host::ServerHost` with `TestClock` and 40 headless ECS clients. The existing
`TimedHub` drives receive, gameplay, prediction, replication and flush over `ImpairedNet`.
No window, GPU, external server or game content is needed.

```sh
# CI: four short virtual-time rows, plus fresh-admission, thin-uplink input cadence and
# removed-component buffer regression checks.
cargo test -p regia_net_soak --test forty_clients -- --nocapture
# Evidence: four rows, each 600 simulated seconds, plus a 5-second drain.
cargo test -p regia_net_soak --test forty_clients forty_client_ten_minute_profiles_meet_soak_bars -- --ignored --exact --nocapture --test-threads 1
```

Rows at any length, with a per-client timeline: `REGIA_FORTY_ROW` names the profiles,
comma-separated (default `forty-thin-five`; every named row runs before the first failure
is reported), `REGIA_FORTY_MS` the simulated milliseconds, and `REGIA_FORTY_TRACE=1`
prints every trace period (10 simulated seconds, or `REGIA_FORTY_TRACE_S=<n>` seconds) a `NETSOAK40-HEAP` line (clients, live heap bytes,
harness telemetry bytes, and the live bytes allocated under the server's and the clients'
named heap owners, `server` and `client_processes`) and a `NETSOAK40-TRACE` line per
client: uplink and downlink datagram payload bytes and datagrams per second offered to
the link over that period, cumulative queue
drops, longest queue wait, corrections, predicted ticks, missing and late inputs, lead resyncs and backward clock steps, lead and
RTT error p50, the input send interval, the uplink-overfill flag, and each direction's rate
target, queue delay and round trip with the server's rate cuts, and the client's state-channel
counters (deltas whose baseline it no longer held, record errors, records stored only) with the
resync requests still pending.

```sh
REGIA_FORTY_TRACE=1 REGIA_FORTY_ROW=forty-thin-five REGIA_FORTY_MS=600000 \
  cargo test -p regia_net_soak --test forty_clients forty_client_one_row_from_env -- --ignored --exact --nocapture
```

`REGIA_FORTY_ALLOC=<n>` also arms `regia_core`'s allocation trace, recording one
allocation in `n`. With the trace line on, every 10 s it prints a `NETSOAK40-ALLOCPATH`
line per call path of the clients' live allocations (count and bytes), and
`NETSOAK40-ALLOC` lines for the 25 largest (path, size) groups. The paths are the
process stages (`net_link_receive`, `net_receive`, `net_apply`, `gameplay`,
`net_predict`, `net_send`, `net_link_flush`). A group whose count holds while its bytes
grow is a buffer that keeps growing.

On the test machine, use `~/bin/rig-slot.sh cargo ...` from the lane source tree.
The light variant is an ordinary crate integration test and runs with the soak suite.
The seed is `0x405eed`. Scheduling, impairment and simulation use virtual time; wall
clock is read only for server update cost. No test asserts a wall-time deadline.

The four rows are:

| Profile | Client access link, each direction | Thin clients |
|---|---|---|
| `forty-clean` | Clean | None |
| `forty-rtt60-loss1` | 30 ms latency, 1% independent loss | None |
| `forty-rtt150-loss3-jitter20-reorder1-dup1` | 75 ms latency, 3% independent loss, 0–20 ms jitter, 1% reorder with up to 40 ms hold, 1% duplication | None |
| `forty-thin-five` | 30 ms latency, 1% independent loss | Clients 0–4: 64 kbit/s uplink, 2,000-byte drop-tail queue; unlimited downlink |

RTT labels name propagation latency. Jitter and queues add to measured RTT.
The server access link stays clean and unlimited. The loss probability applies
independently in both client directions.

Ten clients arrive at each of 0%, 12.5%, 25% and 37.5% of the run. The server
moves 320 persistent entities (alternating vehicle/unit categories), using the
position transform path and an explicit world-relevance profile, and spawns
48 items every 120 ticks, each living 45 ticks. Every client owns a predicted
integer drive component and sends alternating movement input. At 50%, clients
0–4 gracefully leave; one simulated second later they connect fresh on the same
impaired endpoints. Their world, schedule and prediction history are rebuilt.
This exercises fresh admission; authenticated resume has its own existing profiles.

Each `NETSOAK40` output line is one JSON row. It records:

- Server update time p50, p95 and max in microseconds, including receive, gameplay,
  prediction, replication, flush and time-harness input bookkeeping. The enclosing
  `ServerHost` control loop and client updates are outside this timing.
- Each client's server bytes per second p50/p95/max, counting the endpoint datagram
  payload plus 28 bytes per datagram for IPv4/UDP. Only nonempty complete seconds
  are sampled, including startup and returning admission. The clean server link
  makes its client's offered downlink traffic the server's output to that client.
- Each client's uplink wire bytes per second (the same accounting, client to server),
  datagrams its access link dropped at a full queue, the longest queue wait a datagram
  met on that link in milliseconds, and the server's missing and late inputs for it.
- Observations of short-lived replicated items on every client, and proof that
  all are retired during the final drain.
- Corrections per measured second, backward clock steps, clock resyncs and
  unexpected disconnects. Counters exclude the harness's two-second warmup on
  each admission and accumulate both sessions for returning clients.
- First complete persistent-state delivery time for all 45 admissions, five
  successful returns, and maximum reliable queued fragments per client, sampled
  from published `net.peers` streams after every server update.
  Full-state delivery times are the first observation on the 100 simulated ms
  sampling cadence, rather than packet arrival timestamps.
- Per-body trajectory validation at every sample using its carried simulation tick,
  and exact comparison of the full body and drive maps on all 40 clients after changes
  stop, all items are removed and neutral input has drained for five seconds. The
  server's ordered state digest is reported too. Settled transform poses must
  also agree with their integer authoritative positions within 1 cm. Live asynchronous snapshots are
  never compared as if they described the same tick.
- Linux process RSS at the settled baseline (45% of the run), end and peak, and
  end-minus-baseline growth. RSS includes all 41 ECS worlds, transport queues,
  retained time-harness telemetry and the system allocator; it is not an engine-only
  heap leak measurement. RSS is absent where `/proc/self/status` is unavailable.
- Live heap bytes over the memory window (below) from `regia_core`'s tagging allocator, which
  the test binary installs: `heap_start_bytes`, `heap_end_bytes`,
  `harness_heap_growth_bytes` (the growth of `TimedHub::telemetry_bytes()`, the
  harness's per-update samples and per-second traffic counters, plus the test's own
  tick timings) and `engine_heap_growth_bytes`, the live growth less the harness's.
  Freed blocks the C allocator keeps resident count in RSS but not here.

The initial correctness pins require 40 connected peers, five successful fresh
returns, every admission's full persistent state within 5,000 simulated ms,
40 complete state checks with zero mismatches, zero involuntary disconnects,
zero backward clock steps, populated prediction measurements and a maximum
reliable backlog of 256 queued fragments, and at most 8 MiB of engine live heap
growth over the memory window. The window opens at 45% of the run and no sooner
than 30 simulated seconds after the last admission wave: a joined peer's state keeps
filling for about 15 s before it holds flat. The 20-second light rows end before
that, so their heap bar is reported skipped (`skipped` set, not gating) and the
600-second rows gate it. Corrections are capped per client at
1% of predicted ticks on the clean/60 ms rows and 3% on the jitter/thin rows,
following the existing soak correction tiers. Timing and RSS numbers are diagnostic;
record the host and build profile beside them.

The agent surface is the existing `net.status` and `net.peers` publication in each
world's `NetAgentState`, and the host's existing `server.status` surface. The test
checks the published server peer rows against the expected 40 clients. The suite
adds no agent method or error code. `TimedHub::rejoin_client` returns a `TimedError`
for invalid indices, active links or failed admission setup; it never replaces an
active world. Reconfigure the client's gameplay schedule after a successful call.

Tracing spans cover `forty_profile`, `forty_host_step`, `forty_authoritative`,
`forty_input`, `forty_predict`, `forty_state_check`, `forty_backlog`, `forty_leave_wave`,
`forty_admission`, `forty_metrics`, `forty_drain_and_check`,
`net_soak_fresh_rejoin`, `net_soak_server_update`, `net_soak_client_update`,
`net_soak_receive`, `net_soak_simulate` and `net_soak_flush`.

Each row serializes the existing `report::Bar` type with the gating ids
`reconnect_within_grace`, `desync_zero`, `clock_monotonic`,
`involuntary_disconnects`, `corrections`, `reliable_backlog`,
`engine_heap_bounded` and `measurements_present`.
Negative controls plant each failure and require its bar to reject it.

Known limit: on the thin row each thin client still has about three late inputs at
each minute's refresh of its measured uplink rate (20-28 over 600 s). A refresh
train holds an input on the 64 kbit/s uplink for up to about 67 ms, and the oldest command of a
thin-cadence frame has about two ticks of margin. With `REGIA_FORTY_TRACE=1` the
`missing` and `late` counters of clients 0-4 step at 64, 124, 184 s and so on
after admission. The ignored `regia_net` test
`a_rate_refresh_train_holds_an_input_under_two_ticks` reproduces it (ADR-16165).
