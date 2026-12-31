# Hosting large matches

This page is for people who run a server for 20 to 40 players, and for developers who set its limits. It gives the
bandwidth such a match needs, the limits that matter at that size, and three settings that help: the socket send
buffer, the flush budget and message compression (ADR-16964).

## How much bandwidth a match needs

The numbers below are a partner game's measurement, not Regia's own. The partner ran three-minute headless matches with
real clients over an in-memory transport: a 60 Hz simulation that sends state 20 times per second. Your game's numbers
depend on how much state it sends, so measure it too ([Rehearsing a stress test](stress-test-rehearsal.md)).

Deathmatch:

| Players | Full snapshot at join | To each client | From the server, all clients |
|---|---|---|---|
| 8 | 44 KiB | 162 kbit/s | 1.3 Mbit/s |
| 16 | 54 KiB | 197 kbit/s | 3.1 Mbit/s |
| 24 | 65 KiB | 267 kbit/s | 6.4 Mbit/s |
| 32 | 76 KiB | 348 kbit/s | 11.1 Mbit/s |
| 40 | 86 KiB | 419 kbit/s | 16.7 Mbit/s |

Strategy, with an army for each player:

| Players | Full snapshot at join | To each client | From the server, all clients |
|---|---|---|---|
| 8 | 282 KiB | 884 kbit/s | 7.1 Mbit/s |
| 12 | 384 KiB | 1197 kbit/s | 14.4 Mbit/s |
| 16 | 437 KiB | 847 kbit/s | 13.6 Mbit/s |
| 20 | 525 KiB | 822 kbit/s | 16.5 Mbit/s |

The cost per client falls after 12 players because that game caps the state it sends to each client. Without the cap the
partner expects 30 to 35 Mbit/s from the server at 20 players.

A client sends about 5 to 6.4 KiB/s. A 40-player deathmatch brings about 2 Mbit/s into the server.

## What link to plan for

| Match | Client download | Server upload |
|---|---|---|
| 40-player deathmatch | 1 Mbit/s | 25 Mbit/s |
| 20-player strategy | 2 Mbit/s | 25 to 35 Mbit/s |

These leave room above the measured averages for joins and for bursts. When everyone joins at once, the server sends
every client a full snapshot: about 3.4 MiB for 40 deathmatch players and 10.5 MiB for 20 strategy players. A home
connection often has less upload than this, so host large matches on a server with a data-center link.

A relayed match costs the relay the same bytes twice: once in, once out.

## Raise the system's send buffer

The server sends every client its state in the same tick. For the matches above that is 100 to 160 KiB at once, with
peaks of 250 to 500 KiB. If the system's send buffer is smaller than the burst, the rest is refused and sent later.

A server asks for 128 KiB for each peer it can hold, at least 2 MiB and at most 8 MiB. Linux limits what a program gets,
usually to about 208 KiB. When the server gets less than half of what it asked for, it logs one warning that names the
command to run. Raise the limit on the host:

```sh
sudo sysctl -w net.core.wmem_max=8388608
echo 'net.core.wmem_max=8388608' | sudo tee /etc/sysctl.d/90-game-server.conf
```

The first line changes the running system and the second keeps the change after a reboot. Restart the server after it. In
a container, set it on the host. `net.status` shows what the server asked for and got as `socket`. Linux reports twice
the size it granted.

## Limits to check

| Setting | Default | For a large match |
|---|---|---|
| `ServerConfig::max_peers` | set by the game | Players, plus the reconnects you expect at once. Spectators have their own cap, `max_spectators`. |
| `ServerConfig::max_peers_per_ip` | 8 | **Raise it** when many players share one public address: a LAN party, a school, a mobile carrier. The ninth player from one address is refused. Relay addresses added with `add_relay_ip` do not count. |
| `ServerConfig::handshakes_per_ip_per_s` | 64 | Enough for 56 players behind one address. They do not all join in the same instant: an address may have eight handshakes open at a time, so the rest get in as the clients retry. In a test without packet loss all 56 were in after 1.5 s on a local network, 2.1 s with a 200 ms round trip and 4.2 s with 400 ms. A client gives up after 5 s (`ClientConfig::connect_timeout_ms`). |
| `RelayLimits::max_clients_per_host` | 64 | 40 players, their spectators, and reconnects that overlap an old slot. |
| `RelayLimits::max_allocations_per_ip` | 64 | Relayed players behind one address. |
| `RelayLimits::max_lobbies_per_ip` | 32 | Hosts behind one address. |
| `RelayLimits::source_requests_per_second` | 128, bursts of 256 | Join and refresh requests from one address. |
| `RelayLimits::allocation_bytes_per_second` | 4 MiB/s | One relayed client, each direction. |
| `RelayLimits::host_bytes_per_second` | 64 MiB/s | One host's clients together. Regia's hosts and clients use this path. |
| `RelayLimits::flow_bytes_per_second` | 16 MiB/s | The older relay protocol, where all of a host's clients share one flow. |
| `RelayConfig::allocation_ports` | 4,096 | One port per relayed client, for all the relay's matches together. |

All of these are hard caps. A client or an address over one is refused; the others are not affected. Set the relay's caps
when you build it:

```rust
use regia_net::relay::{RelayConfig, RelayLimits};

fn main() {
    let config = RelayConfig::default().with_limits(RelayLimits {
        max_clients_per_host: 128,
        ..RelayLimits::default()
    });
    assert_eq!(config.limits().max_clients_per_host, 128);
}
```

## Spread a burst: the flush budget

If you cannot raise the send buffer, or a router on the way drops bursts, let the server send in smaller steps.
`ServerConfig::flush_budget` caps what all peers together send in one short window. What does not fit leaves in the next
window, and the peers that waited go first. Nothing is dropped.

```rust
use regia_net::{FlushBudget, ServerConfig};

fn main() {
    // At most 64 KiB every 5 ms: about 100 Mbit/s, and a 160 KiB tick leaves in three steps.
    let config = ServerConfig {
        flush_budget: FlushBudget {
            bytes_per_window: 64 * 1024,
            window_ms: 5,
        },
        ..ServerConfig::default()
    };
    assert_eq!(config.flush_budget.limit(), Some(64 * 1024));
}
```

It is off by default. A budget adds up to a few windows of delay for the last peers, so set it above what the match
sends on average. The dedicated server host sends the later windows between its ticks. A host that only calls `flush` once per
tick sends one budget per tick, and then the budget must hold a whole tick's traffic.

## Compress large messages

In the partner's matches 98 to 99.9 % of the state messages were over 1000 bytes and went out on a reliable stream. Regia
can compress such messages. It needs two things:

1. The server turns it on with `ServerConfig::payload_compression`.
2. The game says which messages may be compressed, with `NetGame::compress_payload`.

```rust
use regia_net::{PayloadCompression, ServerConfig};

fn main() {
    let config = ServerConfig {
        payload_compression: PayloadCompression {
            enabled: true,
            ..PayloadCompression::default()
        },
        ..ServerConfig::default()
    };
    assert_eq!(config.payload_compression.min_bytes, 512);
}
```

In the game's `NetGame` implementation, return `true` only for messages the server made from its own simulation:

<!-- ignore-reason: `Message` and its variants are the game's own -->
```rust,ignore
fn compress_payload(message: &Message) -> bool {
    matches!(message, Message::StateDelta(_) | Message::FullSnapshot(_))
}
```

> **Never compress what a client wrote.** The size of a compressed message shows how well its parts match each other.
> If a message holds a secret next to text an attacker chose, the attacker can guess the secret from the sizes, even
> though the link is encrypted. Return `false` for chat, player names, join data and tokens, and for any message that
> copies them.

A client from an older version of the engine keeps working: it does not accept the server's offer, so it gets every
message uncompressed. A message under 512 bytes, or one that would not get smaller, is sent as it is.

How much you save depends on your data. On synthetic deltas, tightly packed state shrank by about a quarter, and plain
records with 32-bit fields to less than half. Read the real ratio in `net.status` as `payload_compression`, and
compare the server's tick time with it on and off. If the ratio is close to 1, leave it off.

## See it work

`net.status` lists the socket buffers, the flush budget and the compression totals of a running server;
`net.relay_status` lists the relay's caps and refusals. [Large matches (agents)](../agents/net-large-matches.md) describes
the fields.
