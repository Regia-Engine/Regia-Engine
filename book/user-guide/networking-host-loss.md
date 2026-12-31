# Continuing after a listen host disappears

A room owner and a simulation host are different roles. Changing the owner of a
lobby leaves the match transport and its world untouched. To survive a silent
host crash, start the journal and handoff while the original host is healthy.
Only the server steps the authoritative world. Clients can predict and display it
without waiting for one another.

## Keep the transport clock continuous

If you already call `PromotionPlan::apply`, **keep that call**. You can remove any
dummy receive used to initialize time before adoption. The first timed receive,
flush or spread release starts the full resume grace, including in a match that
has run for hours. Advancing simulation before any timed I/O starts time at zero.
The default takeover grace is 60 seconds when the base configuration has none.

```rust,wrap
use regia_net::{DatagramSocket, NetGame, NetServer, ServerConfig};
use regia_net::handoff::PromotionPlan;

fn arm<G: NetGame, S: DatagramSocket>(
    plan: &PromotionPlan,
    socket: S,
    base: ServerConfig,
    now_ms: u64,
) -> Result<NetServer<G, S>, String> {
    let mut server = NetServer::new(socket, plan.server_config(base));
    plan.apply(&mut server).map_err(|e| e.code().to_owned())?;
    server.receive(now_ms);
    Ok(server)
}

fn service<G: NetGame, S: DatagramSocket>(
    server: &mut NetServer<G, S>,
    origin_ms: u64,
    elapsed_ms: u64,
) {
    let now_ms = origin_ms.saturating_add(elapsed_ms);
    server.receive(now_ms);
    // Drain events, service the election and step only a committed authority.
    server.flush(now_ms);
}
```

Use the same monotonic clock in the room and match loops. If the host loop starts
a new stopwatch, capture `let origin_ms = server.clock_ms()` **once** at the switch
and pass elapsed milliseconds since that switch to `service`. The server clamps
time to its highest reading. Restarting at zero would freeze retries, budgets and
timeouts until the new stopwatch caught up. Never add milliseconds to the game tick.

## Prepare a recoverable state

For ECS replication, install `NetLinkMigration` on all peers with a reachable
spare port, required encryption and the same registered state codecs.
[Register all authoritative data](../agents/net-link-migration.md), including
resources that never appear in a normal client view. The adapter restores the
warm snapshot, preserves entity ids and owners, keeps early frames, and runs the
next fixed step after commitment. Its own journal tick measures the complete ECS
snapshot. A game's separate command stream needs its own delivery and confirmation
boundary.

For a game-owned simulation, implement `ShadowWorld` for the full game state.
Include stable ids, ownership, random state, pending spawns and every field that
affects the next tick. Begin journaling after the map is ready. Advertise only
successors that can load and verify it. Keep the original host's local seat
separate from remote voters even when a lobby changes owners.

- Use `JournalHost` and `HandoffHost` on the host. Pump them after recording each
  tick. Each client uses `HandoffClient::with_port`, `ClientMigrationPump`,
  `ReliableClient` and `JournalSuccessor::new(DeliveryShadow::new(game)).with_previous_base()`.
  Route received messages through the pump, feed journal payloads to the shadow
  and send its cumulative `poll_ack`. Advertise the candidate when promotable.
- Use `ReliableClient::send` for each action that must execute once, including
  during silence and resumption. Keep the client object across the switch. A
  plain input sample can be lost. Handle a full outbox by backpressuring the
  game. Never acknowledge a command the simulation has not applied.
- After applying `ReliableHost::poll_message` to tick T, journal the inputs
  together with `journal_events(T, events)` and wrap every full state with
  `journal_full`. Label each with the tick just **completed**. The successor must
  be able to replay the exact step from those bytes.
- During play, maintain `ConfirmedTicks::new(remote_player_ids)`. Have each
  player report the newest contiguous full game state it applied. Authenticate
  the sender, check the generation and reject reports past the state sent to it.
  A successor confirms at most the lower of its applied state and its verified
  journal tick. Keep this rule for its final frozen report too.
  Call `confirm(peer, tick)` and `commands.set_durable(reports.durable(&journal))`.
  This bounds acknowledgments without blocking the server's tick loop.

### Keep commands until the common tick covers them

After collecting this tick's reports and recording the world and ledger, update
the acknowledgment limit once. Keep the same `reports` across ticks until
membership changes. A report must come from the authenticated player in this
match and refer to a state that player was sent.

```rust,wrap
use regia_net::PeerId;
use regia_net::handoff::ConfirmedTicks;
use regia_net::handoff::reliable::ReliableHost;
use regia_net::migration::JournalHost;

fn finish_tick(
    reports: &mut ConfirmedTicks,
    applied: &[(PeerId, u64)],
    journal: &JournalHost,
    commands: &mut ReliableHost,
) -> Result<(), String> {
    for &(peer, tick) in applied {
        if !reports.confirm(peer, tick) {
            return Err(format!("unexpected player {peer}"));
        }
    }
    commands.set_durable(reports.durable(journal));
    Ok(())
}
```

For example, the host stepped through 3,300 and applied press 2 at 3,251.
One player has only confirmed 3,199. Even if the journal reached 3,300, the
client keeps press 2. A restore at 3,199 contains press 1 and its receipt.
The new host starts at 3,200 and accepts press 2 followed by presses 3 and 4
from the gap. If the common state had already included press 2, the restored
ledger would suppress its replay. Discard predictions beyond the restore tick
and reapply pending local commands against the new authoritative state.

## Prepare a direct connection during silence

A full sealed handshake can exceed the time left between detection and the
two-second target. Use a separate socket on each player to overlap the challenge
and pinned key exchange with the second half of the silence interval. The default
start is 750 ms. Keep driving the original client. The spare ignores early joins
and never issues a vote. If the original host returns, the next preparation call
discards the provisional connection.

```rust,wrap
use regia_net::{DatagramSocket, NetGame};
use regia_net::handoff::{HandoffAction, HandoffClient, HandoffStandby, HostLink};

fn watch<G: NetGame, S: DatagramSocket>(
    handoff: &mut HandoffClient,
    spare: HandoffStandby<G, S>,
    now_ms: u64,
    old: HostLink,
    warm: bool,
) -> Result<(HandoffStandby<G, S>, Option<HandoffAction>), String> {
    if let Some(action) = handoff.poll(now_ms, old, warm) {
        return Ok((spare, Some(action)));
    }
    let spare = spare.prepare(handoff, now_ms, old, warm).map_err(|e| e.to_string())?;
    Ok((spare, None))
}
```

Create the spare with `HandoffStandby::<Game, _>::new(socket, server_config,
client_config, join_data)`. Use the port announced by `with_port` on each
candidate. Pass the returned spare to the next call while watching. On
`Arm(plan)`, use `let mut server = spare.arm(&plan);` then
`plan.apply(&mut server)?;` before receiving. For a direct `Resume(target)` use
the final game data and flush immediately. In this example `Game::JoinData`
is a `u64` containing the last tick the player confirmed.

```rust,wrap
use regia_net::{DatagramSocket, NetClient, NetGame};
use regia_net::handoff::{HandoffStandby, ResumeTarget};

fn resume<G: NetGame<JoinData = u64>, S: DatagramSocket>(
    spare: HandoffStandby<G, S>,
    target: &ResumeTarget,
    confirmed_tick: u64,
    now_ms: u64,
) -> Result<NetClient<G, S>, String> {
    let mut next = spare.resume_with(target, confirmed_tick).map_err(|e| e.to_string())?;
    next.flush(now_ms);
    Ok(next)
}
```

Both calls can start from an idle spare or discard a mismatched exchange.
`resume_with` validates and replaces the initial game data before the join.
Use `spare.resume(&target)` when the original join data is already final.
Relay routes still need `ResumePath` and the reserved socket from
`spare.into_socket()`. A returned join encoding error requires a new spare.

## Commit exactly one continuation

Call `HandoffClient::poll` with the old link's last authenticated receive time
or `HostLink::gone()` when it has ended. The default silence threshold is 1,500 ms.
Peers try the published first successor directly, with a 3,000 ms fallback if
unreachable. Keep the old connection while armed. A return from the old host can
produce `Disarm`. A packet from the successor cannot establish such a return.

1. On `Arm`, call `arm` above on the announced socket. Route `PeerResumed` to
   `handoff.peer_resumed(now_ms, peer)`. When carrying the tick in the join, read
   `ServerEvent::PeerResumed { peer, join, .. }` and call `reports.confirm(peer, join)`
   for that authenticated seat after checking the report. Buffer the authenticated
   game messages in order. Keep the simulation paused while the transport runs.
2. On `Resume(target)`, connect to `target.addr` with `target.client_config(base)`
   or use the announced relay route. On acceptance verify the peer id, call
   `pump.resumed(now_ms, peer, &mut handoff, &mut commands)`, reset old replication
   history and flush the replay. A game with an existing join schema can include
   the tick when versioning its own protocol. If the schema must stay fixed, send
   the report on an ordered reliable game channel before the replay. This extra
   flight can push recovery past two seconds on a lossy link.
3. On the new host use `ConfirmedTicks::from_plan(plan)`. Count the new host's
   own frozen report and each resumed player's. The old host and spectators are
   excluded. Wait for commitment **and** all these reports before continuing.
   A majority decides authority. It cannot supply the state of a missing player.

```rust,wrap
use regia_net::{DatagramSocket, NetGame, NetServer};
use regia_net::handoff::ConfirmedTicks;
use regia_net::handoff::reliable::{DeliveryShadow, ReliableConfig, ReliableHost};
use regia_net::migration::{JournalSuccessor, ShadowWorld};

fn restore<G: NetGame, S: DatagramSocket, W: ShadowWorld>(
    server: &mut NetServer<G, S>,
    shadow: JournalSuccessor<DeliveryShadow<W>>,
    reports: &ConfirmedTicks,
    config: ReliableConfig,
) -> Result<(W, ReliableHost), String> {
    let tick = reports.through().ok_or("waiting for a survivor")?;
    let next = tick.checked_add(1).ok_or("tick overflow")?;
    let restored = shadow.promote_at(tick).map_err(|e| e.code().to_owned())?;
    let (game, ledger) = restored.world.into_parts();
    if !server.start_at_tick(next) {
        return Err("the server already started".into());
    }
    server.skip_ticks(0); // Re-anchor clients accepted during the vote.
    Ok((game, ReliableHost::promoted(config, ledger)))
}
```

Call `restore` once when all reports are present. Leave `start_at_tick` until this
point. Keep `plan.own_peer` for the promoted player, remap the old host's units
to `plan.host_seat` and set the new `HandoffHost` with `with_epoch(plan.epoch)`
and `with_host_peer(plan.own_peer)`. Call `pump.promoted(&mut commands)` locally.
Feed its queued payloads under `plan.own_peer` and each remote replay under its
authenticated id to `ReliableHost::on_payload`. Route the verdicts back to the
same clients, including the local one. Drain the resulting commands at the next
step. The restored ledger drops repeats. Continue journaling for later failures.

Drain `HandoffEvent` with `poll_event` to show `HostLost`, `Resuming`, `Armed`,
`Quorum`, `Promoted`, `Resumed`, `AllResumed`, `NoQuorum` or `HostRestored`.
The ECS adapter exposes these through `NetLinkMigration::poll_event`. For a
second missing player decide explicitly whether to change membership or end the
match. For missing history or a failed digest stop recovery and request a
verified state. Never silently substitute the latest tick.

The four-client example in `crates/regia_net_soak/tests/host_loss.rs` includes
the state reports, replay and link profiles. See also
[testing silent host loss](../agents/net-host-loss.md).
