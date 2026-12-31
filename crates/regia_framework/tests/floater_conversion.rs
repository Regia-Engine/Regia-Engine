// SPDX-License-Identifier: MPL-2.0
//! Hull conversion on a level lake and its read-only trial (spec 87 § 5).
#![cfg(feature = "client")]

use regia_core::math::Vec3;
use regia_framework::buoyancy::{FloaterConversionError, HullSource};
use regia_physics::aero::fluid::BodyMassProps;
use regia_physics::aero::shell::AeroShell;
use regia_physics::aero::shell_body::{AeroShapes, ShellShape};
use regia_terrain::water_body::{ExactHullFloater, HullFloater, HullMesh};

const HALF: Vec3 = Vec3::new(0.75, 0.25, 1.0);

#[test]
fn converted_hull_settles_like_the_original() {
    let mut hull = ExactHullFloater::cuboid(HALF.to_array());
    hull.linear_drag = 12_000.0;
    hull.angular_drag = 3000.0;
    let old = HullFloater::new(vec![HullMesh::box_centered(HALF.to_array()).expect("box")]);
    let props = BodyMassProps::from_box(750.0, Vec3::ZERO, HALF);
    for source in [HullSource::Exact(&hull), HullSource::Multi(&old)] {
        let report = source.compare(props).expect("two independent trials");
        eprintln!("{report:?}");
        assert!(report.within_bounds);
        assert!(report.hull.waterline_m.abs() < 0.005 && report.shell.waterline_m.abs() < 0.005);
        assert!(report.hull.pitch_deg.abs() < 1.0 && report.shell.pitch_deg.abs() < 1.0);
        assert!(report.hull.settle_s.is_some() && report.shell.settle_s.is_some());
        assert_eq!(report, source.compare(props).expect("repeat trial"));
    }
}

#[test]
fn conversion_is_explicit_and_carries_the_hulls_water_density() {
    let mut hull = ExactHullFloater::cuboid(HALF.to_array());
    hull.fluid_density = 1028.0;
    let mut shapes = AeroShapes::default();
    let (shell, density) = HullSource::Exact(&hull)
        .convert("barge", &mut shapes)
        .expect("box");
    assert_eq!(shell.shape, ShellShape::Named("barge".into()));
    assert!(shapes.get("barge").is_some() && shell.enabled);
    assert_eq!(density.0, 1028.0);
    hull.vertices.clear();
    assert!(HullSource::Exact(&hull).convert("broken", &mut shapes).is_err());
    assert!(shapes.get("broken").is_none());
}

#[test]
fn conversion_keeps_both_pontoons_and_cannot_replace_an_existing_shape() {
    let part = HullMesh::box_centered(HALF.to_array()).expect("pontoon");
    let offset = |x| {
        let vertices: Vec<_> = part.vertices().iter().map(|&[a, b, c]| [a + x, b, c]).collect();
        HullMesh::from_triangles(&vertices, part.triangles().as_flattened()).expect("translated part")
    };
    let catamaran = HullFloater::new(vec![offset(-1.5), offset(1.5)]);
    let mut shapes = AeroShapes::default();
    HullSource::Multi(&catamaran)
        .convert("twin", &mut shapes)
        .expect("two parts");
    let single = ExactHullFloater::cuboid(HALF.to_array());
    assert!(matches!(
        HullSource::Exact(&single).convert("twin", &mut shapes),
        Err(FloaterConversionError::Name)
    ));
    let shell = AeroShell::scan(shapes.get("twin").expect("original shape")).expect("usable shell");
    assert!((shell.area() - 19.0).abs() < 1.0e-4);
    for sign in [-1.0, 1.0] {
        assert!(shell.patches().iter().any(|patch| patch.center.x * sign > 2.0));
    }
}

#[test]
fn invalid_mass_is_rejected_and_a_sinking_body_does_not_pass() {
    let hull = ExactHullFloater::cuboid(HALF.to_array());
    let source = HullSource::Exact(&hull);
    assert_eq!(
        source.compare(BodyMassProps::from_box(0.0, Vec3::ZERO, HALF)),
        Err(FloaterConversionError::Mass)
    );
    let report = source
        .compare(BodyMassProps::from_box(3000.0, Vec3::ZERO, HALF))
        .expect("twice the mass of the displaced water");
    assert!(report.hull.settle_s.is_none() && !report.within_bounds);
}
