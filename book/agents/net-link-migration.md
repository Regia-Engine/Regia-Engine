# NetLink host migration

`regia_net::link::migration::NetLinkMigration` connects ECS replication to the successor journal and authenticated handoff (SP-47, spec 120 § 10.5, ADR-10603). Insert it on the listen host and every client before starting their `NetLink`, and set `LinkOptions::crypto` to `CryptoMode::Required`. The normal `NetPlugin` / `NetLinkPlugin` schedules capture and publish automatically; headless callers use `net_link_receive`, `run_net_tick`, `net_link_flush` in that order.

```rust,wrap
use regia_ecs::prelude::*;
use regia_net::link::migration::{MigrationConfig, NetLinkMigration, register_migration_component, register_migration_resource};
use regia_net::Replicate;

#[derive(Component, Clone, Debug, Replicate)]
struct ServerOnlyState { energy: u32 }
#[derive(Resource, Clone, Debug, Replicate)]
struct MatchRules { round: u32 }

let mut world = World::new();
let config = MigrationConfig {
    listen_addr: ([0, 0, 0, 0], 7780).into(),
    ..Default::default()
};
world.insert_resource(NetLinkMigration::new(config));
register_migration_component::<ServerOnlyState>(&mut world);
register_migration_resource::<MatchRules>(&mut world);
```

Every client chooses a nonzero local listen port; direct migration requires it to be reachable. An original host configured with port zero reuses its original listen address if it has to return as a client. For direct migration, the original host advertises the IP address it sees and that port. `with_binder` accepts a `MigrationSocketBinder` for custom datagram transports; its closure must open the requested listen port and choose a fresh ephemeral port when asked for port zero. Both the old host connection and a successor's armed endpoint remain open until the handoff core commits or disarms. Migration attempts use the core's 100 ms handshake retry cadence; ordinary reconnect timing stays unchanged.

A match with a password keeps it: the promoted host asks new players for the password its own player joined with (`LinkOptions::password`). The players of the match come back with their ticket alone, so they return even when the lost host changed the password during the match; that newer password is not known to the new host, which can set its own with `net.password_set`.

Games with nonempty join data call `NetLinkMigration::set_host_join_data::<Game>(join)` before hosting so an isolated original host can return as a client. Unit join data needs no extra call. No credentials appear in the agent readout.

## State boundary

The adapter captures every `Replicated` entity, regardless of relevance, sleep or component audience. It captures every registered replication component, plus components registered with `register_migration_component` and resources registered with `register_migration_resource`. Extra migration components are not sent through ordinary client replication. Registration order and codec layouts are part of the protocol hash; an incompatible endpoint is refused by the existing content handshake.

Capture includes transforms, velocity, ownership and owner links, transform parents, player identities and local player indices, replication profile references, priority scale, combat heat, sleep/prediction flags, groups, level membership, scene GUIDs, prefab identity and the next unused network id. On promotion, the successor keeps its local `PeerId`, all captured entities keep their `NetId`, the lost host's ownership and player identities move to the dormant host seat (a previously promoted host keeps its existing nonzero player id), and references resolve after every entity has been allocated. Client presentation buffers and connection baselines restart. Following clients rebuild dynamic copies from the promoted authority, so spawns ahead of the promoted tick disappear; authored level copies keep their bindings. State absent at the promoted tick is removed.

Register all simulation state needed to continue the match. A codec's skipped/local fields and unregistered components or resources are outside the capture contract. Rendering, asset loading infrastructure and transport state are local. References from captured state must point to captured entities; the adapter reports an unmapped reference instead of silently losing it. The journal retains its existing 8 MiB full-state and 16 KiB per-tick record limits and bandwidth budget. A large unchanged component is omitted from per-tick changes. A change too large for one journal record re-seeds successors through the existing full-state path; they become warm after that snapshot arrives. Do not put secrets intended to stay exclusively on the original host in a migration-enabled match: appointed successors receive the full authority state.

## Existing agent method: `net.migration`

No new RPC method is needed. The adapter publishes under `NetLink::label()` every flush:

- The endpoint's journal object reports role/state, tick, successor ranks, lag, digest comparisons, `promotable`, refusals and `last_refusal`.
- `handoff` reports the roster, epoch, armed/promoted/resumed state, resumed peers and quorum.
- `NetLinkMigration::poll_event` gives the game the existing `HandoffEvent` readout; `NetLink::take_events` remains available independently. An old host's terminal event is deferred while migration runs; successful resume emits `PeerRestored`, and exhaustion of an already ended host emits the reason `host_migration_failed`.

Use the existing wait/expect surface against these values:

```text
wait_until net.migration {"endpoint":"server"}: endpoints[0].state == "warm"
expect net.migration {"endpoint":"client"}: endpoints[0].promotable == true
expect net.migration {"endpoint":"server"}: endpoints[0].digest_mismatches == 0
wait_until net.migration {"endpoint":"client"}: endpoints[0].handoff.role == "promoted"
expect net.migration {"endpoint":"client"}: endpoints[0].handoff.quorum == true
```

The existing [journal and handoff codes](net-migration.md) still apply. Adapter codes appear in the journal's `last_refusal`:

| Code | Meaning |
|---|---|
| `ecs_migration_bind` | A successor listen or resume socket could not be opened. |
| `ecs_migration_channel` | A migration message used the wrong delivery class or was split. |
| `ecs_migration_decode` | Captured state or a delta could not be decoded. |
| `ecs_migration_encryption_required` | Host migration requires sealed links (`CryptoMode::Required`). |
| `ecs_migration_encode` | State could not be encoded. |
| `ecs_migration_full_too_large` | A full authority snapshot exceeded 8 MiB. |
| `ecs_migration_host_join` | The original host needs its nonempty join data configured before returning. |
| `ecs_migration_identity` | A successor could not obtain its server identity. |
| `ecs_migration_listen_port` | A client was configured with listen port zero. |
| `ecs_migration_no_client` | An operation required a client's game/endpoint configuration. |
| `ecs_migration_no_host` | A host migration message arrived before a host journal existed. |
| `ecs_migration_not_warm` | The successor lost its complete journal before arming or committing. |
| `ecs_migration_no_plan` | A commit lacked an armed endpoint or promotion plan. |
| `ecs_migration_schema` | State does not match the registered simulation schema. |
| `ecs_migration_send` | A control announcement could not enter the reliable send queue; one pending announcement is retained for a later pump. |
| `ecs_migration_tick` | A promotion tick could not be represented or installed. |
| `ecs_migration_unmapped_reference` | Captured state referred to an entity outside the captured authority. |

The default direct route needs a reachable successor endpoint. Configuring `with_relay` uses the existing NAT traversal and relay setup described below. Successors holding different rosters still follow the existing handoff policy. State ahead of the delivered journal rolls back on promotion.

## Deterministic checks

Run `cargo test -p regia_net --test link_migration` for actual encrypted `NetLink`s with a manually stepped clock, and `cargo test -p regia_net --lib migration_snapshot` for full-state capture, private audiences, forward references, resource state, delta removals, decode refusal and id allocation. These checks require no window, GPU, sleep, filesystem fixture or golden image.

The link suite also runs 16-player handoff and first-successor-dead fallback with the existing `home` and `bad` conditioner presets at seeds 1, 17 and 71. Conditioning covers initial handshakes and journal seeding; the migration deadlines remain 280 fixed ticks (under 5 seconds) and 470 fixed ticks (under 8 seconds). These presets are distinct from the separate net-soak harness's fault models.

## Relay-aware successors

Configure `NetLinkMigration::new(config).with_relay(relay_addr)` on each endpoint
that can become a successor (ADR-16153). Resume-only clients learn the rendezvous
from the roster and need no relay configuration. Custom transports use
`NetLinkMigration::with_binder(config, binder).with_relay(relay_addr)`. The configured
listen port remains nonzero. The adapter reserves that future server socket, registers
its promotion key, and announces it only after the relay returns a code. It keeps the
registration alive while warm, armed and promoted; promotion reuses the game half of
that socket. A changed code is reannounced through the current host.

Resume attempts use `JoinPath` for ICE punch and relay fallback. The adapter retains
the route controller after acceptance for nomination and allocation refresh. It pins
the roster's promotion key and presents the existing per-peer resume ticket. A code
or copied registration metadata cannot replace the endpoint's private-key proof.

Expect `handoff.successors[rank].route == "relay"` in `net.migration` before loss.
The row's `addr` is the rendezvous control address, and the route can still nominate
a direct pair for its traffic. Codes and credentials are absent from the readout.
Promotion refuses `handoff_route_pending` if the live reservation no longer matches
the roster; mismatched registration/lookup keys report `handoff_route_identity`.
See [Successor routes](net-migration.md#successor-routes) for the core API, refusal
codes and validation. `link_migration::netlink_migration_reserves_relay_routes_and_reuses_the_promoted_game_socket`
exercises reservation and promotion through the ECS adapter.
