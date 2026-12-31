# One predicted base for every seat

## Sharing prediction across seats

This page is for a game with an authoritative server that sends *predictive* state: the client steps the last state it
has up to the new tick, and the server sends only what that step got wrong. The server must know what each client
computed, so it runs the same step. If every client has its own last state, because of private team data or because its
byte budget left something out, a naive server forks `World::step` once per seat at every send.

`regia_net::shared_base` (ADR-16965, ADR-17260) steps up to `max_bases` public states per send
(four by default). Each seat receives its own `range-delta` v1 packet with its visibility mask
and deferrals applied. Seats with different acknowledgement times can share a prediction.
When an anchor is reused on consecutive sends, its cached state only needs to advance by the
send interval. A seat without an acknowledged frame among the selected bases gets a full
snapshot (`base_tick = None`). This includes seats stalled past `max_lag_ticks`.

## When to use it

Shared prediction is opt-in for an external simulation. The framework's default ECS host
continues to use its ordinary per-connection replication. Publishing counters has no effect
on the wire protocol.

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

Call `step_and_send` once per send tick. At each selection, `SharedBase` chooses the frame
acknowledged by the most remaining seats. It can use spare slots to advance newer frames before older
ones expire. It calls your step closure once per selected frame, including these rollover
frames, then encodes each seat's packet. Larger batches can encode in parallel.

<!-- ignore-reason: `game`, `seats`, `target`, `queue_state` and `net_shared_stats` are the game's own world, transport and ECS resource -->
```rust,ignore
use regia_net::shared_base::{SharedBase, SharedBaseConfig, SharedBaseError, SharedTarget};

let config = SharedBaseConfig::new(PRIVATE_FROM);
let mut base = SharedBase::new(config);
base.set_max_bases(4); // O(1) bound on stepped bases regardless of seat count
base.add_seat(peer, team_bit | seat_bit);

// Every send tick:
target.clear();
game.write_public(&mut target)?;   // target.push_public(key, bytes)
game.write_private(&mut target)?;  // target.push_private(key, mask, bytes)
for key in game.over_budget() {
    base.defer_all(key);
}
base.step_and_send(tick, &target, |step, out| -> Result<u32, SharedBaseError> {
    // Runs 0..=max_bases times (typically 1 with RTT spread), continuing cached chains
    // from `step.from_tick` by `step.ticks` (usually just the send interval).
    game.step_public_into(step.public, step.from_tick, step.ticks, out)?;
    Ok(step.ticks)
})?;
// Updating a registered label reuses its counter storage.
base.publish_counters(&mut net_shared_stats, "state");

for peer in seats {
    if let Some(seat) = base.delta(peer) {
        queue_state(peer, seat.packet); // tick, base_tick, delta, carried
        // On a reliable ordered stream, acknowledge on queue; on datagrams, call
        // `base.ack(peer, acked_tick)` when the client reports receipt.
        base.ack(peer, tick);
    }
}
```

If you want to step the `0..=max_bases` distinct bases in parallel across worker threads, call
`step_and_send_par` (which runs your `Fn + Sync` step closure across the compute pool) or use the
two-phase pair `let plan = base.begin_steps(tick)?;` followed by `base.send_steps(&predictions, &target)?;`.
The single-anchor pair `begin` / `send` starts at the original acknowledged frame. Its
`SharedStep::base_tick` identifies both the frame and the step's starting state. For a
single cached chain use `set_max_bases(1)` with `begin_steps` or `step_and_send`.

On a reliable ordered stream you may acknowledge frames as soon as they are queued (`ack` or
`ack_through`). On datagrams, call `ack(peer, acked_tick)` when the client reports each received
frame. Only use `ack_through` if the client holds every earlier frame in the interval. A gap in
delivery can otherwise make the server select an anchor the client never received. A seat
stalled past `max_lag_ticks` (30 by default) falls back to a full snapshot (`base_tick = None`).

A new or rejoining seat gets a full snapshot from the next send on, without an extra step.

## The client

<!-- ignore-reason: `game` and the received `packet` are the game's own world and message -->
```rust,ignore
let mut mirror = SharedBaseMirror::new(SharedBaseConfig::new(PRIVATE_FROM));

let predicted = match mirror.step_input_detail(&packet)? {
    Some(step) => Some(game.step_from_bytes(step.public, step.from_tick, step.ticks)),
    None => None,
};
mirror.apply(&packet, predicted.as_ref())?;
for key in mirror.changed() { game.correct(key, mirror.state().get(*key)); }
for key in mirror.dropped() { game.remove(*key); }
```

`SharedBaseMirror::step_input_detail` continues the chain since the last packet applied to
that anchor. With loss, the client's `from_tick` can be earlier than the server's.
`step_input` always starts at the original anchor. The step must give the same bytes on
both sides. If it does not, `apply` refuses the
packet with a base mismatch and leaves the mirror as it was: stop acknowledging, and the server sends
a full snapshot when the seat falls out of `max_lag_ticks`, or at once if you call `remove_seat` and
`add_seat`. If the server acknowledges a frame when it queues it, it cannot see the refusal, so the
client must report it in a message of its own.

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

A server that currently forks `World::step` once per seat holds a private snapshot per peer, steps
each peer's clone forward to the send tick, and encodes a delta against that clone. Moving to
`SharedBase` changes five things:

| Today (per-seat `World::step` fork) | With `SharedBase` |
|---|---|
| One cloned `World` and snapshot history per seat | One `SharedBase` ring of canonical public frames + shared private table with 64-bit masks |
| `for seat in seats { fork_and_step(seat.base, tick - seat.base_tick); }` (`O(seats)` world steps) | `base.step_and_send(tick, &target, \|step, out\| ...)` (`O(1)` world steps, bounded by `max_bases`, continuing cached chains) |
| Each seat's byte budget drops/defers entities independently, forcing distinct bases | Decide public deferrals once with `defer_all(key)`; use `defer(peer, key)` for private ranges or a single congested seat |
| Lagging or stalled seats either run 30+ catch-up steps or trigger ad-hoc resync code | Stalled seats past `max_lag_ticks` automatically receive a full snapshot (`base_tick = None`), never a per-seat fork |
| Client steps its own full state and applies a raw delta | Client drives `SharedBaseMirror` (`step_input_detail` + `apply`) over the same `range-delta` v1 bytes |

Step-by-step migration:

1. List what your `World::step` reads. Every kind it reads must be public (`kind < private_from_kind`).
   If it reads private state, keep that out of the step or run one `SharedBase` per team.
2. Number the kinds so all private ones come last, and pass the first private kind to `SharedBaseConfig::new`.
3. Replace each seat's stored state with one `SharedBase`, call `set_max_bases` (default `4`), and
   give each seat a 64-bit view mask (`add_seat` / `set_seat_mask`).
4. Replace the per-seat `World::step` loop with `step_and_send` (or `step_and_send_par` /
   `begin_steps` + `send_steps` to run the `0..=max_bases` steps in parallel). Remove the per-seat fork pool.
5. Decide public deferrals once per send with `defer_all`. Use `publish_counters` to update
   `net.stats` and `net.play_feel` on every send. Use `publish_stats` when you also want
   `net.shared_base_stats` to capture a fresh set of per-seat rows and their counters.
6. Carry `tick`, `base_tick`, and `carried` alongside the delta bytes, and apply them with
   `SharedBaseMirror` on the client.

The delta bytes are the same `range-delta` version 1 format as before, and for the same base and target they are the same
bytes. The packet around them is yours, so a game that changes it raises its own protocol version. The per-recipient API
(`RangeDeltaBatch`) stays as it is, and a game can move one kind of message at a time.

## Measuring it

```text
cargo test --release -p regia_net --no-default-features --test shared_base_scale -- --ignored --nocapture --test-threads=1
cargo run --release -p regia_net --no-default-features --example net_shared_base_bench -- 300 8
```

`shared_base_scale` measures 20 seats and 600 moving units with distinct base ticks spread 0–12 ticks,
packet loss, disjoint cohorts, and 2 stalled seats past 30 ticks against the naive per-seat fork path.
`net_shared_base_bench` compares 8, 20 and 40 seats at 300 units. In a running game, compare
the tick of the latest seat report with the live summary before interpreting a spike.
[Net shared base (agents)](../agents/net-shared-base.md) explains the fields.
