// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for importing, validating and cooking externally authored `.spring.ron` files.

use regia_animation::{SPRING_FORMAT_VERSION, SpringBoneSetup};
use regia_asset::{AssetManifest, cooked_cache_dir, cooked_file_name, decode_cooked_file};
use regia_asset_pipeline::{CookOptions, cook_project};
use regia_core::id::TypePathHash;

const EXTERNAL_V2_SPRING_RON: &str = r#"(
    format_version: 2,
    step_hz: 60.0,
    lod: (reduced_distance: 14.0, reduced_step_hz: 30.0, freeze_distance: 45.0),
    chains: [(
        name: "ribbon",
        joints: ["rib_0", "rib_1", "rib_2", "rib_3"],
        stiffness: 0.18,
        damping: 0.12,
        gravity_dir: (0.0, -1.0, 0.0),
        gravity_power: 9.81,
        hit_radius: 0.025,
        colliders: ["torso", "shoulder_l"],
        enabled: true,
        joint_limits: [
            (joint: "rib_0", cone_half_angle: Some(0.55), twist_min: Some(-0.2), twist_max: Some(0.2)),
            (joint: "rib_1", cone_half_angle: Some(0.85)),
        ],
    )],
    colliders: [
        (name: "torso", joint: "spine_02", offset: (0.0, 0.05, 0.0), shape: Capsule(radius: 0.16, tail: (0.0, 0.35, 0.0))),
        (name: "shoulder_l", joint: "upperarm_l", offset: (0.0, 0.0, 0.0), shape: Sphere(radius: 0.09)),
    ],
)
"#;

const EXTERNAL_V1_SPRING_RON: &str = r#"(
    format_version: 1,
    step_hz: 60.0,
    chains: [(
        name: "scarf",
        joints: ["scarf_0", "scarf_1"],
        stiffness: 0.2,
        damping: 0.1,
    )],
)
"#;

#[test]
fn externally_written_spring_v2_fixture_imports_and_cooks() {
    let root = regia_test_utils::unique_temp_dir("spring-cook-v2");
    let rigs_dir = root.join("assets").join("rigs");
    std::fs::create_dir_all(&rigs_dir).expect("create rigs dir");

    let v2_path = rigs_dir.join("hero.glb.spring.ron");
    let v1_path = rigs_dir.join("legacy.glb.spring.ron");
    std::fs::write(&v2_path, EXTERNAL_V2_SPRING_RON).expect("write v2 fixture");
    std::fs::write(&v1_path, EXTERNAL_V1_SPRING_RON).expect("write v1 fixture");

    let report = cook_project(CookOptions::for_host(root.clone())).expect("cook_project runs");
    assert!(
        report.errors.is_empty(),
        "expected zero cook errors, got: {:?}",
        report.errors
    );
    assert!(
        report.cooked >= 2,
        "expected both .spring.ron files to cook, got cooked={} skipped={}",
        report.cooked,
        report.skipped
    );

    let cache_dir = cooked_cache_dir(&root, regia_asset_pipeline::host_platform());
    let manifest_bytes = std::fs::read(cache_dir.join("asset_manifest.bin")).expect("asset_manifest.bin");
    let manifest = AssetManifest::from_postcard(&manifest_bytes).expect("decode manifest");

    let v2_entry = manifest
        .entries
        .iter()
        .find(|e| e.path == "assets/rigs/hero.glb.spring.ron")
        .expect("v2 spring manifest entry");
    assert_eq!(v2_entry.type_path, "regia_animation::SpringBoneSetup");

    let cooked_bytes = std::fs::read(cache_dir.join(cooked_file_name(v2_entry.id))).expect("cooked blob");
    let (header, payload) = decode_cooked_file(&cooked_bytes).expect("decode cooked header");
    assert_eq!(
        header.type_tag,
        TypePathHash::of("regia_animation::SpringBoneSetup")
    );

    let payload_text = std::str::from_utf8(payload).expect("cooked payload is UTF-8 RON");
    let cooked_setup = SpringBoneSetup::from_ron_str(payload_text).expect("cooked payload parses");
    assert_eq!(cooked_setup.format_version, SPRING_FORMAT_VERSION);
    assert_eq!(cooked_setup.chains.len(), 1);
    assert_eq!(cooked_setup.chains[0].joint_limits.len(), 2);
    assert_eq!(cooked_setup.chains[0].joint_limits[0].joint, "rib_0");
    assert_eq!(cooked_setup.chains[0].joint_limits[0].cone_half_angle, Some(0.55));
    assert_eq!(cooked_setup.chains[0].joint_limits[0].twist_min, Some(-0.2));
    assert_eq!(cooked_setup.chains[0].joint_limits[0].twist_max, Some(0.2));

    // v1 fixture cooks cleanly to canonical v2 without limits.
    let v1_entry = manifest
        .entries
        .iter()
        .find(|e| e.path == "assets/rigs/legacy.glb.spring.ron")
        .expect("v1 spring manifest entry");
    let v1_cooked = std::fs::read(cache_dir.join(cooked_file_name(v1_entry.id))).expect("v1 cooked blob");
    let (_, v1_payload) = decode_cooked_file(&v1_cooked).expect("decode v1 cooked");
    let v1_setup = SpringBoneSetup::from_ron_str(std::str::from_utf8(v1_payload).expect("utf-8"))
        .expect("v1 cooked parses");
    assert_eq!(v1_setup.format_version, SPRING_FORMAT_VERSION);
    assert!(v1_setup.chains[0].joint_limits.is_empty());

    // Incremental recook skips unchanged files.
    let second = cook_project(CookOptions::for_host(root.clone())).expect("second cook");
    assert!(second.errors.is_empty(), "{:?}", second.errors);
    assert_eq!(second.cooked, 0);
    assert!(second.skipped >= 2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn malformed_spring_ron_returns_cook_error_never_panics() {
    let bad_cases: &[(&str, &[u8], &str)] = &[
        ("not_utf8.spring.ron", &[0xff, 0xfe, 0x00, 0x80], "spring_parse"),
        ("syntax.spring.ron", b"(format_version: 2, chains: [broken", "spring_parse"),
        (
            "future_version.spring.ron",
            b"(format_version: 99, chains: [])",
            "spring_unknown_version",
        ),
        (
            "zero_version.spring.ron",
            b"(format_version: 0, chains: [])",
            "spring_unknown_version",
        ),
        (
            "mislabelled_v1.spring.ron",
            br#"(format_version: 1, chains: [(name: "a", joints: ["j0", "j1"], joint_limits: [(joint: "j0", cone_half_angle: Some(0.5))])])"#,
            "spring_invalid",
        ),
        (
            "unknown_limit_joint.spring.ron",
            br#"(format_version: 2, chains: [(name: "a", joints: ["j0", "j1"], joint_limits: [(joint: "missing", cone_half_angle: Some(0.5))])])"#,
            "spring_invalid",
        ),
        (
            "inverted_twist.spring.ron",
            br#"(format_version: 2, chains: [(name: "a", joints: ["j0", "j1"], joint_limits: [(joint: "j0", twist_min: Some(0.4), twist_max: Some(-0.4))])])"#,
            "spring_invalid",
        ),
        (
            "bad_cone.spring.ron",
            br#"(format_version: 2, chains: [(name: "a", joints: ["j0", "j1"], joint_limits: [(joint: "j0", cone_half_angle: Some(4.5))])])"#,
            "spring_invalid",
        ),
        (
            "negative_radius.spring.ron",
            br#"(format_version: 2, chains: [(name: "a", joints: ["j0", "j1"])], colliders: [(name: "c", joint: "j0", shape: Sphere(radius: -0.1))])"#,
            "spring_invalid",
        ),
        (
            "single_joint.spring.ron",
            br#"(format_version: 2, chains: [(name: "a", joints: ["j0"])])"#,
            "spring_invalid",
        ),
    ];

    for &(filename, content, expected_code) in bad_cases {
        let root = regia_test_utils::unique_temp_dir("spring-cook-bad");
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("create assets dir");
        std::fs::write(assets.join(filename), content).expect("write malformed fixture");

        let report = cook_project(CookOptions::for_host(root.clone()))
            .expect("cook_project must return report with errors, never panic");
        assert!(
            !report.errors.is_empty(),
            "malformed fixture {filename} must produce a cook error, got cooked={} errors={:?}",
            report.cooked,
            report.errors
        );
        assert!(
            report.errors.iter().any(|(_, msg)| msg.contains(expected_code)),
            "malformed fixture {filename} expected error code {expected_code}, got: {:?}",
            report.errors
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
