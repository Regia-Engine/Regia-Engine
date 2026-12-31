// SPDX-License-Identifier: MPL-2.0
//! The 128-bit content digest stored in front of every sample: MurmurHash3 x64 128 with seed 0, an algorithm its author
//! placed in the public domain. Readers use the digest as a cache key and never recompute it, so it has to differ
//! between different samples and need not match another writer.

/// The length of a digest in the file.
pub(crate) const DIGEST_LEN: usize = 16;

const C1: u64 = 0x87c3_7b91_1142_53d5;
const C2: u64 = 0x4cf5_ad43_2745_937f;

fn mix_k1(k: u64) -> u64 {
    k.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2)
}

fn mix_k2(k: u64) -> u64 {
    k.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1)
}

fn final_mix(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^ (k >> 33)
}

/// The digest of `bytes`.
pub(crate) fn digest(bytes: &[u8]) -> [u8; DIGEST_LEN] {
    let (mut h1, mut h2) = (0u64, 0u64);
    let (blocks, tail) = bytes.as_chunks::<16>();
    for block in blocks {
        let block = u128::from_le_bytes(*block);
        h1 ^= mix_k1(block as u64);
        h1 = h1.rotate_left(27).wrapping_add(h2);
        h1 = h1.wrapping_mul(5).wrapping_add(0x52dc_e729);
        h2 ^= mix_k2((block >> 64) as u64);
        h2 = h2.rotate_left(31).wrapping_add(h1);
        h2 = h2.wrapping_mul(5).wrapping_add(0x3849_5ab5);
    }
    let mut last = [0u8; 16];
    last[..tail.len()].copy_from_slice(tail);
    let last = u128::from_le_bytes(last);
    h2 ^= mix_k2((last >> 64) as u64);
    h1 ^= mix_k1(last as u64);

    h1 ^= bytes.len() as u64;
    h2 ^= bytes.len() as u64;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = final_mix(h1);
    h2 = final_mix(h2);
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    ((u128::from(h2) << 64) | u128::from(h1)).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_published_test_vectors() {
        assert_eq!(digest(b""), [0; 16]);
        let words = |bytes: &[u8]| {
            let value = u128::from_le_bytes(digest(bytes));
            (value as u64, (value >> 64) as u64)
        };
        assert_eq!(
            words(b"The quick brown fox jumps over the lazy dog"),
            (0xe34b_bc7b_bc07_1b6c, 0x7a43_3ca9_c49a_9347)
        );
    }

    #[test]
    fn differs_for_every_tail_length() {
        let digests: std::collections::BTreeSet<_> = (0..64).map(|len| digest(&vec![7u8; len])).collect();
        assert_eq!(digests.len(), 64);
    }
}
