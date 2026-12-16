// SPDX-License-Identifier: MPL-2.0
//! Broadphase pair finding behind a small trait.
//!
//! A pair is reported when the bodies' fat boxes overlap, at least one body is awake, at least one is
//! dynamic and neither is query-only. Every implementation reports the same pairs as `(i, j)` with
//! `i < j`, sorted, so the world creates contacts in the same order whichever finder runs.
//! [`AllPairs`] is the reference; [`SweepX`] sorts the boxes along x and is the world's default. A
//! dynamic tree with a move buffer replaces both for large scenes.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::linalg::Aabb;
use crate::solver::tasks::{MAX_WORKERS, SerialExecutor, TaskExecutor, block_partition};

/// A body as the broadphase sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Proxy {
    /// The fat (margin-inflated) world box.
    pub fat_aabb: Aabb,
    /// The body is in the awake set.
    pub awake: bool,
    /// The body is dynamic.
    pub dynamic: bool,
    /// The body's shape is query-only: it never pairs, and the tree finder keeps it out of its trees.
    pub query_only: bool,
}

impl Proxy {
    /// Bitwise equality across every field, so cache consistency checks treat identical bit
    /// patterns (including matching NaN payloads or signed zeros) as equal.
    #[cfg(any(debug_assertions, test))]
    pub(crate) fn bit_eq(&self, other: &Self) -> bool {
        self.fat_aabb.lower.x.to_bits() == other.fat_aabb.lower.x.to_bits()
            && self.fat_aabb.lower.y.to_bits() == other.fat_aabb.lower.y.to_bits()
            && self.fat_aabb.lower.z.to_bits() == other.fat_aabb.lower.z.to_bits()
            && self.fat_aabb.upper.x.to_bits() == other.fat_aabb.upper.x.to_bits()
            && self.fat_aabb.upper.y.to_bits() == other.fat_aabb.upper.y.to_bits()
            && self.fat_aabb.upper.z.to_bits() == other.fat_aabb.upper.z.to_bits()
            && self.awake == other.awake
            && self.dynamic == other.dynamic
            && self.query_only == other.query_only
    }
}

/// Whether two proxies form a candidate pair.
pub fn can_pair(a: &Proxy, b: &Proxy) -> bool {
    !a.query_only
        && !b.query_only
        && (a.awake || b.awake)
        && (a.dynamic || b.dynamic)
        && a.fat_aabb.overlaps(b.fat_aabb)
}

/// A pair finder. `proxies[i]` is body `i`.
pub trait BroadPhase {
    /// Replace `out` with every candidate pair `(i, j)`, `i < j`, in ascending order.
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>);
}

/// The ordered all-pairs loop: O(n²), exact, the reference the other finders are tested against.
#[derive(Clone, Copy, Debug, Default)]
pub struct AllPairs;

impl BroadPhase for AllPairs {
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>) {
        out.clear();
        for (i, a) in proxies.iter().enumerate() {
            for (j, b) in proxies.iter().enumerate().skip(i + 1) {
                if can_pair(a, b) {
                    out.push((i as i32, j as i32));
                }
            }
        }
    }
}

/// Sort and sweep along x: boxes sorted by lower x (ties by index), each box tested against the boxes
/// that start before it ends. The output is sorted, so it matches [`AllPairs`] exactly.
#[derive(Clone, Debug, Default)]
pub struct SweepX {
    order: Vec<usize>,
}

impl BroadPhase for SweepX {
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>) {
        out.clear();
        self.order.clear();
        self.order.extend(0..proxies.len());
        self.order.sort_unstable_by(|&a, &b| {
            proxies[a]
                .fat_aabb
                .lower
                .x
                .total_cmp(&proxies[b].fat_aabb.lower.x)
                .then(a.cmp(&b))
        });
        for (k, &i) in self.order.iter().enumerate() {
            let a = &proxies[i];
            let end = a.fat_aabb.upper.x;
            for &j in &self.order[k + 1..] {
                let b = &proxies[j];
                if b.fat_aabb.lower.x > end {
                    break;
                }
                if can_pair(a, b) {
                    out.push((i.min(j) as i32, i.max(j) as i32));
                }
            }
        }
        out.sort_unstable();
    }
}

#[derive(Clone, Copy, Debug)]
struct GridEntry {
    cell_key: u64,
    proxy: i32,
}

const MAX_GRID_COORD: i32 = 1_000_000;
const MAX_CELLS_PER_PROXY: i64 = 27;
const MAX_AXIS_SPAN: i64 = 4;

#[inline(always)]
fn pack_pair_key(a: i32, b: i32) -> u64 {
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    (u64::from(lo as u32) << 32) | u64::from(hi as u32)
}

#[inline(always)]
fn unpack_pair_key(key: u64) -> (i32, i32) {
    ((key >> 32) as i32, (key & 0xFFFF_FFFF) as i32)
}

#[inline(always)]
fn pack_cell_key(cx: i32, cy: i32, cz: i32) -> u64 {
    let x = (cx as u64) & 0x1F_FFFF;
    let y = (cy as u64) & 0x1F_FFFF;
    let z = (cz as u64) & 0x1F_FFFF;
    (x << 42) | (y << 21) | z
}

#[inline(always)]
fn cell_bucket(cell_key: u64, shift: u32) -> usize {
    (cell_key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> shift) as usize
}

/// Choose a power-of-two cell size from the proxies' finite extents so uniform scenes land near
/// 1–8 cells per body while large static planes go to the oversized fallback list.
fn choose_cell_size(proxies: &[Proxy]) -> f32 {
    let mut sum = 0.0f64;
    let mut count = 0u64;
    for p in proxies {
        let ext = p.fat_aabb.upper - p.fat_aabb.lower;
        let max_e = if ext.x > ext.y { ext.x } else { ext.y };
        let max_e = if ext.z > max_e { ext.z } else { max_e };
        if max_e.is_finite() && max_e > 0.0 && max_e < 1.0e4 {
            sum += f64::from(max_e);
            count += 1;
        }
    }
    if count == 0 {
        return 2.0;
    }
    let target = (2.0 * (sum / count as f64)) as f32;
    let mut size = 0.5f32;
    while size < 64.0 && size < target {
        size *= 2.0;
    }
    size
}

/// 3D uniform-cell broadphase with an oversized-proxy fallback list (for ground plates and half
/// spaces).
///
/// Rebuilds a flat hash grid in two linear passes and queries either all proxies or a moved subset
/// (serially or in parallel), returning sorted, deduplicated `(i, j)` pairs identical to
/// [`AllPairs`] and [`SweepX`] regardless of cell size or worker count.
#[derive(Clone, Debug, Default)]
pub struct SpatialGrid {
    cell_bounds: Vec<[i32; 6]>,
    oversized: Vec<i32>,
    counts: Vec<u32>,
    offsets: Vec<u32>,
    entries: Vec<GridEntry>,
    bucket_shift: u32,
}

impl SpatialGrid {
    fn rebuild(&mut self, proxies: &[Proxy]) {
        let n = proxies.len();
        self.cell_bounds.clear();
        self.oversized.clear();
        if n == 0 {
            self.counts.clear();
            self.offsets.clear();
            self.entries.clear();
            return;
        }

        let cell_size = choose_cell_size(proxies);
        let inv_cell = 1.0 / cell_size;

        let bucket_count = (n.next_power_of_two().saturating_mul(4)).clamp(1024, 1 << 18);
        let shift = 64 - bucket_count.trailing_zeros();
        self.bucket_shift = shift;

        self.counts.clear();
        self.counts.resize(bucket_count, 0);
        self.cell_bounds.reserve(n);

        let coord_limit = (MAX_GRID_COORD as f32) * cell_size;
        let mut total_entries = 0usize;

        for (idx, p) in proxies.iter().enumerate() {
            let lo = p.fat_aabb.lower;
            let hi = p.fat_aabb.upper;
            let finite_and_bounded = lo.x.is_finite()
                && lo.y.is_finite()
                && lo.z.is_finite()
                && hi.x.is_finite()
                && hi.y.is_finite()
                && hi.z.is_finite()
                && lo.x.abs() < coord_limit
                && lo.y.abs() < coord_limit
                && lo.z.abs() < coord_limit
                && hi.x.abs() < coord_limit
                && hi.y.abs() < coord_limit
                && hi.z.abs() < coord_limit;

            if finite_and_bounded {
                let x0 = (lo.x * inv_cell).floor() as i32;
                let x1 = (hi.x * inv_cell).floor() as i32;
                let y0 = (lo.y * inv_cell).floor() as i32;
                let y1 = (hi.y * inv_cell).floor() as i32;
                let z0 = (lo.z * inv_cell).floor() as i32;
                let z1 = (hi.z * inv_cell).floor() as i32;
                let dx = i64::from(x1) - i64::from(x0) + 1;
                let dy = i64::from(y1) - i64::from(y0) + 1;
                let dz = i64::from(z1) - i64::from(z0) + 1;
                if dx >= 1
                    && dy >= 1
                    && dz >= 1
                    && dx <= MAX_AXIS_SPAN
                    && dy <= MAX_AXIS_SPAN
                    && dz <= MAX_AXIS_SPAN
                    && dx * dy * dz <= MAX_CELLS_PER_PROXY
                {
                    self.cell_bounds.push([x0, x1, y0, y1, z0, z1]);
                    for cx in x0..=x1 {
                        for cy in y0..=y1 {
                            for cz in z0..=z1 {
                                let b = cell_bucket(pack_cell_key(cx, cy, cz), shift);
                                self.counts[b] += 1;
                                total_entries += 1;
                            }
                        }
                    }
                    continue;
                }
            }

            // Oversized sentinel (`x0 > x1`): tested against every proxy directly.
            self.cell_bounds.push([1, 0, 0, 0, 0, 0]);
            self.oversized.push(idx as i32);
        }

        self.offsets.clear();
        self.offsets.resize(bucket_count + 1, 0);
        let mut sum = 0u32;
        for b in 0..bucket_count {
            self.offsets[b] = sum;
            sum += self.counts[b];
        }
        self.offsets[bucket_count] = sum;

        self.entries.clear();
        self.entries.resize(
            total_entries,
            GridEntry {
                cell_key: 0,
                proxy: 0,
            },
        );
        // Reuse `counts` as the write cursor per bucket.
        self.counts.copy_from_slice(&self.offsets[..bucket_count]);

        for (idx, bounds) in self.cell_bounds.iter().enumerate() {
            if bounds[0] > bounds[1] {
                continue;
            }
            let proxy = idx as i32;
            for cx in bounds[0]..=bounds[1] {
                for cy in bounds[2]..=bounds[3] {
                    for cz in bounds[4]..=bounds[5] {
                        let key = pack_cell_key(cx, cy, cz);
                        let b = cell_bucket(key, shift);
                        let dst = self.counts[b] as usize;
                        self.counts[b] = dst as u32 + 1;
                        self.entries[dst] = GridEntry { cell_key: key, proxy };
                    }
                }
            }
        }
    }

    fn query_proxy_range(
        &self,
        proxies: &[Proxy],
        query_ids: &[i32],
        has_pair: &(impl Fn(i32, i32) -> bool + Sync),
        out_keys: &mut Vec<u64>,
    ) {
        let shift = self.bucket_shift;
        for &q in query_ids {
            let qi = q as usize;
            let a = &proxies[qi];
            let bounds = self.cell_bounds[qi];
            if bounds[0] > bounds[1] {
                for (j, b) in proxies.iter().enumerate() {
                    let ji = j as i32;
                    if ji != q && can_pair(a, b) && !has_pair(q, ji) {
                        out_keys.push(pack_pair_key(q, ji));
                    }
                }
            } else {
                for cx in bounds[0]..=bounds[1] {
                    for cy in bounds[2]..=bounds[3] {
                        for cz in bounds[4]..=bounds[5] {
                            let key = pack_cell_key(cx, cy, cz);
                            let bucket = cell_bucket(key, shift);
                            let start = self.offsets[bucket] as usize;
                            let end = self.offsets[bucket + 1] as usize;
                            for entry in &self.entries[start..end] {
                                if entry.cell_key == key && entry.proxy != q {
                                    let j = entry.proxy;
                                    if can_pair(a, &proxies[j as usize]) && !has_pair(q, j) {
                                        out_keys.push(pack_pair_key(q, j));
                                    }
                                }
                            }
                        }
                    }
                }
                for &ov in &self.oversized {
                    if ov != q && can_pair(a, &proxies[ov as usize]) && !has_pair(q, ov) {
                        out_keys.push(pack_pair_key(q, ov));
                    }
                }
            }
        }
    }

    /// Find every new candidate pair involving at least one proxy in `query_ids`, filtering out
    /// pairs where `has_pair(i, j)` already holds.
    ///
    /// Runs across `worker_count` workers on `executor` when `worker_count > 1`, then merges,
    /// sorts and deduplicates the pair keys so the output is independent of thread count and
    /// matches [`AllPairs`].
    pub(crate) fn find_new_pairs(
        &mut self,
        proxies: &[Proxy],
        query_ids: &[i32],
        executor: &dyn TaskExecutor,
        worker_count: usize,
        has_pair: impl Fn(i32, i32) -> bool + Sync,
        out: &mut Vec<(i32, i32)>,
    ) {
        out.clear();
        if proxies.len() < 2 || query_ids.is_empty() {
            return;
        }
        self.rebuild(proxies);

        let workers = worker_count.clamp(1, executor.max_concurrency().clamp(1, MAX_WORKERS));
        let mut keys = Vec::new();
        if workers <= 1 || query_ids.len() <= 64 {
            self.query_proxy_range(proxies, query_ids, &has_pair, &mut keys);
        } else {
            let (block_size, block_count, task_count) = block_partition(query_ids.len(), 64, workers);
            let next_block = AtomicUsize::new(0);
            let collected: Mutex<Vec<(usize, Vec<u64>)>> = Mutex::new(Vec::with_capacity(task_count));
            executor.run_workers(task_count, &|worker_index| {
                let mut local = Vec::new();
                loop {
                    let block = next_block.fetch_add(1, Ordering::Relaxed);
                    if block >= block_count {
                        break;
                    }
                    let start = block * block_size;
                    let end = (start + block_size).min(query_ids.len());
                    self.query_proxy_range(proxies, &query_ids[start..end], &has_pair, &mut local);
                }
                if !local.is_empty() {
                    let mut guard = collected.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push((worker_index, local));
                }
            });
            let mut batches = collected.into_inner().unwrap_or_else(|e| e.into_inner());
            batches.sort_unstable_by_key(|(w, _)| *w);
            for (_, batch) in batches {
                keys.extend_from_slice(&batch);
            }
        }

        keys.sort_unstable();
        keys.dedup();
        out.reserve(keys.len());
        for key in keys {
            out.push(unpack_pair_key(key));
        }
    }
}

impl BroadPhase for SpatialGrid {
    fn find_pairs(&mut self, proxies: &[Proxy], out: &mut Vec<(i32, i32)>) {
        let all: Vec<i32> = (0..proxies.len() as i32).collect();
        self.find_new_pairs(proxies, &all, &SerialExecutor, 1, |_, _| false, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linalg::Vec3;

    fn proxy(x: f32, y: f32, r: f32, awake: bool, dynamic: bool) -> Proxy {
        let e = Vec3::new(r, r, r);
        let c = Vec3::new(x, y, 0.0);
        Proxy {
            fat_aabb: Aabb {
                lower: c - e,
                upper: c + e,
            },
            awake,
            dynamic,
            query_only: false,
        }
    }

    #[test]
    fn sweep_matches_all_pairs() {
        let mut proxies = vec![proxy(0.0, 0.0, 100.0, false, false)];
        // A deterministic scatter with repeated lower-x values.
        let mut s = 12345u32;
        for _ in 0..300 {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let x = (s >> 8) as f32 / (1 << 24) as f32 * 20.0;
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let y = (s >> 8) as f32 / (1 << 24) as f32 * 20.0;
            let awake = (s >> 16) & 1 == 0;
            let x = (x * 4.0).floor() / 4.0;
            proxies.push(proxy(x, y, 0.6, awake, true));
        }
        let mut a = Vec::new();
        let mut b = Vec::new();
        let mut c = Vec::new();
        AllPairs.find_pairs(&proxies, &mut a);
        SweepX::default().find_pairs(&proxies, &mut b);
        SpatialGrid::default().find_pairs(&proxies, &mut c);
        assert!(!a.is_empty());
        assert_eq!(a, b);
        assert_eq!(a, c);
    }

    #[test]
    fn spatial_grid_matches_all_pairs_with_half_space_and_negatives() {
        let mut proxies = vec![
            Proxy {
                fat_aabb: Aabb {
                    lower: Vec3::new(-1.0e18, -1.0e18, -1.0e18),
                    upper: Vec3::new(1.0e18, 0.0, 1.0e18),
                },
                awake: false,
                dynamic: false,
                query_only: false,
            },
            proxy(0.0, -5.0, 200.0, false, false),
        ];
        let mut s = 98765u32;
        for _ in 0..250 {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let x = ((s >> 8) as f32 / (1 << 24) as f32 - 0.5) * 30.0;
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let y = ((s >> 8) as f32 / (1 << 24) as f32 - 0.5) * 10.0;
            let awake = (s >> 16) & 3 != 0;
            let dynamic = (s >> 18) & 7 != 0;
            proxies.push(proxy(x, y, 0.75, awake, dynamic));
        }
        let mut expected = Vec::new();
        let mut got = Vec::new();
        AllPairs.find_pairs(&proxies, &mut expected);
        SpatialGrid::default().find_pairs(&proxies, &mut got);
        assert!(!expected.is_empty());
        assert_eq!(expected, got);
    }

    #[test]
    fn sleeping_and_static_pairs_are_skipped() {
        let proxies = [
            proxy(0.0, 0.0, 1.0, false, true),
            proxy(0.5, 0.0, 1.0, false, true),
            proxy(0.2, 0.0, 1.0, false, false),
        ];
        let mut out = Vec::new();
        AllPairs.find_pairs(&proxies, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn query_only_never_pairs() {
        let mut proxies = [
            proxy(0.0, 0.0, 1.0, true, true),
            proxy(0.5, 0.0, 1.0, true, true),
            proxy(0.2, 0.0, 1.0, true, false),
        ];
        proxies[1].query_only = true;
        let mut a = Vec::new();
        let mut b = Vec::new();
        AllPairs.find_pairs(&proxies, &mut a);
        SweepX::default().find_pairs(&proxies, &mut b);
        assert_eq!(a, vec![(0, 2)]);
        assert_eq!(a, b);
    }
}
