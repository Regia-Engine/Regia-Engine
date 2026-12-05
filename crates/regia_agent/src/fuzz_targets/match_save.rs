// SPDX-License-Identifier: MPL-2.0
//! The match-save container (`.matchsave` v1, ADR-10372). The fixture is the hand-written corpus
//! file, not a dump of `MatchSaveWriter`. The loader checks the container and writes it back.

use regia_net::match_save::MatchSaveReader;

use super::{FuzzInput, FuzzTarget};

/// The v1 corpus fixture.
fn fixture() -> Vec<u8> {
    include_bytes!("../../tests/fixtures/format-corpus/match-save/v1.matchsave").to_vec()
}

/// Read and rewrite. Every refusal is an `Err` with the reader's text, never a panic.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let reader = MatchSaveReader::read_bytes(bytes).map_err(|error| error.to_string())?;
    reader.to_writer().to_bytes().map_err(|error| error.to_string())
}

/// The match-save target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "match_save",
        format: Some("match-save"),
        format_version: 1,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}
