// SPDX-License-Identifier: MPL-2.0
//! `field_hash` over the canonical body bytes (spec 122 § 8.1, § 13.2) and the per-voxel state term (§ 8.2).
//!
//! The state term is Zobrist hashing (Zobrist, "A New Hashing Method with Application for Game Playing", 1970) with
//! the SplitMix64 finalizer as the per-key mix (Steele, Lea and Flood, "Fast Splittable Pseudorandom Number
//! Generators", OOPSLA 2014).

use crate::field::Slot;
use crate::{BRICK_VOXELS, VolumeId, Voxel, VoxelField};

/// The SplitMix64 increment, added to the key before the mix.
const GOLDEN_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The SplitMix64 finalizer: a bijection on `u64`.
pub(crate) const fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The Zobrist key of one voxel value: `index | volume << 30 | dist << 40 | material << 56`, one-to-one for
/// `index < 2^30` and `volume < 1024`.
pub(crate) const fn key(volume: VolumeId, index: u64, value: Voxel) -> u64 {
    index | ((volume.0 as u64) << 30) | ((value.dist as u16 as u64) << 40) | ((value.material.0 as u64) << 56)
}

/// The state term of one voxel value.
pub(crate) const fn term(volume: VolumeId, index: u64, value: Voxel) -> u64 {
    mix(key(volume, index, value).wrapping_add(GOLDEN_GAMMA))
}

/// Bytes of one volume-table row.
pub(crate) const VOLUME_ROW_BYTES: usize = 32;
/// Slot-table tags.
pub(crate) const TAG_AIR: u8 = 0;
pub(crate) const TAG_SOLID: u8 = 1;
pub(crate) const TAG_DENSE: u8 = 2;

impl VoxelField {
    /// Feeds the `.voxfield` v1 body (spec 122 § 13.2) to `sink` in order: the volume table, every volume's slot
    /// table, then every volume's dense bricks in slot order. Little-endian.
    pub(crate) fn write_body(&self, sink: &mut impl FnMut(&[u8])) {
        for spec in &self.specs {
            let mut row = [0u8; VOLUME_ROW_BYTES];
            row[0..2].copy_from_slice(&spec.id.0.to_le_bytes());
            row[2] = spec.rim;
            row[3] = spec.below.0;
            row[4] = spec.above.0;
            // row[5] and row[6..8] are reserved (0).
            row[8..12].copy_from_slice(&spec.voxel_mm.to_le_bytes());
            for a in 0..3 {
                row[12 + 4 * a..16 + 4 * a].copy_from_slice(&spec.origin_mm[a].to_le_bytes());
                row[24 + 2 * a..26 + 2 * a].copy_from_slice(&spec.bricks[a].to_le_bytes());
            }
            // row[30..32] is reserved (0).
            sink(&row);
        }
        let mut buf = Vec::with_capacity(1024);
        for slots in &self.slots {
            for chunk in slots.chunks(512) {
                buf.clear();
                for &raw in chunk {
                    let pair = match Slot::unpack(raw) {
                        Slot::Air => [TAG_AIR, 0],
                        Slot::Solid(m) => [TAG_SOLID, m.0],
                        Slot::Dense(_) => [TAG_DENSE, 0],
                    };
                    buf.extend_from_slice(&pair);
                }
                sink(&buf);
            }
        }
        let mut brick_bytes = [0u8; 3 * BRICK_VOXELS];
        for slots in &self.slots {
            for &raw in slots {
                if let crate::BrickView::Dense(brick) = self.view(raw) {
                    let (dist, material) = brick_bytes.split_at_mut(2 * BRICK_VOXELS);
                    for (out, d) in dist.as_chunks_mut::<2>().0.iter_mut().zip(&brick.dist) {
                        *out = d.to_le_bytes();
                    }
                    for (out, m) in material.iter_mut().zip(&brick.material) {
                        *out = m.0;
                    }
                    sink(&brick_bytes);
                }
            }
        }
    }

    /// BLAKE3 of the canonical encoding: the `.voxfield` v1 body (spec 122 § 13.2). O(field). Equal voxel values give
    /// equal hashes (spec 122 § 3 rule 7).
    pub fn field_hash(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        self.write_body(&mut |bytes| {
            hasher.update(bytes);
        });
        *hasher.finalize().as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Material;

    /// Spec 122 § 8.2's packing: each field lands in its own bit range.
    #[test]
    fn key_packs_each_field_in_its_bits() {
        let v = Voxel {
            dist: -1,
            material: Material(0xAB),
        };
        assert_eq!(key(VolumeId(0x3FF), 0x3FFF_FFFF, v), 0xABFF_FFFF_FFFF_FFFF);
        assert_eq!(key(VolumeId(1), 0, Voxel::AIR), (1 << 30) | (0x4000 << 40));
    }

    /// The SplitMix64 finalizer's first output from state 0 (the reference generator's first value after one
    /// increment).
    #[test]
    fn mix_matches_the_splitmix64_reference() {
        assert_eq!(mix(GOLDEN_GAMMA), 0xE220_A839_7B1D_CDAF);
    }
}
