// SPDX-License-Identifier: MPL-2.0
//! Feature-independent CPU contract tests for `regia_phys_gpu` (run even when
//! `experimental_gpu_physics` is off).

use regia_phys_core::linalg::Vec3;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};
use regia_phys_gpu::agent;
use regia_phys_gpu::{
    ALL_ERROR_CODES, GpuPhysicsError, GpuPhysicsMode, GpuPhysicsTier, PickerConfig,
    REASON_COMPUTE_UNAVAILABLE, REASON_FORCED, REASON_LOCKSTEP_REFUSED, RequestedMode, SOLVER_NAME,
    WorldAuthority,
};
use serde_json::json;

#[test]
fn error_enum_has_all_eight_spec_codes() {
    let all = [
        GpuPhysicsError::LockstepRefused,
        GpuPhysicsError::ComputeUnavailable,
        GpuPhysicsError::ResultsNotReady,
        GpuPhysicsError::UnknownToken,
        GpuPhysicsError::BodyCap,
        GpuPhysicsError::BadParams,
        GpuPhysicsError::ShapeUnsupported,
        GpuPhysicsError::UnknownBody,
    ];
    let codes: Vec<&str> = all.iter().map(|e| e.code()).collect();
    assert_eq!(codes.as_slice(), &ALL_ERROR_CODES);
}

#[test]
fn lockstep_refusal_works_without_gpu_feature() {
    let mut strict_world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let body = match strict_world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    )) {
        Ok(id) => id,
        Err(err) => panic!("create body: {err:?}"),
    };
    let generation = strict_world.body_generation(body).unwrap_or(0);

    for authority in [
        WorldAuthority::for_core_world(&strict_world),
        WorldAuthority::detsim(),
        WorldAuthority::partner_game_sim(),
    ] {
        let mut tier = GpuPhysicsTier::with_no_compute(authority, PickerConfig::default());
        let st = match agent::dispatch(&mut tier, &strict_world, "gpu_physics.status", &json!({})) {
            Ok(v) => v,
            Err(err) => panic!("status must succeed on lockstep world: {err}"),
        };
        assert_eq!(st["mode"], json!("off"));
        assert_eq!(st["reason"], json!(REASON_LOCKSTEP_REFUSED));
        assert_eq!(st["solver"], json!(SOLVER_NAME));
        assert_eq!(
            agent::dispatch(
                &mut tier,
                &strict_world,
                "gpu_physics.set_mode",
                &json!({ "mode": "gpu" })
            )
            .err(),
            Some(GpuPhysicsError::LockstepRefused)
        );
        assert_eq!(
            agent::dispatch(
                &mut tier,
                &strict_world,
                "gpu_physics.tag_body",
                &json!({ "body": body.index(), "generation": generation })
            )
            .err(),
            Some(GpuPhysicsError::LockstepRefused)
        );
        assert_eq!(tier.buffer_creations(), 0);
    }
}

#[test]
fn set_mode_gpu_without_compute_returns_compute_unavailable() {
    let world = World::new(WorldDef {
        mode: Mode::Fast,
        ..WorldDef::default()
    });
    let mut tier =
        GpuPhysicsTier::with_no_compute(WorldAuthority::for_core_world(&world), PickerConfig::default());
    let err = agent::dispatch(
        &mut tier,
        &world,
        "gpu_physics.set_mode",
        &json!({ "mode": "gpu" }),
    )
    .err();
    assert_eq!(err, Some(GpuPhysicsError::ComputeUnavailable));
    assert_eq!(err.map(GpuPhysicsError::code), Some(REASON_COMPUTE_UNAVAILABLE));
    let status = tier.status(&world);
    assert_eq!(status.mode, GpuPhysicsMode::Cpu);
    assert_eq!(status.reason, REASON_COMPUTE_UNAVAILABLE);

    // Explicit cpu mode succeeds with reason "forced".
    let cpu_status = match tier.set_mode(&world, RequestedMode::Cpu) {
        Ok(s) => s,
        Err(err) => panic!("set_mode(cpu): {err}"),
    };
    assert_eq!(cpu_status.mode, GpuPhysicsMode::Cpu);
    assert_eq!(cpu_status.reason, REASON_FORCED);
}

#[test]
fn picker_defaults_store_substeps_for_discrete_and_mobile() {
    let discrete = PickerConfig::discrete_default();
    assert_eq!(discrete.substeps, 2);
    assert_eq!(discrete.max_gs_colors, 32);

    let mobile = PickerConfig::mobile_default();
    assert_eq!(mobile.substeps, 1);
    assert_eq!(mobile.max_gs_colors, 8);
}

#[test]
fn broadphase_flags_refuse_solver_consumption_with_documented_code() {
    use regia_phys_gpu::{BroadphaseFlags, FLAG_PAIR_OVERFLOW, FLAG_REFIT_INCOMPLETE, FLAG_STACK_OVERFLOW};

    assert!(BroadphaseFlags::EMPTY.is_trusted());
    assert_eq!(BroadphaseFlags::EMPTY.validate_for_solver(), Ok(()));

    for bit in [FLAG_STACK_OVERFLOW, FLAG_PAIR_OVERFLOW, FLAG_REFIT_INCOMPLETE] {
        let flags = BroadphaseFlags(bit);
        assert!(flags.any_set());
        assert!(!flags.is_trusted());
        let err = flags.validate_for_solver().err();
        assert_eq!(err, Some(GpuPhysicsError::BodyCap));
        assert_ne!(err, Some(GpuPhysicsError::BadParams));
        assert_eq!(err.map(GpuPhysicsError::code), Some("body_cap"));
    }
}
