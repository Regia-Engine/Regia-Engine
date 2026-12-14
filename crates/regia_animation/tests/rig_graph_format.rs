// SPDX-License-Identifier: MPL-2.0
//! The `.riggraph.ron` v1 format (spec 104 § 4 and § 12.1, format batch 3).
//!
//! `RigGraphDocument::from_ron_str` is the `&str` loader: it refuses unknown fields, duplicate
//! names, unknown chain and control names, constraint cycles, out-of-range settings and bad
//! mirror pairs, each with its spec 104 § 9 code. It has no skeleton, so `unknown_joint`,
//! `chain_not_a_chain` and `chain_not_two_bone` are `compile(&skeleton)`'s. The canonical writer
//! `to_ron_string` re-saves an unchanged document byte for byte.

use regia_animation::rig_graph::{
    RIGGRAPH_FORMAT, RIGGRAPH_FORMAT_VERSION, RIGGRAPH_LAYOUT_SUFFIX, RIGGRAPH_SUFFIX, RigGraphDocument,
    RigGraphLoadError, check_riggraph_ron, riggraph_migration_sources, riggraph_schema_fingerprint,
};
use regia_animation::skeleton::{LocalBind, Skeleton};

/// The canonical text of a full v1 document, as `to_ron_string` writes it (also the fuzz-registry
/// fixture and the corpus file `rig-graph/v1.ron`).
const CANONICAL: &str = include_str!("fixtures/rig_graph/hero.riggraph.ron");

/// A hand-written v1 document (not canonical layout) that loads, compiles against [`skeleton`]
/// and exercises every variant the format has. Bad fixtures below are one edit away from it.
const BASE: &str = r#"(
    format_version: 1,
    mirror: Some((axis: X, pairs: [("_l", "_r")])),
    chains: [
        (name: "ArmL", root: "upperarm_l", tip: "hand_l", solver: TwoBone,
         iterations: None, tolerance: None, limits: None),
        (name: "ArmR", root: "upperarm_r", tip: "hand_r", solver: TwoBone,
         iterations: None, tolerance: None, limits: None),
        (name: "Spine", root: "pelvis", tip: "head", solver: Fabrik, iterations: Some(24),
         tolerance: Some(0.0005), limits: Some(Uniform(Cone(max_swing: 0.5, min_twist: -0.25, max_twist: 0.25)))),
        (name: "Neck", root: "spine_01", tip: "head", solver: Ccd, iterations: Some(8), tolerance: None,
         limits: Some(PerJoint([(joint: "spine_01", limit: Hinge(axis: (1.0, 0.0, 0.0), min: -0.5, max: 0.5))]))),
    ],
    controls: [
        (name: "hand_l", shape: Box, size: 0.06, color: None,
         space: Joint(joint: "hand_l", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkEffector(chain: "ArmL"), mode: Ik, mirror_of: Some("hand_r")),
        (name: "hand_r", shape: Box, size: 0.06, color: None,
         space: Joint(joint: "hand_r", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkEffector(chain: "ArmR"), mode: Ik, mirror_of: Some("hand_l")),
        (name: "arm_pole_l", shape: Sphere, size: 0.04, color: Some((1.0, 0.5, 0.0)),
         space: Joint(joint: "upperarm_l", offset: (translation: (0.0, 0.2, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkPole(chain: "ArmL"), mode: Ik, mirror_of: None),
        (name: "spine_fk", shape: Circle, size: 0.08, color: None,
         space: Joint(joint: "spine_01", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: Fk(joint: "spine_01", translate: false), mode: Fk, mirror_of: None),
        (name: "root_ctrl", shape: Arrow, size: 0.3, color: None,
         space: World((translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: Fk(joint: "pelvis", translate: true), mode: Fk, mirror_of: None),
        (name: "head_null", shape: Null, size: 0.1, color: None,
         space: Joint(joint: "head", offset: (translation: (0.0, 0.1, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkEffector(chain: "Spine"), mode: Fk, mirror_of: None),
    ],
    constraints: [
        (name: "spine_aims_hand", on: "spine_fk", kind: Aim(target: "hand_l", axis: (0.0, 0.0, -1.0), up: Some((0.0, 1.0, 0.0))),
         weight: 1.0, enabled: true, maintain_offset: true),
        (name: "root_follows", on: "root_ctrl", kind: Point(target: "spine_fk"),
         weight: 0.5, enabled: false, maintain_offset: false),
        (name: "head_orient", on: "head_null", kind: Orient(target: "spine_fk"),
         weight: 0.0, enabled: true, maintain_offset: true),
        (name: "pole_parent", on: "arm_pole_l", kind: Parent(target: "root_ctrl"),
         weight: 0.25, enabled: true, maintain_offset: false),
    ],
    poses: [
        (name: "aim_idle", source: Bind, joints: [
            (joint: "spine_01", rotation: (0.0, 0.0, 0.0, 1.0), translation: (0.0, 0.0, 0.0), scale: (1.0, 1.0, 1.0)),
        ]),
        (name: "walk_mid", source: Clip(clip: "Walk", time: 0.5), joints: []),
    ],
)"#;

/// The skeleton [`BASE`] is authored against: a centerline spine and two mirrored arms.
fn skeleton() -> Skeleton {
    let joints = [
        ("pelvis", None),
        ("spine_01", Some(0)),
        ("head", Some(1)),
        ("upperarm_l", Some(1)),
        ("lowerarm_l", Some(3)),
        ("hand_l", Some(4)),
        ("upperarm_r", Some(1)),
        ("lowerarm_r", Some(6)),
        ("hand_r", Some(7)),
    ];
    let names = joints.iter().map(|(n, _)| (*n).to_owned()).collect();
    let parents = joints.iter().map(|(_, p)| *p).collect();
    let binds = joints
        .iter()
        .enumerate()
        .map(|(i, _)| LocalBind {
            translation: regia_core::math::Vec3::new(0.0, 0.1 + i as f32 * 0.01, 0.0),
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names, parents, binds).expect("skeleton")
}

/// `BASE` with `from` replaced by `to` (exactly once, so a fixture edit cannot silently miss).
fn edit(from: &str, to: &str) -> String {
    assert_eq!(
        BASE.matches(from).count(),
        1,
        "fixture edit {from:?} must match once"
    );
    BASE.replacen(from, to, 1)
}

/// `BASE` with `item` appended to the list that `list_end` closes.
fn append(list_end: &str, item: &str) -> String {
    edit(list_end, &format!("{item}\n{list_end}"))
}

const CHAINS_END: &str = "    ],\n    controls: [";
const CONTROLS_END: &str = "    ],\n    constraints: [";
const CONSTRAINTS_END: &str = "    ],\n    poses: [";
const POSES_END: &str = "    ],\n)";

/// The code `from_ron_str` refuses `text` with.
fn load_code(text: &str) -> String {
    match RigGraphDocument::from_ron_str(text) {
        Ok(_) => "loaded".to_owned(),
        Err(e) => e.code().to_owned(),
    }
}

fn assert_load_code(text: &str, code: &str) {
    let got = RigGraphDocument::from_ron_str(text);
    match got {
        Ok(_) => panic!("expected {code}, the document loaded:\n{text}"),
        Err(e) => assert_eq!(e.code(), code, "{e}"),
    }
}

#[test]
fn base_fixture_loads_and_compiles() {
    let document = RigGraphDocument::from_ron_str(BASE).expect("BASE loads");
    assert_eq!(document.format_version, 1);
    assert_eq!(document.chains.len(), 4);
    assert_eq!(document.controls.len(), 6);
    assert_eq!(document.constraints.len(), 4);
    assert_eq!(document.poses.len(), 2);
    document
        .compile(&skeleton())
        .expect("BASE compiles against its skeleton");
}

/// Acceptance 1: write, read, write gives the same bytes, and the checked-in canonical text is a
/// fixed point of the loader and the writer.
#[test]
fn riggraph_v1_round_trips_canonical_ron() {
    let document = RigGraphDocument::from_ron_str(BASE).expect("BASE loads");
    let first = document.to_ron_string().expect("write");
    let read = RigGraphDocument::from_ron_str(&first).expect("read the written text");
    assert_eq!(read, document, "read back equal");
    let second = read.to_ron_string().expect("write again");
    assert_eq!(second, first, "write, read, write is byte-identical");
    assert!(first.starts_with("(\n    format_version: 1,\n"), "{first}");
    assert!(!first.contains('\r'), "LF line ends only");

    assert_eq!(
        first, CANONICAL,
        "fixtures/rig_graph/hero.riggraph.ron is the canonical text of BASE"
    );
    let canonical = RigGraphDocument::from_ron_str(CANONICAL).expect("canonical fixture loads");
    assert_eq!(canonical.to_ron_string().expect("re-save"), CANONICAL);
}

/// The writer stamps the current version and writes defaults explicitly, so a document built in
/// memory saves the same bytes as one loaded from text.
#[test]
fn writer_stamps_v1_and_writes_every_field() {
    let document = RigGraphDocument {
        format_version: 9,
        ..RigGraphDocument::default()
    };
    let text = document.to_ron_string().expect("write");
    assert!(text.contains("format_version: 1"), "{text}");
    for field in [
        "mirror: None",
        "chains: []",
        "controls: []",
        "constraints: []",
        "poses: []",
    ] {
        assert!(text.contains(field), "{field} missing from {text}");
    }
    let back = RigGraphDocument::from_ron_str(&text).expect("an empty document loads");
    assert_eq!(back, RigGraphDocument::default());
    // Omitted optional fields read as their defaults and are written out on save.
    let sparse = RigGraphDocument::from_ron_str("(format_version: 1)").expect("sparse loads");
    assert_eq!(sparse.to_ron_string().expect("write"), text);
}

/// Acceptance 2 (RF-R2): the `&str` loader has no skeleton parameter, so a document naming a
/// joint the skeleton lacks, or a root..tip that is not a parent chain, still loads; `compile`
/// is where `unknown_joint`, `chain_not_a_chain` and `chain_not_two_bone` fail.
#[test]
fn string_loader_is_given_skeleton_checks() {
    // The loader's signature: text in, document out. A skeleton argument fails to compile here.
    let loader: fn(&str) -> Result<RigGraphDocument, RigGraphLoadError> = RigGraphDocument::from_ron_str;

    let unknown_joint = edit(
        "binding: Fk(joint: \"spine_01\", translate: false)",
        "binding: Fk(joint: \"tail_01\", translate: false)",
    );
    let document = loader(&unknown_joint).expect("a joint the skeleton lacks is not a load error");
    let error = document
        .compile(&skeleton())
        .expect_err("compile resolves joint names");
    assert_eq!(error.code(), "unknown_joint", "{error}");

    let not_a_chain = edit(
        "(name: \"Neck\", root: \"spine_01\", tip: \"head\"",
        "(name: \"Neck\", root: \"hand_l\", tip: \"head\"",
    );
    let document = loader(&not_a_chain).expect("a root..tip that is not a chain is not a load error");
    let error = document
        .compile(&skeleton())
        .expect_err("compile walks the parent chain");
    assert_eq!(error.code(), "chain_not_a_chain", "{error}");

    let not_two_bone = edit(
        "(name: \"ArmL\", root: \"upperarm_l\", tip: \"hand_l\"",
        "(name: \"ArmL\", root: \"lowerarm_l\", tip: \"hand_l\"",
    );
    let document = loader(&not_two_bone).expect("the TwoBone length needs the skeleton");
    let error = document
        .compile(&skeleton())
        .expect_err("compile counts the chain's joints");
    assert_eq!(error.code(), "chain_not_two_bone", "{error}");
}

#[test]
fn unknown_field_is_refused_at_every_depth() {
    let cases = [
        // Top level, chain, control, constraint, preset, preset joint, mirror.
        (
            "    format_version: 1,",
            "    format_version: 1,\n    mirrors: None,",
            "mirrors",
        ),
        ("solver: Ccd,", "solver: Ccd, solver_kind: Ccd,", "solver_kind"),
        (
            "shape: Arrow, size: 0.3,",
            "shape: Arrow, size: 0.3, colour: None,",
            "colour",
        ),
        (
            "weight: 0.5, enabled: false,",
            "weight: 0.5, enabled: false, priority: 1,",
            "priority",
        ),
        (
            "(name: \"walk_mid\",",
            "(name: \"walk_mid\", note: \"x\",",
            "note",
        ),
        (
            "(joint: \"spine_01\", rotation:",
            "(joint: \"spine_01\", parent: \"pelvis\", rotation:",
            "parent",
        ),
        (
            "pairs: [(\"_l\", \"_r\")])",
            "pairs: [(\"_l\", \"_r\")], plane: 0.0)",
            "plane",
        ),
        // Struct variants: a binding, a space, a constraint kind, a preset source.
        (
            "Fk(joint: \"pelvis\", translate: true)",
            "Fk(joint: \"pelvis\", translate: true, translat: false)",
            "translat",
        ),
        (
            "IkPole(chain: \"ArmL\")",
            "IkPole(chain: \"ArmL\", side: 1.0)",
            "side",
        ),
        (
            "Point(target: \"spine_fk\")",
            "Point(target: \"spine_fk\", offset: 0.0)",
            "offset",
        ),
        (
            "Clip(clip: \"Walk\", time: 0.5)",
            "Clip(clip: \"Walk\", time: 0.5, rate: 1.0)",
            "rate",
        ),
        // The shared types the document reuses: an offset and a joint limit.
        (
            "(translation: (0.0, 0.2, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))",
            "(translation: (0.0, 0.2, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0), shear: 0.0)",
            "shear",
        ),
        (
            "Cone(max_swing: 0.5, min_twist: -0.25, max_twist: 0.25)",
            "Cone(max_swing: 0.5, min_twist: -0.25, max_twist: 0.25, stiffness: 1.0)",
            "stiffness",
        ),
        (
            "Hinge(axis: (1.0, 0.0, 0.0), min: -0.5, max: 0.5)",
            "Hinge(axis: (1.0, 0.0, 0.0), min: -0.5, max: 0.5, damping: 0.0)",
            "damping",
        ),
        (
            "(joint: \"spine_01\", limit: Hinge",
            "(joint: \"spine_01\", weight: 1.0, limit: Hinge",
            "weight",
        ),
    ];
    for (from, to, field) in cases {
        let text = edit(from, to);
        let error = RigGraphDocument::from_ron_str(&text).expect_err(field);
        assert_eq!(error.code(), "invalid_document", "{field}: {error}");
        assert!(
            error.to_string().contains(field),
            "{field}: the error names it: {error}"
        );
    }
}

#[test]
fn duplicate_control_is_a_load_error() {
    let text = append(
        CONTROLS_END,
        r#"        (name: "spine_fk", shape: Circle, size: 0.08, color: None,
         space: Joint(joint: "head", offset: (translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: Fk(joint: "head", translate: false), mode: Fk, mirror_of: None),"#,
    );
    assert_load_code(&text, "duplicate_control");
}

#[test]
fn duplicate_chain_is_a_load_error() {
    let text = append(
        CHAINS_END,
        r#"        (name: "Spine", root: "spine_01", tip: "head", solver: Fabrik, iterations: None, tolerance: None, limits: None),"#,
    );
    // `Neck` already spans spine_01..head; rename it so only the name repeats.
    let text = text.replacen(
        "(name: \"Neck\", root: \"spine_01\", tip: \"head\"",
        "(name: \"Neck\", root: \"pelvis\", tip: \"spine_01\"",
        1,
    );
    assert_load_code(&text, "duplicate_chain");
}

#[test]
fn duplicate_constraint_is_a_load_error() {
    let text = append(
        CONSTRAINTS_END,
        r#"        (name: "root_follows", on: "arm_pole_l", kind: Orient(target: "hand_r"), weight: 1.0, enabled: true, maintain_offset: false),"#,
    );
    assert_load_code(&text, "duplicate_constraint");
}

#[test]
fn duplicate_pose_is_a_load_error() {
    let text = append(
        POSES_END,
        r#"        (name: "aim_idle", source: Clip(clip: "Run", time: 0.0), joints: []),"#,
    );
    assert_load_code(&text, "duplicate_pose");
}

#[test]
fn duplicate_chain_span_is_a_load_error() {
    let text = append(
        CHAINS_END,
        r#"        (name: "ArmL2", root: "upperarm_l", tip: "hand_l", solver: Fabrik, iterations: None, tolerance: None, limits: None),"#,
    );
    assert_load_code(&text, "duplicate_chain_span");
}

#[test]
fn duplicate_binding_is_a_load_error() {
    let effector = append(
        CONTROLS_END,
        r#"        (name: "hand_l_alt", shape: Box, size: 0.06, color: None,
         space: World((translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkEffector(chain: "ArmL"), mode: Ik, mirror_of: None),"#,
    );
    assert_load_code(&effector, "duplicate_binding");
    let pole = append(
        CONTROLS_END,
        r#"        (name: "arm_pole_alt", shape: Sphere, size: 0.04, color: None,
         space: World((translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))),
         binding: IkPole(chain: "ArmL"), mode: Ik, mirror_of: None),"#,
    );
    assert_load_code(&pole, "duplicate_binding");
}

#[test]
fn unknown_chain_is_a_load_error() {
    assert_load_code(
        &edit("IkPole(chain: \"ArmL\")", "IkPole(chain: \"LegL\")"),
        "unknown_chain",
    );
    assert_load_code(
        &edit("IkEffector(chain: \"Spine\")", "IkEffector(chain: \"spine\")"),
        "unknown_chain",
    );
}

#[test]
fn unknown_control_is_a_load_error() {
    assert_load_code(
        &edit("on: \"root_ctrl\"", "on: \"root_control\""),
        "unknown_control",
    );
    assert_load_code(
        &edit("Parent(target: \"root_ctrl\")", "Parent(target: \"ghost\")"),
        "unknown_control",
    );
}

#[test]
fn cyclic_constraint_is_a_load_error() {
    // hand_l <- root_ctrl <- spine_fk <- hand_l.
    let three = append(
        CONSTRAINTS_END,
        r#"        (name: "hand_follows_root", on: "hand_l", kind: Point(target: "root_ctrl"), weight: 1.0, enabled: true, maintain_offset: false),"#,
    );
    assert_load_code(&three, "cyclic_constraint");
    // A control constrained to itself is the shortest cycle.
    let own = append(
        CONSTRAINTS_END,
        r#"        (name: "self", on: "hand_r", kind: Orient(target: "hand_r"), weight: 1.0, enabled: true, maintain_offset: false),"#,
    );
    assert_load_code(&own, "cyclic_constraint");
    // A disabled constraint still counts: enabling it must never create a cycle the loader let in.
    let disabled = three.replacen(
        "on: \"hand_l\", kind: Point(target: \"root_ctrl\"), weight: 1.0, enabled: true",
        "on: \"hand_l\", kind: Point(target: \"root_ctrl\"), weight: 1.0, enabled: false",
        1,
    );
    assert_eq!(load_code(&disabled), "cyclic_constraint");
}

#[test]
fn out_of_range_settings_are_bad_setting() {
    let iterations = "iterations: Some(8),";
    let tolerance = "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(0.0005),";
    let weight = "weight: 0.25,";
    for (from, to) in [
        (iterations, "iterations: Some(0),"),
        (iterations, "iterations: Some(257),"),
        (iterations, "iterations: Some(4294967295),"),
        (
            tolerance,
            "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(0.0),",
        ),
        (
            tolerance,
            "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(-0.001),",
        ),
        (
            tolerance,
            "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(NaN),",
        ),
        (
            tolerance,
            "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(inf),",
        ),
        (weight, "weight: -0.25,"),
        (weight, "weight: 1.25,"),
        (weight, "weight: NaN,"),
        (weight, "weight: inf,"),
    ] {
        let text = edit(from, to);
        assert_eq!(load_code(&text), "bad_setting", "{to}");
    }
    // The ends of each range load.
    for (from, to) in [
        (iterations, "iterations: Some(1),"),
        (iterations, "iterations: Some(256),"),
        (
            tolerance,
            "solver: Fabrik, iterations: Some(24),\n         tolerance: Some(1e-9),",
        ),
        (weight, "weight: 0.0,"),
        (weight, "weight: 1.0,"),
    ] {
        assert_eq!(load_code(&edit(from, to)), "loaded", "{to}");
    }
}

#[test]
fn overlapping_mirror_pairs_are_bad_mirror() {
    for pairs in [
        "pairs: [(\"_l\", \"_r\"), (\"_r\", \"_x\")]",
        "pairs: [(\"_l\", \"_r\"), (\"_l\", \"_m\")]",
        "pairs: [(\"_l\", \"_l\")]",
    ] {
        let text = edit("pairs: [(\"_l\", \"_r\")]", pairs);
        assert_eq!(load_code(&text), "bad_mirror", "{pairs}");
    }
}

/// A loader-error fixture never needs the skeleton: every code above is reported by the `&str`
/// loader alone, and the skeleton codes are never reported by it.
#[test]
fn skeleton_codes_never_come_from_the_loader() {
    for text in [
        edit(
            "Fk(joint: \"pelvis\", translate: true)",
            "Fk(joint: \"root\", translate: true)",
        ),
        edit("Joint(joint: \"head\"", "Joint(joint: \"skull\""),
        edit(
            "root: \"upperarm_r\", tip: \"hand_r\"",
            "root: \"hand_r\", tip: \"upperarm_r\"",
        ),
        edit(
            "(name: \"ArmL\", root: \"upperarm_l\", tip: \"hand_l\", solver: TwoBone",
            "(name: \"ArmL\", root: \"pelvis\", tip: \"hand_l\", solver: TwoBone",
        ),
    ] {
        assert_eq!(load_code(&text), "loaded");
    }
}

#[test]
fn other_versions_are_refused_by_number() {
    for version in [0_u32, 2, 7] {
        let text = BASE.replacen("format_version: 1", &format!("format_version: {version}"), 1);
        let error = RigGraphDocument::from_ron_str(&text).expect_err("only v1 loads");
        assert!(
            matches!(error, RigGraphLoadError::UnknownVersion(v) if v == version),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains(&format!("no migrator from riggraph.ron v{version}")),
            "{error}"
        );
        // The corpus harness (`names_the_version`) and users read the word, not only the number.
        assert!(
            error.to_string().contains(&format!("format version {version}")),
            "{error}"
        );
        assert_eq!(error.code(), "invalid_document");
    }
    // The version is read before the typed parse: a v2 body with a field v1 lacks still reports v2.
    let newer = "(format_version: 2, controls: [], rig_layers: [(name: \"base\")])";
    assert!(matches!(
        RigGraphDocument::from_ron_str(newer),
        Err(RigGraphLoadError::UnknownVersion(2))
    ));
    // No version at all is a load error, never "v1".
    let missing = RigGraphDocument::from_ron_str("(controls: [])").expect_err("no version");
    assert!(
        matches!(missing, RigGraphLoadError::MissingVersion(_)),
        "{missing}"
    );
    assert!(RigGraphDocument::from_ron_str("(format_version: 1").is_err());
    assert!(RigGraphDocument::from_ron_str("").is_err());
}

#[test]
fn upgrade_check_passes_v1_and_refuses_other_versions() {
    check_riggraph_ron(CANONICAL, 1).expect("v1 checks");
    let error = check_riggraph_ron(CANONICAL, 2).expect_err("v2");
    assert!(error.contains("no migrator from riggraph.ron v2"), "{error}");
    let bad = check_riggraph_ron(&edit("on: \"root_ctrl\"", "on: \"nobody\""), 1).expect_err("bad v1");
    assert!(bad.starts_with("unknown_control"), "{bad}");
}

#[test]
fn registry_constants_and_fingerprint() {
    assert_eq!(RIGGRAPH_FORMAT, "rig-graph");
    assert_eq!(RIGGRAPH_FORMAT_VERSION, 1);
    assert_eq!(RIGGRAPH_SUFFIX, ".riggraph.ron");
    assert!(RIGGRAPH_LAYOUT_SUFFIX.ends_with(".layout.ron"));
    assert!(
        !RIGGRAPH_LAYOUT_SUFFIX.ends_with(RIGGRAPH_SUFFIX),
        "the layout sidecar is not a registry file"
    );
    assert!(riggraph_migration_sources().is_empty(), "v1 has no migrator");
    let fingerprint = riggraph_schema_fingerprint();
    for needle in [
        "format_version",
        "mirror_of",
        "maintain_offset",
        "translate",
        "max_swing",
        "IkEffector",
        "Aim",
        "Clip",
        "TwoBone",
        "PerJoint",
        "pairs",
        "time",
    ] {
        assert!(
            fingerprint.contains(needle),
            "{needle} missing from {fingerprint}"
        );
    }
}

/// The full example of `docs/formats/riggraph-ron.md` loads and compiles against the skeleton the
/// page describes.
#[test]
fn loads_the_published_format_example() {
    let page = include_str!("../../../docs/formats/riggraph-ron.md");
    let start = page.find("```ron\n").map(|i| i + 7).expect("ron fence");
    let end = page[start..].find("\n```").map(|i| start + i).expect("fence end");
    let document = RigGraphDocument::from_ron_str(&page[start..end]).expect("the example loads");
    assert_eq!(document.chains.len(), 3);
    document
        .compile(&skeleton())
        .expect("the example compiles against the page's skeleton");
}

/// `riggraph_schema_fingerprint` documents the payload shape of every enum reachable from
/// `RigGraphDocument`. Unit enums are part of that set. A payload added to `ControlMode`,
/// `MirrorAxis`, `RigSolverKind` or `ControlShape` must change the string `check-formats` hashes.
#[test]
fn fingerprint_lists_every_enum_payload_shape() {
    let fingerprint = riggraph_schema_fingerprint();
    let parts: Vec<&str> = fingerprint.split(';').collect();
    assert!(
        parts.contains(&"0:unit,1:unit"),
        "ControlMode payload shapes missing from {fingerprint}"
    );
    assert_eq!(
        parts
            .iter()
            .filter(|part| **part == "0:unit,1:unit,2:unit")
            .count(),
        2,
        "MirrorAxis and RigSolverKind payload shapes missing from {fingerprint}"
    );
    assert!(
        parts.contains(&"0:unit,1:unit,2:unit,3:unit,4:unit"),
        "ControlShape payload shapes missing from {fingerprint}"
    );
}
