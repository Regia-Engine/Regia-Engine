// SPDX-License-Identifier: MPL-2.0
//! The weather review's authoritative-break replication regression.
#![cfg(all(feature = "client", feature = "net"))]

use std::sync::Arc;

use regia_app::FixedTime;
use regia_ecs::ecs::message::Messages;
use regia_ecs::prelude::*;
use regia_framework::destruction_net::{
    DestructionNet, destruction_net_client, destruction_net_server, install_destruction_net,
};
use regia_framework::foliage_breaks::spawn_break_debris;
use regia_net::model::NetMode;
use regia_net::testing::{LoopbackHub, NetProcess};
use regia_physics::destruction::{
    Authority, DestructiblePose, Destruction, DestructionBroke, DestructionFxMessage, NavmeshInvalidated,
    step_destruction,
};
use regia_physics::world::PhysicsWorld;
use regia_render::foliage_dynamics::PlantDynamics;
use regia_render::foliage_dynamics::weather::PlantBreaks;

fn setup(world: &mut World) {
    let mode = *world.resource::<NetMode>();
    install_destruction_net(world);
    world.insert_resource(Destruction::new(if mode.is_client() {
        Authority::Replica
    } else {
        Authority::Server
    }));
    world.insert_resource(FixedTime::default());
    world.init_resource::<Messages<DestructionBroke>>();
    world.init_resource::<Messages<DestructionFxMessage>>();
    world.init_resource::<Messages<NavmeshInvalidated>>();
}

fn schedule(process: &mut NetProcess) {
    process
        .gameplay
        .add_systems((destruction_net_client, step_destruction, destruction_net_server).chain());
}

/// Spec 141 § 10.3 / § 13 and the weather brief require server-decided breaks to use
/// destruction replication. A client which did not independently break the branch must
/// receive its newly generated debris asset rather than stall waiting for an unknown key.
#[test]
fn review_server_foliage_debris_reaches_a_client_without_a_local_break() {
    let mut hub = LoopbackHub::new(NetMode::DedicatedServer, 7, setup);
    schedule(&mut hub.server);
    let client = hub.add_client();
    schedule(&mut hub.clients[client]);
    hub.run(8);
    assert!(
        hub.clients[client]
            .world
            .resource::<DestructionNet>()
            .in_step(NetMode::Client)
    );

    let model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    let mut breaks = PlantBreaks::new(&model, 0.8);
    let debris = breaks.force_break(&model, 1, 9).expect("server break");
    let mut destruction = hub
        .server
        .world
        .remove_resource::<Destruction>()
        .expect("server destruction");
    let mut physics = PhysicsWorld::default();
    let id = spawn_break_debris(
        &mut destruction.world,
        &mut destruction.physics,
        &mut physics,
        &debris,
        DestructiblePose::at([0.0, 10.0, 0.0]),
        [0.0; 3],
        7,
    )
    .expect("server debris body");
    let asset = Arc::clone(destruction.world.instance(id).expect("server instance").asset());
    hub.server.world.insert_resource(destruction);
    hub.server.world.insert_resource(physics);
    hub.run(32);
    let replicated = hub.clients[client]
        .world
        .resource::<Destruction>()
        .world
        .instance(id)
        .is_some();
    let missing = hub.clients[client]
        .world
        .resource::<DestructionNet>()
        .stats()
        .missing_assets
        .clone();

    // Control: supplying exactly the asset the weather bridge generated unblocks the
    // same stream, proving that this is asset distribution, not a failed network setup.
    hub.clients[client]
        .world
        .resource_mut::<DestructionNet>()
        .register_asset(asset);
    hub.run(32);
    assert!(
        hub.clients[client]
            .world
            .resource::<Destruction>()
            .world
            .instance(id)
            .is_some()
    );
    assert!(
        hub.clients[client]
            .world
            .resource::<DestructionNet>()
            .in_step(NetMode::Client)
    );
    assert!(
        replicated && missing.is_empty(),
        "server-only foliage debris {id:?} never reached the client; missing asset keys: {missing:?}"
    );
}

fn net_foliage_app(
    mode: NetMode,
    peer: regia_net::model::PeerId,
    model: Arc<PlantDynamics>,
    wind: regia_scene::wind_field::WindField,
) -> (regia_app::App, Entity) {
    net_foliage_app_with(mode, peer, model, wind, true)
}

/// [`net_foliage_app`] with the clock choice: `fixed_step` steps a 60 Hz `FixedUpdate` every
/// frame; otherwise the app keeps automatic wall-clock time, whose first frame has a zero delta
/// and runs no `FixedUpdate`.
fn net_foliage_app_with(
    mode: NetMode,
    peer: regia_net::model::PeerId,
    model: Arc<PlantDynamics>,
    wind: regia_scene::wind_field::WindField,
    fixed_step: bool,
) -> (regia_app::App, Entity) {
    use regia_app::{App, PostUpdate, enable_fixed_step};
    use regia_framework::destruction_net::DestructionNetPlugin;
    use regia_framework::foliage_breaks::FoliageWeatherPlugin;
    use regia_net::NetPlugin;
    use regia_net::model::LocalPeer;
    use regia_physics::PhysicsPlugin;
    use regia_physics::destruction::DestructionPlugin;
    use regia_render::Camera;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let mut app = App::new();
    if fixed_step {
        enable_fixed_step(&mut app, 60.0);
    }
    app.add_systems(PostUpdate, propagate_transforms);
    let authority = if mode.is_client() {
        Authority::Replica
    } else {
        Authority::Server
    };
    app.add_plugins((
        PhysicsPlugin,
        NetPlugin { mode },
        DestructionPlugin { authority },
        DestructionNetPlugin,
        FoliageDynamicsPlugin,
        FoliageWeatherPlugin,
    ));
    app.insert_resource(LocalPeer(Some(peer)));
    app.insert_resource(wind);
    app.world_mut().spawn((Transform::default(), Camera::default()));
    let plant = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(model),
        ))
        .id();
    (app, plant)
}

fn pump_multi(server: &mut regia_app::App, clients: &mut [(regia_net::model::PeerId, regia_app::App)]) {
    use regia_net::runtime::NetNode;

    server.update();
    let down = std::mem::take(&mut server.world_mut().resource_mut::<NetNode>().outbox);
    for (peer, client) in clients.iter_mut() {
        for d in &down {
            if d.peer == *peer {
                client.world_mut().resource_mut::<NetNode>().inbox.push(d.clone());
            }
        }
        client.update();
        let up = std::mem::take(&mut client.world_mut().resource_mut::<NetNode>().outbox);
        let mut node = server.world_mut().resource_mut::<NetNode>();
        node.inbox.extend(up.into_iter().map(|mut d| {
            d.peer = *peer;
            d
        }));
    }
}

/// Spec 141 § 10.3 / § 13: a replica running `FoliageWeatherPlugin` must never define its
/// own debris (which collides with the server's `Define` and causes `destruction_bad_snapshot`),
/// and must receive the server's debris and hidden-bone state.
#[test]
fn review_replica_with_weather_plugin_does_not_spawn_local_debris_and_replicates_hidden_bones() {
    use regia_framework::foliage_breaks::FoliageWeatherTotals;
    use regia_net::model::PeerId;
    use regia_net::runtime::server_add_peer;
    use regia_render::SkinJoints;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_scene::wind_field::WindField;

    let mut model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    model.params.breakable = true;
    model.params.modulus_of_rupture_pa = 1.0;
    let model = Arc::new(model);
    let storm = WindField {
        turbulence_override: Some(0.0),
        ..WindField::with_mean([10.0, 0.0])
    };
    let (mut server, server_plant) = net_foliage_app(
        NetMode::DedicatedServer,
        PeerId::SERVER,
        Arc::clone(&model),
        storm.clone(),
    );
    let (client, client_plant) = net_foliage_app(NetMode::Client, PeerId(1), Arc::clone(&model), storm);
    server_add_peer(server.world_mut(), PeerId(1));
    let mut clients = vec![(PeerId(1), client)];

    for _ in 0..24 {
        pump_multi(&mut server, &mut clients);
    }

    let server_hidden = server
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .hidden_bones(server_plant);
    assert!(
        !server_hidden.is_empty(),
        "server storm must break at least one bone"
    );
    let server_debris = server.world().resource::<FoliageWeatherTotals>().debris;
    assert!(server_debris > 0, "server spawned debris");

    let client = &clients[0].1;
    let client_totals = *client.world().resource::<FoliageWeatherTotals>();
    assert_eq!(
        client_totals.debris, 0,
        "replica must never spawn local debris into Destruction: {client_totals:?}"
    );
    let client_net = client.world().resource::<DestructionNet>();
    assert_eq!(
        client_net.stats().last_problem,
        None,
        "replica lost step on server foliage debris: {:?}",
        client_net.stats()
    );
    assert!(
        client_net.stats().missing_assets.is_empty(),
        "replica stalled on missing debris asset: {:?}",
        client_net.stats()
    );
    assert!(client_net.in_step(NetMode::Client));
    assert_eq!(
        client.world().resource::<Destruction>().world.structure_hash(),
        server.world().resource::<Destruction>().world.structure_hash(),
        "replica destruction world must match server"
    );
    let client_hidden = client
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .hidden_bones(client_plant);
    assert_eq!(
        client_hidden, server_hidden,
        "replica plant must replicate the server's hidden bones"
    );
    let palette = &client
        .world()
        .get::<SkinJoints>(client_plant)
        .expect("client skin palette")
        .palette;
    for &b in &server_hidden {
        let m = palette[usize::from(b)].m;
        let linear_max = m
            .iter()
            .flat_map(|row| row[..3].iter())
            .map(|v| v.abs())
            .fold(0.0f32, f32::max);
        assert!(
            linear_max < 1e-6,
            "replicated hidden bone {b} must be collapsed on the replica palette: {m:?}"
        );
    }
}

/// Spec 141 § 10.3 / § 13: a server-only break in calm air replicates both the debris body
/// and the plant's hidden bones to connected clients and late joiners without stalling later ops.
#[test]
fn review_server_only_foliage_break_replicates_hidden_bones_and_late_joiner() {
    use regia_net::model::PeerId;
    use regia_net::runtime::server_add_peer;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_scene::wind_field::WindField;

    let mut model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    model.params.breakable = false;
    let child = (model.bones.len() - 1) as u16;
    let model = Arc::new(model);
    let calm = WindField::with_mean([0.0, 0.0]);
    let (mut server, server_plant) = net_foliage_app(
        NetMode::DedicatedServer,
        PeerId::SERVER,
        Arc::clone(&model),
        calm.clone(),
    );
    let (client1, client1_plant) =
        net_foliage_app(NetMode::Client, PeerId(1), Arc::clone(&model), calm.clone());
    server_add_peer(server.world_mut(), PeerId(1));
    let mut clients = vec![(PeerId(1), client1)];

    for _ in 0..4 {
        pump_multi(&mut server, &mut clients);
    }

    server
        .world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(server_plant, child, 4, ([0.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
        .expect("server break");
    for _ in 0..8 {
        pump_multi(&mut server, &mut clients);
    }

    // Late joiner connects after the break already happened on the server.
    let (client2, client2_plant) = net_foliage_app(NetMode::Client, PeerId(2), Arc::clone(&model), calm);
    server_add_peer(server.world_mut(), PeerId(2));
    clients.push((PeerId(2), client2));
    for _ in 0..8 {
        pump_multi(&mut server, &mut clients);
    }

    let server_hash = server.world().resource::<Destruction>().world.structure_hash();
    assert_eq!(
        server.world().resource::<Destruction>().world.instances().count(),
        1
    );
    for (label, (_, client), plant) in [
        ("live client", &clients[0], client1_plant),
        ("late joiner", &clients[1], client2_plant),
    ] {
        let net = client.world().resource::<DestructionNet>();
        assert!(
            net.in_step(NetMode::Client) && net.stats().missing_assets.is_empty(),
            "{label} stalled: {:?}",
            net.stats()
        );
        assert_eq!(
            client.world().resource::<Destruction>().world.structure_hash(),
            server_hash,
            "{label} destruction hash mismatch"
        );
        assert_eq!(
            client
                .world()
                .resource::<FoliageDynamicsRuntime>()
                .hidden_bones(plant),
            vec![child],
            "{label} missing replicated hidden bone {child}"
        );
    }
}

/// Spec 141 § 10.3 / § 13: a client's first frame under automatic time runs no `FixedUpdate`, so
/// the client net systems have not run yet, while the foliage clock still integrates a tick. The
/// replica must not decide a storm break on that frame: nothing hides a bone before the server's
/// hidden-bone set arrives.
#[test]
fn fix_replica_first_automatic_frame_decides_no_storm_break() {
    use regia_net::model::PeerId;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_scene::wind_field::WindField;

    let mut model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    model.params.breakable = true;
    model.params.modulus_of_rupture_pa = 1.0;
    let model = Arc::new(model);
    let storm = WindField {
        turbulence_override: Some(0.0),
        ..WindField::with_mean([10.0, 0.0])
    };
    // Control: the same storm on an authoritative world breaks the plant on its first frame, so
    // the replica result below is the authority gate, not a calm fixture.
    let (mut offline, offline_plant) = net_foliage_app_with(
        NetMode::Offline,
        PeerId::SERVER,
        Arc::clone(&model),
        storm.clone(),
        false,
    );
    offline
        .world_mut()
        .resource_mut::<regia_render::foliage_dynamics::FoliageClock>()
        .auto_advance = true;
    offline.update();
    let offline_rt = offline.world().resource::<FoliageDynamicsRuntime>();
    assert!(
        offline_rt.break_count() > 0 && !offline_rt.hidden_bones(offline_plant).is_empty(),
        "the storm breaks an authoritative plant on the first frame"
    );

    let (mut client, plant) = net_foliage_app_with(NetMode::Client, PeerId(1), model, storm, false);
    client
        .world_mut()
        .resource_mut::<regia_render::foliage_dynamics::FoliageClock>()
        .auto_advance = true;
    client.update();
    let rt = client.world().resource::<FoliageDynamicsRuntime>();
    assert!(!rt.is_authoritative(), "a client run time is not authoritative");
    assert_eq!(
        rt.break_count(),
        0,
        "a replica decided a storm break on its first frame"
    );
    assert!(
        rt.hidden_bones(plant).is_empty(),
        "a replica hid bones without a server message: {:?}",
        rt.hidden_bones(plant)
    );
}

/// Spec 141 § 10.3 / § 13: the server's hidden-bone list replaces the replica's set; a bone the
/// replica hid itself is restored when the server's list does not name it.
#[test]
fn fix_replicated_hidden_set_replaces_the_local_set() {
    use regia_net::model::PeerId;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_scene::wind_field::WindField;

    let mut model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    model.params.breakable = true;
    let (mut client, plant) = net_foliage_app_with(
        NetMode::Client,
        PeerId(1),
        Arc::new(model),
        WindField::with_mean([0.0, 0.0]),
        true,
    );
    client.update();
    let mut rt = client.world_mut().resource_mut::<FoliageDynamicsRuntime>();
    let key = rt.plant_key(plant).expect("registered plant");
    // Bone 1 is the break the server-side regressions use on this model.
    rt.break_bone(plant, 1, 1, ([0.0; 3], [0.0, 0.0, 0.0, 1.0]))
        .expect("local break");
    let local = rt.hidden_bones(plant);
    assert!(!local.is_empty(), "the local break hides its subtree");
    // An empty server list clears what the replica hid itself.
    assert!(
        rt.apply_replicated_hidden(Some(plant), key, &[]),
        "an empty server list changes a plant with hidden bones"
    );
    assert!(
        rt.hidden_bones(plant).is_empty(),
        "an empty server list leaves no hidden bone: {:?}",
        rt.hidden_bones(plant)
    );
    // The server's list is taken as it is, smaller lists included.
    assert!(rt.apply_replicated_hidden(Some(plant), key, &local));
    assert_eq!(rt.hidden_bones(plant), local);
    if local.len() > 1 {
        let fewer = local[..1].to_vec();
        assert!(rt.apply_replicated_hidden(Some(plant), key, &fewer));
        assert_eq!(
            rt.hidden_bones(plant),
            fewer,
            "the replica's hidden set is exactly the server's list"
        );
    }
}

/// Despawning a broken plant on the server and respawning an intact plant at the same root must
/// clear the replicated hidden-bone set on the client.
#[test]
fn ff_replicated_break_clears_on_despawn_and_respawn() {
    use regia_net::model::PeerId;
    use regia_net::runtime::server_add_peer;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliagePlantModel};
    use regia_scene::Transform;
    use regia_scene::wind_field::WindField;

    let mut model = PlantDynamics::from_bytes(include_bytes!(
        "../../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin"
    ))
    .expect("corpus model");
    model.params.breakable = true;
    let model = Arc::new(model);

    let (mut server, srv_plant) = net_foliage_app_with(
        NetMode::DedicatedServer,
        PeerId::SERVER,
        Arc::clone(&model),
        WindField::with_mean([0.0, 0.0]),
        true,
    );
    let (client, cli_plant) = net_foliage_app_with(
        NetMode::Client,
        PeerId(1),
        Arc::clone(&model),
        WindField::with_mean([0.0, 0.0]),
        true,
    );
    server_add_peer(server.world_mut(), PeerId(1));
    let mut clients = vec![(PeerId(1), client)];
    for _ in 0..3 {
        pump_multi(&mut server, &mut clients);
    }

    // Break the plant on the server and replicate to the client.
    server
        .world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(srv_plant, 1, 3, ([0.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
        .expect("server break");
    for _ in 0..3 {
        pump_multi(&mut server, &mut clients);
    }
    assert!(
        !clients[0]
            .1
            .world()
            .resource::<FoliageDynamicsRuntime>()
            .hidden_bones(cli_plant)
            .is_empty(),
        "client must receive the replicated break first"
    );

    // Despawn the broken plant on both sides and pump so the clear propagates.
    server.world_mut().despawn(srv_plant);
    clients[0].1.world_mut().despawn(cli_plant);
    for _ in 0..3 {
        pump_multi(&mut server, &mut clients);
    }

    // Spawn a fresh intact plant at the exact same root position.
    let root = regia_core::math::Vec3::new(0.0, 0.0, -4.0);
    let _srv_new = server
        .world_mut()
        .spawn((
            Transform::from_translation(root),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::clone(&model)),
        ))
        .id();
    let cli_new = clients[0]
        .1
        .world_mut()
        .spawn((
            Transform::from_translation(root),
            FoliageDynamics::default(),
            FoliagePlantModel(model),
        ))
        .id();
    for _ in 0..3 {
        pump_multi(&mut server, &mut clients);
    }
    let hidden = clients[0]
        .1
        .world()
        .resource::<FoliageDynamicsRuntime>()
        .hidden_bones(cli_new);
    assert!(
        hidden.is_empty(),
        "respawned plant at the same root must be intact on the client, got hidden={hidden:?}"
    );
}
