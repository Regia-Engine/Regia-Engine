// SPDX-License-Identifier: MIT-0
//! A hole dug at the shore, a rising tide that floods it and a falling tide that drains it.
//!
//! The shallow-water window runs on the CPU here, so the strip needs no graphics card. Each panel is a map of the
//! beach seen from above, with the sea at the bottom.

use regia_terrain::AnalyticBed;
use regia_terrain::shallow_water::{
    ShallowBorder, ShallowBudget, ShallowCoupling, ShallowSea, ShallowSurface, ShallowWaterConfig,
    ShallowWaterError, ShallowWaterSim,
};

use crate::{SEA_LEVEL, beach_bed};

/// Center of the hole, world X and Z (m).
pub const HOLE: [f32; 2] = [0.0, 6.0];
/// Radius of the hole (m).
pub const HOLE_RADIUS: f32 = 2.0;
/// Bottom of the hole (world height, m).
pub const HOLE_FLOOR: f32 = -0.5;
/// Level of the sea at high tide (m).
pub const HIGH_TIDE: f32 = 0.8;
/// Level of the sea at low tide (m).
pub const LOW_TIDE: f32 = -0.8;

/// Simulated seconds per frame.
const FRAME: f32 = 0.05;
/// Seepage of the sand (m/s). It is faster than real sand, so that a tide passes in minutes.
const SAND_RATE: f32 = 0.01;

/// One panel of the strip.
#[derive(Debug, Clone)]
pub struct TidePanel {
    /// What has just happened.
    pub name: &'static str,
    /// Still level of the sea (m).
    pub sea_level: f32,
    /// Depth of the water in the middle of the hole (m).
    pub hole_depth: f32,
    /// Where the water came from and went.
    pub budget: ShallowBudget,
    /// The water and the ground.
    pub water: ShallowSurface,
}

/// The beach with the hole in it.
#[must_use]
pub fn dug_bed(x: f32, z: f32) -> f32 {
    let bed = beach_bed(x, z);
    if (x - HOLE[0]).hypot(z - HOLE[1]) < HOLE_RADIUS {
        bed.min(HOLE_FLOOR)
    } else {
        bed
    }
}

/// Runs the dig and one tide, and returns a panel after each step.
///
/// # Errors
/// [`ShallowWaterError`] when the window cannot be made.
pub fn dig_and_tide() -> Result<Vec<TidePanel>, ShallowWaterError> {
    let config = ShallowWaterConfig {
        size: 64,
        cell_size: 0.5,
        // The sea stands on the −Z side. The beach goes on past the other three.
        borders: [
            ShallowBorder::Closed,
            ShallowBorder::Closed,
            ShallowBorder::Open,
            ShallowBorder::Closed,
        ],
        coupling: ShallowCoupling {
            sea: true,
            sea_sides: [false, false, true, false],
            soak: true,
            soak_rate: SAND_RATE,
            ..ShallowCoupling::default()
        },
        ..ShallowWaterConfig::default()
    };
    let mut sim = ShallowWaterSim::new(config, [0.0, 0.0], &AnalyticBed::new(beach_bed))?;
    let mut panels = Vec::new();
    let mut level = SEA_LEVEL;
    let mut show = |sim: &mut ShallowWaterSim, name, to: f32, seconds: f32| {
        let frames = (seconds / FRAME) as u32;
        for frame in 1..=frames {
            let now = level + (to - level) * frame as f32 / frames as f32;
            sim.set_sea(Some(ShallowSea::still(now)));
            sim.advance(FRAME);
        }
        level = to;
        let water = sim.surface();
        panels.push(TidePanel {
            name,
            sea_level: to,
            hole_depth: water.depth_at(HOLE[0], HOLE[1]).unwrap_or(0.0),
            budget: sim.budget(),
            water,
        });
    };
    show(&mut sim, "before the dig", SEA_LEVEL, 10.0);
    let reach = HOLE_RADIUS;
    let edited = [HOLE[0] - reach, HOLE[1] - reach, HOLE[0] + reach, HOLE[1] + reach];
    sim.refresh(&AnalyticBed::new(dug_bed), Some(edited));
    show(&mut sim, "just dug", SEA_LEVEL, 1.0);
    show(&mut sim, "filled through the sand", SEA_LEVEL, 120.0);
    show(&mut sim, "high tide", HIGH_TIDE, 60.0);
    show(&mut sim, "tide going out", SEA_LEVEL, 60.0);
    show(&mut sim, "low tide", LOW_TIDE, 180.0);
    Ok(panels)
}

/// The panels side by side as RGBA pixels: width, height and data. A cell is `scale` pixels wide.
#[must_use]
pub fn draw_strip(panels: &[TidePanel], scale: u32) -> (u32, u32, Vec<u8>) {
    let scale = scale.max(1);
    let gap = scale;
    let size = panels.first().map_or(0, |panel| panel.water.window.size);
    let side = size * scale;
    let count = panels.len() as u32;
    let (width, height) = (count * side + count.saturating_sub(1) * gap, side);
    let mut pixels = vec![255; width as usize * height as usize * 4];
    for (index, panel) in panels.iter().enumerate() {
        let left = index as u32 * (side + gap);
        let datum = panel.water.window.datum;
        for y in 0..side {
            for x in 0..side {
                // Row 0 of the picture is the far, inland end of the window.
                let cell = (size - 1 - y / scale) * size + x / scale;
                let Some(&[ground, depth, ..]) = panel.water.cells.get(cell as usize) else {
                    continue;
                };
                let at = ((y * width + left + x) * 4) as usize;
                pixels[at..at + 3].copy_from_slice(&cell_color(datum + ground, depth));
            }
        }
    }
    (width, height, pixels)
}

/// Sand that is paler the higher it lies, under water that is darker the deeper it is.
fn cell_color(height: f32, depth: f32) -> [u8; 3] {
    let light = 0.75 + 0.25 * ((height + 1.0) / 2.5).clamp(0.0, 1.0);
    let sand = [214.0, 196.0, 160.0].map(|c: f32| c * light);
    if depth <= 0.002 {
        return sand.map(|c| c as u8);
    }
    let cover = 0.45 + 0.5 * depth.clamp(0.0, 1.0);
    let water = [24.0, 96.0, 150.0];
    std::array::from_fn(|i| (sand[i] + (water[i] - sand[i]) * cover) as u8)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]
    use super::*;

    #[test]
    fn the_hole_floods_and_drains_with_the_tide() {
        let panels = dig_and_tide().expect("the strip runs");
        let depth = |name: &str| {
            let panel = panels.iter().find(|panel| panel.name == name).expect("a panel");
            panel.hole_depth
        };
        assert_eq!(depth("before the dig"), 0.0);
        assert!(depth("just dug") < 0.1, "{}", depth("just dug"));
        let filled = SEA_LEVEL - HOLE_FLOOR;
        let through = depth("filled through the sand");
        assert!((through - filled).abs() < 0.05, "{through}");
        let high = depth("high tide");
        assert!((high - (HIGH_TIDE - HOLE_FLOOR)).abs() < 0.05, "{high}");
        assert_eq!(depth("low tide"), 0.0);
        for panel in &panels {
            let (error, stored) = (panel.budget.error().abs(), panel.budget.stored);
            assert!(error <= 0.005 * stored.max(1.0), "{}: {error} m³", panel.name);
        }
        let (width, height, pixels) = draw_strip(&panels, 2);
        assert_eq!((width, height), (6 * 128 + 5 * 2, 128));
        assert_eq!(pixels.len(), (width * height * 4) as usize);
    }
}
