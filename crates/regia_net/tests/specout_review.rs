// SPDX-License-Identifier: MPL-2.0
//! Regressions of ADR-10868's frozen recorder shapes.
#![cfg(feature = "ecs")]

#[test]
fn reviewed_format_hash_rows_match_the_live_fingerprints() {
    use regia_net::recorder::demo_set::{NETDEMO_SET_FORMAT_VERSION, netdemo_set_schema_fingerprint};
    use regia_net::recorder::format::{NETDEMO_FORMAT_VERSION, netdemo_schema_fingerprint};

    #[derive(serde::Deserialize)]
    struct Table {
        formats: std::collections::BTreeMap<String, Row>,
    }

    #[derive(serde::Deserialize)]
    struct Row {
        version: u32,
        hash: String,
    }

    let table: Table = ron::from_str(include_str!("../../../docs/formats/format-hashes.ron"))
        .expect("committed format registry");
    for (name, version, fingerprint) in [
        ("netdemo", NETDEMO_FORMAT_VERSION, netdemo_schema_fingerprint()),
        (
            "netdemo-set",
            NETDEMO_SET_FORMAT_VERSION,
            netdemo_set_schema_fingerprint(),
        ),
    ] {
        let row = table.formats.get(name).expect("reviewed format row");
        assert_eq!(row.version, version, "{name} version");
        assert_eq!(
            row.hash,
            blake3::hash(fingerprint.as_bytes()).to_hex().as_str(),
            "{name} fingerprint hash"
        );
    }
}

#[test]
fn a_directory_named_netdemo_is_not_an_empty_recording_basename() {
    use regia_net::recorder::demo_set::{NetDemoSet, fixture_netdemo_set};

    // Spec 103 § 15.2 forbids empty, dot, dot-dot and drive path components. This directory is none
    // of those; the final component still has a nonempty basename before the .netdemo suffix.
    let mut set = NetDemoSet::from_ron_str(&fixture_netdemo_set()).expect("valid set fixture");
    set.segments[0].file = ".netdemo/harbor.netdemo".to_string();
    let text = set.to_ron_string().expect("serialize the path");
    let loaded = NetDemoSet::from_ron_str(&text)
        .expect("a directory named .netdemo is allowed when the recording has a basename");
    assert_eq!(loaded, set);
}

#[test]
fn empty_recording_basenames_are_refused_at_every_directory_depth() {
    use regia_net::recorder::demo_set::{NetDemoSet, fixture_netdemo_set};

    for file in [".netdemo", "recordings/.netdemo", ".netdemo/.netdemo"] {
        let mut set = NetDemoSet::from_ron_str(&fixture_netdemo_set()).expect("valid fixture");
        set.segments[0].file = file.to_string();
        let text = set.to_ron_string().expect("serialize");
        let error = NetDemoSet::from_ron_str(&text).expect_err("final basename is empty");
        assert_eq!(error.code(), "netdemo_set_invalid", "{file}: {error}");
    }
}
