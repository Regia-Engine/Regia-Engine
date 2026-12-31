# Lobby hub process (agents)

The `regia-lobby-hub` process (NL-06, ADR-8648) loads `hub.toml` and serves a [`HubHost`] until
SIGTERM or SIGINT, then drains. It does not add an agent method. `lobby.hub_status` (see
[Lobby hub status](net-lobby-hub.md)) reads the report the process publishes under the label `hub`.

`GET /health` on `status.bind:status.port` returns the same numbers as JSON: `sessions`, `lobbies`,
`listed`, `state_bytes`, `draining`, `refused`. The status is 200 while running and 503 while draining.

## Configuration

`hub.toml` (format `hub-toml` v2, [`docs/formats/hub-toml.md`](../../docs/formats/hub-toml.md)) sets
the listen address, the server key path, the caps and the rate limits. A bad value or an unknown key
prints `field: expected ...` and the process exits 2. A port that cannot be bound exits 3.

The key file is created on first run. An empty `key_path` uses the user config directory. A path
inside a project (an ancestor holds `Regia.toml`) is refused with field `key_path`.

## Rate limits

`limits.per_address_per_sec` (default 30) and `limits.per_identity_per_sec` (default 20) count
requests in a one-second window on the process clock. The gate runs before the hub core, so it also
runs before member-data limits.

Players behind one address (carrier-grade NAT, a campus, a LAN party; ADR-10900): an address gets
`per_address_per_sec` plus `per_identity_per_sec` for every proven player key that made an admitted
request from it in the last 2 s, at most `limits.per_address_ceiling_per_sec` (when omitted, `max(1000, per_address_per_sec)`, ADR-10944). Requests
that prove no key share `per_address_per_sec` on their own. `limits.peers_per_address` (default 64) is
how many hub connections one IPv4 address or IPv6 /64 may hold. `HubHost::gate()` reports the counted
keys (`AdmitGate::keys_behind`) and the allowance (`AdmitGate::address_allowance`) per address.
Expired keys release global allowance capacity even when anonymous traffic keeps their address alive.
The gate retains up to 16,384 identity rate windows and never evicts a live spent budget to admit
another identity. At capacity, a new identity gets `hub_identity_rate_limited` until a window's
last request is at least one second old (ADR-10944); existing identities retain their own budgets.
At the separate 4,096-address tracking cap, a new address gets `hub_address_rate_limited` until
an address bucket becomes idle (more than two seconds); live address and anonymous budgets are preserved.

A v1 file with a raised base still loads and migrates. `regia upgrade-project --write` replaces only
the parsed root version value, preserving comments, quoted keys and multiline string data. An explicit
v2 ceiling below the base remains a field error.

| Code | When |
|---|---|
| `hub_address_rate_limited` | Too many requests from one address in one second, or a new address while the 4,096-address tracking cap is full. |
| `hub_identity_rate_limited` | Too many requests from one player key in one second, or a new identity while all 16,384 tracked identity windows are live. |
| `hub_draining` | The hub is shutting down and takes no new session. |

## Package

Every `regia package --server` copies `regia-lobby-hub` (`.exe` for a Windows package) from beside
the `regia` binary, writes `hub.toml`, appends a section to `README-server.txt` and writes
`deploy/regia-hub.service`, whose `ExecStart` is the packaged binary with `--config` and
`--key-file` (ADR-8891). Its `TimeoutStopSec` is the 30 second relay drain plus 15 seconds
(45 s, ADR-10419). The dedicated-server unit stays at 10 seconds. The package does not build the hub; a
missing binary stops the package with a message that names the build command. `--with-relay` also
stages the standalone [`regia-relay`](net-relay.md#the-standalone-relay-regia-relay) with
`regia-relay.toml` and `deploy/regia-relay.service` (ADR-16839); without the flag no relay unit is
written, because the hub polls its own relay. The `--json` object's `lobby_hub` is true for a server
package, and `relay` is true with `--with-relay`.

## Verify

`cargo test -p regia_net --test lobby_hub_binary` runs the soak, the named field error, the address
flood and the drain. `cargo test -p regia_net --test lobby_hub_shared_address` runs 40 players behind
one address through the shipped `hub.toml` (all join one lobby and play, nothing refused; v1's flat
limits refuse them) and a keyed and an anonymous flooder behind that address (each held to its own
limit, no honest player refused). `cargo test -p regia_net --test lobby_hub_fixes` runs the create-and-list
flood twice: with the address gate open (the core's rewind bound, 1,998 of 2,000 lists) and under
the default gate (at most `per_address_per_sec` of the flooder's requests per second reach the
core). `cargo test -p regia_cli --bin regia server_package` stages a stub binary and checks that
every unit under `deploy/` starts a packaged binary with arguments `regia-lobby-hub` accepts.
