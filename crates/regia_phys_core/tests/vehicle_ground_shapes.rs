// SPDX-License-Identifier: MPL-2.0
//! Wheel collision testers over triangle and compound ground.
//!
//! The ray, sphere and cylinder testers route mesh, height-field and compound ground through the
//! triangle-source and compound-child casts. Each case here compares those hits against the same
//! flat ground built as one convex hull, so a wrong transform or a culled triangle shows up as a
//! different suspension length, normal or a missed hit.

use regia_phys_core::constants::PI;
use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::vehicle::{VehicleCollisionTester, WheelCastHit, WheelCastSpec, WorldWheelQuery};
use regia_phys_core::{
    BodyDef, BodyId, BodyType, Filter, Mode, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef,
};
use std::sync::Arc;

/// Height of every ground's top face. Non-zero so the body transform takes part in each cast.
const GROUND_Y: f32 = 0.05;

fn hull_ground() -> Shape {
    Shape::Hull(Hull::make_transformed_box(
        20.0,
        1.0,
        20.0,
        Transform::new(Vec3::new(0.0, -1.0, 0.0), Quaternion::IDENTITY),
    ))
}

/// 8 x 8 one-metre grid in the XZ plane, spanning `[-4, 4]` on both axes.
fn mesh_ground() -> Shape {
    Shape::mesh(Mesh::from_data(Arc::new(
        MeshData::create_grid(8, 8, 1.0, 1, true).expect("grid mesh"),
    )))
}

/// Flat 9 x 9 height field with one-metre spacing, spanning `[-4, 4]` on both axes.
fn height_ground() -> Shape {
    Shape::height_field(
        HeightField::from_grid(
            HeightGrid::new(
                GridFrame {
                    origin: [-4.0, -4.0],
                    ..GridFrame::default()
                },
                HeightInterp::two_triangle(Diagonal::Rising),
                9,
                9,
                vec![0.0; 81],
            )
            .expect("height grid"),
        )
        .expect("triangle grid"),
    )
}

/// Two boxes side by side whose shared top face sits at the body origin. The children are offset
/// from the body origin, so a hit on them goes through the composed body * child transform.
fn compound_ground() -> Shape {
    let child = |x: f32| {
        CompoundChild::new(
            Shape::cuboid(2.0, 0.5, 4.0),
            Transform::new(Vec3::new(x, -0.5, 0.0), Quaternion::IDENTITY),
        )
    };
    Shape::compound(Compound::new(vec![child(-2.0), child(2.0)]).expect("compound ground"))
}

/// Compound whose child is a triangle mesh, so the compound recursion reaches the triangle cast.
fn compound_mesh_ground() -> Shape {
    Shape::compound(
        Compound::new(vec![CompoundChild::new(
            mesh_ground(),
            Transform::new(Vec3::new(0.0, 0.0, 0.0), Quaternion::IDENTITY),
        )])
        .expect("compound mesh ground"),
    )
}

struct Scene {
    world: World,
    ground: BodyId,
    chassis: BodyId,
}

fn scene(ground: Shape) -> Scene {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        ..WorldDef::default()
    });
    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, GROUND_Y, 0.0),
            ShapeDef::new(ground),
        ))
        .expect("ground body");
    let chassis = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 5.0, 0.0),
            ShapeDef::new(Shape::cuboid(1.0, 0.3, 0.8)),
        ))
        .expect("chassis body");
    Scene {
        world,
        ground,
        chassis,
    }
}

fn spec(origin: Vec3, chassis: BodyId) -> WheelCastSpec {
    WheelCastSpec {
        origin,
        direction: -Vec3::Y,
        forward: Vec3::X,
        axle: Vec3::Z,
        radius: 0.35,
        half_width: 0.1,
        max_suspension_length: 0.3,
        filter: Filter::DEFAULT,
        ignore_body: chassis,
    }
}

fn testers(math: &PinnedLibm) -> [(&'static str, VehicleCollisionTester); 3] {
    let max_slope = 80.0 * PI / 180.0;
    [
        ("ray", VehicleCollisionTester::ray(Vec3::Y, max_slope, math)),
        (
            "sphere",
            VehicleCollisionTester::sphere(0.15, Vec3::Y, max_slope, math),
        ),
        (
            "cylinder",
            VehicleCollisionTester::cylinder(1.0, Vec3::Y, max_slope, math),
        ),
    ]
}

fn cast(
    scene: &Scene,
    tester: VehicleCollisionTester,
    origin: Vec3,
    math: &PinnedLibm,
) -> Option<WheelCastHit> {
    let query = WorldWheelQuery::new(&scene.world);
    tester.collide(&query, &spec(origin, scene.chassis), math)
}

/// Wheel origins away from grid vertices, on a cell diagonal, and across the compound seam.
const ORIGINS: [Vec3; 3] = [
    Vec3::new(0.3, 0.55, 0.2),
    Vec3::new(1.5, 0.55, -1.5),
    Vec3::new(0.0, 0.55, 2.7),
];

fn assert_matches_hull(name: &str, ground: Shape) {
    let math = PinnedLibm;
    let reference = scene(hull_ground());
    let subject = scene(ground);
    for (tester_name, tester) in testers(&math) {
        for origin in ORIGINS {
            let want = cast(&reference, tester, origin, &math).expect("hull ground hit");
            let got = cast(&subject, tester, origin, &math)
                .unwrap_or_else(|| panic!("{name}/{tester_name} at {origin:?}: no hit, hull hit {want:?}"));
            assert_eq!(got.body_id, subject.ground, "{name}/{tester_name}: hit body");
            assert!(
                !got.overlapped,
                "{name}/{tester_name} at {origin:?}: started overlapped"
            );
            assert!(
                (got.normal - Vec3::Y).length() < 1.0e-3,
                "{name}/{tester_name} at {origin:?}: normal {:?}",
                got.normal
            );
            assert!(
                (got.point.y - GROUND_Y).abs() < 0.01,
                "{name}/{tester_name} at {origin:?}: hit y {} (ground {GROUND_Y})",
                got.point.y
            );
            assert!(
                (got.suspension_length - want.suspension_length).abs() < 5.0e-3,
                "{name}/{tester_name} at {origin:?}: suspension {} vs hull {}",
                got.suspension_length,
                want.suspension_length
            );
            // The same query twice gives the same bits.
            assert_eq!(
                cast(&subject, tester, origin, &math),
                Some(got),
                "{name}/{tester_name}: repeat"
            );
        }
    }
}

#[test]
fn wheel_testers_on_mesh_ground_match_hull_ground() {
    assert_matches_hull("mesh", mesh_ground());
}

#[test]
fn wheel_testers_on_height_field_ground_match_hull_ground() {
    assert_matches_hull("height_field", height_ground());
}

#[test]
fn wheel_testers_on_compound_ground_match_hull_ground() {
    assert_matches_hull("compound", compound_ground());
}

#[test]
fn wheel_testers_on_compound_mesh_child_match_hull_ground() {
    assert_matches_hull("compound_mesh", compound_mesh_ground());
}

#[test]
fn wheel_testers_miss_past_triangle_and_compound_ground_edges() {
    let math = PinnedLibm;
    // Every ground above spans [-4, 4] on x and z; this wheel sits well outside it.
    let outside = Vec3::new(6.0, 0.55, 0.0);
    for (name, ground) in [
        ("mesh", mesh_ground()),
        ("height_field", height_ground()),
        ("compound", compound_ground()),
        ("compound_mesh", compound_mesh_ground()),
    ] {
        let subject = scene(ground);
        for (tester_name, tester) in testers(&math) {
            assert_eq!(
                cast(&subject, tester, outside, &math),
                None,
                "{name}/{tester_name}: hit outside the ground"
            );
        }
    }
}

#[test]
fn wheel_testers_on_raised_height_field_hit_the_raised_height() {
    // A height field with one raised plateau: the wheel over it must report the plateau height,
    // not the flat height the neighbouring triangles have.
    let mut heights = vec![0.0f32; 81];
    for z in 3..=6 {
        for x in 3..=6 {
            heights[z * 9 + x] = 0.1;
        }
    }
    let ground = Shape::height_field(
        HeightField::from_grid(
            HeightGrid::new(
                GridFrame {
                    origin: [-4.0, -4.0],
                    ..GridFrame::default()
                },
                HeightInterp::two_triangle(Diagonal::Rising),
                9,
                9,
                heights,
            )
            .expect("height grid"),
        )
        .expect("triangle grid"),
    );
    let math = PinnedLibm;
    let subject = scene(ground);
    // Sample (x, z) = (4, 4) is the world point (0, 0); the plateau covers world x, z in [-1, 2].
    for (tester_name, tester) in testers(&math) {
        let hit = cast(&subject, tester, Vec3::new(0.3, 0.55, 0.2), &math)
            .unwrap_or_else(|| panic!("{tester_name}: no hit on the plateau"));
        assert!(
            (hit.point.y - (GROUND_Y + 0.1)).abs() < 0.01,
            "{tester_name}: hit y {} (plateau {})",
            hit.point.y,
            GROUND_Y + 0.1
        );
        assert!(
            (hit.normal - Vec3::Y).length() < 1.0e-3,
            "{tester_name}: normal {:?}",
            hit.normal
        );
    }
}
