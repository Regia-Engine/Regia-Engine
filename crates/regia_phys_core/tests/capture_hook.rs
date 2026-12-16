// SPDX-License-Identifier: MPL-2.0
//! The per-step capture hook (ADR-14718, spec 15 "Capture hook"):
//!
//! - `off_is_free`: a world whose observer was attached and detached steps a 50-body pile for 600
//!   steps with exactly the allocations of a world that never had one;
//! - `on_step_called_per_step`: frames of 2, 0 and 4 steps give 6 calls, with increasing step
//!   numbers and the frame-relative step index;
//! - `channels_respected`: an observer that asks for BODIES only never gets the other channels;
//! - `shapes_keyed`: shapes are reported on the first step and again only after a shape edit;
//! - `solver_substep_capture`: an observer that asks for sub-steps is called once per solver
//!   sub-step, numbered `0..substeps`, before the step call, and the last sub-step's poses are the
//!   step's poses;
//! - `queries_and_characters`: a ray cast and a character move reach the observer with their
//!   inputs, filter and hits only when QUERIES and CHARACTERS are on;
//! - `strict_hash_unchanged_by_capture`: in `Mode::Strict` the state hash with an all-channels,
//!   sub-step observer equals the hash without one after every one of 600 steps;
//! - `user_draws_reach_the_next_step`: USER draws queue for the next step and are dropped when USER
//!   is off.
//!
//! This test target opts out of the crate's `unsafe_code` deny for its counting allocator
//! (docs/04-conventions.md § 5).

#![allow(clippy::unwrap_used, clippy::expect_used, unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{Arc, Mutex};

use regia_phys_core::capture::{
    CaptureChannels, CharacterMoveRecord, QueryKind, StepInfo, StepObserver, StepView, UserDraw, UserShape,
};
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody};
use regia_phys_core::motion::{MoverShape, SweptSlide, SweptSlideParams};
use regia_phys_core::query::unified::{
    BruteForceBodyBackend, QueryFilter, RayInput, StaticScene, UnifiedQueryWorld,
};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Material, Mode, Shape, ShapeDef, StateHash, Vec3, World, WorldDef,
};

// ----- a per-thread counting allocator -----

struct Counting;

thread_local! {
    // `const`-initialized with no destructor, so the allocator can read it at any time on any thread.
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

// ----- scenes -----

const DT: f32 = 1.0 / 60.0;

fn world(mode: Mode, substeps: usize) -> World {
    World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps,
        ..WorldDef::default()
    })
}

fn ground(world: &mut World) -> BodyId {
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::new(0.0, 1.0, 0.0), 0.0)),
        ))
        .unwrap()
}

/// A ground and a 50-body pile of alternating spheres and boxes that settles into contact.
fn pile(mode: Mode, substeps: usize) -> (World, Vec<BodyId>) {
    let mut w = world(mode, substeps);
    let mut ids = vec![ground(&mut w)];
    for i in 0..50u32 {
        let x = (i % 5) as f32 * 0.9 - 1.8 + (i / 25) as f32 * 0.2;
        let z = ((i / 5) % 5) as f32 * 0.9 - 1.8;
        let y = 0.6 + (i / 25) as f32 * 1.1 + (i % 3) as f32 * 0.05;
        let shape = if i % 2 == 0 {
            Shape::sphere(Vec3::ZERO, 0.4)
        } else {
            Shape::cuboid(0.35, 0.35, 0.35)
        };
        let id = w
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, y, z),
                ShapeDef::new(shape),
            ))
            .unwrap();
        ids.push(id);
    }
    (w, ids)
}

// ----- a recording observer -----

#[derive(Clone, Debug, PartialEq)]
struct Call {
    step: u64,
    frame_step: u32,
    substep: Option<u32>,
    dt: f32,
    bodies: usize,
    contacts: Option<usize>,
    shapes_changed: Option<Vec<u64>>,
    positions: Vec<[f32; 3]>,
    user: Option<Vec<UserDraw>>,
}

/// One recorded query: kind, origin, translation, filter mask and the (body, point) hits.
type QueryEntry = (QueryKind, [f32; 3], [f32; 3], u64, Vec<(u64, [f32; 3])>);

#[derive(Default, Debug)]
struct Log {
    calls: Vec<Call>,
    queries: Vec<QueryEntry>,
    moves: Vec<CharacterMoveRecord>,
}

struct Recorder {
    channels: CaptureChannels,
    substeps: bool,
    log: Arc<Mutex<Log>>,
}

impl Recorder {
    fn new(channels: CaptureChannels, substeps: bool) -> (Box<Self>, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        (
            Box::new(Self {
                channels,
                substeps,
                log: Arc::clone(&log),
            }),
            log,
        )
    }
}

impl StepObserver for Recorder {
    fn channels(&self) -> CaptureChannels {
        self.channels
    }

    fn solver_substeps(&self) -> bool {
        self.substeps
    }

    fn on_step(&mut self, info: &StepInfo, view: &StepView<'_>) {
        let mut positions = Vec::new();
        let bodies = view.bodies().map_or(0, |b| {
            b.for_each(|r| positions.push(r.position));
            b.count()
        });
        let shapes_changed = view.shapes().map(|s| {
            let mut ids = Vec::new();
            s.changed_since(info.step, |r| ids.push(r.body));
            ids
        });
        // Walk every enabled channel so an all-channels run reads everything the world exposes.
        let contacts = view.contacts().map(|c| {
            c.for_each(|r| {
                assert!(r.points().len() <= 4);
                for p in r.points() {
                    assert!(p.depth.is_finite() && p.normal_impulse.is_finite());
                }
            });
            c.count()
        });
        if let Some(j) = view.joints() {
            j.for_each(|r| assert!(r.error.is_finite()));
        }
        if let Some(p) = view.proxies() {
            p.for_each(|r| assert!(r.min[0] <= r.max[0]));
        }
        let user = view.user().map(<[UserDraw]>::to_vec);
        self.log.lock().unwrap().calls.push(Call {
            step: info.step,
            frame_step: info.frame_step,
            substep: info.solver_substep,
            dt: info.dt,
            bodies,
            contacts,
            shapes_changed,
            positions,
            user,
        });
    }

    fn on_query(&mut self, q: &regia_phys_core::capture::QueryRecord<'_>) {
        let hits = q.hits.iter().map(|h| (h.id, h.point)).collect();
        self.log
            .lock()
            .unwrap()
            .queries
            .push((q.kind, q.origin, q.translation, q.filter.mask, hits));
    }

    fn on_character_move(&mut self, record: &CharacterMoveRecord) {
        self.log.lock().unwrap().moves.push(*record);
    }
}

/// Panics on any channel but BODIES.
struct BodiesOnly {
    calls: Arc<Mutex<u32>>,
}

impl StepObserver for BodiesOnly {
    fn channels(&self) -> CaptureChannels {
        CaptureChannels::BODIES
    }

    fn on_step(&mut self, _info: &StepInfo, view: &StepView<'_>) {
        assert_eq!(view.channels(), CaptureChannels::BODIES);
        assert!(view.bodies().is_some_and(|b| b.count() == 51));
        assert!(
            view.contacts().is_none(),
            "the contact view was handed out with CONTACTS off"
        );
        assert!(
            view.shapes().is_none(),
            "the shape view was handed out with SHAPES off"
        );
        assert!(
            view.joints().is_none(),
            "the joint view was handed out with JOINTS off"
        );
        assert!(
            view.proxies().is_none(),
            "the proxy view was handed out with BROADPHASE off"
        );
        assert!(
            view.user().is_none(),
            "the user draws were handed out with USER off"
        );
        *self.calls.lock().unwrap() += 1;
    }

    fn on_query(&mut self, _query: &regia_phys_core::capture::QueryRecord<'_>) {
        panic!("a query reached an observer with QUERIES off");
    }

    fn on_character_move(&mut self, _record: &CharacterMoveRecord) {
        panic!("a character move reached an observer with CHARACTERS off");
    }
}

// ----- tests -----

#[test]
fn off_is_free() {
    let (mut never, _) = pile(Mode::Strict, 4);
    let (mut detached, _) = pile(Mode::Strict, 4);
    let (rec, _log) = Recorder::new(CaptureChannels::ALL, true);
    detached.set_observer(Some(rec));
    assert!(detached.has_observer());
    assert!(detached.take_observer().is_some());
    assert!(!detached.has_observer());
    assert_eq!(detached.capture_channels(), CaptureChannels::NONE);

    // Warm both worlds the same way so first-step growth is outside the measured window.
    never.step(DT);
    detached.step(DT);

    let before = allocs();
    for _ in 0..600 {
        never.step(DT);
    }
    let never_allocs = allocs() - before;

    let before = allocs();
    for _ in 0..600 {
        detached.begin_frame();
        detached.step(DT);
    }
    let detached_allocs = allocs() - before;

    println!(
        "600 steps, 50-body pile: {never_allocs} allocations without an observer, {detached_allocs} detached"
    );
    assert_eq!(
        never_allocs, detached_allocs,
        "an absent observer must cost no allocation"
    );
    assert_eq!(never.state_hash(), detached.state_hash());
}

#[test]
fn on_step_called_per_step() {
    let (mut w, _) = pile(Mode::Strict, 4);
    let (rec, log) = Recorder::new(CaptureChannels::BODIES, false);
    w.set_observer(Some(rec));
    for steps in [2u32, 0, 4] {
        w.begin_frame();
        for _ in 0..steps {
            w.step(DT);
        }
    }
    let log = log.lock().unwrap();
    let got: Vec<(u64, u32)> = log.calls.iter().map(|c| (c.step, c.frame_step)).collect();
    assert_eq!(got, vec![(1, 0), (2, 1), (3, 0), (4, 1), (5, 2), (6, 3)]);
    for c in &log.calls {
        assert_eq!(c.substep, None);
        assert_eq!(c.dt, DT);
        assert_eq!(c.bodies, 51);
        assert_eq!(c.contacts, None);
    }
}

#[test]
fn channels_respected() {
    let (mut w, _) = pile(Mode::Strict, 4);
    let calls = Arc::new(Mutex::new(0u32));
    w.set_observer(Some(Box::new(BodiesOnly {
        calls: Arc::clone(&calls),
    })));
    assert_eq!(w.capture_channels(), CaptureChannels::BODIES);
    for _ in 0..30 {
        w.step(DT);
    }
    // Queries and character moves are filtered out before the observer is reached.
    let statics = StaticScene::new();
    let bodies = BruteForceBodyBackend::new(&w);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);
    let hits = uworld.ray_cast_all(
        RayInput {
            origin: Vec3::new(0.0, 10.0, 0.0),
            translation: Vec3::new(0.0, -20.0, 0.0),
            max_fraction: 1.0,
        },
        &QueryFilter::ALL,
        Mode::Strict,
    );
    assert!(!hits.is_empty());
    let set = floor_set();
    let mover_world = set.mover_world();
    let mut mover = SweptSlide::new(
        SweptSlideParams::REGIA,
        MoverShape::upright_capsule(0.5, 0.4),
        &mover_world,
    );
    mover.set_capture(Some(&w), 9);
    let _ = mover.move_shape(
        Vec3::new(0.0, 0.95, 0.0),
        Vec3::new(3.0, 0.0, 0.0),
        Vec3::new(0.05, 0.95, 0.0),
    );
    assert_eq!(*calls.lock().unwrap(), 30);
}

#[test]
fn shapes_keyed() {
    let (mut w, ids) = pile(Mode::Strict, 4);
    let (rec, log) = Recorder::new(CaptureChannels::BODIES | CaptureChannels::SHAPES, false);
    w.set_observer(Some(rec));
    for _ in 0..3 {
        w.step(DT);
    }
    let edited = ids[7];
    w.set_body_material(
        edited,
        Material {
            friction: 0.1,
            ..Material::default()
        },
    );
    w.step(DT);
    w.step(DT);
    let added = w
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 6.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.3)),
        ))
        .unwrap();
    w.step(DT);

    let log = log.lock().unwrap();
    let changed: Vec<Vec<u64>> = log
        .calls
        .iter()
        .map(|c| c.shapes_changed.clone().unwrap())
        .collect();
    let all: Vec<u64> = ids.iter().map(|id| id.index() as u64).collect();
    assert_eq!(changed[0], all, "every shape is reported on the first step");
    assert!(changed[1].is_empty() && changed[2].is_empty());
    assert_eq!(
        changed[3],
        vec![edited.index() as u64],
        "only the edited shape again"
    );
    assert!(changed[4].is_empty());
    assert_eq!(
        changed[5],
        vec![added.index() as u64],
        "a new body's shape on its first step"
    );
}

#[test]
fn solver_substep_capture() {
    const SUBSTEPS: usize = 4;
    let (mut w, _) = pile(Mode::Strict, SUBSTEPS);
    let (rec, log) = Recorder::new(CaptureChannels::BODIES | CaptureChannels::CONTACTS, true);
    w.set_observer(Some(rec));
    // Long enough for the pile to land, so the last step call carries contacts.
    const STEPS: usize = 30;
    for _ in 0..STEPS {
        w.begin_frame();
        w.step(DT);
    }
    let log = log.lock().unwrap();
    assert_eq!(log.calls.len(), STEPS * (SUBSTEPS + 1));
    for (step, calls) in log.calls.chunks(SUBSTEPS + 1).enumerate() {
        let step = step as u64 + 1;
        let (subs, last) = calls.split_at(SUBSTEPS);
        for (k, c) in subs.iter().enumerate() {
            assert_eq!(c.substep, Some(k as u32));
            assert_eq!(c.step, step);
            assert_eq!(c.frame_step, 0);
            assert_eq!(c.bodies, 51);
            // Sub-step views carry bodies only; contacts come with the step call.
            assert_eq!(c.contacts, None);
        }
        let end = &last[0];
        assert_eq!(end.substep, None);
        assert_eq!(end.step, step);
        assert!(end.contacts.is_some());
        // The last sub-step's poses are the finalized poses.
        for (a, b) in subs[SUBSTEPS - 1].positions.iter().zip(&end.positions) {
            for k in 0..3 {
                assert!(
                    (a[k] - b[k]).abs() <= 1e-5,
                    "sub-step pose {a:?} vs step pose {b:?}"
                );
            }
        }
    }
    // The pile is in contact by the last step.
    assert!(log.calls.last().and_then(|c| c.contacts).unwrap_or(0) > 0);
}

/// A floor slab for the swept mover.
fn floor_set() -> ConvexSet {
    let mut set = ConvexSet::new();
    set.add(ConvexPiece::cuboid(
        Vec3::new(0.0, -0.5, 0.0),
        Vec3::new(20.0, 0.5, 20.0),
        MoverBody::fixed(2),
    ))
    .expect("floor");
    set
}

#[test]
fn queries_and_characters() {
    let mut w = world(Mode::Strict, 4);
    ground(&mut w);
    let ball = w
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 1.0)),
        ))
        .unwrap();

    let ray = RayInput {
        origin: Vec3::new(0.0, 10.0, 0.0),
        translation: Vec3::new(0.0, -20.0, 0.0),
        max_fraction: 1.0,
    };
    let filter = QueryFilter {
        layer_mask: 0x0000_00f3,
        ..QueryFilter::ALL
    };
    let set = floor_set();
    let mover_world = set.mover_world();
    let start = Vec3::new(0.0, 0.95, 0.0);
    let velocity = Vec3::new(3.0, -1.0, 0.0);
    let target = start + DT * velocity;

    let run = |w: &World| {
        let statics = StaticScene::new();
        let bodies = BruteForceBodyBackend::new(w);
        let uworld = UnifiedQueryWorld::new(&statics, &bodies);
        let hits = uworld.ray_cast_all(ray, &filter, Mode::Strict);
        let mut mover = SweptSlide::new(
            SweptSlideParams::REGIA,
            MoverShape::upright_capsule(0.5, 0.4),
            &mover_world,
        );
        mover.set_capture(Some(w), 42);
        let report = mover.move_shape(start, velocity, target);
        (hits, report)
    };

    // QUERIES and CHARACTERS off: nothing is reported.
    let (rec, log) = Recorder::new(CaptureChannels::BODIES, false);
    w.set_observer(Some(rec));
    let _ = run(&w);
    {
        let log = log.lock().unwrap();
        assert!(log.queries.is_empty() && log.moves.is_empty());
    }

    // Both on: the ray cast and the move reach the observer with their inputs, filter and hits.
    let (rec, log) = Recorder::new(CaptureChannels::QUERIES | CaptureChannels::CHARACTERS, false);
    w.set_observer(Some(rec));
    let (hits, report) = run(&w);
    let log = log.lock().unwrap();
    assert_eq!(log.queries.len(), 1);
    let (kind, origin, translation, mask, got_hits) = &log.queries[0];
    assert_eq!(*kind, QueryKind::Ray);
    assert_eq!(*origin, [0.0, 10.0, 0.0]);
    assert_eq!(*translation, [0.0, -20.0, 0.0]);
    assert_eq!(*mask, 0xf3);
    assert_eq!(got_hits.len(), hits.len());
    assert!(!got_hits.is_empty());
    assert_eq!(got_hits[0].0, ball.index() as u64, "the ball is the first hit");
    assert!(
        (got_hits[0].1[1] - 3.0).abs() < 1e-4,
        "hit on the ball's top: {:?}",
        got_hits[0].1
    );

    assert_eq!(log.moves.len(), 1);
    let m = log.moves[0];
    assert_eq!(m.id, 42);
    assert_eq!(m.start, [start.x, start.y, start.z]);
    assert_eq!(m.velocity, [velocity.x, velocity.y, velocity.z]);
    assert_eq!(m.target, [target.x, target.y, target.z]);
    assert_eq!(m.end, [report.position.x, report.position.y, report.position.z]);
    assert_eq!(m.grounded, report.ground.is_some());
    assert_eq!(m.passes, report.passes);
}

#[test]
fn strict_hash_unchanged_by_capture() {
    let (mut plain, _) = pile(Mode::Strict, 4);
    let (mut watched, _) = pile(Mode::Strict, 4);
    let (rec, log) = Recorder::new(CaptureChannels::ALL, true);
    watched.set_observer(Some(rec));
    for step in 0..600u32 {
        if step % 3 == 0 {
            watched.begin_frame();
            watched.capture_user_draw(UserDraw {
                tag: "probe".into(),
                color: [1.0, 0.0, 0.0, 1.0],
                entity: Some(1),
                shape: UserShape::Text {
                    at: [0.0, 1.0, 0.0],
                    text: "frame".into(),
                },
            });
        }
        plain.step(DT);
        watched.step(DT);
        assert_eq!(
            plain.state_hash(),
            watched.state_hash(),
            "capture changed the Strict state at step {}",
            step + 1
        );
    }
    assert_eq!(log.lock().unwrap().calls.len(), 600 * 5);
    // A world cloned while capturing carries no observer and hashes the same.
    let clone = watched.clone();
    assert!(!clone.has_observer());
    assert_eq!(clone.state_hash(), plain.state_hash());
    println!(
        "strict 600-step hash with capture: {:#018x}",
        watched.state_hash()
    );
}

#[test]
fn user_draws_reach_the_next_step() {
    let (mut w, _) = pile(Mode::Strict, 4);
    let draw = UserDraw {
        tag: "aim".into(),
        color: [0.0, 1.0, 0.0, 1.0],
        entity: None,
        shape: UserShape::Line {
            from: [0.0, 0.0, 0.0],
            to: [1.0, 1.0, 1.0],
        },
    };
    // No observer: dropped.
    w.capture_user_draw(draw.clone());
    let (rec, log) = Recorder::new(CaptureChannels::USER, false);
    w.set_observer(Some(rec));
    w.step(DT);
    w.capture_user_draw(draw.clone());
    w.step(DT);
    w.step(DT);
    // USER off: dropped.
    let (rec, log_off) = Recorder::new(CaptureChannels::BODIES, false);
    w.set_observer(Some(rec));
    w.capture_user_draw(draw.clone());
    w.step(DT);
    let log = log.lock().unwrap();
    let users: Vec<usize> = log
        .calls
        .iter()
        .map(|c| c.user.as_ref().map_or(99, Vec::len))
        .collect();
    assert_eq!(users, vec![0, 1, 0]);
    assert_eq!(log.calls[1].user.as_ref().unwrap()[0], draw);
    assert_eq!(log_off.lock().unwrap().calls[0].user, None);
}

#[test]
fn an_empty_solver_batch_has_no_substep_capture() {
    for mode in [Mode::Strict, Mode::Fast] {
        let mut w = world(mode, 4);
        ground(&mut w);
        let (recorder, log) = Recorder::new(CaptureChannels::BODIES, true);
        w.set_observer(Some(recorder));
        w.step(DT);
        w.step(DT);
        let log = log.lock().unwrap();
        assert_eq!(log.calls.len(), 2, "{mode:?}");
        assert!(log.calls.iter().all(|call| call.substep.is_none()), "{mode:?}");
    }
}
