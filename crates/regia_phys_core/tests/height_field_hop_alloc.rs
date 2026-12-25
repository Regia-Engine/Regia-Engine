// SPDX-License-Identifier: MPL-2.0
//! Steady-state per-step allocation check for bodies that hop off a height field and land again.
//!
//! Each hop lifts a body's bounds clear of the field's, which ends its height-field contact; the
//! landing starts a new one that needs a triangle cache and a manifold list. Hops are staggered so
//! contacts end and start on many steps. After warm-up the step must not touch the heap on the
//! stepping thread: a new contact reuses the storage an ended one left behind. The world runs with
//! one worker, so the thread-local counter sees every allocation of the step.
//!
//! This test target opts out of the crate's `unsafe_code` deny for its counting allocator
//! (`docs/04-conventions.md` § 5).

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::linalg::Transform;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef,
};

struct Counting;

thread_local! {
    // `const`-initialized with no destructor so the allocator can increment it safely at any time.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "the pthread-backed TLS macro places this const initializer in a non-const helper"
        )
    )]
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

fn allocs() -> u64 {
    ALLOCS.with(Cell::get)
}

// SAFETY: every method forwards to `System` with the caller's arguments unchanged; the counter is a
// thread-local `Cell` that never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract, passed through unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: as for `alloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` through this allocator with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        // SAFETY: `ptr` came from `System` through this allocator with `layout`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const DT: f32 = 1.0 / 60.0;
const BODIES: usize = 20;
/// Launch speed: a 2.5 m apex and about 86 steps in the air, so the body's bounds clear the flat
/// field's by far.
const HOP_SPEED: f32 = 7.0;
/// Steps between two hops of one body: the flight plus time to settle on the ground.
const PERIOD: usize = 120;
/// Step offset between the hops of neighbouring bodies.
const STAGGER: usize = 7;
const WARM_UP: usize = 3 * PERIOD;
const MEASURED: usize = 6 * PERIOD;

/// 65 x 65 flat samples, 2 m apart, centred on the origin.
fn ground() -> Shape {
    let n = 65usize;
    Shape::height_field(
        HeightField::from_grid(
            HeightGrid::new(
                GridFrame {
                    origin: [-64.0, -64.0],
                    spacing: 2.0,
                    ..GridFrame::default()
                },
                HeightInterp::two_triangle(Diagonal::Rising),
                n,
                n,
                vec![0.0; n * n],
            )
            .expect("valid ground grid"),
        )
        .expect("valid ground field"),
    )
}

fn chassis_compound() -> Shape {
    Shape::compound(
        Compound::new(vec![
            CompoundChild::new(
                Shape::cuboid(1.4, 0.4, 1.0),
                Transform::new(Vec3::ZERO, Quaternion::IDENTITY),
            ),
            CompoundChild::new(
                Shape::cuboid(0.6, 0.3, 0.6),
                Transform::new(Vec3::new(0.0, 0.7, 0.0), Quaternion::IDENTITY),
            ),
        ])
        .expect("valid chassis compound"),
    )
}

/// A row of hulls 6 m apart; every fourth body is a two-box compound, so child contacts on the
/// field end and start too.
fn build(mode: Mode) -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        gravity: Vec3::new(0.0, -9.8, 0.0),
        enable_sleep: false,
        mode,
        ..WorldDef::default()
    });
    world.set_exec_config(ExecConfig {
        worker_count: 1,
        ..ExecConfig::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(ground()),
        ))
        .expect("ground body");
    let bodies = (0..BODIES)
        .map(|k| {
            let shape = if k.is_multiple_of(4) {
                chassis_compound()
            } else {
                Shape::cuboid(1.2, 0.5, 0.9)
            };
            let position = Vec3::new(-57.0 + k as f32 * 6.0, 0.6, 0.0);
            world
                .create_body(&BodyDef::new(BodyType::Dynamic, position, ShapeDef::new(shape)))
                .expect("hopping body")
        })
        .collect();
    (world, bodies)
}

/// Launch each body whose turn it is at `step`.
fn hop(world: &mut World, bodies: &[BodyId], step: usize) {
    for (k, &id) in bodies.iter().enumerate() {
        if (step + k * STAGGER).is_multiple_of(PERIOD) {
            world.set_linear_velocity(id, Vec3::new(0.0, HOP_SPEED, 0.0));
        }
    }
}

/// Total allocations, the `(step, count)` of each allocating step, and the number of steps on which
/// the live contact count fell and rose.
fn measure(mode: Mode) -> (u64, Vec<(usize, u64)>, usize, usize) {
    let (mut world, bodies) = build(mode);
    for step in 0..WARM_UP {
        hop(&mut world, &bodies, step);
        world.step(DT);
    }
    let mut total = 0;
    let mut steps = Vec::new();
    let (mut ended, mut started) = (0, 0);
    let mut contacts = world.contact_count();
    for step in 0..MEASURED {
        hop(&mut world, &bodies, WARM_UP + step);
        let before = allocs();
        world.step(DT);
        let n = allocs() - before;
        if n > 0 {
            total += n;
            steps.push((WARM_UP + step, n));
        }
        let now = world.contact_count();
        if now < contacts {
            ended += 1;
        } else if now > contacts {
            started += 1;
        }
        contacts = now;
    }
    (total, steps, ended, started)
}

#[test]
fn height_field_contacts_that_end_and_start_again_do_not_allocate() {
    for mode in [Mode::Strict, Mode::Fast] {
        let (total, steps, ended, started) = measure(mode);
        assert!(
            ended >= 6 * BODIES / 2 && started >= 6 * BODIES / 2,
            "{mode:?}: height-field contacts must end and start throughout the run \
             (fell on {ended} steps, rose on {started})"
        );
        assert_eq!(
            total,
            0,
            "{mode:?}: {} of {MEASURED} steps allocated, first (step, count): {:?}",
            steps.len(),
            &steps[..steps.len().min(12)]
        );
    }
}
