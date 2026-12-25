# Large matches (agents)

What `net.status`, `net.peers` and `net.relay_status` report about a server of 20 to 40 players (ADR-16964). The
settings, the bandwidth tables and the operator steps are in [Hosting large matches](../user-guide/large-matches.md).
There is no method of its own: every field below is part of an existing read-only result, and is absent when its feature
is off.

| Field | Where | Meaning |
|---|---|---|
| `socket.send_buffer_requested`, `socket.send_buffer_bytes` | `net.status` endpoint | Send buffer asked for and granted. A server asks for 128 KiB per peer it can hold, from 2 MiB to 8 MiB; a client asks for 512 KiB. Linux reports twice the grant. |
| `send_buffer_warning` | `net.status` endpoint | Present when the grant is under half of the request: a sentence with both sizes and the `net.core.wmem_max` value to set. |
| `flush_budget` | `net.status` server | `bytes_per_window`, `window_ms`, `window_bytes` (this window so far), `peak_window_bytes`, `waiting_peers` (put off to the next window now) and `deferrals` (since the start). |
| `payload_compression` | `net.status` server | `min_bytes`, `peers` (clients that accepted), `stats` (`compressed`, `raw_fallback`, `bytes_in`, `bytes_out`) and `ratio` (`bytes_in / bytes_out`, `null` before the first message). |
| `compression` | `net.peers` row of a server | The same four `stats` for one client. Absent for a client that did not accept, which gets every message uncompressed. |
| `caps`, `refusals` | `net.relay_status` relay | The relay's `RelayLimits` and what they refused, see [Relay (agents)](net-relay.md). |

The server fields of one endpoint in a `net.status` result:

```json
{ "role": "server", "peer_count": 40,
  "socket": { "send_buffer_requested": 5242880, "send_buffer_bytes": 425984, "undersized": true },
  "send_buffer_warning": "the UDP send buffer is 425984 bytes, under half of the 5242880 bytes asked for: ...",
  "flush_budget": { "bytes_per_window": 65536, "window_ms": 5, "window_bytes": 40210,
                    "peak_window_bytes": 65490, "waiting_peers": 0, "deferrals": 1204 },
  "payload_compression": { "min_bytes": 512, "peers": 40,
                           "stats": { "compressed": 48000, "raw_fallback": 12, "bytes_in": 122880000,
                                      "bytes_out": 81920000 }, "ratio": 1.5 } }
```

The example's values are illustrative.

## Reading them

- `socket_drops` grows and `send_buffer_warning` is present: raise `net.core.wmem_max` on the host, or set a flush budget.
- `waiting_peers` is above 0 most of the time, or `deferrals` grows by the peer count every tick: the budget is below
  what the match sends. Raise `bytes_per_window`.
- `payload_compression.peers` is 0 with clients connected: they run a build from before the feature.
- `ratio` is near 1, or `raw_fallback` is a large share: the game's state does not shrink. Turn compression off.
- `stats` stays at 0 with accepting peers: the game marks no message (`NetGame::compress_payload` is `false` by
  default), or every message is under `min_bytes`.

## Choosing what to compress

`NetGame::compress_payload` returns `true` only for messages the server made from its own simulation. Never mark a
message that holds bytes a client chose (chat, names, join data) or a secret: the compressed length would reveal how
well they match. A frame that does not decode ends the client's connection with `protocol_error`.

The wire bytes are the frozen format `compressed-payload` (`docs/formats/compressed-payload.md`); the fuzz target
`net.compressed_payload` mutates them.
