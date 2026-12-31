// SPDX-License-Identifier: MPL-2.0
//! The `canopy-crowns` target (ADR-16649): a node's cooked canopy crowns (`RCRN` v1). The loader
//! parses and validates the blob as the runtime does (`CanopyCrowns::from_bytes`), builds the mesh
//! the renderer would draw, and re-encodes it.

use regia_render::canopy_crowns::{
    CANOPY_CROWNS_FORMAT_VERSION, CanopyCrowns, CrownKind, CrownPlacement, CrownVertex,
};

use super::{FuzzInput, FuzzTarget};

/// The meshes a fuzzed blob may ask for stay small: the format's own limit is 4 million vertices,
/// which a run of mutations would spend its time expanding.
const MAX_DRAWN_VERTICES: u64 = 1 << 16;

/// Two kinds (a tetrahedron and a triangle) and three instances over them.
fn fixture() -> Vec<u8> {
    let vertex = |p: [f32; 3]| CrownVertex::new(p, [0.0, 1.0, 0.0], [0.1, 0.3, 0.05]);
    let kinds = vec![
        CrownKind {
            vertices: vec![
                vertex([1.0, 0.0, 0.0]),
                vertex([-1.0, 0.0, 1.0]),
                vertex([-1.0, 0.0, -1.0]),
                vertex([0.0, 2.0, 0.0]),
            ],
            indices: vec![0, 3, 1, 1, 3, 2, 2, 3, 0, 0, 1, 2],
        },
        CrownKind {
            vertices: vec![
                vertex([0.0, 0.0, 0.0]),
                vertex([0.0, 0.0, 1.0]),
                vertex([1.0, 0.0, 0.0]),
            ],
            indices: vec![0, 1, 2],
        },
    ];
    let place = |kind, position, rotation, scale| CrownPlacement {
        kind,
        position,
        rotation,
        scale,
        tint: [1.0, 0.8, 0.6],
    };
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let placements = [
        place(0, [-8.0, 0.0, 3.0], [0.0, 0.0, 0.0, 1.0], 1.0),
        place(1, [4.0, 1.5, -6.0], [0.0, half, 0.0, half], 0.5),
        place(0, [12.0, 0.25, 9.0], [0.0, -half, 0.0, half], 1.5),
    ];
    CanopyCrowns::quantize(kinds, &placements)
        .map(|crowns| crowns.to_bytes())
        .unwrap_or_default()
}

fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let crowns = CanopyCrowns::from_bytes(bytes).map_err(|e| e.to_string())?;
    if crowns.expanded().0 <= MAX_DRAWN_VERTICES {
        let _ = crowns.mesh();
    }
    Ok(crowns.to_bytes())
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "canopy-crowns",
        format: Some("canopy-crowns"),
        format_version: CANOPY_CROWNS_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}
