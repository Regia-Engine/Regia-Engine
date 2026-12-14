// SPDX-License-Identifier: MPL-2.0
//! Allocation checks for solver scheduling inspection and stable priority bands.

use regia_phys_core::solver::schedule::SubstepMultiplier;
use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[test]
fn island_multiplier_inspection_does_not_allocate() {
    let mut world = World::new(WorldDef::default());
    let mut bodies = Vec::new();
    for i in 0..128 {
        let body = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32 * 4.0, 1.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("independent body");
        world
            .set_body_substep_multiplier(body, SubstepMultiplier::Four)
            .expect("request");
        bodies.push(body);
    }
    let (sum, counted) = alloc_counter::measure(|| {
        bodies
            .iter()
            .map(|&body| {
                world
                    .island_substep_multiplier(body)
                    .expect("live island")
                    .factor()
            })
            .sum::<usize>()
    });
    assert_eq!(sum, 128 * 4);
    assert_eq!(counted.allocs, 0, "island inspection allocates: {counted:?}");
}

fn contact_scene(bands: bool) -> World {
    contact_scene_with(bands, SubstepMultiplier::One)
}

fn contact_scene_with(bands: bool, multiplier: SubstepMultiplier) -> World {
    let mut world = World::new(WorldDef::default());
    let floor = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("floor");
    for i in 0..8 {
        let body = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32 * 4.0, 0.49, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("contact body");
        if i % 2 == 1 {
            world
                .set_body_substep_multiplier(body, multiplier)
                .expect("substep request");
        }
        if bands {
            world
                .set_contact_priority(floor, body, (i % 4) as u8)
                .expect("priority");
        }
    }
    for _ in 0..3 {
        world.step(0.0);
    }
    world
}

#[test]
fn stable_priority_bands_add_no_recolor_allocations() {
    let mut plain = contact_scene(false);
    let mut banded = contact_scene(true);
    assert_eq!(banded.solver_schedule_stats().constraints_by_priority, [2; 4]);
    for _ in 0..4 {
        let (_, baseline) = alloc_counter::measure(|| plain.step(0.0));
        let (_, scheduled) = alloc_counter::measure(|| banded.step(0.0));
        assert_eq!(
            scheduled.allocs, baseline.allocs,
            "recoloring stable constraints adds allocations: plain={baseline:?}, banded={scheduled:?}"
        );
        banded.validate().expect("band graph");
    }
}

#[test]
fn substep_batches_reuse_solver_buffers() {
    let mut uniform = contact_scene(false);
    let mut mixed = contact_scene_with(false, SubstepMultiplier::Two);
    assert_eq!(
        mixed.solver_schedule_stats().constraints_by_priority,
        uniform.solver_schedule_stats().constraints_by_priority
    );
    for _ in 0..4 {
        let (_, baseline) = alloc_counter::measure(|| uniform.step(0.0));
        let (_, batched) = alloc_counter::measure(|| mixed.step(0.0));
        assert_eq!(
            batched.allocs, baseline.allocs,
            "a second substep batch adds allocations: uniform={baseline:?}, batched={batched:?}"
        );
        mixed.validate().expect("batched graph");
    }
}
