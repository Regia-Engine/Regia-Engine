# Net external replication (agents)

Replication of a game-owned simulation (no ECS world) to many clients: `regia_net::external_replication`
(spec 120 § 8.6, ADR-8186). The game owns the `ExternalReplication` value, so the engine cannot find it on its own: the
game publishes its stats under a label into the `NetExternalStats` resource, and agents read them with
`net.external_stats` (ADR-8892). Failures of the replication itself are `ExternalError::code()` values.

## Publishing (the game)

```text
// Once a second is plenty: stats() allocates one row per client.
if tick.0 % 60 == 0 {
    let mut published = world.resource_mut::<NetExternalStats>();
    replication.publish_stats("world", tick, &mut published);
}
```

Insert the resource once (`app.init_resource::<NetExternalStats>()`); without the `ecs` feature `NetExternalStats` is a
plain value your own agent reply can hold. At most 16 labels are kept (`NetExternalStats::MAX_LABELS`): a new label
past that is refused (`publish` returns `false`), an existing one always refreshes; `remove(label)` forgets one.

## `net.external_stats`

Params: `{}` for every published label, or `{ "replication": "<label>" }` for one. Read-only, no socket.

Result: `{ replications: [...] }`, one entry per label, sorted by label. Each entry is `ExternalStats` exactly as serde
writes it (`entities`, `band_radii_m`, `clients` and [`join_wave`](net-join-wave.md)) plus:

| Key | Meaning |
|---|---|
| `label` | The label the game published under. |
| `tick` | The game tick the snapshot was taken at (the stats are as of that tick, not live). |
| `publishes` | How many times the label was published; a value that stops growing means the game stopped publishing. |
| `totals` | Sums over `clients[]`: `clients` (the count), `packets`, `bytes`, `full_packets`, `records`, `omitted`, `tier_held`, `tier_sent` (`[near, mid, far]`), `defer_sent` (`[bypass, overdue, in_flight, normal, spill]`), `budget_skips`, `acks`, `stale_acks`, `relevant`, `hidden`, `charged_bytes`, `charge_clamped_bytes`, `multi_sends`, `merged_baselines`; and over the clients' `join`: `joining` (clients still joining), `join_busiest_second_bytes` (the highest of them), `join_packets`, `join_deflated_packets`, `join_raw_bytes`, `join_wire_bytes`, `join_deflate_ratio` (`join_raw_bytes / join_wire_bytes`, 1 before any joining packet). |

Without the resource, or before the first publish, the list is empty.

```json
{"jsonrpc":"2.0","id":1,"method":"net.external_stats","params":{"replication":"world"}}
```

## What the stats say

`ExternalStats`:

| Key | Meaning |
|---|---|
| `entities` | Entities indexed (keys the game upserted and did not remove). |
| `band_radii_m` | The shared interest grid's band radii, one per spatial class radius. |
| `clients[]` | One row per client, by id. |
| `clients[].peer` | The client's `PeerId`. |
| `clients[].rate` | The rate the budget uses, bytes per second: `min(project, declared, allowance)`, not below 4096. |
| `clients[].ack` | The newest acknowledged baseline sequence (`null` before the first ack). |
| `clients[].counters.packets`, `bytes` | Packets and bytes encoded for the client. |
| `clients[].counters.full_packets` | Packets with no usable baseline (first packet, or acks lost longer than the ring). |
| `clients[].counters.records` | Records packed (adds, updates, removes). |
| `clients[].counters.omitted` | Records the byte budget left for a later send (never lost; their priority grows). |
| `clients[].counters.tier_held` | Updates the distance rate tiers held back. |
| `clients[].counters.tier_sent` | Records sent by tier, `[near, mid, far]`. |
| `clients[].counters.defer_sent` | Records sent by deferral tier, `[bypass, overdue, in_flight, normal, spill]`; all zero under the default `Priority` budget order (see [Slow links](#slow-links-the-deferral-order)). |
| `clients[].counters.budget_skips` | Sends skipped because the budget could not hold a packet header (the budget carries). |
| `clients[].counters.acks`, `stale_acks` | Acks whose baseline was taken, and acks whose baseline was older or no longer held. |
| `clients[].counters.relevant` | Entities the client holds after the last send. |
| `clients[].counters.hidden` | Entities in the client's relevance range that the visibility filter hid from it at the last send (not counted in `relevant`). |
| `clients[].counters.last_budget`, `last_bytes` | The last send's byte budget for its first packet, and the send's bytes (every packet of it). |
| `clients[].counters.charged_bytes` | Bytes the game charged through `ExternalReplication::charge_bytes` (events, chat and other messages it sends to the client outside the replication). |
| `clients[].counters.multi_sends` | Sends that carried more than one packet (a client enabled with `ExternalReplication::set_multi_datagram`, ADR-16291). |
| `clients[].counters.merged_baselines` | Packets whose delta baseline merged the other applied packets of the acknowledged send. |
| `clients[].counters.charge_clamped_bytes` | The part of `charged_bytes` dropped at the debt clamp (`MAX_CHARGE_DEBT_SENDS` sends of budget): above zero means the game sent more than the client's rate covers. |
| `clients[].join.joining` | The client is still in its join window (ADR-16369): from `add_client` until it acknowledges every packet of a send that carried all of its relevant state, or `JoinPacing::max_window_s` (default 10 s). |
| `clients[].join.busiest_second_bytes` | The most bytes the client was sent in one sliding second while joining; at or below `JoinPacing::cap_bytes_per_s` (default 56,320) when the cap is on. |
| `clients[].join.first_state_ticks` | Ticks from the client's first packet to the send that completed its state, once acknowledged; `null` while joining, or when the window timed out. |
| `clients[].join.packets`, `deflated_packets` | Packets sent while joining, and those sent deflated (snapshot packet version 3). |
| `clients[].join.raw_bytes`, `wire_bytes`, `deflate_ratio` | Those packets' bytes before and after deflate, and `raw_bytes / wire_bytes` (1 before any packet, or with `deflate_level` 0). |
| `clients[].seat_health` | Host-side per-seat health and graceful degradation state ([net-seat-health.md](net-seat-health.md), ADR-17190): optional `estimated_client_fps` (omitted when `None`), `ack_interval_ms`, `ack_interval_max_ms`, `credit_limited_ms`, `state_ack_lag_ticks`, `max_state_ack_lag_ticks`, `coalesced_states`, `degradation_tier`, `send_interval_scale`, and `detail_scale`. |

Reading them: `omitted` growing while `last_bytes` sits at `last_budget` means the client's budget is the limit (raise
the rate, lower `max_interval_ticks`, or add tiers); `stale_acks` close to `acks` is normal under reordering; a
`full_packets` count that keeps growing means acks are not arriving (check the uplink and that the client sends
`ExternalAck::to_bytes()`); `budget_skips` above zero means the rate is too low for even a header per send, or that charged bytes are being repaid
(compare `charged_bytes`); `charge_clamped_bytes` above zero means the game's own messages alone went past the rate.

`hidden` is a count only: the stats never name a hidden entity, so an agent cannot learn what a client may not see from
them.

## Visibility (anti-wallhack)

A hard per-client filter (spec 72 § 5.1, ADR-16135): an entity a client may not see is never serialized to that
client, in no record kind (add, update or remove), so neither its id nor its fields reach that client's wire. The
filter runs after relevance and before priority, the record call and the byte budget, so a hidden entity costs no
record call, no budget and no allocation. Three rules, all of which must pass:

| Rule | Set with | Visible when |
|---|---|---|
| Masks | `set_entity_mask(key, mask)`, `set_client_mask(peer, mask)` | `entity_mask & client_mask != 0` (both default to all bits set). |
| Lists | `set_entity_visibility(key, Some(ExternalVisibility { allow, deny }))` | The client is not on `deny` and, if `allow` is not empty, is on `allow` (deny wins). |
| Game predicate | `ExternalSource::visible(key, peer)` | It returns `true` (the default). |

There is no owner exception: hide an entity from its owner only if the game means to. A client that loses sight of an
entity gets a remove at once (no relevance hysteresis) and keeps getting it until it acks a packet without the entity;
when it can see the entity again it gets a whole-state add against a baseline it holds. The per-entity setters return
`false` for a key that is not indexed (upsert it first); a removed key's rule is dropped with it and a reused slot
starts visible. `is_visible(peer, key, source)` applies the same three rules for the game's own event or message
channels (it is `false` for an unknown client or key), so those channels cannot leak what the snapshots hide.

On the client, a complete packet is the whole set the server sends: `ExternalInterpolator::receive` drops any entity
such a packet does not hold, and counts it in `ExternalReceived::removed`. This covers an add that was still in flight
when the entity was hidden (the server's next delta is against a baseline that never held it, so it carries no
remove).

The client side has `ExternalInterpolator::counters()`: `packets`, `decode_errors`, `late` (older than the newest:
kept as a baseline, no samples), `samples`, `snaps` (forward playback jumps), `stale` (packets refused as
`stale_stream` while waiting for a new stream after `reset_stream()`), `resets` (calls to `reset_stream()`, one per
host migration). A `stale` count that keeps growing after a migration means the client still receives the old host's
packets: check that the old connection was dropped.

## Error codes

`net.external_stats`:

| Code | When |
|---|---|
| `external_bad_params` | The params have a key other than `replication`, or `replication` is not a non-empty string. (Params that are not an object are refused by the dispatcher with `F0002`.) |
| `external_unknown` | No snapshot is published under that label (call with `{}` to list the labels). |

`ExternalError::code()` (the replication's own calls):

| Code | When |
|---|---|
| `invalid_config` | A setting is out of range (`ExternalConfig::validate`; the error names the field). |
| `unknown_client` | A call named a client that was never added (or was removed). |
| `duplicate_client` | `add_client` for an id that exists. |
| `unknown_class` | `upsert` named a class index the config does not have. |
| `bad_position` | `upsert` with a non-finite position. |
| `encode_failed` | The codec refused a client's packet: a record does not match the schema. |
| `decode_failed` | The client could not decode a packet; it is dropped and the stream recovers. |
| `stale_stream` | A packet refused after `reset_stream()` while waiting for the new stream: a delta, or a full packet numbered past the decoder's baseline capacity, taken to be from the previous server. |

## Checks an agent can run

- Every client converges: compare `latest(key)` on each client with the server's record for `relevant(peer)`.
- Budget held: per client, `bytes` over a run stays at or under `sends × rate / send_hz`.
- Tier rates: a far entity gets at most one record per `1 / far_hz` seconds (`tier_sent[2]` over time).
- Join pacing (ADR-16369, `ExternalReplication::set_join_pacing`): `join.busiest_second_bytes` stays at or under the cap
  for every client; `join.joining` true long after a join (up to `max_window_s`) means the client's relevant state does
  not fit one send at the capped rate, so the window ends by time instead of by its first full state; a
  `deflate_ratio` near 1 means the packets do not compress (deflate is skipped when it does not shrink one). Old
  decoders refuse deflated packets (`UnsupportedVersion`): bump the game's protocol version or set `deflate_level` 0.
  Tests: `regia_net_soak` test `join_pacing` (the cap for one, two and a late joiner; time to first state; applied
  state identical with deflate on and off), `regia_net` lib tests
  `external_replication::tests::join_pacing_leaves_clients_past_their_window_byte_identical`,
  `external_replication::tests::the_join_window_ends_when_the_first_full_state_is_acknowledged` and
  `external_replication::tests::the_join_window_times_out_at_its_longest`.
- Several packets per send (ADR-16291): with `set_multi_datagram` on, `multi_sends` grows while `omitted` does, and
  `last_bytes` can reach the whole per-send budget instead of `max_packet_bytes`. `merged_baselines` near zero while
  `multi_sends` grows means acks are not arriving for the send's packets. Tests:
  `external_replication::tests::multi_datagram_sends_fill_the_budget_and_join_sooner`,
  `external_replication::tests::a_lost_datagram_resends_only_its_records` and
  `external_replication::tests::multi_datagram_on_bad_wifi_wraps_the_rings_and_converges`.
- Visibility holds: `relevant(peer)` never contains an entity `is_visible(peer, key, source)` refuses, and
  `totals.hidden` is the number of relevant entities the filter withheld at each client's last send.

`net.external_stats` is checked by the `regia_agent` lib test
`net_external_stats::tests::net_external_stats_matches_stats_after_a_seeded_run` (the method's numbers equal
`stats()` after a seeded lossy run) and the `regia_net` lib test
`external_replication::tests::net_external_stats_holds_what_stats_returns_after_a_seeded_run`.

Visibility is checked by the `regia_net` lib tests (all ECS-free):

| Test | What it proves |
|---|---|
| `external_replication::tests::a_hidden_entity_never_appears_on_the_wire_to_that_client_over_600_ticks` | Over 600 ticks on bad-wifi links, an entity hidden by each rule never appears in any record to that client (the wire is walked bit by bit), the allowed client gets it, and every client converges to exactly what it may see. |
| `external_replication::tests::toggling_visibility_mid_stream_stays_consistent_under_loss_and_reorder` | Toggling visibility every few ticks on links with 10 % loss and 15 % reorder: no add or update while hidden, hidden clients drop it, all converge when it is shown again. |
| `external_replication::tests::a_visibility_toggle_run_is_deterministic` | The same seed sends byte-identical packets. |
| `external_replication::tests::an_add_overtaken_by_a_hide_is_dropped_on_the_client` | An add delivered late, after the entity was hidden, is dropped by the next complete packet. |
| `external_replication::tests::the_visibility_rule_follows_netvisibility_precedence_and_costs_hidden_entities_nothing` | Deny over allow, mask rules, unknown keys and clients, slot reuse, and no record call for a hidden entity. |

The cost is recorded (not asserted) by `cargo bench -p regia_net --bench external_visibility` (200 and 1,000 entities,
16 clients; no rule, masks hiding half, the predicate hiding half).

The acceptance test is `regia_net` lib test
`external_replication::tests::two_thousand_entities_sixteen_clients_on_bad_wifi_converge_within_budget_and_tiers`
(run it with `--no-default-features`: no ECS crate in the build).

## Oriented lag compensation

Applies when a game rewinds what a client saw to check its hits against turning vehicles (ADR-16168).

On the client:

- Rotation fields (`QuatSmallestThree`) blend on the short arc and come out unit length. They do not flip at 180° and
  do not drift over a lost sample. The blend is `regia_net::orient::blend_rotation`, the same short-arc normalized lerp
  that `HitHistory` uses for its rewound poses, so the client's drawn turn and the server's rewound turn follow the same
  arc. They are not bit-identical: the client blends decoded, quantized samples a send interval apart, the server
  blends the exact poses of adjacent ticks, and the two normalize with a division and a reciprocal multiply.
- A heading stored as a `Float` in radians must be marked as an angle:
  `interpolator.set_angle_fields(&[heading_field])`. Without this, a heading crossing ±π blends the long way round for
  one sample gap. The setting is client-side and leaves the wire unchanged. A non-`Float` or out-of-range index
  returns `ExternalError::InvalidConfig` (`angle_fields`).
- For each target in a shot, use `sample_view(key, &mut fields)` rather than `sample`. It returns the server tick (with
  a fraction) that the drawn state stands for: the playback tick while it blends, and the held sample's own tick when
  the newest update is late or lost, or playback is at its `max_ahead_ticks` cap. Send that tick with the shot, once
  per target, together with the shot's `playback_tick()`.

On the server:

```text
// One (id, view time) per target the shot names, each bounded before the rewind.
let time = bounded_view_time(view_tick, playback_tick, now, ViewTickLimits::default());
let hit = history.raycast_targets(ray, &[(target_id, time)])?;
```

Always bound the reported ticks with `regia_net::external_replication::bounded_view_time`. Both ticks come from the
client: unbounded, a modified client could name, per target, the moment that target crossed its aim. The bound clamps
the playback tick into `[now - max_rewind_ticks, now]` and each view tick to within `max_hold_ticks` of it. It also
keeps honest shots working: a target the server stops sending because it has not changed (a parked vehicle) is drawn
from its one old sample, whose tick can be older than the history; bounded, it is posed inside the window, where it
has not moved. `ViewTickLimits::default()` is one second of rewind and a quarter second of hold at 60 Hz; size
`max_rewind_ticks` to the worst round trip plus the interpolation delay, in your tick rate.

`raycast_targets` poses each target at its own time, oriented boxes and capsules included, and returns the nearest
hit. A target whose time is outside the history is skipped. The error is returned only if no target could be posed.
An invalid ray gives `Ok(None)`.

Checks an agent can run:

- `cargo test -p regia_net --no-default-features --test oriented_lag_comp -- --nocapture` prints hit rate and false
  positives against what the shooter saw. The runs cover a fast-yawing box-and-capsule target at 100, 150 and 250 ms
  RTT with 3 % loss and jitter. Each run compares the per-target view tick and angle field with the shared playback
  tick and plain float heading.
- `cargo test -p regia_net --no-default-features --lib orient` (antipodal, tiny-angle, half-turn, seam and loss-gap
  cases), `cargo test -p regia_net --no-default-features --lib bounded_view_time` (forged and non-finite ticks) and
  `cargo test -p regia_phys_core --lib history::tests::raycast_targets`.
- Cost at 400 targets: `cargo test --release -p regia_phys_core --test bench_hit_history_targets -- --ignored
  --nocapture --test-threads 1`.

## Slow links: the deferral order

On a link that cannot carry every changed entity every send, the default budget order (`ExternalBudgetOrder::Priority`,
by priority accumulator) spends the budget evenly, so the units next to the player drift as far from the truth as
distant ones. `ExternalConfig::budget_order = ExternalBudgetOrder::Deferral(DeferralOrder::default())` (ADR-16250)
composes an over-budget update in tiers instead, counted in `counters.defer_sent`:

| Index | Tier | What it holds |
|---|---|---|
| 0 | bypass | The client's own entities (`set_owned`) and entities it was never sent: packed first; the packet grows up to one datagram to hold them while the client is not in debt, and later sends pay the overspend back. Own entities also skip the distance rate tiers. |
| 1 | overdue | Entities not sent for `max_stale_ticks` (240: 4 s at 60 Hz; counted from the newest applied record when that send was lost), stalest applied record first. This is why nothing is ever culled. Once sent, an overdue entity waits for its acknowledgement in the lower tiers, so the tier rotates through the overdue entities. |
| 2 | in_flight | Entities whose newest record is still in flight, at most `in_flight_share` (half) of the room the bypass leaves, by predicted drift (below). |
| 3 | normal | The rest, by predicted drift over distance: `wait_s × (speed + 1) / max(distance, near_m)` (`wait_s`: seconds since the entity was last sent), times `in_view_weight` (2) in front of `set_facing` (+Y up; ground plane only). Speed comes from `ExternalSource::speed` or, by default, from the last two send ticks' positions. |
| 4 | spill | In-flight entities past their share: packed after the normal tier, never withheld. |

A deferred entity keeps the last record the client applied, so `ExternalInterpolator` keeps showing it.

Two per-client rate inputs go with it, both host-driven:

- `set_downstream_cap(peer, Some(DownstreamCap::new(bytes_per_second)))`: the budget's rate is at most four fifths of
  the cap (the rest is left for reliable traffic), never below `DownstreamCap::floor` (16 KiB/s by default).
  `clients[].rate` shows the result.
- `StatePace`: feed it one `PaceSample` a second (round trip, outbound loss, state bytes sent) and pass
  `StatePace::rate()` to `set_allowance`. It cuts by a quarter only when the round trip has risen 125 ms over the
  lowest seen AND loss is at least 5 %, holds 5 s, then probes up by a quarter while the rate is half used; a first
  round trip under 20 ms jumps to the ceiling.

Reading the counters: `defer_sent[1]` (overdue) growing steadily means the budget only reaches far entities at the
overdue limit (raise the rate or shorten `max_stale_ticks`); `defer_sent[4]` (spill) above zero means records stay in
flight longer than a few sends (a long round trip or lost acks); all five at zero means the order is `Priority`.

Checks: the `regia_net` lib tests `external_replication::tests::deferral::*`
(`deferral_order_keeps_own_and_new_units_current_and_culls_nothing`,
`deferral_order_culls_nothing_on_a_lossy_delayed_link`, `in_flight_past_the_share_spill_but_are_still_sent`,
`state_pace_cuts_only_when_delay_and_loss_both_rise`, `downstream_cap_gives_state_four_fifths_above_the_floor`);
`deferral_numbers` (ignored) prints the bench table of ADR-16250.

## Where the bytes go

`ExternalReplication::set_byte_profile(window)` counts, per client, the bits of each schema field (the value bits
plus that field's change bit, before any later coding), the records of each kind, and the records and bits of each
class. `window` is `None` (off, the default) or `Some(n)` send ticks with `n` in `1..=3600` (300 when the agent
omits it). The same window again keeps the rings. A different window replaces them. Off drops them. Packets are
byte-identical either way, and the protocol version does not change.

The replication value is not in the world. `net.external_byte_profile` stores a request on `NetExternalStats`. The
game applies it next to `publish_stats`:

```text
replication.apply_byte_profile_request("world", &mut published)?;
replication.publish_stats("world", tick, &mut published);
```

`pending` in the setter result stays true until that call. A publish that the label cap refuses does not store the
profile. `net.external_stats` is unchanged.

### `net.external_bandwidth`

Read, server. Params:

| Param | Meaning |
|---|---|
| `by` | Required. `field`, `class` or `kind`. |
| `label` | Optional published label. Omitted: every label that has a profile. |
| `peer` | Optional client id. Omitted: every published client. A peer in the stats with no ring yet is an empty row list. |
| `window_ticks` | Optional. Newest send ticks to sum, `1..=3600` and no longer than the profile window. Omitted or null uses the profile window. |

```json
net.external_bandwidth {"by": "field", "label": "world", "window_ticks": 60}
```

`field` rows use the schema field name. `class` rows use the class index, or `unknown` when the class was lost.
`kind` rows are `add`, `update`, `remove`, then the overlapping `far` (interest distance) and `forced` (a refresh
that resent the narrowest field). `add`, `update` and `remove` are the wire records the client decoder applies
(spawn, delta, despawn). `update` includes far-tier updates and forced refreshes.

Result: `{ replications: [...] }`, one object per label and client. Each object has `label`, `by`, `window_ticks`,
`peer`, `rows` (`key`, `bits`, `est_bytes`, `records`, `share`), `packet_bytes`, `header_bytes`,
`pre_entropy_bits`, `record_header_bits`, `lifetime_packet_bytes`, `lifetime_header_bytes`,
`lifetime_field_est_bytes`, and `totals` (the same sums `net.external_stats` reports). Field `est_bytes` plus
`header_bytes` equals `packet_bytes` inside the window. The lifetime counters do not roll off, so a run longer
than the window still sums to `totals.bytes`.

A profile that is on but has not sent yet returns zero rows, not `profile_off`.

### `net.external_byte_profile`

Play, server, development builds. Params:

| Param | Meaning |
|---|---|
| `label` | Required published label. |
| `window_ticks` | Optional. Omitted turns the profile on for 300 send ticks. A whole number `1..=3600` turns it on for that many. Null turns it off. |

```json
net.external_byte_profile {"label": "world", "window_ticks": 300}
```

Result: `{ label, window_ticks, pending }`. `window_ticks` is null when the request turns the profile off.

Turn the profile on, let the game send, then read it:

```text
net.external_byte_profile { "label": "world", "window_ticks": 300 }
net.external_bandwidth { "by": "field", "label": "world" }
```

### Errors

| Code | Methods | When |
|---|---|---|
| `external_bad_params` | both | The params are not an object, a key is unknown, or a value has the wrong type. |
| `label_unknown` | both | No snapshot is published under that label. |
| `net_not_server` | both | The process is a pure client. Absent `NetMode` is allowed (offline is a server). |
| `peer_unknown` | `net.external_bandwidth` | `peer` is not one of the published clients. |
| `profile_off` | `net.external_bandwidth` | The switch is off, or no published label has a profile. |
| `window_out_of_range` | both | `window_ticks` is outside `1..=3600`, or longer than the profile window. |
| `dev_only` | `net.external_byte_profile` | The setter was called in a shipping build. |

The editor Net panel lists the same rows when a profile is published (sortable by bytes). The stats overlay adds
one line per client with bytes, the three fields with the most estimated bytes: `ext <label> p<id>: <field> <bytes> B, ...`.
