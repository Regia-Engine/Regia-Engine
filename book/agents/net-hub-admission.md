# Hub admission and sleeping clients

Partner requests R85–R87 and R60 re-measurement, ADR-11098.

`lobby.hub_load {"hub":"hub"}` returns each published hub's `admission` object:

| Field | Meaning |
|---|---|
| `lobbies_per_address` | Live room allocations per IPv4 address or IPv6 /64 (default 2). |
| `asks_per_address` | Pending Asked/Planned exchanges per source block (default 4). |
| `ask_timeout_ms` | Asked lifetime from the original ask (default 30000 ms); a Planned row lives this long from its approval, at least 10000 ms (ADR-12289). |
| `pending_asks` | Current pending exchanges across all rooms. |
| `expired_asks` | Exchanges removed at their deadline. |
| `refused` | Hub refusals by code, including `hub_address_lobby_cap` and `hub_ask_inflight`. |

No source addresses are exposed. `lobby.hub_join_status` loses expired pending rows;
completed reach history stays. Expiry sends the asking member the existing `ReachDenied`
event. Pending plans and asks still queued in either endpoint's core outbox are removed.
Heartbeat and retry do not extend a deadline; approval starts the Planned row's own. A proven reconnect cannot move an
existing pending charge away from the original ask's source block. Approval/report at or after expiry returns
`hub_no_ask`; the client may ask again.

| Code | Meaning |
|---|---|
| `hub_address_lobby_cap` | The creating address block holds its lobby allowance. Applies to every visibility; handoff keeps the charge until the room is destroyed. |
| `hub_ask_inflight` | The source block holds its pending reach allowance; another block keeps its own allowance. |
| `hub_no_ask` | No live ask/plan remains, including after expiry. |

These positive limits are configured in `hub.toml` v4 (ADR-12164) under `[limits]`. Old v1/v2/v3 files
read with the defaults; `regia upgrade-project --write` updates their version. `HubHost`
records the proven transport source automatically. A trusted sans-IO host supplies it with
`HubServer::set_member_address`; never take this address from a client message.

A client that has not polled for its configured timeout (past the startup grace, which
also keeps a slow loader on the server) reports
`ClientEvent::Ended(ClientEnd::Disconnected(Timeout))` before draining socket backlog.
This local-clock check implements R85's client-side alternative. There is no new packet
that an unauthenticated sender could reflect or use to terminate a different session.
Pump the connection during map preparation, or reconnect after an over-timeout stall.

`HubLobbyBackend` drop/close sends the existing authenticated goodbye. R60's deterministic
check opens four waves of eight same-address browsers: the next hub receive step releases
each wave, with no peer-timeout wait. A lost goodbye retains the timeout fallback.

Verification:

- `cargo test -p regia_net --test hub_partner_security -- --nocapture`: eight hostile
  addresses/64 asks followed by 107 successful reaches; 32 addresses/256 room attempts
  followed by 12 successful hosts; ownership handoff and address aliases; config migration.
- `cargo test -p regia_net --test partner_stale_backlog`: lost timeout goodbye and stale
  authenticated backlog cannot revive a client after a 21-second local polling gap.
- `cargo test -p regia_net --test hub_partner_requests`: R60 goodbye slots and transport-sourced
  lobby limits over sealed loopback links.
- `cargo test -p regia_agent --test lobby_hub_load`: reads admission counters through the
  agent protocol. `net.hub_admission` and `net.client_poll_gap` are stateful fuzz targets.
