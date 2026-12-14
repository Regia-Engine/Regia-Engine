// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast goldens for static triangles, spatial index, 2-D polygon helpers and mesh ground
//! (spec 142 § 4.3, ADR-14295).
//!
//! Each scenario folds its outputs (raw float bits included) into one word. Both `Mode::Strict` and
//! `Mode::Fast` must produce identical words on every supported target (x86-64, aarch64, any OS).

mod pcg;
mod pcg_range;

use pcg::Rng;
use pcg_range::RangeDraw;
use regia_phys_core::Mode;
use regia_phys_core::geom::poly2::{
    clip_slab, closest_xz, orient, point_segment_distance, polygon_contains, ride_axis, segment_distance,
    segment_polygon_distance,
};
use regia_phys_core::geom::tri_index::TriIndex;
use regia_phys_core::geom::tris::{
    LayeredGroundParams, MeshGroundParams, MeshGroundSet, PlacedTriangles, StaticTriSet, area2,
    extend_placement_key, height_on_tri, outward_ny,
};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::state;

/// Seed of every static-tris golden mix: `RGSTRIGD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGSTRIGD");

fn build_scene() -> (StaticTriSet, StaticTriSet, MeshGroundSet) {
    let mut rng = Rng::new(0x5247_5354_5249_0001);
    let mut tris = Vec::new();
    let mut solid = Vec::new();
    for _ in 0..48 {
        let cx = rng.f32() * 80.0 - 40.0;
        let cy = rng.f32() * 30.0 - 5.0;
        let cz = rng.f32() * 80.0 - 40.0;
        let t = [
            [cx, cy, cz],
            [
                cx + rng.f32() * 14.0 - 7.0,
                cy + rng.f32() * 3.0 - 1.5,
                cz + rng.f32() * 14.0 - 7.0,
            ],
            [
                cx + rng.f32() * 14.0 - 7.0,
                cy + rng.f32() * 3.0 - 1.5,
                cz + rng.f32() * 14.0 - 7.0,
            ],
        ];
        tris.push(t);
    }
    for _ in 0..24 {
        let cx = rng.f32() * 80.0 - 40.0;
        let cy = rng.f32() * 24.0;
        let cz = rng.f32() * 80.0 - 40.0;
        let t = [
            [cx, cy, cz],
            [
                cx + rng.f32() * 10.0 - 5.0,
                cy + rng.f32() * 10.0 - 5.0,
                cz + rng.f32() * 10.0 - 5.0,
            ],
            [
                cx + rng.f32() * 10.0 - 5.0,
                cy + rng.f32() * 10.0 - 5.0,
                cz + rng.f32() * 10.0 - 5.0,
            ],
        ];
        solid.push(t);
    }
    let holes = vec![
        vec![[-12.0, -12.0], [4.0, -10.0], [6.0, 5.0], [-10.0, 8.0]],
        vec![[10.0, -20.0], [26.0, -18.0], [22.0, -4.0]],
    ];
    let params = LayeredGroundParams::default();
    let base = StaticTriSet::build(&tris, &solid, &holes, params).expect("base scene");

    let extra_floor = [[[20.0, 8.0, 20.0], [32.0, 8.0, 20.0], [26.0, 9.0, 32.0]]];
    let extra_wall = [[[20.0, 0.0, 20.0], [32.0, 0.0, 20.0], [32.0, 8.0, 20.0]]];
    let extra_hole = vec![vec![[18.0, 18.0], [28.0, 18.0], [28.0, 28.0]]];
    let merged = base
        .merged_with_holes(&extra_floor, &extra_wall, &extra_hole)
        .expect("merged scene");

    let deck = vec![
        [[-4.0, 3.0, -4.0], [-4.0, 3.0, 4.0], [4.0, 3.0, 4.0]],
        [[-4.0, 3.0, -4.0], [4.0, 3.0, 4.0], [4.0, 3.0, -4.0]],
    ];
    let wall = vec![
        [[-4.0, 0.0, -4.0], [4.0, 0.0, -4.0], [4.0, 3.0, -4.0]],
        [[-4.0, 2.0, -4.0], [4.0, 2.0, 4.0], [-4.0, 2.0, 4.0]],
    ];
    let mg =
        MeshGroundSet::with_walls_and_params(vec![("ramp".into(), deck, wall)], MeshGroundParams::default())
            .expect("mesh ground");

    (base, merged, mg)
}

fn words(mode: Mode) -> [u64; 6] {
    let _fp = mode.enter_step();
    let (base, merged, mg) = build_scene();
    let mut out = [0u64; 6];
    let mut fold = |slot: usize, f: &mut dyn FnMut(&mut Mix)| {
        let mut mix = Mix::new_raw(TAG ^ slot as u64);
        f(&mut mix);
        out[slot] = mix.finish();
    };

    // 0: CSR layout, fingerprint, footprints, merged, changed_bounds, StateHash, Snapshot round-trip.
    fold(0, &mut |mix| {
        mix.u64(base.fingerprint());
        mix.u64(base.state_hash());
        mix.f32(base.low_y());
        for &v in base.csr_starts() {
            mix.u64(u64::from(v));
        }
        for &v in base.csr_items() {
            mix.u64(u64::from(v));
        }
        for (lo, hi) in base.footprints() {
            for c in [lo[0], lo[1], hi[0], hi[1]] {
                mix.f32(c);
            }
        }
        mix.u64(merged.fingerprint());
        mix.u64(merged.state_hash());
        for (lo, hi) in merged.changed_bounds(&base) {
            for c in [lo[0], lo[1], hi[0], hi[1]] {
                mix.f32(c);
            }
        }
        let bytes = state::snapshot(&base, 12).expect("snapshot");
        let (tick, back): (u64, StaticTriSet) = state::restore(&bytes).expect("restore");
        mix.u64(tick);
        mix.u64(back.state_hash());
    });

    // 1: Column queries: in_hole, highest_floor, standing_floor, overhead, floors_at, height_on_tri.
    fold(1, &mut |mix| {
        let mut rng = Rng::new(0x5247_5354_5249_0002);
        let mut floors = Vec::new();
        for _ in 0..800 {
            let x = rng.f32() * 100.0 - 50.0;
            let y = rng.f32() * 40.0 - 10.0;
            let z = rng.f32() * 100.0 - 50.0;
            let reach = rng.f32() * 40.0 - 5.0;
            mix.u64(u64::from(base.in_hole(x, z)));
            match base.highest_floor(x, z, reach) {
                Some((h, n)) => {
                    mix.u64(1);
                    mix.f32(h);
                    for c in n {
                        mix.f32(c);
                    }
                }
                None => mix.u64(0),
            }
            match base.standing_floor(x, z, reach) {
                Some(h) => {
                    mix.u64(1);
                    mix.f32(h);
                }
                None => mix.u64(0),
            }
            match base.overhead(x, z, y, 40.0) {
                Some(h) => {
                    mix.u64(1);
                    mix.f32(h);
                }
                None => mix.u64(0),
            }
            base.floors_at(x, z, &mut floors);
            mix.u64(floors.len() as u64);
            for &h in &floors {
                mix.f32(h);
            }
            if let Some(t) = base.triangle(0) {
                match height_on_tri(t.a(), t.b(), t.c(), x, z, base.params().edge_slack) {
                    Some(h) => {
                        mix.u64(1);
                        mix.f32(h);
                    }
                    None => mix.u64(0),
                }
            }
        }
    });

    // 2: Box/segment/existential queries: within, segment_hit, roof_near, wall_near.
    fold(2, &mut |mix| {
        let mut rng = Rng::new(0x5247_5354_5249_0003);
        let mut scratch = Vec::new();
        for _ in 0..600 {
            let x = rng.f32() * 90.0 - 45.0;
            let y = rng.f32() * 35.0 - 5.0;
            let z = rng.f32() * 90.0 - 45.0;
            let dx = rng.f32() * 40.0 - 20.0;
            let dy = rng.f32() * 30.0 - 15.0;
            let dz = rng.f32() * 40.0 - 20.0;
            match base.segment_hit([x, y, z], [dx, dy, dz], &mut scratch) {
                Some(t) => {
                    mix.u64(1);
                    mix.f32(t);
                }
                None => mix.u64(0),
            }
            mix.u64(u64::from(base.roof_near([x, y, z], 6.0, 2.0)));
            mix.u64(u64::from(base.wall_near(
                (x, z),
                (x + dx * 0.5, z + dz * 0.5),
                y,
                y + 4.0,
                1.5,
            )));
            base.within(x, z, x + 10.0, z + 10.0, &mut scratch);
            mix.u64(scratch.len() as u64);
            for &id in &scratch {
                mix.u64(u64::from(id));
            }
        }
    });

    // 3: TriIndex queries (query_box, query_column, any_in_box).
    fold(3, &mut |mix| {
        let mut rng = Rng::new(0x5247_5354_5249_0004);
        let mut scratch = Vec::new();
        for _ in 0..500 {
            let x = rng.f32() * 90.0 - 45.0;
            let y = rng.f32() * 30.0 - 5.0;
            let z = rng.f32() * 90.0 - 45.0;
            base.query_column(x, z, &mut scratch);
            mix.u64(scratch.len() as u64);
            for &id in &scratch {
                mix.u64(u64::from(id));
            }
            let lo = [x, y, z];
            let hi = [x + 12.0, y + 10.0, z + 12.0];
            base.query_box(lo, hi, &mut scratch);
            mix.u64(scratch.len() as u64);
            for &id in &scratch {
                mix.u64(u64::from(id));
            }
            let any = base.any_in_box(lo, hi, &mut |id| id.is_multiple_of(3));
            mix.u64(u64::from(any));
        }
    });

    // 4: poly2 helpers (clip_slab, closest_xz, polygon_contains, ride_axis, segment distances).
    fold(4, &mut |mix| {
        let mut rng = Rng::new(0x5247_5354_5249_0005);
        for _ in 0..800 {
            let tri = [
                [
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                ],
                [
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                ],
                [
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                    rng.f32() * 20.0 - 10.0,
                ],
            ];
            let y0 = rng.f32() * 12.0 - 6.0;
            let poly = clip_slab(&tri, y0, y0 + 4.0);
            mix.u64(poly.len() as u64);
            for p in poly.iter() {
                for c in p {
                    mix.f32(*c);
                }
            }
            let x = rng.f32() * 24.0 - 12.0;
            let z = rng.f32() * 24.0 - 12.0;
            let (d, (qx, qz)) = closest_xz(&poly, x, z);
            mix.f32(d);
            mix.f32(qx);
            mix.f32(qz);
            let a = (x, z);
            let b = (rng.f32() * 24.0 - 12.0, rng.f32() * 24.0 - 12.0);
            let c = (rng.f32() * 24.0 - 12.0, rng.f32() * 24.0 - 12.0);
            let e = (rng.f32() * 24.0 - 12.0, rng.f32() * 24.0 - 12.0);
            mix.f32(orient(a, b, c));
            mix.f32(point_segment_distance(a, b, c));
            mix.f32(segment_distance(a, b, c, e));
            mix.f32(segment_polygon_distance(&poly, a, b));
            let poly2d = [
                [tri[0][0], tri[0][2]],
                [tri[1][0], tri[1][2]],
                [tri[2][0], tri[2][2]],
            ];
            mix.u64(u64::from(polygon_contains(&poly2d, x, z)));
            mix.f32(ride_axis(y0, y0 + 1.2, y0 - 0.8, y0, 1.5, 0.5, 256.0));
        }
    });

    // 5: MeshGroundSet placement, batching, keys, outward_ny, area2, Snapshot.
    fold(5, &mut |mix| {
        let mut rng = Rng::new(0x5247_5354_5249_0006);
        mix.u64(mg.fingerprint());
        mix.u64(mg.state_hash());
        let mut placements = Vec::new();
        let mut key = 0xcbf2_9ce4_8422_2325u64;
        for idx in 0..40u32 {
            let pos = [
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 20.0 - 10.0,
                rng.f32() * 100.0 - 50.0,
            ];
            let mirror = if rng.range(0u32..3) == 0 { -1.0 } else { 1.0 };
            let basis = [[mirror, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
            key = extend_placement_key(key, idx, 0, pos, basis);
            placements.push((0usize, pos, basis));
        }
        mix.u64(key);
        let mut placed = PlacedTriangles::default();
        mg.place_batch(&placements, &mut placed);
        mix.u64(placed.floors.len() as u64);
        mix.u64(placed.walls.len() as u64);
        for t in placed.floors.iter().chain(&placed.walls) {
            mix.f32(outward_ny(t));
            mix.f32(area2(t));
            for p in t {
                for &c in p {
                    mix.f32(c);
                }
            }
        }
        let bytes = state::snapshot(&mg, 3).expect("mg snapshot");
        let (tick, back): (u64, MeshGroundSet) = state::restore(&bytes).expect("mg restore");
        mix.u64(tick);
        mix.u64(back.state_hash());
    });

    out
}

const NAMES: [&str; 6] = [
    "static_tris.csr_and_merge",
    "static_tris.column_queries",
    "static_tris.box_and_ray_queries",
    "static_tris.tri_index",
    "static_tris.poly2",
    "static_tris.mesh_ground",
];

// Locked words: verified identical in Mode::Strict and Mode::Fast on x86-64 Linux and aarch64
// (qemu-aarch64). Words 0 and 5 fold `StaticTriSet` and `MeshGroundSet` state hashes, which cover
// every behavior parameter (ADR-14355, ADR-14546).
const EXPECTED: [u64; 6] = [
    0xab44_a0ec_ed72_6c4f,
    0xf404_05bd_b851_b798,
    0x4ae8_dfc5_c1c4_0dd8,
    0xf9f0_526b_b729_5f8b,
    0x46eb_8359_db5c_a9b2,
    0x287d_dcf0_1a41_413e,
];

#[test]
fn static_tris_strict_and_fast_goldens_are_locked() {
    let strict = words(Mode::Strict);
    let fast = words(Mode::Fast);
    assert_eq!(
        strict, fast,
        "Strict and Fast must produce identical golden words"
    );
    let mut mismatches = Vec::new();
    for i in 0..NAMES.len() {
        if strict[i] != EXPECTED[i] {
            mismatches.push(format!(
                "{}: got 0x{:016x}, expected 0x{:016x}",
                NAMES[i], strict[i], EXPECTED[i]
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "golden word mismatch:\n{}",
        mismatches.join("\n")
    );
}
