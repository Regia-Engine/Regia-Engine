// SPDX-License-Identifier: MPL-2.0
//! Beach-lab scenarios that do not need a GPU: crater flood volume and driftwood roll.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_terrain::beach_lab::{
    BEACH_SEA_DENSITY, CRATER_FLOOD_REL_TOLERANCE, CRATER_SYNC_REL_TOLERANCE, crater_flood, crater_flood_ok,
    driftwood_rolls,
};

#[test]
fn crater_flood_fills_from_the_swash_and_conserves_volume() {
    let report = crater_flood().expect("flood");
    let volume_before_m3 = report.volume_before_m3;
    let volume_after_sync_m3 = report.volume_after_sync_m3;
    let volume_after_m3 = report.volume_after_m3;
    let rel_error = report.rel_error;
    let sync_rel_error = report.sync_rel_error;
    let depth_m = report.depth_m;
    let wetness = report.wetness;
    println!(
        "beachlab crater volume_before={volume_before_m3:.8} volume_after_sync={volume_after_sync_m3:.8} volume_after={volume_after_m3:.8} rel={rel_error:.3e} sync_rel={sync_rel_error:.3e} depth={depth_m:.4} wetness={wetness:.4}"
    );
    assert!(report.started_dry);
    assert!(report.sync_rel_error < CRATER_SYNC_REL_TOLERANCE);
    assert!(report.rel_error < CRATER_FLOOD_REL_TOLERANCE);
    assert!(report.depth_m > 0.25, "depth {}", report.depth_m);
    assert!(report.wetness > 0.0, "wetness {}", report.wetness);
    assert!(report.bed_height_m < 0.0, "bed {}", report.bed_height_m);
    assert!(crater_flood_ok(&report));
}

#[test]
fn driftwood_floats_and_rolls_toward_an_off_centre_com() {
    let rolls = driftwood_rolls().expect("rolls");
    assert_eq!(rolls.len(), 2);
    let root = rolls
        .iter()
        .find(|roll| roll.matches_name("driftwood_root_flare_s1"))
        .expect("root_flare");
    let fork = rolls
        .iter()
        .find(|roll| roll.matches_name("driftwood_limb_fork_s1"))
        .expect("limb_fork");
    assert_eq!(root.hull_count, 2);
    assert_eq!(fork.hull_count, 4);
    assert!(root.floats, "root force_y {} mass {}", root.force_y, root.mass_kg);
    assert!(fork.floats, "fork force_y {} mass {}", fork.force_y, fork.mass_kg);
    assert!(
        root.rolled,
        "root com y {} -> {}",
        root.com_y_before, root.com_y_after
    );
    assert!(
        fork.rolled,
        "fork com y {} -> {}",
        fork.com_y_before, fork.com_y_after
    );
    assert!(root.center_of_mass[0] < -0.2);
    assert!(fork.center_of_mass[0] < -0.05);
    assert!((BEACH_SEA_DENSITY - 1025.0).abs() < f32::EPSILON);
}
