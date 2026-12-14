// SPDX-License-Identifier: MPL-2.0
//! Strict goldens for the convex collision geometry (`regia_phys_core::geom`, ADR-14206).
//!
//! Fixed point sets, built with fixed params, fold into one word per scenario: the collision model's
//! encoded bytes (raw `f32` bits, so zero sign and rounding count) and, for the hull scenario, the
//! `f64` vertices, faces and outside distance. The words are locked: every supported target (x86-64,
//! aarch64, any OS) must print the same lines. A build whose words move builds different shapes.

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams, greedy_hull};
use regia_phys_core::hash::Mix;
use regia_phys_core::{DetMath, PinnedLibm, PortableTrig};
use rng::Rng;

/// Seed of every golden mix: `RGGEGOLD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGGEGOLD");

/// Coarse params a game that wants cheap hulls might pick: 32 vertices, 2 cm tolerance, 10 cm slabs.
const COARSE: HullParams = HullParams {
    max_vertices: 32,
    tolerance: 0.02,
    flat_thickness: 0.1,
};

/// A 2 x 1 x 4 box.
fn slab_box() -> Vec<[f32; 3]> {
    let mut corners = Vec::new();
    for x in [-1.0f32, 1.0] {
        for y in [0.0f32, 1.0] {
            for z in [-2.0f32, 2.0] {
                corners.push([x, y, z]);
            }
        }
    }
    corners
}

/// `n` points in a lumpy ellipsoid shell, from `seed`.
fn cloud(seed: u64, n: usize) -> Vec<[f32; 3]> {
    let mut rng = Rng::new(seed);
    (0..n)
        .map(|_| {
            let x = rng.f32() * 2.0 - 1.0;
            let y = rng.f32() * 2.0 - 1.0;
            let z = rng.f32() * 2.0 - 1.0;
            let shell = 0.6 + 0.4 * rng.f32();
            [x * 3.0 * shell, y * 1.5 * shell, z * 2.0 * shell]
        })
        .collect()
}

/// A flat 7 x 5 grid in the plane x = 0.25: a fin the build thickens.
fn fin() -> Vec<[f32; 3]> {
    let mut points = Vec::new();
    for i in 0..7 {
        for j in 0..5 {
            points.push([0.25, i as f32 * 0.125, j as f32 * 0.2 - 0.4]);
        }
    }
    points
}

/// The encoded bytes of a model of the given parts, folded into one word.
fn model_word(slot: u64, parts: &[(&str, Vec<[f32; 3]>, HullParams)]) -> u64 {
    let parts = parts
        .iter()
        .map(|(name, points, params)| ConvexPart::from_points(name, points, params).expect("a part"))
        .collect();
    let model = CollisionModel::from_parts(parts).expect("a model");
    let mut mix = Mix::new_raw(TAG ^ slot);
    mix.bytes(&model.encode().expect("encodes"));
    mix.finish()
}

/// One word per scenario, in the order of [`LOCKED`].
fn words() -> [u64; 8] {
    let d = HullParams::default();
    let mut out = [
        model_word(0, &[("box", slab_box(), d)]),
        model_word(1, &[("cloud", cloud(1, 2000), d)]),
        model_word(2, &[("cloud", cloud(1, 2000), COARSE)]),
        model_word(3, &[("fin", fin(), d)]),
        model_word(
            4,
            &[
                ("box", slab_box(), COARSE),
                ("fin", fin(), COARSE),
                ("cloud", cloud(2, 300), COARSE),
            ],
        ),
        0,
        0,
        0,
    ];
    // Many small builds across budgets and tolerances: each part's encoded bytes and the outside
    // distance `from_points_with` reports.
    let mut mix = Mix::new_raw(TAG ^ 5);
    for seed in 0..64u64 {
        let params = HullParams {
            max_vertices: 4 + (seed as u32 % 13) * 5,
            tolerance: (seed % 4) as f32 * 0.01,
            flat_thickness: 0.05,
        };
        let points = cloud(100 + seed, 20 + (seed as usize % 7) * 30);
        let (part, outside) = ConvexPart::from_points_with("p", &points, &params).expect("a part");
        let model = CollisionModel::from_parts(vec![part]).expect("a model");
        mix.bytes(&model.encode().expect("encodes"));
        mix.f32(outside);
    }
    out[5] = mix.finish();
    // The f64 hull itself, before any rounding to f32.
    let mut mix = Mix::new_raw(TAG ^ 6);
    let points: Vec<[f64; 3]> = cloud(7, 500).iter().map(|p| p.map(f64::from)).collect();
    for (budget, tolerance) in [(8usize, 0.0f64), (24, 0.0), (64, 0.05), (500, 0.0)] {
        let (hull, outside) = greedy_hull(&points, budget, tolerance).expect("a hull");
        for v in &hull.vertices {
            v.iter().for_each(|c| mix.f64(*c));
        }
        for f in &hull.faces {
            f.iter().for_each(|i| mix.u64(*i as u64));
        }
        mix.f64(outside);
    }
    out[6] = mix.finish();
    // The shared `f64` square root the hull and the planes take (`DetMath::sqrt_f64`): both providers
    // over a sweep of magnitudes, subnormals, zeros, negatives, infinities and NaNs.
    let mut mix = Mix::new_raw(TAG ^ 7);
    let mut inputs = vec![
        0.0f64,
        -0.0,
        1.0,
        2.0,
        -1.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    inputs.push(f64::from_bits(0xfff8_0000_0000_1234));
    inputs.push(f64::from_bits(1));
    inputs.push(f64::MIN_POSITIVE);
    inputs.push(f64::MAX);
    let mut rng = Rng::new(7);
    for _ in 0..4096 {
        inputs.push(f64::from_bits(rng.next_u64() & 0x7fff_ffff_ffff_ffff));
    }
    for x in inputs {
        let a = PinnedLibm.sqrt_f64(x);
        assert_eq!(a.to_bits(), PortableTrig.sqrt_f64(x).to_bits(), "sqrt_f64({x:e})");
        mix.u64(a.to_bits());
    }
    out[7] = mix.finish();
    out
}

#[test]
fn collision_geometry_golden() {
    let got = words();
    let line: Vec<String> = got.iter().map(|w| format!("{w:#018x}")).collect();
    println!("geom-golden [{}]", line.join(", "));
    assert_eq!(got, LOCKED, "moved: [{}]", line.join(", "));
}

/// Scenario words: box, cloud (default), cloud (coarse), fin, three-part model, 64 small builds,
/// the `f64` hull, the shared `f64` square root.
const LOCKED: [u64; 8] = [
    0x7678_e927_4684_6757,
    0x1097_3c28_852a_9f10,
    0x4cd9_ed1c_79f7_4bdc,
    0x62ff_215f_5ab4_4f87,
    0xd3ea_8029_5d2f_4323,
    0xcc50_75ab_5752_1474,
    0x6e29_eaca_65d7_84f5,
    0x1418_3a29_e971_63a0,
];
