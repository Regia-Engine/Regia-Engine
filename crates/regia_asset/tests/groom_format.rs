// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the `.groom.ron` v1 content format (`docs/formats/groom.md`, ADR-15803).

use regia_asset::groom::{
    GROOM_FORMAT, GROOM_FORMAT_VERSION, GroomAsset, GroomBindingMeshTriangle, GroomDerivedData, GroomError,
    GroomGuideCurve, GroomInterpolation, GroomRootBinding, GroomShading, bind_point_to_triangles,
    check_groom_ron, closest_point_on_triangle, groom_migration_sources, groom_schema_fingerprint,
    is_groom_file, migrate_groom,
};
use std::path::Path;

fn sample_groom() -> GroomAsset {
    GroomAsset {
        format_version: GROOM_FORMAT_VERSION,
        name: "hero_long_hair".to_string(),
        binding_mesh: Some("assets/characters/hero.glb".to_string()),
        guides: vec![
            GroomGuideCurve {
                group: "hair".to_string(),
                points: vec![[0.0, 1.6, 0.0], [0.0, 1.5, -0.05], [0.0, 1.35, -0.1]],
                widths: vec![0.0012, 0.0008, 0.0003],
                root_binding: Some(GroomRootBinding {
                    triangle_id: 0,
                    barycentric: [0.5, 0.25, 0.25],
                    submesh: 0,
                }),
            },
            GroomGuideCurve {
                group: "bangs".to_string(),
                points: vec![[0.05, 1.62, -0.04], [0.05, 1.54, -0.08]],
                widths: vec![0.001, 0.00025],
                root_binding: Some(GroomRootBinding {
                    triangle_id: 1,
                    barycentric: [0.2, 0.3, 0.5],
                    submesh: 0,
                }),
            },
        ],
        interpolation: GroomInterpolation {
            strands_per_guide: 24,
            clumping: 0.4,
            seed: 42,
            root_radius_m: 0.004,
        },
        shading: GroomShading {
            melanin: 0.65,
            red_melanin: 0.2,
            roughness: 0.28,
            azimuthal_roughness: 0.32,
            cuticle_tilt: 0.05,
            per_strand_variation: 0.18,
            root_color: [0.95, 0.9, 0.85],
            tip_color: [1.0, 0.98, 0.92],
        },
    }
}

#[test]
fn groom_v1_round_trip_and_migrator_baseline() {
    assert_eq!(GROOM_FORMAT, "groom");
    assert_eq!(GROOM_FORMAT_VERSION, 1);
    assert!(groom_migration_sources().is_empty());
    assert!(!groom_schema_fingerprint().is_empty());

    let groom = sample_groom();
    let ron_text = groom.to_ron().expect("serialize v1 groom");
    let decoded = GroomAsset::from_ron(&ron_text).expect("parse v1 groom");
    assert_eq!(decoded, groom);
    assert_eq!(
        decoded.to_ron().expect("canonical re-encode"),
        ron_text,
        "canonical RON round-trip must be idempotent"
    );

    // v1 migrator accepts v1 unchanged and rejects v0 and v2.
    assert_eq!(migrate_groom(&ron_text).expect("v1 migrates"), ron_text);
    assert!(check_groom_ron(&ron_text, 1).is_ok());
    let err_v0 = check_groom_ron(&ron_text, 0).expect_err("v0 rejected");
    assert!(err_v0.contains("no migrator"), "{err_v0}");
    let err_v2 = check_groom_ron(&ron_text, 2).expect_err("v2 rejected");
    assert!(err_v2.contains("no migrator"), "{err_v2}");

    // Foreign future v2 body names its version before full parse.
    let future = "(\n    format_version: 2,\n    future_field: \"unknown\",\n)\n";
    let err = GroomAsset::from_ron(future).expect_err("v2 refused");
    assert_eq!(err.code(), "groom_version");
    assert!(err.to_string().contains('2'), "{err}");
    assert!(matches!(
        err,
        GroomError::Version {
            found: 2,
            expected: 1
        }
    ));
}

#[test]
fn groom_validation_rejects_invalid_shapes_and_ranges() {
    // Unknown fields refused.
    let unknown = "(format_version: 1, guides: [], unexpected: true)";
    assert_eq!(
        GroomAsset::from_ron(unknown).expect_err("unknown field").code(),
        "groom_parse"
    );

    // Empty guides refused.
    let mut bad = sample_groom();
    bad.guides.clear();
    assert_eq!(bad.validate().expect_err("empty guides").code(), "groom_invalid");

    // Guide with fewer than 2 points refused.
    let mut bad = sample_groom();
    bad.guides[0].points.truncate(1);
    bad.guides[0].widths.truncate(1);
    assert_eq!(bad.validate().expect_err("1 point").code(), "groom_invalid");

    // Mismatched width count refused.
    let mut bad = sample_groom();
    bad.guides[0].widths.pop();
    assert_eq!(bad.validate().expect_err("width len").code(), "groom_invalid");

    // Non-positive width refused.
    let mut bad = sample_groom();
    bad.guides[0].widths[0] = 0.0;
    assert_eq!(bad.validate().expect_err("zero width").code(), "groom_invalid");

    // Bad barycentric sum refused.
    let mut bad = sample_groom();
    bad.guides[0].root_binding = Some(GroomRootBinding {
        triangle_id: 0,
        barycentric: [0.5, 0.5, 0.5],
        submesh: 0,
    });
    assert_eq!(bad.validate().expect_err("bad bary").code(), "groom_invalid");

    // Escaping binding_mesh path refused.
    let mut bad = sample_groom();
    bad.binding_mesh = Some("../outside/hero.glb".to_string());
    assert_eq!(bad.validate().expect_err("bad path").code(), "groom_bad_path");

    // Out-of-range shading parameter refused.
    let mut bad = sample_groom();
    bad.shading.melanin = 1.5;
    assert_eq!(bad.validate().expect_err("melanin > 1").code(), "groom_invalid");

    // Zero strands_per_guide refused.
    let mut bad = sample_groom();
    bad.interpolation.strands_per_guide = 0;
    assert_eq!(bad.validate().expect_err("0 strands").code(), "groom_invalid");

    // Suffix helper checks.
    assert!(is_groom_file(Path::new("assets/hair/hero.groom.ron")));
    assert!(is_groom_file(Path::new("assets/hair/HERO.GROOM.RON")));
    assert!(!is_groom_file(Path::new("assets/hair/.groom.ron")));
    assert!(!is_groom_file(Path::new("assets/hair/hero.ron")));
}

#[test]
fn root_binding_projection_and_derived_runtime_buffers() {
    let a = [0.0, 0.0, 0.0];
    let b = [1.0, 0.0, 0.0];
    let c = [0.0, 0.0, 1.0];
    let (pt, bary, d2) = closest_point_on_triangle([0.25, 0.1, 0.25], a, b, c);
    assert!((pt[0] - 0.25).abs() < 1e-6);
    assert!(pt[1].abs() < 1e-6);
    assert!((pt[2] - 0.25).abs() < 1e-6);
    assert!((bary[0] - 0.5).abs() < 1e-5);
    assert!((bary[1] - 0.25).abs() < 1e-5);
    assert!((bary[2] - 0.25).abs() < 1e-5);
    assert!((d2 - 0.01).abs() < 1e-6);

    let tris = vec![
        GroomBindingMeshTriangle {
            submesh: 0,
            triangle_id: 0,
            vertices: [a, b, c],
        },
        GroomBindingMeshTriangle {
            submesh: 1,
            triangle_id: 0,
            vertices: [[2.0, 0.0, 0.0], [3.0, 0.0, 0.0], [2.0, 0.0, 1.0]],
        },
    ];
    let (binding, dist) = bind_point_to_triangles([2.25, 0.0, 0.25], &tris).expect("bound");
    assert_eq!(binding.submesh, 1);
    assert_eq!(binding.triangle_id, 0);
    assert!(dist < 1e-6);

    let mut groom = sample_groom();
    groom.guides[0].root_binding = None;
    groom.guides[1].root_binding = None;
    let max_dist = groom.bind_roots_to_triangles(&tris).expect("binds");
    assert!(max_dist.is_finite());
    assert!(groom.guides.iter().all(|g| g.root_binding.is_some()));

    let derived = GroomDerivedData::from_groom(&groom).expect("derived data");
    assert_eq!(derived.positions.len(), 5);
    assert_eq!(derived.tangents.len(), 5);
    assert_eq!(derived.widths.len(), 5);
    assert_eq!(derived.arc_params.len(), 5);
    assert_eq!(derived.guide_offsets, vec![0, 3, 5]);
    for t in &derived.tangents {
        let len = (t[0] * t[0] + t[1] * t[1] + t[2] * t[2]).sqrt();
        assert!((len - 1.0).abs() < 1e-4, "unit tangent, got {len}");
    }
    let summary = groom.summary();
    assert_eq!(summary.guide_count, 2);
    assert_eq!(summary.total_points, 5);
    assert_eq!(summary.bound_guide_count, 2);
    assert_eq!(summary.total_strands, 48);
    assert_eq!(summary.groups, vec!["bangs".to_string(), "hair".to_string()]);
}
