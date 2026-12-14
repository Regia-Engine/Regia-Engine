// SPDX-License-Identifier: MPL-2.0
//! Regression checks from the foliage weather review; no implementation fixes.

use regia_scene::wind_field::{HeightGrid, ShelterInputs, WindField};

/// Spec 141 § 5.3: a flat terrain's elevation must survive conversion to the coarse
/// shelter grid, including a partial cell whose nominal center is outside the input.
#[test]
fn review_partial_shelter_cells_preserve_flat_ground() {
    for width in [2, 5] {
        let inputs = ShelterInputs {
            terrain: HeightGrid::filled([0.0, 0.0], 4.0, width, width, 40.0),
            ..ShelterInputs::default()
        };
        let mut field = WindField::with_mean([10.0, 0.0]);
        field.set_shelter(inputs.build());
        let far = width as f32 * 4.0 - 1.0;
        for [x, z] in [[1.0, 1.0], [far, far]] {
            let ground = field.ground_at(x, z);
            assert!(
                (ground - 40.0).abs() < 1e-5,
                "{width}x{width} terrain at ({x}, {z}): flat ground is {ground}, expected 40 m"
            );
            assert_eq!(
                field.sample([x, 39.0, z], 1).velocity,
                [0.0; 3],
                "wind below the terrain must be zero"
            );
        }
    }
}
