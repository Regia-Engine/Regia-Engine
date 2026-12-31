// SPDX-License-Identifier: MPL-2.0
//! The `webvg-pack` target (ADR-15788, `docs/specs/147-web-virtual-geometry.md` § 3): a cooked
//! streamed meshlet page pack (`.vgpack`, magic `VGPK`, version 1). Decodes the pack, verifies
//! every page and BLAKE3 checksum, reconstructs the [`regia_render::MeshletMesh`], and re-encodes
//! deterministically.

use regia_render::visbuffer::{
    WEBVG_PACK_FORMAT_NAME, WEBVG_PACK_FORMAT_VERSION, canonical_webvg_pack_fixture, decode_webvg_pack,
    encode_decoded_webvg_pack,
};

use super::{FuzzInput, FuzzTarget};

fn fixture() -> Vec<u8> {
    canonical_webvg_pack_fixture()
}

fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let pack = decode_webvg_pack(bytes).map_err(|e| e.to_string())?;
    let _ = pack.to_meshlet_mesh().map_err(|e| e.to_string())?;
    encode_decoded_webvg_pack(&pack).map_err(|e| e.to_string())
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: WEBVG_PACK_FORMAT_NAME,
        format: Some(WEBVG_PACK_FORMAT_NAME),
        format_version: WEBVG_PACK_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}
