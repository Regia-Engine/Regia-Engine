// SPDX-License-Identifier: MPL-2.0
//! The compressed game payload's decoder (`docs/formats/compressed-payload.md`, ADR-16964):
//! `net.compressed_payload`. The loader decodes a frame under a limit, as a client does, and
//! compresses the result again, so the round-trip property holds on every mutated input that loads.

use regia_net::{COMPRESSED_PAYLOAD_VERSION, compress_payload, decompress_payload};

use super::{FuzzInput, FuzzTarget};

/// The largest message the loader accepts, bytes. Hostile lengths past it are refused before the
/// decoder allocates.
const MAX_BYTES: usize = 256 * 1024;

/// A frame of a message that shrinks: a run of small records.
fn fixture() -> Vec<u8> {
    let raw: Vec<u8> = (0..200u32)
        .flat_map(|i| [i as u8, 0x07, (i % 5) as u8, 0, (i % 3) as u8, 0xff])
        .collect();
    // The target's own test checks that the fixed fixture shrinks.
    compress_payload(&raw).unwrap_or_default()
}

/// Decodes and compresses again. A frame that does not decode is a rejection, and so is one whose
/// message a sender would have sent uncompressed.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let raw = decompress_payload(bytes, MAX_BYTES).map_err(|e| e.to_string())?;
    if raw.len() > MAX_BYTES {
        return Err("decoded past the limit".into());
    }
    compress_payload(&raw).ok_or_else(|| "the message does not shrink".to_owned())
}

/// The compressed payload target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "net.compressed_payload",
        format: Some("compressed-payload"),
        format_version: u32::from(COMPRESSED_PAYLOAD_VERSION),
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_is_canonical_and_truncations_are_refused() {
        let bytes = fixture();
        assert!(!bytes.is_empty());
        assert_eq!(load(&bytes), Ok(bytes.clone()));
        for cut in 0..bytes.len() {
            assert!(load(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        // Declares 4 GiB in front of the same stream.
        let mut lie = vec![0xff, 0xff, 0xff, 0xff, 0x0f];
        lie.extend_from_slice(&bytes);
        assert!(load(&lie).is_err());
    }
}
