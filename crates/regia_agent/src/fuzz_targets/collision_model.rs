// SPDX-License-Identifier: MPL-2.0
//! The convex collision model codec (`regia_phys_core::geom`, ADR-14206): `collision_model`. The
//! fixture is a two-part model (a box and a flat fin thickened into a slab) built with the default
//! [`HullParams`]; the loader decodes and encodes again, which is the canonical encoding. Collision
//! models travel in cooked content and match data, so the bytes are untrusted.

use regia_phys_core::geom::{COLLISION_MODEL_FORMAT_VERSION, CollisionModel, ConvexPart, HullParams};

use super::{FuzzInput, FuzzTarget};

/// A 2 x 1 x 4 box and a 1 m square fin standing on it.
fn fixture() -> Vec<u8> {
    let params = HullParams::default();
    let mut corners = Vec::new();
    for x in [-1.0f32, 1.0] {
        for y in [0.0f32, 1.0] {
            for z in [-2.0f32, 2.0] {
                corners.push([x, y, z]);
            }
        }
    }
    let fin = [
        [0.0f32, 1.0, 0.0],
        [0.0, 2.0, 0.0],
        [0.0, 2.0, 1.0],
        [0.0, 1.0, 1.0],
    ];
    let parts = [
        ConvexPart::from_points("body", &corners, &params),
        ConvexPart::from_points("fin", &fin, &params),
    ];
    let Some(parts) = parts.into_iter().collect::<Option<Vec<_>>>() else {
        return Vec::new();
    };
    CollisionModel::from_parts(parts)
        .and_then(|model| model.encode().ok())
        .unwrap_or_default()
}

/// Decode and re-encode. Every refusal is an `Err` with the reader's message, never a panic.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let model = CollisionModel::decode(bytes).map_err(|e| e.to_string())?;
    model.encode().map_err(|e| e.to_string())
}

/// The collision model target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "collision_model",
        format: Some("collision-model"),
        format_version: COLLISION_MODEL_FORMAT_VERSION,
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
}
