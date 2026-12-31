// SPDX-License-Identifier: MPL-2.0
//! The default Fast entry point calls the registered executor only for work it splits.

#![cfg(feature = "parallel")]

use std::sync::atomic::{AtomicUsize, Ordering};

use regia_phys_core::{
    BodyDef, BodyType, ExecConfig, Mode, SerialExecutor, Shape, ShapeDef, TaskExecutor, Vec3, World, WorldDef,
};

/// Counts every call; runs the work inline.
struct CountingExecutor(AtomicUsize);

impl TaskExecutor for CountingExecutor {
    fn max_concurrency(&self) -> usize {
        self.0.fetch_add(1, Ordering::SeqCst);
        16
    }

    fn run_workers(&self, worker_count: usize, f: &(dyn Fn(usize) + Sync)) {
        self.0.fetch_add(1, Ordering::SeqCst);
        SerialExecutor.run_workers(worker_count, f);
    }
}

static POOL: CountingExecutor = CountingExecutor(AtomicUsize::new(0));

#[test]
fn serial_work_never_calls_the_registered_executor() -> Result<(), regia_phys_core::BodyError> {
    assert!(regia_phys_core::set_default_executor(&POOL));
    assert!(
        !regia_phys_core::set_default_executor(&SerialExecutor),
        "the first registration stays for the life of the process"
    );
    let mut world = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        worker_count: 16,
        ..ExecConfig::default()
    });
    world.step(1.0 / 60.0);
    assert_eq!(POOL.0.load(Ordering::SeqCst), 0);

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
    assert_eq!(POOL.0.load(Ordering::SeqCst), 0);
    Ok(())
}
