// SPDX-License-Identifier: MPL-2.0
//! Single-thread step cost for 1,000 and 2,000 spheres falling into a pile on a plane. Ignored by
//! default; run with `cargo test --release -p regia_phys_core --test bench_spheres -- --ignored
//! --nocapture`.

use regia_phys_core::narrow::Sphere;
use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn scene(count: usize) -> World {
    let mut world = World::new(WorldDef::default());
    let plane = Shape::half_space(Vec3::Y, 0.0);
    if world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(plane)))
        .is_err()
    {
        return world;
    }
    // A 10 x 10 column grid, offset a little per layer so the pile tumbles.
    let mut k = 0;
    while k < count {
        let layer = k / 100;
        let i = (k % 100) / 10;
        let j = k % 10;
        let shift = if layer % 2 == 0 { 0.0 } else { 0.25 };
        let p = Vec3::new(
            i as f32 * 1.05 - 5.0 + shift,
            0.5 + layer as f32 * 1.05,
            j as f32 * 1.05 - 5.0 + shift,
        );
        let sphere = Shape::Sphere(Sphere {
            center: Vec3::ZERO,
            radius: 0.5,
        });
        if world
            .create_body(&BodyDef::new(BodyType::Dynamic, p, ShapeDef::new(sphere)))
            .is_err()
        {
            break;
        }
        k += 1;
    }
    world
}

#[expect(
    clippy::disallowed_methods,
    reason = "a wall-clock benchmark; the timing never feeds the simulation"
)]
fn time_steps(world: &mut World, steps: usize) -> f64 {
    let start = std::time::Instant::now();
    for _ in 0..steps {
        world.step(DT);
    }
    start.elapsed().as_secs_f64() * 1000.0 / steps as f64
}

#[test]
#[ignore = "benchmark: run in release with --ignored"]
fn sphere_pile_step_cost() {
    for count in [1000usize, 2000] {
        let mut world = scene(count);
        let falling = time_steps(&mut world, 120);
        let piled = time_steps(&mut world, 240);
        println!(
            "spheres {count}: {falling:.3} ms/step falling (steps 1-120), {piled:.3} ms/step piled (steps 121-360), {} touching contacts, {} awake",
            world.touching_contact_count(),
            world.awake_body_count()
        );
    }
}
