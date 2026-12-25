// SPDX-License-Identifier: MPL-2.0
//! End-to-end integration tests for Terrain R3 spline cut-and-fill corridors
//! (`docs/specs/82-terrain-editing.md` § 16, ADR-16089).

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_scene::spline::Spline;
use regia_terrain::{
    BankKind, CdlodConfig, ClampKind, CorridorApplyOptions, CorridorDitch, CorridorProfile, CutBench,
    EditLayerOp, Superelevation, Terrain, TerrainCorridorMasks, TerrainEditLayers, TerrainLayers, TerrainMap,
    VerticalProfile, VerticalProfileMode, apply_corridor_to_world, evaluate_corridor, straight_spline,
};

fn flat_map(n: u32, world_width: f32, height: f32) -> TerrainMap {
    TerrainMap::from_heights(n, n, vec![height; (n * n) as usize], world_width, 100.0, -50.0)
        .expect("flat map")
}

fn tilted_map(n: u32, world_width: f32, base: f64, slope_x: f64, slope_z: f64) -> TerrainMap {
    let mut heights = Vec::with_capacity((n * n) as usize);
    let dx = f64::from(world_width) / f64::from(n - 1);
    let half = 0.5 * f64::from(world_width);
    for row in 0..n {
        let z = -half + f64::from(row) * dx;
        for col in 0..n {
            let x = -half + f64::from(col) * dx;
            heights.push((base + slope_x * x + slope_z * z) as f32);
        }
    }
    TerrainMap::from_heights(n, n, heights, world_width, 100.0, -50.0).expect("tilted map")
}

#[test]
fn straight_corridor_flat_plane_analytic_trapezoid_and_mass_haul() {
    // 161x161 over 80 m => 0.5 m spacing.
    let map = flat_map(161, 80.0, 10.0);
    // Half cut (y = 6.0 for x in [-20, 0]) and half fill (y = 14.0 for x in [0, 20]) on flat y = 10:
    // Use separate clean prisms to verify exact analytic areas and volumes, then verify mass-haul.
    let spline = straight_spline([-20.0, 0.0], [20.0, 0.0], 6.0);
    let profile = CorridorProfile {
        bed_half_width_left_m: 3.0,
        bed_half_width_right_m: 5.0, // asymmetric bed (total 8 m)
        cross_fall_pct: 0.0,
        cut_slope_hv: 1.5,
        fill_slope_hv: 2.0,
        vertical: VerticalProfile {
            mode: VerticalProfileMode::SplineY,
            vertical_curve_k_m: 0.0,
            ..VerticalProfile::default()
        },
        ..CorridorProfile::default()
    };
    let eval = evaluate_corridor(&map, &spline, None, &profile).expect("evaluate");
    let v = &eval.preview.volumes;
    // Depth = 4 m, bed = 8 m, both cut slopes 1.5 H:V -> run = 6 m per side -> top = 20 m.
    // Area = 0.5 * (8 + 20) * 4 = 56 m^2; length = 40 m => V = 2240 m^3.
    assert!((v.aea_cut_m3 - 2240.0).abs() < 1.0e-5, "aea_cut={}", v.aea_cut_m3);
    assert_eq!(v.aea_fill_m3, 0.0);
    assert!(
        (v.cell_cut_m3 - v.aea_cut_m3).abs() <= v.discretization_bound_m3,
        "cell {} vs aea {} > bound {}",
        v.cell_cut_m3,
        v.aea_cut_m3,
        v.discretization_bound_m3
    );
    // Mass-haul ordinate increases monotonically from 0 to 2240 across all stations.
    assert_eq!(v.stations.first().expect("first").mass_haul_ordinate_m3, 0.0);
    assert!((v.stations.last().expect("last").mass_haul_ordinate_m3 - 2240.0).abs() < 1.0e-5);
}

#[test]
fn tilted_plane_exact_catch_points_and_discretization_bound() {
    // Ground plane g(x, z) = 12.0 + 0.2 * z.
    // Corridor along +X at z = 0, y = 12.0, symmetric half-width 4.0 m, crown 0.
    // Right (+Z) edge at z = 4: g = 12.8 > 12.0 => cut of 0.8 m.
    // With cut_slope_hv = 2.0 (rise 0.5/m): 12.0 + 0.5 d = 12.8 + 0.2 d => 0.3 d = 0.8 => d = 8/3 m.
    // Left (-Z) edge at z = -4: g = 11.2 < 12.0 => fill of 0.8 m.
    // With fill_slope_hv = 2.5 (drop 0.4/m): 12.0 - 0.4 d = 11.2 - 0.2 d => 0.2 d = 0.8 => d = 4.0 m.
    let map = tilted_map(161, 80.0, 12.0, 0.0, 0.2);
    let spline = straight_spline([-15.0, 0.0], [15.0, 0.0], 12.0);
    let profile = CorridorProfile {
        bed_half_width_left_m: 4.0,
        bed_half_width_right_m: 4.0,
        cross_fall_pct: 0.0,
        cut_slope_hv: 2.0,
        fill_slope_hv: 2.5,
        vertical: VerticalProfile {
            mode: VerticalProfileMode::SplineY,
            vertical_curve_k_m: 0.0,
            ..VerticalProfile::default()
        },
        ..CorridorProfile::default()
    };
    let eval = evaluate_corridor(&map, &spline, None, &profile).expect("tilted");
    for st in &eval.preview.stations {
        assert_eq!(st.right_kind, BankKind::Cut);
        assert_eq!(st.left_kind, BankKind::Fill);
        assert!((st.right_catch_run_m - (8.0 / 3.0)).abs() < 1.0e-5);
        assert!((st.left_catch_run_m - 4.0).abs() < 1.0e-5);
    }
    let v = &eval.preview.volumes;
    assert!((v.cell_cut_m3 - v.aea_cut_m3).abs() <= v.discretization_bound_m3);
    assert!((v.cell_fill_m3 - v.aea_fill_m3).abs() <= v.discretization_bound_m3);
}

#[test]
fn apply_edit_layer_masks_pngs_clamping_and_bit_exact_outside_and_undo() {
    let dir = regia_test_utils::unique_temp_dir("corridor-e2e");
    let map = flat_map(65, 64.0, 20.0);
    let hf = map.to_heightfield();
    let terrain = Terrain::new(
        &hf,
        64.0,
        100.0,
        -50.0,
        CdlodConfig::default(),
        4,
        TerrainLayers::default(),
    )
    .expect("terrain");
    let before_bits: Vec<u32> = terrain.map.heights().iter().map(|h| h.to_bits()).collect();

    let mut world = World::new();
    let ent = world.spawn(terrain).id();
    let spline = Spline::through([
        Vec3::new(-16.0, 8.0, -4.0),
        Vec3::new(0.0, 8.0, 4.0),
        Vec3::new(16.0, 8.0, -4.0),
    ]);
    let profile = CorridorProfile {
        bed_half_width_left_m: 3.0,
        bed_half_width_right_m: 3.0,
        cross_fall_pct: 2.0,
        superelevation: Some(Superelevation {
            factor_m: 30.0,
            max_pct: 6.0,
        }),
        ditch: Some(CorridorDitch {
            width_m: 1.0,
            depth_m: 0.4,
        }),
        cut_bench: Some(CutBench {
            interval_m: 4.0,
            width_m: 1.5,
        }),
        max_cut_m: 8.0, // 12 m cut gets clamped!
        catch_rounding_m: 1.0,
        vertical: VerticalProfile {
            mode: VerticalProfileMode::SplineY,
            ..VerticalProfile::default()
        },
        ..CorridorProfile::default()
    };
    let opts = CorridorApplyOptions {
        layer_name: "canal_r3".into(),
        bank_material_layer: Some(1),
    };
    let out = apply_corridor_to_world(&mut world, ent, &spline, None, &profile, &opts).expect("apply");
    assert!(!out.evaluation.preview.clamped_stations.is_empty());
    assert!(
        out.evaluation
            .preview
            .clamped_stations
            .iter()
            .all(|c| c.kind == ClampKind::Cut)
    );
    // Write masks as 8-bit PNGs and convert to DensityMap / RegionMask.
    let paths = out.evaluation.masks.write_pngs(&dir, "canal_r3").expect("pngs");
    for p in &paths {
        assert!(p.exists(), "missing mask {}", p.display());
    }
    assert!(out.evaluation.masks.cut_density_map().is_some());
    assert!(out.evaluation.masks.fill_density_map().is_some());
    assert!(out.evaluation.masks.bank_density_map().is_some());
    assert!(out.evaluation.masks.bank_region_mask().is_some());
    assert!(
        world
            .get::<TerrainCorridorMasks>(ent)
            .and_then(|m| m.layers.get("canal_r3"))
            .is_some()
    );
    assert!(
        world
            .get::<TerrainEditLayers>(ent)
            .and_then(|s| s.find("canal_r3"))
            .is_some()
    );

    // Every untouched cell outside the footprint stays bit-for-bit identical.
    let dirty_set: std::collections::BTreeSet<usize> =
        out.evaluation.deltas.iter().map(|&(i, _)| i).collect();
    let after_bits: Vec<u32> = world
        .get::<Terrain>(ent)
        .expect("terrain")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    for (i, (&b, &a)) in before_bits.iter().zip(&after_bits).enumerate() {
        if !dirty_set.contains(&i) {
            assert_eq!(b, a, "untouched cell {i} changed bits");
        }
    }

    // Deleting the non-destructive edit layer restores every bit.
    regia_terrain::apply_op(&mut world, ent, &EditLayerOp::Delete { id: out.layer_id }).expect("delete");
    let restored_bits: Vec<u32> = world
        .get::<Terrain>(ent)
        .expect("terrain")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    assert_eq!(before_bits, restored_bits);
    let _ = std::fs::remove_dir_all(&dir);
}
