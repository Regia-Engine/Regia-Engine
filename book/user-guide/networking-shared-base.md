# One predicted base for every seat

This page is for a game with an authoritative server that sends *predictive* state: the client steps the last state it
has up to the new tick, and the server sends only what that step got wrong. The server must know what each client
computed, so it runs the same step. If every client has its own last state, because of private team data or because its
byte budget left something out, the server steps one world per client at every send.

`regia_net::shared_base` (ADR-16965) removes that. The server steps **one** world of public state per send for any number
of seats, and Regia derives each seat's delta from it. In one game with 20 players and 300 armed units, the forked worlds
were 20 of its 21 world steps per tick and set a floor of about 29 ms per tick on 16 cores. With one shared base those
20 become 1.

## When to use it

Use it when all of these hold:

- The game owns its simulation and can step a copy of the world from bytes, on the server and on the client, with the
  same result.
- Your state deltas are predictive, and stepping copies of the world costs more than encoding.
- What drives the step is the same for every player. Units, projectiles and orders in flight are public; money, build
  queues, private markers and scan results are not needed to step the world.

Do not use it when:

- Your clients interpolate and never predict the world. Use
  [`ExternalReplication`](networking.md#a-sim-outside-the-ecs-the-snapshot-codec): it needs no world step at all.
- Hidden units must be predicted, for example under fog of war where each team sees different units. A client cannot step
  units it was never sent, so there is no base all seats can share. With a few teams, use one `SharedBase` per team: that
  is one step per team, not per seat.

## Public and private ranges

State is a list of keyed byte ranges ([Net range deltas (agents)](../agents/net-range-delta.md)), ordered by `kind`, then
by `sub`. `SharedBaseConfig::new(private_from_kind)` splits the kinds:

- **Public** kinds are below the split. Every seat sees them, and they are the only input of the step.
- **Private** kinds start at the split. Each range has a 64-bit visibility mask, and each seat has a 64-bit view mask.
  A seat sees a range when the two share a bit. Give each team a bit, and each seat one of its own if it has state nobody
  else sees. Private ranges are never stepped: a client keeps the last bytes it was sent.

A unit that cloaks leaves its public range and becomes a private range for those who may still see it. Its owner then
sees it move at the state rate, without prediction.

## The server

<!-- ignore-reason: `game`, `seats`, `target` and `queue_state` are the game's own world, player list and transport -->
```rust,ignore
use regia_net::shared_base::{SharedBase, SharedBaseConfig, SharedPrediction, SharedTarget};

let config = SharedBaseConfig::new(PRIVATE_FROM);
let mut base = SharedBase::new(config);
base.add_seat(peer, team_bit | seat_bit);

// Every send:
let predicted = match base.begin(tick)? {
    // The only world step of this send: the shared public state, stepped to now.
    Some(step) => Some((game.step_from_bytes(step.public, step.ticks), step.ticks)),
    None => None, // no seat holds a recent frame yet: everyone gets a full snapshot
};
target.clear();
game.write_public(&mut target)?;   // target.push_public(key, bytes)
game.write_private(&mut target)?;  // target.push_private(key, mask, bytes)
for key in game.over_budget() {
    base.defer_all(key);
}
base.send(predicted.as_ref().map(|(public, steps)| SharedPrediction { public, steps: *steps }), &target)?;
for peer in seats {
    if let Some(seat) = base.delta(peer) {
        queue_state(peer, seat.packet); // tick, base_tick, delta, carried
        base.ack(peer, tick);           // reliable ordered stream; otherwise when the client says so
    }
}
```

The shared base is the frame most seats have acknowledged. On a reliable ordered stream you may acknowledge a frame as
soon as it is queued, and the server then steps exactly the ticks between two sends: one world step per tick for any seat
count. On datagrams, acknowledge when the client reports the frame. The base is then as old as the newest frame most
seats hold, and `max_lag_ticks` (30 by default) limits how far one slow seat can pull it back. A seat past the limit gets
a full snapshot.

A new or rejoining seat gets a full snapshot from the next send on, without an extra step.

## The client

<!-- ignore-reason: `game` and the received `packet` are the game's own world and message -->
```rust,ignore
let mut mirror = SharedBaseMirror::new(SharedBaseConfig::new(PRIVATE_FROM));

let predicted = match mirror.step_input(&packet)? {
    Some(step) => Some(game.step_from_bytes(step.public, step.ticks)),
    None => None,
};
mirror.apply(&packet, predicted.as_ref())?;
for key in mirror.changed() { game.correct(key, mirror.state().get(*key)); }
for key in mirror.dropped() { game.remove(*key); }
```

The step must give the same bytes on both sides. If it does not, `apply` refuses the packet with a base mismatch and
leaves the mirror as it was: stop acknowledging, and the server sends a full snapshot when the seat falls out of
`max_lag_ticks`, or at once if you call `remove_seat` and `add_seat`. If the server acknowledges a frame when it queues
it, it cannot see the refusal, so the client must report it in a message of its own.

## Visibility changes

`set_seat_mask(peer, mask)` changes what a seat sees from the next send on. A team switch or a reveal needs no new step:
the next delta inserts what became visible and drops what became hidden. Changing one range's mask in the target works
the same way.

## The privacy guarantee

A seat never receives anything about a range its mask hides: no bytes, no key, no count, no length and no fingerprint.
Its packet depends only on the public state, the private ranges it may see, its own deferrals and acknowledgements, and
which other seats share its base and defer public ranges. A revoked reveal stops at the next send, even if the range was
deferred for that seat. The test for this runs two servers that differ only in what is hidden from one seat, and requires
identical packets for that seat at every send.

Three things stay your job:

- A packet the client already received cannot be taken back. A revoked reveal stops new data only.
- If a hidden thing changes a public range (a cloaked unit pushes a visible one), that change is public.
- The lengths of your own messages around the packet, and when you send them, are yours.

## Byte budgets

- `defer_all(key)` leaves a range out of this send for everyone. A public range stays at its predicted value, which every
  client computes anyway, so it costs no bytes. A private range stays at what each seat holds.
- `defer(peer, key)` does the same for one seat. Use it for private ranges, or for one congested seat. A *public* range
  that one seat leaves out is corrected again for all other seats at every send until one send reaches everyone, so make
  public choices with `defer_all` when you can.
- `unsettled_keys()` lists the public ranges still at a predicted value, with the send since which that holds. Send the
  oldest first.
- A range that is gone or hidden is dropped at once, whatever you defer.

## Moving from one base per seat

1. List what your step reads. Every kind it reads must be public. If it reads something private, keep that out of the
   step or use one shared base per team.
2. Number the kinds so that all private ones come last, and pass the first private kind to `SharedBaseConfig::new`.
3. Replace each seat's stored state with one `SharedBase`, and each seat's filter with a view mask.
4. Replace the step per seat with the one step that `begin` asks for.
5. Decide the budget for public ranges once per send, not per seat.
6. Send `tick`, `base_tick` and `carried` with the delta, and use `SharedBaseMirror` on the client.

The delta bytes are the same `range-delta` version 1 format as before, and for the same base and target they are the same
bytes. The packet around them is yours, so a game that changes it raises its own protocol version. The per-recipient API
(`RangeDeltaBatch`) stays as it is, and a game can move one kind of message at a time.

## Measuring it

```text
cargo run --release -p regia_net --no-default-features --example net_shared_base_bench -- 300 8
```

The bench steps a synthetic world with 300 units at 8, 20 and 40 seats, once with a base per seat and once with a shared
base, and checks that every seat's bytes are the same. In a running game, publish the stats and read
`net.shared_base_stats` ([Net shared base (agents)](../agents/net-shared-base.md)).
