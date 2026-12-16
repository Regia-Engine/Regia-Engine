# Network discovery, hosting advice and cache policy (agents)

ADR-11296. This extends existing methods; no new method or error code is added.

## Disk caches

`platform.cache_cap {"cap_gib":8,"enforce":true}` persists the user cap and scans
`cache://`. `REGIA_CACHE_CAP_BYTES` and `REGIA_CACHE_CAP_GB` take precedence. See
[user cache cap](user-cache-cap.md) for pins, failures, settings and error codes
`cache_cap_bad_params` and `cache_cap_io`. P-20 already landed under ADR-8011.

Pipeline blobs and any shader/asset files written under `cache://` share that tree's
cap. Successful VFS whole-file and stream opens, and pipeline-cache reads, now update
recency. Read-only caches remain readable if the timestamp update fails. DX12's DXIL
cache uses the resolved user cap as its per-directory limit when the device is created;
its existing read-recency and atomic-write eviction remain in effect. Changing the user
setting after device creation takes effect for that DXIL limit on the next device.
Caches outside the user root are not silently walked: project cook inputs/outputs and
in-memory shader caches are outside this disk policy. Explicit pipeline directory
overrides outside `cache://` retain their existing policy. Files written this run stay
pinned, so the user cap is a soft limit when pins alone exceed it.

## Linux backend preference

`platform.paths {}` adds `xwayland_preferred`, a boolean describing the current process
policy, not proof of the compositor or backend that actually opened the window.
`REGIA_WINDOW_BACKEND=x11` requests X11 when DISPLAY is nonempty; `native` or `wayland`
disables the Hyprland preference. With the setting absent (or unknown), a colon-delimited
XDG_CURRENT_DESKTOP containing Hyprland requests X11. No DISPLAY means native selection.
The setting is read before event-loop creation and does not change an existing window.
On other OSes the reported preference is false. No environment variable is mutated.

## STUN candidates

`regia_net::nat::stun::StunCandidates` is a one-shot RFC 5389 binding transaction.
The game supplies the resolved STUN server, its actual game-socket address (including
port), fresh 96-bit secure transaction randomness and a lifetime in milliseconds.
Take `request(now_ms)` once, send those bytes to `server()` **from that game socket**,
and feed replies to `on_response(sender, bytes, now_ms)`. No extra socket, DNS, retry
or background work is started. Malformed, late, wrong-source and wrong-transaction
replies return false and do not publish an address. Unknown required attributes and
malformed attribute padding are refused. IPv4 and IPv6 XOR-MAPPED-ADDRESS are supported.

After discovery add the source to `RelayRegistrar::add_candidate_source` or
`JoinPath::add_candidate_source`; it implements `CandidateSource` and participates in
`nat::gather`. Only the socket it discovered gets the candidate; expiry removes it.
The published NAT report exposes it through `net.relay_status` under
`relays[].nat.candidates[]` with `kind:"srflx"` and `addr`. This is unauthenticated
address discovery, not a reachability verdict. The existing connectivity checks and
sealed handshake still decide the path. The STUN server is game configuration; no
third-party service is contacted by default.

## Hosting advice

The existing `net.host_check` response gains nullable `hosts[].advice`:

```json
{"cpu_ok":false,"suggested_host":"Fast machine","forward_to":"<lan-host>"}
```

Games measure the same representative simulation tick workload on lobby machines and
call `HostingAdvice::assess` with `CpuSample` rows, the host name and their CPU budget
in microseconds. Reserve the desired CPU headroom in that budget. Zero tick cost or
zero budget means unknown. The cheapest measured tick faster than the host wins, even if it also exceeds the budget, with display
name as the stable tie-break. Healthy or unmeasured hosts receive no suggestion.
The advice does not migrate hosts or reject players.

Pass the concrete LAN game endpoint as `lan`. To discover the outgoing interface
without sending a packet, use `nat::host_candidate_addrs(game_base, gateway)`.
Wildcard/loopback/multicast addresses or port zero produce no forwarding instruction.
The report tells the host which UDP endpoint to forward to; the existing relay probe
still tells whether forwarding actually works. Attach the advice to a host report
before `NetAgentState::publish_relay`; the registrar leaves it `None` until the game
supplies measurements. `net.host_check` keeps `host_check_bad_params` and
`host_check_unknown` as its only error codes.

## Private network identifiers

`regia_core::privacy::redact_network` is independently implemented from RFC address
ranges. The partner game P5 scrubber and its tests were never read. It replaces RFC 1918,
loopback, link-local, shared 100.64/10, IPv6 unique-local and mapped-private literals
with `[network]`, preserving ports and punctuation. Scoped IPv6 zones are removed
with the address. Local hostname suffixes (`.local`, `.lan`, `.home`, `.internal`),
localhost and exact supplied hostnames compare without ASCII case. Explicit host/hostname,
computername, machine_name, machine and local_host fields redact unknown names too.
`redact_local_network` captures HOSTNAME/COMPUTERNAME hints once. Supply additional
single-label names explicitly to `redact_network`; arbitrary words and public DNS
names are not guessed to be private hosts.

Text log output (including sync/async peer human logs), `logs.read`'s ring,
JSON telemetry string/debug fields and nested
JSON data, partial/final summary JSON, stable-schema local log exports, and `scrub_report`'s crash/feedback/recovery boundary all apply this policy.
Structured agent network APIs retain addresses for diagnostics and connectivity;
redaction applies to logs and exported reports. URL-encoded literals, LAN multicast/broadcast and deprecated site-local IPv6 are also
covered. `redact_network_value` and `redact_local_network_value` walk structured JSON string
values with an explicit work list, preserving ordinary schema names and scalar types even if a hostname
hint is numeric or a JSON keyword. Telemetry uses these typed helpers for nested data and
summary serialization. Private-address/local-domain map keys are anonymized too, with unique
suffixes so colliding redactions do not discard entries. Hostname hints apply to values rather
than schema keys. Public IPs and malformed IP-looking
text are preserved. This is text redaction, not removal of network data from binary
minidumps or arbitrary user-defined binary attachments.

Verification: run the `network_privacy`, `stun_candidates`, `hosting_advice`,
`cache_read_recency`, `window_backend` and telemetry `json_layer` tests. Through the
agent, inspect `platform.paths`, `platform.cache_cap`, `net.relay_status`,
`net.host_check`, and `logs.read` after a synthetic LAN-address log event.

Hostname matching also handles Unicode and names containing whitespace.
`redact_local_network_field(name, text)` preserves hostname field context for flat
structured log records; numeric telemetry fields retain their original types.
