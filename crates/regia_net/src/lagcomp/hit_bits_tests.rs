// SPDX-License-Identifier: MPL-2.0
//! 2,000 entities over 64 ticks store exactly 4 bytes of hit bits each.

use regia_app::FixedTime;
use regia_ecs::prelude::*;
use regia_scene::transform::Transform;

use super::{
    HitShape, HitShapeKind, HitShapes, LagCompBits, PoseSource, history_report, install_lag_compensation,
    lagcomp_record,
};
use crate::model::{NetId, NetMode, NetTick};
use crate::runtime::{NetNode, ensure_resources};

const ENTITIES: u32 = 2_000;
const TICKS: u32 = 64;
/// 2,000 entities × 64 ticks × 4 bytes = 500 KiB.
const BYTES: usize = 512_000;

#[test]
fn hit_bits_are_four_bytes_per_entity_per_tick() {
    assert_eq!(BYTES, 500 * 1024);
    assert_eq!(BYTES, ENTITIES as usize * TICKS as usize * 4);

    let mut world = World::new();
    world.insert_resource(NetMode::DedicatedServer);
    let mut step = FixedTime::default();
    // 1,000 ms at 64 Hz keeps 64 ticks (capacity is that count plus two).
    step.hz = 64.0;
    world.insert_resource(step);
    ensure_resources(&mut world);
    install_lag_compensation(&mut world);

    let shape = HitShape::new(HitShapeKind::Sphere { radius: 0.5 }, "body");
    let spawn = |world: &mut World, id: u32, shape: HitShape| {
        world
            .spawn((
                NetId(id),
                Transform::IDENTITY,
                HitShapes {
                    shapes: vec![shape],
                    pose_source: PoseSource::Root,
                },
                LagCompBits(0xA5A5_A5A5),
            ))
            .id()
    };
    let first = spawn(&mut world, 1, shape.clone());
    for id in 2..=ENTITIES {
        spawn(&mut world, id, shape.clone());
    }

    for tick in 0..TICKS {
        world.resource_mut::<NetNode>().tick = NetTick(tick);
        lagcomp_record(&mut world);
    }

    let bytes = world.resource::<super::LagCompHistory>().hit_bits_bytes();
    assert_eq!(bytes, BYTES);
    let rows = history_report(&world, first).expect("history");
    assert_eq!(rows.len(), TICKS as usize);
    assert!(rows.iter().all(|row| row.bits == 0xA5A5_A5A5));
}
