// SPDX-License-Identifier: MPL-2.0
//! Gaussian splat wire rejection and exact round-trip acceptance.
use regia_asset::gaussian_splats::{GaussianSplat, SplatAsset};

#[test]
fn cooked_splats_round_trip_and_reject_damage() {
    let splat = GaussianSplat {
        position: [1.0, 2.0, -3.0],
        scale: [0.1, 0.2, 0.3],
        rotation: [0.0, 0.0, 0.0, 1.0],
        opacity: 0.7,
        sh: [[0.25; 3]; 16],
    };
    let asset = SplatAsset::new(3, vec![splat]).expect("valid test fixture");
    let encoded = asset.encode().expect("valid test fixture");
    assert_eq!(SplatAsset::decode(&encoded).expect("valid test fixture"), asset);
    for end in 0..encoded.len() {
        assert!(SplatAsset::decode(&encoded[..end]).is_err());
    }
    let mut damaged = encoded.clone();
    *damaged.last_mut().expect("valid test fixture") ^= 1;
    assert!(SplatAsset::decode(&damaged).is_err());
    let mut trailing = encoded;
    trailing.push(0);
    assert!(SplatAsset::decode(&trailing).is_err());
}

#[test]
fn cooked_splats_reject_nonfinite_and_invalid_geometry() {
    let valid = GaussianSplat::default();
    for bad in [
        GaussianSplat {
            opacity: f32::NAN,
            ..valid
        },
        GaussianSplat {
            scale: [-1.0, 1.0, 1.0],
            ..valid
        },
        GaussianSplat {
            rotation: [0.0; 4],
            ..valid
        },
        GaussianSplat {
            position: [f32::INFINITY; 3],
            ..valid
        },
    ] {
        assert!(SplatAsset::new(0, vec![bad]).is_err());
    }
    assert!(SplatAsset::new(4, vec![valid]).is_err());
}

#[test]
fn cooked_splats_validate_records_even_with_a_matching_checksum() {
    use regia_asset::gaussian_splats::SPLAT_HEADER_BYTES;
    let bytes = SplatAsset::new(0, vec![GaussianSplat::default()])
        .expect("asset")
        .encode()
        .expect("bytes");
    for (word, value) in [(0, f32::NAN), (3, -1.0), (9, 0.0), (10, 2.0), (14, 1.0)] {
        let mut damaged = bytes.clone();
        let at = SPLAT_HEADER_BYTES + word * 4;
        damaged[at..at + 4].copy_from_slice(&value.to_le_bytes());
        let mut hash = blake3::Hasher::new();
        hash.update(&damaged[..24]);
        hash.update(&damaged[SPLAT_HEADER_BYTES..]);
        damaged[24..56].copy_from_slice(hash.finalize().as_bytes());
        assert_eq!(
            SplatAsset::decode(&damaged).expect_err("invalid record").0,
            "splat_invalid_record"
        );
    }
    for (offset, value, reason) in [
        (12, 4u32, "splat_limit"),
        (16, u32::MAX, "splat_limit"),
        (20, 1, "splat_header"),
    ] {
        let mut damaged = bytes.clone();
        damaged[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(
            SplatAsset::decode(&damaged).expect_err("invalid header").0,
            reason
        );
    }
    let empty = SplatAsset::new(0, Vec::new()).expect("empty capture");
    assert_eq!(
        SplatAsset::decode(&empty.encode().expect("bytes")).expect("decode"),
        empty
    );
}

#[test]
fn cooked_splat_fixture_and_schema_are_reproducible() {
    let bytes = SplatAsset::new(0, vec![GaussianSplat::default()])
        .expect("valid test fixture")
        .encode()
        .expect("valid test fixture");
    assert_eq!(
        bytes,
        include_bytes!("../../regia_agent/tests/fixtures/format-corpus/gaussian-splat/v1.gsplat")
    );
    assert_eq!(
        blake3::hash(regia_asset::gaussian_splats::splat_schema_fingerprint().as_bytes())
            .to_hex()
            .as_str(),
        "7e159ab65b876ce3c3bcd1bea4c1f46783e5a30935d734185da33f84040fe965"
    );
    assert_eq!(
        regia_asset::gaussian_splats::migrate_splat(&bytes).expect("valid test fixture"),
        bytes
    );
    let mut future = bytes.clone();
    future[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        SplatAsset::decode(&future).expect_err("invalid test fixture").0,
        "splat_version"
    );
    assert_eq!(
        SplatAsset::decode(&future[..12]).expect_err("future header").0,
        "splat_version"
    );
    let mut zero = bytes;
    zero[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        regia_asset::gaussian_splats::migrate_splat(&zero)
            .expect_err("invalid test fixture")
            .0,
        "splat_version"
    );
}
