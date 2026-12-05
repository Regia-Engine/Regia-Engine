// SPDX-License-Identifier: MPL-2.0
//! Content input limits set in `config/source_lint.ron` (ADR-13212): the `input_limits` overlay
//! in `defaults`, a target profile and an asset glob, resolved per source path.
use regia_asset_pipeline::content_lint::ContentLimits;
use regia_asset_pipeline::source_lint::SourceLintPolicy;

fn policy(text: &str) -> SourceLintPolicy {
    SourceLintPolicy::from_ron(text).unwrap_or_else(|error| panic!("policy: {error}"))
}

#[test]
fn input_limits_merge_defaults_profile_and_later_glob() {
    let file = policy(
        r#"(
            format_version: 2,
            defaults: (input_limits: Some((
                max_decoded_bytes: Some(1073741824),
                max_external_bytes: Some(536870912),
            ))),
            profiles: {
                "mobile": (input_limits: Some((max_decoded_bytes: Some(268435456)))),
            },
            assets: [
                (glob: "assets/vehicles/**", input_limits: Some((max_accessors: Some(200000)))),
                (glob: "assets/vehicles/tank.gltf", input_limits: Some((
                    max_accessors: Some(300000),
                    max_work: Some(256000000),
                ))),
            ],
        )"#,
    );
    let engine = ContentLimits::default();

    let other = file
        .resolve("default", Some("assets/props/crate.gltf"))
        .expect("other");
    assert_eq!(other.geometry.input_limits.max_decoded_bytes, 1_073_741_824);
    assert_eq!(other.geometry.input_limits.max_external_bytes, 536_870_912);
    assert_eq!(other.geometry.input_limits.max_accessors, engine.max_accessors);
    assert_eq!(other.geometry.input_limits.max_json_bytes, engine.max_json_bytes);
    assert_eq!(
        other.materials.input_limits, other.geometry.input_limits,
        "geometry and material lint read one set of limits"
    );

    let tank = file
        .resolve("default", Some("assets/vehicles/tank.gltf"))
        .expect("tank");
    assert_eq!(
        tank.geometry.input_limits.max_accessors, 300_000,
        "later matching glob wins"
    );
    assert_eq!(tank.geometry.input_limits.max_work, 256_000_000);
    assert_eq!(tank.geometry.input_limits.max_decoded_bytes, 1_073_741_824);
    let jeep = file
        .resolve("default", Some("assets/vehicles/jeep.gltf"))
        .expect("jeep");
    assert_eq!(jeep.geometry.input_limits.max_accessors, 200_000);
    assert_eq!(jeep.geometry.input_limits.max_work, engine.max_work);

    let mobile = file
        .resolve("mobile", Some("assets/vehicles/tank.gltf"))
        .expect("mobile");
    assert_eq!(
        mobile.geometry.input_limits.max_decoded_bytes, 268_435_456,
        "profile over defaults"
    );
    assert_eq!(
        mobile.geometry.input_limits.max_accessors, 300_000,
        "glob over profile"
    );
}

#[test]
fn input_limits_change_the_settings_fingerprint_only_when_set() {
    let plain = policy("(format_version: 1)");
    let unset = policy("(format_version: 2, defaults: (input_limits: Some(())))");
    let raised = policy("(format_version: 2, defaults: (input_limits: Some((max_work: Some(128000000)))))");
    let fingerprint = |file: &SourceLintPolicy| {
        let resolved = file.resolve("default", Some("assets/a.gltf")).expect("resolve");
        format!("{:?}", resolved.geometry.input_limits)
    };
    assert_eq!(fingerprint(&plain), fingerprint(&unset));
    assert_ne!(fingerprint(&plain), fingerprint(&raised));
}

#[test]
fn zero_input_limit_is_a_policy_error_naming_file_and_field() {
    let file = policy(
        "(format_version: 2, assets: [(glob: \"assets/**\", input_limits: Some((max_json_bytes: Some(0))))])",
    );
    let error = file
        .resolve("default", Some("assets/a.gltf"))
        .expect_err("zero refuses every source");
    assert_eq!(error.code(), "content_lint_policy");
    let message = error.to_string();
    assert!(message.contains("config/source_lint.ron"), "{message}");
    assert!(message.contains("input_limits.max_json_bytes"), "{message}");
    // A path the glob does not match keeps the engine limit and resolves.
    assert!(file.resolve("default", Some("props/a.gltf")).is_ok());
}

#[test]
fn v1_policy_reads_and_unknown_limit_names_are_refused() {
    let v1 = policy("(format_version: 1, defaults: (geometry: Some((max_findings: Some(64)))))");
    assert_eq!(v1.format_version, 2, "a v1 file reads as the current version");
    let resolved = v1.resolve("default", None).expect("resolve");
    assert_eq!(resolved.geometry.input_limits, ContentLimits::default());
    let typo = SourceLintPolicy::from_ron(
        "(format_version: 2, defaults: (input_limits: Some((max_bytes: Some(1)))))",
    );
    assert!(typo.is_err(), "an unknown limit name is refused, not ignored");
    let future = SourceLintPolicy::from_ron("(format_version: 3)").expect_err("future version");
    assert!(future.to_string().contains('3'), "{future}");
}
