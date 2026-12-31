# NAT traversal, relay rebind and `server.toml` v5 port mapping (agents)

This page covers the networking reliability and configuration surface closed by ADR-15967 over the
established `net.relay_status` and `net.host_check` methods (see [Relay status](net-relay.md) and
[Host check](net-host-check.md); no duplicate agent verb is introduced).

## Agent surface

| Method | Params | Relevant fields |
|---|---|---|
| `net.relay_status` | `{}` or `{ "relay": "<label>" }` | `relays[].nat.candidates`, `relays[].nat.active_sessions`, `relays[].nat.nominated`, `relays[].nat.not_nominated`, `relays[].confirmed_allocations`, `relays[].allocations` |
| `net.host_check` | `{}` or `{ "host": "<label>" }` | `hosts[].mapping`, `hosts[].mapping_error` (`port_map_disabled` via `--no-port-map` or `server.toml` v5 `[net] port_mapping = false`), `hosts[].reachable` (`reachable`, `reachable_same_ip`, `unreachable`, ...) |

## Behavior

- **UPnP XML attribute parsing (KIM-028):** `upnp::xml_text` and `upnp::find_wan_service` parse
  element local names from the QName before whitespace only, ignoring colons inside attribute values
  such as `xmlns="urn:schemas-upnp-org:device-1-0"` and supporting prefixed or attributed `<service>`
  elements.
- **`server.toml` v5 `[net] port_mapping` (KIF-1219):** Optional boolean (default `true`). Setting
  `port_mapping = false` disables gateway discovery at startup (`mapping_error = "port_map_disabled"`)
  and `--no-port-map` overrides `port_mapping = true`. The key is restart-only: reloading a running
  server reports `net.port_mapping` under `needs_restart` and never starts gateway discovery.
  Versions 1 through 4 load unchanged and migrate to v5 via `regia upgrade-project` and
  `migrate_server_toml`; unsupported versions (`0`, `6`, ...) are refused.
- **Host check session lifetime and distinct-IP probe (KI-NT-041):** Host `CheckAgent` sessions stay
  alive on valid matching-session-key check activity (default 10 s idle timeout, 30 s hard cap;
  forged checks never extend lifetime; configurable via
  `RelayRegistrar::set_nat_session_lifetime_ms`). `RelayServer::bind_with_probe_ip` /
  `with_probe_socket` lets the probe leave from a secondary IP (RFC 5780 § 4.4); `relay_split` and
  `RelayRegistrar` route nonce-authenticated `ProbeHello` packets from any IP, and
  `set_require_distinct_probe_ip(true)` reports `reachable_same_ip` when a single-IP relay cannot
  separate a port forward from address-only filtering.
- **Candidate validation, withdrawal, fallback and host-side NAT rebind recovery (KI-NT-042):**
  `nat::is_valid_candidate`, `nat::gather`, `CheckAgent::new`, and `RelayCore` filter multicast,
  broadcast, unspecified, port-0, `Relayed`, and non-local loopback candidates.
  `encode_register_with_candidates` always sends the candidate extension so clearing a mapping
  withdraws stale candidates on the relay, and `JoinPath::invalidate_direct_pair` falls back to the
  next valid pair. `RelayRegistrar` retains confirmed allocation keys, watches per-relay-port
  `RelayPortActivity`, and refreshes allocations after a host-side NAT rebind (on 3 s one-way
  silence, `Introduced.observed` change, new join code, or `on_host_rebind`) without keeping
  departed clients' allocations alive.

<!-- example-calls (ADR-12468) -->
## Example calls

One line per method, in the `method.name { params }` form of the guide (the `params` of a JSON-RPC call; on the command line, `regia agent call <method> '<params json>'`). The values are illustrative: the method's row above says what each param takes.

```json
net.relay_status
net.host_check
```
