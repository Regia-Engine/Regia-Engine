// SPDX-License-Identifier: MPL-2.0
//! KI-GP-016 (ADR-10140): the deterministic AI's `LineOfSight` over the native world query.
//! `NativeLos` answers exactly what `WorldGeom::line_of_sight` answers, through the seam the
//! sighting board and the influence queries ask.
#![cfg(feature = "stage_b")]
#![allow(clippy::unwrap_used)]

use regia_detsim::ai::LineOfSight;
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{CookedTile, CookedTriangle, TriKind, encode_canonical};
use regia_world_geom::{NativeLos, WorldGeom};

fn with_floor(y_mm: i32) -> WorldGeom {
    let input = GroundInput {
        lattice_n: 17,
        width_m: 32.0,
        offset_m: 0.0,
        step_m: 0.03125,
        counts: vec![0; 17 * 17],
    };
    let mut canonical = cook(&CookInputs {
        document: b"(version: 1, ground_tile_cells: 16, layers: [])",
        ground: &input,
        terrain: None,
        read_file: &|_| Err("no sources".into()),
    })
    .unwrap()
    .file
    .canonical;
    canonical.tiles = vec![CookedTile {
        origin_mm: [0, 0],
        triangles: vec![CookedTriangle {
            v: [[-10000, y_mm, -10000], [0, y_mm, 10000], [10000, y_mm, -10000]],
            kind: TriKind::Floor,
            flags: 0,
            layer: 0,
            index: 0,
            section: None,
            material: 0,
        }],
    }];
    WorldGeom::from_canonical_bytes(&encode_canonical(&canonical).unwrap()).unwrap()
}

/// What a perception or influence query sees: only the seam.
fn sees<L: LineOfSight>(los: &L, from: [f32; 3], to: [f32; 3]) -> bool {
    los.clear(from, to)
}

#[test]
fn native_los_adapter_matches_line_of_sight() {
    let geom = with_floor(3000);
    let state = geom.new_state();
    let los = NativeLos {
        geom: &geom,
        state: &state,
    };
    let cases = [
        // Through the floor at 3 m: blocked.
        ([1.0, 10.0, 0.0], [1.0, -10.0, 0.0], false),
        // Above it: clear.
        ([1.0, 10.0, 0.0], [1.0, 11.0, 0.0], true),
        // Level, above the floor: clear.
        ([-4.0, 5.0, -4.0], [4.0, 5.0, 4.0], true),
    ];
    for (from, to, clear) in cases {
        assert_eq!(geom.line_of_sight(&state, from, to), clear, "{from:?} -> {to:?}");
        assert_eq!(
            sees(&los, from, to),
            clear,
            "{from:?} -> {to:?} through NativeLos"
        );
        assert_eq!(sees(&&los, from, to), clear, "by reference");
    }
}
