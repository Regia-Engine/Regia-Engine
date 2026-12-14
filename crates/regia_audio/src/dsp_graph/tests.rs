// SPDX-License-Identifier: MPL-2.0
//! `dsp-graph` v1 acceptance (spec 130 § 12 M1): the § 4 example parses, write→read→write is byte
//! identical, a newer version is refused with `dsp_graph_newer_format`, an unknown field is refused
//! and named (ADR-8553), and every § 9 validation error has a fixture of its own.

use super::*;

/// The example of spec 130 § 4, verbatim (comments included).
const SPEC_EXAMPLE: &str = r#"(
    format_version: 1,
    tick_hz: 60,                        // modulation write cap, 1..=240, default 60
    modulators: [
        (name: "wind", lfo: Some((shape: Sine, rate_hz: 0.11, phase: 0.0))),
        (name: "loud_world", bus_meter: Some((bus: "World", figure: PeakDb,
                                              attack_secs: 0.05, release_secs: 0.4))),
    ],
    modulations: [
        (target: BusFilterCutoff(bus: "Ambience"), from: "wind",
         amount: 2200.0,                        // Hz per unit of modulator
         curve: Some([(-1.0, 0.2), (1.0, 1.8)])),  // polyline over the modulator value; identity when absent
        (target: SendLevel(bus: "Sfx", send: "Reverb"), from: "loud_world", amount: 3.0),
    ],
    layout: (                            // canvas state, content (shared), not user state
        nodes: { "bus:World": (x: 40.0, y: 120.0), "mod:wind": (x: -260.0, y: 90.0) },
        notes: [((x: -80.0, y: -40.0), "underwater wind bed")],
        view: "chain",                   // chain | free
        patches: { "audio/rover": { "motor": (x: 60.0, y: 20.0) } },  // layer node positions per patch
    ),
)
"#;

/// The frozen corpus fixture (the `dsp_graph_ron` fuzz target reads the same file).
const CORPUS_V1: &str = include_str!("../../../regia_agent/tests/fixtures/format-corpus/dsp-graph/v1.ron");

/// A valid document with one modulator of each kind and one modulation per target kind; tests
/// break one thing in it at a time.
const BASE: &str = r#"(
    format_version: 1,
    modulators: [
        (name: "wind", lfo: Some((shape: Triangle, rate_hz: 1.0))),
        (name: "gusts", random: Some((rate_hz: 4.0, seed: 7))),
        (name: "loud", bus_meter: Some((bus: "World", figure: RmsDb))),
        (name: "rpm", patch_param: Some((patch: "audio/rover", parameter: "rpm"))),
        (name: "depth", game_param: Some((name: "water_depth"))),
        (name: "trim", constant: Some((value: 1.0))),
    ],
    modulations: [
        (target: BusVolume(bus: "Music"), from: "wind", amount: 1.0),
        (target: BusFilterCutoff(bus: "Ambience"), from: "gusts", amount: 300.0, curve: Some([(-1.0, 0.0), (1.0, 1.0)])),
        (target: SendLevel(bus: "World", send: "Reverb"), from: "loud", amount: 0.5),
        (target: PatchParameter(patch: "audio/rover", parameter: "load"), from: "rpm", amount: 0.1),
    ],
)
"#;

fn base_with(from: &str, to: &str) -> String {
    assert!(BASE.contains(from), "the base document has no {from:?}");
    BASE.replacen(from, to, 1)
}

/// The issue codes `from_ron` reports for `text`, which must read but break rules.
fn invalid_codes(text: &str) -> Vec<&'static str> {
    match AudioGraphDef::from_ron(text) {
        Err(DspGraphError::Invalid(issues)) => issues.iter().map(|i| i.code).collect(),
        other => panic!("expected an invalid document, got {other:?}\n{text}"),
    }
}

/// What `BASE` resolves against: Music, Ambience, World (sending to Reverb), Reverb, and the rover
/// patch with `rpm` and `load`.
fn base_targets() -> DspGraphTargets {
    let mut targets = DspGraphTargets::default();
    for bus in ["Music", "Ambience", "Reverb"] {
        targets.buses.insert(bus.into(), BTreeSet::new());
    }
    targets
        .buses
        .insert("World".into(), BTreeSet::from(["Reverb".to_owned()]));
    targets.patches.insert(
        "audio/rover".into(),
        BTreeSet::from(["rpm".to_owned(), "load".to_owned()]),
    );
    targets
}

#[test]
fn the_spec_example_parses_and_validates() {
    let def = AudioGraphDef::from_ron(SPEC_EXAMPLE).expect("the § 4 example reads");
    assert_eq!(def.format_version, 1);
    assert_eq!(def.tick_hz, 60);
    assert_eq!(def.modulators.len(), 2);
    assert_eq!(
        def.modulators[0].source(),
        Some(ModulatorSource::Lfo(LfoDef {
            shape: LfoShape::Sine,
            rate_hz: 0.11,
            phase: 0.0
        }))
    );
    let Some(ModulatorSource::BusMeter(meter)) = def.modulators[1].source() else {
        panic!("loud_world is a bus meter: {:?}", def.modulators[1]);
    };
    assert_eq!(meter.figure, MeterFigure::PeakDb);
    assert_eq!((meter.attack_secs, meter.release_secs), (0.05, 0.4));
    assert_eq!(
        def.modulations[0].target,
        DspTarget::BusFilterCutoff {
            bus: "Ambience".into()
        }
    );
    assert_eq!(
        def.modulations[0].curve.as_deref(),
        Some(&[(-1.0, 0.2), (1.0, 1.8)][..])
    );
    assert!(def.modulations.iter().all(|m| m.enabled));
    assert_eq!(
        def.modulations[1].target,
        DspTarget::SendLevel {
            bus: "Sfx".into(),
            send: "Reverb".into()
        }
    );
    assert_eq!(def.layout.view, DspGraphView::Chain);
    assert_eq!(def.layout.nodes["mod:wind"], LayoutPos { x: -260.0, y: 90.0 });
    assert_eq!(def.layout.notes[0].1, "underwater wind bed");
    assert_eq!(
        def.layout.patches["audio/rover"]["motor"],
        LayoutPos { x: 60.0, y: 20.0 }
    );
    assert!(def.validate().is_empty());
}

#[test]
fn write_read_write_is_byte_identical() {
    for (name, text) in [
        ("spec example", SPEC_EXAMPLE),
        ("corpus v1", CORPUS_V1),
        ("base", BASE),
    ] {
        let def = AudioGraphDef::from_ron(text).unwrap_or_else(|e| panic!("{name}: {e}"));
        let first = def.to_ron().unwrap_or_else(|e| panic!("{name}: {e}"));
        let again = AudioGraphDef::from_ron(&first).unwrap_or_else(|e| panic!("{name}: {e}\n{first}"));
        assert_eq!(again, def, "{name}: the written text reads back equal");
        let second = again.to_ron().unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(second, first, "{name}: write -> read -> write is byte identical");
        assert!(!first.contains('\r'), "{name}: LF line ends");
    }
    let empty = AudioGraphDef::default();
    let text = empty.to_ron().expect("writes");
    assert_eq!(AudioGraphDef::from_ron(&text).expect("reads"), empty);
}

#[test]
fn the_corpus_file_exercises_every_kind_and_target() {
    let def = AudioGraphDef::from_ron(CORPUS_V1).expect("the corpus file reads");
    let kinds: BTreeSet<&str> = def
        .modulators
        .iter()
        .map(|m| m.source().expect("one kind").kind())
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from([
            "constant",
            "lfo",
            "random",
            "bus_meter",
            "patch_param",
            "game_param"
        ])
    );
    let targets: BTreeSet<&str> = def
        .modulations
        .iter()
        .map(|m| match m.target {
            DspTarget::BusVolume { .. } => "bus_volume",
            DspTarget::BusFilterCutoff { .. } => "bus_filter_cutoff",
            DspTarget::SendLevel { .. } => "send_level",
            DspTarget::PatchParameter { .. } => "patch_parameter",
        })
        .collect();
    assert_eq!(targets.len(), 4);
    assert!(def.modulations.iter().any(|m| !m.enabled));
    assert_eq!(def.layout.view, DspGraphView::Free);
}

#[test]
fn defaults_fill_omitted_fields_and_enabled_is_written_only_when_false() {
    let def = AudioGraphDef::from_ron(BASE).expect("reads");
    assert_eq!(def.tick_hz, DEFAULT_TICK_HZ);
    let Some(ModulatorSource::Lfo(lfo)) = def.modulators[0].source() else {
        panic!("wind is an lfo");
    };
    assert_eq!(lfo.phase, 0.0);
    let Some(ModulatorSource::BusMeter(meter)) = def.modulators[2].source() else {
        panic!("loud is a bus meter");
    };
    assert_eq!(meter.attack_secs, DEFAULT_ATTACK_SECS);
    assert_eq!(meter.release_secs, DEFAULT_RELEASE_SECS);
    assert_eq!(def.layout, DspGraphLayout::default());
    let text = def.to_ron().expect("writes");
    assert!(
        !text.contains("enabled"),
        "an enabled modulation writes no flag:\n{text}"
    );
    assert!(text.contains("view: \"chain\""), "the view is a string:\n{text}");
    let mut off = def.clone();
    off.modulations[0].enabled = false;
    let text = off.to_ron().expect("writes");
    assert!(text.contains("enabled: false"), "{text}");
    assert_eq!(AudioGraphDef::from_ron(&text).expect("reads"), off);
}

#[test]
fn a_newer_version_is_refused_with_dsp_graph_newer_format() {
    let newer = SPEC_EXAMPLE.replacen("format_version: 1", "format_version: 2", 1);
    let err = AudioGraphDef::from_ron(&newer).expect_err("v2 is refused");
    assert_eq!(err.code(), codes::NEWER_FORMAT);
    assert_eq!(
        err,
        DspGraphError::NewerFormat {
            found: 2,
            supported: 1
        }
    );
    let message = err.to_string();
    assert!(
        message.contains("version 2") || message.contains("format_version 2"),
        "{message}"
    );
    // A newer file whose body no longer has the v1 shape still names its version (the peek runs first).
    for body in [
        r#"modulators: "nope""#,
        r#"graph: (nodes: [1, 2, 3]), modulations: {"a": 1}"#,
        r#"tick_hz: "fast", layout: [4]"#,
    ] {
        let text = format!("(\n    format_version: 7,\n    {body},\n)\n");
        let err = AudioGraphDef::parse_unchecked(&text).expect_err("v7 is refused");
        assert_eq!(err.code(), codes::NEWER_FORMAT, "{text}: {err}");
        assert!(err.to_string().contains('7'), "{err}");
    }
    assert_eq!(
        migrate_dsp_graph_ron(&newer)
            .expect_err("no migrator to the past")
            .code(),
        codes::NEWER_FORMAT
    );
}

#[test]
fn version_zero_and_a_missing_version_are_refused() {
    let zero = SPEC_EXAMPLE.replacen("format_version: 1", "format_version: 0", 1);
    let err = AudioGraphDef::from_ron(&zero).expect_err("v0 never existed");
    assert!(
        matches!(err, DspGraphError::UnsupportedVersion { found: 0, .. }),
        "{err:?}"
    );
    assert_eq!(err.code(), codes::PARSE_FAILED);
    let missing = SPEC_EXAMPLE.replacen("format_version: 1,", "", 1);
    let err = AudioGraphDef::from_ron(&missing).expect_err("the version is required");
    assert_eq!(err.code(), codes::PARSE_FAILED);
    assert!(err.to_string().contains("format_version"), "{err}");
}

#[test]
fn migrate_returns_a_current_file_unchanged() {
    assert_eq!(migrate_dsp_graph_ron(CORPUS_V1).expect("current"), CORPUS_V1);
    assert!(dsp_graph_migration_sources().is_empty());
}

#[test]
fn an_unknown_field_is_refused_and_named() {
    let cases = [
        // (where, text with an extra field, the field)
        (
            "top level",
            base_with("format_version: 1,", "format_version: 1,\n    tempo: 3,"),
            "tempo",
        ),
        (
            "modulator",
            base_with("(name: \"trim\",", "(name: \"trim\", colour: \"red\","),
            "colour",
        ),
        (
            "lfo",
            base_with("shape: Triangle,", "shape: Triangle, depth: 0.5,"),
            "depth",
        ),
        (
            "bus meter",
            base_with("figure: RmsDb", "figure: RmsDb, hold_secs: 1.0"),
            "hold_secs",
        ),
        (
            "modulation",
            base_with(
                "from: \"wind\", amount: 1.0",
                "from: \"wind\", amount: 1.0, bias: 2.0",
            ),
            "bias",
        ),
        (
            "target",
            base_with("BusVolume(bus: \"Music\")", "BusVolume(bus: \"Music\", lane: 2)"),
            "lane",
        ),
        (
            "layout",
            BASE.replacen("\n)\n", "\n    layout: (zoom: 2.0),\n)\n", 1),
            "zoom",
        ),
        (
            "layout position",
            BASE.replacen(
                "\n)\n",
                "\n    layout: (nodes: { \"a\": (x: 1.0, y: 2.0, z: 3.0) }),\n)\n",
                1,
            ),
            "z",
        ),
    ];
    for (place, text, field) in cases {
        let err = AudioGraphDef::from_ron(&text).expect_err(place);
        assert_eq!(err.code(), codes::PARSE_FAILED, "{place}: {err}");
        let DspGraphError::UnknownField { field: named, .. } = &err else {
            panic!("{place}: expected an unknown-field error, got {err:?}");
        };
        assert_eq!(named, field, "{place}");
        assert!(err.to_string().contains(&format!("`{field}`")), "{place}: {err}");
    }
}

#[test]
fn a_target_with_no_live_handle_is_dsp_param_not_live() {
    let text = base_with("BusVolume(bus: \"Music\")", "ReverbFeedback(bus: \"Music\")");
    let err = AudioGraphDef::from_ron(&text).expect_err("not a live target");
    assert_eq!(err.code(), codes::PARAM_NOT_LIVE, "{err}");
    assert!(err.to_string().contains("ReverbFeedback"), "{err}");
    // Another unknown variant (an LFO shape) is a plain parse failure.
    let text = base_with("shape: Triangle", "shape: Wobble");
    assert_eq!(
        AudioGraphDef::from_ron(&text).expect_err("no such shape").code(),
        codes::PARSE_FAILED
    );
    let text = BASE.replacen("\n)\n", "\n    layout: (view: \"grid\"),\n)\n", 1);
    assert_eq!(
        AudioGraphDef::from_ron(&text).expect_err("no such view").code(),
        codes::PARSE_FAILED
    );
}

#[test]
fn the_base_document_is_valid_against_its_targets() {
    let def = AudioGraphDef::from_ron(BASE).expect("reads");
    assert_eq!(def.validate_targets(&base_targets()), Vec::new());
}

/// Spec 130 § 9, one fixture per document-only rule: each breaks exactly one thing.
#[test]
fn every_document_rule_has_its_code() {
    let long = "n".repeat(MAX_NAME_BYTES + 1);
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "blank name",
            base_with("name: \"trim\"", "name: \"  \""),
            codes::BAD_NAME,
        ),
        (
            "long name",
            base_with("name: \"trim\"", &format!("name: \"{long}\"")),
            codes::BAD_NAME,
        ),
        (
            "control character",
            base_with("name: \"trim\"", "name: \"tr\\u{7}im\""),
            codes::BAD_NAME,
        ),
        (
            "duplicate name",
            base_with("name: \"trim\"", "name: \"wind\""),
            codes::BAD_NAME,
        ),
        (
            "blank game param",
            base_with("name: \"water_depth\"", "name: \"\""),
            codes::BAD_NAME,
        ),
        (
            "blank meter bus",
            base_with("bus: \"World\", figure", "bus: \"\", figure"),
            codes::BAD_NAME,
        ),
        (
            "blank target bus",
            base_with("BusVolume(bus: \"Music\")", "BusVolume(bus: \"\")"),
            codes::BAD_NAME,
        ),
        (
            "tick_hz 0",
            base_with("format_version: 1,", "format_version: 1,\n    tick_hz: 0,"),
            codes::BAD_VALUE,
        ),
        (
            "tick_hz 241",
            base_with("format_version: 1,", "format_version: 1,\n    tick_hz: 241,"),
            codes::BAD_VALUE,
        ),
        (
            "lfo rate 0",
            base_with("rate_hz: 1.0", "rate_hz: 0.0"),
            codes::BAD_VALUE,
        ),
        (
            "lfo rate 21",
            base_with("rate_hz: 1.0", "rate_hz: 21.0"),
            codes::BAD_VALUE,
        ),
        (
            "lfo phase",
            base_with("rate_hz: 1.0", "rate_hz: 1.0, phase: 1.5"),
            codes::BAD_VALUE,
        ),
        (
            "random rate",
            base_with("rate_hz: 4.0", "rate_hz: -4.0"),
            codes::BAD_VALUE,
        ),
        (
            "attack",
            base_with("figure: RmsDb", "figure: RmsDb, attack_secs: 6.0"),
            codes::BAD_VALUE,
        ),
        (
            "release",
            base_with("figure: RmsDb", "figure: RmsDb, release_secs: -0.1"),
            codes::BAD_VALUE,
        ),
        (
            "constant NaN",
            base_with("value: 1.0", "value: NaN"),
            codes::BAD_VALUE,
        ),
        (
            "amount inf",
            base_with("amount: 0.5", "amount: inf"),
            codes::BAD_VALUE,
        ),
        (
            "no kind",
            base_with(
                "(name: \"trim\", constant: Some((value: 1.0)))",
                "(name: \"trim\")",
            ),
            codes::BAD_VALUE,
        ),
        (
            "two kinds",
            base_with(
                "constant: Some((value: 1.0))",
                "constant: Some((value: 1.0)), game_param: Some((name: \"x\"))",
            ),
            codes::BAD_VALUE,
        ),
        (
            "one-point curve",
            base_with(
                "curve: Some([(-1.0, 0.0), (1.0, 1.0)])",
                "curve: Some([(0.0, 1.0)])",
            ),
            codes::BAD_VALUE,
        ),
        (
            "curve NaN",
            base_with("(1.0, 1.0)])", "(1.0, NaN)])"),
            codes::BAD_VALUE,
        ),
        (
            "layout position",
            BASE.replacen(
                "\n)\n",
                "\n    layout: (notes: [((x: inf, y: 0.0), \"far\")]),\n)\n",
                1,
            ),
            codes::BAD_VALUE,
        ),
        (
            "unknown modulator",
            base_with("from: \"wind\"", "from: \"breeze\""),
            codes::UNKNOWN_MODULATOR,
        ),
        (
            "curve not sorted",
            base_with("(-1.0, 0.0), (1.0, 1.0)", "(1.0, 0.0), (-1.0, 1.0)"),
            codes::CURVE_NOT_SORTED,
        ),
        (
            "curve repeated x",
            base_with("(-1.0, 0.0), (1.0, 1.0)", "(0.5, 0.0), (0.5, 1.0)"),
            codes::CURVE_NOT_SORTED,
        ),
    ];
    for (rule, text, code) in cases {
        let found = invalid_codes(&text);
        assert_eq!(found, vec![code], "{rule}");
        let def = AudioGraphDef::parse_unchecked(&text).unwrap_or_else(|e| panic!("{rule}: {e}"));
        assert_eq!(
            def.validate().len(),
            1,
            "{rule}: parse_unchecked keeps the broken document for repair"
        );
    }
}

#[test]
fn the_caps_have_their_codes() {
    let mut def = AudioGraphDef::from_ron(BASE).expect("reads");
    while def.modulators.len() <= MAX_MODULATORS {
        let name = format!("c{}", def.modulators.len());
        def.modulators.push(ModulatorDef::new(
            name,
            ModulatorSource::Constant(ConstantDef { value: 0.0 }),
        ));
    }
    let text = def.to_ron().expect("writes");
    assert_eq!(invalid_codes(&text), vec![codes::TOO_MANY_MODULATORS]);

    let mut def = AudioGraphDef::from_ron(BASE).expect("reads");
    while def.modulations.len() <= MAX_MODULATIONS {
        def.modulations.push(ModulationDef::new(
            DspTarget::BusVolume { bus: "Music".into() },
            "trim",
            0.0,
        ));
    }
    let text = def.to_ron().expect("writes");
    assert_eq!(invalid_codes(&text), vec![codes::TOO_MANY_MODULATIONS]);

    // Exactly at the caps is fine.
    def.modulations.truncate(MAX_MODULATIONS);
    assert!(def.validate().is_empty());
}

/// Spec 130 § 9, one fixture per rule that needs the bus tree and the patch set.
#[test]
fn every_target_rule_has_its_code() {
    let cases = [
        (
            "unknown bus",
            base_with("BusVolume(bus: \"Music\")", "BusVolume(bus: \"Moosic\")"),
            codes::UNKNOWN_BUS,
        ),
        (
            "unknown meter bus",
            base_with("bus: \"World\", figure", "bus: \"Wrld\", figure"),
            codes::UNKNOWN_BUS,
        ),
        (
            "unknown send",
            base_with("send: \"Reverb\"", "send: \"Delay\""),
            codes::UNKNOWN_SEND,
        ),
        (
            "unknown patch",
            base_with(
                "PatchParameter(patch: \"audio/rover\"",
                "PatchParameter(patch: \"audio/plane\"",
            ),
            codes::UNKNOWN_PATCH,
        ),
        (
            "unknown source patch",
            base_with(
                "(patch: \"audio/rover\", parameter: \"rpm\")",
                "(patch: \"audio/x\", parameter: \"rpm\")",
            ),
            codes::UNKNOWN_PATCH,
        ),
        (
            "unknown param",
            base_with("parameter: \"load\"", "parameter: \"boost\""),
            codes::UNKNOWN_PARAM,
        ),
    ];
    let targets = base_targets();
    for (rule, text, code) in cases {
        let def =
            AudioGraphDef::from_ron(&text).unwrap_or_else(|e| panic!("{rule}: the document rules pass: {e}"));
        let issues = def.validate_targets(&targets);
        assert_eq!(
            issues.iter().map(|i| i.code).collect::<Vec<_>>(),
            vec![code],
            "{rule}: {issues:?}"
        );
        assert!(
            issues[0].target.is_some() || issues[0].modulator.is_some(),
            "{rule}: the issue names what it is about"
        );
    }
}

#[test]
fn validation_reports_every_issue_at_once() {
    let text = base_with("from: \"wind\"", "from: \"breeze\"")
        .replacen("rate_hz: 4.0", "rate_hz: 40.0", 1)
        .replacen("name: \"trim\"", "name: \"\"", 1);
    let mut found = invalid_codes(&text);
    found.sort_unstable();
    assert_eq!(
        found,
        vec![codes::BAD_NAME, codes::BAD_VALUE, codes::UNKNOWN_MODULATOR]
    );
    let def = AudioGraphDef::parse_unchecked(&text).expect("reads");
    let unknown = def
        .validate()
        .into_iter()
        .find(|i| i.code == codes::UNKNOWN_MODULATOR)
        .expect("the unknown source is reported");
    assert_eq!(unknown.modulator.as_deref(), Some("breeze"));
    assert_eq!(unknown.target.as_deref(), Some("bus_volume(Music)"));
}

#[test]
fn targets_come_from_the_bus_tree_and_patch_files() {
    let layout = crate::BusLayout::default_tree();
    let mut targets = DspGraphTargets::from_bus_layout(&layout);
    assert!(targets.buses.contains_key("Master"));
    assert!(targets.buses.contains_key("Reverb"), "send buses are targets too");
    assert!(targets.buses["World"].contains("Reverb"), "World sends to Reverb");
    let patch = crate::AudioPatchDef {
        version: crate::PATCH_VERSION,
        name: "rover".into(),
        bus: None,
        parameters: vec![
            crate::PatchParamDef {
                name: "rpm".into(),
                ..Default::default()
            },
            crate::PatchParamDef {
                name: "load".into(),
                ..Default::default()
            },
        ],
        layers: Vec::new(),
    };
    targets.add_patch("audio/rover", &patch);
    let def = AudioGraphDef::from_ron(BASE).expect("reads");
    assert_eq!(def.validate_targets(&targets), Vec::new());
}

#[test]
fn oversized_text_is_refused_before_parsing() {
    let text = format!("{}{}", BASE, " ".repeat(MAX_DSP_GRAPH_TEXT_BYTES));
    let err = AudioGraphDef::from_ron(&text).expect_err("too large");
    assert!(matches!(err, DspGraphError::TextTooLarge { .. }), "{err:?}");
    assert_eq!(err.code(), codes::PARSE_FAILED);
}

/// Spec 130 caps a modulator name at 64 bytes with no control character (`char::is_control`,
/// Unicode Cc, which includes the C1 block). The published JSON schema must describe that
/// rule: `maxLength` counts characters, and the pattern excludes only C0 and DEL.
#[test]
fn the_name_schema_matches_the_readers_byte_and_control_rules() {
    let c1 = base_with("name: \"trim\"", "name: \"a\u{0085}b\"");
    assert_eq!(invalid_codes(&c1), vec![codes::BAD_NAME]);
    // 17 emoji are 17 characters and 68 UTF-8 bytes, so a character cap of 64 would allow them.
    let wide = "\u{1F600}".repeat(17);
    assert_eq!(wide.chars().count(), 17);
    assert!(wide.len() > MAX_NAME_BYTES);
    let overlong = base_with("name: \"trim\"", &format!("name: \"{wide}\""));
    assert_eq!(invalid_codes(&overlong), vec![codes::BAD_NAME]);

    let doc = include_str!("../../../../docs/formats/audio-graph-ron.md");
    let json = doc
        .split("```json")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("audio-graph-ron.md has a JSON schema");
    let name_obj = json
        .split("\"name\": {")
        .nth(1)
        .and_then(|rest| rest.split("},").next())
        .expect("the schema has a name definition");
    let pattern = name_obj
        .split("\"pattern\":")
        .nth(1)
        .expect("the name definition has a pattern");
    assert!(
        pattern.contains("\\u0080") || pattern.contains("\\u0000-\\u009f"),
        "the name pattern does not exclude C1 controls (U+0080..=U+009F), which the reader rejects: {name_obj}"
    );
    assert!(
        !name_obj.contains("\"maxLength\""),
        "the name definition must not use maxLength (characters) for a UTF-8 byte cap: {name_obj}"
    );
    assert!(
        name_obj.contains("byte"),
        "the name definition must state the UTF-8 byte cap ({MAX_NAME_BYTES}): {name_obj}"
    );
}

/// Spec 12 § 4a says `dsp-graph` is built. Spec 130 § 4 still marks the same row proposed and
/// cites `docs/formats/proposed-formats.ron`, which no longer lists it.
#[test]
fn spec_130_marks_dsp_graph_built() {
    let spec = include_str!("../../../../docs/specs/130-audio-dsp-graph.md");
    let row = spec
        .lines()
        .find(|line| line.contains("`dsp-graph` (`config/audio_graph.ron`)"))
        .expect("spec 130 § 4 has the dsp-graph format row");
    assert!(
        row.contains("built"),
        "spec 130 still says the format is proposed (spec 12 says built, and the proposed register no longer has the row): {row}"
    );
}

#[test]
fn the_fingerprint_lists_every_struct_and_enum() {
    let fingerprint = dsp_graph_schema_fingerprint();
    // The string `cargo xtask check-formats` hashes (BLAKE3) into `docs/formats/format-hashes.ron`.
    eprintln!("dsp-graph fingerprint: {fingerprint}");
    for word in [
        "tick_hz",
        "modulators",
        "bus_meter",
        "game_param",
        "attack_secs",
        "seed",
        "enabled",
        "curve",
        "patches",
        "Sine",
        "PeakDb",
        "BusFilterCutoff",
        "view:chain",
        "{patch,parameter}",
    ] {
        assert!(fingerprint.contains(word), "{word} missing from {fingerprint}");
    }
}
