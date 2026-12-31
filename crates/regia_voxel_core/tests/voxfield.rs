// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 13: the `.voxfield` v1 bytes round trip, carry `field_hash`, and every malformed input is an error.

mod common;

use std::num::NonZeroUsize;

use common::{FINE, base, gen_log, hex};
use regia_voxel_core::{
    BRICK_VOXELS, BrickCoord, BrickCounts, DIST_CLAMP, Material, VOXFIELD_VERSION, VolumeId, VolumeSpec,
    Voxel, VoxelField, VoxfieldError, replay,
};

/// Bytes before the body.
const HEADER: usize = 64;
/// Bytes of one volume row.
const ROW: usize = 32;
/// Bytes of one dense brick.
const BRICK: usize = 1536;
/// Brick slots of [`FINE`].
const SLOTS: usize = 4 * 3 * 4;

/// `field_hash` of [`one_dense`], the same on every target.
const ONE_DENSE_HASH: &str = "093cf3390d2334b23d0144fe367494a58e71941abbeb0b53134942e81115ff7d";
/// BLAKE3 of all bytes of [`one_dense`]'s file, the same on every target.
const ONE_DENSE_FILE_HASH: &str = "af9581bb7c01e9915127d317e321ef8f20837d5a81ade448fa7d806d6eb5874b";

fn encode(field: &VoxelField) -> Vec<u8> {
    let mut out = Vec::new();
    field.encode(&mut out);
    out
}

/// Writes the body's hash into the header, so a patched body reaches the check under test.
fn rehash(bytes: &mut [u8]) {
    let hash = blake3::hash(&bytes[HEADER..]);
    bytes[28..60].copy_from_slice(hash.as_bytes());
}

fn code(bytes: &[u8]) -> &'static str {
    VoxelField::decode(bytes)
        .expect_err("the input is malformed")
        .code()
}

/// The byte offset of a corrupt input.
fn offset(bytes: &[u8]) -> u64 {
    match VoxelField::decode(bytes) {
        Err(VoxfieldError::Corrupt { offset }) => offset,
        other => panic!("expected voxfield_corrupt, got {other:?}"),
    }
}

/// [`FINE`] in rock with one dense brick at slot 0: a ramp through zero, material 2 inside.
fn one_dense() -> VoxelField {
    let mut field = VoxelField::new(&[FINE], Material(1)).expect("a valid volume");
    let mut voxels = [Voxel::AIR; BRICK_VOXELS];
    for (i, v) in voxels.iter_mut().enumerate() {
        let dist = i16::try_from(i).expect("fits") * 32 - 8_192;
        *v = Voxel {
            dist,
            material: if dist < 0 { Material(2) } else { Material::AIR },
        };
    }
    let at = BrickCoord {
        volume: FINE.id,
        x: 0,
        y: 0,
        z: 0,
    };
    field.write_brick(at, &voxels).expect("canonical voxels");
    field
}

/// The base field after the first `n` generated ops.
fn dug(n: usize) -> VoxelField {
    replay(&base(), &gen_log(n), NonZeroUsize::MIN).expect("every generated op is valid")
}

fn empty() -> VoxelField {
    VoxelField::new(&[], Material::AIR).expect("a field may have no volume")
}

#[test]
fn voxfield_round_trip_is_byte_identical() {
    for field in [empty(), base(), one_dense(), dug(100)] {
        let bytes = encode(&field);
        let back = VoxelField::decode(&bytes).expect("own bytes decode");
        assert_eq!(encode(&back), bytes);
        assert_eq!(back.volumes(), field.volumes());
        assert_eq!(back.brick_counts(), field.brick_counts());
        assert_eq!(back.field_hash(), field.field_hash());
        assert_eq!(back.state_term(), 0, "a loaded field starts a new state term");
    }
    let dense: u32 = dug(100).brick_counts().iter().map(|(_, c)| c.dense).sum();
    assert!(dense > 0, "the dug field covers dense bricks");
}

#[test]
fn encode_appends_the_documented_layout() {
    let mut out = vec![0xEE; 3];
    one_dense().encode(&mut out);
    assert_eq!(out[..3], [0xEE; 3], "encode appends");
    let bytes = &out[3..];
    assert_eq!(bytes.len(), HEADER + ROW + 2 * SLOTS + BRICK);
    assert_eq!(bytes[0..4], *b"VXFD");
    let words: Vec<u32> = bytes[4..28]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    assert_eq!(words, [1, 0, 8, 4096, 16_384, 1]);
    assert_eq!(bytes[60..64], [0; 4]);
    assert_eq!(
        bytes[HEADER + ROW..HEADER + ROW + 4],
        [2, 0, 1, 1],
        "dense, then solid 1"
    );
    let brick = &bytes[HEADER + ROW + 2 * SLOTS..];
    assert_eq!(brick[0..2], (-8_192i16).to_le_bytes());
    assert_eq!((brick[1024], brick[1024 + 511]), (2, 0));
}

#[test]
fn voxfield_hash_is_field_hash() {
    for field in [empty(), base(), one_dense(), dug(100)] {
        let bytes = encode(&field);
        assert_eq!(bytes[28..60], field.field_hash());
        assert_eq!(blake3::hash(&bytes[HEADER..]).as_bytes(), &field.field_hash());
    }
    let bytes = encode(&one_dense());
    assert_eq!(
        (
            hex(&one_dense().field_hash()).as_str(),
            hex(blake3::hash(&bytes).as_bytes()).as_str()
        ),
        (ONE_DENSE_HASH, ONE_DENSE_FILE_HASH),
        "the committed constants, on every target"
    );
}

#[test]
fn a_changed_body_is_a_hash_mismatch() {
    let mut bytes = encode(&one_dense());
    // Another valid distance in the dense brick: only the hash can tell.
    let at = HEADER + ROW + 2 * SLOTS;
    bytes[at..at + 2].copy_from_slice(&(-8_191i16).to_le_bytes());
    assert_eq!(code(&bytes), "voxfield_hash_mismatch");
    rehash(&mut bytes);
    VoxelField::decode(&bytes).expect("the patched body is valid");
}

#[test]
fn non_canonical_brick_is_refused() {
    let good = encode(&one_dense());
    let brick = HEADER + ROW + 2 * SLOTS;
    // A dense brick that is all air or all one rock has a slot value, so it may not be stored dense.
    for (dist, material) in [(DIST_CLAMP, 0u8), (-DIST_CLAMP, 3)] {
        let mut bytes = good.clone();
        for d in bytes[brick..brick + 1024].as_chunks_mut::<2>().0 {
            *d = dist.to_le_bytes();
        }
        bytes[brick + 1024..brick + BRICK].fill(material);
        rehash(&mut bytes);
        assert_eq!(offset(&bytes), brick as u64);
    }
    // A distance outside the clamp, rock without a material, and air with one.
    for (dist, material) in [(DIST_CLAMP + 1, 0u8), (i16::MIN, 1), (-1, 0), (0, 1)] {
        let mut bytes = good.clone();
        bytes[brick + 6..brick + 8].copy_from_slice(&dist.to_le_bytes());
        bytes[brick + 1024 + 3] = material;
        rehash(&mut bytes);
        assert_eq!(offset(&bytes), (brick + 6) as u64, "{dist} {material}");
    }
}

/// 512 equal voxels between the clamps have no slot value: they are stored dense and read back.
#[test]
fn an_even_brick_between_the_clamps_round_trips() {
    let mut field = VoxelField::new(&[FINE], Material(1)).expect("a valid volume");
    let at = BrickCoord {
        volume: FINE.id,
        x: 1,
        y: 1,
        z: 1,
    };
    let even = Voxel {
        dist: 5,
        material: Material::AIR,
    };
    field
        .write_brick(at, &[even; BRICK_VOXELS])
        .expect("canonical voxels");
    let bytes = encode(&field);
    let back = VoxelField::decode(&bytes).expect("own bytes decode");
    assert_eq!(encode(&back), bytes);
}

#[test]
fn solid_slot_with_material_0_is_refused() {
    let good = encode(&one_dense());
    let slots = HEADER + ROW;
    // Slot 1: solid without a material, air and dense with one, and an unknown tag.
    for pair in [[1u8, 0u8], [0, 1], [2, 1], [3, 0]] {
        let mut bytes = good.clone();
        bytes[slots + 2..slots + 4].copy_from_slice(&pair);
        rehash(&mut bytes);
        assert_eq!(offset(&bytes), (slots + 2) as u64, "{pair:?}");
    }
}

#[test]
fn newer_version_is_refused() {
    let mut bytes = encode(&one_dense());
    bytes[4..8].copy_from_slice(&(VOXFIELD_VERSION + 1).to_le_bytes());
    assert_eq!(
        VoxelField::decode(&bytes).expect_err("a newer file"),
        VoxfieldError::NewerVersion(VOXFIELD_VERSION + 1)
    );
    // A newer layout may have another header, so the version decides before the header's length does.
    assert_eq!(code(&bytes[..8]), "voxfield_newer_version");
    bytes[4..8].fill(0);
    assert_eq!(offset(&bytes), 4, "version 0 was never written");
}

#[test]
fn bad_magic_and_header_constants_are_refused() {
    let good = encode(&one_dense());
    let mut bytes = good.clone();
    bytes[0..4].copy_from_slice(b"FVOX");
    assert_eq!(code(&bytes), "voxfield_bad_magic");
    assert_eq!(code(b"no"), "voxfield_bad_magic");
    for at in [8, 12, 16, 20, 60] {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        assert_eq!(offset(&bytes), at as u64);
    }
    let mut bytes = good;
    bytes[24..28].copy_from_slice(&65u32.to_le_bytes());
    assert_eq!(offset(&bytes), 24, "more than 64 volumes");
}

#[test]
fn a_bad_volume_table_is_refused_at_its_row() {
    // Reserved bytes, a voxel edge outside the list, a zero brick count, air below, rock above, a small rim.
    let one = encode(&one_dense());
    for (at, value) in [(5, 1), (6, 1), (30, 1), (8, 251), (24, 0), (3, 0), (4, 1), (2, 3)] {
        let mut bytes = one.clone();
        bytes[HEADER + at] = value;
        rehash(&mut bytes);
        let found = offset(&bytes);
        assert!((64..96).contains(&found), "row byte {at}: {found}");
    }
    let two = encode(&base());
    let second = HEADER + ROW;
    // The second id not above the first, then the second box moved onto the first.
    let mut bytes = two.clone();
    bytes[second] = 1;
    rehash(&mut bytes);
    assert_eq!(offset(&bytes), second as u64);
    let mut bytes = two;
    bytes[second + 12..second + 24].fill(0);
    rehash(&mut bytes);
    assert_eq!(offset(&bytes), second as u64);
}

#[test]
fn every_truncation_is_an_error_not_a_panic() {
    let bytes = encode(&one_dense());
    for len in 0..bytes.len() {
        assert_eq!(code(&bytes[..len]), "voxfield_corrupt", "{len} bytes");
    }
    let mut long = bytes.clone();
    long.push(0);
    rehash(&mut long);
    assert_eq!(offset(&long), bytes.len() as u64, "a trailing byte");
}

/// A header and one row may claim 2^21 slots; without their bytes the claim is refused at the end of the input.
#[test]
fn a_claimed_size_is_checked_against_the_bytes_left() {
    let mut bytes = encode(&one_dense());
    for a in 0..3 {
        bytes[HEADER + 24 + 2 * a..HEADER + 26 + 2 * a].copy_from_slice(&128u16.to_le_bytes());
    }
    rehash(&mut bytes);
    assert_eq!(offset(&bytes), bytes.len() as u64);
    // Every slot dense, with the bytes of one brick.
    let mut bytes = encode(&one_dense());
    for pair in bytes[HEADER + ROW..HEADER + ROW + 2 * SLOTS]
        .as_chunks_mut::<2>()
        .0
    {
        *pair = [2, 0];
    }
    rehash(&mut bytes);
    assert_eq!(offset(&bytes), bytes.len() as u64);
}

/// Every single-byte change either fails with a code or, never, loads as another field under the old hash.
#[test]
fn every_byte_flip_is_refused() {
    let good = encode(&one_dense());
    for at in 0..good.len() {
        for flip in [0x01, 0x80] {
            let mut bytes = good.clone();
            bytes[at] ^= flip;
            assert!(
                VoxelField::decode(&bytes).is_err(),
                "byte {at} ^ {flip:#x} loaded"
            );
        }
    }
}

#[test]
fn a_decoded_field_takes_ops_like_the_original() {
    let field = dug(50);
    let loaded = VoxelField::decode(&encode(&field)).expect("own bytes decode");
    let log = gen_log(80);
    let a = replay(&field, &log, NonZeroUsize::MIN).expect("valid ops");
    let b = replay(&loaded, &log, NonZeroUsize::MIN).expect("valid ops");
    assert_eq!(a.field_hash(), b.field_hash());
    let counts = |f: &VoxelField| -> Vec<(VolumeId, BrickCounts)> { f.brick_counts() };
    assert_eq!(counts(&a), counts(&b));
}

/// The largest table the header allows: 64 volumes, no allocation beyond their slots.
#[test]
fn sixty_four_volumes_round_trip() {
    let specs: Vec<VolumeSpec> = (0..64u16)
        .map(|i| VolumeSpec {
            id: VolumeId(i),
            origin_mm: [i32::from(i) * 16_000, 0, 0],
            bricks: [2, 2, 2],
            ..FINE
        })
        .collect();
    let field = VoxelField::new(&specs, Material(1)).expect("64 volumes");
    let bytes = encode(&field);
    assert_eq!(bytes.len(), HEADER + 64 * (ROW + 16));
    assert_eq!(
        encode(&VoxelField::decode(&bytes).expect("own bytes decode")),
        bytes
    );
}
