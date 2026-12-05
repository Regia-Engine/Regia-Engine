// SPDX-License-Identifier: MPL-2.0
//! KI-GP-026: a `.soft.ron` plasticity field survives a read and a write.
//! The v0.7.0 source struct has no field, so the round trip drops it.

use regia_core::math::{Affine3A, Vec3};
use regia_physics::cloth::ClothError;
use regia_physics::cloth::asset::{SimMeshInput, SoftAsset, SoftSource};

const WITH_PLASTICITY: &str = r#"
(
    format_version: 1,
    name: "ball",
    model: ShapeMatch(stiffness: 1.0, beta: 0.0),
    surface: (source: "ball.glb", node: "Ball"),
    plasticity: Some((yield_threshold: 0.2, creep: 0.4, max: 1.0)),
)
"#;

#[test]
fn a_soft_source_round_trips_its_plasticity_field() {
    let source = match SoftSource::from_ron_str(WITH_PLASTICITY) {
        Ok(source) => source,
        Err(err) => panic!("v1 text with plasticity parses: {err}"),
    };
    let text = match ron::to_string(&source) {
        Ok(text) => text,
        Err(err) => panic!("serialize: {err}"),
    };
    assert!(
        text.contains("plasticity") && text.contains("yield_threshold"),
        "plasticity was dropped on the round trip: {text}"
    );
}

fn octahedron() -> SimMeshInput {
    SimMeshInput {
        positions: vec![Vec3::X, Vec3::NEG_X, Vec3::Y, Vec3::NEG_Y, Vec3::Z, Vec3::NEG_Z],
        triangles: vec![
            [0, 2, 4],
            [2, 1, 4],
            [1, 3, 4],
            [3, 0, 4],
            [2, 0, 5],
            [1, 2, 5],
            [3, 1, 5],
            [0, 3, 5],
        ],
        ..SimMeshInput::default()
    }
}

/// KI-GP-026: a shape-matching cook reads the plasticity field. A pressure model that names it is refused.
#[test]
fn a_shape_match_cook_reads_plasticity_and_pressure_refuses_it() {
    let source = SoftSource::from_ron_str(WITH_PLASTICITY).expect("parses");
    let asset = SoftAsset::cook(&source, &octahedron(), None).expect("cooks");
    let solver = asset
        .build_solver(1.0 / 60.0, Affine3A::IDENTITY)
        .expect("solver");
    let plasticity = solver.plasticity().expect("plasticity");
    assert_eq!(plasticity.yield_threshold, 0.2);
    assert_eq!(plasticity.creep, 0.4);
    assert_eq!(plasticity.max, 1.0);
    let pressure = WITH_PLASTICITY.replace(
        "ShapeMatch(stiffness: 1.0, beta: 0.0)",
        "Pressure(pressure: 1.0, volume_compliance: 0.0)",
    );
    match SoftSource::from_ron_str(&pressure) {
        Err(ClothError::BadParam { what: "plasticity" }) => {}
        other => panic!("pressure with plasticity: {other:?}"),
    }
}
