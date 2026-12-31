# Listen server seat and hybrid socket (agents)

A listen server is a `NetServer` whose host also plays. The local seat makes that player a session peer like any
remote one, and `HybridSocket` lets bots or split-screen players in the same process join through `NetClient`
next to remote players (ADR-16182). Both work with `regia_net` built with `default-features = false` and no `ecs`.
Guide topic `net-listen-seat`. The setup is described in
[Networking: listen or dedicated](../user-guide/networking.md#listen-or-dedicated).

This page adds no agent method. `net.status` reports a server endpoint's seat as `local_seat`. Without `ecs`,
read `NetServer::status().local_seat` and `peer_rows()` on the server you drive.

## The local seat

`server.enable_local_seat(id, name, join)` seats the host. `id` is `PeerId::SERVER` or an id the session holds
with `keep_peer_id` (a migrated host keeping its old id). The seat:

- is in `session().peers()` with address `LOCAL_SEAT_ADDR` (`0.0.0.0:0`), and `peer_rows()` shows its address as
  `local`;
- takes one of `max_peers`, so a listen server and a dedicated server with the same `max_peers` hold the same
  number of players;
- raises `ServerEvent::PeerJoined` and gets an input slot in the tick driver (`push_local_input(tick, input)`);
- receives `send(seat, ..)`, `send(PeerId::SERVER, ..)` and `broadcast(..)` in its inbox in send order
  (`poll_local_message`);
- sends to the server with `push_local_message(channel, message)`, which the server reads as a
  `ServerEvent::Message` from the seat, like a message from a remote peer;
- never times out, is never interrupted and cannot be kicked. `disable_local_seat()` removes it with
  `PeerLeft { reason: Left }`;
- is never a host-migration successor or in the hand-off roster.

A send to the seat goes through the same checks a remote peer's connection applies: the game message is encoded
(`SendError::Encode`), the stream must exist (`UnknownStream`), and the size must fit a sealed link's limits
(`TooLarge`). A full inbox refuses with `Backpressure`. `set_local_inbox_capacity(n)` sets the inbox size; the
default is `LOCAL_SEAT_INBOX_MESSAGES` (4096). The rate governor does not apply to the seat.

`enable_local_seat` fails with `LocalSeatError`:

| Error | When |
|---|---|
| `AlreadyEnabled` | The server already has a seat. |
| `IdUnavailable` | `id` belongs to a live or dormant peer, or it is neither `PeerId::SERVER` nor an id held with `keep_peer_id`. |
| `Full` | Every player slot is taken. |
| `Closed` | The server has shut down. |

## `net.status` `local_seat`

A server endpoint with a seat adds:

| Key | Meaning |
|---|---|
| `peer` | The seat's peer id. |
| `inbox` | Messages waiting in the inbox. |
| `inbox_capacity` | The inbox limit. |
| `delivered` | Messages put in the inbox. |
| `refused` | Sends refused for backpressure, size or stream. |
| `inputs` | Inputs the host pushed. |
| `messages_in` | Messages the host pushed to the server. |

The key is absent without a seat. `peer_count` includes the seat.

## Hybrid socket

`HybridSocket::new(remote)` puts a remote socket (UDP, a relay socket, any `DatagramSocket`) and an in-process
loopback behind one `DatagramSocket` for the server. `bind_local_client()` gives each in-process client its own
socket. The client connects to `local_endpoint()` with a normal `NetClient`, so it goes through the same
handshake, channels and tick driver as a remote player.

- In-process addresses are in the RFC 6666 discard prefix `100::/64` (`HYBRID_LOCAL_PREFIX`,
  `is_hybrid_local`). A datagram's destination address chooses the side. A remote datagram that claims a
  `100::/64` source is forged and dropped (`forged_dropped`).
- The remote side is read first. When remote traffic fills a whole read, the next read starts with the
  in-process side. In-process clients wait at most one read and are never starved.
- Each in-process address queues at most `HYBRID_LOCAL_QUEUE_DATAGRAMS` (1024) unread datagrams
  (`HybridSocket::with_queue_limit` sets another). A full queue drops, like a full UDP receive buffer
  (`local_overflowed`).
- In-process sources do not count toward `max_peers_per_ip` or the per-address join limits, as with relay
  addresses (`DatagramSocket::carries_in_process`).
- `server.socket().counters()` returns `HybridCounters { remote_in, remote_out, local_in, local_out,
  forged_dropped, local_overflowed }`.

## Tests

- `cargo test -p regia_net --no-default-features --test net_listen_seat` tests the seat (counts against
  `max_peers` the same as a dedicated server, peer events, ordered sends and broadcasts, refusals, input,
  held ids, never a successor) and a hybrid server with three in-process bots and a remote player.
- `cargo test -p regia_net --no-default-features --lib socket::hybrid` tests routing, forged sources and
  bounded queues.
- `cargo test -p regia_net --no-default-features --test net_hosting_fit_gaps
  shared_sim_runs_in_listen_and_dedicated_modes_without_ecs` runs
  `examples/net_core_listen.rs` in both modes.
- `cargo bench -p regia_net --bench hybrid_socket` compares remote receives through a bare `UdpTransport`
  with the same receives through a `HybridSocket`, and measures an in-process round trip.
