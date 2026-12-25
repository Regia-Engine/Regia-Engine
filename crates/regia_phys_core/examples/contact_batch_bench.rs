// SPDX-License-Identifier: MPL-2.0
//! CPU contact-query comparison: 1k/10k queries against 2k bodies.
//! Run with `cargo run --release -p regia_phys_core --example contact_batch_bench`.
use regia_phys_core::linalg::Transform;
use regia_phys_core::query::contacts::{ContactBatch, ContactQuery, ContactScratch};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, EmptyStaticBackend, QueryFilter, UnifiedQueryWorld,
};
use regia_phys_core::{
    BodyDef, BodyType, Mode, Shape, ShapeDef, StateHash, TaskExecutor, Vec3, World, WorldDef,
};
use std::{hint::black_box, time::Instant};
struct Threads(usize);
impl TaskExecutor for Threads {
    fn max_concurrency(&self) -> usize {
        self.0
    }
    fn run_workers(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        std::thread::scope(|s| {
            for i in 1..n {
                s.spawn(move || f(i));
            }
            f(0);
        });
    }
}
#[expect(
    clippy::disallowed_methods,
    reason = "offline measurement reads the host clock and iteration count; neither feeds query geometry (ADR-16159)"
)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut world = World::new(WorldDef::default());
    for i in 0..2000 {
        world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new((i % 50) as f32 * 2.0, 0.0, (i / 50) as f32 * 2.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))?;
    }
    let hash = world.state_hash();
    let backend = BruteForceBodyBackend::new(&world);
    let q = UnifiedQueryWorld::new(&EmptyStaticBackend, &backend);
    let shape = Shape::sphere(Vec3::ZERO, 0.5);
    let iterations = std::env::args()
        .nth(1)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .max(1);
    for count in [1000, 10000] {
        let inputs: Vec<_> = (0..count)
            .map(|i| {
                ContactQuery::new(
                    &shape,
                    Transform {
                        p: Vec3::new((i % 50) as f32 * 2.0 + 0.75, 0.0, ((i / 50) % 40) as f32 * 2.0),
                        ..Transform::IDENTITY
                    },
                    QueryFilter::ALL,
                )
            })
            .collect();
        let mut batch = ContactBatch::default();
        let mut single = Vec::new();
        let mut scratch = ContactScratch::default();
        q.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut batch);
        for (i, input) in inputs.iter().enumerate() {
            q.overlap_contacts_into(input, Mode::Strict, &mut single, &mut scratch)?;
            assert_eq!(single, batch.query(i).ok_or("missing contact batch answer")??);
        }
        for workers in [0, 1, 2, 4, 8] {
            let started = Instant::now();
            let mut contacts = 0;
            for _ in 0..iterations {
                if workers == 0 {
                    for input in &inputs {
                        q.overlap_contacts_into(input, Mode::Strict, &mut single, &mut scratch)?;
                        contacts += black_box(single.len());
                    }
                } else {
                    if workers == 1 {
                        q.overlap_contacts_batch_into(&inputs, Mode::Strict, &mut batch);
                    } else {
                        q.overlap_contacts_batch_with_executor(
                            &inputs,
                            Mode::Strict,
                            &Threads(workers),
                            &mut batch,
                        );
                    }
                    contacts += black_box(batch.contacts().len());
                }
            }
            println!(
                "queries={count} bodies=2000 workers={workers} iterations={iterations} ms_per_tick={:.4} contacts_per_tick={}",
                started.elapsed().as_secs_f64() * 1000.0 / iterations as f64,
                contacts / iterations
            );
        }
    }
    assert_eq!(world.state_hash(), hash);
    Ok(())
}
