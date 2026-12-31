// SPDX-License-Identifier: MPL-2.0
//! Rejection regressions for hostile solver snapshots and command logs.

use regia_phys_core::state::{self, DetReadLimits, DetState, SnapshotKind};
use regia_phys_core::world_snapshot::{TAG_BODIES, TAG_CONTACTS, TAG_STEP, parse_sections};
use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};
fn rejects_world_body_and_valid_integrity_frame(raw: &[u8]) {
    let error =
        state::from_bytes::<World>(raw, DetReadLimits::DEFAULT).expect_err("hostile world must be refused");
    assert_eq!(error.code(), "bad_value");
    let frame = state::frame_bytes(
        SnapshotKind::State,
        World::STATE_TAG,
        World::STATE_VERSION,
        0,
        raw,
    )
    .expect("valid frame around hostile body");
    let error = state::restore::<World>(&frame).expect_err("hostile framed world must be refused");
    assert_eq!(error.code(), "bad_value");
}

#[test]
fn maximum_step_counter_is_rejected() {
    let mut raw = state::to_bytes(&World::new(WorldDef::default())).expect("valid test fixture");
    let (_, sections) = parse_sections(&raw).expect("valid test fixture");
    let pos = sections
        .iter()
        .find(|s| s.tag == TAG_STEP)
        .expect("valid test fixture")
        .payload_offset;
    raw[pos..pos + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    rejects_world_body_and_valid_integrity_frame(&raw);
}
#[test]
fn disconnected_self_cycles_are_rejected() {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    for x in [0.0, 0.9] {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, 0.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("valid test fixture");
    }
    world.step(0.0);
    assert_eq!(world.contact_count(), 1);
    let mut raw = state::to_bytes(&world).expect("valid test fixture");
    let (_, sections) = parse_sections(&raw).expect("valid test fixture");
    let bodies = sections
        .iter()
        .find(|s| s.tag == TAG_BODIES)
        .expect("valid test fixture");
    let stride = (bodies.payload_len - 4) / 2;
    for i in 0..2 {
        let pos = bodies.payload_offset + 4 + i * stride;
        raw[pos + 21..pos + 25].copy_from_slice(&(-1i32).to_le_bytes());
        raw[pos + 25..pos + 29].copy_from_slice(&0i32.to_le_bytes());
    }
    let contacts = sections
        .iter()
        .find(|s| s.tag == TAG_CONTACTS)
        .expect("valid test fixture");
    let pos = contacts.payload_offset;
    for (offset, key) in [(21, 0i32), (25, 0), (33, 1), (37, 1)] {
        raw[pos + offset..pos + offset + 4].copy_from_slice(&key.to_le_bytes());
    }
    rejects_world_body_and_valid_integrity_frame(&raw);
}
#[test]
fn restored_log_rejects_duplicate_next_sequence() {
    use regia_phys_core::world_snapshot::{WorldCommand, WorldCommandLog};
    let mut log = WorldCommandLog::new();
    log.push(0, WorldCommand::Step { dt: 0.0 })
        .expect("valid test fixture");
    let mut bytes = state::to_bytes(&log).expect("valid test fixture");
    bytes[..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(state::from_bytes::<WorldCommandLog>(&bytes, DetReadLimits::DEFAULT).is_err());
}
#[test]
fn maximum_island_removal_counter_is_rejected() {
    use regia_phys_core::state::DetReader;
    use regia_phys_core::world_snapshot::TAG_ISLANDS;
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    let mut ids = Vec::new();
    for x in [0.0, 0.9] {
        ids.push(
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.0, 0.0),
                    ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                ))
                .expect("valid test fixture"),
        );
    }
    world.step(1.0 / 60.0);
    assert_eq!(world.touching_contact_count(), 1);
    let mut raw = state::to_bytes(&world).expect("valid test fixture");
    let (_, sections) = parse_sections(&raw).expect("valid test fixture");
    let sec = sections
        .iter()
        .find(|s| s.tag == TAG_ISLANDS)
        .expect("valid test fixture");
    let mut r = DetReader::new(
        &raw[sec.payload_offset..sec.payload_end()],
        DetReadLimits::DEFAULT,
    )
    .expect("valid test fixture");
    let n = r.length().expect("valid test fixture");
    let mut offsets = Vec::new();
    for _ in 0..n {
        let alive = r.bool().expect("valid test fixture");
        r.i32().expect("valid test fixture");
        r.i32().expect("valid test fixture");
        r.seq(|r| r.i32()).expect("valid test fixture");
        r.seq(|r| Ok([r.i32()?, r.i32()?, r.i32()?]))
            .expect("valid test fixture");
        if alive {
            offsets.push(sec.payload_offset + r.position());
        }
        r.i32().expect("valid test fixture");
    }
    for value in [i32::MIN, -1, i32::MAX / 2 + 1, i32::MAX] {
        for &pos in &offsets {
            raw[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
        }
        rejects_world_body_and_valid_integrity_frame(&raw);
    }
    for value in [0i32, 1, i32::MAX / 2] {
        for &pos in &offsets {
            raw[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut restored: World =
            state::from_bytes(&raw, DetReadLimits::DEFAULT).expect("bounded removal count");
        restored.set_linear_velocity(ids[0], Vec3::new(-100.0, 0.0, 0.0));
        restored.set_linear_velocity(ids[1], Vec3::new(100.0, 0.0, 0.0));
        for _ in 0..3 {
            restored.step(1.0 / 60.0);
        }
        restored.validate().expect("valid after separation");
        let bytes = state::to_bytes(&restored).expect("save after separation");
        state::from_bytes::<World>(&bytes, DetReadLimits::DEFAULT).expect("restore after separation");
    }
}

#[test]
fn restored_log_appends_saves_and_reloads() {
    use regia_phys_core::world_snapshot::{WorldCommand, WorldCommandLog};
    let mut log = WorldCommandLog::new();
    log.push(0, WorldCommand::Step { dt: 0.0 })
        .expect("valid test fixture");
    let bytes = state::to_bytes(&log).expect("valid test fixture");
    let mut restored: WorldCommandLog =
        state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("valid test fixture");
    restored
        .push(1, WorldCommand::Step { dt: 0.0 })
        .expect("valid test fixture");
    let bytes = state::to_bytes(&restored).expect("valid test fixture");
    let reloaded: WorldCommandLog =
        state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("valid test fixture");
    assert_eq!(reloaded, restored);
    assert_eq!(reloaded.entries()[1].seq, 1);
    for next_seq in [0u32, 1] {
        let mut invalid = bytes.clone();
        invalid[..4].copy_from_slice(&next_seq.to_le_bytes());
        assert!(state::from_bytes::<WorldCommandLog>(&invalid, DetReadLimits::DEFAULT).is_err());
    }
    assert!(restored.push(0, WorldCommand::Step { dt: 0.0 }).is_err());
    assert_eq!(state::to_bytes(&restored).expect("valid test fixture"), bytes);
}

#[test]
fn command_sequence_exhaustion_never_wraps_or_corrupts_a_log() {
    use regia_phys_core::world_snapshot::{WorldCommand, WorldCommandLog};
    let mut log = WorldCommandLog::new();
    log.push(0, WorldCommand::Step { dt: 0.0 })
        .expect("valid test fixture");
    let mut bytes = state::to_bytes(&log).expect("valid test fixture");
    bytes[..4].copy_from_slice(&(u32::MAX - 1).to_le_bytes());
    let mut restored: WorldCommandLog =
        state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("valid test fixture");
    restored
        .push(1, WorldCommand::Step { dt: 0.0 })
        .expect("valid test fixture");
    assert_eq!(restored.entries()[1].seq, u32::MAX - 1);
    let before = state::to_bytes(&restored).expect("valid test fixture");
    assert!(restored.push(2, WorldCommand::Step { dt: 0.0 }).is_err());
    assert_eq!(state::to_bytes(&restored).expect("valid test fixture"), before);
    assert_eq!(
        state::from_bytes::<WorldCommandLog>(&before, DetReadLimits::DEFAULT).expect("valid test fixture"),
        restored
    );
    // The second entry's sequence cannot equal or exceed its next sequence.
    let last_seq = state::to_bytes(&log).expect("valid test fixture").len() + 8;
    bytes = before;
    bytes[last_seq..last_seq + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(state::from_bytes::<WorldCommandLog>(&bytes, DetReadLimits::DEFAULT).is_err());
    let mut empty = state::to_bytes(&WorldCommandLog::new()).expect("valid test fixture");
    empty[..4].copy_from_slice(&1u32.to_le_bytes());
    assert!(state::from_bytes::<WorldCommandLog>(&empty, DetReadLimits::DEFAULT).is_err());
}

#[test]
fn step_counter_ceiling_stays_restorable_after_multiple_steps() {
    let mut raw = state::to_bytes(&World::new(WorldDef::default())).expect("valid test fixture");
    let (_, sections) = parse_sections(&raw).expect("valid test fixture");
    let pos = sections
        .iter()
        .find(|s| s.tag == TAG_STEP)
        .expect("valid test fixture")
        .payload_offset;
    raw[pos..pos + 8].copy_from_slice(&(u64::MAX - 2).to_le_bytes());
    let mut restored: World = state::from_bytes(&raw, DetReadLimits::DEFAULT).expect("valid test fixture");
    for _ in 0..3 {
        restored.step(0.0);
    }
    assert_eq!(restored.step_count(), u64::MAX - 1);
    let raw = state::to_bytes(&restored).expect("valid test fixture");
    assert!(state::from_bytes::<World>(&raw, DetReadLimits::DEFAULT).is_ok());
}

#[test]
fn reachable_contact_self_cycles_are_rejected() {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        ..WorldDef::default()
    });
    for x in [0.0, 0.9] {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, 0.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("valid test fixture");
    }
    world.step(0.0);
    let mut raw = state::to_bytes(&world).expect("valid test fixture");
    let (_, sections) = parse_sections(&raw).expect("valid test fixture");
    let pos = sections
        .iter()
        .find(|s| s.tag == TAG_CONTACTS)
        .expect("valid test fixture")
        .payload_offset;
    for (offset, key) in [(21, 0i32), (25, 0), (33, 1), (37, 1)] {
        raw[pos + offset..pos + offset + 4].copy_from_slice(&key.to_le_bytes());
    }
    rejects_world_body_and_valid_integrity_frame(&raw);
}

#[test]
fn mesh_contact_cache_honors_read_limits_without_overallocating() {
    use regia_phys_core::narrow::mesh_contact::MeshContactCache;
    use regia_phys_core::state::DetWriter;

    let mut w = DetWriter::new();
    // No query pose, then the query bounds.
    w.bool(false);
    for v in [0.0f32, 0.0, 0.0, 1.0, 1.0, 1.0] {
        w.f32(v);
    }
    // Forged entry count exceeding `limits.max_len`, with zero trailing entry bytes.
    w.u32(10_000);
    let raw = w.into_bytes().expect("valid test fixture");
    let limits = DetReadLimits {
        max_bytes: 65_536,
        max_len: 128,
    };
    let err = state::from_bytes::<MeshContactCache>(&raw, limits)
        .expect_err("forged triangle cache length must hit length_limit");
    assert_eq!(err.code(), "length_limit");
}

#[test]
fn nested_compound_tag_is_rejected_without_recursing() {
    use regia_phys_core::state::DetWriter;

    // Outer Shape::Compound (6), 1 child, inner Shape::Compound (6), truncated right after the tag:
    // rejecting nested compounds on the tag returns `bad_value` without recursing to `truncated`.
    let mut w = DetWriter::new();
    w.u32(6);
    w.u32(1);
    w.u32(6);
    let short_raw = w.into_bytes().expect("valid test fixture");
    let err = state::from_bytes::<Shape>(&short_raw, DetReadLimits::DEFAULT)
        .expect_err("nested compound tag must be rejected immediately");
    assert_eq!(err.code(), "bad_value");

    // Deeply nested compound headers must fail immediately at depth 1 without exhausting the stack.
    let mut deep = DetWriter::new();
    for _ in 0..512 {
        deep.u32(6);
        deep.u32(1);
    }
    let deep_raw = deep.into_bytes().expect("valid test fixture");
    let err = state::from_bytes::<Shape>(&deep_raw, DetReadLimits::DEFAULT)
        .expect_err("deeply nested compound payload must be rejected");
    assert_eq!(err.code(), "bad_value");
}

#[test]
fn forged_mesh_and_compound_lengths_fail_without_overallocating() {
    use regia_phys_core::geom::compound::Compound;
    use regia_phys_core::geom::mesh::MeshData;
    use regia_phys_core::state::DetWriter;

    // MeshData opens with the degenerate-triangle count and then the vertex count: forge a vertex
    // count under the reader's length cap with no vertex bytes behind it.
    let mut mesh_w = DetWriter::new();
    for v in [0u32, 16_000_000] {
        mesh_w.u32(v);
    }
    let mesh_raw = mesh_w.into_bytes().expect("valid test fixture");
    let err = state::from_bytes::<MeshData>(&mesh_raw, DetReadLimits::DEFAULT)
        .expect_err("truncated mesh with forged node count must fail");
    assert_eq!(err.code(), "truncated");

    let mut comp_w = DetWriter::new();
    comp_w.u32(65_535);
    let comp_raw = comp_w.into_bytes().expect("valid test fixture");
    let err = state::from_bytes::<Compound>(&comp_raw, DetReadLimits::DEFAULT)
        .expect_err("truncated compound with forged child count must fail");
    assert_eq!(err.code(), "truncated");
}

#[test]
fn hostile_mesh_data_with_missing_per_triangle_or_ring_arrays_is_rejected() {
    use std::sync::Arc;

    use regia_phys_core::geom::mesh::{Mesh, MeshData};

    let base = MeshData::create_grid(2, 2, 1.0, 1, true).expect("valid test fixture");
    assert!(!base.flags.is_empty());
    assert!(!base.material_indices.is_empty());
    assert!(!base.vertex_ring_starts.is_empty());
    assert!(!base.vertex_ring_cliff_counts.is_empty());

    let mut missing_flags = base.clone();
    missing_flags.flags.clear();

    let mut missing_mats = base.clone();
    missing_mats.material_indices.clear();

    let mut missing_cliffs = base;
    missing_cliffs.vertex_ring_cliff_counts.clear();

    for bad_mesh in [missing_flags, missing_mats, missing_cliffs] {
        let mut world = World::new(WorldDef::default());
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(bad_mesh)))),
            ))
            .expect("valid test fixture");
        let raw = state::to_bytes(&world).expect("valid test fixture");
        rejects_world_body_and_valid_integrity_frame(&raw);
    }
}

#[test]
fn hostile_height_field_with_non_finite_bounds_is_rejected() {
    use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
    use regia_phys_core::geom::tri_source::HeightField;

    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 1.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::Mul(1.0e38),
        ..GridFrame::default()
    };
    let grid =
        HeightGrid::new(frame, HeightInterp::Bilinear, 2, 2, vec![10.0; 4]).expect("valid test fixture");
    let hf = HeightField::from_grid(grid).expect("valid test fixture");
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::height_field(hf)),
        ))
        .expect("valid test fixture");
    let raw = state::to_bytes(&world).expect("valid test fixture");
    rejects_world_body_and_valid_integrity_frame(&raw);
}
