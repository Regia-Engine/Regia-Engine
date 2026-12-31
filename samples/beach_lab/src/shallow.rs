// SPDX-License-Identifier: MIT-0
//! A creek that runs over the beach into the sea, drawn by the shallow-water window.
//!
//! A spring fills a pool above the shore. The pool overflows into a channel, and the water meets the waves. The
//! cameras are fixed, so two runs can be compared plate by plate.

use regia_terrain::shallow_water::{
    ShallowBorder, ShallowCoupling, ShallowSource, ShallowSourceKind, ShallowWaterConfig,
};

use crate::{LabPiece, beach_bed, lab_pieces_on};

/// Center of the pool, world X and Z (m).
pub const POOL: [f32; 2] = [-4.0, 13.0];
/// Side of the shallow-water window (m). Its middle is the world's origin.
pub const WINDOW_SIDE: f32 = 64.0;
/// Seconds the creek runs before the plates.
pub const RUN_SECONDS: f32 = 40.0;

/// Radius of the pool (m).
const POOL_RADIUS: f32 = 3.0;
/// Depth of the pool below the beach (m). It is deeper than the channel by more than the beach falls between them, so
/// the pool holds water.
const POOL_DEPTH: f32 = 1.0;

/// One fixed camera.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plate {
    /// What it looks at.
    pub name: &'static str,
    /// Eye (m).
    pub eye: [f32; 3],
    /// Point it looks at (m).
    pub target: [f32; 3],
}

/// The cameras, in the order of the plates.
pub const PLATES: [Plate; 3] = [
    Plate {
        name: "creek",
        eye: [-12.0, 3.4, 2.0],
        target: [-3.5, 0.3, 7.0],
    },
    Plate {
        name: "mouth",
        eye: [4.0, 2.2, 5.0],
        target: [-4.5, -0.1, -1.5],
    },
    Plate {
        name: "border",
        eye: [-10.0, 9.0, -52.0],
        target: [0.0, 0.0, -24.0],
    },
];

/// 0 at `from`, 1 at `to`, smooth between.
fn ramp(from: f32, to: f32, value: f32) -> f32 {
    let t = ((value - from) / (to - from)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The beach with the pool and the channel cut into it.
#[must_use]
pub fn creek_bed(x: f32, z: f32) -> f32 {
    let from_pool = (x - POOL[0]).hypot(z - POOL[1]);
    let pool = POOL_DEPTH * (1.0 - ramp(0.4 * POOL_RADIUS, POOL_RADIUS, from_pool));
    let across = (x - POOL[0] - 1.6 * (0.3 * (z - POOL[1])).sin()) / 1.5;
    let along = ramp(-6.0, 1.0, z) * (1.0 - ramp(POOL[1] - 1.0, POOL[1] + 2.0, z));
    let channel = 0.4 * (-across * across).exp() * along;
    beach_bed(x, z) - pool.max(channel)
}

/// The window: the sea stands on three sides, and a spring feeds the pool.
#[must_use]
pub fn creek_config() -> ShallowWaterConfig {
    let cell_size = 0.5;
    ShallowWaterConfig {
        size: (WINDOW_SIDE / cell_size) as u32,
        cell_size,
        borders: [ShallowBorder::Open; 4],
        sources: vec![ShallowSource {
            id: 1,
            kind: ShallowSourceKind::Spring,
            center: POOL,
            radius: 2.0,
            rate: 0.08,
        }],
        coupling: ShallowCoupling {
            sea: true,
            sea_sides: [true, true, true, false],
            sea_level: Some(crate::SEA_LEVEL),
            own_shore: true,
            ..ShallowCoupling::default()
        },
        ..ShallowWaterConfig::default()
    }
}

/// The lab's pieces with the creek in the sand.
#[must_use]
pub fn creek_pieces() -> Vec<LabPiece> {
    lab_pieces_on(creek_bed, [640, 192])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use regia_terrain::AnalyticBed;
    use regia_terrain::shallow_water::{ShallowSea, ShallowWaterSim};

    #[test]
    fn the_spring_overflows_the_pool_and_reaches_the_sea() {
        let config = creek_config();
        config.validate().expect("settings");
        let mut sim = ShallowWaterSim::new(config, [0.0, 0.0], &AnalyticBed::new(creek_bed)).expect("window");
        sim.set_sea(Some(ShallowSea::still(crate::SEA_LEVEL)));
        for _ in 0..(RUN_SECONDS / 0.05) as u32 {
            sim.advance(0.05);
        }
        let water = sim.surface();
        let depth = |x: f32, z: f32| water.depth_at(x, z).expect("inside the window");
        assert!(depth(POOL[0], POOL[1]) > 0.3, "the pool is full");
        // Halfway down the channel, well above the sea.
        let deepest = (-16..=16)
            .map(|step| depth(POOL[0] + 0.25 * step as f32, 6.0))
            .fold(0.0, f32::max);
        assert!(deepest > 0.05, "the channel runs {deepest} m deep");
        assert_eq!(depth(12.0, 10.0), 0.0, "the beach beside it is dry");
    }

    #[test]
    fn the_cameras_stand_above_the_ground_and_the_sea() {
        for plate in PLATES {
            let ground = creek_bed(plate.eye[0], plate.eye[2]).max(crate::SEA_LEVEL);
            assert!(plate.eye[1] > ground + 1.0, "{}", plate.name);
        }
    }
}
