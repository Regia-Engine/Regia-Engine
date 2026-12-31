// SPDX-License-Identifier: MPL-2.0
//! Physical checks of the shallow-water CPU reference against theory and conservation (spec 148 § 10).

use regia_terrain::AnalyticBed;
use regia_terrain::shallow_water::{
    ShallowBorder, ShallowSourceKind, ShallowWaterConfig, ShallowWaterSettings, ShallowWaterSim,
};

const G: f32 = 9.81;

/// A repeatable value in 0..1 for a cell (integer hash).
fn noise(x: i32, z: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (z as u32).wrapping_mul(0x85EB_CA77) ^ seed;
    h = (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D);
    h = (h ^ (h >> 12)).wrapping_mul(0x297A_2D39);
    (h ^ (h >> 15)) as f32 / u32::MAX as f32
}

/// Rough ground between `base` and `base + height`, constant inside each 1 m cell.
fn rough(base: f32, height: f32, seed: u32) -> AnalyticBed<impl Fn(f32, f32) -> f32> {
    AnalyticBed::new(move |x: f32, z: f32| base + height * noise(x.floor() as i32, z.floor() as i32, seed))
}

fn config(size: u32, cell_size: f32) -> ShallowWaterConfig {
    ShallowWaterConfig {
        size,
        cell_size,
        borders: [ShallowBorder::Closed; 4],
        ..ShallowWaterConfig::default()
    }
}

fn sim(config: ShallowWaterConfig, bed: &dyn regia_terrain::SwashBedSource) -> ShallowWaterSim {
    ShallowWaterSim::new(config, [0.0, 0.0], bed).expect("valid config")
}

fn depth(sim: &ShallowWaterSim, x: u32, z: u32) -> f32 {
    sim.cells()[(z * sim.window().size + x) as usize][1]
}

#[test]
fn lake_at_rest_stays_at_rest() {
    let mut sim = sim(
        ShallowWaterConfig {
            rest_level: Some(102.5),
            ..config(48, 1.0)
        },
        &rough(100.0, 4.0, 7),
    );
    let before: Vec<f32> = sim.cells().iter().map(|c| c[1]).collect();
    for _ in 0..10_000 {
        sim.step(0.05);
    }
    for (cell, start) in sim.cells().iter().zip(before) {
        assert!(
            (cell[1] - start).abs() < 1e-4,
            "depth moved from {start} to {}",
            cell[1]
        );
        assert!(
            cell[2].abs() < 1e-3 && cell[3].abs() < 1e-3,
            "still water flows: {cell:?}"
        );
    }
}

#[test]
fn closed_basin_keeps_volume() {
    let mut sim = sim(config(48, 1.0), &rough(0.0, 3.0, 11));
    sim.set_depths(|x, z| {
        if (10..20).contains(&x) && (10..20).contains(&z) {
            5.0
        } else {
            0.0
        }
    });
    let start = sim.volume();
    for _ in 0..10_000 {
        sim.step(0.05);
    }
    let drift = (sim.volume() / start - 1.0).abs();
    assert!(drift < 1e-4, "volume drifted by {drift:e}");
}

#[test]
fn depth_is_never_negative() {
    for seed in 0..8u32 {
        let mut sim = sim(config(32, 0.5), &rough(0.0, 6.0, seed));
        sim.set_depths(|x, z| 4.0 * noise(x as i32, z as i32, seed ^ 0xA5A5));
        for step in 0..400 {
            sim.step(0.03);
            for cell in sim.cells() {
                assert!(
                    cell[1] >= 0.0 && cell[1].is_finite(),
                    "seed {seed} step {step}: {cell:?}"
                );
            }
        }
    }
}

#[test]
fn basin_oscillation_period_matches_theory() {
    for h in [0.5f32, 2.0, 8.0] {
        let (n, cell) = (64u32, 0.5f32);
        let length = n as f32 * cell;
        let mut sim = sim(
            ShallowWaterConfig {
                manning: 0.0,
                ..config(n, cell)
            },
            &AnalyticBed::new(|_, _| 0.0),
        );
        sim.set_depths(|x, _| h + 0.01 * h * (std::f32::consts::PI * (x as f32 + 0.5) * cell / length).cos());
        let dt = 0.5 * cell / (G * h * 1.05).sqrt();
        let (mut time, mut last, mut crossings) = (0.0f32, 0.01 * h, Vec::new());
        while crossings.len() < 5 {
            sim.step(dt);
            time += dt;
            assert!(time < 1000.0, "no oscillation at depth {h}");
            let now = depth(&sim, 0, 32) - h;
            if now * last < 0.0 {
                crossings.push(time - dt * now.abs() / (now.abs() + last.abs()));
            }
            last = now;
        }
        let period = 2.0 * (crossings[4] - crossings[0]) / 4.0;
        let theory = 2.0 * length / (G * h).sqrt();
        assert!(
            (period / theory - 1.0).abs() < 0.05,
            "depth {h}: {period} s, theory {theory} s"
        );
    }
}

#[test]
fn dam_break_front_is_monotone_and_symmetric() {
    let n = 128u32;
    let mut sim = sim(config(n, 0.5), &AnalyticBed::new(|_, _| 0.0));
    sim.set_depths(|x, _| if (48..80).contains(&x) { 2.0 } else { 0.0 });
    let mut front = 79;
    for step in 0..120 {
        sim.step(0.04);
        let now = (0..n).rev().find(|&x| depth(&sim, x, 64) > 0.02).expect("water");
        assert!(
            now >= front,
            "step {step}: the front went back from {front} to {now}"
        );
        front = now;
        for x in 0..n / 2 {
            let (a, b) = (depth(&sim, x, 64), depth(&sim, n - 1 - x, 64));
            assert_eq!(a.to_bits(), b.to_bits(), "step {step} column {x}: {a} and {b}");
        }
    }
    assert!(front > 95, "the front only reached column {front}");
    let rise = (n / 2..n - 1)
        .map(|x| depth(&sim, x + 1, 64) - depth(&sim, x, 64))
        .fold(0.0f32, f32::max);
    assert!(rise < 0.2, "depth rises outward by {rise} m between two cells");
}

#[test]
fn water_runs_downhill_and_fills_a_pit_to_its_rim() {
    // A slope that levels out at 3 m, with a 2 m deep round pit in the level part.
    let bed = |x: f32, z: f32| {
        let r2 = (x * x + (z - 6.0) * (z - 6.0)) / 64.0;
        let slope = 3.0 + 0.1 * (6.0 - z).max(0.0);
        if r2 < 1.0 {
            slope.min(1.0 + 2.0 * r2)
        } else {
            slope
        }
    };
    let mut config = ShallowWaterConfig {
        borders: [ShallowBorder::Open; 4],
        ..config(48, 1.0)
    };
    config
        .add_source(ShallowSourceKind::Spring, [0.0, -21.0], 2.0, 0.15)
        .expect("spring");
    let mut sim = sim(config, &AnalyticBed::new(bed));
    for _ in 0..8_000 {
        sim.step(0.05);
    }
    sim.clear_sources();
    for _ in 0..8_000 {
        sim.step(0.05);
    }
    let window = sim.window();
    for z in 0..48 {
        for x in 0..48 {
            let [wx, wz] = window.cell_center(x, z);
            if wx * wx + (wz - 6.0) * (wz - 6.0) < 36.0 {
                let level = bed(wx, wz) + depth(&sim, x, z);
                assert!((level - 3.0).abs() < 0.05, "pit surface at {level} m, rim at 3 m");
            }
        }
    }
}

#[test]
fn open_border_lets_water_out_without_reflection() {
    let (n, cell, h) = (128u32, 0.5f32, 2.0f32);
    let leftover = |border: ShallowBorder| {
        let mut sim = sim(
            ShallowWaterConfig {
                manning: 0.0,
                borders: [border, border, ShallowBorder::Closed, ShallowBorder::Closed],
                ..config(n, cell)
            },
            &AnalyticBed::new(|_, _| 0.0),
        );
        sim.set_depths(|x, _| {
            let d = (x as f32 + 0.5 - 64.0) * cell / 3.0;
            h + 0.2 * (-d * d).exp()
        });
        // 1.8 half-window crossings: the pulses have met the border and any echo is on its way back.
        let steps = (1.8 * 32.0 / (G * h).sqrt() / 0.04) as u32;
        for _ in 0..steps {
            sim.step(0.04);
        }
        (0..n)
            .map(|x| (depth(&sim, x, 64) - h).abs())
            .fold(0.0f32, f32::max)
            / 0.1
    };
    let open = leftover(ShallowBorder::Open);
    assert!(open < 0.05, "{open} of the pulse came back");
    // The same measure sees a wall's echo, so the bound above can fail.
    let wall = leftover(ShallowBorder::Closed);
    assert!(wall > 0.4, "a wall only returned {wall}");
    let level = leftover(ShallowBorder::Level(h));
    assert!(level < 0.05, "{level} of the pulse came back from a level border");
}

#[test]
fn level_border_floods_to_the_outside_level() {
    let mut sim = sim(
        ShallowWaterConfig {
            borders: [
                ShallowBorder::Level(1.5),
                ShallowBorder::Closed,
                ShallowBorder::Closed,
                ShallowBorder::Closed,
            ],
            ..config(32, 1.0)
        },
        &AnalyticBed::new(|_, _| 0.0),
    );
    for _ in 0..20_000 {
        sim.step(0.05);
    }
    for cell in sim.cells() {
        assert!((cell[1] - 1.5).abs() < 0.01, "depth {} after flooding", cell[1]);
    }
}

#[test]
fn stability_cap_slows_and_counts() {
    // 5 m of water on a 30 m ledge over 10 cm cells, with two substeps a frame: far past the limit.
    let mut sim = sim(
        ShallowWaterConfig {
            max_substeps: 2,
            ..config(48, 0.1)
        },
        &AnalyticBed::new(|x: f32, _| if x < 0.0 { 30.0 } else { 0.0 }),
    );
    sim.set_depths(|x, _| if x < 24 { 5.0 } else { 0.0 });
    let start = sim.volume();
    for frame in 0..1200 {
        let plan = sim.advance(1.0 / 60.0);
        assert!(plan.substeps <= 2);
        for cell in sim.cells() {
            assert!(cell.iter().all(|v| v.is_finite()), "frame {frame}: {cell:?}");
            assert!(cell[1] < 40.0, "frame {frame}: depth {}", cell[1]);
        }
    }
    let stats = sim.stats();
    assert!(stats.capped_frames > 0 && stats.limited_faces > 0, "{stats:?}");
    assert!((sim.volume() / start - 1.0).abs() < 1e-4);
    // Slowed, not stopped: the water still came down.
    assert!(
        depth(&sim, 40, 24) > 0.5,
        "depth {} below the ledge",
        depth(&sim, 40, 24)
    );
}

#[test]
fn substeps_follow_the_stability_limit() {
    let config = config(64, 0.5);
    let plan = config.plan(1.0 / 60.0, 1.0);
    assert_eq!((plan.substeps, plan.capped), (1, false));
    let plan = config.plan(1.0 / 60.0, 20.0);
    let limit = 0.5 * 0.5 / (G * 20.0f32).sqrt();
    assert!(plan.dt <= limit && !plan.capped && plan.substeps > 0, "{plan:?}");
    let plan = config.plan(1.0 / 20.0, 500.0);
    assert!(plan.capped && plan.substeps == config.max_substeps, "{plan:?}");
}

#[test]
fn rain_adds_and_a_drain_takes_what_there_is() {
    let mut rained = config(32, 1.0);
    rained
        .add_source(ShallowSourceKind::Rain, [0.0, 0.0], 0.0, 0.001)
        .expect("rain");
    let mut sim = sim(rained, &AnalyticBed::new(|_, _| 0.0));
    for _ in 0..1000 {
        sim.step(0.05);
    }
    let expected = 1024.0 * 0.05;
    assert!(
        (sim.volume() / expected - 1.0).abs() < 1e-3,
        "{} m3",
        sim.volume()
    );
    sim.clear_sources();
    sim.add_source(ShallowSourceKind::Drain, [0.0, 0.0], 100.0, 1.0)
        .expect("drain");
    for _ in 0..100 {
        sim.step(0.05);
    }
    assert_eq!(sim.volume(), 0.0);
}

#[test]
fn window_scroll_keeps_the_overlap_bit_equal() {
    let bed = rough(50.0, 2.0, 3);
    let mut sim = sim(
        ShallowWaterConfig {
            rest_level: Some(51.2),
            ..config(64, 1.0)
        },
        &bed,
    );
    sim.set_depths(|x, z| 1.5 * noise(x as i32, z as i32, 9));
    for _ in 0..50 {
        sim.step(0.05);
    }
    let (old, cells, flux) = (sim.window(), sim.cells().to_vec(), sim.fluxes().to_vec());
    assert!(
        !sim.follow([3.0, -3.0], &bed, false),
        "a move under half a jump scrolls nothing"
    );
    assert!(sim.follow([17.0, -9.0], &bed, false));
    let new = sim.window();
    let shift = [new.origin[0] - old.origin[0], new.origin[1] - old.origin[1]];
    assert_eq!(shift, [16, -8], "whole jumps of 8 cells");
    let mut overlap = 0;
    for z in 0..64i32 {
        for x in 0..64i32 {
            let at = (z * 64 + x) as usize;
            let (ox, oz) = (x + shift[0], z + shift[1]);
            if (0..64).contains(&ox) && (0..64).contains(&oz) {
                let was = (oz * 64 + ox) as usize;
                assert_eq!(sim.cells()[at].map(f32::to_bits), cells[was].map(f32::to_bits));
                assert_eq!(sim.fluxes()[at].map(f32::to_bits), flux[was].map(f32::to_bits));
                overlap += 1;
            } else {
                let cell = sim.cells()[at];
                let rest = (51.2 - new.datum - cell[0]).max(0.0);
                assert!(
                    (cell[1] - rest).abs() < 1e-4,
                    "entering cell {cell:?}, rest depth {rest}"
                );
            }
        }
    }
    assert_eq!(overlap, 48 * 56);
}

#[test]
fn a_raised_ground_keeps_the_water_on_it() {
    let mut sim = sim(
        ShallowWaterConfig {
            rest_level: Some(1.0),
            ..config(32, 1.0)
        },
        &AnalyticBed::new(|_, _| 0.0),
    );
    let volume = sim.volume();
    sim.follow(
        [0.0, 0.0],
        &AnalyticBed::new(|x: f32, _| if x > 0.0 { 0.5 } else { 0.0 }),
        true,
    );
    assert_eq!(sim.volume(), volume);
    assert!((sim.cells()[31][0] - sim.cells()[0][0] - 0.5).abs() < 1e-6);
}

#[test]
fn bad_settings_are_refused() {
    let bed = AnalyticBed::new(|_, _| 0.0);
    for bad in [
        config(100, 0.5),
        config(16, 0.5),
        config(2048, 0.5),
        config(64, 0.0),
        config(64, f32::NAN),
        ShallowWaterConfig {
            manning: -1.0,
            ..config(64, 0.5)
        },
        ShallowWaterConfig {
            max_substeps: 0,
            ..config(64, 0.5)
        },
        ShallowWaterConfig {
            rest_level: Some(f32::INFINITY),
            ..config(64, 0.5)
        },
    ] {
        assert!(
            ShallowWaterSim::new(bad.clone(), [0.0, 0.0], &bed).is_err(),
            "{bad:?}"
        );
    }
    let mut config = config(64, 0.5);
    assert!(
        config
            .add_source(ShallowSourceKind::Spring, [0.0, 0.0], 0.0, 0.1)
            .is_err()
    );
    assert!(
        config
            .add_source(ShallowSourceKind::Rain, [0.0, 0.0], 0.0, f32::NAN)
            .is_err()
    );
    for _ in 0..16 {
        config
            .add_source(ShallowSourceKind::Rain, [0.0, 0.0], 0.0, 0.001)
            .expect("room for 16");
    }
    assert!(
        config
            .add_source(ShallowSourceKind::Rain, [0.0, 0.0], 0.0, 0.001)
            .is_err()
    );
}

#[test]
fn the_switch_is_off_by_default() {
    assert!(!ShallowWaterSettings::default().enabled);
}
