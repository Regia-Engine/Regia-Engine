# Tracking simultaneous joins

Read the server after each fixed update when investigating a batch of connections.
A later idle tick reports zero work, so a once-per-second sample can miss the burst.

```text
net.stats {}
net.external_stats { "replication": "world" }
```

The session result contains `join_wave` on a server and `null` on a client or idle
session. A game with its own simulation can call `ExternalReplication::publish_stats`
after each send. Read `replications[].join_wave` on the matching label and check its
`tick` and `publishes` to confirm it is current. Both methods are read-only.

| Field | Session server | External replication |
|---|---|---|
| `joiners_pending` | Peers ready for the current map whose snapshot has yet to start | Active join windows, including seats waiting for acknowledgment |
| `full_snapshots_encoded` | Snapshot providers started in the last update, including empty snapshots | Distinct full sends encoded on this tick. Sibling packets and other recipients of a shared send add no work to the count. |
| `pacing_delay_ticks` | Longest wait among peers dispatched or still queued in that update | Longest budget wait among joining peers skipped or served on this send. Skips include the interval to the next scheduled send. |

Delays are in fixed server ticks. A session dispatches ready peers in arrival order.
It starts up to eight snapshots per update and stops starting more after framing
256 KiB, including rules. It finishes a snapshot that crosses that threshold. For
example, after sixteen small simultaneous requests the first update can report eight
started, eight pending and a delay of one tick. The next update serves those eight.
Travel and link replacement cancel old readiness.

A peer can leave the ready queue while its rules are still in transit. Read
`net.rules_transfer {}` on that client and compare `bytes_received` with
`total_bytes`. The same `rules_transfer` block is available in `session.state`
and `net.play_feel`.

For an external world, forty identical first views can produce one full encode.
Each recipient still has its own packet and byte counters. Compare the per-tick work
with changes in `totals.full_packets`. Different visibility, budgets or acknowledgment
history can require separate encodes. Field-level byte profiling also runs encoders
individually to measure each client's bits. If pending peers persist, inspect their
`join` and `counters.budget_skips` fields in [external replication](net-external-replication.md)
and their [seat health](net-seat-health.md).

A missing session resource returns `net_not_running`. On `net.external_stats`, a bad
request returns `external_bad_params`, and an unpublished label returns `external_unknown`.
Pass `{}` to list the available replications.

## Reproducing a wave

Run `cargo test -p regia_net --test join_wave -- --test-threads 1 --nocapture` for
forty loopback clients and 384 entities. Use an optimized build to compare costs.
Times cover server receive, admission, fixed step, replication and flush. All clients
begin connecting on the same tick. The encrypted cases retain the server's limit of
eight key exchanges per receive. The relayed case uses forty allocation ports and
reports both directions of relay forwarding separately from server time.

Repeat with `REGIA_JOIN_TRACE=1` to collect inclusive span totals independently.
Compare `regia_net::snapshot_encode` and `regia_net::snapshot_deflate` with
`regia_net::external_encode_client`. A reduction in the first two counts with the
same number of client sends shows reuse. `regia_net::snapshot_baseline` is nested
inside encoding. `regia_net::session_rules_transfer` is part of session snapshot
time. The checks use state, counts and packet equality, so timing noise cannot
change their verdict.
