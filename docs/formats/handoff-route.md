# Handoff route payloads (subformat version 2)

ADR-16153; `regia_net::handoff::HANDOFF_ROUTE_FORMAT_VERSION`. Live reliable network
payloads, not project files. Transport framing is unchanged. The legacy announce
(`0x48`, key[32], port u16) and roster (`0x4a`, epoch/version/loss/takeover u32,
count u8, entries[peer u32, address, key[32], ticket[16]]) remain byte for byte when
routes are direct. Integers and address ports are little-endian; addresses use the
existing 4/6 family byte and 4/16 address octets.

An explicit-route announce appends `R | 2 | route`. A roster with any relay route
appends `R | 2 | count u8 | routes[count]`. The count must equal the base roster
count; each route's direct address or relay control address must equal the base
entry's address. All counts retain the existing handoff bounds. There is no grant
change.

- Direct route: `0 u8 | address`.
- Relay route: `1 u8 | relay address | has_hint u8 | hint address? | code[6]`.
- Code is canonical uppercase from the existing join-code alphabet; addresses have
  nonzero ports and are neither unspecified nor multicast. Hints are advisory.

Version 1 has no tail. The decoder migrates it to `Direct(base_address)`;
`migrate_handoff_route_payload` exposes the canonical captured-payload migration.
Old readers reject tails as trailing bytes, and new readers reject unknown tail
versions. Direct-only rosters encode without a tail, even after migration.

Corpus: `crates/regia_agent/tests/fixtures/format-corpus/handoff-route/`, v1/v2 announce and roster
fixtures. `handoff::route::tests` checks byte-exact round trips, bounded truncation,
invalid fields and stale/forged updates. Schema hash:
`handoff_route_schema_fingerprint()`; migration sources `[1]`. No upgrade-project
file suffix exists for this network subformat (spec 12 § 4a net-wire exception).

`SHA256SUMS` in the corpus folder pins the four fixture byte sequences independently
of the live schema hash. The lead regenerates `format-hashes.ron` with the registered
fingerprint; fixture hashes are verified with `sha256sum -c SHA256SUMS`.
