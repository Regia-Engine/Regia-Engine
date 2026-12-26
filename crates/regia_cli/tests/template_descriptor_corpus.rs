// SPDX-License-Identifier: MPL-2.0
//! `template.ron` against the old-bytes corpus (ADR-2743): `template-descriptor` in
//! `crates/regia_agent/tests/fixtures/format-corpus/`. `regia_templates` is not a dependency of the fuzz-target
//! registry (`COVERED_ELSEWHERE`), so the four checks run here.

#[path = "../../regia_agent/tests/format_corpus_support/mod.rs"]
mod format_corpus_support;

use regia_templates::{
    TEMPLATE_DESCRIPTOR_FORMAT, TEMPLATE_DESCRIPTOR_FORMAT_VERSION, parse_template_descriptor,
    write_template_descriptor,
};

/// Parses a descriptor and writes it back in this build's form.
fn descriptor(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let d = parse_template_descriptor(text).map_err(|e| e.to_string())?;
    write_template_descriptor(&d)
        .map(String::into_bytes)
        .map_err(|e| e.to_string())
}

#[test]
fn bless_missing_current_fixtures() {
    if !format_corpus_support::blessing() {
        return;
    }
    let first_person =
        regia_templates::descriptor("first_person").and_then(|d| write_template_descriptor(d).ok());
    if let Some(text) = first_person {
        format_corpus_support::bless_current(
            TEMPLATE_DESCRIPTOR_FORMAT,
            TEMPLATE_DESCRIPTOR_FORMAT_VERSION,
            "ron",
            text.as_bytes(),
            "the first_person descriptor as this build writes it",
        );
    }
}

#[test]
fn every_template_descriptor_fixture_loads_round_trips_and_refuses_the_future() {
    let problems = format_corpus_support::check_format(
        TEMPLATE_DESCRIPTOR_FORMAT,
        TEMPLATE_DESCRIPTOR_FORMAT_VERSION,
        &descriptor,
    );
    assert!(problems.is_empty(), "{problems:#?}");
}
