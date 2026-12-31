// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast goldens for layered ground queries, `FloorQuery`, terrain ray marching,
//! sphere/shape entry and `SegmentGrid` (spec 142 § 5, ADR-14301).
//!
//! Each scenario folds its outputs (raw float bits included) into one 64-bit word. Both
//! `Mode::Strict` and `Mode::Fast` must produce identical words on every supported target
//! (x86-64, aarch64, any OS).

mod pcg;
mod pcg_range;

use pcg::Rng;
use regia_phys_core::Mode;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::field::{DisplacementField, DisplacementWave, WaveProfile};
use regia_phys_core::geom::height::{DisplacedGrid, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};
use regia_phys_core::query::layered::{LayeredGround, ViewSpanParams, combine_fingerprints};
use regia_phys_core::query::segment_grid::{
    SegmentGrid, SegmentGridItem, SegmentGridParams, SegmentGridPhase,
};
use regia_phys_core::query::terrain_ray::{
    EntrySphere, RayMarchParams, shape_entry, sphere_entry, terrain_entry, terrain_ray_height,
};
use regia_phys_core::state;

/// Seed of every query golden mix: `RGQRYGD1` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGQRYGD1");

fn build_scene() -> (HeightGrid, StaticTriSet, DisplacementField) {
    let cols = 64;
    let rows = 64;
    let mut rng = Rng::new(0x5247_5152_5900_0001);
    let mut samples = vec![0.0f32; cols * rows];
    for iz in 0..rows {
        for ix in 0..cols {
            let x = ix as f32 * 5.0;
            let z = iz as f32 * 5.0;
            samples[iz * cols + ix] = 50.0
                + 20.0 * DetMath::sin(&PortableTrig, x * 0.02) * DetMath::cos(&PortableTrig, z * 0.017)
                + 6.0 * DetMath::sin(&PortableTrig, (x + z) * 0.035)
                + rng.f32() * 1.0;
        }
    }
    let frame = GridFrame {
        origin: [-160.0, -160.0],
        spacing: 5.0,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, samples).expect("golden terrain");

    let mut tris = Vec::new();
    let mut solid = Vec::new();
    for _ in 0..28 {
        let cx = rng.f32() * 200.0 - 100.0;
        let cy = rng.f32() * 80.0 + 10.0;
        let cz = rng.f32() * 200.0 - 100.0;
        let w = 14.0 + rng.f32() * 18.0;
        let d = 14.0 + rng.f32() * 18.0;
        let dy = rng.f32() * 4.0 - 2.0;
        tris.push([[cx, cy, cz], [cx + w, cy + dy, cz + d], [cx + w, cy, cz]]);
        tris.push([[cx, cy, cz], [cx, cy + dy, cz + d], [cx + w, cy + dy, cz + d]]);
    }
    for _ in 0..12 {
        let cx = rng.f32() * 200.0 - 100.0;
        let cy = rng.f32() * 70.0 + 25.0;
        let cz = rng.f32() * 200.0 - 100.0;
        solid.push([[cx, cy, cz], [cx + 18.0, cy, cz], [cx + 18.0, cy, cz + 18.0]]);
        solid.push([[cx, cy, cz], [cx + 18.0, cy, cz + 18.0], [cx, cy, cz + 18.0]]);
    }
    let holes = vec![
        vec![[-60.0, -60.0], [-20.0, -60.0], [-20.0, -20.0], [-60.0, -20.0]],
        vec![[20.0, 10.0], [60.0, 10.0], [60.0, 50.0], [20.0, 50.0]],
    ];
    let surfaces =
        StaticTriSet::build(&tris, &solid, &holes, LayeredGroundParams::default()).expect("golden surfaces");

    let wave = DisplacementWave {
        centre: [10.0, -15.0],
        start_tick: 0,
        dir: None,
        speed: 0.0,
        radius: 100.0,
        max_height: 5.0,
        ramp_up: 1.0,
        ramp_down: 3.0,
        start_offset: 0.0,
        life: 0.0,
        half_width: 45.0,
        start_fade: 0.0,
        profile: WaveProfile::Bell,
        ..DisplacementWave::default()
    };
    let field = DisplacementField::new(30, 30, vec![wave]);

    (grid, surfaces, field)
}

fn words(mode: Mode) -> [u64; 6] {
    let _fp = mode.enter_step();
    let (grid, surfaces, field) = build_scene();
    let params = LayeredGroundParams::default();
    let ground = LayeredGround::new(&grid, Some(&surfaces), params);

    let mut out = [0u64; 6];
    let mut fold = |slot: usize, f: &mut dyn FnMut(&mut Mix)| {
        let mut mix = Mix::new_raw(TAG ^ slot as u64);
        f(&mut mix);
        out[slot] = mix.finish();
    };

    // 0: Layered floor, floor_hit, motion carry, ride_gradient, floor_and_tilt, view_span, fingerprint.
    fold(0, &mut |mix| {
        let grid_fp = 0x5247_5152_5900_0099u64;
        mix.u64(combine_fingerprints(grid_fp, Some(surfaces.fingerprint())));
        mix.u64(ground.fingerprint(grid_fp));
        let mut rng = Rng::new(0x5247_5152_5900_0002);
        for _ in 0..600 {
            let p = [
                rng.f32() * 300.0 - 150.0,
                rng.f32() * 180.0 - 60.0,
                rng.f32() * 300.0 - 150.0,
            ];
            let to = [
                p[0] + rng.f32() * 12.0 - 6.0,
                p[1] + rng.f32() * 4.0 - 2.0,
                p[2] + rng.f32() * 12.0 - 6.0,
            ];
            ground.floor_hit(p).hash_into(mix);
            let (fy, fg) = ground.floor(p);
            mix.f32(fy);
            mix.f32(fg[0]);
            mix.f32(fg[1]);
            let (fam_y, fam_g) = ground.floor_after_motion(p, to);
            mix.f32(fam_y);
            mix.f32(fam_g[0]);
            mix.f32(fam_g[1]);
            let (ft_y, ft_r, ft_t) = ground.floor_and_tilt_after_motion(p, to);
            mix.f32(ft_y);
            for v in [ft_r[0], ft_r[1], ft_t[0], ft_t[1]] {
                mix.f32(v);
            }
            let rg = ground.ride_gradient(p, fy);
            mix.f32(rg[0]);
            mix.f32(rg[1]);
            let (vf, vc) = ground.view_span_with(p, ViewSpanParams::default());
            mix.f32(vf);
            vc.hash_into(mix);
        }
    });

    // 1: FloorQuery trait methods + Snapshot round-trip.
    fold(1, &mut |mix| {
        let mut rng = Rng::new(0x5247_5152_5900_0003);
        for i in 0..500usize {
            let xz = [rng.f32() * 280.0 - 140.0, rng.f32() * 280.0 - 140.0];
            let y = rng.f32() * 160.0 - 40.0;
            let under = ground.floor_under(xz, y);
            under.hash_into(mix);
            if i.is_multiple_of(50)
                && let Some(sample) = under
            {
                let bytes = state::snapshot(&sample, i as u64).expect("snap sample");
                let (tick, back): (u64, regia_phys_core::query::floor::FloorSample) =
                    state::restore(&bytes).expect("restore sample");
                mix.u64(tick);
                mix.u64(back.state_hash());
            }
            ground.floor_with_rule(xz, y, GroundRule::RawGrid).hash_into(mix);
            ground.nearest_floor(xz, y).hash_into(mix);
            ground.rest_floor(xz, y, 2.5).hash_into(mix);
            ground.ceiling_over(xz, y).hash_into(mix);
            mix.u64(u64::from(ground.layer_of_point([xz[0], y, xz[1]])));
        }
    });

    // 2: DisplacedGrid layered queries (terrain_in_reach displacement carry).
    fold(2, &mut |mix| {
        let displaced = DisplacedGrid {
            grid: &grid,
            field: &field,
        };
        let dg = LayeredGround::new(&displaced, Some(&surfaces), params);
        let mut rng = Rng::new(0x5247_5152_5900_0004);
        for _ in 0..500 {
            let p = [
                rng.f32() * 160.0 - 80.0,
                rng.f32() * 120.0 - 10.0,
                rng.f32() * 160.0 - 80.0,
            ];
            dg.floor_hit(p).hash_into(mix);
            dg.floor_under([p[0], p[2]], p[1]).hash_into(mix);
        }
    });

    // 3: solid_entry, terrain_entry, terrain_ray, terrain_ray_height.
    fold(3, &mut |mix| {
        let ray_params = RayMarchParams::default();
        let mut rng = Rng::new(0x5247_5152_5900_0005);
        for _ in 0..500 {
            let p0 = [
                rng.f32() * 280.0 - 140.0,
                rng.f32() * 130.0 - 10.0,
                rng.f32() * 280.0 - 140.0,
            ];
            let d = [
                rng.f32() * 180.0 - 90.0,
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 180.0 - 90.0,
            ];
            ground.solid_entry(p0, d).hash_into(mix);
            terrain_entry(Some(&grid), p0, d, ray_params).hash_into(mix);
            let range = rng.f32() * 220.0;
            match ground.terrain_ray(p0, d, range) {
                Some((dist, pt)) => {
                    mix.u64(1);
                    mix.f32(dist);
                    pt.hash_into(mix);
                }
                None => mix.u64(0),
            }
            match terrain_ray_height(Some(&grid), p0, d, range, ray_params) {
                Some((dist, pt)) => {
                    mix.u64(1);
                    mix.f32(dist);
                    pt.hash_into(mix);
                }
                None => mix.u64(0),
            }
        }
    });

    // 4: sphere_entry and shape_entry(&EntrySphere).
    fold(4, &mut |mix| {
        let mut rng = Rng::new(0x5247_5152_5900_0006);
        for _ in 0..1000 {
            let p0 = [
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
            ];
            let d = [
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
            ];
            let centre = [
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
                rng.f32() * 100.0 - 50.0,
            ];
            let radius = rng.f32() * 30.0 - 5.0;
            let pad = rng.f32() * 4.0;
            sphere_entry(p0, d, centre, radius).hash_into(mix);
            let sph = EntrySphere { centre, radius };
            shape_entry(&sph, p0, d, pad).hash_into(mix);
        }
    });

    // 5: SegmentGrid and SegmentGridPhase.
    fold(5, &mut |mix| {
        let mut rng = Rng::new(0x5247_5152_5900_0007);
        let mut items = Vec::with_capacity(400);
        for i in 0..400u32 {
            items.push(SegmentGridItem {
                slot: i * 2,
                x: rng.f32() * 4000.0 - 2000.0,
                z: rng.f32() * 4000.0 - 2000.0,
                reach: if i == 0 { 600.0 } else { rng.f32() * 30.0 },
            });
        }
        let mut sg = SegmentGrid::new(SegmentGridParams::default());
        sg.build(1, items.iter().copied());
        let mut phase = SegmentGridPhase::new(SegmentGridParams::default());
        phase.open();
        let mut scratch = Vec::new();
        for q in 0..500usize {
            let p0 = [rng.f32() * 4200.0 - 2100.0, 2.0, rng.f32() * 4200.0 - 2100.0];
            let d = [rng.f32() * 120.0 - 60.0, 0.0, rng.f32() * 120.0 - 60.0];
            let pad = if q.is_multiple_of(4) { 20.0 } else { 1.0 };
            match sg.query(p0, d, pad, &mut scratch) {
                Some(slots) => {
                    mix.u64(1);
                    mix.u64(slots.len() as u64);
                    for &s in slots {
                        mix.u64(u64::from(s));
                    }
                }
                None => mix.u64(0),
            }
            if q.is_multiple_of(10) {
                let pslots = phase.query(1, || items.iter().copied(), p0, d, pad, &mut scratch);
                mix.u64(pslots.map_or(0, |s| s.len() as u64 + 1));
            }
        }
    });

    out
}

const NAMES: [&str; 6] = [
    "queries.layered_floors",
    "queries.floor_query_trait",
    "queries.displaced_ground",
    "queries.solid_and_terrain_ray",
    "queries.sphere_and_shape_entry",
    "queries.segment_grid",
];

// Locked words: verified identical in Mode::Strict and Mode::Fast on x86-64 Linux and aarch64
// (qemu-aarch64).
const EXPECTED: [u64; 6] = [
    0x6cb5_2871_27d3_5a05,
    0x104e_fb6f_a23d_0037,
    0x96af_0491_6993_5611,
    0x32c8_0d55_e479_00ee,
    0xd1ed_2f11_4b4c_2ce7,
    0x5471_226f_cc66_7ffb,
];

#[test]
fn queries_strict_and_fast_goldens_are_locked() {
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
