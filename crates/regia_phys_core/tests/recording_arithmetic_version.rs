// SPDX-License-Identifier: MPL-2.0
//! Snapshot compatibility and incompatible-version rejection before unchecked replay.

use regia_phys_core::contact::{ContactSim, Manifold, ManifoldPoint};
use regia_phys_core::state::{self, DetState, DetStateError, SnapshotKind, frame_bytes};
use regia_phys_core::world_snapshot::{WorldCapture, WorldCommand, WorldCommandLog};
use regia_phys_core::{ExecConfig, Mode, StateHash, World};

fn step_log() -> Result<WorldCommandLog, DetStateError> {
    let mut log = WorldCommandLog::new();
    for tick in 30..40 {
        log.push(tick, WorldCommand::Step { dt: 1.0 / 60.0 })?;
    }
    Ok(log)
}

#[test]
fn old_recording_is_refused_with_version_error() -> Result<(), DetStateError> {
    // A correctly hashed obsolete envelope must fail version checking before its payload or commands
    // can run, even without checkpoints. Version 3 predates the current layout.
    let capture = WorldCapture {
        initial_snapshot: frame_bytes(SnapshotKind::State, World::STATE_TAG, 3, 30, &[])?,
        log: step_log()?,
        checkpoints: Vec::new(),
    };
    for mode in [Mode::Strict, Mode::Fast] {
        assert!(matches!(
            capture.replay(mode),
            Err(DetStateError::BadVersion {
                found: 3,
                expected: 5
            })
        ));
    }
    Ok(())
}

#[test]
fn version_four_recording_is_refused_before_stepping() -> Result<(), DetStateError> {
    let bytes = include_bytes!("data/world_snapshot_v4.bin");
    assert_eq!(regia_phys_core::snap::fnv1a(bytes), 0x0be7_a651_9101_42ae);
    let capture = WorldCapture {
        initial_snapshot: bytes.to_vec(),
        log: step_log()?,
        checkpoints: Vec::new(),
    };
    for mode in [Mode::Strict, Mode::Fast] {
        assert!(matches!(
            capture.replay(mode),
            Err(DetStateError::BadVersion {
                found: 4,
                expected: 5
            })
        ));
    }
    Ok(())
}

#[test]
fn standalone_contact_records_reject_the_layout_without_support() -> Result<(), DetStateError> {
    fn check<S: DetState>(old: u32, current: u32) -> Result<(), DetStateError> {
        let frame = frame_bytes(SnapshotKind::State, S::STATE_TAG, old, 0, &[])?;
        assert!(
            matches!(state::restore::<S>(&frame), Err(DetStateError::BadVersion { found, expected }) if found == old && expected == current)
        );
        Ok(())
    }
    check::<ManifoldPoint>(1, 2)?;
    check::<Manifold>(1, 2)?;
    check::<ContactSim>(2, 3)
}

#[test]
fn current_recording_keeps_the_scalar_step_arithmetic() -> Result<(), DetStateError> {
    use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, WorldDef};
    let mut start = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    for (kind, y) in [
        (BodyType::Static, -0.5),
        (BodyType::Dynamic, 0.5),
        (BodyType::Dynamic, 1.5),
    ] {
        start
            .create_body(&BodyDef::new(
                kind,
                Vec3::new(0.0, y, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            ))
            .expect("box");
    }
    for _ in 0..30 {
        start.step(1.0 / 60.0);
    }
    let load = |world: &World| {
        world
            .contacts()
            .flat_map(|c| c.manifolds.iter().flat_map(|m| m.points()))
            .map(|p| p.support_impulse)
            .collect::<Vec<_>>()
    };
    let start_load = load(&start);
    assert!(
        start_load.iter().any(|&r| r > 0.0),
        "snapshot must contain a loaded point"
    );
    let capture = WorldCapture {
        initial_snapshot: start.save_snapshot()?,
        log: step_log()?,
        checkpoints: Vec::new(),
    };
    let snapshot = &capture.initial_snapshot;
    let (tick, mut reference) = World::restore_with_mode(snapshot, Mode::Fast)?;
    assert_eq!(tick, 30);
    assert_eq!(load(&reference), start_load);
    reference.set_exec_config(ExecConfig {
        wide_solver: false,
        force_scalar_sat: true,
        ..ExecConfig::default()
    });
    for _ in 30..40 {
        reference.step(1.0 / 60.0);
    }
    for mode in [Mode::Strict, Mode::Fast] {
        let replay = capture.replay(mode)?;
        assert_eq!(replay.step_count(), 40);
        assert_eq!(replay.state_hash(), reference.state_hash(), "{mode:?}");
    }
    Ok(())
}
