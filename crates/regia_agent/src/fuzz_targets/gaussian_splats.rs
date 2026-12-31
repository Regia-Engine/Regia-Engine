// SPDX-License-Identifier: MPL-2.0
//! Bounded cooked Gaussian capture decoding and canonical round trips.
use super::{FuzzInput, FuzzTarget};
use regia_asset::gaussian_splats::{GaussianSplat, SPLAT_FORMAT_VERSION, SplatAsset};
fn fixture() -> Vec<u8> {
    SplatAsset::new(0, vec![GaussianSplat::default()])
        .and_then(|a| a.encode())
        .unwrap_or_default()
}
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    SplatAsset::decode(bytes)
        .and_then(|a| a.encode())
        .map_err(|e| e.to_string())
}
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "gaussian_splat_parse",
        format: Some("gaussian-splat"),
        format_version: SPLAT_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}
