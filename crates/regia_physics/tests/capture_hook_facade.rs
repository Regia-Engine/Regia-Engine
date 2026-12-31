// SPDX-License-Identifier: MPL-2.0
//! The per-step capture hook through the facade (ADR-14718, spec 15 "Capture hook"), on the rapier
//! backend, driven by `PhysicsCapture` in a `PhysicsPlugin` app:
//!
//! - `on_step_called_per_step`: one call per fixed step, numbered like the world's step count, with
//!   the fixed `dt` and a frame-relative index that restarts at `0` every frame; detaching stops
//!   the calls;
//! - `channels_respected`: a disabled channel's view is `None`, the rapier backend reports its
//!   supported set, body records carry the entity bits, contacts appear once a box rests on the
//!   ground, and USER draws reach the step after they were queued.

#![cfg(feature = "capture")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_physics::capture::{
    CaptureChannels, PhysicsCapture, RAPIER_SUPPORTED, StepInfo, StepObserver, StepView, draw_sphere,
};
use regia_physics::{Collider, ColliderShape, PhysicsPlugin, PhysicsSettings, PhysicsWorld, RigidBody};
use regia_scene::Transform;

const HZ: f64 = 60.0;

/// The USER draw queue and its enable flag are process-wide, so the tests here take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn physics_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / HZ,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = HZ;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    app
}

fn body(app: &mut App, rigid: RigidBody, half: Vec3, at: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(at),
            rigid,
            Collider {
                shape: ColliderShape::Box { half_extents: half },
                ..Collider::default()
            },
        ))
        .id()
}

/// A ground plate and two boxes, settled into the rapier world.
fn scene(app: &mut App) -> Vec<Entity> {
    let ground = body(
        app,
        RigidBody::static_body(),
        Vec3::new(20.0, 0.5, 20.0),
        Vec3::new(0.0, -0.5, 0.0),
    );
    let a = body(
        app,
        RigidBody::dynamic(),
        Vec3::splat(0.5),
        Vec3::new(0.0, 0.6, 0.0),
    );
    let b = body(
        app,
        RigidBody::dynamic(),
        Vec3::splat(0.5),
        Vec3::new(3.0, 2.0, 0.0),
    );
    for _ in 0..3 {
        app.update();
    }
    vec![ground, a, b]
}

#[derive(Clone, Debug)]
struct Call {
    info: StepInfo,
    supported: CaptureChannels,
    bodies: Option<Vec<u64>>,
    shapes: Option<usize>,
    contacts: Option<usize>,
    joints: Option<usize>,
    proxies: Option<usize>,
    user: Option<Vec<String>>,
}

struct Recorder {
    channels: CaptureChannels,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl StepObserver for Recorder {
    fn channels(&self) -> CaptureChannels {
        self.channels
    }

    fn on_step(&mut self, info: &StepInfo, view: &StepView<'_>) {
        let call = Call {
            info: *info,
            supported: view.supported(),
            bodies: view.bodies().map(|b| {
                let mut ids = Vec::new();
                b.for_each(|r| ids.push(r.id));
                ids
            }),
            shapes: view.shapes().map(|s| {
                let mut n = 0;
                s.all(|_| n += 1);
                n
            }),
            contacts: view.contacts().map(|c| c.count()),
            joints: view.joints().map(|j| j.count()),
            proxies: view.proxies().map(|p| p.count()),
            user: view.user().map(|u| u.iter().map(|d| d.tag.clone()).collect()),
        };
        self.calls.lock().expect("calls").push(call);
    }
}

fn attach(app: &mut App, channels: CaptureChannels) -> Arc<Mutex<Vec<Call>>> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    app.world_mut()
        .resource_mut::<PhysicsCapture>()
        .attach(Box::new(Recorder {
            channels,
            calls: Arc::clone(&calls),
        }));
    calls
}

fn frame(app: &mut App, steps: f64) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        steps / HZ,
    )));
    app.update();
}

fn step_count(app: &App) -> u64 {
    app.world().resource::<PhysicsWorld>().stats().steps
}

#[test]
fn on_step_called_per_step() {
    let _serial = serial();
    let mut app = physics_app();
    scene(&mut app);
    let calls = attach(&mut app, CaptureChannels::BODIES);
    assert!(
        calls.lock().expect("calls").is_empty(),
        "attach applies at the next step"
    );

    let mut multi_step_frames = 0;
    for steps in [1.0, 3.0, 0.4, 2.0, 1.0, 4.0] {
        let before_calls = calls.lock().expect("calls").len();
        let before_steps = step_count(&app);
        frame(&mut app, steps);
        let after_steps = step_count(&app);
        let log = calls.lock().expect("calls");
        let new = &log[before_calls..];
        // One call per fixed step of this frame, numbered like the world's step count.
        assert_eq!(
            new.len() as u64,
            after_steps - before_steps,
            "frame of {steps} steps"
        );
        for (i, call) in new.iter().enumerate() {
            assert_eq!(call.info.step, before_steps + i as u64 + 1);
            assert_eq!(
                call.info.frame_step as usize, i,
                "frame_step restarts every frame"
            );
            assert_eq!(call.info.solver_substep, None, "rapier makes no sub-step calls");
            assert!(
                (f64::from(call.info.dt) - 1.0 / HZ).abs() < 1e-6,
                "dt {}",
                call.info.dt
            );
        }
        if new.len() > 1 {
            multi_step_frames += 1;
        }
    }
    assert!(
        multi_step_frames >= 2,
        "the frame pattern ran several frames of more than one step"
    );
    {
        let capture = app.world().resource::<PhysicsCapture>();
        assert!(capture.is_attached());
        assert_eq!(capture.channels(), CaptureChannels::BODIES);
    }

    // Detached: the world keeps stepping and the observer hears nothing more.
    app.world_mut().resource_mut::<PhysicsCapture>().detach();
    let before = calls.lock().expect("calls").len();
    let steps = step_count(&app);
    for _ in 0..5 {
        frame(&mut app, 1.0);
    }
    assert!(step_count(&app) > steps);
    assert_eq!(calls.lock().expect("calls").len(), before);
    let capture = app.world().resource::<PhysicsCapture>();
    assert!(!capture.is_attached());
    assert_eq!(capture.channels(), CaptureChannels::NONE);
}

#[test]
fn channels_respected() {
    let _serial = serial();
    let mut app = physics_app();
    let entities = scene(&mut app);

    // BODIES only: every other view is withheld.
    let calls = attach(&mut app, CaptureChannels::BODIES);
    for _ in 0..3 {
        frame(&mut app, 1.0);
    }
    let body_count = app.world().resource::<PhysicsWorld>().stats().bodies;
    assert!(body_count >= 2);
    {
        let log = calls.lock().expect("calls");
        assert!(!log.is_empty());
        for call in log.iter() {
            assert_eq!(call.supported, RAPIER_SUPPORTED);
            let ids = call.bodies.as_ref().expect("bodies on");
            assert_eq!(ids.len(), body_count, "one record per backend body");
            for e in &entities[1..] {
                assert!(ids.contains(&e.to_bits()), "body ids are entity bits");
            }
            assert!(call.shapes.is_none() && call.contacts.is_none() && call.joints.is_none());
            assert!(call.proxies.is_none() && call.user.is_none());
        }
    }

    // Swap to CONTACTS, JOINTS, BROADPHASE and USER: bodies are withheld, the box resting on the
    // ground is in contact, the joint and broadphase views are empty, and a draw queued during a
    // frame arrives with the next step.
    app.world_mut().resource_mut::<PhysicsCapture>().detach();
    frame(&mut app, 1.0);
    let channels = CaptureChannels::CONTACTS
        .union(CaptureChannels::JOINTS)
        .union(CaptureChannels::BROADPHASE)
        .union(CaptureChannels::USER);
    let calls = attach(&mut app, channels);
    for _ in 0..30 {
        frame(&mut app, 1.0);
    }
    draw_sphere("probe", [1.0, 0.0, 0.0, 1.0], Some(entities[1]), Vec3::ZERO, 0.5);
    frame(&mut app, 1.0);
    frame(&mut app, 1.0);
    let log = calls.lock().expect("calls");
    assert!(log.len() >= 30);
    for call in log.iter() {
        assert!(call.bodies.is_none() && call.shapes.is_none());
        assert_eq!(call.joints, Some(0));
        assert_eq!(call.proxies, Some(0), "rapier fills no broadphase records");
    }
    assert!(
        log.last().and_then(|c| c.contacts).unwrap_or(0) > 0,
        "the boxes rest on the ground"
    );
    let tagged: Vec<_> = log
        .iter()
        .filter(|c| c.user.as_ref().is_some_and(|u| u.iter().any(|t| t == "probe")))
        .collect();
    assert_eq!(tagged.len(), 1, "a USER draw reaches exactly one step");
    drop(log);

    // With USER off a draw is dropped, not queued for later.
    app.world_mut().resource_mut::<PhysicsCapture>().detach();
    frame(&mut app, 1.0);
    draw_sphere("dropped", [1.0, 0.0, 0.0, 1.0], None, Vec3::ZERO, 0.5);
    let calls = attach(&mut app, CaptureChannels::USER);
    for _ in 0..3 {
        frame(&mut app, 1.0);
    }
    let log = calls.lock().expect("calls");
    assert!(
        log.iter().all(|c| c.user.as_ref().is_none_or(|u| u.is_empty())),
        "a draw made while USER was off reached an observer"
    );
}

/// The joint channel reports the impulse the solver used: a box hanging from a fixed anchor pulls
/// with its weight every step.
#[test]
fn a_loaded_joint_reports_its_impulse() {
    struct Impulses(Arc<Mutex<Vec<f32>>>);
    impl StepObserver for Impulses {
        fn channels(&self) -> CaptureChannels {
            CaptureChannels::JOINTS
        }
        fn on_step(&mut self, _: &StepInfo, view: &StepView<'_>) {
            let mut out = self.0.lock().expect("impulses");
            if let Some(joints) = view.joints() {
                joints.for_each(|j| out.push(j.impulse));
            }
        }
    }
    let _serial = serial();
    let mut app = physics_app();
    let anchor = body(
        &mut app,
        RigidBody::static_body(),
        Vec3::splat(0.1),
        Vec3::new(0.0, 5.0, 0.0),
    );
    let hanging = body(
        &mut app,
        RigidBody {
            can_sleep: false,
            ..RigidBody::dynamic()
        },
        Vec3::splat(0.5),
        Vec3::new(0.0, 4.0, 0.0),
    );
    app.world_mut().entity_mut(hanging).insert(regia_physics::Joint {
        kind: regia_physics::JointKind::Fixed,
        connected: anchor,
        anchor: Vec3::new(0.0, 1.0, 0.0),
        ..regia_physics::Joint::default()
    });
    for _ in 0..60 {
        app.update();
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    app.world_mut()
        .resource_mut::<PhysicsCapture>()
        .attach(Box::new(Impulses(Arc::clone(&seen))));
    for _ in 0..3 {
        app.update();
    }
    let seen = seen.lock().expect("impulses");
    assert_eq!(seen.len(), 3);
    // The weight of one cubic metre at the default density of 1, over the step's last substep.
    let substeps = app.world().resource::<PhysicsSettings>().solver_iterations;
    let expected = 9.81 / HZ as f32 / substeps as f32;
    for impulse in seen.iter() {
        assert!(
            (impulse - expected).abs() < 0.1 * expected,
            "{impulse} vs {expected}"
        );
    }
}
