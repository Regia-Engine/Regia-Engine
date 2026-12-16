// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 4: volume validation and the field's error answers. A volume's `below` is solid rock and its `above`
//! is air, and `VoxelField::new` refuses any other pair. It also refuses a spec that breaks a § 4 bound, volumes that
//! touch, ids that are not ascending and unique, and more than `MAX_VOLUMES` volumes. A read names an unknown volume
//! or a point outside it; `write_brick` refuses a voxel that breaks § 3 rule 7.

mod common;

use common::{COARSE, FINE};
use regia_voxel_core::{
    BRICK_VOXELS, BrickCoord, BrickView, DIST_CLAMP, FieldError, MAX_BRICKS_PER_AXIS, MAX_VOLUME_ID,
    MAX_VOLUMES, MIN_RIM, Material, VolumeId, VolumeSpec, Voxel, VoxelCoord, VoxelField,
};

/// The error of a refused answer, with its agent code checked.
fn refusal(result: Result<VoxelField, FieldError>, code: &'static str) -> FieldError {
    let err = result.expect_err("a refused input");
    assert_eq!(err.code(), code, "{err:?}");
    err
}

#[test]
fn volume_below_is_solid_and_above_is_air() {
    // The fixture volumes follow the rule, so the fields every other test builds still validate.
    for spec in [FINE, COARSE] {
        let field = VoxelField::new(&[spec], Material(1));
        assert!(field.is_ok(), "{spec:?}: {field:?}");
    }

    let refused = |spec: VolumeSpec, rule: &str| {
        let err = VoxelField::new(&[spec], Material(1)).expect_err("the pair breaks spec 122 § 4");
        assert_eq!(err.code(), "voxel_bad_volume", "{spec:?}");
        assert!(
            matches!(err, FieldError::BadVolume { id, reason } if id == spec.id.0 && reason.contains(rule)),
            "{spec:?}: {err:?}"
        );
    };
    refused(
        VolumeSpec {
            below: Material::AIR,
            ..FINE
        },
        "below",
    );
    // Both wrong: the first check names its rule.
    refused(
        VolumeSpec {
            below: Material::AIR,
            above: Material(1),
            ..FINE
        },
        "below",
    );
    refused(
        VolumeSpec {
            above: Material(1),
            ..FINE
        },
        "above",
    );
    refused(
        VolumeSpec {
            below: Material(255),
            above: Material(255),
            ..FINE
        },
        "above",
    );

    // Every solid material is accepted under the box; only air is accepted over it.
    for below in [Material(1), Material(127), Material(255)] {
        let spec = VolumeSpec {
            below,
            above: Material::AIR,
            ..FINE
        };
        assert!(VoxelField::new(&[spec], Material(1)).is_ok(), "below {below:?}");
    }

    // The refusal names the volume that breaks the rule.
    refused(
        VolumeSpec {
            above: Material(2),
            ..COARSE
        },
        "above",
    );
}

#[test]
fn volume_rules_are_refused() {
    // (what breaks spec 122 § 4, the spec with that break)
    let rows = [
        (
            "id at MAX_VOLUME_ID",
            VolumeSpec {
                id: VolumeId(MAX_VOLUME_ID),
                ..FINE
            },
        ),
        ("voxel edge 0", VolumeSpec { voxel_mm: 0, ..FINE }),
        (
            "voxel edge 375",
            VolumeSpec {
                voxel_mm: 375,
                ..FINE
            },
        ),
        (
            "origin off the lattice",
            VolumeSpec {
                origin_mm: [1, 0, 0],
                ..FINE
            },
        ),
        (
            "no bricks on x",
            VolumeSpec {
                bricks: [0, 3, 4],
                ..FINE
            },
        ),
        (
            "no bricks on y",
            VolumeSpec {
                bricks: [4, 0, 4],
                ..FINE
            },
        ),
        (
            "no bricks on z",
            VolumeSpec {
                bricks: [4, 3, 0],
                ..FINE
            },
        ),
        (
            "too many bricks on x",
            VolumeSpec {
                bricks: [MAX_BRICKS_PER_AXIS + 1, 3, 4],
                ..FINE
            },
        ),
        (
            "too many bricks on z",
            VolumeSpec {
                bricks: [4, 3, MAX_BRICKS_PER_AXIS + 1],
                ..FINE
            },
        ),
        (
            "rim below MIN_RIM",
            VolumeSpec {
                rim: MIN_RIM - 1,
                ..FINE
            },
        ),
        (
            "rim half of an axis",
            VolumeSpec {
                bricks: [1, 1, 1],
                rim: MIN_RIM,
                ..FINE
            },
        ),
        (
            "rim past half of the y axis",
            VolumeSpec {
                bricks: [4, 1, 4],
                rim: MIN_RIM + 1,
                ..FINE
            },
        ),
    ];
    for (what, spec) in rows {
        let err = refusal(VoxelField::new(&[spec], Material(1)), "voxel_bad_volume");
        assert!(
            matches!(err, FieldError::BadVolume { id, .. } if id == spec.id.0),
            "{what}: {err:?}"
        );
    }

    // Each bound is inclusive where § 4 says so.
    for spec in [
        VolumeSpec {
            id: VolumeId(MAX_VOLUME_ID - 1),
            ..FINE
        },
        VolumeSpec {
            voxel_mm: 1000,
            ..FINE
        },
        VolumeSpec {
            origin_mm: [-250, 0, 0],
            ..FINE
        },
        VolumeSpec {
            bricks: [MAX_BRICKS_PER_AXIS, 3, 4],
            ..FINE
        },
        // 16 lattice points on y: twice MIN_RIM is below half of the axis.
        VolumeSpec {
            bricks: [4, 2, 4],
            rim: MIN_RIM,
            ..FINE
        },
    ] {
        let field = VoxelField::new(&[spec], Material(1));
        assert!(field.is_ok(), "{spec:?}: {field:?}");
    }
}

#[test]
fn volume_ids_are_ascending_and_unique() {
    let beside = VolumeSpec {
        id: VolumeId(2),
        origin_mm: [8_000, 0, 0],
        ..FINE
    };
    let far = VolumeSpec {
        id: VolumeId(3),
        origin_mm: [16_000, 0, 0],
        ..FINE
    };
    for (what, volumes, id) in [
        ("the same id twice", [FINE, FINE], 1),
        ("descending", [far, beside], 2),
    ] {
        let err = refusal(VoxelField::new(&volumes, Material(1)), "voxel_bad_volume");
        assert!(
            matches!(err, FieldError::BadVolume { id: at, reason } if at == id && reason.contains("ascending")),
            "{what}: {err:?}"
        );
    }
    // A gap between ids is allowed.
    assert!(VoxelField::new(&[FINE, far], Material(1)).is_ok());
}

#[test]
fn volumes_that_touch_are_refused() {
    // FINE's box runs from (0, 0, 0) to (7750, 5750, 7750) mm. Each row is where a second fine volume starts.
    let next = |origin_mm: [i32; 3]| VolumeSpec {
        id: VolumeId(2),
        origin_mm,
        ..FINE
    };
    for (what, origin_mm) in [
        ("overlap", [4_000, 0, 0]),
        ("a shared face", [7_750, 0, 0]),
        ("a shared face on the low side", [-7_750, 0, 0]),
        ("a shared edge", [7_750, 5_750, 0]),
        ("a shared corner", [7_750, 5_750, 7_750]),
    ] {
        assert_eq!(
            VoxelField::new(&[FINE, next(origin_mm)], Material(1)).err(),
            Some(FieldError::VolumesTouch { a: 1, b: 2 }),
            "{what}"
        );
    }
    assert!(
        VoxelField::new(&[FINE, next([8_000, 0, 0])], Material(1)).is_ok(),
        "one lattice step of air between the boxes is not touching"
    );
    assert_eq!(
        FieldError::VolumesTouch { a: 1, b: 2 }.code(),
        "voxel_volumes_touch"
    );
}

#[test]
fn too_many_volumes_are_refused() {
    // One row of fine volumes along x with a lattice step of air between neighbors.
    let row = |count: usize| {
        (1..=count)
            .map(|i| {
                let i = i32::try_from(i).expect("fits");
                VolumeSpec {
                    id: VolumeId(u16::try_from(i).expect("fits")),
                    origin_mm: [8_000 * i, 0, 0],
                    ..FINE
                }
            })
            .collect::<Vec<_>>()
    };
    assert!(
        VoxelField::new(&row(MAX_VOLUMES), Material(1)).is_ok(),
        "the limit itself is accepted"
    );
    assert_eq!(
        refusal(
            VoxelField::new(&row(MAX_VOLUMES + 1), Material(1)),
            "voxel_too_many_volumes"
        ),
        FieldError::TooManyVolumes
    );
}

#[test]
fn unknown_volume_and_out_of_volume_are_refused() {
    let field = VoxelField::new(&[FINE], Material(1)).expect("valid");
    // FINE has 32 x 24 x 32 lattice points and 4 x 3 x 4 bricks.
    let voxel = |volume: u16, p: [u16; 3]| VoxelCoord {
        volume: VolumeId(volume),
        x: p[0],
        y: p[1],
        z: p[2],
    };
    let brick = |volume: u16, p: [u8; 3]| BrickCoord {
        volume: VolumeId(volume),
        x: p[0],
        y: p[1],
        z: p[2],
    };
    assert_eq!(
        field.voxel(voxel(2, [0, 0, 0])),
        Err(FieldError::UnknownVolume(VolumeId(2)))
    );
    assert_eq!(
        field.brick(brick(2, [0, 0, 0])).err(),
        Some(FieldError::UnknownVolume(VolumeId(2)))
    );
    assert_eq!(
        FieldError::UnknownVolume(VolumeId(2)).code(),
        "voxel_unknown_volume"
    );

    for p in [[32, 0, 0], [0, 24, 0], [0, 0, 32]] {
        assert_eq!(field.voxel(voxel(1, p)), Err(FieldError::OutOfVolume), "{p:?}");
    }
    for p in [[4, 0, 0], [0, 3, 0], [0, 0, 4]] {
        assert_eq!(
            field.brick(brick(1, p)).err(),
            Some(FieldError::OutOfVolume),
            "{p:?}"
        );
    }
    assert_eq!(FieldError::OutOfVolume.code(), "voxel_out_of_volume");
    // The last point and the last brick of each axis are inside.
    assert_eq!(field.voxel(voxel(1, [31, 23, 31])), Ok(Voxel::solid(Material(1))));
    assert!(matches!(
        field.brick(brick(1, [3, 2, 3])),
        Ok(BrickView::Solid(Material(1)))
    ));
}

#[test]
fn write_brick_refuses_a_value_that_breaks_rule_7() {
    let mut field = VoxelField::new(&[FINE], Material(1)).expect("valid");
    let at = BrickCoord {
        volume: FINE.id,
        x: 0,
        y: 0,
        z: 0,
    };
    let (hash, term) = (field.field_hash(), field.state_term());
    let mut voxels = [Voxel::solid(Material(1)); BRICK_VOXELS];
    // (what breaks spec 122 § 3 rule 7, the voxel that breaks it)
    for (what, bad) in [
        (
            "air at a negative distance",
            Voxel {
                dist: -1,
                material: Material::AIR,
            },
        ),
        (
            "a material at distance 0",
            Voxel {
                dist: 0,
                material: Material(1),
            },
        ),
        (
            "a distance past the clamp",
            Voxel {
                dist: DIST_CLAMP + 1,
                material: Material::AIR,
            },
        ),
        (
            "a distance past the negative clamp",
            Voxel {
                dist: -DIST_CLAMP - 1,
                material: Material(1),
            },
        ),
    ] {
        voxels[7] = bad;
        assert_eq!(
            field.write_brick(at, &voxels),
            Err(FieldError::BadValue),
            "{what}"
        );
        assert_eq!(
            (field.field_hash(), field.state_term()),
            (hash, term),
            "{what}: a refused write changes nothing"
        );
    }
    assert_eq!(FieldError::BadValue.code(), "voxel_bad_value");

    // Both faces of the rule at their edge, and the write takes effect.
    voxels[7] = Voxel {
        dist: 0,
        material: Material::AIR,
    };
    voxels[8] = Voxel {
        dist: -1,
        material: Material(2),
    };
    assert_eq!(field.write_brick(at, &voxels), Ok(()));
    assert_ne!(field.field_hash(), hash);
}
