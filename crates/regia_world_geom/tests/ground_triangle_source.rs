// SPDX-License-Identifier: MPL-2.0
//! `GroundLattice` as a `TriangleSource` (spec 121 § 3): every overlap query answers what a scan of
//! every triangle answers, in the same strictly ascending order, at every tile level.

#![allow(clippy::unwrap_used)]

use regia_phys_core::geom::tri_source::{SourceTriangle, TriangleSource, aabb_overlaps_triangle};
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_world_geom::GroundMode;
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{CutBitmap, WorldGeomCooked};
use regia_world_geom::ground::{GroundLattice, cut_bit_index, vertex_m};

/// 72 cells: four 16-cell tiles and one 8-cell tile a side.
const CELLS: u32 = 72;
const TILE: u32 = 16;

/// A bumpy lattice cooked at full pitch, then thinned to one level per ground tile.
fn lattice(level_of: impl Fn(u32, u32) -> u8) -> WorldGeomCooked {
    let n = CELLS + 1;
    let ground = GroundInput {
        lattice_n: n,
        width_m: 72.0,
        offset_m: 0.0,
        step_m: 1.0 / 32.0,
        counts: (0..n * n).map(|v| ((v * 7919) % 97) as u16).collect(),
    };
    let mut cooked = cook(&CookInputs {
        document: b"(version: 1, ground_tile_cells: 16, layers: [])",
        ground: &ground,
        terrain: None,
        read_file: &|path| Err(format!("{path}: not found")),
    })
    .unwrap()
    .file
    .canonical;
    cooked.ground = GroundMode::Nested { max_level: 4 };
    let per = cooked.lattice.tiles_per_side();
    for tile in 0..per * per {
        let (a, b) = (tile % per, tile / per);
        let level = level_of(a, b);
        let (x0, x1) = cooked.lattice.tile_cells(a);
        let (z0, z1) = cooked.lattice.tile_cells(b);
        let step = 1usize << level;
        cooked.tile_levels[tile as usize] = level;
        cooked.ground_counts[tile as usize] = (z0..=z1)
            .step_by(step)
            .flat_map(|j| (x0..=x1).step_by(step).map(move |i| (i, j)))
            .map(|(i, j)| ground.counts[(j * n + i) as usize])
            .collect();
        if level == 0 && x1 - x0 == TILE && z1 - z0 == TILE {
            let mut bits = vec![0u64; (2 * TILE * TILE).div_ceil(64) as usize];
            for (i, j, t) in [(0, 0, 0), (5, 3, 1), (15, 15, 0), (15, 15, 1)] {
                let bit = cut_bit_index(TILE, i, j, t);
                bits[(bit / 64) as usize] |= 1 << (bit % 64);
            }
            cooked.cut_bitmaps.push(CutBitmap { tile, bits });
        }
    }
    cooked.check().unwrap();
    cooked
}

/// Every uncut ground triangle with its id, by a scan of the whole lattice.
fn every_triangle(ground: &GroundLattice<'_>) -> Vec<(u32, [Vec3; 3])> {
    let l = ground.lattice();
    let mut out = Vec::new();
    for j in 0..CELLS {
        for i in 0..CELLS {
            let tile = ground.tile_of_cell(i, j);
            let (tx0, _) = l.tile_cells(tile % l.tiles_per_side());
            let (tz0, _) = l.tile_cells(tile / l.tiles_per_side());
            let step = 1 << ground.tile_level(tile);
            if (i - tx0) % step != 0 || (j - tz0) % step != 0 {
                continue;
            }
            for (t, (v, cut)) in ground.cell_triangles(i, j).unwrap().into_iter().enumerate() {
                if !cut {
                    out.push((
                        2 * (j * CELLS + i) + t as u32,
                        v.map(|p| Vec3::new(p[0], p[1], p[2])),
                    ));
                }
            }
        }
    }
    out
}

fn assert_same(ground: &GroundLattice<'_>, all: &[(u32, [Vec3; 3])], aabb: Aabb, what: &str) -> usize {
    let expected: Vec<u32> = all
        .iter()
        .filter(|(_, v)| {
            // A cheap plan-view reject first; the shared test decides the rest.
            let outside = |lo: f32, hi: f32, a: f32, b: f32, c: f32| {
                (a < lo && b < lo && c < lo) || (a > hi && b > hi && c > hi)
            };
            !outside(aabb.lower.x, aabb.upper.x, v[0].x, v[1].x, v[2].x)
                && !outside(aabb.lower.z, aabb.upper.z, v[0].z, v[1].z, v[2].z)
                && aabb_overlaps_triangle(aabb, *v)
        })
        .map(|(id, _)| *id)
        .collect();
    let mut seen: Vec<SourceTriangle> = Vec::new();
    ground.visit_overlaps(aabb, &mut |tri| {
        seen.push(tri);
        true
    });
    let ids: Vec<u32> = seen.iter().map(|t| t.id).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{what}: order {ids:?}");
    assert_eq!(ids, expected, "{what}: {aabb:?}");
    for tri in seen {
        assert_eq!(ground.triangle_by_id(tri.id), Some(tri), "{what}");
    }
    ids.len()
}

fn tall(x0: f32, x1: f32, z0: f32, z1: f32) -> Aabb {
    Aabb {
        lower: Vec3::new(x0, -100.0, z0),
        upper: Vec3::new(x1, 100.0, z1),
    }
}

fn check_lattice(cooked: &WorldGeomCooked, what: &str) {
    let ground = GroundLattice::new(cooked);
    let all = every_triangle(&ground);
    let at = |i: u32| vertex_m(&cooked.lattice, i);
    // Strictly inside every full-pitch cell, so inside every part of every coarse cell.
    for j in 0..CELLS {
        for i in 0..CELLS {
            let aabb = tall(at(i) + 0.3, at(i) + 0.7, at(j) + 0.3, at(j) + 0.7);
            let hits = assert_same(&ground, &all, aabb, what);
            let tile = ground.tile_of_cell(i, j);
            assert!(
                hits > 0 || ground.tile_level(tile) == 0,
                "{what}: no ground in cell {i} {j}"
            );
        }
    }
    // Around every vertex: tile borders, coarse cell borders and the map edge.
    for j in 0..=CELLS {
        for i in 0..=CELLS {
            let aabb = tall(at(i) - 0.1, at(i) + 0.1, at(j) - 0.1, at(j) + 0.1);
            assert_same(&ground, &all, aabb, what);
        }
    }
    // Wider boxes that start and end anywhere, some partly off the map.
    let mut state = 1u32;
    let mut next = |span: f32| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as f32 / (1 << 24) as f32 * span
    };
    for _ in 0..400 {
        let (x, z) = (next(80.0) - 40.0, next(80.0) - 40.0);
        let aabb = tall(x, x + next(30.0), z, z + next(30.0));
        assert_same(&ground, &all, aabb, what);
    }
    let map = tall(-40.0, 40.0, -40.0, 40.0);
    assert_eq!(assert_same(&ground, &all, map, what), all.len());
}

#[test]
fn overlap_queries_match_a_full_scan_at_every_level() {
    for level in 0..=4u8 {
        // The short last tile has 8 cells, so it takes level 3 at most.
        let cooked = lattice(|a, b| if a == 4 || b == 4 { level.min(3) } else { level });
        check_lattice(&cooked, &format!("level {level}"));
    }
}

#[test]
fn overlap_queries_match_a_full_scan_on_mixed_levels() {
    let cooked = lattice(|a, b| {
        let level = ((3 * a + 2 * b) % 5) as u8;
        if a == 4 || b == 4 { level.min(3) } else { level }
    });
    check_lattice(&cooked, "mixed levels");
}

#[test]
fn a_huge_finite_box_visits_the_whole_ground() {
    let cooked = lattice(|_, _| 0);
    let ground = GroundLattice::new(&cooked);
    let all = every_triangle(&ground);
    let huge = Aabb {
        lower: Vec3::new(-1.0e30, -1.0e30, -1.0e30),
        upper: Vec3::new(1.0e30, 1.0e30, 1.0e30),
    };
    let mut seen = 0;
    ground.visit_overlaps(huge, &mut |_| {
        seen += 1;
        true
    });
    assert_eq!(seen, all.len());
}
