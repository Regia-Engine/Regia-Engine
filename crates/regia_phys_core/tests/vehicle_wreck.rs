// SPDX-License-Identifier: MPL-2.0
//! Vehicle destruction, chunk flight and pickup collection in a shared Strict world.

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{DiscBody, DiscPushParams, DiscPushSolver, DiscRole};
use regia_phys_core::wreck::{VehicleWreck, collect_nearest};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Mode, PinnedLibm, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

fn body(kind: BodyType, position: Vec3, radius: f32) -> BodyDef {
    BodyDef::new(kind, position, ShapeDef::new(Shape::sphere(Vec3::ZERO, radius)))
}

fn hull(index: u32, pos: Vec3) -> DiscBody {
    DiscBody::new(
        EntityId { index, generation: 3 },
        pos.to_array(),
        [2.0, 0.0, 0.0],
        1.0,
    )
}

#[test]
fn death_contact_bounce_and_collection_share_one_world() {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let ground = BodyDef::new(
        BodyType::Static,
        Vec3::new(0.0, -1.0, 0.0),
        ShapeDef::new(Shape::cuboid(30.0, 1.0, 30.0)),
    );
    world.create_body(&ground).expect("ground body");
    let center = Vec3::Y;
    let live = world
        .create_body(&body(BodyType::Kinematic, center, 1.0))
        .expect("vehicle body");
    let old = world.shape_id(live).expect("live vehicle shape");
    let mut piece = body(BodyType::Dynamic, Vec3::new(3.0, 2.0, 0.0), 0.25);
    piece.shape.material.restitution = 0.75;
    piece.linear_velocity = Vec3::new(1.0, -2.0, 0.0);
    let mut wreck =
        VehicleWreck::destroy(&mut world, old, &hull(2, center), &[piece]).expect("valid destruction");
    assert!(!world.is_shape_alive(old));
    let chunk = BodyId::from_index(wreck.chunks()[0].index);
    assert_eq!(world.body_type(chunk), BodyType::Dynamic);
    let disc = wreck.disc(&world).expect("solid wreck disc");
    assert_eq!(disc.role, DiscRole::Wreck);
    let mut pair = [hull(1, Vec3::new(-1.0, 1.0, 0.0)), disc];
    let mut contacts = Vec::new();
    DiscPushSolver::new(PinnedLibm).step(
        &DiscPushParams::default(),
        &mut pair,
        &mut |_, _| true,
        &mut contacts,
    );
    assert_eq!(contacts.len(), 1);
    assert_eq!(pair[1], disc);
    assert_eq!(pair[0].pos[0], -2.0);
    assert!(collect_nearest(std::slice::from_mut(&mut wreck), center, 10.0).is_none());
    let mut bounced = false;
    for _ in 0..90 {
        world.step(1.0 / 60.0);
        bounced |= world.linear_velocity(chunk).y > 1.0;
    }
    assert!(bounced);
    assert!(wreck.make_pickup(&mut world));
    assert!(wreck.disc(&world).is_none());
    assert!(world.is_shape_alive(wreck.chunks()[0]));
    let boundary = center + Vec3::new(6.0, 8.0, 0.0);
    let wrecks = std::slice::from_mut(&mut wreck);
    assert_eq!(collect_nearest(wrecks, boundary, 9.99), None);
    assert_eq!(collect_nearest(wrecks, boundary, 10.0), Some(disc.id));
    assert_eq!(collect_nearest(wrecks, center, 10.0), None);
}

#[test]
fn invalid_last_chunk_and_duplicate_death_preserve_world_hash() {
    let mut world = World::new(WorldDef::default());
    let vehicle = world
        .create_body(&body(BodyType::Dynamic, Vec3::ZERO, 1.0))
        .expect("vehicle body");
    let old = world.shape_id(vehicle).expect("live vehicle shape");
    let disc = hull(9, Vec3::ZERO);
    let start = world.state_hash();
    let good = body(BodyType::Dynamic, Vec3::X, 0.25);
    let mut bad = good.clone();
    bad.position.x = f32::NAN;
    assert!(VehicleWreck::destroy(&mut world, old, &disc, &[good, bad]).is_err());
    assert_eq!(world.state_hash(), start);
    let wreck = VehicleWreck::destroy(&mut world, old, &disc, &[]).expect("valid destruction");
    assert_eq!(wreck.disc(&world).expect("solid wreck disc").id, disc.id);
    let after = world.state_hash();
    assert!(VehicleWreck::destroy(&mut world, old, &disc, &[]).is_err());
    assert_eq!(world.state_hash(), after);
}

fn pickup(world: &mut World, index: u32, position: Vec3) -> VehicleWreck {
    let live = world
        .create_body(&body(BodyType::Dynamic, position, 1.0))
        .expect("vehicle body");
    let shape = world.shape_id(live).expect("live vehicle shape");
    let mut wreck =
        VehicleWreck::destroy(world, shape, &hull(index, position), &[]).expect("valid destruction");
    assert!(wreck.make_pickup(world));
    wreck
}

#[test]
fn collection_uses_distance_then_entity_id_in_either_iteration_order() {
    for reverse in [true, false] {
        let mut world = World::new(WorldDef::default());
        let mut wrecks = [
            pickup(&mut world, 2, Vec3::X.scale(9.0)),
            pickup(&mut world, 9, Vec3::X.scale(5.0)),
            pickup(&mut world, 7, Vec3::Y.scale(5.0)),
        ];
        if reverse {
            wrecks.reverse();
        }
        for radius in [-1.0, f32::NAN, f32::INFINITY, f32::MAX] {
            assert_eq!(collect_nearest(&mut wrecks, Vec3::ZERO, radius), None);
        }
        assert_eq!(
            collect_nearest(&mut wrecks, Vec3::new(f32::NAN, 0.0, 0.0), 10.0),
            None
        );
        for index in [7, 9, 2] {
            assert_eq!(
                collect_nearest(&mut wrecks, Vec3::ZERO, 10.0)
                    .expect("collectible within range")
                    .index,
                index
            );
        }
        assert_eq!(collect_nearest(&mut wrecks, Vec3::ZERO, 10.0), None);
    }
}

#[test]
fn stale_solid_cannot_collect_or_destroy_a_replacement() {
    use regia_phys_core::wreck::WreckPhase;
    let mut world = World::new(WorldDef::default());
    let def = body(BodyType::Dynamic, Vec3::Y, 1.0);
    let vehicle = world.create_body(&def).expect("vehicle body");
    let old = world.shape_id(vehicle).expect("live vehicle shape");
    let mut wreck =
        VehicleWreck::destroy(&mut world, old, &hull(1, Vec3::Y), &[]).expect("valid destruction");
    let WreckPhase::Solid(solid) = wreck.phase() else {
        panic!("missing solid")
    };
    assert!(world.destroy_body(BodyId::from_index(solid.index)));
    let replacement = world.create_body(&def).expect("replacement body");
    assert_eq!(replacement.index(), solid.slot_index());
    let before = world.state_hash();
    assert!(wreck.disc(&world).is_none());
    assert!(!wreck.make_pickup(&mut world));
    assert_eq!(world.state_hash(), before);
}

/// Binary fractions make the no-contact Soft Step trajectory independently calculable:
/// each eighth of a second subtracts 1 m/s from vy before position integration.
#[test]
fn strict_chunk_free_flight_has_the_analytic_ieee_words() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -8.0, 0.0),
        substeps: 1,
        ..Default::default()
    });
    let source = world
        .create_body(&body(BodyType::Kinematic, Vec3::ZERO, 1.0))
        .expect("vehicle body");
    let shape = world.shape_id(source).expect("live vehicle shape");
    let mut def = body(BodyType::Dynamic, Vec3::new(4.0, 2.0, 0.0), 0.25);
    def.linear_velocity = Vec3::new(2.0, 2.0, 0.0);
    let wreck =
        VehicleWreck::destroy(&mut world, shape, &hull(1, Vec3::ZERO), &[def]).expect("valid destruction");
    let chunk = BodyId::from_index(wreck.chunks()[0].index);
    // x: 4.25, 4.5, 4.75, 5.0. y: 2.125, 2.125, 2.0, 1.75. vy: 1, 0, -1, -2.
    let words = [
        [0x4088_0000, 0x4008_0000, 0x3f80_0000],
        [0x4090_0000, 0x4008_0000, 0],
        [0x4098_0000, 0x4000_0000, 0xbf80_0000],
        [0x40a0_0000, 0x3fe0_0000, 0xc000_0000],
    ];
    for expected in words {
        world.step(0.125);
        let p = world.position(chunk);
        assert_eq!(
            [p.x, p.y, world.linear_velocity(chunk).y].map(f32::to_bits),
            expected
        );
    }
}

#[test]
fn strict_wreck_rollback_reproduces_each_contact_tick_and_pickup() {
    use regia_phys_core::hash::Mix;
    use regia_phys_core::state::{restore, snapshot};

    let mut world = World::new(WorldDef::default());
    let ground = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    );
    world.create_body(&ground).expect("ground body");
    let live = world
        .create_body(&body(BodyType::Dynamic, Vec3::Y, 1.0))
        .expect("vehicle body");
    let old = world.shape_id(live).expect("live vehicle shape");
    let mut piece = body(BodyType::Dynamic, Vec3::new(3.0, 2.0, 0.0), 0.25);
    piece.shape.material.restitution = 0.75;
    piece.linear_velocity = Vec3::new(1.0, -2.0, 0.0);
    let mut other = piece.clone();
    other.position.z = 1.5;
    other.linear_velocity.x = -0.75;
    let mut wreck = VehicleWreck::destroy(&mut world, old, &hull(1, Vec3::Y), &[piece, other])
        .expect("valid destruction");
    for _ in 0..10 {
        world.step(1.0 / 60.0);
    }
    let (_, mut replay): (_, World) =
        restore(&snapshot(&world, 10).expect("world snapshot")).expect("world restoration");
    let (_, mut record): (_, VehicleWreck) =
        restore(&snapshot(&wreck, 10).expect("wreck snapshot")).expect("wreck restoration");
    let mut trace = Mix::new(u64::from_le_bytes(*b"WRECKG12"));
    let mut rebounds = 0;
    for tick in 11..=120 {
        let chunk = BodyId::from_index(wreck.chunks()[0].index);
        let vy = world.linear_velocity(chunk).y;
        world.step(1.0 / 60.0);
        replay.step(1.0 / 60.0);
        rebounds += u32::from(vy < 0.0 && world.linear_velocity(chunk).y > 0.0);
        if tick == 60 {
            assert!(wreck.make_pickup(&mut world));
            assert!(record.make_pickup(&mut replay));
        }
        if tick == 65 {
            for w in [&mut record, &mut wreck] {
                let id = w.entity();
                assert_eq!(
                    collect_nearest(std::slice::from_mut(w), Vec3::new(0.0, 11.0, 0.0), 10.0),
                    Some(id)
                );
            }
        }
        assert_eq!(world.state_hash(), replay.state_hash(), "world at tick {tick}");
        assert_eq!(wreck.state_hash(), record.state_hash(), "wreck at tick {tick}");
        for &shape in wreck.chunks() {
            let id = BodyId::from_index(shape.index);
            for (actual, expected) in [
                (world.position(id), replay.position(id)),
                (world.linear_velocity(id), replay.linear_velocity(id)),
            ] {
                let bits = actual.to_array().map(f32::to_bits);
                assert_eq!(bits, expected.to_array().map(f32::to_bits));
                bits.hash_into(&mut trace);
            }
        }
        trace.u64(world.state_hash());
        trace.u64(wreck.state_hash());
    }
    assert!(rebounds > 0);
    println!(
        "WRECK_TRACE ticks=11..120 rebounds={rebounds} digest={:016x}",
        trace.finish()
    );
}

#[test]
fn seam_death_retires_both_kinds_of_controller_and_preserves_other_controllers() {
    use regia_phys_core::collide::step::NoStatics;
    use regia_phys_core::seam::{ControllerDef, Seam, SeamParams, StandIn};
    use regia_phys_core::types::ColliderShape;
    use regia_phys_core::{Quaternion, wreck::WreckPhase};
    for stand_in in [
        StandIn::Kinematic,
        StandIn::Driven {
            hertz: 3.0,
            damping_ratio: 1.0,
            max_force: 1000.0,
        },
    ] {
        let mut seam = Seam::new(WorldDef::default(), SeamParams::default());
        let disc = hull(2, Vec3::Y);
        let def = ControllerDef {
            entity: disc.id,
            position: Vec3::Y,
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            shape: ColliderShape::Sphere { radius: 1.0 },
            mass: 10.0,
            stand_in,
        };
        let moving = seam.add_controller(&def).expect("vehicle controller");
        let other = ControllerDef {
            entity: hull(1, Vec3::ZERO).id,
            position: Vec3::new(30.0, 1.0, 0.0),
            stand_in: StandIn::Kinematic,
            ..def
        };
        seam.add_controller(&other).expect("surviving controller");
        // A driven stand-in can lag its controller. The authoritative controller position wins.
        seam.world_mut().set_body_transform(
            moving,
            regia_phys_core::linalg::Transform::from_translation(Vec3::Y.scale(3.0)),
            false,
        );
        let count = seam.world().live_body_count();
        let mut invalid = body(BodyType::Dynamic, Vec3::X, 0.5);
        invalid.position.x = f32::NAN;
        assert!(seam.destroy_vehicle(&disc, &[invalid]).is_err());
        assert_eq!(seam.world().live_body_count(), count);
        assert!(seam.controller(disc.id).is_some());
        let wreck = seam.destroy_vehicle(&disc, &[]).expect("destroy controller");
        assert!(seam.controller(disc.id).is_none());
        assert!(seam.controller(other.entity).is_some());
        assert_eq!(seam.world().live_body_count(), 2);
        assert!(seam.destroy_vehicle(&disc, &[]).is_err());
        seam.step(1.0 / 60.0, &NoStatics);
        let WreckPhase::Solid(shape) = wreck.phase() else {
            panic!("missing wreck")
        };
        assert_eq!(seam.world().position(BodyId::from_index(shape.index)), Vec3::Y);
        assert_eq!(
            wreck.disc(seam.world()).expect("solid wreck disc").pos,
            Vec3::Y.to_array()
        );
    }
}

#[test]
fn replay_piece_uses_authored_floor_response_and_retires_only_its_generation() {
    use regia_phys_core::Quaternion;
    use regia_phys_core::body::ShapeRole;
    use regia_phys_core::debris::replay::{DebrisParams, DebrisState, FlatFloor, RestRule};

    let mut world = World::new(WorldDef::default());
    let vehicle = world
        .create_body(&body(BodyType::Dynamic, Vec3::Y, 1.0))
        .expect("vehicle");
    let old = world.shape_id(vehicle).expect("vehicle shape");
    let disc = hull(4, Vec3::Y);
    let origin = Vec3::new(4.0, 0.25, 0.0);
    let mut piece = body(BodyType::Kinematic, origin, 0.125);
    piece.shape.role = ShapeRole::QueryOnly;
    let wreck = VehicleWreck::destroy(&mut world, old, &disc, &[piece]).expect("query piece");
    let shape = wreck.chunks()[0];
    let id = BodyId::from_index(shape.index);
    let mut replay = DebrisState::new();
    replay.spawn(disc.id, origin, 1, 40);
    let params = DebrisParams {
        spread: Vec3::ZERO,
        throw: Vec3::new(1.0, -2.0, 0.0),
        tick_hz: 4,
        gravity: Vec3::ZERO,
        restitution: 0.5,
        rest_rule: RestRule::BounceCount { max_bounces: 1 },
        ..Default::default()
    };
    let floor = FlatFloor::default();
    let mut landed = false;
    loop {
        let sample = replay
            .piece_at(disc.id, 0, &params, &floor)
            .expect("floor replay");
        assert!(wreck.sync_replay_chunk(&mut world, 0, sample, Quaternion::IDENTITY));
        let Some(piece) = sample else { break };
        assert!(world.is_shape_alive(shape));
        assert_eq!(
            world.position(id).to_array().map(f32::to_bits),
            piece.position.to_array().map(f32::to_bits)
        );
        assert_eq!(world.linear_velocity(id), piece.velocity);
        if replay.tick() == 1 {
            // A quarter meter at -2 m/s reaches the plane after 1/8 s, moving x by 1/8 m.
            // The rest hook stops on that hit. Uniform half restitution leaves vx=1/2 and vy=1.
            assert_eq!(piece.landed, Some(1));
            assert_eq!(
                world.position(id).to_array().map(f32::to_bits),
                [0x4084_0000, 0, 0]
            );
            assert_eq!(
                world.linear_velocity(id).to_array().map(f32::to_bits),
                [0x3f00_0000, 0x3f80_0000, 0]
            );
        }
        landed |= piece.landed.is_some() && piece.velocity.y > 0.0;
        world.step(0.25);
        replay.advance(Mode::Strict);
    }
    assert!(landed);
    assert_eq!(replay.tick(), 2);
    assert!(!world.is_shape_alive(shape));
    let reused = world
        .create_body(&body(BodyType::Dynamic, Vec3::Y, 1.0))
        .expect("reuse");
    assert_eq!(id, reused);
    assert!(!wreck.sync_replay_chunk(&mut world, 0, None, Quaternion::IDENTITY));
    assert!(world.is_body_alive(reused));
}

#[test]
fn restored_pickups_pay_once_and_aliased_body_handles_are_rejected() {
    use regia_phys_core::state::{DetReader, DetState, DetWriter, restore, snapshot};
    use regia_phys_core::wreck::WreckPhase;
    let mut world = World::new(WorldDef::default());
    let source = world
        .create_body(&body(BodyType::Dynamic, Vec3::X, 1.0))
        .expect("vehicle body");
    let id = world.shape_id(source).expect("vehicle shape");
    let mut wreck = VehicleWreck::destroy(
        &mut world,
        id,
        &hull(3, Vec3::X),
        &[body(BodyType::Dynamic, Vec3::Y, 0.25)],
    )
    .expect("valid destruction");
    let mut writer = DetWriter::new();
    wreck.save(&mut writer);
    let mut bytes = writer.into_bytes().expect("encoded wreck");
    let WreckPhase::Solid(solid) = wreck.phase() else {
        panic!("expected solid wreck")
    };
    // The final handle is a u32 slot followed by a u16 generation.
    let chunk_slot = bytes.len() - 6;
    bytes[chunk_slot..chunk_slot + 4].copy_from_slice(&solid.index.to_le_bytes());
    assert!(
        VehicleWreck::load(&mut DetReader::new(&bytes, Default::default()).expect("valid length")).is_err()
    );

    assert!(wreck.make_pickup(&mut world));
    let (_, mut back): (_, VehicleWreck) =
        restore(&snapshot(&wreck, 1).expect("pickup snapshot")).expect("restored pickup");
    assert_eq!(
        collect_nearest(std::slice::from_mut(&mut back), Vec3::X, 0.0),
        Some(wreck.entity())
    );
    let (_, mut paid): (_, VehicleWreck) =
        restore(&snapshot(&back, 2).expect("paid snapshot")).expect("restored award");
    assert_eq!(
        collect_nearest(std::slice::from_mut(&mut paid), Vec3::X, 0.0),
        None
    );
}

#[test]
fn seam_death_keeps_each_surviving_controller_on_its_own_hull() {
    use regia_phys_core::Quaternion;
    use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
    use regia_phys_core::seam::{ControllerDef, Seam, SeamParams, StandIn};
    use regia_phys_core::state::{restore, snapshot};
    use regia_phys_core::types::ColliderShape;
    use std::sync::Arc;

    let model = |half: f32| {
        let mut points = Vec::new();
        for x in [-half, half] {
            for y in [-0.5, 0.5] {
                points.extend([-half, half].map(|z| [x, y, z]));
            }
        }
        let part = ConvexPart::from_points("body", &points, &HullParams::default()).expect("part");
        Arc::new(CollisionModel::from_parts(vec![part]).expect("model"))
    };
    let models = [model(1.0), model(2.0), model(3.0)];
    let mut seam = Seam::new(WorldDef::default(), SeamParams::default());
    let ids = [1, 2, 3].map(|i| hull(i, Vec3::ZERO).id);
    for (i, (entity, model)) in ids.into_iter().zip(&models).enumerate() {
        let def = ControllerDef {
            entity,
            position: Vec3::new(20.0 * i as f32, 1.0, 0.0),
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            shape: ColliderShape::Sphere { radius: model.radius },
            mass: 10.0,
            stand_in: StandIn::Kinematic,
        };
        seam.add_controller(&def).expect("controller");
        seam.set_controller_hull(entity, Some(model.clone()))
            .expect("hull");
    }
    seam.destroy_vehicle(&hull(1, Vec3::Y), &[])
        .expect("destroy first");
    for (id, model) in ids.iter().zip(&models).skip(1) {
        let kept = seam.controller_hull(*id).expect("a survivor keeps its hull");
        assert_eq!(kept.radius.to_bits(), model.radius.to_bits());
    }
    let (_, copy): (_, Seam) = restore(&snapshot(&seam, 1).expect("save")).expect("a live seam restores");
    assert_eq!(copy.state_hash(), seam.state_hash());
}
