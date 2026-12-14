// SPDX-License-Identifier: MPL-2.0
//! C14 `fixed_chunks_match_oracle`: the integer debris rule set
//! ([`regia_phys_core::debris::fixed`]) under [`FixedDebrisParams::compat_fixture`] with
//! `ChunkCollide::GroundClampOnly`, and the integer height edits
//! ([`regia_phys_core::geom::height_edit`]) on a height grid, against the oracle copies in
//! `tests/oracle/fixed_chunks.rs`.
//!
//! Pins the chunk step (100,000 seeded steps, including saturating extremes, settled chunks and
//! non-finite gravity and ground), the per-tick chunk pass with its pre-step floor sample and
//! settle-hold check (2,000 seeded worlds), the unit conversions, and the crater and berm edits
//! (10,000 seeded edits). Integers compare exactly; `f32` values compare by `to_bits`.
//!
//! A failure is a Regia bug. Re-baselining is a product decision under ADR-14832 and needs a version bump.

// The oracle stays a verbatim copy: items the contract does not call are not dead code to remove,
// and its `f32::sqrt` and `f32::max` are the reference arithmetic the contract compares against.
#[path = "../oracle/fixed_chunks.rs"]
#[allow(dead_code)]
#[expect(
    clippy::disallowed_methods,
    reason = "verbatim oracle: its std f32 calls are the reference values"
)]
mod oracle;

use regia_phys_core::debris::fixed::{
    FixedChunkPose, FixedDebris, FixedDebrisChunk, FixedDebrisParams, horizontal_radius_m, m_to_mm, mm_to_m,
    orientation_rad, step_fixed_chunk, velocity_m_s,
};
use regia_phys_core::debris::{ChunkId, DebrisFloor, DebrisFloorSample};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::height_edit::{HeightEditLimits, cone_dig, ring_raise};
use regia_phys_core::linalg::Vec3;

use crate::SplitMix64;

const STEP_CASES: usize = 25_000;
const STEPS_PER_CASE: usize = 4;
const WORLDS: usize = 2_000;
const EDITS: usize = 10_000;

/// A floor whose height is a pure function of `(x, z)`, the oracle's sampler.
struct FnFloor<F: Fn(f32, f32) -> f32>(F);

impl<F: Fn(f32, f32) -> f32> DebrisFloor for FnFloor<F> {
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        Some(DebrisFloorSample {
            height: (self.0)(pos.x, pos.z),
            normal: Vec3::Y,
        })
    }

    fn rest_floor(&self, x: f32, z: f32, _y_ref: f32, _hull_half_height: f32) -> Option<f32> {
        Some((self.0)(x, z))
    }
}

fn pick(rng: &mut SplitMix64, table: &[f32]) -> f32 {
    table[(rng.next_u64() % table.len() as u64) as usize]
}

fn edge_i32(rng: &mut SplitMix64, span: i32) -> i32 {
    match rng.next_u64() % 16 {
        0 => i32::MAX,
        1 => i32::MIN,
        2 => 0,
        3 => -1,
        4 => 1,
        _ => {
            let span = i64::from(span);
            (rng.next_u64() % (2 * span as u64 + 1)) as i64 as i32 - span as i32
        }
    }
}

fn gravity(rng: &mut SplitMix64) -> f32 {
    const G: [f32; 12] = [
        9.81,
        1.6,
        0.0,
        -0.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        1.0e-40,
        -9.81,
        3.71,
        24.79,
        1.0e6,
    ];
    if rng.next_u64().is_multiple_of(2) {
        pick(rng, &G)
    } else {
        (rng.next_u64() % 40_000) as f32 * 0.001 - 10.0
    }
}

fn ground(rng: &mut SplitMix64) -> f32 {
    const Y: [f32; 9] = [
        0.0,
        -0.0,
        f32::NAN,
        f32::INFINITY,
        1.0e-40,
        -1.0e-40,
        0.0005,
        -0.0005,
        1.0e5,
    ];
    if rng.next_u64().is_multiple_of(3) {
        pick(rng, &Y)
    } else {
        (rng.next_u64() % 200_000) as f32 * 0.001 - 100.0
    }
}

fn random_info(rng: &mut SplitMix64) -> oracle::ChunkInfo {
    let mut info = oracle::ChunkInfo::default();
    // Near the ground most of the time so the floor branch runs.
    for axis in 0..3 {
        info.pos_mm[axis] = edge_i32(rng, 200_000);
        info.vel_q[axis] = edge_i32(rng, 700_000);
        info.ang_mrad[axis] = edge_i32(rng, 7_000);
        info.spin_q[axis] = edge_i32(rng, 40_000);
        info.half_mm[axis] = (rng.next_u64() % 4_000) as i32 - 500;
    }
    if !rng.next_u64().is_multiple_of(3) {
        info.vel_q[0] = (rng.next_u64() % 3_000) as i32 - 1_500;
        info.vel_q[1] = (rng.next_u64() % 3_000) as i32 - 1_500;
        info.vel_q[2] = (rng.next_u64() % 3_000) as i32 - 1_500;
        info.spin_q[0] = (rng.next_u64() % 6_000) as i32 - 3_000;
        info.pos_mm[1] = (rng.next_u64() % 4_000) as i32 - 1_000;
    }
    info.settled = rng.next_u64().is_multiple_of(10);
    info.settle_ticks = (rng.next_u64() % 256) as u8;
    if rng.next_u64().is_multiple_of(2) {
        info.settle_ticks %= 10;
    }
    info
}

fn to_chunk(id: u64, info: &oracle::ChunkInfo) -> FixedDebrisChunk {
    let mut c = FixedDebrisChunk::new(
        ChunkId(id),
        info.pos_mm,
        info.vel_q,
        info.ang_mrad,
        info.spin_q,
        info.half_mm,
    );
    c.set_settle_state(info.settled, info.settle_ticks);
    c
}

fn assert_same(case: usize, ours: &FixedDebrisChunk, theirs: &oracle::ChunkInfo) {
    assert_eq!(ours.pos_mm(), theirs.pos_mm, "case {case}: pos");
    assert_eq!(ours.vel_q(), theirs.vel_q, "case {case}: vel");
    assert_eq!(ours.ang_mrad(), theirs.ang_mrad, "case {case}: ang");
    assert_eq!(ours.spin_q(), theirs.spin_q, "case {case}: spin");
    assert_eq!(ours.half_mm(), theirs.half_mm, "case {case}: half");
    assert_eq!(ours.settled(), theirs.settled, "case {case}: settled");
    assert_eq!(
        ours.settle_ticks(),
        theirs.settle_ticks,
        "case {case}: settle ticks"
    );
}

fn bits3(v: [f32; 3]) -> [u32; 3] {
    [v[0].to_bits(), v[1].to_bits(), v[2].to_bits()]
}

#[test]
fn fixed_chunks_match_oracle() {
    let params = FixedDebrisParams::compat_fixture();
    let mut rng = SplitMix64::new(0xC14_0001);
    for case in 0..STEP_CASES {
        let mut theirs = random_info(&mut rng);
        let mut ours = to_chunk(case as u64, &theirs);
        for _ in 0..STEPS_PER_CASE {
            let g = gravity(&mut rng);
            let y = ground(&mut rng);
            oracle::step(&mut theirs, g, y);
            step_fixed_chunk(&mut ours, &params, g, &FnFloor(move |_, _| y));
            assert_same(case, &ours, &theirs);
        }
        // Conversions on the stepped state.
        for axis in 0..3 {
            assert_eq!(
                mm_to_m(theirs.pos_mm[axis]).to_bits(),
                oracle::mm_to_m(theirs.pos_mm[axis]).to_bits()
            );
        }
        assert_eq!(
            bits3(orientation_rad(theirs.ang_mrad)),
            bits3(oracle::orientation_rad(theirs.ang_mrad))
        );
        assert_eq!(
            bits3(velocity_m_s(theirs.vel_q, &params)),
            bits3(oracle::velocity_m_s(theirs.vel_q))
        );
        assert_eq!(
            horizontal_radius_m(theirs.half_mm, &params).to_bits(),
            oracle::horizontal_radius_m(theirs.half_mm).to_bits()
        );
        let m = f32::from_bits(rng.next_u64() as u32);
        assert_eq!(m_to_mm(m), oracle::m_to_mm(m), "m_to_mm({m:e})");
    }

    // The per-tick chunk pass: pre-step floor sample, step, settle hold, pose write.
    for world in 0..WORLDS {
        let count = 1 + (rng.next_u64() % 12) as usize;
        let g = gravity(&mut rng);
        let tilt_x = (rng.next_u64() % 200) as f32 * 0.001 - 0.1;
        let tilt_z = (rng.next_u64() % 200) as f32 * 0.001 - 0.1;
        let lift = ground(&mut rng);
        let floor_fn = move |x: f32, z: f32| x * tilt_x + z * tilt_z + lift;
        let hold_mask = rng.next_u64() % 4;
        let hold =
            move |pos: [f32; 3], radius: f32| (pos[0].to_bits() ^ radius.to_bits()) & 3 == hold_mask as u32;

        let mut entities = Vec::with_capacity(count);
        let mut sys = FixedDebris::new(params);
        for k in 0..count {
            let info = random_info(&mut rng);
            let id = (k as u32) * 3 + 1;
            entities.push(oracle::Entity {
                entity_id: id,
                chunk: Some(info),
                ..oracle::Entity::default()
            });
            sys.insert(to_chunk(u64::from(id), &info));
        }
        let mut poses: Vec<FixedChunkPose> = Vec::new();
        for _ in 0..10 {
            let mut their_hold = hold;
            oracle::advance_chunks(&mut entities, g, &floor_fn, &mut their_hold);
            let mut our_hold = |_id: ChunkId, pos: [f32; 3], radius: f32| hold(pos, radius);
            sys.advance(g, &FnFloor(floor_fn), &mut our_hold, &mut poses);
            let stepped: Vec<u32> = poses.iter().map(|p| p.id.0 as u32).collect();
            let mut expected_stepped = Vec::new();
            for (k, e) in entities.iter().enumerate() {
                let info = e.chunk.as_ref().map(|c| *c).unwrap_or_default();
                let chunk = &sys.chunks()[k];
                assert_eq!(chunk.id(), ChunkId(u64::from(e.entity_id)));
                assert_same(world, chunk, &info);
                if let Some(p) = poses.iter().find(|p| p.id == chunk.id()) {
                    expected_stepped.push(e.entity_id);
                    assert_eq!(bits3(p.position_m), bits3(e.position), "world {world}: position");
                    assert_eq!(
                        bits3(p.orientation_rad),
                        bits3(e.orientation),
                        "world {world}: orientation"
                    );
                    assert_eq!(
                        bits3(p.velocity_m_s),
                        bits3(e.velocity),
                        "world {world}: velocity"
                    );
                    assert_eq!(
                        p.radius_m.to_bits(),
                        e.collision_radius.to_bits(),
                        "world {world}: radius"
                    );
                }
            }
            assert_eq!(stepped, expected_stepped);
        }
    }
}

#[test]
fn fixed_chunks_height_edits_match_oracle() {
    let limits = HeightEditLimits::compat_fixture();
    let mut rng = SplitMix64::new(0xC14_0002);
    let mut done = 0usize;
    while done < EDITS {
        let side = 2 + (rng.next_u64() % 38) as usize;
        let base = (rng.next_u64() % 4_000) as i32 - 2_000;
        let mut theirs: Vec<i32> = (0..side * side)
            .map(|i| base + ((i as u64).wrapping_mul(rng.next_u64()) % 701) as i32 - 350)
            .collect();
        let samples: Vec<f32> = theirs.iter().map(|&mm| oracle::mm_to_m(mm)).collect();
        let Ok(mut grid) = HeightGrid::new(GridFrame::default(), HeightInterp::Bilinear, side, side, samples)
        else {
            panic!("grid {side}x{side}");
        };
        for _ in 0..50 {
            let cx = (rng.next_u64() % (side as u64 + 20)) as i32 - 10;
            let cz = (rng.next_u64() % (side as u64 + 20)) as i32 - 10;
            let radius = match rng.next_u64() % 8 {
                0 => 0,
                _ => (rng.next_u64() % 16) as u32,
            };
            let depth = match rng.next_u64() % 10 {
                0 => 0,
                1 => u32::MAX,
                2 => 0x8000_0000,
                3 => 900_000 + (rng.next_u64() % 2_000_000) as u32,
                _ => (rng.next_u64() % 6_000) as u32,
            };
            let (a, b) = if rng.next_u64().is_multiple_of(2) {
                (
                    oracle::dig_crater(&mut theirs, side, cx, cz, radius, depth),
                    cone_dig(&mut grid, cx, cz, radius, depth, &limits),
                )
            } else {
                (
                    oracle::raise_berm(&mut theirs, side, cx, cz, radius, depth),
                    ring_raise(&mut grid, cx, cz, radius, 2, depth, &limits),
                )
            };
            assert_eq!(a, b, "edit {done}: dirty list");
            for (i, &mm) in theirs.iter().enumerate() {
                let (ix, iz) = (i % side, i / side);
                assert_eq!(
                    grid.raw_samples()[iz * side + ix].to_bits(),
                    oracle::mm_to_m(mm).to_bits(),
                    "edit {done}: sample ({ix}, {iz})"
                );
            }
            done += 1;
        }
    }
}
