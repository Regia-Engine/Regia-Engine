// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions ported from TextureCraft (https://github.com/storytold/texturecraft),
// crates/texel/src/dilate.rs (Chebyshev UV dilation: each uncovered texel copies the
// nearest covered texel, and padding stops at the borders of atlas blocks).
// Copyright (c) 2026 ArtCraft Team and the TextureCraft contributors.
// Licensed under the MIT licence OR the Apache Licence, Version 2.0
// (see docs/ported-sources.toml).
//
//! UV padding. A covered texel keeps its own value. An uncovered texel copies the
//! nearest covered texel within `max_dist` Chebyshev steps (8-neighbor). `None`
//! fills every texel that can be reached. A block size stops the fill at atlas tiles.

/// No source texel.
pub(crate) const NONE: u32 = u32::MAX;

/// For every texel, the index of the covered texel whose value it copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DilationMap {
    /// Source index per texel, or [`NONE`].
    pub src: Vec<u32>,
}

impl DilationMap {
    /// `covered` shorter than `width × height` is treated as uncovered past its end.
    ///
    /// `max_dist` is the padding radius in texels. `None` does not stop early.
    pub(crate) fn new(covered: &[bool], width: u32, height: u32, max_dist: Option<u32>) -> Self {
        Self::in_blocks(covered, width, height, max_dist, 0)
    }

    /// [`DilationMap::new`] that never pads across `block × block` squares. `0` is one block.
    pub(crate) fn in_blocks(
        covered: &[bool],
        width: u32,
        height: u32,
        max_dist: Option<u32>,
        block: u32,
    ) -> Self {
        let n = (width as usize).saturating_mul(height as usize);
        let bsz = if block == 0 { u32::MAX } else { block };
        let limit = max_dist.unwrap_or(u32::MAX);
        let mut src = vec![NONE; n];
        let mut dist = vec![u32::MAX; n];
        let mut queue = std::collections::VecDeque::new();
        for (i, slot) in src.iter_mut().enumerate() {
            if covered.get(i).copied().unwrap_or(false) {
                *slot = u32::try_from(i).unwrap_or(NONE);
                dist[i] = 0;
                queue.push_back(i);
            }
        }
        while let Some(i) = queue.pop_front() {
            if dist[i] >= limit {
                continue;
            }
            let from = src[i];
            let step = dist[i].saturating_add(1);
            for j in neighbors(i, width, height, bsz) {
                if src.get(j).copied().unwrap_or(0) == NONE {
                    if let Some(slot) = src.get_mut(j) {
                        *slot = from;
                    }
                    if let Some(d) = dist.get_mut(j) {
                        *d = step;
                    }
                    queue.push_back(j);
                }
            }
        }
        Self { src }
    }
}

/// The 8-neighbors of texel `i` that stay inside the image and inside its square block.
fn neighbors(i: usize, w: u32, h: u32, bsz: u32) -> impl Iterator<Item = usize> {
    let wu = w.max(1) as usize;
    let x = (i % wu) as u32;
    let y = (i / wu) as u32;
    let left = x > 0 && !x.is_multiple_of(bsz);
    let right = x + 1 < w && !(x + 1).is_multiple_of(bsz);
    let up = y > 0 && !y.is_multiple_of(bsz);
    let down = y + 1 < h && !(y + 1).is_multiple_of(bsz);
    [
        (left, i.wrapping_sub(1)),
        (right, i + 1),
        (up, i.wrapping_sub(wu)),
        (down, i + wu),
        (left && up, i.wrapping_sub(wu + 1)),
        (right && up, i.wrapping_sub(wu).wrapping_add(1)),
        (left && down, (i + wu).wrapping_sub(1)),
        (right && down, i + wu + 1),
    ]
    .into_iter()
    .filter_map(|(ok, j)| ok.then_some(j))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncovered_texels_point_at_the_nearest_covered_one() {
        let covered = [false, true, false, false, false];
        let m = DilationMap::new(&covered, 5, 1, Some(2));
        assert_eq!(m.src, vec![1, 1, 1, 1, NONE]);
    }

    #[test]
    fn infinite_padding_fills_everything_and_keeps_covered_values() {
        let covered = [true, false, false, false, false, false, false, false, true];
        let m = DilationMap::new(&covered, 3, 3, None);
        assert!(m.src.iter().all(|s| *s != NONE));
        assert_eq!(m.src[0], 0);
        assert_eq!(m.src[8], 8);
    }

    #[test]
    fn blocks_never_pad_across_their_borders() {
        let covered = [true, false, false, false];
        assert_eq!(
            DilationMap::in_blocks(&covered, 4, 1, None, 2).src,
            vec![0, 0, NONE, NONE]
        );
        assert_eq!(DilationMap::new(&covered, 4, 1, None).src, vec![0; 4]);
    }
}
