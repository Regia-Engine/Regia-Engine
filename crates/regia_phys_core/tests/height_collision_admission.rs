// SPDX-License-Identifier: MPL-2.0
//! Height-field collision admission: which grids the triangle source represents, and how.
use regia_phys_core::geom::height::{
    CustomInterp, Diagonal, EdgeRule, EdgeRuleFn, GridFrame, HeightGrid, HeightInterp, HeightPatch, PatchRule,
};
use regia_phys_core::geom::tri_source::{HeightField, TriangleSource, height_triangle_under};
use regia_phys_core::linalg::{Aabb, Vec3};

const HEIGHTS: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

fn rising_grid() -> HeightGrid {
    HeightGrid::new(
        GridFrame::default(),
        HeightInterp::two_triangle(Diagonal::Rising),
        2,
        2,
        HEIGHTS.to_vec(),
    )
    .expect("valid test fixture")
}

/// Nonplanar interpolations collide against the rising-diagonal triangulation of the lattice
/// samples, so their collision surface equals the explicit two-triangle grid's.
#[test]
fn nonplanar_interpolation_collides_as_rising_diagonal() {
    let reference = rising_grid();
    let expected = HeightField::from_grid(reference.clone()).expect("valid test fixture");
    for interp in [
        HeightInterp::Bilinear,
        HeightInterp::BilinearDiff,
        HeightInterp::Custom(CustomInterp::named(
            "test.constant_seven",
            |_, _, _| 7.0,
            |_, _, _| [0.0, 0.0],
            false,
        )),
    ] {
        let grid = HeightGrid::new(GridFrame::default(), interp, 2, 2, HEIGHTS.to_vec())
            .expect("valid test fixture");
        let field =
            HeightField::with_materials(grid.clone(), vec![]).expect("interpolated grids are admitted");
        for id in 0..2 {
            assert_eq!(field.triangle_by_id(id), expected.triangle_by_id(id));
            assert_eq!(grid.triangle_by_id(id), reference.triangle_by_id(id));
        }
        for (x, z) in [(0.25, 0.75), (0.75, 0.25), (0.5, 0.5)] {
            assert_eq!(field.height_at(x, z), expected.height_at(x, z));
            assert_eq!(
                height_triangle_under(&grid, &[], x, z).map(|(_, h)| h),
                height_triangle_under(&reference, &[], x, z).map(|(_, h)| h)
            );
        }
    }
}

#[test]
fn wrapped_and_custom_boundaries_are_rejected() {
    for rule in [
        EdgeRule::Wrap,
        EdgeRule::Custom(EdgeRuleFn::named("test.none_edge", |_, _| None)),
    ] {
        let grid = rising_grid().with_edge_rule(rule);
        assert!(HeightField::with_materials(grid.clone(), vec![]).is_none());
        assert!(HeightField::from_grid(grid.clone()).is_none());
        assert!(height_triangle_under(&grid, &[], 0.5, 0.5).is_none());
        assert!(grid.triangle_by_id(0).is_none());
        let mut ids = Vec::new();
        grid.visit_overlaps(
            Aabb {
                lower: Vec3::new(-10.0, -10.0, -10.0),
                upper: Vec3::new(10.0, 10.0, 10.0),
            },
            &mut |t| {
                ids.push(t.id);
                true
            },
        );
        assert!(ids.is_empty());
    }
}

/// Patches do not block admission; collision samples the patched heights at lattice vertices.
#[test]
fn attached_patches_do_not_block_admission() {
    let patch = HeightPatch::new([0.0, 0.0], 1.0, 2, 2, vec![3.0; 4], false);
    let patched = rising_grid().with_patches(vec![patch], PatchRule::Replace);
    let field = HeightField::with_materials(patched, vec![]).expect("patched grids are admitted");
    assert!(field.height_at(0.5, 0.5).is_some_and(f32::is_finite));
}
