// SPDX-License-Identifier: MPL-2.0
//! The offline fracture pieces codec (`regia_phys_core::debris`, ADR-14320): `fracture_pieces`.
//! The fixture holds two pieces (a single-hull mass piece and a two-hull density decomposition);
//! the loader decodes, validates runtime hull conversion on every piece, and re-encodes to the
//! canonical `RGFRAC01` byte layout.

use regia_phys_core::debris::{
    FRACTURE_PIECES_FORMAT_VERSION, FractureHull, FracturePiece, FracturePieces, PieceMass,
};
use regia_phys_core::geom::HullParams;

use super::{FuzzInput, FuzzTarget};

/// Two pieces: a box with explicit mass and a two-hull decomposition with density.
fn fixture() -> Vec<u8> {
    let pieces = FracturePieces::new(vec![
        FracturePiece {
            name: "slab".to_owned(),
            hulls: vec![FractureHull::box_corners([0.0, 0.0, 0.0], [0.25, 0.15, 0.35])],
            local_position: [-0.25, 0.0, 0.0],
            local_rotation: [0.0, 0.0, 0.0, 1.0],
            mass: PieceMass::Mass(8.0),
            friction: 0.6,
            restitution: 0.1,
        },
        FracturePiece {
            name: "corner".to_owned(),
            hulls: vec![
                FractureHull::box_corners([-0.1, 0.0, 0.0], [0.15, 0.15, 0.15]),
                FractureHull::box_corners([0.1, 0.0, 0.0], [0.15, 0.15, 0.15]),
            ],
            local_position: [0.25, 0.1, 0.0],
            local_rotation: [0.0, 0.0, 0.0, 1.0],
            mass: PieceMass::Density(750.0),
            friction: 0.5,
            restitution: 0.2,
        },
    ]);
    let Ok(pieces) = pieces else {
        return Vec::new();
    };
    pieces.encode().unwrap_or_default()
}

/// Decode, verify hull build on small inputs, and re-encode. Every refusal is an `Err`, never a panic.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let pieces = FracturePieces::decode(bytes).map_err(|e| e.to_string())?;
    let params = HullParams::default();
    for piece in pieces.pieces.iter().take(4) {
        let _ = piece.to_runtime_hull(&params);
    }
    pieces.encode().map_err(|e| e.to_string())
}

/// The fracture pieces fuzz target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "fracture_pieces",
        format: Some("fracture-pieces"),
        format_version: FRACTURE_PIECES_FORMAT_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes { fixture, load },
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_loads_and_round_trips() {
        let bytes = fixture();
        assert!(!bytes.is_empty());
        let canonical = load(&bytes).expect("loads");
        assert_eq!(canonical, bytes, "the fixture is already canonical");
        for cut in 0..bytes.len() {
            assert!(load(&bytes[..cut]).is_err(), "a prefix of {cut} bytes loads");
        }
    }

    #[test]
    fn fuzz_mutations_round_trip_without_findings() {
        let target = &targets()[0];
        let report = super::super::run(target, None, 0x5EED_F00D, 1_000).expect("fuzz run");
        assert_eq!(
            report.panicked, 0,
            "panicked during fracture_pieces fuzzing: {report:?}"
        );
        assert_eq!(
            report.round_trip_failures, 0,
            "round-trip failure during fracture_pieces fuzzing: {report:?}"
        );
        assert_eq!(report.bugs, 0, "bug during fracture_pieces fuzzing: {report:?}");
        assert_eq!(
            report.empty_errors, 0,
            "empty error during fracture_pieces fuzzing: {report:?}"
        );
    }
}
