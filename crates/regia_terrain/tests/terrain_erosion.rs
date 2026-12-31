// SPDX-License-Identifier: MPL-2.0
//! Whole-terrain erosion (spec 82 § 16, ADR-16079): settling, water, maps, regions and cancel.

#![allow(clippy::unwrap_used)]

use std::ops::ControlFlow;

use regia_terrain::generate::synthetic_mountains;
use regia_terrain::terrain_erosion::{
    EDITOR_EROSION_BUDGET, ErosionInput, ErosionMapSet, ErosionPreset, ErosionStage, ErosionWindow,
    RainPattern, TalusMaterial, TerrainErosion, TerrainErosionError, TerrainErosionMap, TerrainErosionParams,
    erode_terrain, terrain_erosion_peak_bytes,
};
use regia_terrain::{BakeError, MaskCurve};

const N: u32 = 65;

fn mountains(n: u32) -> Vec<f32> {
    synthetic_mountains(n, 256.0, 60.0, 0x5eed_0001)
}

/// A square plateau 12 m high with vertical sides.
fn block(n: u32) -> Vec<f32> {
    let (lo, hi) = (n * 3 / 8, n * 5 / 8);
    (0..n * n)
        .map(|i| {
            let (x, z) = (i % n, i / n);
            if (lo..hi).contains(&x) && (lo..hi).contains(&z) {
                12.0
            } else {
                0.0
            }
        })
        .collect()
}

fn settle_only() -> TerrainErosionParams {
    TerrainErosionParams {
        iterations: 0,
        ..ErosionPreset::SandSettle.params()
    }
}

fn run_full(heights: &[f32], n: u32, cell_m: f32, params: &TerrainErosionParams) -> TerrainErosion {
    let input = ErosionInput {
        heights,
        cell_m,
        material: None,
        mask: None,
        feather: 0,
    };
    let window = ErosionWindow::full([n, n]).unwrap();
    run(&input, &window, params).unwrap()
}

fn run(
    input: &ErosionInput<'_>,
    window: &ErosionWindow,
    params: &TerrainErosionParams,
) -> Result<TerrainErosion, TerrainErosionError> {
    erode_terrain(input, window, params, EDITOR_EROSION_BUDGET, &mut |_, _| {
        ControlFlow::Continue(())
    })
}

/// Steepest drop per meter between any two of the eight neighbors.
fn steepest(h: &[f32], n: u32, cell_m: f32) -> f64 {
    let n = n as usize;
    let mut worst = 0.0f64;
    for z in 0..n {
        for x in 0..n {
            for (dx, dz) in [(1isize, 0usize), (0, 1), (1, 1), (-1, 1)] {
                let (Some(x2), z2) = (x.checked_add_signed(dx), z + dz) else {
                    continue;
                };
                if x2 < n && z2 < n {
                    let drop = f64::from(h[z * n + x]) - f64::from(h[z2 * n + x2]);
                    let run = f64::from(cell_m) * ((dx * dx) as f64 + (dz * dz) as f64).sqrt();
                    worst = worst.max(drop.abs() / run);
                }
            }
        }
    }
    worst
}

fn bytes(out: &TerrainErosion) -> Vec<u8> {
    let mut b: Vec<u8> = out.heights.iter().flat_map(|v| v.to_le_bytes()).collect();
    for map in TerrainErosionMap::ALL {
        b.extend(out.maps.values(map).iter().flat_map(|v| v.to_le_bytes()));
    }
    b
}

#[test]
fn settling_leaves_no_slope_above_the_talus_angle() {
    let heights = block(N);
    let params = settle_only();
    let limit = f64::from(33.0f32.to_radians()).tan();
    assert!(
        steepest(&heights, N, 1.0) > 10.0,
        "the fixture starts with cliffs"
    );
    let out = run_full(&heights, N, 1.0, &params);
    assert!(out.stats.settled, "{:?}", out.stats);
    let slack = f64::from(params.settle_tolerance_m) + 1e-4;
    assert!(
        steepest(&out.heights, N, 1.0) <= limit + slack,
        "{} over {limit}",
        steepest(&out.heights, N, 1.0)
    );
    assert!(out.stats.changed > 0);
}

#[test]
fn settling_keeps_the_total_height() {
    for heights in [block(N), mountains(N)] {
        let out = run_full(&heights, N, 1.0, &settle_only());
        let (before, after) = (out.stats.height_sum_before, out.stats.height_sum_after);
        assert!(
            (after - before).abs() <= 1e-9 * before.abs().max(1.0),
            "{before} became {after}"
        );
        let moved = |map| -> f64 { out.maps.values(map).iter().map(|v| f64::from(*v)).sum() };
        let (rest, broke) = (
            moved(TerrainErosionMap::Talus),
            moved(TerrainErosionMap::SlopeFailure),
        );
        assert!(rest > 1.0, "nothing slid");
        assert!(
            (rest - broke).abs() < 1e-3 * rest,
            "{rest} at rest, {broke} broke away"
        );
    }
}

#[test]
fn a_stable_surface_is_left_alone() {
    let heights: Vec<f32> = (0..N * N).map(|i| (i % N) as f32 * 0.5).collect();
    let out = run_full(&heights, N, 1.0, &settle_only());
    assert_eq!(out.heights, heights);
    assert_eq!(out.stats.settle_sweeps, 1);
    assert_eq!(out.stats.changed, 0);
}

#[test]
fn rock_stands_steeper_than_sand() {
    let heights = block(N);
    let mut params = settle_only();
    params.material_talus_deg[1] = Some(TalusMaterial::Rock.angle_deg());
    // The left half is sand (0), the right half is rock (1).
    let material: Vec<u8> = (0..N * N).map(|i| u8::from(i % N > N / 2)).collect();
    let input = ErosionInput {
        heights: &heights,
        cell_m: 1.0,
        material: Some(&material),
        mask: None,
        feather: 0,
    };
    let out = run(&input, &ErosionWindow::full([N, N]).unwrap(), &params).unwrap();
    assert!(out.stats.settled, "{:?}", out.stats);
    let row = &out.heights[(N / 2 * N) as usize..][..N as usize];
    let steepest =
        |cols: std::ops::Range<usize>| cols.map(|x| (row[x + 1] - row[x]).abs()).fold(0.0f32, f32::max);
    let half = (N / 2) as usize;
    let (sand, rock) = (steepest(0..half - 1), steepest(half + 1..N as usize - 1));
    let (sand_tan, rock_tan) = (33.0f32.to_radians().tan(), 65.0f32.to_radians().tan());
    assert!(sand <= sand_tan + 0.01, "sand slope {sand}");
    assert!(
        rock > sand_tan * 1.5 && rock <= rock_tan + 0.01,
        "rock slope {rock}"
    );
}

#[test]
fn water_lays_down_what_it_dissolves() {
    for water_level in [None, Some(8.0)] {
        let params = TerrainErosionParams {
            iterations: 80,
            settle_every: 0,
            settle_sweeps: 0,
            water_level,
            ..ErosionPreset::RiverCarving.params()
        };
        let heights = mountains(N);
        let out = run_full(&heights, N, 4.0, &params);
        let s = out.stats;
        assert!(s.dissolved > 1.0, "{s:?}");
        assert!((s.dissolved - s.deposited).abs() < 1e-3 * s.dissolved, "{s:?}");
        assert!(
            (s.height_sum_after - s.height_sum_before).abs() < 1e-7 * s.height_sum_before.abs(),
            "{s:?}"
        );
    }
}

#[test]
fn the_maps_account_for_every_height_change() {
    let heights = mountains(N);
    for preset in ErosionPreset::ALL {
        let params = TerrainErosionParams {
            iterations: 60,
            settle_sweeps: 100,
            ..preset.params()
        };
        let out = run_full(&heights, N, 4.0, &params);
        let get = |map| out.maps.values(map);
        let (deposit, wear) = (get(TerrainErosionMap::Deposit), get(TerrainErosionMap::Wear));
        let (talus, failure) = (
            get(TerrainErosionMap::Talus),
            get(TerrainErosionMap::SlopeFailure),
        );
        let loose = get(TerrainErosionMap::Loose);
        for i in 0..heights.len() {
            let change = out.heights[i] - heights[i];
            let sum = deposit[i] - wear[i] + talus[i] - failure[i];
            assert!(
                (change - sum).abs() < 2e-3,
                "{}: sample {i} moved {change}, maps say {sum}",
                preset.id()
            );
            assert!((loose[i] - sum.max(0.0)).abs() < 2e-3);
            assert!(talus[i] == 0.0 || failure[i] == 0.0);
        }
    }
}

#[test]
fn maps_are_in_range_and_become_masks() {
    let out = run_full(&mountains(N), N, 4.0, &ErosionPreset::LightWeathering.params());
    for map in TerrainErosionMap::ALL {
        let values = out.maps.values(map);
        assert!(values.iter().all(|v| v.is_finite() && *v >= 0.0), "{}", map.id());
        assert!(values.iter().any(|v| *v > 0.0), "{} is empty", map.id());
        let stats = out.maps.stats(map);
        assert!(stats.min <= stats.p50 && stats.p50 <= stats.p95 && stats.p95 <= stats.max);
        assert!((0.0..=1.0).contains(&stats.coverage));
        let mask = out.maps.mask(map).unwrap();
        assert_eq!(mask.samples.len(), values.len());
        assert_eq!(TerrainErosionMap::from_id(map.id()), Some(map));
    }
    let wetness = TerrainErosionMap::Wetness;
    assert!(out.maps.values(wetness).iter().all(|v| *v <= 1.0));
    assert_eq!(out.maps.mask(wetness).unwrap().scale, 1.0, "wetness is absolute");
    assert_eq!(wetness.curve(), MaskCurve::Linear);
}

#[test]
fn ground_dries_out_above_the_water_line() {
    // A beach rising 1 m every 10 m, with the sea at 2 m.
    let n = 81u32;
    let heights: Vec<f32> = (0..n * n).map(|i| (i % n) as f32 * 0.1).collect();
    let params = TerrainErosionParams {
        water_level: Some(2.0),
        wet_reach_m: 8.0,
        wet_rise_m: 1.0,
        ..settle_only()
    };
    let out = run_full(&heights, n, 1.0, &params);
    let wet = out.maps.values(TerrainErosionMap::Wetness);
    let row = &wet[(n / 2 * n) as usize..][..n as usize];
    assert!(
        row[..20].iter().all(|v| *v == 1.0),
        "under water: {:?}",
        &row[..20]
    );
    assert!(
        row.windows(2).all(|w| w[1] <= w[0]),
        "dries monotonically: {row:?}"
    );
    let band = row.iter().filter(|v| **v > 0.0 && **v < 1.0).count();
    assert!((3..=8).contains(&band), "{band} samples of damp sand");
    assert!(row[30..].iter().all(|v| *v == 0.0));
}

#[test]
fn water_gathers_in_a_valley() {
    let n = 65u32;
    // A V-shaped valley that falls toward the last row.
    let heights: Vec<f32> = (0..n * n)
        .map(|i| {
            let (x, z) = ((i % n) as f32, (i / n) as f32);
            (x - 32.0).abs() * 0.5 + (64.0 - z) * 0.2
        })
        .collect();
    let out = run_full(&heights, n, 1.0, &ErosionPreset::LightWeathering.params());
    let at = |map, x: usize| out.maps.values(map)[40 * n as usize + x];
    assert!(at(TerrainErosionMap::Flow, 32) > 10.0 * at(TerrainErosionMap::Flow, 4));
    assert!(at(TerrainErosionMap::Wetness, 32) > 0.9);
    assert!(at(TerrainErosionMap::Wetness, 4) < 0.1);
}

#[test]
fn thin_water_cuts_less_than_deep_water() {
    let heights: Vec<f32> = (0..N * N).map(|i| (i % N) as f32 * 0.4).collect();
    let dissolved = |channel_depth_m: f32| {
        let params = TerrainErosionParams {
            iterations: 60,
            settle_every: 0,
            settle_sweeps: 0,
            channel_depth_m,
            ..ErosionPreset::LightWeathering.params()
        };
        run_full(&heights, N, 1.0, &params).stats.dissolved
    };
    let (unlimited, limited) = (dissolved(0.0), dissolved(100.0));
    assert!(
        limited > 0.0 && unlimited > 10.0 * limited,
        "{unlimited} {limited}"
    );
}

#[test]
fn a_still_pool_is_wet_but_is_not_flow() {
    // A round bowl: water runs down its sides and stands in the middle.
    let mid = (N / 2) as f32;
    let heights: Vec<f32> = (0..N * N)
        .map(|i| {
            let (x, z) = ((i % N) as f32 - mid, (i / N) as f32 - mid);
            (x * x + z * z) * 0.01
        })
        .collect();
    let params = TerrainErosionParams {
        rain_jitter: 0.0,
        ..ErosionPreset::LightWeathering.params()
    };
    let out = run_full(&heights, N, 1.0, &params);
    let at = |map, x: u32| out.maps.values(map)[(N / 2 * N + x) as usize];
    let side = at(TerrainErosionMap::Flow, N / 2 + 12);
    let pool = at(TerrainErosionMap::Flow, N / 2);
    assert!(side > 4.0 * pool, "side {side}, pool {pool}");
    assert!(at(TerrainErosionMap::Wetness, N / 2) > 0.9);
}

#[test]
fn a_region_run_keeps_its_surroundings() {
    let n = 97u32;
    let heights = mountains(n);
    let rect = [30, 34, 40, 36];
    let window = ErosionWindow::new([n, n], rect, 16).unwrap();
    assert_eq!(window.window, [14, 18, 72, 68]);
    assert_eq!(window.open, [true; 4]);
    let cut: Vec<f32> = (0..68 * 72)
        .map(|i| heights[((18 + i / 72) * n + 14 + i % 72) as usize])
        .collect();
    let mask: Vec<f32> = (0..40 * 36)
        .map(|i| if i % 40 < 20 { 1.0 } else { 0.0 })
        .collect();
    let input = ErosionInput {
        heights: &cut,
        cell_m: 2.5,
        material: None,
        mask: Some(&mask),
        feather: 6,
    };
    let out = run(&input, &window, &ErosionPreset::LightWeathering.params()).unwrap();
    assert_eq!(out.heights.len(), 40 * 36);
    let mut changed = 0;
    for z in 0..36u32 {
        for x in 0..40u32 {
            let i = (z * 40 + x) as usize;
            let before = heights[((34 + z) * n + 30 + x) as usize];
            if x == 0 || z == 0 || z == 35 || x >= 20 {
                assert_eq!(out.heights[i].to_bits(), before.to_bits(), "({x}, {z})");
            }
            changed += u32::from(out.heights[i] != before);
        }
    }
    assert!(changed > 300, "{changed} samples changed");
    let mut all = ErosionMapSet::zeros([n, n]);
    all.paste(&out.maps, [rect[0], rect[1]]).unwrap();
    let (part, whole) = (
        out.maps.values(TerrainErosionMap::Flow),
        all.values(TerrainErosionMap::Flow),
    );
    assert_eq!(whole[(40 * n + 35) as usize], part[6 * 40 + 5]);
    assert!(all.paste(&out.maps, [n - 1, 0]).is_err());
}

#[test]
fn a_region_at_the_terrain_edge_is_not_eased_there() {
    let window = ErosionWindow::new([100, 80], [0, 10, 50, 70], 12).unwrap();
    assert_eq!(window.window, [0, 0, 62, 80]);
    assert_eq!(window.open, [false, true, true, false]);
    for rect in [[0, 0, 0, 5], [90, 0, 11, 5], [u32::MAX, 0, 2, 5]] {
        assert!(ErosionWindow::new([100, 80], rect, 4).is_err(), "{rect:?}");
    }
}

#[test]
fn the_callback_cancels_either_part() {
    let heights = mountains(N);
    let input = ErosionInput {
        heights: &heights,
        cell_m: 4.0,
        material: None,
        mask: None,
        feather: 0,
    };
    let window = ErosionWindow::full([N, N]).unwrap();
    for stage in [ErosionStage::Water, ErosionStage::Settle, ErosionStage::Maps] {
        let mut calls = 0;
        let result = erode_terrain(
            &input,
            &window,
            &ErosionPreset::LightWeathering.params(),
            EDITOR_EROSION_BUDGET,
            &mut |s, done| {
                assert!((0.0..=1.0).contains(&done));
                calls += 1;
                if s == stage {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        assert_eq!(result.err(), Some(TerrainErosionError::Canceled), "{stage:?}");
        assert!(calls > 0);
    }
}

#[test]
fn bad_input_is_refused() {
    let heights = mountains(N);
    let window = ErosionWindow::full([N, N]).unwrap();
    let good = ErosionInput {
        heights: &heights,
        cell_m: 4.0,
        material: None,
        mask: None,
        feather: 0,
    };
    let refused = |input: &ErosionInput<'_>, params: TerrainErosionParams| match run(input, &window, &params)
    {
        Err(TerrainErosionError::Bake(BakeError::InvalidParams { param, .. })) => param,
        other => panic!("expected a refusal, got {:?}", other.map(|o| o.stats)),
    };
    let p = ErosionPreset::LightWeathering.params();
    let set = |change: fn(&mut TerrainErosionParams)| {
        let mut p = p;
        change(&mut p);
        p
    };
    assert_eq!(refused(&good, set(|p| p.talus_deg = 0.0)), "talus_deg");
    assert_eq!(
        refused(&good, set(|p| p.material_talus_deg[2] = Some(f32::NAN))),
        "material_talus_deg"
    );
    assert_eq!(refused(&good, set(|p| p.iterations = u32::MAX)), "iterations");
    assert_eq!(
        refused(&good, set(|p| p.settle_sweeps = u32::MAX)),
        "settle_sweeps"
    );
    assert_eq!(refused(&good, set(|p| p.wet_reach_m = 0.0)), "wet_reach_m");
    assert_eq!(
        refused(&good, set(|p| p.water_level = Some(f32::INFINITY))),
        "water_level"
    );
    assert_eq!(
        refused(
            &good,
            set(|p| p.rain_pattern = RainPattern::Patches { scale_m: 0.0 })
        ),
        "rain_scale_m"
    );
    let short = ErosionInput {
        heights: &heights[1..],
        ..good
    };
    assert_eq!(refused(&short, p), "heights");
    let mask = vec![2.0; heights.len()];
    let masked = ErosionInput {
        mask: Some(&mask),
        ..good
    };
    assert_eq!(refused(&masked, p), "mask");
    let material = ErosionInput {
        material: Some(&[0; 3]),
        ..good
    };
    assert_eq!(refused(&material, p), "material");

    let estimate = terrain_erosion_peak_bytes([N, N]);
    let over = erode_terrain(&good, &window, &p, estimate - 1, &mut |_, _| {
        ControlFlow::Continue(())
    });
    assert_eq!(
        over.err(),
        Some(TerrainErosionError::Bake(BakeError::LimitExceeded {
            limit: "memory_bytes",
            estimate,
            budget: estimate - 1,
        }))
    );
}

#[test]
fn output_does_not_depend_on_the_thread_count() {
    // 131 samples a side: above the size at which bands run in parallel, and odd.
    let heights = mountains(131);
    let mut hashes = Vec::new();
    for threads in [1, 2, 3, 7] {
        let params = TerrainErosionParams {
            iterations: 30,
            settle_every: 2,
            settle_sweeps: 20,
            rain_pattern: RainPattern::Patches { scale_m: 40.0 },
            threads,
            ..ErosionPreset::RiverCarving.params()
        };
        hashes.push(blake3::hash(&bytes(&run_full(&heights, 131, 2.0, &params))));
    }
    assert!(hashes.windows(2).all(|w| w[0] == w[1]), "{hashes:?}");
}

/// blake3 of the little-endian heights and maps of [`the_output_bytes_are_fixed`].
const FIXED_HASH: &str = "2971a624315c6f9680e65964b290cb9a87ab3698291f35ffc2af956aeaac1fce";

#[test]
fn the_output_bytes_are_fixed() {
    let params = TerrainErosionParams {
        iterations: 40,
        settle_sweeps: 40,
        water_level: Some(6.0),
        ..ErosionPreset::RiverCarving.params()
    };
    let out = run_full(&mountains(N), N, 4.0, &params);
    assert_eq!(blake3::hash(&bytes(&out)).to_hex().as_str(), FIXED_HASH);
}

#[test]
fn ids_and_names_round_trip() {
    for preset in ErosionPreset::ALL {
        assert_eq!(ErosionPreset::from_id(preset.id()), Some(preset));
        preset.params().validate(1.0).unwrap();
    }
    for material in TalusMaterial::ALL {
        assert_eq!(TalusMaterial::from_id(material.id()), Some(material));
    }
    assert_eq!(
        TalusMaterial::from_layer_name("Dune sand"),
        Some(TalusMaterial::DrySand)
    );
    assert_eq!(TalusMaterial::from_layer_name("Cliff"), Some(TalusMaterial::Rock));
    assert_eq!(
        TalusMaterial::from_layer_name("Scree rock"),
        Some(TalusMaterial::Gravel)
    );
    assert_eq!(TalusMaterial::from_layer_name("Layer 3"), None);
}

/// Prints run times: `cargo test --release ... -- --ignored --nocapture run_times`.
#[test]
#[ignore = "measurement, minutes long"]
fn run_times() {
    for n in [1025u32, 4097] {
        let heights = synthetic_mountains(n, (n - 1) as f32, 260.0, 42);
        for preset in ErosionPreset::ALL {
            let out = run_full(&heights, n, 1.0, &preset.params());
            println!(
                "{n} {} {} ms {:?}",
                preset.id(),
                out.report.steps[0].ms,
                out.stats
            );
        }
    }
}
