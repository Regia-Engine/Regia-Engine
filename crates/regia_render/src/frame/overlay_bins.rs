// SPDX-License-Identifier: MPL-2.0
//! Caster lists of the dynamic overlay's page jobs, binned in one walk over the casters.
//!
//! The overlay casters move, so their per-page lists are built every frame. Testing every
//! caster against every rebuilt page costs `pages × casters`; here each caster is put into the
//! pages its footprint touches, so a cascade costs one walk over its casters however many pages
//! it rebuilds. A page's list is the one the page test gives, in the same order.

use super::scratch::{ListOfLists, Reuse};

/// A caster's `(min, max)` in a cascade's shadow UV; `None` when its bounds are unknown.
type Footprint = Option<([f32; 2], [f32; 2])>;

/// One cascade's overlay casters by page. The lists keep their storage between frames.
#[derive(Default)]
pub(super) struct OverlayBins {
    pages: ListOfLists<usize>,
    /// The cascade the lists are of.
    cascade: Option<usize>,
    per_axis: u32,
}

impl OverlayBins {
    /// The cascade the lists were last filled for, since the last reset.
    pub(super) fn cascade(&self) -> Option<usize> {
        self.cascade
    }

    /// Bins `casters` (`(draw index, footprint)`) of cascade `cascade` into its
    /// `per_axis × per_axis` pages. A caster without a footprint goes into every page.
    pub(super) fn fill(
        &mut self,
        cascade: usize,
        per_axis: u32,
        casters: impl Iterator<Item = (usize, Footprint)>,
    ) {
        let n = per_axis.max(1) as usize;
        self.pages.reset();
        self.cascade = Some(cascade);
        self.per_axis = per_axis.max(1);
        let pages = self.pages.push_lists(n * n);
        for (index, footprint) in casters {
            let (columns, rows) = match footprint {
                Some((min, max)) => (touched(min[0], max[0], n), touched(min[1], max[1], n)),
                None => (0..n, 0..n),
            };
            for y in rows {
                for x in columns.clone() {
                    pages[y * n + x].push(index);
                }
            }
        }
    }

    /// The casters over page `(x, y)`, in the order they were given.
    pub(super) fn page(&self, x: u32, y: u32) -> &[usize] {
        if x >= self.per_axis {
            return &[];
        }
        let at = y as usize * self.per_axis as usize + x as usize;
        self.pages.lists().get(at).map_or(&[], Vec::as_slice)
    }
}

/// The page columns (or rows) a `min..=max` span touches: page `i` is touched when the span
/// meets `i / n ..= (i + 1) / n`, edges included, so a span on an edge touches both pages.
fn touched(min: f32, max: f32, n: usize) -> std::ops::Range<usize> {
    let edge = |i: usize| i as f32 / n as f32;
    let begins_after = |i: usize| max < edge(i);
    let ends_before = |i: usize| min > edge(i + 1);
    // No page is touched by a span outside the map, or by one with no order (NaN).
    if !(max >= 0.0 && min <= 1.0) {
        return 0..0;
    }
    // Both tests are monotonic in `i`, so the touched pages are one run. The products give its
    // ends to within a rounding (the casts saturate); the tests themselves settle them.
    let mut first = ((min * n as f32) as usize).min(n);
    while first > 0 && !ends_before(first - 1) {
        first -= 1;
    }
    while first < n && ends_before(first) {
        first += 1;
    }
    let mut end = ((max * n as f32) as usize).saturating_add(1).clamp(first, n);
    while end > first && begins_after(end - 1) {
        end -= 1;
    }
    while end < n && !begins_after(end) {
        end += 1;
    }
    first..end
}

impl Reuse for OverlayBins {
    fn reset(&mut self) {
        self.pages.reset();
        self.cascade = None;
    }

    fn room(&self) -> usize {
        self.pages.room()
    }
}

#[cfg(test)]
mod tests {
    use super::{Footprint, OverlayBins};

    /// Every page's list equals the casters that pass the page test one by one, in order,
    /// for footprints inside, across, outside and exactly on page edges.
    #[test]
    fn a_page_lists_the_casters_that_touch_it() {
        let mut casters: Vec<(usize, Footprint)> = Vec::new();
        for i in 0..400u32 {
            let at = |k: u32| (i.wrapping_mul(k).wrapping_add(k) % 97) as f32 / 64.0 - 0.25;
            let size = [(i % 7) as f32 / 16.0, (i % 5) as f32 / 8.0];
            let min = [at(37), at(59)];
            let uv = Some((min, [min[0] + size[0], min[1] + size[1]]));
            casters.push((i as usize * 3, if i.is_multiple_of(41) { None } else { uv }));
        }
        casters.push((2000, Some(([f32::NAN; 2], [f32::NAN; 2]))));
        casters.push((2001, Some(([f32::NAN, 0.25], [0.5, 0.5]))));
        casters.push((2002, Some(([0.25, 0.25], [0.5, f32::NAN]))));
        casters.push((2003, Some(([f32::NEG_INFINITY; 2], [f32::INFINITY; 2]))));
        casters.push((2004, Some(([-1.0e30; 2], [1.0e30; 2]))));
        // Spans whose ends are page edges, and the floats next to them.
        for (i, n) in [(0u32, 3u32), (1, 3), (2, 3), (3, 3), (1, 8), (7, 8), (5, 16)] {
            let at = i as f32 / n as f32;
            for min in [at.next_down(), at, at.next_up()] {
                for max in [at, at.next_up(), at + 1.0 / n as f32] {
                    casters.push((casters.len(), Some(([min, min], [max, max]))));
                }
            }
        }
        let mut bins = OverlayBins::default();
        for (cascade, n) in [(0usize, 8u32), (2, 16), (3, 1), (1, 3)] {
            bins.fill(cascade, n, casters.iter().copied());
            assert_eq!(bins.cascade(), Some(cascade));
            for y in 0..n {
                for x in 0..n {
                    let nf = n as f32;
                    let (u0, v0) = (x as f32 / nf, y as f32 / nf);
                    let (u1, v1) = ((x + 1) as f32 / nf, (y + 1) as f32 / nf);
                    let want: Vec<usize> = casters
                        .iter()
                        .filter(|(_, uv)| {
                            uv.is_none_or(|(min, max)| {
                                max[0] >= u0 && min[0] <= u1 && max[1] >= v0 && min[1] <= v1
                            })
                        })
                        .map(|&(index, _)| index)
                        .collect();
                    assert_eq!(bins.page(x, y), want, "page {x},{y} of {n}");
                }
            }
            assert!(bins.page(n, 0).is_empty() && bins.page(0, n).is_empty());
        }
    }
}
