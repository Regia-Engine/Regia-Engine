// SPDX-License-Identifier: MPL-2.0
//! Unit tests for `HeightGrid::rebuild_peaks_rect` and `HeightField::patch_heights_mm` (ADR-16495).

use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use regia_phys_core::geom::tri_source::{HeightField, TriangleSource};

fn sample_grid(side: usize) -> HeightGrid {
    let frame = GridFrame {
        origin: [-(side as f32 - 1.0) * 0.5, -(side as f32 - 1.0) * 0.5],
        spacing: 1.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, side, side, vec![10.0; side * side]).expect("grid")
}

#[test]
fn rebuild_peaks_rect_matches_full_rebuild_peaks() {
    let mut incremental = sample_grid(65);
    let mut full = incremental.clone();

    // Raise a local peak and dig a local pit.
    incremental.set_raw_sample(16, 16, 25.0);
    incremental.set_raw_sample(17, 16, 2.0);
    incremental.rebuild_peaks_rect(16, 18, 16, 17);

    full.set_raw_sample(16, 16, 25.0);
    full.set_raw_sample(17, 16, 2.0);
    full.rebuild_peaks();

    // Peak queries across tile boundaries and inside the edited tile must match.
    for z in [-30.0_f32, -16.0, 0.0, 16.0, 28.0] {
        let p_inc = incremental.peak_between([-30.0, 0.0, z], [30.0, 0.0, z]);
        let p_full = full.peak_between([-30.0, 0.0, z], [30.0, 0.0, z]);
        assert_eq!(p_inc, p_full, "peak mismatch on row z={z}");
    }
}

#[test]
fn height_field_patch_heights_mm_updates_surface_bounds_and_wake_aabb() {
    let grid = sample_grid(33);
    let mut hf = HeightField::from_grid(grid).expect("height field");
    let before = hf.height_at(0.0, 0.0).expect("center before");
    assert!((before - 10.0).abs() < 1e-4);

    // Patch a 3x3 square centered on (16, 16) = world (0, 0) down to 6.500 m (6500 mm).
    let patch = vec![6500_i32; 9];
    let (dirty, wake) = hf.patch_heights_mm(15, 15, 3, 3, &patch);
    assert!(!dirty.is_empty());
    // Strictly ascending (row, col) order.
    for pair in dirty.windows(2) {
        assert!(
            (pair[0].row, pair[0].col) < (pair[1].row, pair[1].col),
            "dirty cells not strictly ascending: {pair:?}"
        );
    }
    let wake = wake.expect("wake aabb");
    assert!(wake.lower.y <= 6.501, "wake lower y {}", wake.lower.y);
    assert!(wake.upper.y >= 9.999, "wake upper y {}", wake.upper.y);

    let after = hf.height_at(0.0, 0.0).expect("center after");
    assert!((after - 6.5).abs() < 1e-4, "patched height {after}");
    let far = hf.height_at(-14.0, -14.0).expect("far untouched");
    assert!((far - 10.0).abs() < 1e-4, "far height {far}");
    assert!(hf.bounds().lower.y <= 6.501);
}
