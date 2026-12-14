// SPDX-License-Identifier: MPL-2.0
//! Crowd promotion over the network (ADR-10992, `book/agents/crowd-promotion.md`): a server app
//! and a client app, both with `NetPlugin`, `CrowdAnimationPlugin` and `CrowdPromotionPlugin`,
//! stepped together over an in-memory transport whose unreliable frames pass through the
//! session's `NetConditioner` (100 ms one way); reliable frames get the same delay.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
use regia_animation::{
    CrowdAgentDesc, CrowdAgentId, CrowdAnimation, CrowdAnimationPlugin, CrowdAnimator, CrowdArchetype,
    CrowdLod, CrowdMember, CrowdSettings, JointGlobals, SkinPalette,
};
use regia_app::prelude::*;
use regia_core::math::{Vec3, det_yaw_quat};
use regia_framework::character::{
    CharacterCollisionQuery, CharacterMovement, CharacterPlugin, CharacterState, CharacterSteppedExternally,
    CollisionQuery, FlatPlaneQuery, MoveResult,
};
use regia_framework::crowd_promotion::{
    CrowdAgentLink, CrowdBodyOf, CrowdCharacterBody, CrowdHandoff, CrowdPromoted, CrowdPromotion,
    CrowdPromotionHooks, CrowdPromotionPlayer, CrowdPromotionPlugin, CrowdPromotionState, demote_entity,
};
use regia_net::conditioner::{ConditionerConfig, NetConditioner};
use regia_net::interp::NetInterpolationPlugin;
use regia_net::message::Channel;
use regia_net::relevance::{NetViewpoint, install_net_interest};
use regia_net::replication::{ConnWire, ServerReplication};
use regia_net::runtime::{Datagram, NetEntities, NetNode, server_add_peer};
use regia_net::{
    LocalPeer, NetId, NetMode, NetPlayerId, NetPlugin, PeerId, Replicated, TransformReplication,
};
use regia_scene::Transform;
use regia_scene::components::Visibility;

const HZ: f64 = 60.0;
const DT: f32 = 1.0 / 60.0;
const MS_PER_TICK: f64 = 1000.0 / HZ;
const SEND_EVERY: u64 = 2;
/// The walkers' speed, m/s.
const SPEED: f32 = 1.3;

// ---- the transport (as `net_body`) --------------------------------------------------------------

struct InFlight {
    at: u64,
    order: u64,
    to_server: bool,
    datagram: Datagram,
}

struct Rig {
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

fn channel_of(a: SocketAddr) -> Channel {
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

fn archetype() -> CrowdArchetype {
    let sk = demo_humanoid(&DemoRig::default()).expect("rig");
    let clips = demo_locomotion(&sk, &DemoGait::standard());
    CrowdArchetype::new("plain", Arc::new(sk), clips).expect("archetype")
}

/// LOD tiers by distance from the crowd's viewer: tier 3 updates every 8th step.
fn lods() -> Vec<CrowdLod> {
    vec![
        CrowdLod {
            distance: 5.0,
            interval: 1,
            phase_buckets: 0,
        },
        CrowdLod {
            distance: 10.0,
            interval: 2,
            phase_buckets: 64,
        },
        CrowdLod {
            distance: 20.0,
            interval: 4,
            phase_buckets: 32,
        },
        CrowdLod {
            distance: f32::INFINITY,
            interval: 8,
            phase_buckets: 16,
        },
    ]
}

/// The same crowd on both sides: agents at `starts`, walking +X.
fn crowd(starts: &[Vec3]) -> CrowdAnimator {
    let mut c = CrowdAnimator::new(CrowdSettings {
        fixed_step: DT,
        lods: lods(),
        chunk: 0,
        ..CrowdSettings::default()
    });
    c.add_archetype(archetype());
    for &position in starts {
        c.add_agent(CrowdAgentDesc {
            position,
            velocity: Vec3::new(SPEED, 0.0, 0.0),
            ..CrowdAgentDesc::default()
        })
        .expect("agent");
    }
    c.set_viewer(Some(Vec3::ZERO));
    c
}

/// A promoted character's stand-in for the character step: it walks on at its hand-off velocity.
#[derive(Component, Clone, Copy, Debug)]
struct Walker(Vec3);

fn add_walker(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    world.entity_mut(entity).insert(Walker(handoff.velocity));
}

/// Optional test flag to stop `walk` from moving an unpromoted agent after demotion.
#[derive(Resource, Clone, Copy, Debug, Default)]
struct FreezeAgent(Option<u32>);

/// Server: navigation stand-in. Unpromoted agents walk +X; promoted characters walk on.
fn walk(
    mut crowd: ResMut<CrowdAnimation>,
    freeze: Option<Res<FreezeAgent>>,
    mut walkers: Query<(&Walker, &mut Transform)>,
) {
    let frozen = freeze.and_then(|f| f.0);
    for a in 0..crowd.0.len() as u32 {
        if frozen == Some(a) {
            continue;
        }
        let id = CrowdAgentId(a);
        if crowd.0.is_suspended(id) {
            continue;
        }
        let Some(state) = crowd.0.agent_state(id) else {
            continue;
        };
        let v = Vec3::new(SPEED, 0.0, 0.0);
        crowd.0.set_motion(id, state.position + v * DT, v);
    }
    for (walker, mut t) in &mut walkers {
        t.translation += walker.0 * DT;
    }
}

fn net_app(mode: NetMode, peer: PeerId, starts: &[Vec3]) -> App {
    let mut app = App::new();
    regia_app::enable_fixed_step(&mut app, HZ);
    app.insert_resource(LocalPeer(Some(peer)))
        .add_plugins(NetPlugin { mode });
    if mode == NetMode::Client {
        app.add_plugins(NetInterpolationPlugin {
            tick_hz: HZ,
            send_interval_ticks: SEND_EVERY as f64,
        });
    }
    app.add_plugins(CrowdAnimationPlugin);
    app.insert_resource(CrowdAnimation(crowd(starts)));
    app.insert_resource(CrowdPromotion {
        radius_m: 3.0,
        demote_radius_m: 6.0,
        demote_after_s: 2.0,
        max_promoted: 4,
        ..CrowdPromotion::default()
    });
    app.add_plugins(CrowdPromotionPlugin);
    if mode.is_server() {
        app.insert_resource(CrowdPromotionHooks {
            on_promote: Some(add_walker),
            on_demote: None,
            on_placed: None,
        });
        app.add_systems(
            FixedUpdate,
            walk.before(regia_animation::crowd::step_crowd_animation),
        );
        install_net_interest(app.world_mut());
        for (agent, &at) in starts.iter().enumerate() {
            app.world_mut().spawn((
                Replicated {
                    transform: TransformReplication::Movement,
                    ..Replicated::default()
                },
                Transform::from_translation(at),
                CrowdAgentLink { agent: agent as u32 },
            ));
        }
    }
    app
}

impl Rig {
    fn new(starts: &[Vec3]) -> Self {
        let peer = PeerId(1);
        let mut server = net_app(NetMode::DedicatedServer, PeerId::SERVER, starts);
        let client = net_app(NetMode::Client, peer, starts);
        server_add_peer(server.world_mut(), peer);
        server
            .world_mut()
            .resource_mut::<ServerReplication>()
            .set_wire(peer, ConnWire::Acked);
        server.world_mut().spawn((
            Transform::from_translation(Vec3::new(0.0, 1.7, 0.0)),
            NetViewpoint {
                player: NetPlayerId { peer, local: 0 },
            },
        ));
        let config = ConditionerConfig {
            enabled: true,
            seed: 7,
            delay_ms: 100,
            ..ConditionerConfig::default()
        };
        Rig {
            server,
            client,
            peer,
            line: Vec::new(),
            step: 0,
            order: 0,
            delay_ticks: 6,
            down: NetConditioner::new(ConditionerConfig {
                seed: 11,
                ..config.clone()
            }),
            up: NetConditioner::new(ConditionerConfig { seed: 12, ..config }),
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
        let peer = d.peer;
        let cond = if to_server { &mut self.up } else { &mut self.down };
        let out = cond.process(d.bytes, addr(d.channel), now);
        for (bytes, a) in out {
            let at = self.step + 1;
            self.push(
                at,
                to_server,
                Datagram {
                    peer,
                    channel: channel_of(a),
                    bytes,
                },
            );
        }
    }

    fn release(&mut self) {
        let now = self.now_ms();
        for to_server in [false, true] {
            let (cond, peer) = if to_server {
                (&mut self.up, self.peer)
            } else {
                (&mut self.down, PeerId::SERVER)
            };
            let out = cond.release_due(now);
            for (bytes, a) in out {
                let at = self.step;
                self.push(
                    at,
                    to_server,
                    Datagram {
                        peer,
                        channel: channel_of(a),
                        bytes,
                    },
                );
            }
        }
    }

    fn step(&mut self) {
        self.step += 1;
        self.release();
        let now = self.step;
        let (mut due, wait): (Vec<InFlight>, Vec<InFlight>) = self.line.drain(..).partition(|f| f.at <= now);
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

    fn link_entity(&mut self, agent: u32) -> Entity {
        let mut q = self.server.world_mut().query::<(Entity, &CrowdAgentLink)>();
        q.iter(self.server.world())
            .find(|(_, l)| l.agent == agent)
            .map(|(e, _)| e)
            .expect("link")
    }

    /// The client's copy of a server entity.
    fn copy_of(&self, server_entity: Entity) -> Option<Entity> {
        let id = *self.server.world().get::<NetId>(server_entity)?;
        self.client.world().resource::<NetEntities>().entity(id)
    }
}

#[test]
fn crowd_promote_net_no_snap() {
    // Agent 0 walks +X from x = -6 toward the player at the origin; agent 1 stays far, for
    // traffic. The player promotes agent 0 when it comes within 3 m (at about x = -3).
    let mut rig = Rig::new(&[Vec3::new(-6.0, 0.0, 0.3), Vec3::new(40.0, 0.0, 0.0)]);
    rig.server
        .world_mut()
        .spawn((Transform::from_translation(Vec3::ZERO), CrowdPromotionPlayer));
    let link = rig.link_entity(0);
    let per_step = SPEED * DT;
    let mut shown: BTreeMap<u64, Vec3> = BTreeMap::new();
    let mut promoted_at = None;
    let mut client_saw_promotion = None;
    for _ in 0..360 {
        rig.step();
        let server = rig.server.world();
        if promoted_at.is_none() && server.get::<CrowdPromoted>(link).is_some() {
            promoted_at = Some(rig.step);
        }
        if let Some(copy) = rig.copy_of(link) {
            let client = rig.client.world();
            if let Some(t) = client.get::<Transform>(copy) {
                shown.insert(rig.step, t.translation);
            }
            if client_saw_promotion.is_none() && client.get::<CrowdPromoted>(copy).is_some() {
                client_saw_promotion = Some(rig.step);
                let handoff = *client
                    .get::<CrowdHandoff>(copy)
                    .expect("hand-off travels with the promotion");
                assert_eq!(handoff.agent, 0);
                assert!(
                    client
                        .resource::<CrowdAnimation>()
                        .0
                        .is_suspended(CrowdAgentId(0)),
                    "the client's crowd instance is hidden when the promotion arrives"
                );
            }
        }
    }
    let promoted_at = promoted_at.expect("promoted on the server");
    let client_saw = client_saw_promotion.expect("the client saw the promotion");
    assert_eq!(
        rig.server.world().resource::<CrowdPromotionState>().entity_of(0),
        Some(link),
        "promoted on its replicated link entity (same NetId)"
    );
    // Across the promotion: from 60 steps before the server promoted until 90 after the client
    // saw it, the shown position moves by at most one step's travel per frame. The bound allows
    // the interpolation clock's fastest rate (+2 %) and one position quantum (1 mm).
    let bound = per_step * 1.02 + 0.001;
    let mut worst = 0.0f32;
    let mut frames = 0;
    let window = promoted_at.saturating_sub(60)..client_saw + 90;
    let mut previous: Option<Vec3> = None;
    for at in shown.range(window).map(|(_, at)| *at) {
        if let Some(p) = previous {
            worst = worst.max(at.distance(p));
            frames += 1;
        }
        previous = Some(at);
    }
    println!(
        "promoted at server step {promoted_at}, seen by the client at {client_saw}; worst per-frame move {worst:.4} m over {frames} frames (one step's travel {per_step:.4} m)"
    );
    assert!(frames >= 120, "{frames} frames compared");
    assert!(
        worst <= bound,
        "the shown position jumped {worst} m in one frame (bound {bound} m)"
    );
}

#[test]
fn crowd_far_interp() {
    // Agent 0 is 40 m from the crowd's viewer: tier 3, updated every 8th step. Agent 1 walks at
    // 1 m (tier 0) and keeps state frames flowing every send interval.
    let mut rig = Rig::new(&[Vec3::new(40.0, 0.0, 0.0), Vec3::new(0.0, 0.0, 1.0)]);
    let link = rig.link_entity(0);
    let mut server_changes = 0u32;
    let mut server_last = None;
    let mut moved = 0u32;
    let mut still = Vec::new();
    let mut previous: Option<Vec3> = None;
    for n in 0..360 {
        rig.step();
        let state = rig
            .server
            .world()
            .resource::<CrowdAnimation>()
            .0
            .agent_state(CrowdAgentId(0))
            .expect("agent");
        assert_eq!(state.tier, 3, "the far agent is in tier 3");
        let record = rig
            .server
            .world()
            .get::<Transform>(link)
            .expect("link")
            .translation;
        if n >= 240 {
            if server_last.is_some_and(|l: Vec3| l != record) {
                server_changes += 1;
            }
            // What the client draws: its crowd agent, fed from the interpolated link.
            let drawn = rig
                .client
                .world()
                .resource::<CrowdAnimation>()
                .0
                .agent_state(CrowdAgentId(0))
                .expect("client agent")
                .position;
            if let Some(p) = previous {
                if drawn.distance(p) > 1e-4 {
                    moved += 1;
                } else {
                    still.push(n);
                }
            }
            previous = Some(drawn);
        }
        server_last = Some(record);
    }
    println!(
        "server record changed {server_changes} times in 120 steps; client moved on {moved} of 119 frames, still at {still:?}"
    );
    // The server's record changes once per 8 steps...
    assert!(
        (14..=16).contains(&server_changes),
        "{server_changes} record changes"
    );
    // ...and the client draws the agent moving on every frame.
    assert_eq!(moved, 119, "frames without motion: {still:?}");
}

/// Server hook: the promoted agent becomes a default `CharacterMovement` character.
fn add_character(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
    world
        .entity_mut(entity)
        .insert((CharacterMovement::default(), CharacterState::default()));
}

/// Server: the character step's stand-in. Every character walks on at its `CharacterState`
/// velocity (the hand-off velocity), wherever the character's capsule lives.
fn walk_characters(mut q: Query<(&CharacterState, &mut Transform), With<CharacterMovement>>) {
    for (state, mut t) in &mut q {
        t.translation += state.velocity * DT;
    }
}

/// The pivot the client's `on_placed` hook saw.
#[derive(Resource, Clone, Copy, Debug, Default)]
struct ClientPlaced(Option<Vec3>);

fn client_record_pivot(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    let stored = world.get::<CrowdHandoff>(entity).map(|h| h.pivot);
    assert_eq!(
        stored,
        Some(handoff.pivot),
        "the stored hand-off matches the argument"
    );
    world.insert_resource(ClientPlaced(Some(handoff.pivot)));
}

#[test]
fn crowd_promote_net_character_link_stays_in_feet_space() {
    // Agent 0 walks +X from x = -6 toward the player at the origin and is promoted into a default
    // `CharacterMovement` character (capsule centre 1.2 m above the feet). The client's shown link
    // and its crowd agent must stay on the ground and move by at most one step's travel per frame
    // across the promotion and the demotion.
    let mut rig = Rig::new(&[Vec3::new(-6.0, 0.0, 0.3), Vec3::new(40.0, 0.0, 0.0)]);
    rig.server.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_character),
        on_demote: None,
        ..CrowdPromotionHooks::default()
    });
    rig.server.add_systems(
        FixedUpdate,
        walk_characters.before(regia_animation::crowd::step_crowd_animation),
    );
    rig.client.insert_resource(CrowdPromotionHooks {
        on_placed: Some(client_record_pivot),
        ..CrowdPromotionHooks::default()
    });
    let player = rig
        .server
        .world_mut()
        .spawn((Transform::from_translation(Vec3::ZERO), CrowdPromotionPlayer))
        .id();
    let link = rig.link_entity(0);
    let per_step = SPEED * DT;
    // (shown link translation, client crowd agent position, client agent suspended)
    let mut frames: BTreeMap<u64, (Vec3, Vec3, bool)> = BTreeMap::new();
    let mut promoted_at = None;
    let mut client_saw_promotion = None;
    let mut demoted_at = None;
    let mut client_saw_demotion = None;
    for _ in 0..420 {
        rig.step();
        if promoted_at.is_none() && rig.server.world().get::<CrowdPromoted>(link).is_some() {
            promoted_at = Some(rig.step);
        }
        if let Some(copy) = rig.copy_of(link) {
            let client = rig.client.world();
            let crowd = &client.resource::<CrowdAnimation>().0;
            let agent = crowd.agent_state(CrowdAgentId(0)).expect("client agent").position;
            let suspended = crowd.is_suspended(CrowdAgentId(0));
            if let Some(t) = client.get::<Transform>(copy) {
                frames.insert(rig.step, (t.translation, agent, suspended));
            }
            let promoted = client.get::<CrowdPromoted>(copy).is_some();
            if client_saw_promotion.is_none() && promoted {
                client_saw_promotion = Some(rig.step);
            }
            if demoted_at.is_some() && client_saw_demotion.is_none() && !promoted {
                client_saw_demotion = Some(rig.step);
            }
        }
        if demoted_at.is_none() && client_saw_promotion.is_some_and(|s| rig.step >= s + 60) {
            rig.server
                .world_mut()
                .get_mut::<Transform>(player)
                .expect("player")
                .translation = Vec3::new(500.0, 0.0, 0.0);
            demote_entity(rig.server.world_mut(), link).expect("server demote");
            demoted_at = Some(rig.step);
        }
    }
    let promoted_at = promoted_at.expect("promoted on the server");
    let client_saw = client_saw_promotion.expect("the client saw the promotion");
    let demoted_at = demoted_at.expect("demoted on the server");
    let client_saw_demotion = client_saw_demotion.expect("the client saw the demotion");
    let bound = per_step * 1.02 + 0.001;
    let window = promoted_at.saturating_sub(60)..client_saw_demotion + 90;
    let mut worst_link = 0.0f32;
    let mut worst_link_y = 0.0f32;
    let mut worst_agent_y = 0.0f32;
    let mut worst_agent_off = 0.0f32;
    let mut compared = 0;
    let mut previous: Option<Vec3> = None;
    for (_, &(shown, agent, suspended)) in frames.range(window) {
        if let Some(p) = previous {
            worst_link = worst_link.max(shown.distance(p));
            compared += 1;
        }
        previous = Some(shown);
        worst_link_y = worst_link_y.max(shown.y.abs());
        if !suspended {
            worst_agent_y = worst_agent_y.max(agent.y.abs());
            worst_agent_off = worst_agent_off.max(agent.distance(shown));
        }
    }
    println!(
        "promoted {promoted_at} (client {client_saw}), demoted {demoted_at} (client {client_saw_demotion}); \
         worst link move {worst_link:.4} m over {compared} frames, link |y| {worst_link_y:.4}, \
         agent |y| {worst_agent_y:.4}, agent-link offset {worst_agent_off:.4}"
    );
    assert!(compared >= 180, "{compared} frames compared");
    assert!(
        worst_link_y <= 0.002,
        "the client's shown link left the ground by {worst_link_y} m"
    );
    assert!(
        worst_link <= bound,
        "the client's shown link jumped {worst_link} m in one frame (bound {bound} m)"
    );
    assert!(
        worst_agent_y <= 0.002,
        "the client's crowd agent left the ground by {worst_agent_y} m"
    );
    assert!(
        worst_agent_off <= 0.002,
        "the client's visible crowd agent strayed {worst_agent_off} m from the shown link"
    );
    let movement = CharacterMovement::default();
    assert_eq!(
        rig.client
            .world()
            .get_resource::<ClientPlaced>()
            .and_then(|p| p.0),
        Some(Vec3::new(0.0, movement.radius + movement.half_height, 0.0)),
        "the client's on_placed sees the server's pivot"
    );
}

#[derive(Component, Clone, Copy, Debug)]
struct ClientRig;

fn add_client_rig(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
    world.entity_mut(entity).insert(ClientRig);
}

fn remove_client_rig(world: &mut World, entity: Entity) {
    world.entity_mut(entity).remove::<ClientRig>();
}

fn wrapped_angle(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(std::f32::consts::TAU);
    d.min(std::f32::consts::TAU - d)
}

#[test]
fn crowd_promote_net_client_hooks_and_pose_handoff() {
    let mut rig = Rig::new(&[Vec3::new(-4.0, 0.0, 0.3), Vec3::new(40.0, 0.0, 0.0)]);
    rig.client.insert_resource(CrowdPromotionHooks {
        on_promote: Some(add_client_rig),
        on_demote: Some(remove_client_rig),
        on_placed: None,
    });
    let client_member = rig
        .client
        .world_mut()
        .spawn((
            CrowdMember {
                agent: CrowdAgentId(0),
                drive_transform: true,
            },
            Visibility::Visible,
        ))
        .id();
    let player = rig
        .server
        .world_mut()
        .spawn((Transform::from_translation(Vec3::ZERO), CrowdPromotionPlayer))
        .id();
    let link = rig.link_entity(0);

    let mut client_saw_promote = false;
    for _ in 0..240 {
        rig.step();
        if let Some(copy) = rig.copy_of(link)
            && !client_saw_promote
            && rig.client.world().get::<CrowdPromoted>(copy).is_some()
        {
            client_saw_promote = true;
            let client = rig.client.world();
            assert!(
                client.get::<ClientRig>(copy).is_some(),
                "client on_promote hook must run when CrowdPromoted arrives"
            );
            let crowd = &client.resource::<CrowdAnimation>().0;
            let expected_globals = crowd.globals(CrowdAgentId(0)).expect("crowd globals");
            let expected_palette = crowd.palette(CrowdAgentId(0)).expect("crowd palette");
            let globals = client
                .get::<JointGlobals>(copy)
                .expect("client must copy JointGlobals from local crowd before hide");
            let palette = client
                .get::<SkinPalette>(copy)
                .expect("client must copy SkinPalette from local crowd before hide");
            assert_eq!(globals.globals.as_slice(), expected_globals);
            assert_eq!(palette.matrices.as_slice(), expected_palette);
            assert_eq!(
                client.get::<Visibility>(client_member),
                Some(&Visibility::Hidden),
                "client crowd member rig must be hidden while promoted"
            );
            break;
        }
    }
    assert!(client_saw_promote, "client saw promotion");

    rig.server
        .world_mut()
        .get_mut::<Transform>(player)
        .expect("player")
        .translation = Vec3::new(500.0, 0.0, 0.0);
    demote_entity(rig.server.world_mut(), link).expect("server demote");
    let copy = rig.copy_of(link).expect("client copy");
    for _ in 0..50 {
        rig.step();
    }
    let client = rig.client.world();
    assert!(
        client.get::<CrowdPromoted>(copy).is_none(),
        "client received demotion"
    );
    assert!(
        client.get::<ClientRig>(copy).is_none(),
        "client on_demote hook must run when CrowdPromoted is removed"
    );
    assert!(
        client.get::<JointGlobals>(copy).is_none(),
        "client JointGlobals must be cleaned up on demotion"
    );
    assert!(
        client.get::<SkinPalette>(copy).is_none(),
        "client SkinPalette must be cleaned up on demotion"
    );
    assert_eq!(
        client.get::<Visibility>(client_member),
        Some(&Visibility::Visible),
        "client crowd member rig must be visible again after demotion"
    );
}

#[test]
fn crowd_promote_net_client_resume_preserves_yaw() {
    let mut rig = Rig::new(&[Vec3::new(-4.0, 0.0, 0.3), Vec3::new(40.0, 0.0, 0.0)]);
    let player = rig
        .server
        .world_mut()
        .spawn((Transform::from_translation(Vec3::ZERO), CrowdPromotionPlayer))
        .id();
    let link = rig.link_entity(0);

    // Wait for server promotion, then stop the character and turn it to a distinct yaw.
    let target_yaw = -0.6_f32;
    let mut server_promoted = false;
    let mut client_saw_promote = false;
    for _ in 0..240 {
        rig.step();
        if !server_promoted && rig.server.world().get::<CrowdPromoted>(link).is_some() {
            server_promoted = true;
            if let Some(mut walker) = rig.server.world_mut().get_mut::<Walker>(link) {
                walker.0 = Vec3::ZERO;
            }
            if let Some(mut t) = rig.server.world_mut().get_mut::<Transform>(link) {
                t.rotation = det_yaw_quat(target_yaw);
            }
        }
        if let Some(copy) = rig.copy_of(link)
            && rig.client.world().get::<CrowdPromoted>(copy).is_some()
        {
            client_saw_promote = true;
            break;
        }
    }
    assert!(server_promoted, "server promoted agent 0");
    assert!(client_saw_promote, "client saw promotion");

    // Let the turned, stationary state replicate to the client before demoting on the server.
    for _ in 0..30 {
        rig.step();
    }
    // Move the player far away and freeze agent 0 so it stands still after demotion.
    rig.server
        .world_mut()
        .get_mut::<Transform>(player)
        .expect("player")
        .translation = Vec3::new(500.0, 0.0, 0.0);
    rig.server.insert_resource(FreezeAgent(Some(0)));
    demote_entity(rig.server.world_mut(), link).expect("server demote");

    let copy = rig.copy_of(link).expect("client copy");
    for _ in 0..50 {
        rig.step();
    }
    let client = rig.client.world();
    assert!(
        client.get::<CrowdPromoted>(copy).is_none(),
        "client received demotion"
    );
    let crowd = &client.resource::<CrowdAnimation>().0;
    assert!(
        !crowd.is_suspended(CrowdAgentId(0)),
        "client crowd agent must resume on demotion"
    );
    let resumed_yaw = crowd.agent_state(CrowdAgentId(0)).expect("client agent").yaw;
    let err = wrapped_angle(resumed_yaw, target_yaw);
    assert!(
        err <= 0.01,
        "client crowd agent resumed with stale yaw {resumed_yaw} instead of {target_yaw} (err {err} rad)"
    );
}

/// Where a feet-origin mesh sits relative to the link.
#[derive(Component, Clone, Copy, Debug)]
struct MeshMount(Vec3);

/// Both sides: the character, plus a feet-origin mesh mounted on the link at `-pivot` (the pivot
/// `on_promote` sees, from the argument and the stored hand-off).
fn add_character_and_feet_mesh(world: &mut World, entity: Entity, handoff: &CrowdHandoff) {
    let stored = world.get::<CrowdHandoff>(entity).map_or(Vec3::ZERO, |h| h.pivot);
    assert_eq!(stored, handoff.pivot, "hook argument and stored hand-off agree");
    add_character(world, entity, handoff);
    world.entity_mut(entity).insert(MeshMount(-handoff.pivot));
}

fn remove_feet_mesh(world: &mut World, entity: Entity) {
    world.entity_mut(entity).remove::<MeshMount>();
}

/// The flat-plane backend, counting the capsule sweeps it runs.
struct CountingPlane(Arc<AtomicUsize>);

impl CollisionQuery for CountingPlane {
    fn move_shape(
        &self,
        world: &mut World,
        entity: Entity,
        position: Vec3,
        radius: f32,
        half_height: f32,
        delta: Vec3,
        dt: f32,
        carry_dt: f32,
        max_slope_angle: f32,
        step_height: f32,
        snap_to_ground: f32,
    ) -> MoveResult {
        self.0.fetch_add(1, Ordering::Relaxed);
        FlatPlaneQuery.move_shape(
            world,
            entity,
            position,
            radius,
            half_height,
            delta,
            dt,
            carry_dt,
            max_slope_angle,
            step_height,
            snap_to_ground,
        )
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[test]
fn crowd_promote_net_client_runs_the_server_hook_without_stepping_a_capsule() {
    // Both peers install the same hooks: `on_promote` adds a `CharacterMovement` character and
    // mounts a feet-origin mesh at `-pivot`. The client runs the character plugin over a counting
    // backend. The client's mesh must stand on the ground, its capsule must live on a body that
    // follows the replicated link, and no capsule sweep may run on the client.
    let mut rig = Rig::new(&[Vec3::new(-6.0, 0.0, 0.3), Vec3::new(40.0, 0.0, 0.0)]);
    let hooks = CrowdPromotionHooks {
        on_promote: Some(add_character_and_feet_mesh),
        on_demote: Some(remove_feet_mesh),
        on_placed: None,
    };
    rig.server.insert_resource(hooks);
    rig.server.add_systems(
        FixedUpdate,
        walk_characters.before(regia_animation::crowd::step_crowd_animation),
    );
    rig.client.insert_resource(CrowdPromotionHooks {
        on_placed: Some(client_record_pivot),
        ..hooks
    });
    let sweeps = Arc::new(AtomicUsize::new(0));
    rig.client.add_plugins(CharacterPlugin);
    rig.client.insert_resource(CharacterCollisionQuery {
        query: Box::new(CountingPlane(Arc::clone(&sweeps))),
    });
    let player = rig
        .server
        .world_mut()
        .spawn((Transform::from_translation(Vec3::ZERO), CrowdPromotionPlayer))
        .id();
    let link = rig.link_entity(0);
    let movement = CharacterMovement::default();
    let pivot = Vec3::new(0.0, movement.radius + movement.half_height, 0.0);
    let mut client_body = None;
    let mut followed = 0;
    let mut worst_mesh_y = 0.0f32;
    let mut worst_body_off = 0.0f32;
    let mut demoted_at = None;
    let mut client_saw_demotion = false;
    for _ in 0..420 {
        rig.step();
        let Some(copy) = rig.copy_of(link) else {
            continue;
        };
        let client = rig.client.world();
        let promoted = client.get::<CrowdPromoted>(copy).is_some();
        if promoted {
            let at = client.get::<Transform>(copy).expect("link").translation;
            let mount = client
                .get::<MeshMount>(copy)
                .expect("the client's on_promote ran")
                .0;
            worst_mesh_y = worst_mesh_y.max((at + mount).y.abs());
            let body = client
                .get::<CrowdCharacterBody>(copy)
                .expect("the client's capsule lives on a body")
                .body;
            if client_body.is_none() {
                client_body = Some(body);
                assert!(
                    client.get::<CharacterMovement>(copy).is_none(),
                    "the replicated link carries no capsule"
                );
                assert!(client.get::<CharacterMovement>(body).is_some());
                assert!(client.get::<CharacterState>(body).is_some());
                assert!(
                    client.get::<CharacterSteppedExternally>(body).is_some(),
                    "the client body is not stepped"
                );
                assert_eq!(client.get::<CrowdBodyOf>(body).map(|b| b.link), Some(copy));
            }
            let b = client.get::<Transform>(body).expect("body transform");
            worst_body_off = worst_body_off.max(b.translation.distance(at + pivot));
            followed += 1;
        } else if demoted_at.is_some() && !client_saw_demotion {
            client_saw_demotion = true;
            let body = client_body.expect("client body");
            assert!(
                client.get_entity(body).is_err(),
                "the client despawns the body on demotion"
            );
            assert!(client.get::<CrowdCharacterBody>(copy).is_none());
            assert!(
                client.get::<MeshMount>(copy).is_none(),
                "the client's on_demote ran"
            );
        }
        if demoted_at.is_none() && followed >= 60 {
            rig.server
                .world_mut()
                .get_mut::<Transform>(player)
                .expect("player")
                .translation = Vec3::new(500.0, 0.0, 0.0);
            demote_entity(rig.server.world_mut(), link).expect("server demote");
            demoted_at = Some(rig.step);
        }
    }
    let sweeps = sweeps.load(Ordering::Relaxed);
    println!(
        "client followed {followed} frames; mesh |y| {worst_mesh_y:.4}, body offset {worst_body_off:.4}, \
         sweeps {sweeps}"
    );
    assert!(followed >= 60, "{followed} promoted frames on the client");
    assert!(client_saw_demotion, "the client saw the demotion");
    assert!(
        worst_mesh_y <= 0.002,
        "the client's feet-origin mesh left the ground by {worst_mesh_y} m"
    );
    assert!(
        worst_body_off <= 1e-4,
        "the client body strayed {worst_body_off} m from the link plus the pivot"
    );
    assert_eq!(sweeps, 0, "the client swept a capsule");
    assert_eq!(
        rig.client
            .world()
            .get_resource::<ClientPlaced>()
            .and_then(|p| p.0),
        Some(pivot),
        "the client's on_placed sees the pivot"
    );
}
