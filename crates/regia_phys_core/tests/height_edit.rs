// SPDX-License-Identifier: MPL-2.0
//! Integer height edits on a height grid ([`regia_phys_core::geom::height_edit`], ADR-14925): the
//! cone crater, the berm ring, determinism of grids and dirty lists, degenerate inputs and the
//! height clamp. Heights read back in whole millimeters through `m_to_mm`.

use regia_phys_core::debris::fixed::m_to_mm;
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::height_edit::{HeightEditLimits, cone_dig, ring_raise};

fn flat(side: usize, h_mm: i32) -> HeightGrid {
    let h = h_mm as f32 / 1000.0;
    match HeightGrid::new(
        GridFrame::default(),
        HeightInterp::Bilinear,
        side,
        side,
        vec![h; side * side],
    ) {
        Ok(g) => g,
        Err(e) => panic!("grid: {e:?}"),
    }
}

fn mm(g: &HeightGrid, x: usize, z: usize) -> i32 {
    m_to_mm(g.sample(x, z))
}

fn all_mm(g: &HeightGrid) -> Vec<i32> {
    g.raw_samples().iter().map(|&h| m_to_mm(h)).collect()
}

const LIMITS: HeightEditLimits = HeightEditLimits::compat_fixture();

#[test]
fn height_edit_crater_is_a_cone_with_center_depth() {
    let mut g = flat(9, 0);
    let dirty = cone_dig(&mut g, 4, 4, 3, 3000, &LIMITS);
    assert_eq!(mm(&g, 4, 4), -3000);
    // Row-major dirty list (grid index `z * side + x` ascending), every edited cell once.
    let mut by_index = dirty.clone();
    by_index.sort_by_key(|(x, z)| z * 9 + x);
    by_index.dedup();
    assert_eq!(by_index, dirty);
    assert!(dirty.contains(&(4, 4)));
    // The rim at d == r is untouched (zero profile there).
    assert_eq!(mm(&g, 7, 4), 0);
    assert!(!dirty.contains(&(7, 4)));
    // Symmetry: opposite offsets match.
    assert_eq!(mm(&g, 3, 4), mm(&g, 5, 4));
    assert_eq!(mm(&g, 4, 3), mm(&g, 4, 5));
}

#[test]
fn height_edit_same_ops_twice_give_identical_grids_and_dirty_lists() {
    let mut a = flat(16, 1000);
    let mut b = flat(16, 1000);
    let da = cone_dig(&mut a, 7, 9, 4, 2500, &LIMITS);
    let db = cone_dig(&mut b, 7, 9, 4, 2500, &LIMITS);
    assert_eq!(a, b);
    assert_eq!(da, db);
    let ba = ring_raise(&mut a, 7, 9, 4, 2, 2500, &LIMITS);
    let bb = ring_raise(&mut b, 7, 9, 4, 2, 2500, &LIMITS);
    assert_eq!(a, b);
    assert_eq!(ba, bb);
}

#[test]
fn height_edit_berm_rises_outside_the_crater_only() {
    let mut g = flat(16, 0);
    cone_dig(&mut g, 8, 8, 3, 3000, &LIMITS);
    let center = mm(&g, 8, 8);
    ring_raise(&mut g, 8, 8, 3, 2, 3000, &LIMITS);
    assert_eq!(mm(&g, 8, 8), center, "the berm leaves the bowl alone");
    // The ring cell at d == 4 rises; the far field stays flat.
    assert!(mm(&g, 12, 8) > 0);
    assert_eq!(mm(&g, 0, 0), 0);
}

#[test]
fn height_edit_degenerate_inputs_edit_nothing() {
    let mut g = flat(8, 500);
    assert!(cone_dig(&mut g, 4, 4, 0, 1000, &LIMITS).is_empty());
    assert!(cone_dig(&mut g, 4, 4, 3, 0, &LIMITS).is_empty());
    assert!(ring_raise(&mut g, 4, 4, 0, 2, 1000, &LIMITS).is_empty());
    assert_eq!(all_mm(&g), all_mm(&flat(8, 500)));
    // An off-grid center never panics and edits nothing.
    let mut tiny = flat(2, 0);
    assert!(cone_dig(&mut tiny, 99, 99, 3, 1000, &LIMITS).is_empty());
    assert_eq!(all_mm(&tiny), all_mm(&flat(2, 0)));
}

#[test]
fn height_edit_repeated_strikes_clamp_instead_of_running_away() {
    let mut g = flat(5, 0);
    for _ in 0..50 {
        cone_dig(&mut g, 2, 2, 2, 900_000, &LIMITS);
    }
    assert!(all_mm(&g).iter().all(|&h| h >= LIMITS.min_mm));
    assert_eq!(mm(&g, 2, 2), LIMITS.min_mm);
}

#[test]
fn height_edit_huge_radius_and_depth_clamp_without_overflow() {
    // `depth * (r² - d²)` passes `i64::MAX` here (2^31 * 2^40); the drop is still exact.
    let mut g = flat(4, 0);
    let dirty = cone_dig(&mut g, 0, 0, 1 << 20, i32::MAX as u32, &LIMITS);
    assert_eq!(dirty.len(), 16);
    assert!(all_mm(&g).iter().all(|&h| h == LIMITS.min_mm));
    // A wide ring: `depth * (outer² - d²)` is about 2^32 * 2^60.
    let mut g = flat(4, 0);
    let raised = ring_raise(&mut g, 0, 0, 1, 1 << 30, u32::MAX, &LIMITS);
    assert!(raised.contains(&(3, 3)));
    assert_eq!(mm(&g, 3, 3), LIMITS.max_mm);
    assert_eq!(mm(&g, 0, 0), 0, "inside the crater radius");
}
