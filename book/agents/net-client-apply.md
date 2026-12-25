# Net client apply budget (agents)

<!-- index: Client apply budget -->
<!-- index: Snapshot apply | see: Client apply budget -->

What one client spends each frame to take in the server's state: receive and decode, delta apply, spawn and despawn
bursts, interpolation upkeep and prediction rollback (ADR-16184). The server side of the same budget is in
[Net state channel (agents)](net-state-channel.md). The rollback itself is in [Net prediction (agents)](net-prediction.md).

## The spans

Each client phase has a `tracing` span, so a Tracy capture or the bench below shows where a frame goes:

| Span | Phase |
|---|---|
| `net_messages_receive` | read the inbox: decrypt, unframe, queue tick and state frames |
| `net_apply_tick` | apply queued tick frames (the reliable stream) |
| `net_apply_state` | decode and apply state frames (the acknowledged state channel) |
| `net_reconcile` | compare the newest server tick with the prediction history |
| `net_resim` | roll back and re-run predicted ticks |
| `net_interp` | interpolation buffer upkeep and blends |

## Steady-state allocation

The apply path allocates nothing per frame once it is warm: a client receiving moving entities and interpolating
them makes zero heap allocations in `net_receive`, `net_apply` and `net_interpolate` per frame. How it stays there:

- The component and message registries are shared (`Arc`) by the apply systems, not copied per frame.
- Decoded component lists and decoded values are recycled. A version leaving an entity's state ring gives its list
  back to a pool, and a decode reuses the value it replaces when nothing else holds it.
- Frame bytes move from the datagram into the apply queues; the inbox and the queued-state list are reused.
- An interpolation step value is kept typed in `NetStepValues<C>` on the entity. The step queue holds a plain
  function pointer (`StepApply`), not a boxed closure.
- A bare spawn inserts its marker components and `Transform` as one bundle, so the entity moves archetypes once.
- The client's interpolation, blend, steady-copy and level-unbound passes borrow their query states from the world's
  `QueryStateCache` instead of building them each frame. A new archetype (a component type first seen on a copy)
  rebuilds them once.

The prediction step and the rollback re-run are not part of this budget: they still allocate, in proportion to the
predicted entities and the re-run depth.

Warm-up (the first frames of a session and the first visit of an entity count) still grows buffers. Spawns allocate
the entity's components and ring. `tests/client_apply_alloc.rs` asserts the zero, with an allocation counter, not a
timer.

## Resimulation cap

A frame runs at most one rollback. `ClientPrediction::max_resim_per_frame` (default `INPUT_HISTORY_TICKS`, 128)
bounds how many ticks it re-runs. A rollback deeper than the cap moves every predicted entity to the server's state
without re-running: it is a reset and a snap, and `stats.resim_capped` counts it. `net.prediction` reports
`resim_ticks_max`, the deepest re-run so far. That is the measured bound on per-frame resimulation work: its cost is
`resim_ticks_max` times the cost of one predicted tick. At a 200 ms round trip with a 20 Hz state the depth is about
20 ticks. A game whose predicted step is expensive can lower the cap; the trade is a visible snap on a deep
correction instead of a long frame.

## The bench

`crates/regia_net/examples/net_client_apply_bench.rs` measures one real client against a dedicated server with an
army of moving units and synthetic peers. The client predicts one body, and squads leave and re-enter its relevance.

```text
cargo run --release -p regia_net --example net_client_apply_bench -- \
    [units=400] [peers=40] [rtt_ms=100] [ticks=3600] [send_every=3] [squad=25] [burst=60]
taskset -c 0-3 target/release/examples/net_client_apply_bench 400 40 200
```

It prints p50, p95, p99 and max per phase and per span, in microseconds, and the allocations per frame. Frames are
classed as steady, spawn burst, despawn burst and resim. Pin it to four cores for a handheld-class client. The
before and after numbers and the stated bound are in ADR-16184.

## Diagnostics

| Method | Keys | What they show |
|---|---|---|
| `net.prediction` | `resim_ticks_max`, `resim_capped` | the deepest rollback re-run so far (the per-frame resimulation bound) and the rollbacks past `max_resim_per_frame` that moved to the server's state without re-running |
