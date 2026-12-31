# Networking a game-owned simulation: what it costs on the wire

This page is for a game that keeps its own simulation (no `regia_ecs`) and replicates it through
`regia_net::external_replication` ([Networking](networking.md#a-sim-outside-the-ecs-the-snapshot-codec)). Before you
build the netcode, record your state for a few seconds and measure it. The `encode_trace` example replays a recorded
trace through the encoders and budget code that ship in `regia_net`, so the numbers are what the game will send.

`encode_trace` is an offline tool you run on your own machine. It has no agent-protocol surface. To see the bytes of
a running server, use `net.external_stats` ([Net external replication (agents)](../agents/net-external-replication.md)).

## Measure your own states

```text
cargo run -p regia_net --example encode_trace                                  # the synthetic match below
cargo run -p regia_net --example encode_trace -- --write-trace start.trace     # write it, to see the format
cargo run -p regia_net --example encode_trace -- --trace my.trace --event-kinds 1,2 --out my-report.md
```

Record one line per entity per tick from your simulation into a `regia-trace 1` file:

```text
regia-trace 1
hz 60
kind 0 vehicle 1500 1          # kind <tag 0..=255> <name> [radius_m | world] [priority]
kind 1 shell 600 2
view 0 1                       # view <client> <entity>: client 0 watches from entity 1
tick 0
s 1 0 10 3 -4 0 0 0 1 12 0 0 00ff1003   # spawn: id kind position(3) rotation(4) velocity(3) [opaque hex]
tick 1
u 1 10.2 3 -4 0 0.01 0 1 12 0 0 00ff1003 # update: id position rotation velocity [opaque hex]
d 7                                       # despawn: id
```

- `hz` is your simulation tick rate. Each send rate you measure (`--send-hz 20,30`) must divide it.
- A `kind` line sets the relevance radius each client gets for that kind (`world` means everywhere) and its priority
  under a budget. Use the radii you plan to ship.
- A `view` line ties a client's viewpoint to an entity, usually the player's own vehicle. One trace measures every
  client at once.
- The opaque hex field holds the bytes your game sends as they are (health, ammo, flags). Leave it out when there are
  none.
- Write only the entities that changed in a tick. An entity keeps its last state until a `u` or `d` line names it.

The report has one table per projectile mode. Each row is one method at one send rate:

| Method | What it counts |
|---|---|
| raw f32 | Every relevant entity every send: id, kind, position, rotation and velocity as raw `f32`, plus its opaque bytes. This is the cost of sending the simulation as it is. |
| transform record, absolute | The quantized transform record of the ECS path (`replication::transform_record_bits`, `Movement` mode), plus the id and opaque bytes, every send. |
| transform record, delta | The same record as a delta against the previous send to that client. This assumes perfect acknowledgement. |
| external, acked deltas | `ExternalReplication` with no budget. Acknowledgements from an `ExternalInterpolator` arrive one round trip later (`--rtt-ms`, and `--loss` for lost packets). |
| external, budget N KiB/s | The same with the per-client budget, the packet limit (`--mtu`) and the default distance rate tiers. The age table shows how long deferred records waited. |

Every row includes the 10-byte packet header, so the rows compare like for like. "Events" columns are the spawn and
end messages of the event mode. They travel in your own frame next to the state packet.

## The numbers for a large vehicle match

The default run synthesizes a match and measures it: 30 seconds at 60 Hz with 8 clients, 200 hover vehicles over a 2 km
map, a wave of 64 more units spawned in one tick (264 at most), shells with about 73 live on average and 340 fired in the
busiest second, and about 38 live rockets. Positions are quantized to 1 mm, the round trip is 100 ms and no packets are
lost. All figures are bytes per client per second over one-second windows. Your own trace gives your own numbers. These
show the shape.

**(a) Every projectile replicated as an entity:**

| Method | Hz | Mean B/s | p95 B/s | Max B/s | Max packet B | Deferred |
|---|---:|---:|---:|---:|---:|---:|
| raw f32 | 20 | 223,705 | 293,230 | 466,830 | 25,110 | - |
| transform record, absolute | 20 | 117,045 | 152,671 | 277,393 | 15,028 | - |
| transform record, delta | 20 | 70,815 | 90,955 | 193,294 | 10,569 | - |
| external, acked deltas | 20 | 91,538 | 119,229 | 206,302 | 11,230 | - |
| external, budget 32 KiB/s | 20 | 18,346 | 23,867 | 23,930 | 1,200 | 22.8 % |
| raw f32 | 30 | 335,624 | 439,755 | 698,310 | 25,110 | - |
| transform record, absolute | 30 | 175,561 | 228,795 | 414,551 | 15,030 | - |
| transform record, delta | 30 | 102,129 | 131,057 | 282,473 | 10,336 | - |
| external, acked deltas | 30 | 137,340 | 178,831 | 308,516 | 11,230 | - |
| external, budget 32 KiB/s | 30 | 24,560 | 32,770 | 33,858 | 1,200 | 25.6 % |

**(b) Shells and rockets sent once as spawn events, vehicles as entities.** The event columns are the spawn and end
messages. They are the same for every method at one send rate. The budgeted row charges them to each client's budget
with `charge_bytes`:

| Method | Hz | Mean B/s | p95 B/s | Max B/s | Max packet B | Events mean / p95 B/s | Total mean B/s | Deferred |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| raw f32 | 20 | 190,047 | 258,920 | 258,920 | 12,946 | 675 / 1,943 | 190,722 | - |
| transform record, absolute | 20 | 96,745 | 132,300 | 132,364 | 6,679 | 675 / 1,943 | 97,420 | - |
| transform record, delta | 20 | 58,525 | 80,162 | 81,060 | 5,183 | 675 / 1,943 | 59,200 | - |
| external, acked deltas | 20 | 77,856 | 106,284 | 106,856 | 5,595 | 675 / 1,943 | 78,531 | - |
| external, budget 32 KiB/s, events charged | 20 | 14,522 | 20,219 | 21,856 | 1,200 | 675 / 1,943 | 15,197 | 3.8 % |
| raw f32 | 30 | 285,078 | 388,380 | 388,380 | 12,946 | 681 / 1,869 | 285,759 | - |
| transform record, absolute | 30 | 145,117 | 198,450 | 198,514 | 6,679 | 681 / 1,869 | 145,798 | - |
| transform record, delta | 30 | 84,060 | 115,185 | 116,223 | 5,183 | 681 / 1,869 | 84,742 | - |
| external, acked deltas | 30 | 116,791 | 159,426 | 160,270 | 5,595 | 681 / 1,869 | 117,472 | - |
| external, budget 32 KiB/s, events charged | 30 | 18,867 | 27,220 | 30,883 | 1,200 | 681 / 1,869 | 19,549 | 4.4 % |

One spawn event is 19.9 bytes of codec payload and one end event 5.0 bytes, plus about 3 bytes of framing each.

**Bytes per entity, by kind and method (20 Hz; 30 Hz is within a byte):**

| Kind | raw f32 | transform record, absolute | transform record, delta | external, acked deltas |
|---|---:|---:|---:|---:|
| hover vehicle | 49.0 | 24.9 | 15.1 | 20.0 |
| shell | 45.0 | 30.0 | 23.6 | 20.6 |
| rocket | 45.0 | 22.5 | 5.3 | 12.5 |

**Update age under the 32 KiB/s budget**, in ticks at 60 Hz (and milliseconds), for the entities a client holds:

| Projectiles as | Hz | near p95 | near max | mid p95 | mid max | far p95 | far max |
|---|---:|---:|---:|---:|---:|---:|---:|
| entities | 20 | 9 (150 ms) | 27 (450 ms) | 9 (150 ms) | 75 (1250 ms) | 27 (450 ms) | 153 (2550 ms) |
| entities | 30 | 6 (100 ms) | 20 (333 ms) | 8 (133 ms) | 66 (1100 ms) | 28 (467 ms) | 140 (2333 ms) |
| spawn events | 20 | 0 (0 ms) | 6 (100 ms) | 6 (100 ms) | 9 (150 ms) | 27 (450 ms) | 33 (550 ms) |
| spawn events | 30 | 0 (0 ms) | 4 (67 ms) | 4 (67 ms) | 6 (100 ms) | 28 (467 ms) | 32 (533 ms) |

What the tables say:

- **Quantize before anything else.** The transform record halves a raw vehicle (49 to 25 bytes), and a delta against
  the previous send takes it to about 15 bytes.
- **Acknowledged deltas cost more than ideal deltas.** The delta row assumes every packet arrives and is acknowledged
  at once. Real deltas are taken against the last state the client acknowledged, a round trip old, so they cover more
  movement: 20 bytes per vehicle instead of 15. Plan with the acked row.
- **Without a budget nothing here fits a player's link.** Even the acked row is 78 to 137 KB/s per client, and the
  server sends that to all 8 clients. A budget is not optional at this size.
- **At 20 Hz the packet limit binds before the budget.** The budget sends one packet of at most `max_packet_bytes` per
  send, so 20 sends of 1,200 bytes cap a client at 24,000 B/s, below the 32 KiB/s budget. At 30 Hz the budget binds
  (p95 32,770 B/s). Raise `max_packet_bytes` (within your path MTU) or the send rate to use a larger budget.
- **Spawn events are what make the budget work.** With projectiles as events, the share of due records the budget
  defers falls from about a quarter to about 4 %, the oldest far record falls from 2.5 seconds to about half a second, and a
  near entity's p95 age is 0. The events themselves cost under 2 KB/s per client even in the burst.

## Spawn events for projectiles

A projectile that flies a known path does not need a record every send. Send one message when it is fired, with its
origin, direction, speed, tick and kind, and let each client integrate it. Send a second message when it hits or
expires, so the client removes its copy at the right place. A shell then costs two small messages instead of one record
per send for its whole flight. In the measured match that is the difference between the two tables above.

This path exists today with no new API:

1. Derive `NetMessage` for the two messages. Quantize the fields so they stay small, for example
   `#[replicate(quantize(min = -2048.0, max = 2048.0, bits = 22))]` on each origin axis of a 4 km map,
   `#[replicate(unit_vec(bits = 16))]` on the direction and `#[replicate(quantize(min = 0.0, max = 1024.0, bits = 14))]`
   on the speed. The `ProjectileFired` and `ProjectileEnded` messages in `encode_trace.rs` are a complete pair.
2. Register both on a `NetMessageRegistry`, in the same order on every process.
3. Encode each with `codec::encode_to_vec` and send the registry index plus the bytes inside your game's
   `NetGame::Message` on the reliable channel ([Using regia_net without the ECS](networking.md#using-regia_net-without-the-ecs)).
   Send the spawn to the clients that would see the projectile, and send the end to the clients that got the spawn.
4. Do not `upsert` the projectile into `ExternalReplication`. The client spawns its own copy from the message and
   steps it with the same integration your server uses.

A long-lived projectile that steers (a guided missile) is better as an entity, because its path is not known from the
spawn.

Two methods on `ExternalReplication` choose the clients for a spawn and keep its bytes inside each client's rate
(ADR-16219):

<!-- ignore-reason: fragment: `repl`, `muzzle`, `SHELL_CLASS` and `send_fired_message` come from the game's own frame and registry -->
```rust,ignore
// Once, at start-up: room for every client, so the query never allocates.
let mut targets: Vec<PeerId> = Vec::with_capacity(max_clients);

// When a shell is fired:
repl.relevant_clients(muzzle, SHELL_CLASS, &mut targets)?;
for &peer in &targets {
    let bytes = send_fired_message(peer, &fired); // your frame, your reliable channel
    repl.charge_bytes(peer, bytes)?;
}
// Remember `targets` for this shell and send `ProjectileEnded` to the same clients later.
```

- **`relevant_clients(position, class, &mut out)`** fills `out` with the clients that an entity of that class at that
  point would reach on the next `send_tick`, in client id order. It asks the replication's own interest grid with the
  class's radius, so a spawn goes to exactly the clients that would have received the projectile as an entity. A
  point has no history, so the smaller entry radius applies (the radius without the hysteresis margin). An entity a
  client already holds keeps the larger exit radius, so a client at the edge can hold an entity and still not be named
  for a new spawn there. A `World` class names every client. The query allocates nothing when `out` has room for every
  client.
- **`charge_bytes(peer, bytes)`** takes bytes you sent to a client outside `send_tick` from that client's budget. The
  next sends have less room and defer more entity records; nothing is culled, and every deferred entity still
  arrives. Charge what you sent, framing included. A debt is clamped at `MAX_CHARGE_DEBT_SENDS` (4) sends of budget,
  so one large message cannot silence a client for long. The bytes past the clamp go over the rate and are counted in
  `charge_clamped_bytes`. Charging a client that is not connected returns `ExternalError::UnknownClient`.
- `net.external_stats` reports `charged_bytes` and `charge_clamped_bytes` per client and in the totals.

Neither method adds a channel or changes the wire format.

### Through a burst

In event mode the report ends with a burst table. It covers the busiest second of the match: 340 shells fired, 300 of
them in the extra burst. Each send counts the state packet plus the event messages, and each one-second window counts
the whole link. The burst budget is `--burst-kib` (default 55 KiB/s), and the packet ceiling is `--burst-packet`
(default 32,000 bytes), so the rate binds rather than the MTU. Age is the update age of held entities over every
distance band, in ticks at 60 Hz.

| Method | Hz | Send p99 B | Send max B | Link mean / p99 / max KiB/s | Deferred | Age p99 / max |
|---|---:|---:|---:|---:|---:|---:|
| no budget | 20 | 5,373 | 5,650 | 76.7 / 104.5 / 104.9 | - | - |
| budget 55 KiB/s, events not charged | 20 | 2,619 | 3,417 | 15.0 / 23.0 / 23.9 | 0.5 % | 27 / 27 |
| budget 55 KiB/s, events charged | 20 | 2,619 | 3,417 | 15.0 / 23.0 / 23.9 | 0.5 % | 27 / 27 |
| no budget | 30 | 5,359 | 5,642 | 114.7 / 156.5 / 157.0 | - | - |
| budget 55 KiB/s, events not charged | 30 | 2,187 | 3,384 | 19.2 / 30.2 / 32.6 | 1.3 % | 28 / 28 |
| budget 55 KiB/s, events charged | 30 | 2,187 | 3,384 | 19.2 / 30.2 / 32.6 | 1.4 % | 28 / 28 |

With spawn events, the default distance rate tiers and a budget, no client goes past 3.4 kB in one send or 33 KiB/s
in any second of the burst. At this size the tiers do most of the work and the 55 KiB/s budget rarely binds, so
charging changes little. The ages of 27 and 28 ticks are the far tier's 2 Hz interval.

Charging matters when the budget binds. The same match with `--burst-kib 16`:

| Method | Hz | Link mean / p99 / max KiB/s | Deferred | Age p99 / max |
|---|---:|---:|---:|---:|
| budget 16 KiB/s, events not charged | 20 | 14.3 / 22.6 / 22.8 | 19.7 % | 33 / 78 |
| budget 16 KiB/s, events charged | 20 | 14.0 / 16.8 / 16.8 | 25.3 % | 42 / 90 |
| budget 16 KiB/s, events not charged | 30 | 15.8 / 23.5 / 23.5 | 48.8 % | 42 / 84 |
| budget 16 KiB/s, events charged | 30 | 15.2 / 16.1 / 16.5 | 54.0 % | 48 / 110 |

Without charging, the burst's events ride on top of a full budget, and the link peaks 43 to 47 % over the rate. With
them charged it stays within 5 % of the rate; the carry lets one send run over. The price is the deferral: about 5
points more records wait, and the p99 age grows by 6 to 9 ticks (100 to 150 ms). Nothing was clamped in either run.

## A budget that defers, never culls

A per-client budget (`ExternalConfig::rate`, in bytes per second) does not drop entities. Every relevant entity keeps
a priority that grows each send it is not written. The budget writes the highest priorities first, and the rest wait
for a later send. An entity that waited is ranked higher next time, so it always arrives, only later.

- `rate` is the project's rate. `set_declared_rate` lowers it for a client that asked for less, and `set_allowance`
  takes your congestion controller's figure. The client gets the lowest of the three, never below the engine's floor.
- `max_packet_bytes` caps one packet. A send that has more to say than one packet holds defers the rest, unless the
  client has several packets per send (below).
- `ExternalClass::rate_tiers` slows distant entities before the budget has to: with `RateTiers::default()` an entity
  within 150 m is written every send, one within 600 m every third send, and one farther out at 2 Hz.
- `ExternalClass::max_interval_ticks` forces a record after that many ticks without one, ahead of everything else.
  Set it on kinds whose clients must not go stale (the player's squad, objectives).
- `ExternalClass::priority` ranks kinds against each other. In the measured match vehicles have priority 1 and shells and
  rockets 2, so a burst of projectiles is sent before vehicles that moved a little.

The age table under each budgeted row shows how long a deferred record waited, by distance band (near is under
`near_m`, mid under `mid_m`, far beyond). Watch the near band: if its p95 age is more than two or three sends, raise the
rate or lower the priority of the kinds that crowd it out. Far records waiting several sends is the budget working
as intended.

### Several packets per send

When a client's per-send budget is larger than one packet (48 KiB/s at 30 sends per second is about 1,600 bytes per
send, against a 1,200-byte packet), one packet per send leaves part of the budget unused. Far entities then wait
longer than they need to, and a rejoin takes longer. `set_multi_datagram` lets a send carry several packets
(ADR-16291):

<!-- ignore-reason: fragment: `repl` and `peer` come from the surrounding setup; the call is covered by regia_net's external_replication tests -->
```rust,ignore
// After your handshake confirmed the client runs a decoder that reads merged baselines.
repl.set_multi_datagram(peer, true)?;
```

- Each packet deltas against the client's acknowledged state and carries different entities, so a lost packet only
  costs its own entities, which go again.
- The client acknowledges as before (`ExternalInterpolator::ack`). The next send builds on every packet of the
  acknowledged send that the client applied.
- A send that fits in one packet is the same bytes as without the setting.
- It is off by default: a client running an older engine refuses these packets. Enable it only from your handshake.
- `net.external_stats` counts `multi_sends` and `merged_baselines` per client.

## Predict your own vehicle and shots, interpolate the rest

The client simulates only what its player controls and renders everything else in the past.

- **Your own vehicle:** step it locally from the player's input every tick. Keep a `regia_net::RollbackLog` of the
  state after each step and the inputs that made it. When the server's state for an older tick arrives, `reconcile`
  replays your step from that tick with the stored inputs, and `VisualOffset` spreads the visual correction over a few
  ticks ([Predicting a step the game owns](networking.md#predicting-a-step-the-game-owns-spec-120--95)).
- **Your own shots:** spawn the projectile locally when the player fires and drop the server's spawn event for it
  (it carries your projectile's id). The server's end event still removes it.
- **Everything else:** feed each state packet to an `ExternalInterpolator`, send back its `ack()`, call
  `advance(ticks)` each frame and read each entity with `sample(key, &mut values)`. The interpolator plays the world
  `InterpolatorConfig::delay_ticks` behind the newest packet, so it always has two states to blend between and a lost
  packet does not show.

Predicting the whole world costs too much for a match this size. A correction replays every predicted entity from the
corrected tick to now. At 60 Hz with a 100 ms round trip that is six or more ticks, so 260 predicted vehicles and
projectiles mean more than 1,500 entity steps for each correction, and corrections arrive every send. The prediction is
also often wrong: the client does not know the other players' inputs, so it guesses them, and each wrong guess shows as
a visible snap when the server's state arrives. Interpolation shows the other players a little late but always in the
right place.

If your game does predict the whole world on every client, keep the server from stepping one copy of it per player:
[One predicted base for every seat](networking-shared-base.md).

## Building the example

`encode_trace` needs `regia_net`'s default `ecs` feature, because the transform record rows use the ECS replication
codec. Your game does not need `ecs` to ship. The feature is only needed to run the measurement. The example and its
test (`cargo test -p regia_net --test encode_trace`) are deterministic: the same trace and options always give the same
report.
