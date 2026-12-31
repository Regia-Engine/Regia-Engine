// SPDX-License-Identifier: MPL-2.0
//! The size limits of a canonical section: a value the queries cannot index is refused by the check
//! the loader and the cook share, and the largest usable value is not.
#![allow(clippy::unwrap_used)]

use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{CookedTile, CookedTriangle, TriKind, VertexHeightMm, WorldGeomCooked};
use regia_world_geom::meshlayers::GroundMode;

fn flat() -> WorldGeomCooked {
    let ground = GroundInput {
        lattice_n: 17,
        width_m: 2.0,
        offset_m: 0.0,
        step_m: 0.03125,
        counts: vec![0; 17 * 17],
    };
    cook(&CookInputs {
        document: b"(version:1, ground_tile_cells: 16, layers:[])",
        ground: &ground,
        terrain: None,
        read_file: &|_| Err("no source".into()),
    })
    .unwrap()
    .file
    .canonical
}

/// A lattice of `n` samples a side, every tile at its coarsest level.
fn coarse(n: u32) -> WorldGeomCooked {
    let mut c = flat();
    c.lattice.lattice_n = n;
    c.lattice.ground_tile_cells = 256;
    c.ground = GroundMode::Nested { max_level: 8 };
    let tiles = (c.lattice.tiles_per_side() as usize).pow(2);
    c.tile_levels = vec![8; tiles];
    c.ground_counts = vec![vec![0; 4]; tiles];
    c.cut_bitmaps.clear();
    c
}

/// Vertex ids are `row * n + column` in 32 bits, so 65 536 samples a side is the most a section can
/// address: one more, and the id of the last row is another vertex's.
#[test]
fn a_lattice_wider_than_its_vertex_ids_is_refused() {
    let mut wide = coarse(65_537);
    wide.ring_pins = vec![VertexHeightMm {
        vertex: 65_536,
        height_mm: 5_000,
    }];
    let error = wide.check().unwrap_err().to_string();
    assert!(error.contains("lattice_n"), "{error}");
    let ground = GroundInput {
        lattice_n: 65_537,
        width_m: 2.0,
        offset_m: 0.0,
        step_m: 0.03125,
        counts: Vec::new(),
    };
    let error = ground.lattice(256).unwrap_err().to_string();
    assert!(error.contains("65536"), "{error}");
    // 32 769 samples (every tile whole) pass, and 65 536 is not refused for its width.
    coarse(32_769).check().unwrap();
    let error = coarse(65_536).check().unwrap_err().to_string();
    assert!(!error.contains("lattice_n"), "{error}");
}

/// Queries name a triangle by 16 bits of tile and 16 bits of place in it. The shared check refuses a
/// tile with more, so a cook fails where the load of its file would.
#[test]
fn a_tile_with_more_triangles_than_its_ids_is_refused() {
    let with = |count: u32| {
        let mut c = flat();
        c.tiles = vec![CookedTile {
            origin_mm: [0, 0],
            triangles: (0..count)
                .map(|index| CookedTriangle {
                    v: [[0, 0, 0], [0, 0, 900], [900, 0, 0]],
                    kind: TriKind::Floor,
                    flags: 0,
                    layer: 0,
                    index,
                    section: None,
                    material: 0,
                })
                .collect(),
        }];
        c
    };
    with(65_536).check().unwrap();
    let error = with(65_537).check().unwrap_err().to_string();
    assert!(error.contains("65536"), "{error}");
}
