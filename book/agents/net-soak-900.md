# 900-entity ECS-free soak

The CPU-only `regia_net_soak` integration suite `nine_hundred_ecs_free` runs one `NetServer`,
40 headless `NetClient`s and about 900 replicated entities on the impaired in-process network
(`ImpairedNet`). No `bevy_ecs` is on the simulation path. The server keeps its world in plain
vectors and replicates through `external_replication::ExternalReplication`; every client predicts
its own craft with the ECS-free `PredictionDriver` and interpolates everything else with an
`ExternalInterpolator`. No window, GPU, external server or game content is needed.

```sh
# CI: a light 40-client run plus two negative controls (a stale server record, a drifting client sim).
cargo test -p regia_net_soak --no-default-features --test nine_hundred_ecs_free -- --nocapture
# Evidence: the four rows, each 600 simulated seconds plus a 3-second drain (release build).
REGIA_900_ROW=all REGIA_900_SECS=600 REGIA_900_OUT=rows.jsonl \
  cargo test --release -p regia_net_soak --no-default-features --test nine_hundred_ecs_free \
  -- --ignored --exact soak_900_rows --nocapture
```

`REGIA_900_ROW` is `clean`, `rtt60`, `rtt150`, `thin` or `all` (the default). `REGIA_900_SECS` sets the
moving time in simulated seconds (default 600). `REGIA_900_OUT=<file>` appends each row's numbers
as one JSON line. Wall-clock targets (server tick p95 at most 5 ms, client sim p95 at most 2 ms per frame)
are printed on every run and judged only with `REGIA_900_ENFORCE_TIME=1`, because a shared build host's
load moves them. `REGIA_900_SEND_EVERY=1` sends replication every tick (60 Hz) instead of every second
tick; the mid tier stays at 10 Hz.

On the test machine, use `~/bin/rig-slot.sh cargo ...` from the lane source tree. The suite installs a
counting global allocator, so it is its own test binary.

## The match

| Part | What it does |
|---|---|
| Crafts | 40, one per client, input-driven (throttle and turn every 1.5 s from each client's own sequence), linear drag, walls that reflect |
| Drones | 860 on fixed circular orbits, 20 to 120 m radius |
| Items | A burst of 64 every 4 s next to one craft; each lives 0.5 to 2.5 s on a ballistic path with a ground bounce. A reliable event on `Channel::GAME_RPC` announces each burst |
| Overlap pass | Every entity against every other through the physics query world (`UnifiedQueryWorld::overlap_into` on a `SliceBodyBackend`); the light run tests the 40 crafts only. The slice backend has no broadphase (each query tests every entry), so this stage is a fixed CPU load, not the cost of a broadphase collision step |
| Record | Position quantized to 18 bits per axis over the arena, smallest-three rotation at 10 bits, a 3-way kind |
| Relevance | Spatial radius 1,600 m; rate tiers 30 Hz within 150 m, 10 Hz within 450 m, 2 Hz beyond |
| Budget | The transport's per-client send allowance (`NetServer::send_allowance`) is the replication budget each send tick |
| Own state | Each unreliable message starts with a 37-byte header: the server tick and the client's own craft state, which feeds `PredictionDriver::on_server_state` |

Replication sends every second tick (30 Hz) and caps a client's packet at 1,080 bytes, so the
message with its header fits one datagram. Clients join in waves of 10 every 2 s. At half time five
clients leave gracefully and connect fresh one second later from a rebound address. They are
clients 0 to 4, which in the `thin` row are the five on thin uplinks. The light run reconnects two
clients.

The rows use the same links as the forty-client soak ([Forty-client replication soak](net-soak-forty.md)):

| Row | Client access link, each direction | Thin clients |
|---|---|---|
| `clean` | Clean | None |
| `rtt60-loss1` | 30 ms latency, 1 % loss | None |
| `rtt150-loss3-jitter20-reorder1-dup1` | 75 ms latency, 3 % loss, 0 to 20 ms jitter, 1 % reorder with up to 40 ms hold, 1 % duplication | None |
| `thin-uplink-5` | 30 ms latency, 1 % loss | Clients 0 to 4: 64 kbit/s uplink, 2,000-byte queue |

## What each row reports

Each `SOAK900` line is one JSON row; `SOAK900 bar` lines follow with PASS or FAIL.

- Server tick wall time p50/p95/p99/max in microseconds, whole and per stage (receive, events,
  sim, collide, replicate, send), plus the tick without the overlap pass. Each stage has a
  `soak900_server_*` trace span; the client frame has `soak900_client_frame`.
- Bytes per client per second, down and up, p50/p95/max over the measurement window: endpoint
  payload plus 28 bytes of IPv4 and UDP headers per datagram.
- Message sizes and per-send-tick totals, split into burst ticks (within 1 s of a burst) and steady ticks.
- Replication's own bytes against bytes the game added outside the budget (the own-state header
  and the reliable burst events).
- Corrections and resets per second, and per confirmed-or-corrected server state.
- Client sim microseconds per frame (events, prediction, interpolation and sampling).
- The largest reliable backlog: queued fragments of any one peer, sampled once a second.
- Time to the first full state, for first joins and for reconnects: the client is predicting and
  holds a record for every entity the server holds relevant to it.
- Desyncs: after the drain every connected client must hold the server's last record of every
  relevant entity (position within 0.02 m, rotation dot product at least 0.9995 in magnitude, kind equal),
  no record the server no longer sends it, and a predicted craft equal to the server's.
- Record age by distance tier (near, mid, far): once a second, for each joined client, how many
  milliseconds old its newest record of every relevant entity is. A tier that starves shows here
  before it shows anywhere else.
- Live heap growth over the window, without the impaired network's own statistics.

The bars: no desync, corrections under 1 % (clean, `rtt60`) or 3 % (`rtt150`, thin), every reconnect at
most 5 s, reliable backlog at most 256 fragments, no involuntary disconnects, no send or decode
errors. The full rows add down p95 at most 55 KiB/s per client and heap growth at most 8 MiB.

## Negative controls

- `light_stale_record_is_caught`: the server's record of one drone stays at its spawn pose while
  the drone moves. The end check must report record mismatches.
- `light_client_drift_shows_corrections`: clients predict with 2 % more drag than the server
  steps. The correction ratio must exceed the row's correction bar.

## Agent surface

None. This is a test suite with no runtime feature; there is no agent method to call.
