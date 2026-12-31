// SPDX-License-Identifier: MPL-2.0
//! Sand slump against textbook granular results: runout of a released column, slope of the
//! deposit, conserved volume, and the bank that dry, damp and soaked sand can hold.
//!
//! The slump is a quasi-static height field: it moves sand only while a slope is steeper than
//! repose and carries no momentum. Its deposit is therefore set by volume and repose angle alone.
//! With radii in units of the column radius `r0`, aspect ratio `a = h0 / r0` and
//! `d = a / tan(repose)`, volume conservation gives a toe radius of
//!
//! - `(d + sqrt(4 - d^2 / 3)) / 2` while part of the original top survives (`d <= sqrt(3)`),
//! - `(3 d)^(1/3)` once the deposit is a full cone.
//!
//! Real columns also spend their fall energy on spreading. The published runout fit (Lube, Huppert,
//! Sparks and Hallworth, J. Fluid Mech. 508, 2004) is `1 + 1.24 a` below `a = 1.7` and
//! `1 + 1.6 sqrt(a)` above. The two laws agree within 10 % only for squat columns (`a <= 0.2`);
//! above that the height field falls short, and its tall-column exponent is 1/3 instead of 1/2.
//!
//! Fixed inputs and integer heights only: no clock, no GPU, no files.

use std::f64::consts::{FRAC_PI_2, PI};

use regia_terrain::sand_slump::{
    DEFAULT_DRY_REPOSE_TAN, DEFAULT_RATE, DEFAULT_SOAKED_REPOSE_TAN, DEFAULT_WET_REPOSE_TAN, GAMMA_N_PER_M3,
    SandLawQ, SandRelaxRequest, SandSlumpSettings, SandSlumpStats, cohesion, crit_drop_mm, culmann,
    rate_to_q16, relax_height_grid, repose_tan_q16, sand_law_from_settings,
};

/// Column radius of every released column, in millimeters.
const R0_MM: f64 = 4000.0;

/// Passes after which a pile that still moves counts as unstable. The slowest pile here needs
/// about 2,200.
const PASS_LIMIT: u32 = 12_000;

const DRY: u16 = 0;
const DAMP: u16 = 200;
const SOAKED: u16 = 1000;

fn law() -> SandLawQ {
    sand_law_from_settings(&SandSlumpSettings::default()).expect("default law")
}

/// Sand on flat ground at height 0. Every sample is live.
#[derive(Clone)]
struct Pile {
    heights: Vec<i32>,
    width: u32,
    height: u32,
    spacing_x: i32,
    spacing_z: i32,
}

impl Pile {
    /// A column of radius [`R0_MM`] and height `h0` in the middle of a field that reaches `reach`
    /// millimeters from its axis.
    fn column(h0: i32, reach: f64, spacing_x: i32, spacing_z: i32) -> Self {
        let half_x = (reach / f64::from(spacing_x)).ceil() as u32;
        let half_z = (reach / f64::from(spacing_z)).ceil() as u32;
        let mut pile = Self {
            heights: Vec::new(),
            width: 2 * half_x + 1,
            height: 2 * half_z + 1,
            spacing_x,
            spacing_z,
        };
        for row in 0..pile.height {
            for column in 0..pile.width {
                let (x, z) = pile.offset(column, row);
                pile.heights.push(if x.hypot(z) <= R0_MM { h0 } else { 0 });
            }
        }
        pile
    }

    /// A vertical cut: sand `wall` millimeters high on the left half, bare ground on the right.
    fn cut(wall: i32) -> Self {
        let (width, height) = (81u32, 5u32);
        Self {
            heights: (0..width * height)
                .map(|i| if i % width < width / 2 { wall } else { 0 })
                .collect(),
            width,
            height,
            spacing_x: 250,
            spacing_z: 250,
        }
    }

    /// Position of a sample relative to the middle sample, in millimeters.
    fn offset(&self, column: u32, row: u32) -> (f64, f64) {
        (
            (f64::from(column) - f64::from(self.width / 2)) * f64::from(self.spacing_x),
            (f64::from(row) - f64::from(self.height / 2)) * f64::from(self.spacing_z),
        )
    }

    /// `(x, z, height)` of every sample.
    fn samples(&self) -> impl Iterator<Item = (f64, f64, f64)> + '_ {
        self.heights.iter().enumerate().map(|(i, h)| {
            let (x, z) = self.offset(i as u32 % self.width, i as u32 / self.width);
            (x, z, f64::from(*h))
        })
    }

    fn sum(&self) -> i64 {
        self.heights.iter().map(|h| i64::from(*h)).sum()
    }

    fn cell_area(&self) -> f64 {
        f64::from(self.spacing_x) * f64::from(self.spacing_z)
    }

    fn relax(&mut self, moisture_milli: u16, rate: f32, iterations: u32) -> SandSlumpStats {
        let live = vec![1u8; self.heights.len()];
        relax_height_grid(SandRelaxRequest {
            heights: &mut self.heights,
            width: self.width,
            height: self.height,
            live: &live,
            moisture_milli: &[],
            uniform_moisture_milli: moisture_milli,
            spacing_x_mm: self.spacing_x,
            spacing_z_mm: self.spacing_z,
            law: law(),
            rate_q16: rate_to_q16(rate).expect("rate"),
            iterations,
            min_mm: -1_000_000,
            max_mm: 1_000_000,
        })
    }

    /// Relaxes in calls of `chunk` passes until nothing moves and returns the number of passes.
    /// Checks on every call that no sand appears or disappears.
    fn settle(&mut self, moisture_milli: u16, rate: f32, chunk: u32) -> u32 {
        let before = self.sum();
        let mut passes = 0;
        while passes < PASS_LIMIT {
            let stats = self.relax(moisture_milli, rate, chunk);
            passes += stats.iterations_run;
            assert_eq!(
                stats.mass_error_mm, 0,
                "reported mass error after {passes} passes"
            );
            assert_eq!(self.sum(), before, "summed heights after {passes} passes");
            if stats.samples_moved == 0 {
                return passes;
            }
        }
        panic!(
            "still moving after {passes} passes: rate {rate}, spacing {} x {} mm, heights {:?}..={:?}",
            self.spacing_x,
            self.spacing_z,
            self.heights.iter().min(),
            self.heights.iter().max(),
        );
    }

    /// Radius of the circle with the deposit's footprint area.
    fn runout(&self) -> f64 {
        let covered = self.heights.iter().filter(|h| **h > 0).count() as f64;
        (covered * self.cell_area() / PI).sqrt()
    }

    /// Least-squares slope of height over distance from the axis, for the samples between 20 % and
    /// 80 % of the top (clear of the rounded tip and the one-cell toe).
    fn slope(&self) -> f64 {
        let top = f64::from(self.heights.iter().copied().max().unwrap_or(0));
        let band: Vec<(f64, f64)> = self
            .samples()
            .filter(|(_, _, h)| (0.2 * top..=0.8 * top).contains(h))
            .map(|(x, z, h)| (x.hypot(z), h))
            .collect();
        let n = band.len() as f64;
        let mean_r = band.iter().map(|(r, _)| r).sum::<f64>() / n;
        let mean_h = band.iter().map(|(_, h)| h).sum::<f64>() / n;
        let covariance: f64 = band.iter().map(|(r, h)| (r - mean_r) * (h - mean_h)).sum();
        let variance: f64 = band.iter().map(|(r, _)| (r - mean_r).powi(2)).sum();
        -covariance / variance
    }

    /// Extent along X over extent along Z, as height-weighted root-mean-square distances.
    fn roundness(&self) -> f64 {
        let along_x: f64 = self.samples().map(|(x, _, h)| x * x * h).sum();
        let along_z: f64 = self.samples().map(|(_, z, h)| z * z * h).sum();
        (along_x / along_z).sqrt()
    }

    /// Steepest drop between neighbors along X, as a tangent.
    fn steepest_x(&self) -> f64 {
        let drop = self
            .heights
            .chunks(self.width as usize)
            .flat_map(|row| row.windows(2).map(|pair| (pair[0] - pair[1]).abs()))
            .max()
            .unwrap_or(0);
        f64::from(drop) / f64::from(self.spacing_x)
    }
}

/// Toe radius over column radius of a deposit at repose with the column's volume.
fn quasi_static_runout(aspect: f64) -> f64 {
    let d = aspect / f64::from(DEFAULT_DRY_REPOSE_TAN);
    if d * d <= 3.0 {
        (d + (4.0 - d * d / 3.0).sqrt()) / 2.0
    } else {
        (3.0 * d).cbrt()
    }
}

/// The published runout fit, as final radius over column radius.
fn published_runout(aspect: f64) -> f64 {
    if aspect < 1.7 {
        1.0 + 1.24 * aspect
    } else {
        1.0 + 1.6 * aspect.sqrt()
    }
}

/// Releases a dry column and returns `(aspect ratio, runout over column radius)`. Both use the
/// radius of the circle with the gridded column's area, so the staircase edge of the column does
/// not count as an error of the slump.
fn release(aspect: f64, spacing: i32) -> (f64, f64) {
    let h0 = (aspect * R0_MM).round();
    let reach = R0_MM * (quasi_static_runout(aspect) + 0.6);
    let mut pile = Pile::column(h0 as i32, reach, spacing, spacing);
    let radius = (pile.sum() as f64 * pile.cell_area() / (PI * h0)).sqrt();
    pile.settle(DRY, DEFAULT_RATE, 64);
    (h0 / radius, pile.runout() / radius)
}

/// Squat columns, where little fall energy is available, run out as measured. Tolerance 10 % of
/// the final radius; the volume argument alone puts the height field 8 % short at `a = 0.2`.
#[test]
fn squat_column_runout_is_within_ten_percent_of_the_published_fit() {
    for aspect in [0.1, 0.2] {
        let (aspect, runout) = release(aspect, 250);
        let published = published_runout(aspect);
        eprintln!("aspect {aspect:.3}: runout {runout:.4}, published {published:.4}");
        assert!(
            (runout / published - 1.0).abs() < 0.10,
            "aspect {aspect}: runout {runout}, published {published}"
        );
    }
}

/// Taller columns follow the volume-and-repose law within 2 % (a quarter cell of the 8-cell column
/// radius) and stay short of the published fit, because the model has no momentum.
#[test]
fn tall_column_runout_follows_the_quasi_static_law() {
    let mut runouts = Vec::new();
    for aspect in [0.5, 1.0, 2.0, 4.0, 8.0] {
        let (aspect, runout) = release(aspect, 500);
        let expected = quasi_static_runout(aspect);
        eprintln!(
            "aspect {aspect:.3}: runout {runout:.4}, quasi-static {expected:.4}, published {:.4}",
            published_runout(aspect)
        );
        assert!(
            (runout / expected - 1.0).abs() < 0.02,
            "aspect {aspect}: runout {runout}, quasi-static {expected}"
        );
        assert!(
            runout < published_runout(aspect),
            "aspect {aspect}: a model without momentum cannot outrun the measured columns"
        );
        runouts.push((aspect, runout));
    }
    let (first, last) = (runouts[2], runouts[4]);
    let exponent = (last.1 / first.1).ln() / (last.0 / first.0).ln();
    eprintln!("runout exponent between aspect 2 and 8: {exponent:.4}");
    assert!((exponent - 1.0 / 3.0).abs() < 0.01, "exponent {exponent}");
}

/// The deposit slope is the repose slope at three cell sizes: each within 2 %, and within 1.5 % of
/// each other.
#[test]
fn pile_slope_does_not_depend_on_cell_size() {
    let slopes = [1000, 500, 250].map(|spacing| {
        let mut pile = Pile::column(8000, 11_000.0, spacing, spacing);
        let passes = pile.settle(DRY, DEFAULT_RATE, 64);
        let slope = pile.slope();
        eprintln!("cell {spacing} mm: slope {slope:.4} after {passes} passes");
        slope
    });
    let repose = f64::from(DEFAULT_DRY_REPOSE_TAN);
    for slope in slopes {
        assert!(
            (slope / repose - 1.0).abs() < 0.02,
            "slope {slope}, repose {repose}"
        );
    }
    let steepest = slopes.iter().copied().fold(f64::MIN, f64::max);
    let flattest = slopes.iter().copied().fold(f64::MAX, f64::min);
    assert!(
        steepest / flattest - 1.0 < 0.015,
        "slopes {slopes:?} differ between cell sizes"
    );
}

/// How the passes are split into calls does not matter at all; how large each pass is changes the
/// slope by less than 2 %.
#[test]
fn pile_slope_does_not_depend_on_pass_count_or_rate() {
    let column = Pile::column(8000, 11_000.0, 500, 500);
    let mut whole = column.clone();
    whole.settle(DRY, DEFAULT_RATE, 64);
    for chunk in [1, 7] {
        let mut split = column.clone();
        split.settle(DRY, DEFAULT_RATE, chunk);
        assert!(
            split.heights == whole.heights,
            "calls of {chunk} passes end elsewhere"
        );
    }
    for rate in [0.05, 0.1, 0.25] {
        let mut pile = column.clone();
        let passes = pile.settle(DRY, rate, 64);
        eprintln!("rate {rate}: slope {:.4} after {passes} passes", pile.slope());
        assert!(
            (pile.slope() / whole.slope() - 1.0).abs() < 0.02,
            "rate {rate}: slope {}, default rate {}",
            pile.slope(),
            whole.slope()
        );
    }
}

/// Heights are whole millimeters and every transfer leaves one cell and enters another, so the
/// volume is exact: the tolerance is zero, on rough ground that touches the border of the grid, on
/// square and stretched cells, for every moisture.
#[test]
fn slumping_keeps_the_volume_to_the_millimeter() {
    for (spacing_x, spacing_z) in [(250, 250), (500, 1000)] {
        for moisture in [DRY, DAMP, SOAKED] {
            let mut pile = Pile::column(6000, 10_000.0, spacing_x, spacing_z);
            for (i, height) in pile.heights.iter_mut().enumerate() {
                *height += (i as i32 * 7919) % 3001 - 1500;
            }
            let start = pile.heights.clone();
            let volume = pile.sum();
            for pass in 0..200 {
                let stats = pile.relax(moisture, DEFAULT_RATE, 1);
                assert_eq!(stats.mass_error_mm, 0, "moisture {moisture}: pass {pass}");
                assert_eq!(pile.sum(), volume, "moisture {moisture}: pass {pass}");
            }
            assert_ne!(pile.heights, start, "moisture {moisture}: nothing moved");
        }
    }
}

/// Every rate the settings accept settles, and no pass digs below the ground or piles sand above
/// the column.
#[test]
fn every_accepted_rate_settles() {
    let column = Pile::column(20_000, 12_000.0, 500, 500);
    for rate in [0.2, 0.25, 0.3, 0.5, 1.0] {
        let mut pile = column.clone();
        while pile.relax(DRY, rate, 1).samples_moved > 0 {
            let range = (pile.heights.iter().min(), pile.heights.iter().max());
            assert!(
                range.0 >= Some(&0) && range.1 <= Some(&20_000),
                "rate {rate}: heights left the 0..=20000 mm of the column: {range:?}"
            );
        }
        let slope = pile.slope();
        eprintln!("rate {rate}: slope {slope:.4}");
        assert!(
            (slope / f64::from(DEFAULT_DRY_REPOSE_TAN) - 1.0).abs() < 0.02,
            "rate {rate}: slope {slope}"
        );
    }
}

/// A terrain may have different sample spacing along X and Z. A round column still leaves a round
/// pile at repose: slope within 2 %, extents within 2 % of each other.
#[test]
fn non_square_cells_leave_a_round_pile_at_repose() {
    for (spacing_x, spacing_z) in [(500, 1000), (1000, 500), (500, 750)] {
        let mut pile = Pile::column(8000, 11_000.0, spacing_x, spacing_z);
        let start = pile.roundness();
        let passes = pile.settle(DRY, DEFAULT_RATE, 64);
        let (slope, roundness) = (pile.slope(), pile.roundness());
        eprintln!(
            "cells {spacing_x} x {spacing_z} mm: slope {slope:.4}, roundness {start:.4} -> {roundness:.4}, \
             {passes} passes"
        );
        assert!(
            (slope / f64::from(DEFAULT_DRY_REPOSE_TAN) - 1.0).abs() < 0.02,
            "cells {spacing_x} x {spacing_z} mm: slope {slope}"
        );
        assert!(
            (roundness - 1.0).abs() < 0.02,
            "cells {spacing_x} x {spacing_z} mm: roundness {roundness}"
        );
    }
}

/// A plane flatter than repose is at rest whatever the cell shape. Its tangents 0.5 along X and 0.4
/// along Z make a slope of 0.64, below the dry 0.675.
#[test]
fn a_plane_below_repose_stays_put_on_non_square_cells() {
    for (spacing_x, spacing_z) in [(500, 500), (500, 1000), (1000, 500)] {
        let mut pile = Pile::column(0, 8000.0, spacing_x, spacing_z);
        let plane: Vec<i32> = pile
            .samples()
            .map(|(x, z, _)| (20_000.0 - 0.5 * x - 0.4 * z) as i32)
            .collect();
        pile.heights.clone_from(&plane);
        let stats = pile.relax(DRY, DEFAULT_RATE, 1);
        assert_eq!(
            stats.samples_moved, 0,
            "cells {spacing_x} x {spacing_z} mm: a plane below repose moved"
        );
    }
}

/// A vertical cut slumps to the repose slope of its moisture. The final slope is the critical drop
/// in whole millimeters, so damp sand holds a steeper bank than dry sand and soaked sand a
/// shallower one.
#[test]
fn a_vertical_cut_slumps_to_the_repose_slope_of_its_moisture() {
    let [dry, damp, soaked] = [DRY, DAMP, SOAKED].map(|moisture| {
        let mut bank = Pile::cut(2000);
        assert!(bank.steepest_x() > 7.9, "the cut starts vertical");
        bank.settle(moisture, DEFAULT_RATE, 64);
        let drop = crit_drop_mm(repose_tan_q16(law(), moisture), bank.spacing_x);
        let slope = bank.steepest_x();
        eprintln!("moisture {moisture}: bank slope {slope:.4}");
        assert_eq!(
            slope,
            f64::from(drop) / f64::from(bank.spacing_x),
            "moisture {moisture}: the bank rests exactly at its critical drop of {drop} mm"
        );
        slope
    });
    assert!(damp > 1.3 * dry, "damp {damp}, dry {dry}");
    assert!(soaked < 0.6 * dry, "soaked {soaked}, dry {dry}");
}

/// Height at which a vertical cut fails by Culmann's plane wedge: `4 c cos(phi) / (gamma (1 - sin(phi)))`.
fn critical_height(cohesion_pa: f64, repose: f64) -> f64 {
    let phi = repose.atan();
    4.0 * cohesion_pa * phi.cos() / (f64::from(GAMMA_N_PER_M3) * (1.0 - phi.sin()))
}

/// The cohesion law keeps a vertical cut standing below Culmann's critical height, about 0.53 m for
/// damp and 0.33 m for soaked sand, and gives dry sand no more than its repose angle.
///
/// The slump kernel does not use this law: it moves sand by repose slope alone, so a cut that
/// stands here still slumps there.
#[test]
fn the_cohesion_law_stands_a_vertical_cut_up_to_the_critical_height() {
    // Steepest angle the law reports.
    let vertical = 1.5533_f32;
    for (moisture, repose, stated_m) in [
        (0.2, DEFAULT_WET_REPOSE_TAN, 0.5),
        (1.0, DEFAULT_SOAKED_REPOSE_TAN, 0.3),
    ] {
        let c = cohesion(moisture, 0.0);
        let critical = critical_height(f64::from(c), f64::from(repose));
        eprintln!("moisture {moisture}: cohesion {c} Pa, critical height {critical:.3} m");
        assert!(stated_m < critical, "the stated cut is below the critical height");
        assert_eq!(
            culmann(c, stated_m as f32, repose),
            vertical,
            "moisture {moisture}: a {stated_m} m cut stands"
        );
        let phi = f64::from(repose).atan();
        for factor in [1.1, 1.5, 3.0, 10.0] {
            // The angle the law gives a higher wall must be the one at which that wall just fails.
            let wall = factor * critical;
            let beta = f64::from(culmann(c, wall as f32, repose));
            assert!(beta < FRAC_PI_2 && beta > phi, "wall {wall} m: angle {beta}");
            let fails_at = 4.0 * f64::from(c) * beta.sin() * phi.cos()
                / (f64::from(GAMMA_N_PER_M3) * (1.0 - (beta - phi).cos()));
            assert!(
                (fails_at / wall - 1.0).abs() < 1e-3,
                "wall {wall} m: angle {beta} fails at {fails_at} m"
            );
        }
    }
    let dry = culmann(cohesion(0.0, 0.0), 0.3, DEFAULT_DRY_REPOSE_TAN);
    assert_eq!(
        dry,
        DEFAULT_DRY_REPOSE_TAN.atan(),
        "dry sand only holds its repose angle"
    );
}
