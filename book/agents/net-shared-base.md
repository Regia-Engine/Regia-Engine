# Net shared base (agents)

`regia_net::shared_base` (ADR-16965, ADR-17260) lets a server that sends predictive state deltas share
stepped public prediction across seats. Each send advances up to `max_bases` public states
and derives each seat's delta from the state it shares with other seats. The
game-developer page is [Sharing prediction across seats](../user-guide/networking-shared-base.md).
The game owns the `SharedBase` value, so the engine cannot find it on its own: the game publishes
per-tick counters via `SharedBase::publish_counters` and full per-seat snapshots
via `SharedBase::publish_stats` into `NetSharedBaseStats`. Agents read them through
`net.shared_base_stats`, `net.stats` (`shared_base`), and `net.play_feel` (`shared_base`).

## Publishing (the game)

```text
// Each tick updates the live summaries. A label allocates storage on first use.
shared_base.publish_counters(&mut world.resource_mut::<NetSharedBaseStats>(), "state");

// Capture per-seat rows once per second at 60 Hz.
if tick.0.is_multiple_of(60) {
    shared_base.publish_stats(&mut world.resource_mut::<NetSharedBaseStats>(), "state");
}
```

Insert the resource once (`app.init_resource::<NetSharedBaseStats>()`); without the `ecs` feature it is a plain value
your own agent reply can hold. At most 16 labels are kept (`NetSharedBaseStats::MAX_LABELS`): a new label past that is
refused (`publish_stats` and `publish_counters` return `false`), an existing one always refreshes; `remove(label)`
forgets one. Full stats name every seat's view mask, so publish them on the server only, never on a player's machine.

## `net.shared_base_stats`

Pass `{}` for all full snapshots, or `{ "label": "<label>" }` for one. This read-only method opens no socket.
Each row keeps the counters captured with its seat data. Between full reports, `publish_counters`
updates the summaries in `net.stats` and `net.play_feel`. A label with only live counters appears
in those summaries until its first full snapshot is published.

```json
{"jsonrpc":"2.0","id":1,"method":"net.shared_base_stats","params":{"label":"state"}}
```

Result: `{ bases: [...] }`, one entry per label, sorted by label. Without the resource, or before the first publish, the
list is empty. Each entry:

| Key | Meaning |
|---|---|
| `label`, `publishes` | The label, and how many times it was published. A count that stops growing means the game stopped publishing. |
| `sends`, `tick`, `base_tick` | Sends so far, the last send's tick, and the primary frame it was predicted from (`null`: every seat got a full snapshot). |
| `steps_last`, `world_steps`, `steps_per_tick` | World steps the game reported for the last send, in all, and per tick between the first and the last send. |
| `distinct_bases`, `distinct_bases_max`, `max_bases` | Distinct bases stepped in the last send, peak distinct bases stepped so far, and the configured cap (`SharedBase::set_max_bases`, default 4). |
| `fallbacks_last`, `fallbacks_total` | Seats that fell back to a full snapshot in the last send and in all (stalled past `max_lag_ticks`, new seats, or overflow past `max_bases`). |
| `chain_reuses_last`, `chain_reuses_total` | Distinct bases that continued a cached prediction chain in the last send and in all instead of re-stepping from scratch. |
| `frames` | Sent frames still kept for acknowledgement. |
| `public_ranges`, `private_ranges` | Ranges in the last frame. Private ones are counted over all seats. |
| `unsettled` | Public ranges whose shared value is still a prediction because a send deferred them. |
| `delta_bytes`, `encode_bytes_total`, `send_us` | The last send's delta bytes over all seats, cumulative encoded bytes across all sends, and the wall-clock time of `SharedBase::send` / `send_steps` in microseconds. |
| `seats[]` | One row per seat, by peer id. |
| `seats[].peer`, `view_mask` | The seat's `PeerId` and its 64-bit view mask. |
| `seats[].on_base`, `acked_tick` | Whether the last send used a shared base for it (`false`: a full snapshot), and the newest kept frame it acknowledged. |
| `seats[].overlay_ranges`, `overlay_bytes` | Private ranges it holds at an older value than the last frame's, or not at all, and the bytes stored for them. |
| `seats[].deferred`, `carried` | Ranges the last send deferred for this seat alone, and public ranges it corrected for this seat but not for every seat. |
| `seats[].delta_bytes`, `kept`, `changed`, `inserted`, `dropped` | The last delta: its length and how many ranges of each kind. |
| `seats[].sends`, `full_sends` | Sends encoded for the seat, and how many were full snapshots. |

## Summary in `net.stats` and `net.play_feel`

Both `net.stats` and `net.play_feel` include a `shared_base` object aggregated across every label
published into `NetSharedBaseStats` (`null` when unpublished):

```json
{
  "labels": ["state"],
  "tick": 120,
  "sends": 40,
  "steps": 3,
  "steps_total": 117,
  "distinct_bases": 1,
  "distinct_bases_max": 2,
  "max_bases": 4,
  "fallbacks": 2,
  "fallbacks_total": 80,
  "encode_bytes": 14820,
  "encode_bytes_total": 592800,
  "chain_reuses": 1,
  "chain_reuses_total": 38
}
```

## Reading them

- `distinct_bases` counts the public states stepped on the last send, including rollover
  predictions. A cold anchor can require several ticks of simulation in one send.
  `steps_per_tick` averages that work over the elapsed simulation ticks.
- `distinct_bases` staying at 1–2 while `chain_reuses_total` grows confirms that seats with spread
  RTTs share chained bases without re-stepping from scratch or triggering rollover spikes.
- `fallbacks_last` matching only stalled or joining seats confirms that live seats with distinct
  base ticks are staying on delta bases rather than falling back to full snapshots.
- `carried` above zero on most seats at every send means single seats defer public ranges. Defer them for everyone.
- `unsettled` that only grows means the game defers the same ranges again and again. Send
  `SharedBase::unsettled_keys()` first, oldest first.

## Error codes

| Code | When |
|---|---|
| `shared_base_bad_params` | The params have a key other than `label`, or `label` is not a non-empty string. |
| `shared_base_unknown` | No snapshot is published under that label (call with `{}` to list the labels). |

## Checking it

- `cargo test -p regia_net --no-default-features --lib shared_base`: single- and multi-base
  byte equality with the per-recipient path, receiver mirror reconstruction with masked fields,
  hidden-state non-interference, worker-count determinism, and `SharedBaseCounters`.
- `cargo test -p regia_net --no-default-features --test shared_base_scale`: 20-seat, 600-unit
  spread-base (0–12 ticks + 2 stalled 30+ ticks) integration proof and ignored release timing bench.
- `cargo run --release -p regia_net --no-default-features --example net_shared_base_bench -- 300 8`: world steps per tick
  and delta cost at 8, 20 and 40 seats, against one base per seat. It fails when any seat's bytes differ.
- `cargo test -p regia_agent_world --lib net_shared_base_stats` checks the three agent methods, their
  keys and error codes. It also advances the live summary from tick 12 to 60 and verifies
  that the seat report stays at tick 12 until the next full publication.
- `cargo test -p regia_net --test state_channel alpha60` checks the default ECS sender and
  receiver independently against recorded protocol 5 datagrams. This covers the original
  channel negotiation, spawn, health update, removal and acknowledgements.
