// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the prediction driver ([`regia_phys_core::predict`], ADR-14720): steps
//! without an authority match a plain world bit for bit, small errors only report, large errors
//! rewind and re-simulate to the same state as a world that took the correction at its tick, and the
//! window, budget and snapshot-authority rules hold. The warm-step allocation check is
//! `regia_physics/tests/prediction_alloc.rs` (it needs a counting global allocator).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::linalg::Quaternion;
use regia_phys_core::predict::{
    Authority, BodyState, ErrorThresholds, PredictError, PredictionSettings, Predictor, ReconcileReport,
    apply_body_state,
};
use regia_phys_core::world_snapshot::WorldCommand;
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

// -------------------------------------------------------------------------------------------------
// The scene: a ground plane and 30 mixed bodies dropped in a loose grid, sleeping on.
// -------------------------------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32);
        lo + (hi - lo) * unit
    }
}

/// The world and its dynamic bodies, in id order.
fn scene() -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let mut rng = Lcg(0x5EED_0000_1209_0001);
    let mut ids = Vec::new();
    for k in 0..30usize {
        let x = ((k % 6) as f32 - 2.5) * 1.3 + rng.range(-0.15, 0.15);
        let z = ((k / 6) as f32 - 2.0) * 1.3 + rng.range(-0.15, 0.15);
        let y = 0.8 + (k % 3) as f32 * 1.4 + rng.range(0.0, 0.5);
        let geom = if k % 2 == 0 {
            Shape::sphere(Vec3::ZERO, 0.45)
        } else {
            Shape::cuboid(0.4, 0.4, 0.4)
        };
        let mut shape = ShapeDef::new(geom);
        shape.density = 1000.0;
        shape.material.friction = 0.6;
        let id = world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, y, z), shape))
            .unwrap();
        ids.push(id);
    }
    (world, ids)
}

/// The scripted input for `tick`: a periodic shove of one body, so commands are part of the replay.
fn commands_for(tick: u64, ids: &[BodyId]) -> Vec<WorldCommand> {
    if tick % 23 == 7 {
        let id = ids[(tick / 23) as usize % ids.len()];
        vec![
            WorldCommand::WakeBody(id),
            WorldCommand::SetLinearVelocity {
                id,
                velocity: Vec3::new(1.5, 3.0, -0.5),
            },
        ]
    } else {
        Vec::new()
    }
}

/// Step a plain world from its tick to `to`, applying the scripted commands.
fn run_plain(world: &mut World, ids: &[BodyId], to: u64) {
    while world.step_count() < to {
        let tick = world.step_count();
        for c in commands_for(tick, ids) {
            c.apply(world).unwrap();
        }
        world.step(DT);
    }
}

/// Step a predicted world to `to`.
fn run_predicted(predictor: &mut Predictor, world: &mut World, ids: &[BodyId], to: u64) {
    while world.step_count() < to {
        let tick = world.step_count();
        predictor.step(world, tick, &commands_for(tick, ids)).unwrap();
    }
}

fn settings() -> PredictionSettings {
    PredictionSettings {
        dt: DT,
        strict_check: true,
        ..PredictionSettings::default()
    }
}

fn predicted_scene(settings: PredictionSettings) -> (Predictor, World, Vec<BodyId>) {
    let (world, ids) = scene();
    let mut predictor = Predictor::new(settings).unwrap();
    predictor.track_all(&world);
    (predictor, world, ids)
}

fn offset(state: BodyState, d: Vec3) -> BodyState {
    BodyState {
        position: state.position + d,
        ..state
    }
}

// -------------------------------------------------------------------------------------------------
// Tests
// -------------------------------------------------------------------------------------------------

#[test]
fn no_authority_no_resim() {
    let (mut plain, ids) = scene();
    run_plain(&mut plain, &ids, 600);
    let (mut predictor, mut world, ids) = predicted_scene(settings());
    run_predicted(&mut predictor, &mut world, &ids, 600);
    assert_eq!(world.step_count(), 600);
    assert_eq!(world.state_hash(), plain.state_hash());
    assert_eq!(predictor.stats().reconciles, 0);
    assert_eq!(predictor.present(), Some(600));
    assert_eq!(predictor.oldest(), Some(600 - 32));
}

#[test]
fn within_threshold_reports_only() {
    let (mut predictor, mut world, ids) = predicted_scene(settings());
    run_predicted(&mut predictor, &mut world, &ids, 60);
    let tick = 55;
    let body = ids[4];
    let recorded = predictor.recorded(tick, body).unwrap();
    let before = world.state_hash();
    let authority = [(body, offset(recorded, Vec3::new(0.001, 0.0, 0.0)))];
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&authority))
        .unwrap();
    let ReconcileReport::Within { max_error } = report else {
        panic!("expected Within, got {report:?}");
    };
    assert!((max_error.position - 0.001).abs() < 1e-5, "{max_error:?}");
    assert_eq!(max_error.worst_body, Some(body));
    assert_eq!(max_error.bodies_over, 0);
    assert_eq!(world.state_hash(), before);
    assert!(predictor.corrections().is_empty());
    assert_eq!(predictor.stats().within, 1);
    assert_eq!(predictor.stats().resims, 0);
}

/// Predict to `present`, then reconcile a 0.5 m error at `present - 8`; compare with a plain world
/// that took the same state at that tick.
fn rewind_matches_reference(settings: PredictionSettings, present: u64, expect_from: u64) {
    let (mut predictor, mut world, ids) = predicted_scene(settings);
    run_predicted(&mut predictor, &mut world, &ids, present);
    let tick = present - 8;
    let body = ids[7];
    let corrected = offset(predictor.recorded(tick, body).unwrap(), Vec3::new(0.5, 0.0, 0.0));
    let authority = [(body, corrected)];
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&authority))
        .unwrap();
    let ReconcileReport::Resimulated {
        from_tick,
        ticks,
        max_error,
        bodies_corrected,
    } = report
    else {
        panic!("expected Resimulated, got {report:?}");
    };
    assert_eq!(from_tick, expect_from);
    assert_eq!(ticks, present - expect_from);
    assert!((max_error.position - 0.5).abs() < 1e-4, "{max_error:?}");
    assert_eq!(max_error.bodies_over, 1);
    assert!(bodies_corrected >= 1);
    assert!(predictor.corrections().iter().any(|c| c.id == body));
    assert_eq!(world.step_count(), present);

    let (mut reference, ids) = scene();
    run_plain(&mut reference, &ids, tick);
    apply_body_state(&mut reference, body, &corrected);
    run_plain(&mut reference, &ids, present);
    assert_eq!(world.state_hash(), reference.state_hash());
    for id in &ids {
        assert!(
            predictor
                .recorded(present, *id)
                .unwrap()
                .bits_eq(&BodyState::read(&reference, *id))
        );
    }
    assert!(predictor.recorded(tick, body).unwrap().bits_eq(&corrected));
    assert_eq!(predictor.stats().history_mismatches, 0);

    // Prediction carries on from the corrected present.
    run_predicted(&mut predictor, &mut world, &ids, present + 40);
    run_plain(&mut reference, &ids, present + 40);
    assert_eq!(world.state_hash(), reference.state_hash());
}

#[test]
fn past_threshold_resims() {
    rewind_matches_reference(settings(), 120, 112);
}

#[test]
fn checkpoint_every_4() {
    let s = PredictionSettings {
        checkpoint_every: 4,
        ..settings()
    };
    // The authority is at 114; the newest checkpoint at or before it is 112.
    rewind_matches_reference(s, 122, 112);
}

#[test]
fn too_old() {
    let (mut predictor, mut world, ids) = predicted_scene(settings());
    run_predicted(&mut predictor, &mut world, &ids, 100);
    let body = ids[0];
    let state = BodyState::read(&world, body);
    let authority = [(body, state)];
    let before = world.state_hash();
    let report = predictor
        .reconcile(&mut world, 60, Authority::Bodies(&authority))
        .unwrap();
    assert_eq!(report, ReconcileReport::TooOld { tick: 60, oldest: 68 });
    assert_eq!(world.state_hash(), before);
    assert_eq!(predictor.stats().too_old, 1);

    let future = predictor.reconcile(&mut world, 101, Authority::Bodies(&authority));
    assert!(matches!(
        future,
        Err(PredictError::FutureTick {
            tick: 101,
            present: 100
        })
    ));
}

#[test]
fn budget_exceeded_snaps() {
    let s = PredictionSettings {
        max_resim_ticks_per_frame: 4,
        ..settings()
    };
    let (mut predictor, mut world, ids) = predicted_scene(s);
    run_predicted(&mut predictor, &mut world, &ids, 90);
    let tick = 82;
    let body = ids[9];
    let recorded = predictor.recorded(tick, body).unwrap();
    let present_before = BodyState::read(&world, body);
    let authority = [(body, offset(recorded, Vec3::new(0.5, 0.0, 0.0)))];
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&authority))
        .unwrap();
    let ReconcileReport::BudgetExceeded {
        needed_ticks,
        bodies_corrected,
        ..
    } = report
    else {
        panic!("expected BudgetExceeded, got {report:?}");
    };
    assert_eq!(needed_ticks, 8);
    assert_eq!(bodies_corrected, 1);
    assert_eq!(world.step_count(), 90);
    let after = BodyState::read(&world, body);
    let moved = after.position - present_before.position;
    assert!((moved.x - 0.5).abs() < 1e-4 && moved.y.abs() < 1e-4 && moved.z.abs() < 1e-4);
    assert_eq!(predictor.stats().budget_exceeded, 1);
    assert_eq!(predictor.oldest(), Some(90));

    // The history restarted at the present: earlier ticks are too old now.
    let report = predictor
        .reconcile(&mut world, 87, Authority::Bodies(&authority))
        .unwrap();
    assert!(matches!(report, ReconcileReport::TooOld { tick: 87, .. }));

    // A within-budget rewind after the next step works again.
    run_predicted(&mut predictor, &mut world, &ids, 94);
    let recorded = predictor.recorded(91, body).unwrap();
    let authority = [(body, offset(recorded, Vec3::new(0.0, 0.0, 0.3)))];
    let report = predictor
        .reconcile(&mut world, 91, Authority::Bodies(&authority))
        .unwrap();
    assert!(matches!(report, ReconcileReport::Resimulated { ticks: 3, .. }));
}

#[test]
fn full_snapshot_authority() {
    let present = 150;
    let tick = present - 8;
    let body = ids_of_scene()[11];

    // The authority: a plain world at `tick` with one body moved 0.5 m.
    let (mut authority_world, ids) = scene();
    run_plain(&mut authority_world, &ids, tick);
    let moved = offset(BodyState::read(&authority_world, body), Vec3::new(0.0, 0.5, 0.0));
    apply_body_state(&mut authority_world, body, &moved);
    let bytes = authority_world.save_snapshot().unwrap();

    let (mut predictor, mut world, ids) = predicted_scene(settings());
    run_predicted(&mut predictor, &mut world, &ids, present);
    let report = predictor
        .reconcile(&mut world, tick, Authority::Snapshot(&bytes))
        .unwrap();
    assert!(
        matches!(report, ReconcileReport::Resimulated { from_tick, ticks: 8, .. } if from_tick == tick),
        "{report:?}"
    );

    let mut reference = authority_world;
    run_plain(&mut reference, &ids, present);
    assert_eq!(world.state_hash(), reference.state_hash());

    // An unchanged snapshot of the present is within threshold.
    let same = world.save_snapshot().unwrap();
    let report = predictor
        .reconcile(&mut world, present, Authority::Snapshot(&same))
        .unwrap();
    assert!(matches!(report, ReconcileReport::Within { .. }), "{report:?}");

    // A snapshot that names another tick is refused.
    let wrong = predictor.reconcile(&mut world, present - 1, Authority::Snapshot(&same));
    assert!(matches!(wrong, Err(PredictError::TickMismatch { .. })));
}

fn ids_of_scene() -> Vec<BodyId> {
    scene().1
}

#[test]
fn untracked_body_is_an_error() {
    let (world, ids) = scene();
    let mut predictor = Predictor::new(settings()).unwrap();
    predictor.track_bodies(&world, &ids[..10]).unwrap();
    let mut world = world;
    run_predicted(&mut predictor, &mut world, &ids, 20);
    let outside = ids[20];
    let authority = [(outside, BodyState::read(&world, outside))];
    let err = predictor
        .reconcile(&mut world, 18, Authority::Bodies(&authority))
        .unwrap_err();
    assert_eq!(err, PredictError::UnknownBody(outside));
    assert_eq!(err.code(), "unknown_body");
}

#[test]
fn step_rejects_wrong_tick_and_step_commands() {
    let (mut predictor, mut world, ids) = predicted_scene(settings());
    run_predicted(&mut predictor, &mut world, &ids, 5);
    assert!(matches!(
        predictor.step(&mut world, 4, &[]),
        Err(PredictError::TickMismatch {
            expected: 5,
            found: 4
        })
    ));
    assert_eq!(
        predictor.step(&mut world, 5, &[WorldCommand::Step { dt: DT }]),
        Err(PredictError::StepCommand)
    );
    assert!(
        Predictor::new(PredictionSettings {
            checkpoint_every: 40,
            ..settings()
        })
        .is_err()
    );
}

/// Orientation thresholds hold down to zero: an exact prediction is within a zero threshold even when
/// its quaternion is not unit length to the last bit, and thresholds under a milliradian separate the
/// errors either side of them and report the angle.
#[test]
fn rotation_threshold_resolves_small_angles() {
    let exact_only = PredictionSettings {
        thresholds: ErrorThresholds {
            position: 0.0,
            rotation: 0.0,
            linear_velocity: 0.0,
            angular_velocity: 0.0,
        },
        ..settings()
    };
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut tumbler = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    tumbler.angular_velocity = Vec3::new(1.3, 2.7, -0.9);
    let body = world.create_body(&tumbler).unwrap();
    let mut predictor = Predictor::new(exact_only.clone()).unwrap();
    predictor.track_all(&world);
    for tick in 0..60 {
        predictor.step(&mut world, tick, &[]).unwrap();
    }
    // Search the retained free rotation for the required roundoff, independently of collision response.
    let (tick, recorded) = (predictor.oldest().unwrap()..60)
        .find_map(|tick| {
            let r = predictor.recorded(tick, body).unwrap();
            let q = r.rotation;
            (q.v.dot(q.v) + q.s * q.s < 1.0).then_some((tick, r))
        })
        .expect("a tumbling body whose orientation rounds below unit length");

    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(body, recorded)]))
        .unwrap();
    let ReconcileReport::Within { max_error } = report else {
        panic!("an exact prediction must be within a zero threshold, got {report:?}");
    };
    assert_eq!(max_error.rotation.to_bits(), 0.0f32.to_bits(), "{max_error:?}");
    assert_eq!(max_error.bodies_over, 0);

    // Accept 0.3 mrad of orientation error; everything else stays loose.
    predictor
        .set_settings(PredictionSettings {
            thresholds: ErrorThresholds {
                rotation: 3.0e-4,
                ..ErrorThresholds::DEFAULT
            },
            ..exact_only
        })
        .unwrap();
    let turned = |radians: f32| BodyState {
        rotation: Quaternion::from_axis_angle(Vec3::Y, radians, &PinnedLibm)
            .mul_quat(recorded.rotation)
            .normalize(),
        ..recorded
    };
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(body, turned(1.0e-4))]))
        .unwrap();
    let ReconcileReport::Within { max_error } = report else {
        panic!("a 0.1 mrad error must be within a 0.3 mrad threshold, got {report:?}");
    };
    assert!(
        (max_error.rotation - 1.0e-4).abs() < 2.0e-6,
        "reported {} rad for a 1e-4 rad error",
        max_error.rotation
    );
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(body, turned(1.0e-3))]))
        .unwrap();
    assert!(
        matches!(report, ReconcileReport::Resimulated { max_error, .. } if max_error.bodies_over == 1),
        "a 1 mrad error must pass a 0.3 mrad threshold, got {report:?}"
    );
}

/// A re-simulation that fails part-way still brings the world back to the present: here the predicted
/// world has an extra body the authority's snapshot lacks, and a stored command after the authority's
/// tick names it. The reconcile reports the command's error, the world is at the present, the history
/// restarts, and prediction carries on.
#[test]
fn failed_replay_returns_to_present() {
    let tick = 30;
    let present = 40;
    let (mut world, ids) = scene();
    let extra = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(40.0, 2.0, 40.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.3)),
        ))
        .unwrap();
    let mut predictor = Predictor::new(settings()).unwrap();
    predictor.track_bodies(&world, &ids).unwrap();
    while world.step_count() < present {
        let t = world.step_count();
        let mut commands = commands_for(t, &ids);
        if t == 35 {
            commands.push(WorldCommand::SetLinearVelocity {
                id: extra,
                velocity: Vec3::new(1.0, 0.0, 0.0),
            });
        }
        predictor.step(&mut world, t, &commands).unwrap();
    }

    // The authority: the scene without the extra body, one body moved 0.5 m at `tick`.
    let (mut authority_world, ids) = scene();
    run_plain(&mut authority_world, &ids, tick);
    let body = ids[11];
    let moved = offset(BodyState::read(&authority_world, body), Vec3::new(0.0, 0.5, 0.0));
    apply_body_state(&mut authority_world, body, &moved);
    let bytes = authority_world.save_snapshot().unwrap();

    let err = predictor
        .reconcile(&mut world, tick, Authority::Snapshot(&bytes))
        .unwrap_err();
    assert!(matches!(err, PredictError::State(_)), "{err:?}");
    assert_eq!(world.step_count(), present, "the world is back at the present");
    assert_eq!(predictor.present(), None, "the history restarts");
    // The authority's world replaced the prediction at `tick`: the extra body is gone.
    assert_eq!(world.body_count(), authority_world.body_count());

    predictor.step(&mut world, present, &[]).unwrap();
    assert_eq!(world.step_count(), present + 1);
    assert_eq!(predictor.present(), Some(present + 1));
}

/// Determinism pin: 600 ticks with ten authorities (three past threshold, one too old, one over the
/// re-simulation budget, five within threshold). The golden moves only with a change to the solver,
/// the snapshot codec or the driver, and the change names the move.
#[test]
fn prediction_golden_hash() {
    let s = PredictionSettings {
        checkpoint_every: 2,
        max_resim_ticks_per_frame: 12,
        ..settings()
    };
    let (mut predictor, mut world, ids) = predicted_scene(s);
    // (tick the authority arrives, ticks back, body index, offset meters, expected kind)
    let plan: [(u64, u64, usize, f32, &str); 10] = [
        (60, 5, 3, 0.002, "within"),
        (100, 8, 7, 0.5, "resim"),
        (150, 3, 12, 0.004, "within"),
        (200, 40, 2, 0.5, "too_old"),
        (250, 6, 18, 0.3, "resim"),
        (300, 2, 21, 0.001, "within"),
        (350, 20, 5, 0.5, "budget"),
        (400, 10, 25, 0.004, "within"),
        (450, 9, 29, 0.25, "resim"),
        (500, 1, 0, 0.003, "within"),
    ];
    let mut next = 0;
    while world.step_count() < 600 {
        let tick = world.step_count();
        predictor
            .step(&mut world, tick, &commands_for(tick, &ids))
            .unwrap();
        let present = tick + 1;
        while next < plan.len() && plan[next].0 == present {
            let (_, back, body, off, kind) = plan[next];
            let at = present - back;
            let body = ids[body];
            let base = predictor
                .recorded(at, body)
                .unwrap_or_else(|| BodyState::read(&world, body));
            let authority = [(body, offset(base, Vec3::new(off, 0.0, -off)))];
            let report = predictor
                .reconcile(&mut world, at, Authority::Bodies(&authority))
                .unwrap();
            let got = match report {
                ReconcileReport::Within { .. } => "within",
                ReconcileReport::Resimulated { .. } => "resim",
                ReconcileReport::TooOld { .. } => "too_old",
                ReconcileReport::BudgetExceeded { .. } => "budget",
                ReconcileReport::Tiered { .. } => "tiered",
            };
            assert_eq!(got, kind, "authority {next}: {report:?}");
            next += 1;
        }
    }
    let stats = predictor.stats();
    assert_eq!(
        (stats.within, stats.resims, stats.too_old, stats.budget_exceeded),
        (5, 3, 1, 1)
    );
    let hash = world.state_hash();
    println!("prediction golden: {hash:#018x}");
    assert_eq!(hash, PREDICTION_GOLDEN, "got {hash:#018x}");
}

/// State after 600 Strict ticks of the ten-authority prediction scene, including restored contact loads.
const PREDICTION_GOLDEN: u64 = 0x1b51_6dc8_1eeb_323c;
