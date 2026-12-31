// SPDX-License-Identifier: MPL-2.0
//! Height-only floor probes (ADR-16463): `HoverGround::hover_height_after_motion` answers the
//! height of `hover_after_motion` bit for bit, and the wall-slide bisection reads it instead of the
//! full sample, so the probes skip the 4x4 footprint-tilt read.

use std::cell::Cell;

use super::HoverGround;
use super::ground::GroundView;
use crate::geom::TerrainHeight;
use crate::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use crate::geom::tris::{LayeredGroundParams, StaticTriSet};
use crate::linalg::Vec3;
use crate::motion::terrain_slide::terrain_wall_slide;
use crate::motion::{SlideBody, SlideGround, TerrainWallParams};
use crate::query::floor::{FloorLayerMode, FloorUnderParams, FloorUnderRule};
use crate::query::layered::LayeredGround;

/// A 17 x 17 grid, 2 m spacing, centered on the origin: a gentle ramp, a 8 m wall between
/// x = -2 and x = 0, and a raised corner from z = 4.
fn grid() -> HeightGrid {
    let mut samples = Vec::with_capacity(17 * 17);
    for z in 0..17 {
        for x in 0..17 {
            let ramp = (x as f32 - 8.0) * 0.125 + (z as f32 - 8.0) * 0.0625;
            let wall = if x >= 8 { 8.0 } else { 0.0 };
            let corner = if z >= 10 { 8.0 } else { 0.0 };
            samples.push(ramp + wall + corner);
        }
    }
    HeightGrid::new(
        GridFrame {
            origin: [-16.0, -16.0],
            spacing: 2.0,
            mirror_x: false,
            height_scale: Scale::IDENTITY,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        17,
        17,
        samples,
    )
    .expect("valid test grid")
}

/// Two stacked square slabs (y = 4 and y = 8) over the low half of the grid.
fn slabs() -> StaticTriSet {
    let mut triangles = Vec::new();
    for y in [4.0, 8.0] {
        triangles.extend([
            [[-14.0, y, -14.0], [-4.0, y, -4.0], [-4.0, y, -14.0]],
            [[-14.0, y, -14.0], [-14.0, y, -4.0], [-4.0, y, -4.0]],
        ]);
    }
    StaticTriSet::build(&triangles, &[], &[], LayeredGroundParams::default()).expect("valid test slabs")
}

/// The grid, counting footprint-gradient reads (each is the 4x4 tilt footprint).
struct Counting {
    grid: HeightGrid,
    footprints: Cell<u32>,
}

impl Counting {
    fn new() -> Self {
        Self {
            grid: grid(),
            footprints: Cell::new(0),
        }
    }
    fn take(&self) -> u32 {
        self.footprints.replace(0)
    }
}

impl TerrainHeight for Counting {
    fn height(&self, x: f32, z: f32) -> Option<f32> {
        TerrainHeight::height(&self.grid, x, z)
    }
    fn base_height(&self, x: f32, z: f32) -> Option<f32> {
        TerrainHeight::base_height(&self.grid, x, z)
    }
    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        TerrainHeight::gradient(&self.grid, x, z)
    }
    fn footprint_gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        self.footprints.set(self.footprints.get() + 1);
        TerrainHeight::footprint_gradient(&self.grid, x, z)
    }
    fn above_run(&self, p0: [f32; 3], d: [f32; 3], i: usize, j: usize, steps: usize) -> bool {
        TerrainHeight::above_run(&self.grid, p0, d, i, j, steps)
    }
    fn displaced(&self) -> bool {
        TerrainHeight::displaced(&self.grid)
    }
}

/// A [`SlideGround`] that keeps the provided `floor_height_after_motion`, so every probe goes
/// through `floor_after_motion` and the full hover sample: the path before the height-only probe.
struct FullSampleProbes<'a, G: SlideGround>(&'a G);

impl<G: SlideGround> SlideGround for FullSampleProbes<'_, G> {
    fn floor(&self, p: [f32; 3]) -> (f32, [f32; 2]) {
        self.0.floor(p)
    }
    fn floor_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2]) {
        self.0.floor_after_motion(from, to)
    }
    fn floor_and_tilt_after_motion(&self, from: [f32; 3], to: [f32; 3]) -> (f32, [f32; 2], [f32; 2]) {
        self.0.floor_and_tilt_after_motion(from, to)
    }
}

/// Start and end points over the whole grid: on the ramp, on and under the slabs, in free fall
/// high above, below the terrain, across the wall, and outside the grid.
fn motions() -> Vec<(Vec3, Vec3)> {
    let mut out = Vec::new();
    let xs = [-20.0, -13.0, -9.5, -5.0, -3.0, -1.25, -0.5, 0.75, 6.0, 15.5, 18.0];
    let ys = [-30.0, -0.5, 1.0, 4.5, 8.25, 12.0, 60.0];
    for &x in &xs {
        for &z in &[-12.0f32, -6.0, 0.5, 5.0, 14.0] {
            for &y in &ys {
                let from = Vec3::new(x, y, z);
                for (dx, dy, dz) in [
                    (0.0, 0.0, 0.0),
                    (2.5, -0.75, 0.0),
                    (-1.5, 3.0, 2.0),
                    (4.0, -9.0, -3.0),
                ] {
                    out.push((from, Vec3::new(x + dx, y + dy, z + dz)));
                }
            }
        }
    }
    out
}

fn assert_heights_match<G: HoverGround + ?Sized>(ground: &G, what: &str) {
    let mut probes = 0;
    for (from, to) in motions() {
        let full = ground.hover_after_motion(from, to).map(|s| s.height.to_bits());
        let height = ground.hover_height_after_motion(from, to).map(f32::to_bits);
        assert_eq!(height, full, "{what}: {from:?} -> {to:?}");
        let view = GroundView { ground };
        let (a, b) = (from.to_array(), to.to_array());
        assert_eq!(
            view.floor_height_after_motion(a, b).to_bits(),
            view.floor_after_motion(a, b).0.to_bits(),
            "{what} view: {from:?} -> {to:?}"
        );
        probes += 1;
    }
    assert!(probes > 1_000);
}

#[test]
fn height_probe_matches_the_full_sample_on_terrain_slabs_and_custom_rules() {
    let grid = grid();
    let slabs = slabs();
    assert_heights_match(
        &LayeredGround::terrain_only(&grid, LayeredGroundParams::default()),
        "terrain only",
    );
    assert_heights_match(
        &LayeredGround::new(&grid, Some(&slabs), LayeredGroundParams::default()),
        "terrain and slabs",
    );
    let nearest = FloorUnderRule::from_params(FloorUnderParams {
        layer_mode: FloorLayerMode::Nearest,
        ..FloorUnderParams::REGIA
    });
    assert!(!nearest.is_default_fast_path());
    assert_heights_match(
        &LayeredGround::new(&grid, Some(&slabs), LayeredGroundParams::default()).with_floor_rule(nearest),
        "nearest-layer rule",
    );
}

#[test]
fn layered_height_after_motion_matches_floor_after_motion() {
    let grid = grid();
    let slabs = slabs();
    for ground in [
        LayeredGround::terrain_only(&grid, LayeredGroundParams::default()),
        LayeredGround::new(&grid, Some(&slabs), LayeredGroundParams::default()),
    ] {
        for (from, to) in motions() {
            let (a, b) = (from.to_array(), to.to_array());
            let height = LayeredGround::floor_height_after_motion(&ground, a, b);
            assert_eq!(height.to_bits(), ground.floor_after_motion(a, b).0.to_bits());
            assert_eq!(
                height.to_bits(),
                ground.floor_and_tilt_after_motion(a, b).0.to_bits()
            );
            assert_eq!(
                height.to_bits(),
                SlideGround::floor_height_after_motion(&ground, a, b).to_bits()
            );
        }
    }
}

/// A body on the ramp driving +x into the wall: the slide stops it and bisects.
fn wall_body(ground: &impl SlideGround, z: f32, vz: f32) -> SlideBody {
    let start = [-3.5, 0.0, z];
    let y = ground.floor(start).0 + 0.5;
    SlideBody {
        start: Vec3::new(start[0], y, z),
        position: Vec3::new(-0.75, y, z + vz * 0.1),
        velocity: Vec3::new(27.5, 0.0, vz),
        rest: None,
        speed_cap: 60.0,
    }
}

#[test]
fn wall_slide_probes_skip_the_footprint_tilt_and_keep_every_bit() {
    let terrain = Counting::new();
    let ground = LayeredGround::terrain_only(&terrain, LayeredGroundParams::default());
    let view = GroundView { ground: &ground };
    let params = TerrainWallParams {
        bisect: [16, 12, 16],
        ..TerrainWallParams::REGIA
    };
    let mut cases = 0;
    let mut branches = std::collections::BTreeSet::new();
    for (z, vz) in [
        (-6.0, 0.0),
        (-6.0, 4.0),
        (-6.0, -4.0),
        (2.0, 9.0),
        (3.0, 6.0),
        (-12.0, -20.0),
    ] {
        let mut probed = wall_body(&view, z, vz);
        let mut full = probed;
        terrain.take();
        let new = terrain_wall_slide(&view, &mut probed, &params);
        let new_reads = terrain.take();
        let old = terrain_wall_slide(&FullSampleProbes(&view), &mut full, &params);
        let old_reads = terrain.take();

        assert_eq!(format!("{new:?}"), format!("{old:?}"), "outcome z {z} vz {vz}");
        assert_eq!(
            probed.position.to_array().map(f32::to_bits),
            full.position.to_array().map(f32::to_bits)
        );
        assert_eq!(
            probed.velocity.to_array().map(f32::to_bits),
            full.velocity.to_array().map(f32::to_bits)
        );
        assert!(new.hit_speed > 0.0, "z {z} vz {vz}: the body must hit the wall");
        // Only the bookend samples (the floor under the start, the proposed end and the final
        // position) still read the tilt, so the count does not depend on the bisection steps.
        let mut coarse = wall_body(&view, z, vz);
        terrain.take();
        let _ = terrain_wall_slide(
            &view,
            &mut coarse,
            &TerrainWallParams {
                bisect: [3, 2, 3],
                ..params
            },
        );
        let coarse_reads = terrain.take();
        assert_eq!(
            new_reads, coarse_reads,
            "z {z} vz {vz}: footprint reads grew with the probes"
        );
        assert!(
            new_reads <= 6,
            "z {z} vz {vz}: height probes read {new_reads} footprints"
        );
        assert!(
            old_reads >= new_reads + 2 * u32::from(params.bisect[0]),
            "z {z} vz {vz}: full-sample probes read {old_reads} footprints, height probes {new_reads}"
        );
        eprintln!(
            "wall slide z {z} vz {vz} {:?}: footprint reads {old_reads} -> {new_reads} ({} -> {} heightfield samples)",
            new.branch,
            old_reads * 16,
            new_reads * 16
        );
        branches.insert(format!("{:?}", new.branch));
        cases += 1;
    }
    assert_eq!(cases, 6);
    assert!(!branches.is_empty());
}
