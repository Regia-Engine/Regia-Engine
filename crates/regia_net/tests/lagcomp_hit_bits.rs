// SPDX-License-Identifier: MPL-2.0
//! Rewound hit bits (spec 120 A3): a shot is judged with the shield the shooter saw.

use glam::Vec3;
use regia_core::math::Ray;
use regia_ecs::prelude::*;
use regia_net::lagcomp::{install_lag_compensation, lagcomp_record};
use regia_net::model::{NetId, NetMode, NetPlayer, NetTick};
use regia_net::runtime::{NetNode, ensure_resources, server_add_peer};
use regia_net::*;
use regia_scene::transform::Transform;

const SHIELD: u32 = 0x1;
const PEER: PeerId = PeerId(1);

fn shooter() -> NetPlayerId {
    NetPlayerId { peer: PEER, local: 0 }
}

struct Server {
    world: World,
    next_id: u32,
}

impl Server {
    fn new() -> Self {
        let mut world = World::new();
        world.insert_resource(NetMode::DedicatedServer);
        ensure_resources(&mut world);
        install_lag_compensation(&mut world);
        server_add_peer(&mut world, PEER);
        Self { world, next_id: 1 }
    }

    fn sphere(&mut self, at: Vec3) -> Entity {
        let id = NetId(self.next_id);
        self.next_id += 1;
        self.world
            .spawn((
                id,
                Transform::from_translation(at),
                HitShapes {
                    shapes: vec![HitShape::new(HitShapeKind::Sphere { radius: 0.5 }, "body")],
                    pose_source: PoseSource::Root,
                },
            ))
            .id()
    }

    fn bits(&mut self, entity: Entity, word: u32) {
        self.world.entity_mut(entity).insert(LagCompBits(word));
    }

    fn end_tick(&mut self, tick: u32) {
        self.world.resource_mut::<NetNode>().tick = NetTick(tick);
        lagcomp_record(&mut self.world);
        self.world.resource_mut::<NetNode>().tick = NetTick(tick + 1);
    }

    fn view(&mut self, tick: f64) {
        let who = shooter();
        let found = {
            let mut players = self.world.query::<(Entity, &NetPlayer)>();
            players
                .iter(&self.world)
                .find(|(_, player)| player.id == who)
                .map(|(entity, _)| entity)
        };
        let entity = found.unwrap_or_else(|| self.world.spawn(NetPlayer { id: who }).id());
        self.world.entity_mut(entity).insert(NetViewTick {
            tick,
            delay_ms: 100.0,
        });
    }

    fn net_id(&self, entity: Entity) -> NetId {
        *self.world.get::<NetId>(entity).expect("net id")
    }
}

fn open_shield() -> HitFilter {
    HitFilter {
        bits: Some(BitTest {
            mask: SHIELD,
            equals: 0,
        }),
        ..HitFilter::default()
    }
}

fn shield_down_now(world: &World, entity: Entity) -> bool {
    world
        .get::<LagCompBits>(entity)
        .is_none_or(|bits| bits.0 & SHIELD == 0)
}

fn shield_down_then(_world: &World, _entity: Entity, _tick: NetTickFrac, bits: u32) -> bool {
    bits & SHIELD == 0
}

fn ray() -> Ray {
    Ray::new(Vec3::ZERO, Vec3::Z)
}

fn cast(server: &Server, tick: f64, filter: &HitFilter) -> LagHit {
    LagCompensation::new(&server.world)
        .expect("server")
        .at_tick(NetTickFrac(tick))
        .expect("tick")
        .raycast(ray(), 100.0, filter)
        .expect("query")
        .expect("hit")
}

/// A in front, B behind. Shield bit set on A for ticks 10..14.
fn pair_through_15() -> (Server, Entity, Entity) {
    let mut server = Server::new();
    let front = server.sphere(Vec3::new(0.0, 0.0, 5.0));
    let back = server.sphere(Vec3::new(0.0, 0.0, 10.0));
    for tick in 0..=15 {
        let word = if (10..14).contains(&tick) { SHIELD } else { 0 };
        server.bits(front, word);
        server.end_tick(tick);
    }
    (server, front, back)
}

struct Print {
    net_id: u32,
    distance: u32,
    bits: u32,
    point: [u32; 3],
}

fn print_of(hit: &LagHit) -> Print {
    Print {
        net_id: hit.net_id.0,
        distance: hit.distance.to_bits(),
        bits: hit.bits,
        point: hit.point.to_array().map(f32::to_bits),
    }
}

#[test]
fn a_shield_that_is_up_now_does_not_block_a_shot_from_when_it_was_down() {
    let (mut server, front, back) = pair_through_15();
    let front_id = server.net_id(front);
    let back_id = server.net_id(back);
    // The component is up now. History for tick 15 is still clear.
    server.bits(front, SHIELD);

    let open = open_shield();
    let early = cast(&server, 12.0, &open);
    assert_eq!(early.net_id, back_id);
    assert_eq!(early.distance.to_bits(), 9.5f32.to_bits());
    assert_eq!(early.bits, 0);

    let late = cast(&server, 15.0, &open);
    assert_eq!(late.net_id, front_id);
    assert_eq!(late.distance.to_bits(), 4.5f32.to_bits());
    assert_eq!(late.bits, 0);

    let rewound = HitFilter {
        rewound_predicate: Some(shield_down_then),
        ..HitFilter::default()
    };
    let seen = cast(&server, 15.0, &rewound);
    assert_eq!(seen.net_id, front_id);
    assert_eq!(seen.bits, 0);

    // The present-world predicate reads the shield that is up now and misses the front target.
    let present = HitFilter {
        predicate: Some(shield_down_now),
        ..HitFilter::default()
    };
    let wrong = cast(&server, 15.0, &present);
    assert_eq!(wrong.net_id, back_id);

    // Reverse: the shield is down now, and it was up on the shooter's tick.
    server.bits(front, 0);
    let blocked = cast(&server, 12.0, &open);
    assert_eq!(blocked.net_id, back_id);
    assert_eq!(blocked.bits, 0);
    let seen_then = cast(&server, 12.0, &rewound);
    assert_eq!(seen_then.net_id, back_id);
    let wrong_now = cast(&server, 12.0, &present);
    assert_eq!(wrong_now.net_id, front_id);
    assert_eq!(wrong_now.bits, SHIELD);
}

#[test]
fn two_runs_report_the_same_hit() {
    fn once() -> Print {
        let (server, _, _) = pair_through_15();
        print_of(&cast(&server, 15.0, &open_shield()))
    }
    let a = once();
    let b = once();
    assert_eq!(a.net_id, b.net_id);
    assert_eq!(a.distance, b.distance);
    assert_eq!(a.bits, b.bits);
    assert_eq!(a.point, b.point);
    assert_eq!(a.distance, 4.5f32.to_bits());
    assert_eq!(a.bits, 0);
}

#[test]
fn fractional_ticks_read_the_nearer_word_and_a_cut_reads_its_side() {
    fn words(cut: bool) -> (u32, u32, u32) {
        let mut server = Server::new();
        let target = server.sphere(Vec3::new(0.0, 0.0, 5.0));
        for tick in 0..=12 {
            server.bits(target, 0);
            server.end_tick(tick);
        }
        server.bits(target, SHIELD);
        if cut {
            server.world.resource_mut::<LagCompHistory>().mark_cut(target);
        }
        server.end_tick(13);
        let read = |tick: f64| cast(&server, tick, &HitFilter::default()).bits;
        (read(12.4), read(12.5), read(12.6))
    }
    // A blend keeps the earlier word on a tie.
    assert_eq!(words(false), (0, 0, SHIELD));
    // A cut at tick 13 uses that entry from the halfway point on.
    assert_eq!(words(true), (0, SHIELD, SHIELD));
}

#[test]
fn a_filtered_claim_is_a_miss_and_the_log_names_the_filter() {
    let (mut server, front, _) = pair_through_15();
    let front_id = server.net_id(front);
    server.view(12.0);
    let claim = HitClaim {
        target: front,
        tag: "body".to_string(),
        origin: Vec3::ZERO,
        direction: Vec3::Z,
        view_tick: 12.0,
        weapon_seq: 1,
    };
    {
        let lc = LagCompensation::new(&server.world).expect("server");
        let plain = lc.validate_claim(shooter(), &claim, Vec3::ZERO).expect("claim");
        let ClaimVerdict::Valid(hit) = plain else {
            panic!("unfiltered claim refused");
        };
        assert_eq!(hit.net_id, front_id);
        assert_eq!(hit.bits, SHIELD);
        let filtered = lc
            .validate_claim_filtered(shooter(), &claim, Vec3::ZERO, &open_shield())
            .expect("filtered claim");
        assert!(matches!(
            filtered,
            ClaimVerdict::Invalid(ClaimInvalid::MissedShape)
        ));
    }

    let log = server.world.resource::<LagCompHistory>().last_queries();
    let row = log.last().expect("query log");
    assert_eq!(row.kind, "claim");
    assert_eq!(row.verdict, Some("missed_shape"));
    assert_eq!(row.bits_mask, Some(SHIELD));
    assert_eq!(row.bits_equals, Some(0));
    assert_eq!(row.bits_filtered, 1);
}

#[test]
fn history_bytes_grow_by_four_per_recorded_entry() {
    let mut server = Server::new();
    let _a = server.sphere(Vec3::new(0.0, 0.0, 5.0));
    let _b = server.sphere(Vec3::new(1.0, 0.0, 5.0));
    let _c = server.sphere(Vec3::new(2.0, 0.0, 5.0));
    for tick in 0..4 {
        server.end_tick(tick);
    }
    let before = server.world.resource::<LagCompHistory>().hit_bits_bytes();
    assert_eq!(before, 3 * 4 * 4);
    let _d = server.sphere(Vec3::new(3.0, 0.0, 5.0));
    server.end_tick(4);
    let after = server.world.resource::<LagCompHistory>().hit_bits_bytes();
    // The new tick records four entities: 16 bytes, four per entry.
    assert_eq!(after - before, 4 * 4);
    assert_eq!(after, (3 * 4 + 4) * 4);
}
