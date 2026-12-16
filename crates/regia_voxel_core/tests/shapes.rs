// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 6.2 and § 6.4: the integer shape distances, pinned per point, and their bounds.
//!
//! The table's values come from a separate exact-integer evaluation of the § 6.2 formulas (arbitrary-precision
//! integers, floor division, exact integer square root). Rows marked `true` were also worked by hand: the comment
//! above the table gives each one's arithmetic.

use regia_voxel_core::{
    DIST_CLAMP, MAX_COORD_MM, MAX_EXTENT_MM, MAX_RADIUS_MM, OpError, Shape, VOXEL_MM_ALLOWED,
};

const S1: Shape = Shape::Sphere {
    center_mm: [0, 0, 0],
    radius_mm: 1_000,
};
const S2: Shape = Shape::Sphere {
    center_mm: [1_234, -567, 89],
    radius_mm: 16_000,
};
const C1: Shape = Shape::Capsule {
    a_mm: [0, 0, 0],
    b_mm: [4_000, 0, 0],
    radius_mm: 500,
};
const C2: Shape = Shape::Capsule {
    a_mm: [-1_000, 2_000, 300],
    b_mm: [1_000, -2_000, -300],
    radius_mm: 1_200,
};
/// A capsule whose ends coincide: a ball.
const C3: Shape = Shape::Capsule {
    a_mm: [100, 100, 100],
    b_mm: [100, 100, 100],
    radius_mm: 800,
};
const B1: Shape = Shape::Box {
    min_mm: [-1_000, -500, -250],
    max_mm: [1_000, 500, 250],
};
const B2: Shape = Shape::Box {
    min_mm: [-16_000, -3, -7_000],
    max_mm: [16_000, 4, 25_000],
};

/// (shape, point mm, voxel mm, d, worked by hand). The hand rows, in order:
/// 1. centre of a 1 m ball, 250 mm voxels: -1000 mm is -4 voxels, the clamp.
/// 2. on the surface: 0.
/// 3. 250 mm outside at 250 mm voxels: one voxel, 4096.
/// 4. (600, 800, 0) is 1000 mm from the centre: 0.
/// 5. 700 mm from the capsule axis, radius 500: 200 mm / 250 mm * 4096 = 3276.8, floored to 3276.
/// 6. behind end a, 500 mm from it: on the surface, 0.
/// 7. past end b, 1000 mm from it: 500 mm at 125 mm voxels is 4 voxels, the clamp.
/// 8. the box centre: the nearest face is 250 mm away, -1 voxel at 250 mm, -4096.
/// 9. 300 mm past x and 400 mm past y: 500 mm outside the box, 2 voxels, 8192.
/// 10. on the +x face: 0.
/// 11. 1 mm inside the ball at 1000 mm voxels: -4096 / 1000 = -4.096, floored to -5.
const TABLE: [(Shape, [i32; 3], u32, i16, bool); 64] = [
    (S1, [0, 0, 0], 250, -16384, true),
    (S1, [1000, 0, 0], 250, 0, true),
    (S1, [1250, 0, 0], 250, 4096, true),
    (S1, [600, 800, 0], 500, 0, true),
    (C1, [2000, 700, 0], 250, 3276, true),
    (C1, [-300, 400, 0], 125, 0, true),
    (C1, [4600, 0, 800], 125, 16384, true),
    (B1, [0, 0, 0], 250, -4096, true),
    (B1, [1300, 900, 0], 250, 8192, true),
    (B1, [1000, 0, 0], 1000, 0, true),
    (S1, [999, 0, 0], 1000, -5, true),
    (S1, [0, 0, 0], 125, -16384, false),
    (S2, [1000, 2500, 301], 1000, -16384, false),
    (C1, [0, 5, 0], 500, -4056, false),
    (C2, [4000, 0, 0], 250, 16384, false),
    (C3, [100, 900, 100], 125, 0, false),
    (B1, [3000, -2, -6000], 1000, 16384, false),
    (B2, [16000, 0, 0], 500, 0, false),
    (S1, [1001, 501, 251], 250, 2411, false),
    (S2, [2147483647, 2147483647, 2147483647], 125, 16384, false),
    (C1, [-14766, -567, 89], 1000, 16384, false),
    (C2, [16001, 0, 0], 500, 16384, false),
    (C3, [1, -1, 1], 250, -10279, false),
    (B1, [-900, -1900, -250], 125, 16384, false),
    (B2, [0, -3, 9000], 1000, 0, false),
    (S1, [4001, 0, 0], 500, 16384, false),
    (S2, [100, 100, 901], 250, -16384, false),
    (C1, [16777216, 0, 0], 125, 16384, false),
    (C2, [17233, -567, 89], 1000, 16384, false),
    (C3, [-1000, -500, -250], 500, 4103, false),
    (B1, [-2147483648, 0, 2147483647], 250, 16384, false),
    (B2, [1234, -567, 16089], 125, 16384, false),
    (S1, [0, 4, 0], 1000, -4080, false),
    (S2, [-2500, 300, 40], 500, -16384, false),
    (C1, [0, 0, 0], 250, -8192, false),
    (C2, [-16000, 0, -7000], 125, 16384, false),
    (C3, [2000, -1, 1], 1000, 4527, false),
    (B1, [950, 480, -240], 500, -82, false),
    (B2, [-16777216, -16777216, -16777216], 250, 16384, false),
    (S1, [1234, 15433, 89], 125, 16384, false),
    (S2, [16000, 4, 25000], 1000, 16384, false),
    (C1, [0, 0, 0], 500, -4096, false),
    (C2, [1000, 2500, 301], 250, 13326, false),
    (C3, [0, 5, 0], 125, -16384, false),
    (B1, [4000, 0, 0], 1000, 12288, false),
    (B2, [100, 900, 100], 500, 7340, false),
    (S1, [3000, -2, -6000], 250, 16384, false),
    (S2, [16000, 0, 0], 125, -16384, false),
    (C1, [1001, 501, 251], 1000, 247, false),
    (C2, [2147483647, 2147483647, 2147483647], 500, 16384, false),
    (C3, [-14766, -567, 89], 250, 16384, false),
    (B1, [16001, 0, 0], 125, 16384, false),
    (B2, [1, -1, 1], 1000, -9, false),
    (S1, [-900, -1900, -250], 500, 9152, false),
    (S2, [0, -3, 9000], 250, -16384, false),
    (C1, [4001, 0, 0], 125, -16352, false),
    (C2, [100, 100, 901], 1000, -1241, false),
    (C3, [16777216, 0, 0], 500, 16384, false),
    (B1, [17233, -567, 89], 250, 16384, false),
    (B2, [-1000, -500, -250], 125, 16285, false),
    (S1, [-2147483648, 0, 2147483647], 1000, 16384, false),
    (S2, [1234, -567, 16089], 500, 0, false),
    (C1, [0, 4, 0], 250, -8127, false),
    (C2, [-2500, 300, 40], 125, 16384, false),
];

#[test]
fn shape_distances_match_the_integer_table() {
    assert_eq!(TABLE.iter().filter(|r| r.4).count(), 11, "the hand-worked rows");
    for (i, &(shape, p, v, d, _)) in TABLE.iter().enumerate() {
        assert_eq!(
            shape.distance(p, v),
            Ok(d),
            "row {i}: {shape:?} at {p:?}, {v} mm voxels"
        );
    }
}

/// The extreme shapes of spec 122 § 6.4, each at the extreme points: a debug build panics on any overflow, so a pass
/// shows no intermediate overflows.
#[test]
fn formulas_do_not_overflow_at_their_bounds() {
    let m = MAX_COORD_MM;
    let r = MAX_RADIUS_MM;
    let e = MAX_EXTENT_MM;
    let mut shapes = Vec::new();
    for c in [[m, m, m], [-m, -m, -m], [m, -m, 0], [0, 0, 0]] {
        shapes.push(Shape::Sphere {
            center_mm: c,
            radius_mm: r,
        });
        shapes.push(Shape::Sphere {
            center_mm: c,
            radius_mm: 1,
        });
        // The longest capsule: 32 m along one axis, then along a diagonal just inside the bound.
        let along = [if c[0] > 0 { c[0] - e } else { c[0] + e }, c[1], c[2]];
        shapes.push(Shape::Capsule {
            a_mm: c,
            b_mm: along,
            radius_mm: r,
        });
        let d = 18_475; // 3 * 18475^2 <= 32000^2.
        let diag = c.map(|x| if x > 0 { x - d } else { x + d });
        shapes.push(Shape::Capsule {
            a_mm: c,
            b_mm: diag,
            radius_mm: r,
        });
        let lo = c.map(|x| if x > 0 { x - e } else { x });
        let hi = c.map(|x| if x > 0 { x } else { x + e });
        shapes.push(Shape::Box {
            min_mm: lo,
            max_mm: hi,
        });
        shapes.push(Shape::Box {
            min_mm: c.map(|x| if x > 0 { x - 1 } else { x }),
            max_mm: c.map(|x| if x > 0 { x } else { x + 1 }),
        });
    }
    let extremes = [i32::MIN, -m, -1, 0, 1, m, i32::MAX];
    let mut points = Vec::new();
    for &x in &extremes {
        for &y in &extremes {
            for &z in &extremes {
                points.push([x, y, z]);
            }
        }
    }
    for shape in &shapes {
        assert_eq!(shape.validate(), Ok(()), "{shape:?} is inside the bounds");
        // The shape's own corners and centre, as a volume corner would see them.
        let (lo, hi) = shape.bounds_mm();
        let own = [lo, hi].map(|c| {
            c.map(|x| i32::try_from(x.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).expect("clamped"))
        });
        for p in points.iter().chain(own.iter()) {
            for v in VOXEL_MM_ALLOWED {
                let d = shape.distance(*p, v).expect("a valid shape and voxel edge");
                assert!((-DIST_CLAMP..=DIST_CLAMP).contains(&d), "{shape:?} at {p:?}: {d}");
            }
        }
    }
    // Just past each bound is refused, never evaluated.
    for bad in [
        Shape::Sphere {
            center_mm: [m + 1, 0, 0],
            radius_mm: 1,
        },
        Shape::Sphere {
            center_mm: [0, 0, 0],
            radius_mm: r + 1,
        },
        Shape::Sphere {
            center_mm: [0, 0, 0],
            radius_mm: 0,
        },
        Shape::Capsule {
            a_mm: [0, 0, 0],
            b_mm: [e + 1, 0, 0],
            radius_mm: 1,
        },
        Shape::Capsule {
            a_mm: [0, 0, 0],
            b_mm: [18_476, 18_476, 18_476],
            radius_mm: 1,
        },
        // Ends at the i32 limits on every axis: their difference is 2^32 - 1 and its square does not fit i64.
        Shape::Capsule {
            a_mm: [i32::MIN; 3],
            b_mm: [i32::MAX; 3],
            radius_mm: 1,
        },
        Shape::Box {
            min_mm: [0, 0, 0],
            max_mm: [e + 1, 1, 1],
        },
        Shape::Box {
            min_mm: [0, 0, 0],
            max_mm: [1, 0, 1],
        },
        Shape::Box {
            min_mm: [-m - 1, 0, 0],
            max_mm: [-m, 1, 1],
        },
    ] {
        assert_eq!(bad.distance([0, 0, 0], 250), Err(OpError::BadShape), "{bad:?}");
    }
    assert_eq!(
        S1.distance([0, 0, 0], 300),
        Err(OpError::BadShape),
        "a voxel edge outside the allowed list"
    );
}
