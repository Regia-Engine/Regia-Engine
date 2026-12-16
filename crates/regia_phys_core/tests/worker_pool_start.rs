// SPDX-License-Identifier: MPL-2.0
//! First-step worker-pool initialization through the default Fast entry point.

#![cfg(feature = "parallel")]

use bevy_tasks::ComputeTaskPool;
use regia_phys_core::{BodyDef, BodyType, ExecConfig, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

#[test]
fn serial_work_leaves_the_default_pool_uninitialized() -> Result<(), regia_phys_core::BodyError> {
    assert!(ComputeTaskPool::try_get().is_none());
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        worker_count: 16,
        ..ExecConfig::default()
    });
    world.step(1.0 / 60.0);
    assert!(ComputeTaskPool::try_get().is_none());

    world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    ))?;
    for z in 0..64 {
        for x in 0..65 {
            world.create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(2.0 * x as f32, 0.49, 2.0 * z as f32),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            ))?;
        }
    }
    // A zero-time step visits collision candidates without solving their constraints.
    world.set_pre_solve(Some(|_, _, _, _| true));
    world.step(0.0);
    assert_eq!(world.touching_contact_count(), 65 * 64);
    assert!(ComputeTaskPool::try_get().is_none());
    Ok(())
}
