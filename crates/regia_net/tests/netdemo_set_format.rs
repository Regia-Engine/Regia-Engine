// SPDX-License-Identifier: MPL-2.0
//! `.netdemoset.ron` v1 (`netdemo-set`, spec 103 § 15.2, ADR-10868): the cross-level demo container, frozen in
//! format batch 3. The player that plays a set is not implemented yet; these tests hold the file shape.

use regia_net::recorder::demo_set::{
    MAX_NETDEMO_SET_BYTES, MAX_NETDEMO_SET_SEGMENTS, NETDEMO_SET_FORMAT, NETDEMO_SET_FORMAT_VERSION,
    NETDEMO_SET_SUFFIX, NetDemoSegment, NetDemoSet, check_netdemo_set_ron, fixture_netdemo_set,
    netdemo_set_migration_sources, netdemo_set_schema_fingerprint,
};

fn segment(file: &str, level: &str, first: u32, last: u32) -> NetDemoSegment {
    NetDemoSegment {
        file: file.to_string(),
        level: level.to_string(),
        first_tick: first,
        last_tick: last,
        header_crc: 7,
    }
}

fn set_of(segments: Vec<NetDemoSegment>) -> NetDemoSet {
    NetDemoSet {
        format_version: NETDEMO_SET_FORMAT_VERSION,
        segments,
    }
}

/// The code of the error `text` gives, with its message.
fn refused(text: &str) -> (String, String) {
    let err = NetDemoSet::from_ron_str(text).expect_err("refused");
    (err.code().to_string(), err.to_string())
}

#[test]
fn the_registry_names_are_frozen() {
    assert_eq!(NETDEMO_SET_FORMAT, "netdemo-set");
    assert_eq!(NETDEMO_SET_SUFFIX, ".netdemoset.ron");
    assert_eq!(NETDEMO_SET_FORMAT_VERSION, 1);
    assert!(
        netdemo_set_migration_sources().is_empty(),
        "v1 is the first version"
    );
    let fingerprint = netdemo_set_schema_fingerprint();
    for field in [
        "format_version",
        "segments",
        "file",
        "level",
        "first_tick",
        "last_tick",
        "header_crc",
    ] {
        assert!(fingerprint.contains(field), "{field} in {fingerprint}");
    }
}

#[test]
fn the_fixture_round_trips_byte_identical() {
    let text = fixture_netdemo_set();
    let set = NetDemoSet::from_ron_str(&text).expect("the fixture loads");
    assert_eq!(set.segments.len(), 2);
    assert_eq!(set.segments[0].level, "levels/harbor");
    assert_eq!(
        set.to_ron_string().expect("writes"),
        text,
        "an unchanged set re-saves byte for byte"
    );
    let again = NetDemoSet::from_ron_str(&set.to_ron_string().expect("writes")).expect("reloads");
    assert_eq!(again, set);
    assert!(!text.contains('\r'), "LF line ends");
}

#[test]
fn an_unknown_field_is_refused_at_the_top_and_in_a_segment() {
    let text = fixture_netdemo_set();
    let top = text.replacen("segments:", "label: \"x\",\n    segments:", 1);
    let (code, message) = refused(&top);
    assert_eq!(code, "netdemo_set_parse", "{message}");
    assert!(message.contains("label"), "{message}");
    let inner = text.replacen("header_crc:", "view: 2,\n            header_crc:", 1);
    let (code, message) = refused(&inner);
    assert_eq!(code, "netdemo_set_parse", "{message}");
    assert!(message.contains("view"), "{message}");
}

#[test]
fn a_newer_or_older_version_is_refused_by_name() {
    let text = fixture_netdemo_set();
    let v2 = text.replacen("format_version: 1", "format_version: 2", 1);
    assert_ne!(v2, text);
    let (code, message) = refused(&v2);
    assert_eq!(code, "netdemo_set_version");
    assert!(message.contains("format version 2"), "{message}");
    // The version is read before the typed parse: a v2 body that no longer parses still names its version.
    let (code, message) = refused("(format_version: 2, segments: \"a new shape\", extra: [])");
    assert_eq!(code, "netdemo_set_version");
    assert!(message.contains("format version 2"), "{message}");
    let (code, _) = refused(&text.replacen("format_version: 1", "format_version: 0", 1));
    assert_eq!(code, "netdemo_set_version");
    let (code, _) = refused("(segments: [])");
    assert_eq!(code, "netdemo_set_version", "no version");
}

#[test]
fn upgrade_project_check_takes_v1_and_has_no_migrator_from_v2() {
    let text = fixture_netdemo_set();
    assert_eq!(check_netdemo_set_ron(&text, 1), Ok(()));
    let err = check_netdemo_set_ron(&text, 2).expect_err("v2");
    assert!(err.contains("no migrator from netdemoset.ron v2"), "{err}");
    let err = check_netdemo_set_ron("(format_version: 1, segments: [])", 1).expect_err("empty");
    assert!(err.starts_with("netdemo_set_invalid"), "{err}");
}

#[test]
fn segment_rules_are_checked() {
    let ok = set_of(vec![segment("a/b.netdemo", "l", 3, 3)]);
    assert_eq!(ok.validate(), Ok(()), "first == last is one tick");
    for (bad, why) in [
        (set_of(Vec::new()), "no segment"),
        (
            set_of(vec![segment("../b.netdemo", "l", 0, 1)]),
            "leaves the folder",
        ),
        (set_of(vec![segment("a/./b.netdemo", "l", 0, 1)]), "a `.` part"),
        (set_of(vec![segment("a//b.netdemo", "l", 0, 1)]), "an empty part"),
        (set_of(vec![segment("/abs/b.netdemo", "l", 0, 1)]), "absolute"),
        (set_of(vec![segment("C:/b.netdemo", "l", 0, 1)]), "a drive"),
        (set_of(vec![segment("a\\b.netdemo", "l", 0, 1)]), "a backslash"),
        (
            set_of(vec![segment("a/b.netcapture", "l", 0, 1)]),
            "not a .netdemo",
        ),
        (set_of(vec![segment(".netdemo", "l", 0, 1)]), "no file name"),
        (set_of(vec![segment("", "l", 0, 1)]), "empty path"),
        (set_of(vec![segment("b.netdemo", "", 0, 1)]), "empty level"),
        (set_of(vec![segment("b.netdemo", "l", 2, 1)]), "first after last"),
        (
            set_of(vec![
                segment("b.netdemo", "l", 0, 1),
                segment("b.netdemo", "m", 2, 3),
            ]),
            "a file twice",
        ),
        (
            set_of(vec![segment("b.netdemo", &"x".repeat(4097), 0, 1)]),
            "a long level",
        ),
    ] {
        let err = bad.validate().expect_err(why);
        assert_eq!(err.code(), "netdemo_set_invalid", "{why}: {err}");
        // The loader runs the same checks.
        let text = bad.to_ron_string().expect("writes");
        assert_eq!(refused(&text).0, "netdemo_set_invalid", "{why}");
    }
    let many = set_of(
        (0..=MAX_NETDEMO_SET_SEGMENTS)
            .map(|i| segment(&format!("s{i}.netdemo"), "l", 0, 0))
            .collect(),
    );
    assert_eq!(
        many.validate().expect_err("too many").code(),
        "netdemo_set_invalid"
    );
}

#[test]
fn an_oversize_text_is_refused_before_parsing() {
    let text = format!(
        "(format_version: 1, segments: []){}",
        " ".repeat(MAX_NETDEMO_SET_BYTES)
    );
    let (code, message) = refused(&text);
    assert_eq!(code, "netdemo_set_invalid");
    assert!(message.contains("limit"), "{message}");
}

#[test]
fn hostile_text_never_panics() {
    let text = fixture_netdemo_set();
    // Every prefix of the fixture gives an error or a set, never a panic.
    for end in (0..text.len()).filter(|i| text.is_char_boundary(*i)) {
        let _ = NetDemoSet::from_ron_str(&text[..end]);
    }
    for bad in [
        "",
        "(",
        "[]",
        "format_version: 1",
        "(format_version: -1)",
        "(format_version: 99999999999)",
    ] {
        assert!(NetDemoSet::from_ron_str(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_corpus_file_is_the_fixture() {
    let corpus = include_str!("../../regia_agent/tests/fixtures/format-corpus/netdemo-set/v1.ron");
    assert_eq!(
        corpus,
        fixture_netdemo_set(),
        "the frozen corpus copy is the registry fixture"
    );
}
