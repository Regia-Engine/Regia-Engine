// SPDX-License-Identifier: MPL-2.0
//! `handoff-route` v2 (ADR-16153): a host hand-off announcement or roster, read with its optional
//! relay route tail and written back in the canonical form.

use regia_net::handoff::{HANDOFF_ROUTE_FORMAT_VERSION, migrate_handoff_route_payload};

use super::{FuzzInput, FuzzTarget};

/// A roster with one relay successor: the bytes of the frozen `handoff-route/v2-roster.bin`.
const ROSTER: &[u8] = b"\
    \x4a\x01\x00\x00\x00\x01\x00\x00\x00\xdc\x05\x00\x00\xb8\x0b\x00\x00\x01\x01\x00\x00\x00\x04\xc0\
    \x00\x02\x01\x78\x1e\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\
    \x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x01\x02\x02\x02\x02\x02\x02\x02\x02\x02\x02\x02\
    \x02\x02\x02\x02\x02\x52\x02\x01\x01\x04\xc0\x00\x02\x01\x78\x1e\x00\x41\x42\x43\x32\x33\x34";

fn fixture() -> Vec<u8> {
    ROSTER.to_vec()
}

fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    migrate_handoff_route_payload(bytes).map_err(|err| err.to_string())
}

#[doc(hidden)]
pub fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "net.handoff_route",
        format: Some("handoff-route"),
        format_version: HANDOFF_ROUTE_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_is_the_frozen_roster() {
        let frozen = include_bytes!("../../tests/fixtures/format-corpus/handoff-route/v2-roster.bin");
        assert_eq!(ROSTER, frozen);
    }
}
