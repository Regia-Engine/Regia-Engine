// SPDX-License-Identifier: MPL-2.0
//! The lattice ground answers the physics core's shared terrain query (`TerrainHeight`, ADR-14207): the
//! same heights as `ground_at`, the owning triangle's slope, `None` off the map, and no displacement.
#![allow(clippy::unwrap_used)]

use regia_phys_core::geom::TerrainHeight;
use regia_world_geom::WorldGeom;
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::encode_canonical;
use regia_world_geom::ground::{GroundAt, GroundLattice, vertex_m};

/// A 17 x 17 lattice over 32 m (2 m cells) that rises 0.5 m per metre east and 1 m per metre north.
fn ramp() -> WorldGeom {
    let n = 17u32;
    let input = GroundInput {
        lattice_n: n,
        width_m: 32.0,
        offset_m: 0.0,
        step_m: 0.03125,
        counts: (0..n * n).map(|k| ((k % n) * 32 + (k / n) * 64) as u16).collect(),
    };
    let cooked = cook(&CookInputs {
        document: b"(version: 1, ground_tile_cells: 16, layers: [])",
        ground: &input,
        terrain: None,
        read_file: &|_| Err("no sources".into()),
    })
    .unwrap()
    .file
    .canonical;
    WorldGeom::from_canonical_bytes(&encode_canonical(&cooked).unwrap()).unwrap()
}

#[test]
fn the_lattice_answers_the_terrain_trait() {
    let geom = ramp();
    let ground = GroundLattice::new(geom.cooked());
    let lattice = *ground.lattice();
    let (x0, x1) = (vertex_m(&lattice, 0), vertex_m(&lattice, lattice.lattice_n - 1));
    let mut checked = 0;
    for a in 0..=40u32 {
        for b in 0..=40u32 {
            let x = x0 + (x1 - x0) * (a as f32 + 0.37) / 41.5;
            let z = x0 + (x1 - x0) * (b as f32 + 0.61) / 41.5;
            let GroundAt::Ground(y) = ground.ground_at(x, z) else {
                panic!("({x}, {z}) is on the map")
            };
            assert_eq!(
                ground.height(x, z).map(f32::to_bits),
                Some(y.to_bits()),
                "height at ({x}, {z})"
            );
            assert_eq!(
                ground.base_height(x, z).map(f32::to_bits),
                Some(y.to_bits()),
                "base at ({x}, {z})"
            );
            let [gx, gz] = ground.gradient(x, z).unwrap();
            assert!(
                (gx - 0.5).abs() < 1e-5 && (gz - 1.0).abs() < 1e-5,
                "slope ({gx}, {gz}) at ({x}, {z})"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 41 * 41);
    let off = x1 + 10.0;
    assert_eq!(ground.height(off, off), None);
    assert_eq!(ground.base_height(off, x0), None);
    assert_eq!(ground.gradient(x0, off), None);
    assert!(!ground.displaced());
    assert!(!ground.above_run([x0, 1.0e6, x0], [1.0, 0.0, 1.0], 0, 4, 4));
}
