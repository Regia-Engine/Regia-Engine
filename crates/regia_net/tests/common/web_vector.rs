// SPDX-License-Identifier: MPL-2.0
//! The cross-target sealed-record vector of `web_net_crypto_fail_closed` (spec 141 § 7): records
//! sealed by the fixture link with fixed keys, and their BLAKE3 digest. Shared by
//! `tests/web_net.rs` (native) and `examples/web_net_browser.rs` (wasm32 in a browser), so both
//! sides compute it with the same code.

use regia_net::crypto::{SealedKind, fixture_link_pair};

/// Records sealed by the fixture link with fixed keys, alternating client and server.
pub fn records() -> Vec<Vec<u8>> {
    let Some((mut client, mut server)) = fixture_link_pair(&[0x5A; 32], 0x1234_5678).ok() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in 0..8u8 {
        out.extend(client.seal(SealedKind::Payload, &[i; 40]).ok());
        out.extend(
            server
                .seal(SealedKind::Payload, &vec![i ^ 0xFF; 7 * usize::from(i)])
                .ok(),
        );
    }
    out
}

/// BLAKE3 over each record's little-endian `u32` length and bytes, as lowercase hex.
pub fn digest(records: &[Vec<u8>]) -> String {
    let mut hasher = blake3::Hasher::new();
    for r in records {
        hasher.update(&(r.len() as u32).to_le_bytes());
        hasher.update(r);
    }
    hasher.finalize().to_hex().to_string()
}
