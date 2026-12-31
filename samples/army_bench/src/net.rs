// SPDX-License-Identifier: MIT-0
//! The server side of the net layer: snapshots of the army for synthetic peers, without sockets.

use regia_app::prelude::*;
use regia_net::replication::{ConnWire, ServerReplication};
use regia_net::runtime::{NetNode, server_add_peer};
use regia_net::{
    LocalPeer, NetMode, NetPlayerId, NetPlugin, NetProfile, NetProfiles, NetSettings, NetViewpoint, PeerId,
    RelevanceShape, ReplicateOptions, install_net_interest,
};
use regia_scene::Transform;

use crate::config::ArmyConfig;
use crate::scene::{UnitNet, battle_point};

/// Units farther than this from a peer's viewpoint are not sent to it when interest is on.
pub const INTEREST_RADIUS: f32 = 150.0;

/// Bytes handed to the transport so far.
#[derive(Resource, Debug, Default, Clone, Copy)]
pub struct NetTraffic {
    /// Datagram payload bytes over all peers.
    pub bytes: u64,
    /// Datagrams over all peers.
    pub datagrams: u64,
}

/// Adds the server, the peers and, when asked for, interest management.
///
/// # Errors
/// The message of the profile's own check.
pub fn install(app: &mut App, config: &ArmyConfig) -> Result<(), String> {
    app.add_plugins(NetPlugin {
        mode: NetMode::DedicatedServer,
    });
    let world = app.world_mut();
    world.init_resource::<NetTraffic>();
    world.insert_resource(LocalPeer(Some(PeerId::SERVER)));
    {
        // The rate cap would hide the cost of a full snapshot behind a queue.
        let mut settings = world.get_resource_or_insert_with(NetSettings::default);
        settings.replication.client_rate_bytes = 50_000_000;
        settings.replication.spawns_per_send = 100_000;
        // The contract shape sends at 20 Hz; the default shape every tick.
        settings.replication.send_every_ticks = if config.contract { 3 } else { 1 };
    }
    regia_net::replication::register_replicated::<UnitNet>(world, ReplicateOptions::default());
    // Registered only with churn, so the wire of a run without it is unchanged.
    if config.churn.is_some() {
        regia_net::replication::register_replicated::<crate::churn::ItemNet>(
            world,
            ReplicateOptions::default(),
        );
    }
    regia_net::testing::set_commit_share(config.net_commit_share);
    if config.interest {
        install_net_interest(world);
        let mut profiles = world.resource_mut::<NetProfiles>();
        profiles
            .insert(
                "army",
                NetProfile {
                    relevance: RelevanceShape::Spatial {
                        radius: INTEREST_RADIUS,
                        hysteresis: 0.15,
                    },
                    ..NetProfile::default()
                },
            )
            .map_err(|e| format!("net profile: {e:?}"))?;
        profiles.set_default("army");
    }
    for i in 0..config.clients {
        let peer = PeerId(i as u32 + 1);
        server_add_peer(world, peer);
        world
            .resource_mut::<ServerReplication>()
            .set_wire(peer, ConnWire::Acked);
        if let Some(on) = config.spawn_templates {
            world
                .resource_mut::<ServerReplication>()
                .set_spawn_templates(peer, on);
        }
        if config.interest {
            world.spawn((
                NetViewpoint {
                    player: NetPlayerId { peer, local: 0 },
                },
                Transform::from_translation(battle_point(config.seed, 50, i as u64)),
            ));
        }
    }
    Ok(())
}

/// Stands in for the transport: counts and drops the datagrams and acknowledges the state.
pub fn deliver(
    config: Res<crate::scene::ArmyConfigRes>,
    mut node: ResMut<NetNode>,
    mut replication: ResMut<ServerReplication>,
    mut traffic: ResMut<NetTraffic>,
    mut digests: Option<ResMut<crate::order::Digests>>,
    mut churn: Option<ResMut<crate::churn::TickTraffic>>,
) {
    let _span = tracing::debug_span!("army_net_deliver").entered();
    for datagram in node.outbox.drain(..) {
        traffic.bytes += datagram.bytes.len() as u64;
        traffic.datagrams += 1;
        if let Some(churn) = &mut churn {
            churn.add(&datagram, true);
        }
        if let Some(digests) = &mut digests {
            digests.net.add_bytes(&datagram.bytes);
        }
    }
    for i in 0..config.0.clients {
        replication.ack_all_state(PeerId(i as u32 + 1));
    }
}
