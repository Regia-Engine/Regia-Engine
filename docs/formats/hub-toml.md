# `hub.toml` (format_version 4)

The lobby hub process configuration (NL-06, ADR-8648; version 2 is NL-11, ADR-10397; version 3 adds the
ADR-10900 ceiling keys, ADR-11115; version 4 adds the ADR-11098 address-scoped lobby and ask
limits, ADR-12164), next to
`regia-lobby-hub`. Read by `regia_net::lobby::hub::HubDocument::from_toml`. `HubFile::from_toml`
reads the same text and keeps the listen, cap, limit and status fields. Every
`regia package --server` writes the commented default (`lobby::hub::DEFAULT_HUB_TOML`).

```toml
format_version = 4
bind = "0.0.0.0"
port = 7810
key_path = ""

[caps]
session_cap = 1024
lobby_cap = 256
max_members = 64
chat_per_sec = 4
handle_max_bytes = 24
idle_ms = 30000

[limits]
per_address_per_sec = 30
per_identity_per_sec = 20
per_address_ceiling_per_sec = 1000
peers_per_address = 64
lobbies_per_address = 2
asks_per_address = 4
ask_timeout_ms = 30000

[status]
enabled = true
bind = "127.0.0.1"
port = 7811

[relay]
enabled = true
bind = "0.0.0.0"
port = 7812
allocation_cap = 256
per_address_per_sec = 128

[bans]
path = "hub-bans.txt"

[log]
dir = "logs"
```

Versions 1 and 2 still load. A missing `format_version` is version 1. A version-1 file that omits
`relay.enabled` leaves the relay off, including a version-1 `[relay]` table that sets other keys
and omits `enabled`. A version-2 or version-3 file that omits `relay.enabled` turns it on. An explicit
`enabled` wins. `regia upgrade-project` rewrites version 1 or 2 to version 3. It rewrites only the
parsed root version value, which may be any TOML integer spelling (`1`, `+1`, `0x1`, `0o1`, `0b1`)
under any key spelling, and keeps every other byte, including a version-looking line inside a
multiline string (ADR-10944). Version 2 to 3 is that rewrite alone. From version 1, when `[relay]` is absent
the migrator appends the table with `enabled = false`. When a version-1 `[relay]` table omits
`enabled`, it writes `enabled = false` into that table and keeps the other keys. It appends
`[bans]` and `[log]` when those tables are absent, so an existing hub does not open port 7812
until an operator turns the relay on. A second run changes no byte. A fresh package writes
`enabled = true`. Another version is `format_version: expected 1..=3, found N` and the process
exits 2.

An empty `key_path` means `$XDG_CONFIG_HOME/regia/lobby-hub.key`, else `$HOME/.config/regia/lobby-hub.key`,
else `%APPDATA%\regia\lobby-hub.key`. The file is created on first run. A path whose ancestor holds
`Regia.toml` is refused: the key is never placed inside a project.

## Limits (ADR-10900)

| Key | Default | Meaning |
|---|---|---|
| `limits.per_address_per_sec` | 30 | Requests per second one IP address gets before any player key is counted behind it. Requests that prove no key (anonymous sessions, hellos without a proof) never get more than this, however many players share the address. |
| `limits.per_identity_per_sec` | 20 | Requests per second from one player key, and what each proven key active behind an address (an admitted request in the last 2 s) adds to that address's allowance. |
| `limits.per_address_ceiling_per_sec` | max(1000, base) when omitted | The most requests per second one address gets however many keys share it (at least `per_address_per_sec`). 40 players behind one NAT need 30 + 40 × 20 = 830. Set it to `per_address_per_sec` for v1's flat per-address limit. |
| `limits.peers_per_address` | 64 | Hub connections one IPv4 address or IPv6 /64 may hold at once (`0` = no limit): the hub endpoint's `max_peers_per_ip`. A game server's endpoint default is 8. |

A single flooding client stays throttled: with a key it is held to its key's `per_identity_per_sec`, without one to the
address's `per_address_per_sec`, and it cannot spend the share the other players behind its address brought. A flooder
raises its address's allowance only with more proven keys, each on its own connection, which `peers_per_address` and the
ceiling bound. Independently, at most 16,384 identity rate windows are retained. At that capacity,
new identities are refused until a fully expired one-second window can be reclaimed; live spent
budgets are never evicted to admit another key (ADR-10944). The separate address-tracking cap remains
4,096: a new address is refused while every tracked address bucket is live, preserving existing
address and anonymous budgets until an address becomes idle (more than two seconds).

A ceiling key in a file that says `format_version = 1` (or none) is a field error that names `regia upgrade-project`.
The two keys are version-3 keys, but a version-2 file may carry them: the unreleased v0.8 line wrote them under
version 2 before the v0.7.1 relay took that number (ADR-11115).

**Versions.** v1 (ADR-8648) had only `per_address_per_sec` and `per_identity_per_sec`, and `per_address_per_sec` was a
flat limit for the whole address. v3 (ADR-10900, numbered by ADR-11115) adds `per_address_ceiling_per_sec` and
`peers_per_address`. A v1 or v2 file still loads, with `peers_per_address` at its default and an omitted ceiling of
`max(1000, per_address_per_sec)` (so a previously raised base remains valid; an explicitly smaller ceiling is
rejected, ADR-10944); `regia upgrade-project --write` (`regia_net::lobby::hub::migrate_hub_toml`) rewrites the
parsed root version value (or prepends an absent version) and keeps every other byte, including comments, quoted
keys and multiline string data; from v1 it also appends the relay tables above.

`relay.port` is not the hub listen port. `allocation_cap` is how many allocation sockets the relay
opens (`1..=4096`, default 256). `relay.per_address_per_sec` is the relay's own source limit
(default 128; a file that still says 30 keeps 30, and migrating a version-1 file writes 30, so raise it
when a full match may join from one address). `0` means no limit. A bad address or a port of 0 is a named field error even when
the relay is off. Binding the relay port is exit 3.

`bans.path` is one player key per line (64 hex digits). A blank line and a line that starts with
`#` are skipped. A missing file is an empty set. More than 4,096 keys is a field error and the
previous set stays. The process logs the count, not the keys. `log.dir` is created at start and
the process appends `hub.log`. An empty path is a field error. A directory that cannot be created
is exit 2. A later append that fails is ignored.

A bad value or an unknown key is a named field error (`field: expected ...`) and the process
exits 2. Fuzz target `net.hub_toml`. Corpus `hub-toml/v1.toml` and `hub-toml/v2.toml` (the released v0.7.x default) stay;
`hub-toml/v3.toml` is the fresh default.

Four AskReach keys under `[limits]` are optional (ADR-10392): `ask_per_identity_per_10s`
(default 4), `ask_per_address_per_10s` (default 16), `ask_inflight_per_identity` (default 2) and
`ask_inflight_hub` (default 64). A file that omits them keeps those defaults. The migrator does
not insert them. `HubFile::settings` clamps each into `1..=` that default and does not raise a
lower setting. Zero is "an integer 1 or more".

`regia-relay` (ADR-16839) reads the same schema, by default from `regia-relay.toml`. It uses the
`[relay]` section and treats `relay.enabled` as true, whatever the file says. The other tables are
checked and then ignored. A `regia-relay.toml` has the same `format_version`, and `regia
upgrade-project` migrates it like a `hub.toml`. It is not a format of its own.

When `relay.enabled` is set, the same process polls a `RelayServer` on the hub's tick. SIGTERM or
SIGINT stops new relay allocations and keeps refresh of allocations already issued. The process
exits once those allocations are gone, or once 30 seconds of the process clock have passed. A
second signal exits at once. `GET /health` and `lobby.hub_status` report `relay_allocations`,
`servers_online` and `draining`. HTTP 503 while draining.

Key rotation is two processes. The process holds one Noise static key. Bring the new key up on a
new port, ship a game config whose pin list tries the new hex key and then the old one, wait the
adoption window, stop the old process, and drop the old hex key from the next game config. A
client that pins a key this process does not hold ends the link with `hub_key_mismatch` and gets
no session.

## v4 address allocation limits (ADR-11098, numbered by ADR-12164)

`limits.lobbies_per_address` (default 2), `limits.asks_per_address` (default 4), and
`limits.ask_timeout_ms` (default 30000; 5000 before ADR-12289) are positive integers. Each address block is one
IPv4 address (including its mapped IPv6 spelling) or one IPv6 /64. Lobbies of every
visibility retain their creating block's allocation charge through ownership handoff.
An Asked exchange expires `ask_timeout_ms` after its original ask, including after retry or
heartbeat. Approval starts the Planned exchange's own deadline, `ask_timeout_ms` and at least the
10000 ms punch session lifetime (ADR-12289). Completed exchange histories remain.

v1, v2 and v3 still load with these defaults. These three keys require v4: a file that says
`format_version` 1, 2 or 3 and names one is a field error. (The v0.7.2-based partner build wrote
them under version 3, which ADR-11115 had already given the ceiling keys; such a file sets
`format_version = 4`.) The migrator upgrades v1, v2 or v3 to v4 by the version value (plus the
v1 relay tables above), preserving all other bytes. `regia upgrade-project --write` already
delegates to that migrator. Admission limits/counters are available in `lobby.hub_load`
without source addresses. Corpus `hub-toml/v4.toml` is the fresh default; `hub-toml/v3.toml`
stays as the v3 default.
