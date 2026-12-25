// SPDX-License-Identifier: MPL-2.0
//! Cross-feature interaction tests for the combined netcode stack (ADR-17220):
//!
//! 1. Distance-tiered prediction (`prediction.tiered`, ADR-16727) + play-feel clean adoption and
//!    own-entity snap metrics (ADR-17195).
//! 2. Host-side slow-seat degradation (`SlowSeatPolicy`, ADR-17190) + server teleports and
//!    proxy-to-predicted promotions on degraded seats.
//! 3. Catch-up `TAG_INPUT` coalescing (ADR-17190) + thin-uplink `input_send_interval` and low
//!    `input_redundancy` (zero dropped input ticks across multi-substep catch-up frames).
//! 4. All three features together: tiered prediction + rules-mismatch policy + decoupled I/O pump
//!    on one slow client alongside an unpumped slow client degraded by the host.

use std::net::SocketAddr;
use std::time::Duration;

use glam::Vec3;
use regia_app::{App, FixedTime, FixedUpdate, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_net::conditioner::ConditionerConfig;
use regia_net::crypto::CryptoMode;
use regia_net::interp::install_interpolation;
use regia_net::link::{LinkClock, LinkEvent, LinkInterpolationPlugin, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::play_feel::PredictionRunState;
use regia_net::predict::{
    ClientPrediction, ServerPrediction, prediction_status, report_rules_hashes, set_input_send_interval,
};
use regia_net::prelude::*;
use regia_net::replication::{
    NetPredicted, NetVelocity, ServerReplication, TransformReplication, net_teleport, register_replicated,
};
use regia_net::slow_seat::SlowSeatPolicy;
use regia_net::{
    InputCommand, NetInput, NetMode, NetOwner, NetPlayer, NetPlayerId, NetPlugin, NetRole, NetSet,
    NetSettings, Replicate, ReplicateOptions, Replicated, Tolerance, add_net_input, add_predicted_systems,
    predict,
};
use regia_scene::transform::Transform;

const TICK_HZ: f64 = 60.0;
const TICK_US: u64 = 16_667;
const FAR_ORIGIN_X: f32 = 1678.0;

#[derive(Debug)]
struct ComboGame;

impl NetGame for ComboGame {
    type Message = regia_net::bridge::NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.net_combo";
    const PROTOCOL_VERSION: u32 = 1;
}

#[derive(Clone, Debug, PartialEq, Default, Replicate)]
struct ComboInput {
    throttle: i8,
    seq: u32,
}

impl NetInput for ComboInput {
    fn on_missing(last: &Self) -> Self {
        Self {
            throttle: last.throttle,
            seq: last.seq,
        }
    }
}

#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
struct MoverState {
    vel: Vec3,
}

#[derive(Resource, Clone, Copy, Debug)]
struct AccelScale(f32);

#[derive(Resource, Default)]
struct LocalDriver {
    throttle: i8,
    seq: u32,
}

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn write_local_input(
    mode: Res<NetMode>,
    mut driver: ResMut<LocalDriver>,
    mut q: Query<&mut InputCommand<ComboInput>>,
) {
    if !matches!(*mode, NetMode::Client) {
        return;
    }
    driver.seq = driver.seq.saturating_add(1);
    let seq = driver.seq;
    let throttle = driver.throttle;
    for mut cmd in &mut q {
        cmd.value.throttle = throttle;
        cmd.value.seq = seq;
    }
}

type MoverQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        &'static mut MoverState,
        Option<&'static mut NetVelocity>,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
    ),
>;

fn step_movers(
    cx: regia_net::predict::PredictionCx,
    scale: Res<AccelScale>,
    inputs: Query<(&NetPlayer, &InputCommand<ComboInput>)>,
    mut q: MoverQuery<'_, '_>,
) {
    let dt = 1.0_f32 / TICK_HZ as f32;
    for (mut tf, mut st, net_vel, owner, role) in &mut q {
        if !cx.simulates(role) {
            continue;
        }
        let cmd = cx
            .owner_player(owner)
            .and_then(|p| inputs.iter().find(|(np, _)| np.id == p).map(|(_, c)| &c.value))
            .cloned()
            .unwrap_or_default();
        let target_vx = f32::from(cmd.throttle) * 0.1 * scale.0;
        st.vel.x += (target_vx - st.vel.x) * 0.25;
        tf.translation += st.vel * dt;
        if let Some(mut nv) = net_vel {
            nv.0 = st.vel;
        }
    }
}

fn build_app(mode: NetMode, settings: NetSettings, accel_scale: f32) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, TICK_HZ);
    app.world_mut().resource_mut::<FixedTime>().max_substeps = 8;
    let send_every = f64::from(settings.replication.send_every_ticks.max(1));
    app.insert_resource(settings);
    app.insert_resource(AccelScale(accel_scale));
    app.insert_resource(LocalDriver { throttle: 50, seq: 0 });
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    if mode == NetMode::Client {
        install_interpolation(app.world_mut(), TICK_HZ, send_every);
        app.add_plugins(LinkInterpolationPlugin);
    }
    let w = app.world_mut();
    register_replicated::<MoverState>(w, ReplicateOptions::default());
    predict::<Transform>(w, Tolerance::pose(0.01, 0.02)).expect("predict Transform");
    predict::<MoverState>(w, Tolerance::Exact).expect("predict MoverState");
    regia_net::predict::predict_local_writes::<NetVelocity>(w);
    add_net_input::<ComboInput>(w).expect("add_net_input");
    add_predicted_systems(w, step_movers);
    app.add_systems(
        FixedUpdate,
        write_local_input.after(NetSet::Apply).before(NetSet::Predict),
    );
    app
}

fn spawn_mover(world: &mut World, owner: PeerId, pos: Vec3, predicted: bool) -> Entity {
    let mut ent = world.spawn((
        Replicated {
            transform: TransformReplication::Movement,
            ..Replicated::default()
        },
        Transform::from_translation(pos),
        NetVelocity(Vec3::ZERO),
        MoverState::default(),
        NetOwner(owner),
    ));
    if predicted {
        ent.insert(NetPredicted);
    }
    ent.id()
}

fn step_app(app: &mut App, now_us: u64, dt_us: u64) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_micros(dt_us)));
    app.world_mut()
        .resource_mut::<NetLink>()
        .set_manual_time_us(now_us);
    app.update();
}

/// Interaction 1: `prediction.tiered.enabled = true` (ADR-16727) must preserve ADR-17195's clean
/// spawn/promotion adoption (`spawn_placements`, zero snap on 1,678 m promotion) AND record
/// genuine Near own-entity corrections in `own_correction_max_m` / `snaps_over_25cm`.
#[test]
fn tiered_prediction_honors_clean_adoption_and_records_play_feel_metrics() {
    let net = LoopbackNet::new();
    let host_addr = addr(19_401);

    let mut host_settings = NetSettings::default();
    host_settings.replication.send_every_ticks = 2;
    let mut host = build_app(NetMode::ListenServer, host_settings, 1.0);
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host-tiered".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<ComboGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");

    let mut client_settings = NetSettings::default();
    client_settings.replication.send_every_ticks = 2;
    client_settings.prediction.tiered.enabled = true;
    client_settings.prediction.tiered.near_radius_m = 30.0;
    client_settings.prediction.tiered.mid_radius_m = 100.0;
    let mut client = build_app(NetMode::Client, client_settings, 1.0);
    let client_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "tiered-client".into(),
        label: "client-tiered".into(),
        ..LinkOptions::default()
    };
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<ComboGame>(
            Box::new(net.bind(addr(0)).expect("bind client")),
            host_addr,
            &client_opts,
        )
        .expect("connect");

    let mut peer_id: Option<PeerId> = None;
    let mut first_veh: Option<Entity> = None;
    let mut promoted_veh: Option<Entity> = None;
    let mut now_us = 0u64;

    // Phase 1: start prediction, then promote a far-origin proxy (1678 m) into NetPredicted.
    for step in 0..180u32 {
        step_app(&mut host, now_us, TICK_US);
        for ev in host.world_mut().resource_mut::<NetLink>().take_events() {
            if let LinkEvent::Joined { peer, .. } = ev {
                peer_id = Some(peer);
                first_veh = Some(spawn_mover(host.world_mut(), peer, Vec3::ZERO, true));
                promoted_veh = Some(spawn_mover(host.world_mut(), PeerId::SERVER, Vec3::ZERO, false));
            }
        }
        if step == 70
            && let (Some(peer), Some(veh)) = (peer_id, promoted_veh)
            && let Ok(mut ent) = host.world_mut().get_entity_mut(veh)
        {
            ent.insert((
                Transform::from_translation(Vec3::new(FAR_ORIGIN_X, 0.0, 0.0)),
                NetPredicted,
                NetOwner(peer),
            ));
        }
        step_app(&mut client, now_us, TICK_US);
        now_us += TICK_US;
    }

    {
        let cp = client.world().resource::<ClientPrediction>();
        assert!(
            cp.spawn_placements() >= 2,
            "tiered prediction must count both initial spawn and far-origin promotion as clean placements: spawn_placements={}, stats={:?}",
            cp.spawn_placements(),
            cp.stats
        );
        assert_eq!(
            cp.stats.snaps, 0,
            "1678 m promotion under tiered prediction must not count as a snap: stats={:?}",
            cp.stats
        );
        assert_eq!(
            cp.snaps_over_25cm(),
            0,
            "1678 m promotion under tiered prediction must not count as >25 cm snap: stats={:?}",
            cp.stats
        );
        assert!(
            cp.own_correction_max_m() <= 0.05,
            "1678 m promotion under tiered prediction must not inflate own_correction_max_m ({})",
            cp.own_correction_max_m()
        );
    }

    // Phase 2: inject a genuine 0.8 m authoritative divergence on the Near own entity without a
    // teleport and verify tiered rollback reports it in play-feel metrics.
    if let Some(veh) = first_veh
        && let Some(mut tf) = host.world_mut().get_mut::<Transform>(veh)
    {
        tf.translation.x += 0.80;
    }
    for _ in 0..60u32 {
        step_app(&mut host, now_us, TICK_US);
        step_app(&mut client, now_us, TICK_US);
        now_us += TICK_US;
    }

    let cp = client.world().resource::<ClientPrediction>();
    assert!(
        cp.own_correction_max_m() >= 0.40,
        "tiered rollback must record Near own-entity correction error in own_correction_max_m (got {})",
        cp.own_correction_max_m()
    );
    assert!(
        cp.snaps_over_25cm() >= 1,
        "tiered rollback must increment snaps_over_25cm for >0.25 m Near own-entity correction (got {})",
        cp.snaps_over_25cm()
    );
}

/// Interaction 2: Host-side slow-seat coalescing (`SlowSeatPolicy`, ADR-17190) must never drop
/// one-shot `net_teleport` bits or `NetPredicted` promotions (`predicted_flipped`) on a degraded
/// seat, even when the event lands on a send tick that would otherwise be coalesced.
#[test]
fn slow_seat_degradation_preserves_teleports_and_promotion_for_predicted_entities() {
    let net = LoopbackNet::new();
    let host_addr = addr(19_402);
    let wan = ConditionerConfig {
        enabled: true,
        seed: 77,
        delay_ms: 55,
        jitter_ms: 0,
        loss: 0.0,
        duplicate: 0.0,
        reorder: 0.0,
        ..ConditionerConfig::default()
    };

    let mut host_settings = NetSettings::default();
    host_settings.replication.send_every_ticks = 2;
    let mut host = build_app(NetMode::ListenServer, host_settings, 1.0);
    // Short hold window so an unpumped 10 fps client reliably enters tier >= 2 (3x coalescing).
    host.world_mut()
        .resource_mut::<ServerReplication>()
        .set_slow_seat_policy(SlowSeatPolicy {
            degrade_hold_ticks: 6,
            recover_hold_ticks: 300,
            tier1_ack_interval_ms: 60.0,
            tier2_ack_interval_ms: 90.0,
            ..SlowSeatPolicy::default()
        });
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: wan.clone(),
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host-slow-tp".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<ComboGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");

    let mut client_settings = NetSettings::default();
    client_settings.replication.send_every_ticks = 2;
    client_settings.prediction.tiered.enabled = true;
    let mut client = build_app(NetMode::Client, client_settings, 1.0);
    let client_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: wan,
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "slow-tp-client".into(),
        label: "client-slow-tp".into(),
        ..LinkOptions::default()
    };
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<ComboGame>(
            Box::new(net.bind(addr(0)).expect("bind client")),
            host_addr,
            &client_opts,
        )
        .expect("connect");

    let mut peer_id: Option<PeerId> = None;
    let mut own_veh: Option<Entity> = None;
    let mut owned_proxy: Option<Entity> = None;
    let mut now_us = 0u64;

    // 80 ticks at 60 fps for handshake and initial spawn, then step the unpumped client at 10 fps
    // (6 fixed substeps per render frame) so the host's real transport + lag signals push the seat
    // into degradation tier >= 2 with active send coalescing.
    let mut degraded = false;
    let mut next_client_us = 80 * TICK_US;
    for step in 0..360u32 {
        step_app(&mut host, now_us, TICK_US);
        for ev in host.world_mut().resource_mut::<NetLink>().take_events() {
            if let LinkEvent::Joined { peer, .. } = ev {
                peer_id = Some(peer);
                own_veh = Some(spawn_mover(host.world_mut(), peer, Vec3::ZERO, true));
                // Owned from spawn, NOT predicted yet: adding `NetPredicted` later sets
                // `predicted_flipped` without changing `NetOwner` (`owners_dirty == false`).
                owned_proxy = Some(spawn_mover(
                    host.world_mut(),
                    peer,
                    Vec3::new(10.0, 0.0, 0.0),
                    false,
                ));
            }
        }
        if step < 80 {
            step_app(&mut client, now_us, TICK_US);
        } else if now_us >= next_client_us {
            step_app(&mut client, now_us, 6 * TICK_US);
            next_client_us += 6 * TICK_US;
        }
        now_us += TICK_US;

        if let Some(peer) = peer_id
            && let Some(health) = host.world().resource::<ServerReplication>().seat_health(peer)
            && health.degradation_tier >= 2
            && health.coalesced_states >= 2
        {
            degraded = true;
            break;
        }
    }
    // Wait until a non-coalesced send tick just occurred (`coalesced_states` unchanged across a
    // send tick), so the immediately following send tick is guaranteed to be coalesced under tier
    // >= 2. Issue ONE 500 m teleport and ONE `NetPredicted` promotion right on that coalesced
    // send tick!
    let peer = peer_id.expect("client joined");
    assert!(
        degraded,
        "unpumped 10 fps seat must enter tier >= 2 with active coalescing"
    );
    let veh = own_veh.expect("own vehicle");
    let proxy = owned_proxy.expect("owned proxy");
    let mut prev_coal = host
        .world()
        .resource::<ServerReplication>()
        .seat_health(peer)
        .expect("health")
        .coalesced_states;
    let mut aligned = false;
    for _ in 0..24u32 {
        step_app(&mut host, now_us, TICK_US);
        if now_us >= next_client_us {
            step_app(&mut client, now_us, 6 * TICK_US);
            next_client_us += 6 * TICK_US;
        }
        now_us += TICK_US;
        let tick_even = host
            .world()
            .resource::<regia_net::runtime::NetNode>()
            .tick
            .0
            .is_multiple_of(2);
        let now_coal = host
            .world()
            .resource::<ServerReplication>()
            .seat_health(peer)
            .expect("health")
            .coalesced_states;
        if tick_even && now_coal == prev_coal {
            aligned = true;
            break;
        }
        prev_coal = now_coal;
    }
    assert!(aligned, "aligned to a non-coalesced send tick before teleport");

    // Advance one non-send tick, then trigger the single 500 m teleport + `NetPredicted`
    // promotion right before the next (would-be-coalesced) send tick.
    step_app(&mut host, now_us, TICK_US);
    if now_us >= next_client_us {
        step_app(&mut client, now_us, 6 * TICK_US);
        next_client_us += 6 * TICK_US;
    }
    now_us += TICK_US;

    let corrections_before_tp = client.world().resource::<ClientPrediction>().stats.corrections;
    if let Some(mut tf) = host.world_mut().get_mut::<Transform>(veh) {
        tf.translation.x += 500.0;
    }
    assert!(net_teleport(host.world_mut(), veh));
    if let Ok(mut ent) = host.world_mut().get_entity_mut(proxy) {
        ent.insert(NetPredicted);
    }

    // Step host and settle client so the teleport and promotion arrive.
    for i in 0..120u32 {
        step_app(&mut host, now_us, TICK_US);
        if i < 12 {
            if now_us >= next_client_us {
                step_app(&mut client, now_us, 6 * TICK_US);
                next_client_us += 6 * TICK_US;
            }
        } else {
            step_app(&mut client, now_us, TICK_US);
        }
        now_us += TICK_US;
    }

    let cp = client.world().resource::<ClientPrediction>();
    assert!(
        cp.stats.teleports >= 1,
        "a teleport issued on a would-be-coalesced send tick of a degraded seat must arrive with its teleport flag (got teleports={}, snaps={}, snaps_over_25cm={}, own_max={})",
        cp.stats.teleports,
        cp.stats.snaps,
        cp.snaps_over_25cm(),
        cp.own_correction_max_m()
    );
    assert_eq!(
        cp.stats.corrections, corrections_before_tp,
        "clean teleport on a degraded seat must not register as a misprediction correction (before={}, after={}, teleports={})",
        corrections_before_tp, cp.stats.corrections, cp.stats.teleports
    );
    assert_eq!(
        cp.snaps_over_25cm(),
        0,
        "clean teleport on a degraded seat must not register as >25 cm misprediction snap (own_max={})",
        cp.own_correction_max_m()
    );
    assert!(
        cp.own_correction_max_m() <= 0.05,
        "clean teleport on a degraded seat must not inflate own_correction_max_m ({})",
        cp.own_correction_max_m()
    );
    let predicted_count = client
        .world_mut()
        .query::<&NetRole>()
        .iter(client.world())
        .filter(|r| **r == NetRole::Predicted)
        .count();
    assert_eq!(
        predicted_count, 2,
        "promoting an already-owned proxy to NetPredicted on a degraded seat must reach the client"
    );
}

/// Interaction 3: Catch-up `TAG_INPUT` coalescing in `runtime::client_send` (ADR-17190) must
/// widen the copy count by the actual tick span from the oldest unsent tick — not just the
/// substep count — so thin-uplink `input_send_interval = 2` with `input_redundancy = 1` never
/// drops captured input ticks during 15 fps (4-substep) catch-up frames.
#[test]
fn catchup_input_coalescing_preserves_all_ticks_under_thin_uplink() {
    let net = LoopbackNet::new();
    let host_addr = addr(19_403);

    let mut host_settings = NetSettings::default();
    host_settings.replication.send_every_ticks = 2;
    host_settings.prediction.margin_target_ticks = 6;
    host_settings.prediction.margin_max_ticks = 10;
    let mut host = build_app(NetMode::ListenServer, host_settings, 1.0);
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host-thin-catchup".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<ComboGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");

    let mut client_settings = NetSettings::default();
    client_settings.replication.send_every_ticks = 2;
    client_settings.prediction.input_redundancy = 1;
    // Give the server input buffer enough target margin (6 ticks) to cover a 4-tick 15 fps render
    // frame so the only way a tick can go missing is if catch-up TAG_INPUT coalescing drops it.
    client_settings.prediction.margin_target_ticks = 6;
    client_settings.prediction.margin_max_ticks = 10;
    let mut client = build_app(NetMode::Client, client_settings, 1.0);
    set_input_send_interval(client.world_mut(), 2);
    let client_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "thin-catchup-client".into(),
        label: "client-thin-catchup".into(),
        ..LinkOptions::default()
    };
    client
        .world_mut()
        .resource_mut::<NetLink>()
        .connect::<ComboGame>(
            Box::new(net.bind(addr(0)).expect("bind client")),
            host_addr,
            &client_opts,
        )
        .expect("connect");

    let mut peer_id: Option<PeerId> = None;
    let mut now_us = 0u64;

    // Warm up at 60 fps until prediction has started and the server buffer is primed.
    for _ in 0..90u32 {
        step_app(&mut host, now_us, TICK_US);
        for ev in host.world_mut().resource_mut::<NetLink>().take_events() {
            if let LinkEvent::Joined { peer, .. } = ev {
                peer_id = Some(peer);
                spawn_mover(host.world_mut(), peer, Vec3::ZERO, true);
            }
        }
        step_app(&mut client, now_us, TICK_US);
        now_us += TICK_US;
    }
    let peer = peer_id.expect("joined");
    let player = NetPlayerId { peer, local: 0 };
    assert!(client.world().resource::<ClientPrediction>().started);
    let missing_before = host
        .world()
        .resource::<ServerPrediction>()
        .players
        .get(&player)
        .map_or(0, |p| p.missing);

    // Run 30 slow client frames (each advancing 4 fixed substeps = 66.7 ms = 15 fps) while the
    // host keeps stepping at 60 Hz and the client pumps I/O every 16 ms.
    let mut next_client_us = now_us + 4 * TICK_US;
    for _ in 0..120u32 {
        step_app(&mut host, now_us, TICK_US);
        if now_us >= next_client_us {
            step_app(&mut client, now_us, 4 * TICK_US);
            next_client_us += 4 * TICK_US;
        } else {
            client
                .world_mut()
                .resource_mut::<NetLink>()
                .pump_io_at(now_us / 1000);
        }
        now_us += TICK_US;
    }

    let missing_after = host
        .world()
        .resource::<ServerPrediction>()
        .players
        .get(&player)
        .map_or(0, |p| p.missing);
    assert_eq!(
        missing_after, missing_before,
        "catch-up TAG_INPUT coalescing under thin-uplink input_send_interval=2 and input_redundancy=1 must not drop captured ticks (missing grew from {missing_before} to {missing_after})"
    );
}

/// Interaction 4: End-to-end verification combining all three features simultaneously over ~110 ms
/// WAN:
/// - Client 0: `prediction.tiered.enabled = true`, safe rules mismatch (`predict_on_rules_mismatch = true`),
///   15 fps render loop + decoupled 16 ms `NetLink::pump_io_at`.
/// - Client 1: `prediction.tiered.enabled = true`, rules mismatch with `predict_on_rules_mismatch = false`,
///   10 fps render loop WITHOUT I/O pump (degraded by host `SlowSeatPolicy`).
#[test]
fn tiered_prediction_rules_mismatch_and_decoupled_io_pump_work_together() {
    let net = LoopbackNet::new();
    let host_addr = addr(19_404);
    let wan = ConditionerConfig {
        enabled: true,
        seed: 42,
        delay_ms: 55,
        jitter_ms: 0,
        loss: 0.0,
        duplicate: 0.0,
        reorder: 0.0,
        ..ConditionerConfig::default()
    };

    let mut host_settings = NetSettings::default();
    host_settings.replication.send_every_ticks = 2;
    let mut host = build_app(NetMode::ListenServer, host_settings, 1.0);
    let host_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: wan.clone(),
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        label: "host-combo".into(),
        ..LinkOptions::default()
    };
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<ComboGame>(Box::new(net.bind(host_addr).expect("bind host")), &host_opts)
        .expect("host start");

    // Client 0: tiered + rules mismatch ON + decoupled I/O pump at 15 fps.
    let mut c0_settings = NetSettings::default();
    c0_settings.replication.send_every_ticks = 2;
    c0_settings.prediction.tiered.enabled = true;
    c0_settings.session.predict_on_rules_mismatch = true;
    let mut c0 = build_app(NetMode::Client, c0_settings, 1.03);
    report_rules_hashes(c0.world_mut(), 0x1111_2222_3333_4444, 0xaaaa_bbbb_cccc_dddd, true);
    let c0_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: wan.clone(),
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "combo-c0-pumped".into(),
        label: "client-c0".into(),
        ..LinkOptions::default()
    };
    c0.world_mut()
        .resource_mut::<NetLink>()
        .connect::<ComboGame>(Box::new(net.bind(addr(0)).expect("bind c0")), host_addr, &c0_opts)
        .expect("connect c0");

    // Client 1: tiered + rules mismatch OFF + unpumped 10 fps slow client.
    let mut c1_settings = NetSettings::default();
    c1_settings.replication.send_every_ticks = 2;
    c1_settings.prediction.tiered.enabled = true;
    c1_settings.session.predict_on_rules_mismatch = false;
    let mut c1 = build_app(NetMode::Client, c1_settings, 1.03);
    report_rules_hashes(c1.world_mut(), 0x1111_2222_3333_4444, 0xaaaa_bbbb_cccc_dddd, true);
    let c1_opts = LinkOptions {
        clock: LinkClock::Manual {
            start_ms: 0,
            step_us: 0,
        },
        conditioner: wan,
        tick_rate_hz: TICK_HZ as u32,
        crypto: CryptoMode::Auto,
        name: "combo-c1-slow".into(),
        label: "client-c1".into(),
        ..LinkOptions::default()
    };
    c1.world_mut()
        .resource_mut::<NetLink>()
        .connect::<ComboGame>(Box::new(net.bind(addr(0)).expect("bind c1")), host_addr, &c1_opts)
        .expect("connect c1");

    let mut c0_peer: Option<PeerId> = None;
    let mut c1_peer: Option<PeerId> = None;
    let mut c1_veh: Option<Entity> = None;
    let mut now_us = 0u64;

    // 100 ticks warmup at 60 fps for handshake & initial spawn, then 360 ticks (6 s) with c0 at
    // 15 fps + decoupled I/O pump and c1 at 10 fps unpumped.
    let mut next_c0_us = 100 * TICK_US;
    let mut next_c1_us = 100 * TICK_US;
    for step in 0..460u32 {
        step_app(&mut host, now_us, TICK_US);
        for ev in host.world_mut().resource_mut::<NetLink>().take_events() {
            if let LinkEvent::Joined { peer, name } = ev {
                let pos = if name == "combo-c0-pumped" {
                    c0_peer = Some(peer);
                    Vec3::new(0.0, 0.0, 0.0)
                } else {
                    c1_peer = Some(peer);
                    Vec3::new(0.0, 0.0, 50.0)
                };
                let e = spawn_mover(host.world_mut(), peer, pos, true);
                if name == "combo-c1-slow" {
                    c1_veh = Some(e);
                }
            }
        }
        if step < 100 {
            step_app(&mut c0, now_us, TICK_US);
            step_app(&mut c1, now_us, TICK_US);
        } else {
            if now_us >= next_c0_us {
                step_app(&mut c0, now_us, 4 * TICK_US);
                next_c0_us += 4 * TICK_US;
            } else {
                c0.world_mut().resource_mut::<NetLink>().pump_io_at(now_us / 1000);
            }
            if now_us >= next_c1_us {
                step_app(&mut c1, now_us, 6 * TICK_US);
                next_c1_us += 6 * TICK_US;
            }
        }
        now_us += TICK_US;
    }

    let c0_peer = c0_peer.expect("c0 joined");
    let c1_peer = c1_peer.expect("c1 joined");
    let c0_status = prediction_status(c0.world());
    assert_eq!(
        c0_status.state,
        PredictionRunState::ActiveRulesMismatch,
        "c0 must stay actively predicting with non-silent mismatch status: {c0_status:?}"
    );
    assert!(c0_status.predicted_ticks_total > 0);
    let c0_cp = c0.world().resource::<ClientPrediction>();
    assert_eq!(
        c0_cp.snaps_over_25cm(),
        0,
        "c0 pumped 15 fps + tiered + 3% rules mismatch must not snap >25 cm: max={}",
        c0_cp.own_correction_max_m()
    );
    assert!(c0_cp.spawn_placements() >= 1);
    assert!(c0.world().resource::<NetLink>().io_pump_stats().pumps > 0);

    let c1_status = prediction_status(c1.world());
    assert_eq!(
        c1_status.state,
        PredictionRunState::Disabled,
        "c1 with predict_on_rules_mismatch=false must report Disabled: {c1_status:?}"
    );
    assert_eq!(c1_status.predicted_ticks_total, 0);
    let c1_pos = host
        .world()
        .get::<Transform>(c1_veh.expect("c1 vehicle"))
        .expect("c1 transform")
        .translation;
    assert!(
        c1_pos.x > 1.0,
        "c1 still transmits inputs and moves authoritatively while prediction is disabled (pos={c1_pos:?})"
    );

    let rep = host.world().resource::<ServerReplication>();
    let c0_health = rep.seat_health(c0_peer).expect("c0 health");
    let c1_health = rep.seat_health(c1_peer).expect("c1 health");
    assert_eq!(
        c0_health.degradation_tier, 0,
        "pumped slow client c0 must remain healthy at tier 0 despite c1 degrading: c0={c0_health:?}, c1={c1_health:?}"
    );
    assert_eq!(c0_health.coalesced_states, 0);
    assert!(
        c1_health.degradation_tier >= 1 && c1_health.coalesced_states > 0,
        "unpumped 10 fps client c1 must trigger host slow-seat degradation and coalescing: c1={c1_health:?}"
    );
}
