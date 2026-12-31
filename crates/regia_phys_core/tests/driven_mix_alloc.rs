// SPDX-License-Identifier: MPL-2.0
//! Steady-state per-step allocation check for a driven mix of hulls and two-box compounds on a
//! flat height field, with one row fast enough for continuous collision.
//!
//! Rows of bodies drive in opposite directions past each other and reverse on a fixed period, so
//! broadphase pairs begin and end every few steps, height-field contacts move across the same
//! triangles every period, compound pairs are re-filtered each step and the continuous-collision
//! pass runs every step. After warm-up the step must not touch the heap on the stepping thread. The
//! world runs with one worker, so the thread-local counter sees every allocation of the step.
//!
//! The ground is flat so bodies stay on it: a body whose bounds leave the height field's ends its
//! contact, and the contact made on landing builds its triangle cache from empty.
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
const COLUMNS: usize = 10;
const ROWS: usize = 20;
const SPEED: f32 = 6.0;
/// Fast-row speed: half a meter per step, more than half the smallest body extent.
const FAST_SPEED: f32 = 30.0;
/// Steps between direction reversals; the fast row covers 60 m per half period, inside the ground.
const HALF_PERIOD: usize = 120;
const WARM_UP: usize = 4 * HALF_PERIOD;
const MEASURED: usize = 10 * HALF_PERIOD;

/// 129 x 129 flat samples, 2 m apart, centred on the origin.
fn ground() -> Shape {
    let n = 129usize;
    let samples = vec![0.0; n * n];
    Shape::height_field(
        HeightField::from_grid(
            HeightGrid::new(
                GridFrame {
                    origin: [-128.0, -128.0],
                    spacing: 2.0,
                    ..GridFrame::default()
                },
                HeightInterp::two_triangle(Diagonal::Rising),
                n,
                n,
                samples,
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
                Shape::cuboid(2.0, 0.4, 1.2),
                Transform::new(Vec3::ZERO, Quaternion::IDENTITY),
            ),
            CompoundChild::new(
                Shape::cuboid(0.8, 0.4, 0.8),
                Transform::new(Vec3::new(0.0, 0.8, 0.0), Quaternion::IDENTITY),
            ),
        ])
        .expect("valid chassis compound"),
    )
}

/// Ten columns by twenty rows; every fifth body is a compound. Rows sit 2.5 m apart, so bodies on
/// neighbouring rows pass alongside each other with overlapping bounds. A separate fast row of
/// hulls drives 10 m from the others.
fn build(mode: Mode) -> (World, Vec<(BodyId, f32)>) {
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
    let mut driven = Vec::with_capacity(COLUMNS * ROWS);
    for row in 0..ROWS {
        let direction = if row.is_multiple_of(2) { SPEED } else { -SPEED };
        for column in 0..COLUMNS {
            let shape = if (row * COLUMNS + column).is_multiple_of(5) {
                chassis_compound()
            } else {
                Shape::cuboid(2.0, 0.5, 1.2)
            };
            let position = Vec3::new(-40.0 + column as f32 * 8.0, 1.2, -25.0 + row as f32 * 2.5);
            let id = world
                .create_body(&BodyDef::new(BodyType::Dynamic, position, ShapeDef::new(shape)))
                .expect("driven body");
            driven.push((id, direction));
        }
    }
    for column in 0..COLUMNS {
        let position = Vec3::new(-40.0 + column as f32 * 8.0, 1.2, 35.0);
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                position,
                ShapeDef::new(Shape::cuboid(2.0, 0.5, 1.2)),
            ))
            .expect("fast body");
        driven.push((id, FAST_SPEED));
    }
    (world, driven)
}

/// Set each body's horizontal velocity, reversing every [`HALF_PERIOD`] steps.
fn drive(world: &mut World, driven: &[(BodyId, f32)], step: usize) {
    let sign = if (step / HALF_PERIOD).is_multiple_of(2) {
        1.0
    } else {
        -1.0
    };
    for &(id, speed) in driven {
        let v = world.linear_velocity(id);
        world.set_linear_velocity(id, Vec3::new(sign * speed, v.y, 0.0));
    }
}

/// Total allocations, the `(step, count)` of each allocating step, and the number of steps with a
/// fast body.
fn measure(mode: Mode) -> (u64, Vec<(usize, u64)>, usize) {
    let (mut world, driven) = build(mode);
    for step in 0..WARM_UP {
        drive(&mut world, &driven, step);
        world.step(DT);
    }
    let mut total = 0;
    let mut steps = Vec::new();
    let mut fast_steps = 0;
    for step in 0..MEASURED {
        drive(&mut world, &driven, WARM_UP + step);
        let before = allocs();
        world.step(DT);
        let n = allocs() - before;
        if n > 0 {
            total += n;
            steps.push((WARM_UP + step, n));
        }
        if world.fast_body_count() > 0 {
            fast_steps += 1;
        }
    }
    (total, steps, fast_steps)
}

#[test]
fn driven_hull_and_compound_mix_has_zero_steady_allocations() {
    for mode in [Mode::Strict, Mode::Fast] {
        let (total, steps, fast_steps) = measure(mode);
        assert_eq!(
            fast_steps, MEASURED,
            "{mode:?}: every measured step must run the continuous pass"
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
