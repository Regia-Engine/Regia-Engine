# Per-peer send limits (agents)

A game can cap what the transport sends on one link at a rate and burst depth it chooses, whether or not the
rate controller is on (`regia_net::PeerPacing`, ADR-16453). Use it for a peer that asked for a lower rate, for a
spectator or a bulk transfer that must not crowd a match, or to test how a game behaves on a slow link without
a network conditioner.

## Setting a limit

<!-- ignore-reason: `server`, `client`, `session`, `peer` and `limit` are the game's own server, client, ECS session and values -->
```rust,ignore
use regia_net::PeerPacing;

// 64 KB/s with a 16 KB burst on one peer of a server.
server.set_peer_pacing(peer, Some(PeerPacing { bytes_per_second: 64 * 1024, burst_bytes: 16 * 1024 }))?;
// The same on a client's one link (kept across reconnects).
client.set_peer_pacing(Some(PeerPacing { bytes_per_second: 32_000, burst_bytes: 8_000 }));
// Through the ECS session: a server names the peer, a client passes `None`.
session.set_link_pacing(Some(peer), Some(limit));
// `None` clears the limit; the next flush sends under the ordinary policy.
server.set_peer_pacing(peer, None)?;
```

`NetServer::set_peer_pacing` fails with `SendError::NotConnected` for an unknown peer;
`NetSession::set_link_pacing` returns `false` when the session has no such datagram link (loopback and simulated
clients have no transport to pace).

## What it counts and holds

The limit is a token bucket of packet-body bytes (the endpoint header is not counted): the same unit as
`LinkStats::bytes_sent` and the `paced_bytes` it reports. It fills at `bytes_per_second` up to `burst_bytes` (never
less than one packet of the link, so a packet always fits), and a new limit starts full.

- **New data and loss repairs** leave only when the bucket holds a whole packet, so over any interval from the
  moment the limit is set, what they send stays within `burst_bytes + bytes_per_second x elapsed`.
- **Essential records** (inputs, tick sync, flow-control credit) keep their priority over a held backlog: they leave
  while the bucket is out of debt and are charged to it, so they can overdraw it by at most one packet.
- **Acknowledgments and probe-timeout probes** are never held (holding them would stall the peer's own sender and
  turn a slow link into a dead one) and are charged too; a path MTU probe waits until the bucket holds it.
- The reliable window, queue limits, flow-control credit and message caps stay as they are: the limit only delays
  packets, it never drops one.

With the rate controller on, the tighter of the two paces the link: the controller still measures the path, but a
round the application's limit held is not read as a path that is full.

Setting the same limit again keeps what the bucket holds, so a game may re-apply its limit every frame without
letting an extra burst out.

## Reading it back

`LinkStats` (a server peer's `link`, a client's `status().link`) carries `pacing` (the limit, or `None`),
`paced_bytes` (body bytes sent while a limit was set) and `pacing_delay_ms` (the time the limit held data that was
ready to leave). `net.stats` lists one `pacing` row per limited datagram link:

```json
{"id":1,"method":"net.stats","params":{}}
```

```json
{ "pacing": [{ "peer": 2, "bytes_per_second": 65536, "burst_bytes": 16384, "paced_bytes": 1048602, "pacing_delay_ms": 15210 }] }
```

See [PIE with several clients and net stats](pie-net.md) for the rest of the result.

## Tests

`crates/regia_net/tests/peer_pacing.rs` sends a 1 MiB reliable message over loopback to a peer paced at 64 KB/s with
a 16 KB burst (it arrives in 15 to 17 s of simulated time) and to an unpaced peer (it arrives at line rate), with
the controller off and on; it checks the byte bound at every millisecond, that clearing the limit lets the backlog
out at once, and that repairs keep flowing inside the limit at 5 % loss.
