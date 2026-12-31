# Start the countdown after players can see the level

A client can finish loading and receive its join snapshot while the loading screen
still covers the world. Keep networking and rendering running. Gate the **start of
the countdown** once the server has loaded the level and the usual match rules
allow play. Start the full countdown, including its audio, when the gate opens.

## A game with its own loading screen

For a `NetServer`, enable the gate when the server's first level becomes active.
Keep the returned handle with the match rules. It shares the server's clock and
live roster, so the rules can run separately from the socket loop.

```rust
# fn enable_start_gate<G: regia_net::NetGame, S: regia_net::DatagramSocket>(
#     server: &mut regia_net::NetServer<G, S>,
# ) -> regia_net::PresentationGate {
let start_gate = server.presentation_gate();
// Optional. The default is 20,000 ms.
start_gate.set_timeout_ms(25_000);
# start_gate
# }
```

On the client, capture the level instance id at load start. Use 1 for the first
level. After the custom screen is gone and the first unobstructed frame has been
presented, make one call on the connected `NetClient`.

```rust
# fn first_clear_frame<G: regia_net::NetGame, S: regia_net::DatagramSocket>(
#     client: &mut regia_net::NetClient<G, S>,
# ) -> Result<(), regia_net::SendError> {
client.presentation_ready(1)?;
# Ok(())
# }
```

The client remembers an early signal until the server asks about the same id.
Normal endpoint updates queue it reliably and retry a full send queue. Calling
before connection returns `SendError::NotConnected`. A listen server using an
in-process seat calls `server.local_presentation_ready(1)` for that seat after
enabling the gate. A loopback client uses the ordinary client call.

Each time the server would start its countdown, check the gate before setting a
deadline or sending a notification. A waiting result returns from this attempt.
Keep pumping the network and try again on the next update.

```rust
use regia_net::PresentationBarrier;
# use regia_core::profiling::__tracing as tracing;

# fn start_countdown(start_gate: &regia_net::PresentationGate) {
match start_gate.poll() {
    PresentationBarrier::Waiting(_) => return,
    PresentationBarrier::TimedOut(late) => tracing::warn!(?late, "starting with late players"),
    PresentationBarrier::Ready => {}
}
// Set the countdown deadline from now and send the first announcement once.
# }
```

`server.presentation_barrier()` polls the same gate directly. If the first poll
is later than activation, acquire the handle at activation to start timing then.
For further loads on this server, call `server.begin_presentation_level(id)` at
activation. Pass the same new id to the client's callback, even on a reload of
the same map. Save the id with the work that produces the frame, so a delayed
callback cannot report a later level.

## A game using NetSession

With the framework's network and client features, the configured loading-screen
prefab and the primary render surface, no client call is needed. The framework
waits for the active level, the overlay to disappear and a presentation timestamp
from an uncovered frame of that load. Backends without display timing use the
timestamp taken after the present call returns.

For an additional custom overlay, set `session.auto_presentation_ready = false`
before loading. Call `session.presentation_ready(travel_id)` once the first clear
frame is presented. Keep the existing `level_loaded` call if the game already
drives asset readiness manually. The server needs that earlier signal to send
the join snapshot.

On the host, use `session.presentation_barrier()?` in the match above. Configure
the timeout with `session.server_mut()` and `SessionServer::set_presentation_timeout_ms`.
Synchronous session loads start timing at host or travel. The framework supplies
the activation time for an asynchronous load. A custom level driver calls
`SessionServer::presentation_level_active(travel_id)` on activation, before polling.
This keeps reports from clients that finished first.

## Interpreting a decision

- The server names seats by peer and local index. One view covers all split-screen
  seats on a connection. Spectators are excluded. A disconnected peer stops
  counting immediately, including during reconnect grace.
- A peer without support counts as ready. A current peer that stays silent holds
  the gate until the timeout. The default is 20 seconds in server time.
- A timeout opens the gate and preserves the list of late seats. A later report
  changes the live seat row. It cannot change the recorded outcome.
- Once open, the result is fixed until the next level. Late arrivals follow
  ordinary join rules. Poll only after your normal minimum-player checks, since
  an empty player set is ready.
- The result is advisory. A server that never checks it starts as usual.

See [Inspect a delayed match start](../agents/net-presentation-ready.md) to see
which seats the server is waiting for.
