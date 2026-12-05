// SPDX-License-Identifier: MPL-2.0
//! A square heightfield whose sample intervals are not `2^root · grid` (6561 samples over 2050 m,
//! grid 32, root 8). Level 0 of that root has 8192 cells for 6560 intervals, so the draw stretches
//! the quadtree to the lattice pitch ([`quadtree_span`], 2560 m) and centres it on the map: the
//! quadtree overhangs every edge by 255 m. The drawn rectangles, the min/max bounds, the dirty
//! updates, the overlap test and the height-error lookup must all use that one frame (ADR-13211).

use regia_asset::Heightfield;
use regia_terrain::cdlod::eval_node_vertex;
use regia_terrain::{
    CdlodConfig, Crater, HeightMips, MinMaxPyramid, QuadNode, Terrain, TerrainLayers, TerrainMap,
    apply_crater, lod_height_error, quadtree_span, select_nodes,
};

const SAMPLES: u32 = 6561;
const WIDTH_M: f32 = 2050.0;
const GRID: u32 = 32;
const ROOT: u32 = 8;
const HEIGHT_SCALE: f32 = 200.0;
const HEIGHT_OFFSET: f32 = -100.0;

/// Smooth relief with features a few level-0 nodes wide, so bounds measured over the wrong
/// samples miss the drawn heights.
fn sample(col: u32, row: u32) -> u16 {
    let (c, r) = (col as f32, row as f32);
    let h = 0.5
        + 0.25 * (c * 0.013).sin() * (r * 0.017).cos()
        + 0.12 * ((c + 2.0 * r) * 0.021).sin()
        + 0.08 * (c * 0.047 - r * 0.031).cos();
    (h.clamp(0.0, 1.0) * 65535.0).round() as u16
}

fn padded_terrain() -> Terrain {
    let heightfield = Heightfield {
        width: SAMPLES,
        height: SAMPLES,
        samples: (0..SAMPLES)
            .flat_map(|row| (0..SAMPLES).map(move |col| sample(col, row)))
            .collect(),
    };
    Terrain::new(
        &heightfield,
        WIDTH_M,
        HEIGHT_SCALE,
        HEIGHT_OFFSET,
        CdlodConfig::with_grid_size(GRID),
        ROOT,
        TerrainLayers::default(),
    )
    .expect("a valid terrain")
}

fn draw_span(map: &TerrainMap) -> f32 {
    quadtree_span(map.quadtree_width(), map.quadtree_samples(), GRID, ROOT)
}

/// Eyes over the whole map: the centre, the corners, the edge midpoints and points between.
const EYES: [[f32; 2]; 10] = [
    [0.0, 0.0],
    [-1000.0, -1000.0],
    [1010.0, -990.0],
    [-990.0, 1015.0],
    [1000.0, 1000.0],
    [512.0, -300.0],
    [-700.0, 250.0],
    [90.0, 860.0],
    [-1024.0, 0.0],
    [0.0, 1024.0],
];

/// Every failure of a node: its draw rectangle misses the map, or one of its vertices (unmorphed
/// and fully morphed) lies outside the node's bounds.
fn node_failures(terrain: &Terrain, pyramid: &MinMaxPyramid, node: QuadNode, out: &mut Vec<String>) {
    let map = &terrain.map;
    let span = draw_span(map);
    let (min_x, min_z, size) = node.draw_rect(map, ROOT, GRID);
    let ([lo_x, lo_z], [hi_x, hi_z]) = (map.world_min(), map.world_max());
    if !(min_x < hi_x && min_x + size > lo_x && min_z < hi_z && min_z + size > lo_z) {
        out.push(format!(
            "{node:?}: draw rect ({min_x}, {min_z}, {size}) lies outside the map"
        ));
        return;
    }
    let aabb = pyramid.node_aabb_at(node, span, ROOT, map.grid_origin());
    let mut worst = 0.0f32;
    let mut at = [0.0f32; 3];
    for gz in 0..=GRID {
        for gx in 0..=GRID {
            for t in [0.0, 1.0] {
                let v = eval_node_vertex(map, &terrain.cdlod, node, ROOT, gx, gz, t);
                let out_by = (aabb.min.y - v[1]).max(v[1] - aabb.max.y);
                if out_by > worst {
                    worst = out_by;
                    at = v;
                }
            }
        }
    }
    // 1 mm over the f32 rounding of the bilinear sample.
    if worst > 1e-3 {
        out.push(format!(
            "{node:?}: vertex {at:?} lies {worst} m outside the bounds [{}, {}]",
            aabb.min.y, aabb.max.y
        ));
    }
}

/// Checks the selection at every eye plus every node of levels 4 and up.
fn bound_failures(terrain: &Terrain, pyramid: &MinMaxPyramid, eyes: &[[f32; 2]]) -> (usize, Vec<String>) {
    let mut failures = Vec::new();
    let mut checked = 0usize;
    for &eye in eyes {
        let selection = select_nodes(&terrain.map, pyramid, &terrain.cdlod, ROOT, eye, None);
        for draw in &selection.nodes {
            checked += 1;
            node_failures(terrain, pyramid, draw.node, &mut failures);
        }
    }
    for level in 4..=ROOT {
        let count = 1u32 << (ROOT - level);
        for z in 0..count {
            for x in 0..count {
                let node = QuadNode { level, x, z };
                let (min_x, min_z, size) = node.draw_rect(&terrain.map, ROOT, GRID);
                let ([lo_x, lo_z], [hi_x, hi_z]) = (terrain.map.world_min(), terrain.map.world_max());
                // Nodes wholly in the overhang are never drawn; the selection check covers them.
                if min_x < hi_x && min_x + size > lo_x && min_z < hi_z && min_z + size > lo_z {
                    checked += 1;
                    node_failures(terrain, pyramid, node, &mut failures);
                }
            }
        }
    }
    (checked, failures)
}

fn report(what: &str, checked: usize, failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{what}: {} of {checked} nodes fail, e.g.\n{}",
        failures.len(),
        failures.iter().take(8).cloned().collect::<Vec<_>>().join("\n")
    );
}

/// Every drawn node lies on the map and its bounds contain every vertex the draw places.
#[test]
fn padded_span_bounds_contain_every_drawn_vertex() {
    let terrain = padded_terrain();
    let span = draw_span(&terrain.map);
    assert_eq!(
        span, 2560.0,
        "6561 samples, grid 32, root 8 draw on a 2560 m quadtree"
    );
    let (checked, failures) = bound_failures(&terrain, &terrain.minmax, &EYES);
    report("padded span", checked, &failures);
}

/// A crater at the east edge, then the dirty update: the bounds still contain the drawn vertices
/// around it.
#[test]
fn padded_span_dirty_update_keeps_the_bounds() {
    let mut terrain = padded_terrain();
    let crater = Crater {
        center: [1003.0, -412.0],
        radius: 18.0,
        depth: 12.0,
        rim_height: 3.0,
    };
    let dirty = apply_crater(&mut terrain.map, &crater).expect("a valid crater");
    terrain.minmax.update_region(&terrain.map, &dirty);
    let (checked, failures) = bound_failures(&terrain, &terrain.minmax, &[[1003.0, -412.0], [990.0, -430.0]]);
    report("after the crater", checked, &failures);
}

/// The height-error report finds each point's drawn node: at level 0 the cell is the lattice
/// pitch, so the drawn surface is the heightfield to within the triangle split.
#[test]
fn padded_span_height_error_reads_the_drawn_nodes() {
    let terrain = padded_terrain();
    let span = draw_span(&terrain.map);
    let mips = HeightMips::build(&terrain.map);
    let errors = lod_height_error(&terrain.map, &mips, &terrain.cdlod, ROOT, 256, f32::INFINITY);
    for e in &errors {
        let cell = span / (1u32 << (ROOT - e.level)) as f32 / GRID as f32;
        assert_eq!(e.cell_m, cell, "level {}: the drawn cell", e.level);
    }
    let fine = errors[0];
    assert!(
        fine.max_m < 0.05,
        "level 0 (cell {} m) departs {} m from the heightfield",
        fine.cell_m,
        fine.max_m
    );
}
