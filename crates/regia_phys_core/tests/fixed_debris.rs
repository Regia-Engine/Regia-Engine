// SPDX-License-Identifier: MPL-2.0
//! The integer debris rule set ([`regia_phys_core::debris::fixed`], ADR-14925): settling on flat
//! ground, gravity, dirty-list re-settle after a height edit, and the hand-off between the
//! ground-clamp tier and the rigid tier (rest carries across within one millimeter quantum; a wall
//! stops a chunk only in the rigid tier).
//!
//! Chunks are synthetic pieces; numbers come from [`FixedDebrisParams::compat_fixture`], the test
//! fixture values.

use regia_phys_core::debris::fixed::{
    FixedChunkPose, FixedDebris, FixedDebrisChunk, FixedDebrisParams, step_fixed_chunk,
};
use regia_phys_core::debris::{
    ChunkCollide, ChunkId, ChunkKindSpec, DebrisConfig, DebrisSystem, FlatFloor, SpawnOutcome, TerrainFloor,
};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::height_edit::{HeightEditLimits, cone_dig, dirty_cells};
use regia_phys_core::{BodyDef, BodyType, Material, Mode, PinnedLibm, Shape, ShapeDef, Vec3, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn piece(id: u64, pos_mm: [i32; 3], half_mm: [i32; 3]) -> FixedDebrisChunk {
    FixedDebrisChunk::new(ChunkId(id), pos_mm, [0; 3], [0; 3], [0; 3], half_mm)
}

#[test]
fn fixed_debris_piece_settles_on_flat_ground() {
    let params = FixedDebrisParams::compat_fixture();
    let half = [700, 450, 300];
    let mut c = piece(1, [0, half[1] + 2000, 0], half);
    for _ in 0..600 {
        step_fixed_chunk(&mut c, &params, 9.81, &FlatFloor::at(0.0));
    }
    assert!(c.settled());
    assert_eq!(c.pos_mm()[1], half[1]);
    assert_eq!(c.vel_q(), [0, 0, 0]);
    assert_eq!(c.spin_q(), [0, 0, 0]);
}

#[test]
fn fixed_debris_extreme_tick_rate_steps_without_overflow() {
    // `tick_hz²` passes `i64::MAX`; gravity per tick then truncates to nothing.
    let params = FixedDebrisParams {
        tick_hz: u32::MAX,
        ..FixedDebrisParams::compat_fixture()
    };
    let mut c = piece(1, [0, 5000, 0], [500, 500, 500]);
    step_fixed_chunk(&mut c, &params, 9.81, &FlatFloor::at(0.0));
    assert_eq!(c.vel_q(), [0, 0, 0]);
    assert_eq!(c.pos_mm(), [0, 5000, 0]);
}

#[test]
fn fixed_debris_low_gravity_keeps_a_piece_airborne_longer() {
    let params = FixedDebrisParams::compat_fixture();
    let air_ticks = |g: f32| {
        let mut c = piece(1, [0, 5000, 0], [500, 500, 500]);
        let mut air = 0;
        for _ in 0..300 {
            if c.pos_mm()[1] > 500 {
                air += 1;
            }
            step_fixed_chunk(&mut c, &params, g, &FlatFloor::at(0.0));
        }
        air
    };
    let high_air = air_ticks(9.81);
    let low_air = air_ticks(1.6);
    assert!(low_air > high_air, "low {low_air} vs high {high_air}");
}

fn flat_grid(side: usize, spacing: f32) -> HeightGrid {
    let frame = GridFrame {
        spacing,
        ..GridFrame::default()
    };
    match HeightGrid::new(frame, HeightInterp::Bilinear, side, side, vec![0.0; side * side]) {
        Ok(g) => g,
        Err(e) => panic!("grid: {e:?}"),
    }
}

/// Settle two pieces on a flat grid, dig a crater under one, feed the edit's dirty list back:
/// only the piece over the crater wakes, falls in and settles on the new floor.
fn resettle_run() -> (Vec<FixedDebrisChunk>, usize, Vec<(i32, i32)>) {
    let params = FixedDebrisParams::compat_fixture();
    let mut grid = flat_grid(17, 1.0);
    let mut sys = FixedDebris::new(params);
    sys.insert(piece(1, [8000, 1200, 8000], [250, 250, 250]));
    sys.insert(piece(2, [2000, 1200, 2000], [250, 250, 250]));
    let mut poses: Vec<FixedChunkPose> = Vec::new();
    let mut never = |_: ChunkId, _: [f32; 3], _: f32| false;
    for _ in 0..300 {
        sys.advance(9.81, &TerrainFloor(&grid), &mut never, &mut poses);
    }
    assert!(sys.chunks().iter().all(|c| c.settled() && c.pos_mm()[1] == 250));

    let limits = HeightEditLimits::compat_fixture();
    let edited = cone_dig(&mut grid, 8, 8, 3, 1500, &limits);
    let cells = dirty_cells(&edited, &grid);
    let woken = sys.notify_dirty_cells(&cells, grid.frame());
    assert!(!sys.chunks()[0].settled(), "the piece over the crater wakes");
    assert!(sys.chunks()[1].settled(), "the far piece stays asleep");
    for _ in 0..300 {
        sys.advance(9.81, &TerrainFloor(&grid), &mut never, &mut poses);
    }
    (sys.chunks().to_vec(), woken, edited)
}

#[test]
fn fixed_debris_resettles_on_the_dirty_list() {
    let (chunks, woken, edited) = resettle_run();
    assert_eq!(woken, 1);
    assert!(edited.contains(&(8, 8)));
    let center = &chunks[0];
    assert!(center.settled());
    // The crater center is 1.5 m down: the piece rests on it, a quarter meter above.
    assert_eq!(center.pos_mm()[1], -1500 + 250);
    assert_eq!(chunks[1].pos_mm()[1], 250);
    // Same edits and dirty list, same result, run to run.
    let again = resettle_run();
    assert_eq!(again.0, chunks);
    assert_eq!(again.2, edited);
}

fn rigid_system() -> DebrisSystem {
    let mut sys = DebrisSystem::new(
        WorldDef {
            mode: Mode::Strict,
            ..WorldDef::default()
        },
        DebrisConfig::default(),
    );
    let plane = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
    if sys
        .world_mut()
        .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, plane))
        .is_err()
    {
        panic!("ground plane");
    }
    sys
}

fn rest_material() -> Material {
    Material {
        friction: 0.8,
        restitution: 0.0,
        ..Material::default()
    }
}

#[test]
fn fixed_debris_rest_carries_across_the_tier_hand_off() {
    let params = FixedDebrisParams::compat_fixture();
    let half = [250, 250, 250];

    // Ground clamp tier to rigid tier.
    let mut fixed = FixedDebris::new(params);
    fixed.insert(piece(7, [1000, 900, -500], half));
    let mut poses = Vec::new();
    let mut never = |_: ChunkId, _: [f32; 3], _: f32| false;
    for _ in 0..240 {
        fixed.advance(9.81, &FlatFloor::at(0.0), &mut never, &mut poses);
    }
    assert!(fixed.chunks()[0].settled());
    let Some(handed) = fixed.hand_off(ChunkId(7)) else {
        panic!("chunk 7 is live");
    };
    assert!(fixed.chunks().is_empty());
    assert_eq!(handed.velocity_m_s, [0.0; 3]);
    let mut sys = rigid_system();
    let h = handed.half_extents_m;
    let req = handed.spawn_request(
        ChunkKindSpec::rigid(Shape::cuboid(h[0], h[1], h[2]), 800.0, rest_material()),
        &PinnedLibm,
    );
    let SpawnOutcome::Spawned(id) = sys.spawn_chunk(req, &PinnedLibm) else {
        panic!("rigid spawn");
    };
    for _ in 0..240 {
        sys.step(DT, &FlatFloor::at(0.0), &PinnedLibm);
    }
    let Some(pose) = sys.query_chunk_pose(id, &FlatFloor::at(0.0), &PinnedLibm) else {
        panic!("rigid pose");
    };
    assert_eq!(pose.collide, ChunkCollide::Full);
    assert!(pose.resting, "at rest in the rigid tier");
    for axis in 0..3 {
        let d = (pose.position.to_array()[axis] - handed.position_m[axis]).abs();
        assert!(d <= 0.001, "axis {axis} moved {d} m across the hand-off");
    }

    // Rigid tier back to the ground clamp tier.
    let back = FixedDebrisChunk::at_rest(ChunkId(8), pose.position.to_array(), [0.0; 3], half, &params);
    let mut fixed = FixedDebris::new(params);
    fixed.insert(back);
    let before = fixed.chunks()[0].pos_mm();
    for _ in 0..60 {
        fixed.advance(9.81, &FlatFloor::at(0.0), &mut never, &mut poses);
    }
    let c = &fixed.chunks()[0];
    assert!(c.settled(), "at rest in the ground clamp tier");
    for (axis, (now, was)) in c.pos_mm().iter().zip(before).enumerate() {
        assert!((now - was).abs() <= 1, "axis {axis}");
    }
}

#[test]
fn fixed_debris_wall_needs_the_rigid_tier() {
    let params = FixedDebrisParams::compat_fixture();
    let half = [200, 200, 200];
    // Thrown at 6 m/s toward +x from 2 m up, so it crosses x = 2.5 m before landing (ground
    // friction would stop a chunk thrown along the floor short of the wall); the wall face is at
    // x = 2 m and spans y = 0..4 m.
    let vel_q = [(6000 * 1024) / 60, 0, 0];
    let start = FixedDebrisChunk::new(ChunkId(3), [0, 2200, 0], vel_q, [0; 3], [0; 3], half);

    // Ground clamp only: the step knows the floor height and nothing else.
    let mut clamp = FixedDebris::new(params);
    clamp.insert(start);
    let mut poses = Vec::new();
    let mut never = |_: ChunkId, _: [f32; 3], _: f32| false;
    for _ in 0..60 {
        clamp.advance(9.81, &FlatFloor::at(0.0), &mut never, &mut poses);
    }
    assert!(clamp.chunks()[0].pos_mm()[0] > 2500, "passes through the wall");

    // Handed to the rigid tier the same throw stops at the wall.
    let mut fixed = FixedDebris::new(params);
    fixed.insert(start);
    let Some(handed) = fixed.hand_off(ChunkId(3)) else {
        panic!("chunk 3 is live");
    };
    let mut sys = rigid_system();
    let wall = ShapeDef::new(Shape::cuboid(0.25, 2.0, 4.0));
    if sys
        .world_mut()
        .create_body(&BodyDef::new(BodyType::Static, Vec3::new(2.25, 2.0, 0.0), wall))
        .is_err()
    {
        panic!("wall");
    }
    let h = handed.half_extents_m;
    let req = handed.spawn_request(
        ChunkKindSpec::rigid(Shape::cuboid(h[0], h[1], h[2]), 800.0, rest_material()),
        &PinnedLibm,
    );
    let SpawnOutcome::Spawned(id) = sys.spawn_chunk(req, &PinnedLibm) else {
        panic!("rigid spawn");
    };
    for _ in 0..60 {
        sys.step(DT, &FlatFloor::at(0.0), &PinnedLibm);
    }
    let Some(pose) = sys.query_chunk_pose(id, &FlatFloor::at(0.0), &PinnedLibm) else {
        panic!("rigid pose");
    };
    assert!(
        pose.position.x < 2.0,
        "stopped by the wall at x = {}",
        pose.position.x
    );
}
