// SPDX-License-Identifier: MPL-2.0
//! Strict goldens for the height grid and the displacement field (spec 142 § 4.2, § 4.3, ADR-14207).
//!
//! Each function's outputs over a fixed sweep fold, raw bits included (zero sign, NaN payload), into
//! one word. The words are locked: every supported target (x86-64, aarch64, any OS) must print the
//! same line. A function whose word moves has changed its bits, and every lockstep sim reading it
//! would desync against an older build. The test also prints one `regia-det-golden` report line per
//! word, which `cargo xtask det-golden` requires on every leg and compares across legs.

use regia_phys_core::field::{
    DisplacementField, DisplacementWave, FrontCut, GradientNoise1d, LatticeGradients, Noise1d, NoiseFade,
    WaveProfile, gradient_noise_1d,
};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::height::{
    Diagonal, DiagonalTie, DisplacedGrid, GridConvention, GridFrame, HeightGrid, HeightInterp, PeakBound,
    Scale, TriangleForm, normal,
};
use regia_phys_core::hash::Mix;
use regia_phys_core::{DetMath, PortableTrig};

/// Seed of every golden mix: `RGGEOGLD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGGEOGLD");

/// Ticks per second of the golden field.
const TICK_HZ: u32 = 30;

/// The field's current tick.
const TICK: u64 = 900;

/// A 33 x 29 grid with samples from -4 m to 24 m (some below zero, so the margin's `|lowest|` term is in
/// play), 2.5 m spacing, mirrored or not; the `SpanN` grids take a non-default peak bound.
fn grid(interp: HeightInterp, mirror_x: bool, convention: GridConvention) -> HeightGrid {
    let (cols, rows) = (33usize, 29usize);
    let samples = (0..rows)
        .flat_map(|iz| (0..cols).map(move |ix| ((ix * 37 + iz * 91 + ix * iz * 7) % 113) as f32 * 0.25 - 4.0))
        .collect();
    let frame = GridFrame {
        origin: [-40.0, 17.5],
        spacing: 2.5,
        mirror_x,
        height_scale: Scale::IDENTITY,
        convention,
    };
    let g = match HeightGrid::new(frame, interp, cols, rows, samples) {
        Ok(g) => g,
        Err(e) => panic!("the golden grid is valid: {e}"),
    };
    match convention {
        GridConvention::SpanNMinus1 => g,
        GridConvention::SpanN => g.with_peak_bound(PeakBound {
            tile_cells: 5,
            pad_cells: 1,
            relative: 3e-5,
            absolute: 2e-4,
            ..PeakBound::REGIA
        }),
    }
}

/// The grids every height word reads: each interpolation and triangle rule, mirrored and not, both
/// conventions.
fn grids() -> Vec<HeightGrid> {
    let tri = |diagonal, tie, form| HeightInterp::TwoTriangle { diagonal, tie, form };
    let mut out = Vec::new();
    for interp in [
        HeightInterp::Bilinear,
        HeightInterp::two_triangle(Diagonal::Rising),
        HeightInterp::two_triangle(Diagonal::Falling),
        tri(Diagonal::Rising, DiagonalTie::Second, TriangleForm::Corner),
        tri(Diagonal::Falling, DiagonalTie::Second, TriangleForm::Barycentric),
        tri(Diagonal::CheckerRising, DiagonalTie::First, TriangleForm::Corner),
        tri(
            Diagonal::CheckerFalling,
            DiagonalTie::Second,
            TriangleForm::Corner,
        ),
    ] {
        for mirror_x in [false, true] {
            for convention in [GridConvention::SpanNMinus1, GridConvention::SpanN] {
                out.push(grid(interp, mirror_x, convention));
            }
        }
    }
    out
}

/// Query points over the grid, past its edges, and at the edge values.
fn points() -> Vec<(f32, f32)> {
    let mut out: Vec<(f32, f32)> = (0..61)
        .flat_map(|a| (0..53).map(move |b| (-46.0 + a as f32 * 1.537, 11.0 + b as f32 * 1.613)))
        .collect();
    out.extend([
        (-40.0, 17.5),
        (40.0, 87.5),
        (-0.0, 0.0),
        (f32::MAX, 20.0),
        (20.0, f32::MIN),
        (f32::INFINITY, 20.0),
        (20.0, f32::NAN),
    ]);
    out
}

/// A field of rings and fronts with every profile, near and on the grid, some past their life.
fn field() -> DisplacementField {
    let mut waves = Vec::new();
    for k in 0..24u32 {
        let kf = k as f32;
        let mut w = DisplacementWave {
            centre: [-30.0 + kf * 2.75, 20.0 + (k % 7) as f32 * 9.0],
            start_tick: TICK - u64::from(k * 23 % 200),
            radius: 6.0 + (k % 5) as f32 * 4.0,
            max_height: 1.5 + (k % 3) as f32 * 2.25,
            ramp_up: 0.5 + (k % 4) as f32 * 0.5,
            ramp_down: 1.0 + (k % 3) as f32 * 0.75,
            half_width: 2.0 + (k % 2) as f32 * 3.0,
            start_fade: (k % 3) as f32 * 4.0,
            profile: [
                WaveProfile::Bell,
                WaveProfile::RaisedCosine,
                WaveProfile::CosineSquared,
                WaveProfile::Bell,
            ][(k % 4) as usize],
            front_cut: [FrontCut::ByProfile, FrontCut::Cut, FrontCut::Round][(k / 4 % 3) as usize],
            ..DisplacementWave::default()
        };
        if k % 3 != 0 {
            let (dx, dz) = ((k % 5) as f32 - 2.0, (k % 4) as f32 - 1.5);
            let len = dx * dx + dz * dz;
            // A unit direction, through the provider's square root. A front is bounded only while
            // `|d|^2 - 1` is within `1e-4` of 0, and the field builds its `WaveIndex` only while every
            // live wave is bounded, so the field words sum through the index. `dz` is never 0, so `len`
            // is at least 0.25.
            let inv = 1.0 / DetMath::sqrt(&PortableTrig, len);
            w.dir = Some([dx * inv, dz * inv]);
            w.speed = 4.0 + kf * 1.5;
            w.life = 2.0 + (k % 4) as f32;
            w.start_offset = (k % 2) as f32 * 3.0;
        }
        waves.push(w);
    }
    DisplacementField::new(TICK, TICK_HZ, waves)
}

/// One locked word per entry of [`NAMES`].
fn words() -> [u64; 12] {
    let grids = grids();
    let pts = points();
    let field = field();
    let mut out = [0u64; 12];
    let mut fold = |slot: usize, f: &mut dyn FnMut(&mut Mix)| {
        let mut mix = Mix::new_raw(TAG ^ slot as u64);
        f(&mut mix);
        out[slot] = mix.finish();
    };
    fold(0, &mut |mix| {
        for g in &grids {
            pts.iter().for_each(|&(x, z)| mix.f32(g.base_height(x, z)));
        }
    });
    fold(1, &mut |mix| {
        for g in &grids {
            for &(x, z) in &pts {
                let [gx, gz] = g.base_gradient(x, z);
                mix.f32(gx);
                mix.f32(gz);
            }
        }
    });
    fold(2, &mut |mix| {
        for g in &grids {
            for &(x, z) in &pts {
                let [gx, gz] = g.footprint_gradient(x, z);
                mix.f32(gx);
                mix.f32(gz);
            }
        }
    });
    fold(3, &mut |mix| {
        for a in 0..41 {
            for b in 0..41 {
                let n = normal([-3.0 + a as f32 * 0.15, -3.0 + b as f32 * 0.15]);
                n.iter().for_each(|&c| mix.f32(c));
            }
        }
    });
    fold(4, &mut |mix| {
        for g in &grids {
            g.peaks().maxima().iter().for_each(|&m| mix.f32(m));
            for k in 0..200u32 {
                let kf = k as f32;
                let a = [-45.0 + kf * 0.43, -6.0 + (k % 13) as f32 * 2.5, 12.0 + kf * 0.37];
                let b = [
                    a[0] + 30.0 - (k % 9) as f32 * 7.0,
                    a[1] + 3.0,
                    a[2] + 25.0 - (k % 11) as f32 * 5.0,
                ];
                match g.peak_between(a, b) {
                    Some(p) => {
                        mix.u64(1);
                        mix.f32(p);
                    }
                    None => mix.u64(0),
                }
                let d = [0.6, -0.05 + (k % 5) as f32 * 0.02, 0.8];
                let run = g.above_run(a, d, (k % 4) as usize, (k % 7) as usize, 8 + (k % 16) as usize);
                mix.u64(u64::from(run));
            }
        }
    });
    fold(5, &mut |mix| {
        pts.iter().for_each(|&(x, z)| mix.f32(field.displacement(x, z)));
    });
    fold(6, &mut |mix| {
        for t in [TICK - 150, TICK - 7, TICK, TICK + 31] {
            pts.iter()
                .for_each(|&(x, z)| mix.f32(field.displacement_at(x, z, t)));
        }
    });
    fold(7, &mut |mix| {
        pts.iter().for_each(|&(x, z)| mix.f32(field.rise_rate(x, z)));
    });
    fold(8, &mut |mix| {
        for step in [2.5f32, 0.5] {
            for &(x, z) in &pts {
                let [gx, gz] = field.gradient(x, z, step);
                mix.f32(gx);
                mix.f32(gz);
            }
        }
    });
    fold(9, &mut |mix| {
        for w in field.waves() {
            for k in 0..120u32 {
                let age = -0.5 + k as f32 * 0.071;
                let (x, z) = (
                    w.centre[0] + (k % 17) as f32 * 1.3,
                    w.centre[1] - (k % 13) as f32 * 1.7,
                );
                mix.f32(w.displacement_at_age(x, z, age));
                mix.f32(w.age_at(f64::from(k) * 1.37 + 700.0, 1.0 / TICK_HZ as f32));
            }
        }
    });
    fold(10, &mut |mix| {
        for g in &grids {
            let ground = DisplacedGrid {
                grid: g,
                field: &field,
            };
            for &(x, z) in &pts {
                mix.f32(ground.height(x, z).unwrap_or(f32::NAN));
                let [gx, gz] = ground.gradient(x, z).unwrap_or([f32::NAN; 2]);
                mix.f32(gx);
                mix.f32(gz);
                let [fx, fz] = ground.footprint_gradient(x, z);
                mix.f32(fx);
                mix.f32(fz);
            }
        }
    });
    fold(11, &mut |mix| {
        let perm: [u8; 256] = core::array::from_fn(|i| ((i * 167 + 13) % 256) as u8);
        for k in 0..6000u32 {
            mix.f32(gradient_noise_1d(-1500.0 + f64::from(k) * 0.513_7, &perm));
        }
        for x in [
            0.0,
            -0.0,
            255.999,
            1.0e18,
            -1.0e18,
            f64::MAX,
            f64::MIN,
            f64::INFINITY,
            f64::NAN,
        ] {
            mix.f32(gradient_noise_1d(x, &perm));
        }
        let short: [u8; 97] = core::array::from_fn(|i| ((i * 31 + 5) % 97) as u8);
        let table: [f64; 256] = core::array::from_fn(|i| (i as f64 - 120.0) * 0.007_5);
        let variants = [
            GradientNoise1d {
                fade: NoiseFade::Cubic,
                amplitude: 1.5,
                ..GradientNoise1d::regia(&short)
            },
            GradientNoise1d {
                gradients: LatticeGradients::Table(&table),
                fade: NoiseFade::Linear,
                amplitude: 1.0,
                ..GradientNoise1d::regia(&perm)
            },
            GradientNoise1d {
                gradients: LatticeGradients::Linear {
                    scale: 0.011,
                    offset: -1.4,
                },
                ..GradientNoise1d::regia(&short)
            },
        ];
        for n in &variants {
            for k in 0..2000u32 {
                mix.f32(n.sample(-700.0 + f64::from(k) * 0.731_3));
            }
        }
    });
    out
}

/// What each word folds.
const NAMES: [&str; 12] = [
    "base_height",
    "base_gradient",
    "footprint_gradient",
    "normal",
    "peaks",
    "displacement",
    "displacement_at",
    "rise_rate",
    "field_gradient",
    "wave_at_age",
    "displaced_grid",
    "gradient_noise_1d",
];

/// Prefix of a det-golden report line (`cargo xtask det-golden` reads every line that starts with it).
const REPORT_PREFIX: &str = "regia-det-golden ";

/// The det-golden scenario of the word `i`: `phys_geom_` and its [`NAMES`] entry.
fn scenario(i: usize) -> String {
    format!("phys_geom_{}", NAMES[i])
}

/// One det-golden report line for word `i`. The cross-target runner requires a line for every scenario
/// on every leg and holds them to one hash across legs; the word itself is that hash, so two legs'
/// lines match when their words do. The status is `ok` while the word equals its lock and `diverged`
/// once it moves.
fn report_line(i: usize, word: u64) -> String {
    let agrees = word == LOCKED[i];
    format!(
        "{REPORT_PREFIX}{{\"scenario\":\"{}\",\"target\":\"{}-{}\",\"status\":\"{}\",\"hash\":\"{word:016x}\",\
         \"agrees_with_reference\":{agrees}}}",
        scenario(i),
        std::env::consts::ARCH,
        std::env::consts::OS,
        if agrees { "ok" } else { "diverged" },
    )
}

/// Every word reports one scenario of its own, named after it, with the word as its hash and the
/// target the test ran as: `ok` against the lock, and `diverged` with `agrees_with_reference` false
/// once it moves. The names are protocol identifiers (lowercase ascii, digits and `_`) and distinct.
#[test]
fn every_word_reports_one_det_golden_scenario() {
    let ok = report_line(5, LOCKED[5]);
    let head = format!(
        "regia-det-golden {{\"scenario\":\"phys_geom_displacement\",\"target\":\"{}-{}\",\"status\":\"ok\",\
         \"hash\":\"{:016x}\",\"agrees_with_reference\":true}}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        LOCKED[5]
    );
    assert_eq!(ok, head);
    let moved_word = LOCKED[5] ^ 1;
    let moved = report_line(5, moved_word);
    assert!(
        moved.ends_with(&format!(
            "\"status\":\"diverged\",\"hash\":\"{moved_word:016x}\",\"agrees_with_reference\":false}}"
        )),
        "{moved}"
    );
    assert_eq!(
        moved.split_once(',').map(|(s, _)| s),
        Some("regia-det-golden {\"scenario\":\"phys_geom_displacement\"")
    );
    let names: Vec<String> = (0..NAMES.len()).map(scenario).collect();
    let distinct: std::collections::BTreeSet<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(distinct.len(), names.len(), "{names:?}");
    assert!(
        names.iter().all(|n| n
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')),
        "{names:?}"
    );
}

/// The golden field has its wave index, and the index does real work over the golden points: it leaves
/// waves out at more than half of them and lists two or more at over a thousand, so the field words are
/// sums of a subset in the cell's order. A field whose index listed every wave everywhere, or never
/// more than one, would fold the full sum in one order or none that could change, and a change to the
/// index, its cells or the per-cell sum order could move no locked word. The indexed sums must equal
/// the full sums bit for bit at every golden point on both cached ticks.
#[test]
fn the_golden_field_sums_through_the_wave_index() {
    let field = field();
    let index = field
        .index()
        .expect("every front direction is a unit vector, so every live wave is bounded");
    let total = field.waves().len();
    let pts = points();
    let (mut partial, mut shared) = (0usize, 0usize);
    for &(x, z) in &pts {
        for tick in [field.tick(), field.tick().saturating_sub(1)] {
            assert_eq!(
                field.displacement_at(x, z, tick).to_bits(),
                field.displacement_unindexed(x, z, tick).to_bits(),
                "indexed/full fixture sum at ({x}, {z}), tick {tick}"
            );
        }
        let Some(listed) = index.at(x, z) else {
            continue;
        };
        partial += usize::from(listed.len() < total);
        shared += usize::from(listed.len() >= 2);
    }
    assert!(
        partial * 2 > pts.len(),
        "{partial} of {} points list fewer than all {total} waves",
        pts.len()
    );
    assert!(
        shared > 1000,
        "{shared} of {} points list two or more waves",
        pts.len()
    );
}

/// Prints the words as one line (visible with `--nocapture`, so two targets can be compared side by
/// side) and as one det-golden report line per word, then checks them against the locked ones. The
/// lines come first, so a leg whose word moved still reports the moved hash.
#[test]
fn height_grid_and_displacement_field_golden() {
    // The field words are indexed sums only while the field has its index. Without one every query sums
    // every wave, and a change to the index, its cells or the per-cell sum order moves no word.
    assert!(
        field().index().is_some(),
        "the golden field must build its wave index: every front direction is a unit vector"
    );
    let got = words();
    let line: Vec<String> = got.iter().map(|w| format!("{w:#018x}")).collect();
    println!("det-math-golden phys-geom [{}]", line.join(", "));
    for (i, word) in got.iter().enumerate() {
        println!("{}", report_line(i, *word));
    }
    for (i, name) in NAMES.iter().enumerate() {
        assert_eq!(got[i], LOCKED[i], "{name} moved: [{}]", line.join(", "));
    }
}

/// The locked words, in [`NAMES`] order: printed by this test on x86-64 Linux and on aarch64 (a static
/// Android ELF under qemu-user), where they are identical.
const LOCKED: [u64; 12] = [
    0xca481af6f4dbfb47,
    0xa454c8afd0999795,
    0x914aabcac046589d,
    0x88f4f225f24338e0,
    0x4b2b133e6642e1b6,
    0x78e68ba15b055b76,
    0xe55e4c351c6245cf,
    0x9bede7859e2fac86,
    0x2b634164323b5f6e,
    0x6fe9b433b346fe23,
    0xf42bbb4734bf6b6a,
    0x0ccc4dbdbb3a1e35,
];
