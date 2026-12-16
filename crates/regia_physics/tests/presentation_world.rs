// SPDX-License-Identifier: MPL-2.0
//! A Strict simulation can lend copies of its poses to an independent visual world.

use std::cell::RefCell;

use regia_phys_core::debris::{ChunkKindSpec, SpawnChunkRequest};
use regia_phys_core::linalg::Transform;
use regia_phys_core::ragdoll::RagdollSettings;
use regia_phys_core::{BodyDef, BodyType, Material, Mode, Shape, ShapeDef, Vec3, World, WorldDef};
use regia_physics::presentation::{PresentationBudget, PresentationWorld};

fn chunk(pose: Transform) -> SpawnChunkRequest {
    SpawnChunkRequest {
        position: pose.p,
        rotation: pose.q,
        orientation_rad: [0.0; 3],
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
        lifetime: Some(2.0),
        kind: ChunkKindSpec::rigid(Shape::sphere(Vec3::ZERO, 0.2), 10.0, Material::default()),
    }
}

#[test]
fn debris_and_ragdoll_move_while_any_sim_write_would_fail() {
    let authoritative = RefCell::new(World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    }));
    let source = authoritative
        .borrow_mut()
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(3.0, 4.0, 5.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("valid sim hull");
    let sim = authoritative.borrow();
    let before = sim.save_snapshot().expect("strict snapshot");
    assert!(
        authoritative.try_borrow_mut().is_err(),
        "any write-back must fail while this borrow is live"
    );
    let sim_pose = sim.transform(source);
    let mut fx = PresentationWorld::new(PresentationBudget::default(), 0.0).expect("flat ground");
    let piece = fx.spawn_debris(chunk(sim_pose)).expect("debris");
    let settings = RagdollSettings::humanoid(Vec3::ZERO, RagdollSettings::RAGDOLL_PROFILE);
    let bones: Vec<_> = settings
        .parts
        .iter()
        .map(|p| Transform::new(sim_pose.p + Vec3::Z.scale(2.0) + p.body.position, p.body.rotation))
        .collect();
    let doll = fx.spawn_ragdoll(&settings, &bones, 2.0).expect("jointed visual");
    assert_eq!(fx.ragdoll_pose(doll, 0), Some(bones[0]));
    assert!(fx.impulse_debris(piece, Vec3::X));
    assert!(fx.impulse_ragdoll(doll, 0, Vec3::X));
    for _ in 0..20 {
        fx.step();
        assert_eq!(sim.save_snapshot().expect("strict snapshot"), before);
    }
    assert!(fx.debris_pose(piece).expect("live debris").position.x > sim_pose.p.x);
    assert_ne!(fx.ragdoll_pose(doll, 0), Some(bones[0]));
    assert_eq!(sim.transform(source), sim_pose);
}

#[test]
fn mixed_budget_is_atomic_and_expired_handles_cannot_kick_reused_slots() {
    use regia_physics::presentation::PresentationError;

    let settings = RagdollSettings::humanoid(Vec3::new(0.0, 2.0, 0.0), RagdollSettings::RAGDOLL_PROFILE);
    let poses: Vec<_> = settings
        .parts
        .iter()
        .map(|p| Transform::new(p.body.position, p.body.rotation))
        .collect();
    let joints = settings.parts.iter().filter(|p| p.to_parent.is_some()).count()
        + settings.additional_constraints.len();
    let limits = PresentationBudget {
        max_bodies: poses.len() as u16 + 1,
        max_joints: joints as u16,
        max_spawn_attempts: 8,
    };
    let mut fx = PresentationWorld::new(limits, -1.0).expect("valid budget");
    let mut last = None;
    for cycle in 1..=40 {
        let doll = fx.spawn_ragdoll(&settings, &poses, 0.01).expect("doll fits");
        let mut request = chunk(Transform::new(
            Vec3::new(2.0, 1.0, 0.0),
            regia_phys_core::Quaternion::IDENTITY,
        ));
        request.lifetime = Some(0.01);
        let piece = fx.spawn_debris(request.clone()).expect("chunk fits");
        let stats = fx.stats();
        assert_eq!(
            (stats.parts, stats.joints, stats.chunks),
            (poses.len(), joints, 1)
        );
        assert_eq!(stats.body_slots, poses.len() + 2, "same pool on cycle {cycle}");
        if let Some((old_piece, old_doll)) = last {
            assert_ne!((piece, doll), (old_piece, old_doll));
            assert!(!fx.impulse_debris(old_piece, Vec3::X));
            assert!(!fx.impulse_ragdoll(old_doll, 0, Vec3::X));
        }
        assert_eq!(fx.spawn_debris(request), Err(PresentationError::BudgetFull));
        assert_eq!(
            fx.spawn_ragdoll(&settings, &poses, 1.0),
            Err(PresentationError::BudgetFull)
        );
        fx.step();
        assert!(fx.debris_pose(piece).is_none());
        assert!(fx.ragdoll_pose(doll, 0).is_none());
        let after = fx.stats();
        assert_eq!((after.steps, after.budget_drops), (cycle, 2 * cycle));
        assert_eq!(
            (after.parts, after.chunks, after.joints, after.ragdolls),
            (0, 0, 0, 0)
        );
        last = Some((piece, doll));
    }
    let mut short = PresentationWorld::new(
        PresentationBudget {
            max_joints: limits.max_joints - 1,
            ..limits
        },
        0.0,
    )
    .expect("valid limits");
    assert_eq!(
        short.spawn_ragdoll(&settings, &poses, 1.0),
        Err(PresentationError::BudgetFull)
    );
    assert_eq!((short.stats().body_slots, short.stats().joints), (1, 0));
}

#[test]
fn zero_limits_and_invalid_requests_never_allocate_or_evict_live_effects() {
    use regia_physics::presentation::PresentationError;
    let mut request = chunk(Transform::IDENTITY);
    request.position.y = 1.0;
    let limits = PresentationBudget {
        max_bodies: 2,
        max_joints: 0,
        max_spawn_attempts: 1,
    };
    let mut off = PresentationWorld::new(
        PresentationBudget {
            max_bodies: 0,
            ..limits
        },
        0.0,
    )
    .expect("disabled");
    assert_eq!(
        off.spawn_debris(request.clone()),
        Err(PresentationError::BudgetFull)
    );
    assert_eq!(off.stats().body_slots, 1);

    let mut local = PresentationWorld::new(limits, 0.0).expect("floor");
    let mut bad = request.clone();
    bad.lifetime = Some(f32::NAN);
    assert_eq!(local.spawn_debris(bad), Err(PresentationError::InvalidInput));
    assert_eq!(
        local.spawn_debris(request.clone()),
        Err(PresentationError::BudgetFull)
    );
    local.step();
    let rigid = local
        .spawn_debris(request.clone())
        .expect("new step resets admission");
    assert!(!local.impulse_debris(rigid, Vec3::new(f32::INFINITY, 0.0, 0.0)));
    let before = local.debris_pose(rigid).expect("live").linear_velocity;
    assert!(!local.impulse_debris(rigid, Vec3::X.scale(f32::MAX)));
    assert_eq!(
        local.debris_pose(rigid).expect("still live").linear_velocity,
        before
    );
    local.step();
    request.kind = ChunkKindSpec::BallisticClosedForm {
        half_height: 0.1,
        seed: 0,
    };
    let ballistic = local.spawn_debris(request).expect("ballistic fits same budget");
    assert!(!local.impulse_debris(ballistic, Vec3::X));
    local.step();
    assert!(local.debris_pose(ballistic).expect("ballistic").position.y < 1.0);
    assert!(local.debris_pose(rigid).is_some());
    assert_eq!(
        local.stats().body_slots,
        2,
        "the ballistic chunk needs no rigid solver body"
    );
}

#[test]
fn malformed_ragdoll_poses_leave_the_solver_empty() {
    use regia_physics::presentation::PresentationError;
    let settings = RagdollSettings::humanoid(Vec3::Y, RagdollSettings::RAGDOLL_PROFILE);
    let mut fx = PresentationWorld::new(PresentationBudget::default(), 0.0).expect("floor");
    assert_eq!(
        fx.spawn_ragdoll(&settings, &[], 1.0),
        Err(PresentationError::InvalidInput)
    );
    let mut poses = vec![Transform::IDENTITY; settings.parts.len()];
    poses[1].q.s = f32::NAN;
    assert_eq!(
        fx.spawn_ragdoll(&settings, &poses, 1.0),
        Err(PresentationError::InvalidInput)
    );
    assert_eq!((fx.stats().body_slots, fx.stats().joints), (1, 0));
}

#[test]
fn rigid_and_ballistic_chunks_land_on_the_same_offset_floor() {
    use regia_phys_core::debris::PoseScalarKind;

    let floor_y = -2.0;
    let mut fx = PresentationWorld::new(PresentationBudget::default(), floor_y).expect("floor");
    let mut request = chunk(Transform::IDENTITY);
    request.position.y = floor_y + 1.0;
    request.lifetime = Some(3.0);
    let sphere = fx.spawn_debris(request.clone()).expect("rigid sphere");
    let mut handles = vec![sphere];
    for kind in [
        ChunkKindSpec::BallisticClosedForm {
            half_height: 0.2,
            seed: 4,
        },
        ChunkKindSpec::BallisticStepped {
            half_height: 0.2,
            scalar: PoseScalarKind::F32,
        },
        ChunkKindSpec::BallisticStepped {
            half_height: 0.2,
            scalar: PoseScalarKind::Fixed,
        },
    ] {
        request.kind = kind;
        request.position.x += 1.0;
        handles.push(fx.spawn_debris(request.clone()).expect("ballistic chunk"));
    }
    for _ in 0..120 {
        fx.step();
    }
    for id in handles {
        let height = fx.debris_pose(id).expect("live chunk").position.y - floor_y;
        assert!(
            (height - 0.2).abs() < 0.02,
            "center height above floor = {height}"
        );
    }
    assert_eq!((fx.stats().chunks, fx.stats().body_slots), (4, 2));
}

#[test]
fn different_visual_cadences_and_drops_preserve_every_authoritative_tick() {
    let mut sim = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let mut hull = BodyDef::new(
        BodyType::Dynamic,
        Vec3::Y.scale(5.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    hull.linear_velocity = Vec3::X.scale(2.0);
    let id = sim.create_body(&hull).expect("moving hull");
    let mut control = sim.clone();

    let mut visible = PresentationWorld::new(
        PresentationBudget {
            max_bodies: 2,
            max_joints: 0,
            max_spawn_attempts: 1,
        },
        0.0,
    )
    .expect("visible scene");
    let mut hidden = PresentationWorld::new(
        PresentationBudget {
            max_bodies: 0,
            max_joints: 0,
            max_spawn_attempts: 0,
        },
        0.0,
    )
    .expect("hidden scene");
    for tick in 0_u32..32 {
        sim.step(1.0 / 60.0);
        control.step(1.0 / 60.0);
        let request = chunk(sim.transform(id));
        assert!(hidden.spawn_debris(request.clone()).is_err());
        if let Ok(piece) = visible.spawn_debris(request) {
            assert!(visible.impulse_debris(piece, Vec3::Z));
        }
        visible.step();
        if tick.is_multiple_of(3) {
            hidden.step();
        }
        assert_eq!(
            sim.save_snapshot().expect("sim bytes"),
            control.save_snapshot().expect("control bytes"),
            "visual traffic at tick {tick}"
        );
    }
    assert_eq!(visible.stats().chunks, 2);
    assert_eq!(visible.stats().budget_drops, 30);
    assert_eq!(hidden.stats().budget_drops, 32);
    assert_ne!(visible.stats().steps, hidden.stats().steps);
    assert!(sim.position(id).x > 0.0);
}
