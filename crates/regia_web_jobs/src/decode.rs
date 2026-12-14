// SPDX-License-Identifier: MPL-2.0
//! Bounded decode jobs used by the acceptance fixture and as reference [`JobKind`]s.
//!
//! [`RLE`] decodes `(count, byte)` pairs; [`MIX`] runs a fixed number of xorshift rounds over a buffer (a
//! stand-in for a transcode with a known cost). Both poll [`Cancel`] between bounded units and refuse
//! outputs over [`MAX_OUTPUT`]. The real texture/audio decoders join through the same [`JobFn`](crate::JobFn) shape when
//! the assets and audio phases land (spec 141 § 5, § 6).

use crate::jobs::{Cancel, JobError, JobKind};

/// Largest output one job may produce.
pub const MAX_OUTPUT: usize = 4 << 20;

/// Pairs decoded between cancellation checks.
const RLE_UNIT: usize = 1024;
/// Bytes mixed between cancellation checks.
const MIX_UNIT: usize = 4096;

/// Decode `(count, byte)` pairs (count 0 is invalid, an odd length is invalid).
pub fn rle_decode(input: &[u8], cancel: &Cancel) -> Result<Vec<u8>, JobError> {
    let (pairs, rest) = input.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(JobError::Invalid);
    }
    let mut out = Vec::new();
    for unit in pairs.chunks(RLE_UNIT) {
        if cancel.is_cancelled() {
            return Err(JobError::Cancelled);
        }
        for &[count, byte] in unit {
            if count == 0 {
                return Err(JobError::Invalid);
            }
            if out.len() + usize::from(count) > MAX_OUTPUT {
                return Err(JobError::TooLarge);
            }
            out.resize(out.len() + usize::from(count), byte);
        }
    }
    Ok(out)
}

/// Encode bytes as `(count, byte)` pairs (the fixture's input generator; inverse of [`rle_decode`]).
pub fn rle_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        let mut n = 1usize;
        while i + n < data.len() && data[i + n] == b && n < 255 {
            n += 1;
        }
        out.push(n as u8);
        out.push(b);
        i += n;
    }
    out
}

/// `input[0]` is the round count (1-255), the rest is the buffer; every round xorshifts each 8-byte lane.
pub fn mix(input: &[u8], cancel: &Cancel) -> Result<Vec<u8>, JobError> {
    let Some((&rounds, data)) = input.split_first() else {
        return Err(JobError::Invalid);
    };
    if rounds == 0 {
        return Err(JobError::Invalid);
    }
    if data.len() > MAX_OUTPUT {
        return Err(JobError::TooLarge);
    }
    let mut out = data.to_vec();
    for _ in 0..rounds {
        for unit in out.chunks_mut(MIX_UNIT) {
            if cancel.is_cancelled() {
                return Err(JobError::Cancelled);
            }
            let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ unit.len() as u64;
            for b in unit.iter_mut() {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *b ^= (state >> 32) as u8;
            }
        }
    }
    Ok(out)
}

/// The run-length decode job.
pub const RLE: JobKind = JobKind {
    name: "rle",
    run: rle_decode,
};
/// The fixed-cost mix job.
pub const MIX: JobKind = JobKind {
    name: "mix",
    run: mix,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_round_trips_and_refuses_malformed_input() {
        let data: Vec<u8> = (0..3000u32).map(|i| (i / 7) as u8).collect();
        let c = Cancel::default();
        assert_eq!(rle_decode(&rle_encode(&data), &c), Ok(data));
        assert_eq!(rle_decode(&[1], &c), Err(JobError::Invalid));
        assert_eq!(rle_decode(&[0, 5], &c), Err(JobError::Invalid));
        let huge: Vec<u8> = std::iter::repeat_n([255u8, 1], MAX_OUTPUT / 255 + 2)
            .flatten()
            .collect();
        assert_eq!(rle_decode(&huge, &c), Err(JobError::TooLarge));
    }

    #[test]
    fn a_raised_flag_stops_both_jobs() {
        let c = Cancel::default();
        c.cancel();
        assert_eq!(rle_decode(&[3, 1], &c), Err(JobError::Cancelled));
        assert_eq!(mix(&[1, 1, 2], &c), Err(JobError::Cancelled));
    }

    #[test]
    fn mix_is_deterministic_and_needs_rounds() {
        let c = Cancel::default();
        let a = mix(&[3, 1, 2, 3, 4], &c);
        assert_eq!(a, mix(&[3, 1, 2, 3, 4], &c));
        assert_ne!(a, mix(&[2, 1, 2, 3, 4], &c));
        assert_eq!(mix(&[], &c), Err(JobError::Invalid));
        assert_eq!(mix(&[0, 1], &c), Err(JobError::Invalid));
    }
}
