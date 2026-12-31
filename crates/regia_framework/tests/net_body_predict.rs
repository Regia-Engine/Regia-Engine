// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for client-side prediction of pushed replicated props (PA-PHYS-R11,
//! spec 73 § 6.5, ADR-16963).
//!
//! Tests:
//! 1. `pushed_prop_moves_on_the_input_tick`
//! 2. `prediction_converges_after_push`
//! 3. `no_snap_when_entering_or_leaving`
//! 4. `stack_push_joins_neighbors`
//! 5. `cap_falls_back_to_proxies`
//! 6. `prediction_off_is_bit_identical`
//! 7. `replay_of_the_set_is_exact`
//! 8. `lossy_server_impact_survives_replay`

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec2, Vec3};
use regia_framework::character::{CharacterPlugin, CharacterState, use_physics_character_controller};
use regia_framework::net_body::{
    BODY_PROFILE, NetBodyPlugin, NetBodyPredictionSettings, NetBodyShape, ReplicatedBody, net_body_report,
    predicted_body_snapshot, replay_body_prediction_from, set_body_prediction,
};
use regia_framework::net_character::{CharacterNetInput, NetCharacter, NetCharacterPlugin};
use regia_net::conditioner::{ConditionerConfig, NetConditioner};
use regia_net::interp::NetInterpolationPlugin;
use regia_net::message::Channel;
use regia_net::predict::{ClientPrediction, InputCommand, set_transport_rtt};
use regia_net::relevance::{NetViewpoint, install_net_interest};
use regia_net::replication::{ConnWire, NetPredicted, ServerReplication};
use regia_net::runtime::{Datagram, NetEntities, NetNode, server_add_peer};
use regia_net::{
    BodyPredictionPolicy, LocalPeer, NetId, NetMode, NetOwner, NetPlayerId, NetPlugin, PeerId, Replicated,
    TransformReplication,
};
use regia_physics::{Collider, ColliderShape, ExternalImpulse, PhysicsPlugin, PhysicsWorld, RigidBody};
use regia_scene::Transform;

const HZ: f64 = 60.0;
const MS_PER_TICK: f64 = 1000.0 / HZ;
const SEND_EVERY: u64 = 2;
const HALF: f32 = 0.25;
const STAND_OFF: f32 = 1.2;

#[derive(Resource, Clone, Copy)]
struct Script(fn(u32) -> CharacterNetInput);

fn feed_script(
    script: Res<Script>,
    cp: Res<ClientPrediction>,
    mut q: Query<&mut InputCommand<CharacterNetInput>>,
) {
    let next = cp.client_tick().0 + 1;
    for mut c in &mut q {
        c.value = (script.0)(next);
    }
}

struct InFlight {
    at: u64,
    order: u64,
    to_server: bool,
    datagram: Datagram,
}

struct PushRig {
    server: App,
    client: App,
    peer: PeerId,
    line: Vec<InFlight>,
    step: u64,
    order: u64,
    delay_ticks: u64,
    down: NetConditioner,
    up: NetConditioner,
}

fn addr(channel: Channel) -> SocketAddr {
    let c = match channel {
        Channel::Unreliable => 1,
        Channel::UnreliableSequenced => 2,
        Channel::ReliableOrdered => 3,
        Channel::ReliableUnordered => 4,
    };
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, c), 1))
}

fn from_addr(a: SocketAddr) -> Channel {
    let SocketAddr::V4(v4) = a else {
        return Channel::Unreliable;
    };
    match v4.ip().octets()[3] {
        2 => Channel::UnreliableSequenced,
        3 => Channel::ReliableOrdered,
        4 => Channel::ReliableUnordered,
        _ => Channel::Unreliable,
    }
}

fn spawn_ground(app: &mut App) {
    app.world_mut().spawn((
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box {
                half_extents: Vec3::new(200.0, 0.5, 200.0),
            },
            ..Collider::default()
        },
    ));
}

fn build_app(mode: NetMode, peer: PeerId) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, HZ);
    app.insert_resource(LocalPeer(Some(peer)))
        .add_plugins(PhysicsPlugin)
        .add_plugins(NetPlugin { mode })
        .add_plugins(CharacterPlugin)
        .add_plugins(NetCharacterPlugin);
    use_physics_character_controller(&mut app);
    if mode == NetMode::Client {
        app.add_plugins(NetInterpolationPlugin {
            tick_hz: HZ,
            send_interval_ticks: SEND_EVERY as f64,
        });
    }
    app.add_plugins(NetBodyPlugin);
    if mode.is_server() {
        install_net_interest(app.world_mut());
    }
    spawn_ground(&mut app);
    app
}

impl PushRig {
    fn new(
        delay_ticks: u64,
        rtt_ms: f64,
        jitter_ms: f64,
        conditioner: ConditionerConfig,
        script: fn(u32) -> CharacterNetInput,
    ) -> Self {
        let mut server = build_app(NetMode::DedicatedServer, PeerId::SERVER);
        let peer = PeerId(1);
        let mut client = build_app(NetMode::Client, peer);
        server_add_peer(server.world_mut(), peer);
        server
            .world_mut()
            .resource_mut::<ServerReplication>()
            .set_wire(peer, ConnWire::Acked);
        server.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, 1.7, 8.0)),
            NetViewpoint {
                player: NetPlayerId { peer, local: 0 },
            },
        ));
        set_transport_rtt(client.world_mut(), rtt_ms, jitter_ms);
        client.world_mut().insert_resource(Script(script));
        client.add_systems(FixedUpdate, feed_script.before(regia_net::NetSet::Predict));

        let down = NetConditioner::new(ConditionerConfig {
            seed: conditioner.seed.wrapping_add(11),
            ..conditioner.clone()
        });
        let up = NetConditioner::new(ConditionerConfig {
            seed: conditioner.seed.wrapping_add(12),
            ..conditioner
        });
        Self {
            server,
            client,
            peer,
            line: Vec::new(),
            step: 0,
            order: 0,
            delay_ticks,
            down,
            up,
        }
    }

    fn now_ms(&self) -> u64 {
        (self.step as f64 * MS_PER_TICK).round() as u64
    }

    fn push(&mut self, at: u64, to_server: bool, datagram: Datagram) {
        self.order += 1;
        self.line.push(InFlight {
            at,
            order: self.order,
            to_server,
            datagram,
        });
    }

    fn send(&mut self, to_server: bool, d: Datagram) {
        if d.channel.is_reliable() {
            let at = self.step + 1 + self.delay_ticks;
            self.push(at, to_server, d);
            return;
        }
        let now = self.now_ms();
        let dest = addr(d.channel);
        let peer = d.peer;
        let cond = if to_server { &mut self.up } else { &mut self.down };
        let out = cond.process(d.bytes, dest, now);
        for (bytes, a) in out {
            let channel = from_addr(a);
            let at = self.step + 1;
            self.push(at, to_server, Datagram { peer, channel, bytes });
        }
    }

    fn release(&mut self) {
        let now = self.now_ms();
        for to_server in [false, true] {
            let cond = if to_server { &mut self.up } else { &mut self.down };
            let out = cond.release_due(now);
            let peer = if to_server { self.peer } else { PeerId::SERVER };
            for (bytes, a) in out {
                let channel = from_addr(a);
                let at = self.step;
                self.push(at, to_server, Datagram { peer, channel, bytes });
            }
        }
    }

    fn step(&mut self) {
        self.step += 1;
        self.release();
        let now = self.step;
        let mut due = Vec::new();
        let mut wait = Vec::new();
        for f in self.line.drain(..) {
            if f.at <= now {
                due.push(f);
            } else {
                wait.push(f);
            }
        }
        self.line = wait;
        due.sort_by_key(|f| (f.at, f.order));
        for f in due {
            let app = if f.to_server {
                &mut self.server
            } else {
                &mut self.client
            };
            app.world_mut().resource_mut::<NetNode>().inbox.push(f.datagram);
        }
        self.server.update();
        let out = std::mem::take(&mut self.server.world_mut().resource_mut::<NetNode>().outbox);
        for d in out {
            if d.peer == self.peer {
                self.send(false, d);
            }
        }
        self.client.update();
        let out = std::mem::take(&mut self.client.world_mut().resource_mut::<NetNode>().outbox);
        for mut d in out {
            d.peer = self.peer;
            self.send(true, d);
        }
    }

    fn run(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }

    fn spawn_hero(&mut self, at: Vec3) -> Entity {
        self.server
            .world_mut()
            .spawn((
                Replicated {
                    transform: TransformReplication::Movement,
                    ..Replicated::default()
                },
                Transform::from_translation(at),
                NetCharacter::default(),
                CharacterState {
                    grounded: true,
                    ..CharacterState::default()
                },
                NetPredicted,
                NetOwner(self.peer),
            ))
            .id()
    }

    fn spawn_crate(&mut self, at: Vec3, half: f32, predict: bool) -> Entity {
        self.server
            .world_mut()
            .spawn((
                Replicated {
                    transform: TransformReplication::Movement,
                    profile: Some(BODY_PROFILE.into()),
                    ..Replicated::default()
                },
                Transform::from_translation(at),
                ReplicatedBody::with_shape(NetBodyShape::Cuboid {
                    half_extents: Vec3::splat(half),
                })
                .with_prediction(predict),
            ))
            .id()
    }

    fn client_copy(&self, server_entity: Entity) -> Option<Entity> {
        let id = self.server.world().get::<NetId>(server_entity).copied()?;
        self.client.world().resource::<NetEntities>().entity(id)
    }

    fn server_pose(&self, entity: Entity) -> (Vec3, Quat) {
        let t = self
            .server
            .world()
            .get::<Transform>(entity)
            .expect("server transform");
        (t.translation, t.rotation)
    }

    fn client_pose(&self, server_entity: Entity) -> (Vec3, Quat) {
        let copy = self.client_copy(server_entity).expect("client copy");
        let t = self
            .client
            .world()
            .get::<Transform>(copy)
            .expect("client transform");
        (t.translation, t.rotation)
    }

    fn client_hero(&mut self) -> Entity {
        let w = self.client.world_mut();
        let mut q = w.query_filtered::<(Entity, &regia_net::NetRole), With<NetCharacter>>();
        q.iter(w)
            .find(|(_, r)| **r == regia_net::NetRole::Predicted)
            .map(|(e, _)| e)
            .expect("predicted hero copy")
    }
}

fn rtt_100ms_conditioner() -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed: 7,
        delay_ms: 50,
        ..ConditionerConfig::default()
    }
}

fn rtt_100ms_loss_jitter_conditioner() -> ConditionerConfig {
    ConditionerConfig {
        enabled: true,
        seed: 42,
        delay_ms: 50,
        jitter_ms: 20,
        loss: 0.02,
        ..ConditionerConfig::default()
    }
}

/// 1. At 100 ms round trip the crate moves on the client in the tick of contact (on base without
///    prediction it takes at least 6 ticks at 60 Hz).
#[test]
fn pushed_prop_moves_on_the_input_tick() {
    fn walk_right(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if t >= 150 { Vec2::new(0.5, 0.0) } else { Vec2::ZERO },
            ..CharacterNetInput::default()
        }
    }

    let run_case = |predict: bool| -> (u64, u64, usize) {
        let mut rig = PushRig::new(3, 100.0, 0.0, rtt_100ms_conditioner(), walk_right);
        let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
        let crate_e = rig.spawn_crate(Vec3::new(1.15, HALF + 0.01, 0.0), HALF, predict);
        rig.run(120);
        let hero_copy = rig.client_hero();
        let start_x = rig.client_pose(crate_e).0.x;
        let mut contact_step: Option<u64> = None;
        let mut move_step: Option<u64> = None;
        let mut predicted_at_contact = 0usize;
        for _ in 0..180 {
            // The sweep meets the start pose. A successful impulse moves the prop
            // away from the capsule before the end of this same tick.
            let swept_x = rig.client_pose(crate_e).0.x;
            rig.step();
            let hero_x = rig
                .client
                .world()
                .get::<Transform>(hero_copy)
                .expect("hero tf")
                .translation
                .x;
            let crate_x = rig.client_pose(crate_e).0.x;
            // Allow the 20 mm controller skin and 5 mm of contact tolerance.
            if contact_step.is_none() && (swept_x - hero_x) <= 0.30 + HALF + 0.025 {
                contact_step = Some(rig.step);
                predicted_at_contact = net_body_report(rig.client.world_mut(), 0).predicted;
            }
            if (crate_x - start_x).abs() > 1e-4 {
                assert!(contact_step.is_some(), "crate moved before the sweep reached it");
                move_step = Some(rig.step);
                break;
            }
        }
        (
            contact_step.expect("character reached crate"),
            move_step.expect("crate moved on client"),
            predicted_at_contact,
        )
    };

    let (base_contact, base_move, base_pred) = run_case(false);
    let base_lag = base_move - base_contact;
    assert_eq!(base_pred, 0, "opt-out crate is never predicted");
    assert!(
        base_lag >= 6,
        "without prediction at 100 ms RTT the crate takes >= 6 ticks (got {base_lag})"
    );

    let (pred_contact, pred_move, pred_count) = run_case(true);
    let pred_lag = pred_move - pred_contact;
    println!("contact lag at 100 ms RTT: proxy={base_lag}, predicted={pred_lag} ticks, set={pred_count}");
    assert!(
        pred_count >= 1,
        "pushed opt-in crate enters prediction set on contact (predicted={pred_count})"
    );
    assert_eq!(
        pred_lag, 0,
        "at 100 ms RTT the predicted crate must move on the client in the tick of contact (lag={pred_lag}, base_lag={base_lag})"
    );
}

/// 2. 2 s after release, client and server differ by less than 5 mm and 0.5 degrees at 100 ms RTT,
///    20 ms jitter and 2 % loss, with no oscillation.
#[test]
fn prediction_converges_after_push() {
    fn push_then_release(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if (150..270).contains(&t) {
                Vec2::new(0.45, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(
        3,
        100.0,
        20.0,
        rtt_100ms_loss_jitter_conditioner(),
        push_then_release,
    );
    let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
    let crate_e = rig.spawn_crate(Vec3::new(1.1, HALF + 0.01, 0.0), HALF, true);
    rig.run(120);
    let start_x = rig.server_pose(crate_e).0.x;

    let mut ever_predicted = false;
    let mut commands = rig.server.world_mut().query::<&InputCommand<CharacterNetInput>>();
    let mut last_push = None;
    for _ in 0..180 {
        rig.step();
        if commands
            .iter(rig.server.world())
            .any(|c| c.value.move_dir.x > 0.0)
        {
            last_push = Some(rig.step);
        }
        if net_body_report(rig.client.world_mut(), 0).predicted > 0 {
            ever_predicted = true;
        }
    }
    assert!(ever_predicted, "crate entered prediction set during push");

    // The server consumes the release on the step after the last push. The client's
    // input clock leads it, and a missing command can repeat the previous push.
    let release = last_push.expect("server consumed a push") + 1;
    let mut two_seconds = None;
    let mut tail_max_pos_err = 0.0f32;
    let mut tail_max_rot_err = 0.0f32;
    for elapsed in 1..=120 {
        rig.step();
        let (sp, sr) = rig.server_pose(crate_e);
        let (cp, cr) = rig.client_pose(crate_e);
        let distance = sp.distance(cp);
        let angle = sr.angle_between(cr);
        if rig.step == release + 120 {
            two_seconds = Some((distance, angle));
        }
        if elapsed > 90 {
            tail_max_pos_err = tail_max_pos_err.max(distance);
            tail_max_rot_err = tail_max_rot_err.max(angle);
        }
    }
    let (distance, angle) = two_seconds.expect("sampled two seconds after server release");
    let moved = (rig.server_pose(crate_e).0.x - start_x).abs();
    assert!(moved > 0.25, "crate was actually pushed (moved {moved} m)");
    let (sp, sr) = rig.server_pose(crate_e);
    let (cp, cr) = rig.client_pose(crate_e);
    let pos_err = sp.distance(cp);
    let rot_err = sr.angle_between(cr);
    let max_rot_rad = 0.5_f32.to_radians();
    println!(
        "lossy push: moved={moved:.5} m, release={release}, 2 s={:.3} mm/{:.4} deg, final={:.3} mm/{:.4} deg, tail max={:.3} mm/{:.4} deg, drops up/down={}/{}",
        distance * 1000.0,
        angle.to_degrees(),
        pos_err * 1000.0,
        rot_err.to_degrees(),
        tail_max_pos_err * 1000.0,
        tail_max_rot_err.to_degrees(),
        rig.up.stats().dropped,
        rig.down.stats().dropped,
    );
    assert!(rig.up.stats().dropped > 0 && rig.down.stats().dropped > 0);
    assert!(
        distance < 0.005 && angle < max_rot_rad,
        "2 s after release: {distance:.5} m, {:.4} deg",
        angle.to_degrees()
    );
    assert!(
        pos_err < 0.005,
        "final position error {pos_err:.5} m >= 0.005 m (tail max {tail_max_pos_err:.5} m)"
    );
    assert!(
        rot_err < max_rot_rad,
        "final rotation error {:.4} deg >= 0.5 deg (tail max {:.4} deg)",
        rot_err.to_degrees(),
        tail_max_rot_err.to_degrees()
    );
    assert!(
        tail_max_pos_err < 0.005 && tail_max_rot_err < max_rot_rad,
        "converged without oscillation in the final 0.5 s: pos={tail_max_pos_err:.5} m, rot={:.4} deg",
        tail_max_rot_err.to_degrees()
    );
}

/// 3. The drawn prop never jumps more than 2 cm in a frame across entry, a 3 s push, reconciles,
///    and leaving back to a proxy.
#[test]
fn no_snap_when_entering_or_leaving() {
    fn three_second_push(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if (150..330).contains(&t) {
                Vec2::new(0.14, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(3, 100.0, 0.0, rtt_100ms_conditioner(), three_second_push);
    let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
    let crate_e = rig.spawn_crate(Vec3::new(1.0, HALF + 0.01, 0.0), HALF, true);
    rig.run(120);
    let start_x = rig.client_pose(crate_e).0.x;
    let mut prev = rig.client_pose(crate_e).0;
    let mut max_frame_jump = 0.0f32;
    let mut worst_step = 0u64;
    let mut entered = false;
    let mut left_after_entry = false;

    for _ in 0..360 {
        rig.step();
        let now = rig.client_pose(crate_e).0;
        let jump = now.distance(prev);
        if jump > max_frame_jump {
            max_frame_jump = jump;
            worst_step = rig.step;
        }
        prev = now;
        let report = net_body_report(rig.client.world_mut(), 0);
        if report.predicted > 0 {
            entered = true;
        } else if entered {
            left_after_entry = true;
        }
    }

    let total_moved = (rig.client_pose(crate_e).0.x - start_x).abs();
    println!(
        "entry through exit: moved={total_moved:.5} m, peak={:.3} mm at step {worst_step}, {:?}",
        max_frame_jump * 1000.0,
        net_body_report(rig.client.world_mut(), 0).prediction_stats
    );
    assert!(entered, "prop must enter the prediction set during the 3 s push");
    assert!(
        left_after_entry,
        "prop must leave the prediction set back to a proxy after quiet ticks"
    );
    assert!(
        total_moved > 0.3,
        "prop moved during the 3 s push ({total_moved} m)"
    );
    assert!(
        max_frame_jump <= 0.02,
        "drawn prop jumped {max_frame_jump:.4} m (> 0.02 m) at step {worst_step}"
    );
}

/// 4. A push on the lowest of 3 stacked crates puts all 3 in the prediction set and later releases
///    all 3 back to proxies.
#[test]
fn stack_push_joins_neighbors() {
    fn push_bottom(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if (200..260).contains(&t) {
                Vec2::new(0.35, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(3, 100.0, 0.0, rtt_100ms_conditioner(), push_bottom);
    let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
    let c0 = rig.spawn_crate(Vec3::new(1.1, HALF + 0.005, 0.0), HALF, true);
    let c1 = rig.spawn_crate(Vec3::new(1.1, 3.0 * HALF + 0.015, 0.0), HALF, true);
    let c2 = rig.spawn_crate(Vec3::new(1.1, 5.0 * HALF + 0.025, 0.0), HALF, true);
    let stack = [c0, c1, c2];
    rig.run(170);

    let mut all_three_predicted = false;
    for _ in 0..100 {
        rig.step();
        let report = net_body_report(rig.client.world_mut(), 16);
        let predicted_in_stack = stack
            .iter()
            .filter_map(|se| rig.client_copy(*se))
            .filter(|ce| {
                report
                    .rows
                    .iter()
                    .any(|r| r.entity == *ce && r.role == "predicted" && r.ticks_in_set >= 1)
            })
            .count();
        if predicted_in_stack == 3 {
            all_three_predicted = true;
        }
    }
    assert!(
        all_three_predicted,
        "pushing the lowest of 3 stacked crates must put all 3 in the prediction set"
    );

    // Wait for quiet ticks after release; all 3 must leave back to proxies.
    rig.run(200);
    let report = net_body_report(rig.client.world_mut(), 16);
    println!(
        "stack: peak={}, remaining={}",
        report.prediction_stats.max_set_size, report.predicted
    );
    assert_eq!(
        report.predicted, 0,
        "all 3 crates must be released back to proxies after quiet ticks: {report:?}"
    );
    for se in stack {
        let ce = rig.client_copy(se).expect("copy");
        let row = report.rows.iter().find(|r| r.entity == ce).expect("row");
        assert_eq!(row.role, "proxy");
        assert_eq!(row.ticks_in_set, 0);
    }
}

/// 5. With 40 touched props and a cap of 16, exactly 16 are predicted (the closest 16) and
///    telemetry reports 24 refused with `cap_exceeded`.
#[test]
fn cap_falls_back_to_proxies() {
    fn push_cluster(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if t >= 150 { Vec2::new(0.4, 0.0) } else { Vec2::ZERO },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(2, 66.0, 0.0, ConditionerConfig::default(), push_cluster);
    set_body_prediction(
        rig.client.world_mut(),
        BodyPredictionPolicy {
            cap: 16,
            depth: 8,
            quiet_ticks: 20,
        },
    )
    .expect("valid policy");
    let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));

    // Spawn a tightly touching 8x5 grid (40 opt-in small crates) starting right in front of the
    // hero so pushing the front crate reaches all 40 within depth 8.
    let small_half = 0.15;
    let spacing = small_half * 2.0 + 0.01;
    let mut props = Vec::with_capacity(40);
    for ix in 0..8 {
        for iz in 0..5 {
            let x = 0.85 + ix as f32 * spacing;
            let z = (iz as f32 - 2.0) * spacing;
            props.push(rig.spawn_crate(Vec3::new(x, small_half + 0.005, z), small_half, true));
        }
    }
    rig.run(120);

    let mut saw_capped = false;
    let mut last_report = None;
    for _ in 0..80 {
        rig.step();
        let report = net_body_report(rig.client.world_mut(), 64);
        if report.predicted == 16 && report.refused == 24 {
            // Verify every refused prop carries `cap_exceeded` and is farther than every predicted prop.
            let refused_rows: Vec<_> = report
                .rows
                .iter()
                .filter(|r| r.refused_reason == Some("cap_exceeded"))
                .collect();
            let predicted_rows: Vec<_> = report.rows.iter().filter(|r| r.role == "predicted").collect();
            assert_eq!(predicted_rows.len(), 16);
            assert_eq!(refused_rows.len(), 24);
            let hero = rig.client_hero();
            let origin = rig
                .client
                .world()
                .get::<Transform>(hero)
                .expect("hero pose")
                .translation;
            let farthest = predicted_rows
                .iter()
                .map(|r| r.position.distance(origin))
                .fold(0.0, f32::max);
            let nearest = refused_rows
                .iter()
                .map(|r| r.position.distance(origin))
                .fold(f32::INFINITY, f32::min);
            println!("cap: 16 predicted through {farthest:.4} m, 24 refused from {nearest:.4} m");
            assert!(
                farthest <= nearest,
                "a closer crate lost its slot to a farther one"
            );
            saw_capped = true;
            last_report = Some(report);
            break;
        }
        last_report = Some(report);
    }
    assert!(
        saw_capped,
        "expected exactly 16 predicted and 24 refused with cap=16 over 40 touched props; last={last_report:?}"
    );
}

/// 6. With `ReplicatedBody::predict == false` (the default), the simulation digests of existing
///    net_body scenarios are bit-for-bit identical whether prediction systems are installed or off.
#[test]
fn prediction_off_is_bit_identical() {
    fn stand_and_push(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if (120..240).contains(&t) {
                Vec2::new(0.5, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let run_digest = |disable_policy: bool| -> (u64, u64, u64) {
        let mut rig = PushRig::new(3, 100.0, 0.0, ConditionerConfig::default(), stand_and_push);
        if disable_policy {
            rig.client
                .world_mut()
                .resource_mut::<NetBodyPredictionSettings>()
                .policy = BodyPredictionPolicy::disabled();
        }
        let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
        let mut crates = Vec::new();
        for i in 0..4 {
            crates.push(rig.spawn_crate(Vec3::new(1.3 + i as f32 * 0.6, HALF + 0.01, 0.0), HALF, false));
        }
        rig.run(300);
        let report = net_body_report(rig.client.world_mut(), 16);
        assert_eq!(report.predicted, 0);
        assert_eq!(report.prediction_stats.entries, 0);
        assert_eq!(report.prediction_stats.rollbacks, 0);
        let server_digest = rig.server.world().resource::<PhysicsWorld>().state_digest();
        let client_digest = rig.client.world().resource::<PhysicsWorld>().state_digest();
        let mut pose_mix = 0xcbf2_9ce4_8422_2325u64;
        for se in crates {
            let (cp, cr) = rig.client_pose(se);
            for bits in [
                cp.x.to_bits(),
                cp.y.to_bits(),
                cp.z.to_bits(),
                cr.x.to_bits(),
                cr.y.to_bits(),
                cr.z.to_bits(),
                cr.w.to_bits(),
            ] {
                pose_mix ^= u64::from(bits);
                pose_mix = pose_mix.wrapping_mul(0x0100_0000_01b3);
            }
        }
        (server_digest, client_digest, pose_mix)
    };

    let with_default_settings = run_digest(false);
    let with_disabled_policy = run_digest(true);
    println!("prediction_off digests: {with_default_settings:x?}");
    assert_eq!(
        with_default_settings, with_disabled_policy,
        "prediction off must be bit-identical"
    );
}

/// 7. Rolling back 10 ticks and replaying the exact same inputs over the active prediction set
///    reproduces the exact same physics world hash and float bits for every body in the set.
#[test]
fn replay_of_the_set_is_exact() {
    fn steady_push(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if t >= 140 {
                Vec2::new(0.45, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(3, 100.0, 0.0, rtt_100ms_conditioner(), steady_push);
    let _hero = rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
    let _c0 = rig.spawn_crate(Vec3::new(1.05, HALF + 0.01, 0.0), HALF, true);
    let _c1 = rig.spawn_crate(Vec3::new(1.60, HALF + 0.01, 0.0), HALF, true);
    rig.run(120);

    // Step until props have been actively predicted for at least 15 ticks so a 10-tick rollback
    // window is fully populated with active push ticks.
    let mut active_ticks = 0u32;
    for _ in 0..120 {
        rig.step();
        if net_body_report(rig.client.world_mut(), 0).predicted > 0 {
            active_ticks += 1;
            if active_ticks >= 15 {
                break;
            }
        }
    }
    assert!(
        active_ticks >= 15,
        "expected >= 15 active predicted ticks before rollback check (got {active_ticks})"
    );

    let before = predicted_body_snapshot(rig.client.world()).expect("active prediction snapshot");
    assert!(!before.bodies.is_empty(), "snapshot covers predicted bodies");
    let after = replay_body_prediction_from(rig.client.world_mut(), 10)
        .expect("10-tick rollback and replay succeeds");
    println!(
        "10-tick replay at {}: {} bodies, {:016x} -> {:016x}",
        before.tick,
        before.bodies.len(),
        before.state_hash,
        after.state_hash
    );
    assert_eq!(
        after.tick, before.tick,
        "replay must return to the same present tick"
    );
    assert_eq!(
        after.state_hash, before.state_hash,
        "replaying 10 ticks with identical inputs must produce the exact same StateHash"
    );
    assert_eq!(
        after.bodies, before.bodies,
        "every predicted body's pose and velocity bits must match bit-for-bit after 10-tick replay"
    );
}

/// A lateral impact unknown to the pushing client must be visible in the corrected simulation
/// and in a replay starting before the impact, even while presentation is still blending.
#[test]
fn lossy_server_impact_survives_replay() {
    fn push(t: u32) -> CharacterNetInput {
        CharacterNetInput {
            move_dir: if (150..255).contains(&t) {
                Vec2::new(0.14, 0.0)
            } else {
                Vec2::ZERO
            },
            ..CharacterNetInput::default()
        }
    }

    let mut rig = PushRig::new(3, 100.0, 20.0, rtt_100ms_loss_jitter_conditioner(), push);
    rig.spawn_hero(Vec3::new(0.0, STAND_OFF + 0.02, 0.0));
    let body = rig.spawn_crate(Vec3::new(1.0, HALF + 0.01, 0.0), HALF, true);
    rig.run(120);
    let mut prev = rig.client_pose(body).0;
    let mut peak_step = 0.0_f32;
    let mut impact = None;
    let mut replay = None;
    let mut max_error = 0.0_f32;
    for _ in 0..270 {
        rig.step();
        let shown = rig.client_pose(body).0;
        peak_step = peak_step.max(shown.distance(prev));
        prev = shown;
        let report = net_body_report(rig.client.world_mut(), 1);
        if impact.is_none() && report.rows[0].ticks_in_set >= 24 {
            // The crate has mass 0.125 kg. Only the server knows about this 0.8 m/s kick.
            rig.server.world_mut().entity_mut(body).insert(ExternalImpulse {
                impulse: Vec3::Z * 0.1,
                torque_impulse: Vec3::ZERO,
            });
            impact = Some((rig.step, shown.z, report.prediction_stats));
        }
        let Some((at, start_z, stats)) = impact else {
            continue;
        };
        max_error = max_error.max((rig.server_pose(body).0.z - shown.z).abs());
        if replay.is_none() && report.predicted == 1 && report.prediction_stats.rollbacks > stats.rollbacks {
            let before = predicted_body_snapshot(rig.client.world()).expect("active body");
            let simulated_z = f32::from_bits(before.bodies[0].position[2]);
            if simulated_z - start_z > 0.02 {
                assert!(report.prediction_stats.replayed_ticks > stats.replayed_ticks);
                let after =
                    replay_body_prediction_from(rig.client.world_mut(), 20).expect("continuous history");
                println!(
                    "impact step={at}, corrected after {} steps by {:.3} mm along Z, 20-tick replay {:016x} -> {:016x}",
                    rig.step - at,
                    (simulated_z - start_z) * 1000.0,
                    before.state_hash,
                    after.state_hash
                );
                replay = Some((before, after));
            }
        }
    }
    let (server_pos, server_rot) = rig.server_pose(body);
    let (client_pos, client_rot) = rig.client_pose(body);
    let error = server_pos.distance(client_pos);
    let angle = server_rot.angle_between(client_rot).to_degrees();
    let stats = net_body_report(rig.client.world_mut(), 1);
    let drops = rig.up.stats().dropped + rig.down.stats().dropped;
    println!(
        "impact: drops={drops}, peak lateral error={:.3} mm, peak step={:.3} mm, final={:.3} mm/{angle:.4} deg, {:?}",
        max_error * 1000.0,
        peak_step * 1000.0,
        error * 1000.0,
        stats.prediction_stats
    );
    let (before, after) = replay.expect("server-only impact corrected while predicting");
    assert_eq!(before, after, "rollback lost the authoritative correction");
    assert!(
        drops > 0 && max_error > 0.01,
        "requires real loss and disagreement"
    );
    assert!(peak_step <= 0.020, "visible jump of {peak_step} m");
    assert!(error < 0.005 && angle < 0.5, "prop did not converge");
    assert_eq!(stats.proxies, 1, "prop returned to interpolation");
}
