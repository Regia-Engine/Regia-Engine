# Net bandwidth profiler per entity and component (agents)

Which entities and components cost the bytes on each connection, how much of it is full state versus delta, and which
relevant entities the send budget starves (`regia_net::replication::byte_profile`; spec 22 T2.3 tools, spec 72 § 10,
ADR-3258). Guide topic `net-bandwidth-profiler`. Server worlds only (dedicated, listen or offline). `net.bandwidth` (book page
[net relevance](net-relevance.md)) stays the always-on per-second view; this profiler is the exact, opt-in one.

## Turning it on

The profiler is **off by default**. Off, the snapshot writer pays one predictable branch per entity record and every
packet is byte-identical to a build without the profiler (`tests/byte_profile.rs` pins the packet hash of the tree
before the profiler existed). Turn it on from code with `regia_net::replication::byte_profile::set_byte_profile(world,
true)` (or insert `NetByteProfile::on(window_ticks, event_capacity)`), or from an agent:

```json
{ "method": "net.profile_bytes", "params": { "on": true, "window_ticks": 300 } }
```

It starts charging at the next send tick. Each connection gets fixed-size rings the first time it is profiled (about
1.3 MiB: 65 536 attribution events, 16 384 starvation events, one row per tick of the window); after that it
allocates nothing per tick (`tests/byte_profile_alloc.rs`). `"on": false` stops charging and keeps what was profiled
readable. A new `window_ticks` drops what was profiled (the rings are sized by it).

## What is charged

Every bit the server's replication writer sends to a connection is charged to `(entity, component, kind)`:

| Kind | What |
|---|---|
| `spawn` | The first spawn record of a copy on that connection. |
| `full` | Full state for a copy the client holds: a spawn record again (resync, scope regained, an expired baseline on the state channel), a resend (`net.resend`), or a component sent whole in an update (it started to match its audience, or it is new on the entity). |
| `delta` | An update against the client's baseline: changed components, the update's own header and transform, ownership changes. |
| `despawn` | A despawn or scope-loss entry. |

Components are the registered type names plus two record rows: `$header` (the entity id, spawn kind, parent,
ownership bits, the entry count, and on the state channel the record's framing) and `$transform` (the transform block,
when one travels). A component row includes its entry header (index, kind and length), so it is what that component
costs on the wire.

Bits that name no entity are the connection's **frame** bits: the section's counts, the tick frame's tag, tick and
(empty) message count, the state frames' headers, the removed-level list of a join, and the padding to whole bytes. For every send tick,
`entity bits + frame bits = 8 × wire_bytes`, where `wire_bytes` are the bytes of the tick's replication datagrams: the
tick frame (not sent on the state channel when its section is empty) and the state frames. Over a run they equal what
the link carried to that client, byte for byte (`attribution_sums_to_the_link_meter_exactly`). Not counted: gameplay
messages that share the tick frame (spec 70 counts them, `net.messages`), input acknowledgments, and the transport's
own framing and encryption (`net.stats`).

## Starvation

A relevant entity whose spawn or delta was a candidate this tick but did not go is one starvation event, with a reason:

| Reason | Meaning |
|---|---|
| `client_rate` | The connection's byte budget (`[net] client_rate_bytes`, or a `net.set_client_rate` override) was used up. |
| `server_rate` | The same, while the server's total outbound cap (`server_rate_bytes`) scales every budget down. |
| `spawn_budget` | `spawns_per_send` spawn records already went this tick. |
| `oversize` | A record larger than a packet waits while another one is on its way (state channel). |

A record held back by its profile's `min_interval_ticks` is not starved: that is its rate. A child
waiting for its parent's spawn and a record exceeding `MAX_ENTITY_STATE_BYTES` are likewise excluded
from starvation counts. Without the relevance
pipeline (`install_net_interest`) nothing is budgeted, so nothing starves. The congestion notches
(`regia_net::congestion`) are a helper for a game's own send path and do not drive replication's budget, so no
reason names them (ADR-3258). Each event records the ticks since the entity was last sent to that connection
(`null`: never sent).

## Methods

### `net.profile_bytes`

`{ "on": bool, "window_ticks"?: 1..3600 }` → `{ on, window_ticks, event_capacity, connections }`.

### `net.bandwidth_entities`

`{ "connection"?: peer, "top"?: 1..1000 (default 32), "window_ticks"?: 1..window }` → per connection:
`connection`, `from_tick`, `to_tick`, `send_ticks`, `wire_bytes`, `entity_bytes`, `frame_bytes`, `spawn_bytes`,
`full_bytes`, `delta_bytes`, `despawn_bytes`, `full_ratio` (spawn + full over spawn + full + delta), `starved_events`,
`truncated`, then `entities` (largest first: `net_id`, `entity` (server entity bits), `bits`, `bytes`, the four kind
byte counts, `starved_ticks`, and `components` largest first) and `starved` (most starved first: `net_id`,
`starved_ticks`, `reason`, `last_starved_tick`, `ticks_since_sent`), `starved_truncated`.

### `net.bandwidth_components`

`{ "connection"?: peer, "window_ticks"?: 1..window }` → per connection the same header, then `components` largest
first: `component` (short name), `type_name`, `bits`, `bytes`, `share` of the entity bytes, and the four kind byte
counts.

Bytes are reported as `bits / 8` (fractional: the writer is bit-packed). Rows are deterministic: ties go by id, then
by component index.

## Windows and truncation

A window is the last `window_ticks` send ticks of the connection, ending at its newest profiled tick. Per-tick totals
(`wire_bytes`, entity and frame bytes, kinds, starvation counts) are exact for any window up to the profiler's.
Per-entity and per-component rows come from the attribution ring: when a window holds more than 65 536 charges (many
entities changing every tick), the oldest are overwritten and `truncated: true` says those rows cover only the newest
part of the window. Ask for a shorter window, or give `NetByteProfile::on` a larger event capacity from code.

## Error codes

`F0002` with `data.reason`:

| Reason | When |
|---|---|
| `net_not_running` | The app has no `regia_net` runtime. |
| `net_not_server` | Called on a client. |
| `peer_unknown` | No connected peer has the `connection` id. |
| `profile_off` | `net.bandwidth_entities` / `net.bandwidth_components` before the profiler was ever turned on. |
| `window_out_of_range` | `window_ticks` is 0, above 3600 (`net.profile_bytes`), or above the profiler's window (the queries). |
| `top_out_of_range` | `top` is 0 or above 1000. |

A missing or wrongly typed parameter is the usual invalid-params error.

## A workflow

1. `net.profile_bytes { "on": true }`, then let the scenario run for a few seconds (`agent.wait` or `wait_until`).
2. `net.bandwidth_components {}`: which component types cost the most, and whether it is spawns, full state or deltas.
   A high `full_ratio` in steady play points at resyncs, scope churn or components that keep re-matching their
   audience.
3. `net.bandwidth_entities { "top": 10 }`: the expensive entities and their breakdown; `net.entity_state` on one of
   them shows its values.
4. Read `starved`: entities that wait on `client_rate` with large `ticks_since_sent` are what the client sees freeze.
   `net.set_client_rate` or a profile's priority changes who waits.
5. `net.profile_bytes { "on": false }` when done.

Out of scope here (spec 72 § 15): per-component priority and entropy coding. The profiler only measures.


<!-- example-calls (ADR-12468) -->
## Example calls

One minimal call per method on this page that is not already shown in a fence above:

```json
net.bandwidth_entities
net.bandwidth_components
```
