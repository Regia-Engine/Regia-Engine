// SPDX-License-Identifier: MPL-2.0
//! Spec 143 § 4.2: 100 kit entities take zero heap allocations per fixed step in steady state over
//! 300 steps, counted with a counting allocator and no wall clock. The steady steps are not idle:
//! movers walk and fall onto the floor plane, triggers hold occupants and scan candidates, touch
//! damage scans every pair, pickups wait for collectors, a countdown ticks on the `game` board and
//! the trigger graphs tick. Steady state means no kit event fires in the measured window (each
//! delivered event owns its name, one allocation, ADR-15326).
//!
//! The wall-clock number is the `#[ignore]`d microbenchmark at the end, run by hand in release.
//!
//! Its own test binary: it installs a counting global allocator.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_ai::{AiPlugin, BtTaskRegistry, LogicGraph, LogicGraphDef, LogicGraphStatus, LogicInbox};
use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_ecs::ecs::schedule::{Schedule, ScheduleLabel, Schedules, SingleThreadedExecutor};
use regia_ecs::ecs::world::World;
use regia_kit::{
    KitCountdowns, KitDamageOnTouch, KitFilter, KitHealth, KitHitbox, KitInventory, KitMoveInput, KitMover3d,
    KitPickup, KitPlugin, KitSettings, KitShape, KitTrigger,
};
use regia_scene::Transform;

struct Counting;

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator; only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

/// Entities per category; four categories make the 100 kit entities.
const PER_KIND: usize = 25;
const WARM_UP_STEPS: usize = 200;
const MEASURED_STEPS: usize = 300;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    enable_fixed_step(&mut app, 60.0);
    app.add_plugins((AiPlugin, KitPlugin));
    app.update();
    let label = FixedUpdate.intern();
    if let Some(schedule) = app.world_mut().resource_mut::<Schedules>().get_mut(label) {
        schedule.set_executor(SingleThreadedExecutor::new());
    }
    app
}

fn at(x: f32, y: f32, z: f32) -> Transform {
    Transform {
        translation: Vec3::new(x, y, z),
        ..Transform::IDENTITY
    }
}

/// The 100-entity scene; returns the trigger entities (their graphs are checked after the run).
/// Without `graphs` the triggers carry no logic graph, so a step costs only the kit's systems and
/// the empty schedule around them.
fn spawn_scene(app: &mut App, graphs: bool) -> Vec<Entity> {
    app.world_mut().insert_resource(KitSettings {
        ground_plane: Some(0.0),
        fell_out_y: -50.0,
    });
    let text = r#"(format_version: 3, rules: [
        (name: "in", event: EntityEvent("trigger_enter"), actions: [
            (task: "logic::SetBlackboard", set: { "key": Literal(String("who")), "value": BbRef("event/other") }),
            (task: "kit::AddScore", set: { "amount": Literal(Int(1)) }),
        ]),
        (name: "out", event: EntityEvent("trigger_exit"), actions: [
            (task: "kit::AddScore", set: { "amount": Literal(Int(-1)) }),
        ]),
    ])"#;
    let def = LogicGraphDef::from_ron(text).expect("definition");
    let mut triggers = Vec::with_capacity(PER_KIND);
    for i in 0..PER_KIND {
        let x = i as f32 * 6.0;
        // A mover walking forward (-Z) along a strip far from everything else, dropping onto the
        // floor first.
        app.world_mut().spawn((
            at(x, 3.0, 200.0),
            KitMover3d::default(),
            KitMoveInput {
                axis: Vec2::new(0.0, 1.0),
                jump: false,
            },
            KitHitbox {
                shape: KitShape::Sphere { radius: 0.5 },
            },
            KitDamageOnTouch { amount: 5.0, team: 0 },
        ));
        // A trigger with a graph and an occupant standing inside it.
        let trigger = app
            .world_mut()
            .spawn((
                at(x, 0.0, 0.0),
                KitTrigger::new(KitShape::Sphere { radius: 1.0 }, KitFilter::Team(0)),
            ))
            .id();
        if graphs {
            let graph = LogicGraph::compile(&def, app.world().resource::<BtTaskRegistry>()).expect("graph");
            app.world_mut()
                .entity_mut(trigger)
                .insert((graph, LogicInbox::default()));
        }
        triggers.push(trigger);
        app.world_mut().spawn((
            at(x + 0.2, 0.0, 0.0),
            KitHealth::new(100.0),
            KitInventory::default(),
            KitHitbox {
                shape: KitShape::Sphere { radius: 0.4 },
            },
        ));
        // A pickup nobody reaches.
        app.world_mut()
            .spawn((at(x, 0.5, -100.0), KitPickup::new("coin", 1)));
    }
    regia_kit::api::start_countdown(app.world_mut(), triggers[0], "round", 10_000.0);
    triggers
}

/// What the executor allocates by itself in one run of `label` (see
/// `regia_ai/tests/logic_graph_alloc.rs`).
fn executor_allocations(app: &App, label: impl ScheduleLabel) -> usize {
    fn no_op() {}
    let systems = app
        .world()
        .resource::<Schedules>()
        .get(label.intern())
        .map_or(0, Schedule::systems_len);
    let mut schedule = Schedule::default();
    schedule.set_executor(SingleThreadedExecutor::new());
    for _ in 0..systems {
        schedule.add_systems(no_op);
    }
    let mut world = World::new();
    schedule.run(&mut world);
    let spent = (0..3)
        .map(|_| {
            let before = allocations();
            schedule.run(&mut world);
            allocations() - before
        })
        .min()
        .unwrap_or(0);
    assert!(spent <= systems, "{spent} allocations by {systems} no-op systems");
    spent
}

#[test]
fn kit_steady_state_no_alloc() {
    let mut app = app();
    let triggers = spawn_scene(&mut app, true);
    for _ in 0..WARM_UP_STEPS {
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().clear_trackers();
    }
    let score_before = app.world().resource::<regia_kit::KitGameState>().score;
    assert_eq!(
        score_before, PER_KIND as i64,
        "every trigger saw its occupant enter once"
    );
    let executor = executor_allocations(&app, FixedUpdate);
    let mut spent = [0; MEASURED_STEPS];
    for count in &mut spent {
        let before = allocations();
        app.world_mut().run_schedule(FixedUpdate);
        *count = (allocations() - before).abs_diff(executor);
        app.world_mut().clear_trackers();
    }
    let total: usize = spent.iter().sum();
    if total > 0 {
        let at: Vec<(usize, usize)> = spent
            .iter()
            .copied()
            .enumerate()
            .filter(|t| t.1 > 0)
            .take(20)
            .collect();
        eprintln!("{total} allocations in {MEASURED_STEPS} steps; first steps: {at:?}");
    }
    assert_eq!(total, 0, "kit steady state allocates");

    // The steps did the work: graphs ticked, occupants stayed, the countdown ran, movers walked.
    let steps = (WARM_UP_STEPS + MEASURED_STEPS) as u64;
    for &t in &triggers {
        let status = app.world().get::<LogicGraphStatus>(t).expect("status");
        assert_eq!(status.ticks, steps);
        assert_eq!(app.world().get::<KitTrigger>(t).map(|k| k.inside.len()), Some(1));
    }
    assert_eq!(
        app.world().resource::<regia_kit::KitGameState>().score,
        score_before
    );
    let left = app
        .world()
        .resource::<KitCountdowns>()
        .running
        .first()
        .map(|c| c.remaining);
    assert!(
        left.is_some_and(|r| r < 10_000.0 - 8.0),
        "countdown ticked: {left:?}"
    );
    let mut movers = app.world_mut().query::<(&Transform, &KitMover3d)>();
    for (t, m) in movers.iter(app.world()) {
        assert!(
            m.grounded && t.translation.z < 190.0,
            "mover walked on the floor: {t:?}"
        );
    }
}

/// Wall-clock cost of one fixed step with 100 kit entities and no logic graphs, an upper bound of
/// the kit systems' cost (p50/p99 over 2,000 steps). Run
/// by hand: `cargo test --release -p regia_kit --test kit_alloc -- --ignored --nocapture`.
#[test]
#[ignore = "wall-clock microbenchmark; run by hand"]
fn kit_step_bench_100_entities() {
    let mut app = app();
    spawn_scene(&mut app, false);
    for _ in 0..WARM_UP_STEPS {
        app.world_mut().run_schedule(FixedUpdate);
        app.world_mut().clear_trackers();
    }
    let mut samples: Vec<f64> = Vec::with_capacity(2_000);
    for _ in 0..2_000 {
        let t = std::time::Instant::now();
        app.world_mut().run_schedule(FixedUpdate);
        samples.push(t.elapsed().as_secs_f64() * 1e3);
        app.world_mut().clear_trackers();
    }
    samples.sort_by(f64::total_cmp);
    let p = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    println!(
        "FixedUpdate with 100 kit entities, no graphs: p50 {:.4} ms, p99 {:.4} ms",
        p(0.5),
        p(0.99)
    );
}
