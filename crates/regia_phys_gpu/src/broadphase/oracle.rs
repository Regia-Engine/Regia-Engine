// SPDX-License-Identifier: MPL-2.0
//! CPU oracle for the tier-1 LBVH broadphase (Morton 1966, Lauterbach et al. 2009, Karras 2012)
//! and static BVH overlap verification (spec 146 § 4 item 2, § 10; ADR-15690).
//!
//! All quantization, Karras range/split rules, level-by-level refit semantics, and closed AABB
//! overlap rules match the WGSL compute shaders (`broadphase_*.wgsl`) so GPU pair lists can be
//! verified bit-for-bit against this oracle on any device.

use crate::broadphase::static_bvh::StaticBvhHostData;
use crate::broadphase::{
    BroadphaseConfig, BroadphaseFlags, FLAG_PAIR_OVERFLOW, FLAG_REFIT_INCOMPLETE, FLAG_STACK_OVERFLOW,
    LEAF_BIT, MAX_LBVH_BODIES, StaticPair, TRAVERSAL_STACK_DEPTH,
};
use crate::layout::{
    BODY_TYPE_DYNAMIC, GpuAabb, GpuDynamics, GpuFlags, GpuInvMassInertia, GpuQuat, GpuShapeRecord, GpuSleep,
    GpuVec4, SHAPE_KIND_BOX, SHAPE_KIND_CAPSULE, SHAPE_KIND_CONVEX, SHAPE_KIND_SPHERE, SLEEP_STATE_AWAKE,
    SlotOwnership, SoaHostBuffers,
};

/// Minimum domain span used when all bodies share a coordinate on an axis.
const SPAN_EPS: f32 = 1.0e-6;
/// Maximum 10-bit quantized axis coordinate.
const AXIS_MAX: u32 = 1023;

/// Axis-aligned bounding box with closed overlap semantics (`min <= max` on every axis).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BroadphaseAabb {
    /// Lower corner `[x, y, z]`.
    pub min: [f32; 3],
    /// Upper corner `[x, y, z]`.
    pub max: [f32; 3],
}

impl BroadphaseAabb {
    /// Componentwise union of two boxes (copies component values without rounding).
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            min: [
                self.min[0].min(other.min[0]),
                self.min[1].min(other.min[1]),
                self.min[2].min(other.min[2]),
            ],
            max: [
                self.max[0].max(other.max[0]),
                self.max[1].max(other.max[1]),
                self.max[2].max(other.max[2]),
            ],
        }
    }

    /// Closed AABB overlap test (`min <= max` on every axis; shared faces and corners overlap).
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        self.min[0] <= other.max[0]
            && other.min[0] <= self.max[0]
            && self.min[1] <= other.max[1]
            && other.min[1] <= self.max[1]
            && self.min[2] <= other.max[2]
            && other.min[2] <= self.max[2]
    }

    /// Sphere bounds expanded symmetrically by `radius`.
    #[must_use]
    pub fn from_sphere(center: [f32; 3], radius: f32) -> Self {
        Self {
            min: [center[0] - radius, center[1] - radius, center[2] - radius],
            max: [center[0] + radius, center[1] + radius, center[2] + radius],
        }
    }

    /// Axis-aligned box bounds from center and per-axis half-extents.
    #[must_use]
    pub fn from_box(center: [f32; 3], half: [f32; 3]) -> Self {
        Self {
            min: [center[0] - half[0], center[1] - half[1], center[2] - half[2]],
            max: [center[0] + half[0], center[1] + half[1], center[2] + half[2]],
        }
    }
}

/// Output of [`cpu_lbvh_broadphase`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuLbvhOutput {
    /// Sorted overlapping pairs `(a, b)` with `a < b` (empty if `!flags.is_trusted()`).
    pub pairs: Vec<(u32, u32)>,
    /// Longest root-to-leaf node count (`0` when `n < 2`).
    pub depth: u32,
    /// True when `n < 2` or the root node finished refitting within `config.refit_rounds`.
    pub root_ready: bool,
    /// Broadphase overflow / incomplete-refit flags.
    pub flags: BroadphaseFlags,
    /// Number of distinct leaves reachable from the root (`n` when `n >= 2`, else `0`).
    pub leaves_reached: usize,
}

/// Quantize `p` into `0..=1023` across `[lo, hi]`.
///
/// Exact operation order:
/// 1. If any of `p`, `lo`, or `hi` is non-finite (`NaN`, `+inf`, `-inf`), return `0`.
/// 2. `span = max(hi - lo, 1e-6)`.
/// 3. `t = clamp((p - lo) / span, 0.0, 1.0)`.
/// 4. `scaled = floor(t * 1023.0)`; if non-finite or `<= 0.0`, return `0`; else `min(scaled as u32, 1023)`.
#[must_use]
pub fn quantize_axis(p: f32, lo: f32, hi: f32) -> u32 {
    if !p.is_finite() || !lo.is_finite() || !hi.is_finite() {
        return 0;
    }
    let span = (hi - lo).max(SPAN_EPS);
    let t = ((p - lo) / span).clamp(0.0, 1.0);
    let scaled = (t * (AXIS_MAX as f32)).floor();
    if !scaled.is_finite() || scaled <= 0.0 {
        return 0;
    }
    (scaled as u32).min(AXIS_MAX)
}

fn expand10(v: u32) -> u32 {
    let mut out = 0u32;
    let mut bit = 0u32;
    while bit < 10 {
        let piece = (v >> bit) & 1;
        out |= piece << (bit * 3);
        bit += 1;
    }
    out
}

/// 30-bit Morton code (10 bits per axis) for `p` inside `[lo, hi]`.
///
/// Bit `i` of `x`, `y`, and `z` lands at bit `3*i`, `3*i + 1`, and `3*i + 2`.
/// Non-finite coordinates quantize to `0`.
#[must_use]
pub fn morton_code(p: [f32; 3], lo: [f32; 3], hi: [f32; 3]) -> u32 {
    let x = expand10(quantize_axis(p[0], lo[0], hi[0]));
    let y = expand10(quantize_axis(p[1], lo[1], hi[1]));
    let z = expand10(quantize_axis(p[2], lo[2], hi[2]));
    x | (y << 1) | (z << 2)
}

/// Compute scene domain `(min, max)` on the CPU over finite body centers.
///
/// Non-finite coordinates are ignored; axes with no finite centers default to `[0.0, 1.0]`.
#[must_use]
pub fn center_bounds_from_positions(positions: &[GpuVec4]) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    let mut seen = [false; 3];
    for pos in positions {
        for axis in 0..3 {
            let v = pos.data[axis];
            if v.is_finite() {
                if !seen[axis] {
                    lo[axis] = v;
                    hi[axis] = v;
                    seen[axis] = true;
                } else {
                    lo[axis] = lo[axis].min(v);
                    hi[axis] = hi[axis].max(v);
                }
            }
        }
    }
    for ((low, high), &ok) in lo.iter_mut().zip(hi.iter_mut()).zip(&seen) {
        if !ok {
            *low = 0.0;
            *high = 1.0;
        }
    }
    (lo, hi)
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn quat_rotate(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let s = q[3];
    let t1 = cross3(qv, v);
    let t2 = [t1[0] + s * v[0], t1[1] + s * v[1], t1[2] + s * v[2]];
    let t3 = cross3(qv, t2);
    [v[0] + 2.0 * t3[0], v[1] + 2.0 * t3[1], v[2] + 2.0 * t3[2]]
}

fn rotated_box_extents(q: [f32; 4], half: [f32; 3]) -> [f32; 3] {
    if q[0] == 0.0 && q[1] == 0.0 && q[2] == 0.0 {
        return half;
    }
    let (x, y, z, w) = (q[0], q[1], q[2], q[3]);
    let r00 = (1.0 - 2.0 * (y * y + z * z)).abs();
    let r01 = (2.0 * (x * y - w * z)).abs();
    let r02 = (2.0 * (x * z + w * y)).abs();
    let r10 = (2.0 * (x * y + w * z)).abs();
    let r11 = (1.0 - 2.0 * (x * x + z * z)).abs();
    let r12 = (2.0 * (y * z - w * x)).abs();
    let r20 = (2.0 * (x * z - w * y)).abs();
    let r21 = (2.0 * (y * z + w * x)).abs();
    let r22 = (1.0 - 2.0 * (x * x + y * y)).abs();
    [
        r00 * half[0] + r01 * half[1] + r02 * half[2],
        r10 * half[0] + r11 * half[1] + r12 * half[2],
        r20 * half[0] + r21 * half[1] + r22 * half[2],
    ]
}

/// Compute world AABBs for every slot in `host` using the exact same rules as `broadphase_morton.wgsl`.
#[must_use]
pub fn compute_soa_aabbs(host: &SoaHostBuffers) -> Vec<BroadphaseAabb> {
    let n = host.len();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let pos = [
            host.position[i].data[0],
            host.position[i].data[1],
            host.position[i].data[2],
        ];
        let q = host.orientation[i].data;
        let kind = host.flags[i].shape_kind;
        let shp = host.shape[i];
        let aabb = match kind {
            SHAPE_KIND_SPHERE => {
                let r = f32::from_bits(shp.words[0]);
                let c = if shp.words[1] != 0 || shp.words[2] != 0 || shp.words[3] != 0 {
                    let local_c = [
                        f32::from_bits(shp.words[1]),
                        f32::from_bits(shp.words[2]),
                        f32::from_bits(shp.words[3]),
                    ];
                    let rot = quat_rotate(q, local_c);
                    [pos[0] + rot[0], pos[1] + rot[1], pos[2] + rot[2]]
                } else {
                    pos
                };
                BroadphaseAabb::from_sphere(c, r)
            }
            SHAPE_KIND_CAPSULE => {
                let r = f32::from_bits(shp.words[0]);
                let hh = f32::from_bits(shp.words[1]);
                let axis = quat_rotate(q, [0.0, hh, 0.0]);
                let ext = [axis[0].abs() + r, axis[1].abs() + r, axis[2].abs() + r];
                BroadphaseAabb::from_box(pos, ext)
            }
            SHAPE_KIND_BOX => {
                let half = [
                    f32::from_bits(shp.words[0]),
                    f32::from_bits(shp.words[1]),
                    f32::from_bits(shp.words[2]),
                ];
                let ext = rotated_box_extents(q, half);
                BroadphaseAabb::from_box(pos, ext)
            }
            SHAPE_KIND_CONVEX => {
                let (first, count) = shp.convex_span();
                let start = first as usize;
                let end = start
                    .saturating_add(count as usize)
                    .min(host.convex_vertices.len());
                if start < end {
                    let v0 = host.convex_vertices[start].data;
                    let r0 = quat_rotate(q, [v0[0], v0[1], v0[2]]);
                    let p0 = [pos[0] + r0[0], pos[1] + r0[1], pos[2] + r0[2]];
                    let mut lo = p0;
                    let mut hi = p0;
                    for vert in &host.convex_vertices[(start + 1)..end] {
                        let rv = quat_rotate(q, [vert.data[0], vert.data[1], vert.data[2]]);
                        let pv = [pos[0] + rv[0], pos[1] + rv[1], pos[2] + rv[2]];
                        for ((low, high), coord) in lo.iter_mut().zip(hi.iter_mut()).zip(pv) {
                            *low = low.min(coord);
                            *high = high.max(coord);
                        }
                    }
                    BroadphaseAabb { min: lo, max: hi }
                } else {
                    BroadphaseAabb { min: pos, max: pos }
                }
            }
            _ => BroadphaseAabb { min: pos, max: pos },
        };
        out.push(aabb);
    }
    out
}

/// Brute-force `O(n^2)` closed-overlap pair finder returning sorted `(a, b)` with `a < b`.
#[must_use]
pub fn brute_pairs(aabbs: &[BroadphaseAabb]) -> Vec<(u32, u32)> {
    let mut pairs = Vec::new();
    for (i, left) in aabbs.iter().enumerate() {
        for (j, right) in aabbs.iter().enumerate().skip(i + 1) {
            if left.overlaps(*right) {
                pairs.push((i as u32, j as u32));
            }
        }
    }
    pairs
}

/// Exact `O(n log n + k)` 1D sweep-and-prune closed-overlap oracle returning sorted `(a, b)` with `a < b`.
///
/// Shares no code with Morton/Karras LBVH and produces the exact same pair set as [`brute_pairs`]
/// for all AABBs (including touching faces, 1-ULP gaps, and NaN rejection).
#[must_use]
pub fn sweep_pairs(aabbs: &[BroadphaseAabb]) -> Vec<(u32, u32)> {
    let mut order: Vec<(f32, u32)> = aabbs
        .iter()
        .enumerate()
        .filter_map(|(idx, b)| {
            if b.min.iter().any(|v| v.is_nan()) || b.max.iter().any(|v| v.is_nan()) {
                None
            } else {
                Some((b.min[0], idx as u32))
            }
        })
        .collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut pairs = Vec::new();
    for (pos_i, &(_, idx_a)) in order.iter().enumerate() {
        let a = aabbs[idx_a as usize];
        for &(min_b_x, idx_b) in order.iter().skip(pos_i + 1) {
            if min_b_x > a.max[0] {
                break;
            }
            let b = aabbs[idx_b as usize];
            if a.overlaps(b) {
                let (lo, hi) = if idx_a < idx_b {
                    (idx_a, idx_b)
                } else {
                    (idx_b, idx_a)
                };
                pairs.push((lo, hi));
            }
        }
    }
    pairs.sort_unstable();
    pairs
}

#[derive(Clone, Copy)]
struct CpuNode {
    left: i32,
    right: i32,
    parent: i32,
}

fn delta(codes: &[u32], i: i64, j: i64) -> i32 {
    if j < 0 || j >= codes.len() as i64 {
        return -1;
    }
    let a = codes[i as usize];
    let b = codes[j as usize];
    if a == b {
        32 + ((i as u32) ^ (j as u32)).leading_zeros() as i32
    } else {
        (a ^ b).leading_zeros() as i32
    }
}

fn range_end(codes: &[u32], i: i64) -> (i64, i64, i64) {
    let d = if delta(codes, i, i + 1) >= delta(codes, i, i - 1) {
        1
    } else {
        -1
    };
    let delta_min = delta(codes, i, i - d);
    let mut l_max = 2i64;
    let mut guard = 0;
    while delta(codes, i, i + l_max * d) > delta_min {
        if l_max > codes.len() as i64 {
            break;
        }
        l_max = l_max.saturating_mul(2);
        guard += 1;
        if guard > 32 {
            break;
        }
    }
    let mut len = 0i64;
    let mut step = l_max / 2;
    while step >= 1 {
        if delta(codes, i, i + (len + step) * d) > delta_min {
            len += step;
        }
        step /= 2;
    }
    (i + len * d, len, d)
}

fn split_gamma(codes: &[u32], i: i64, j: i64, len: i64, d: i64) -> i64 {
    let delta_node = delta(codes, i, j);
    let mut s = 0i64;
    let mut t = len;
    loop {
        t = (t + 1) >> 1;
        if delta(codes, i, i + (s + t) * d) > delta_node {
            s += t;
        }
        if t <= 1 {
            break;
        }
    }
    i + s * d + d.min(0)
}

/// CPU Karras 2012 LBVH oracle with level-by-level refit honoring `config.refit_rounds`, fixed
/// stack depth 128, and pair cap `16 * N` (min 64).
#[must_use]
pub fn cpu_lbvh_broadphase(host: &SoaHostBuffers, config: BroadphaseConfig) -> CpuLbvhOutput {
    let n = host.len();
    if n < 2 || n > MAX_LBVH_BODIES as usize {
        return CpuLbvhOutput {
            pairs: Vec::new(),
            depth: 0,
            root_ready: n < 2,
            flags: if n > MAX_LBVH_BODIES as usize {
                BroadphaseFlags(FLAG_PAIR_OVERFLOW)
            } else {
                BroadphaseFlags::EMPTY
            },
            leaves_reached: 0,
        };
    }

    let aabbs = compute_soa_aabbs(host);
    let (scene_min, scene_max) = config
        .scene_bounds_override
        .unwrap_or_else(|| center_bounds_from_positions(&host.position));

    let mut order: Vec<(u32, u32)> = host
        .position
        .iter()
        .enumerate()
        .map(|(idx, pos)| {
            let p = [pos.data[0], pos.data[1], pos.data[2]];
            (morton_code(p, scene_min, scene_max), idx as u32)
        })
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let codes: Vec<u32> = order.iter().map(|p| p.0).collect();

    let n_internal = n - 1;
    let mut nodes = vec![
        CpuNode {
            left: -1,
            right: -1,
            parent: -1,
        };
        n_internal
    ];
    for i in 0..n_internal {
        let (j, len, d) = range_end(&codes, i as i64);
        let gamma = split_gamma(&codes, i as i64, j, len, d);
        let lo = (i as i64).min(j);
        let hi = (i as i64).max(j);
        let left_leaf = gamma == lo;
        let right_leaf = gamma + 1 == hi;
        let left = if left_leaf {
            LEAF_BIT | (gamma as i32)
        } else {
            gamma as i32
        };
        let right = if right_leaf {
            LEAF_BIT | ((gamma + 1) as i32)
        } else {
            (gamma + 1) as i32
        };
        nodes[i].left = left;
        nodes[i].right = right;
        if !left_leaf {
            nodes[left as usize].parent = i as i32;
        }
        if !right_leaf {
            nodes[right as usize].parent = i as i32;
        }
    }

    let root = nodes.iter().position(|node| node.parent < 0).unwrap_or(0) as i32;

    // Measure tree depth and verify every leaf is reachable from the root.
    let mut depth = 0u32;
    let mut leaves_reached = 0usize;
    let mut walk = vec![(root, 1u32)];
    while let Some((enc, d)) = walk.pop() {
        depth = depth.max(d);
        if (enc & LEAF_BIT) != 0 {
            leaves_reached += 1;
        } else {
            let node = nodes[enc as usize];
            walk.push((node.left, d + 1));
            walk.push((node.right, d + 1));
        }
    }

    // Level-by-level refit matching the GPU pass-barrier semantics.
    let mut internal_aabbs = vec![BroadphaseAabb::default(); n_internal];
    let mut ready = vec![false; n_internal];
    for _ in 0..config.refit_rounds {
        let prev_ready = ready.clone();
        for (i, &already) in prev_ready.iter().enumerate() {
            if already {
                continue;
            }
            let left = nodes[i].left;
            let right = nodes[i].right;
            let left_ok = (left & LEAF_BIT) != 0 || prev_ready[left as usize];
            let right_ok = (right & LEAF_BIT) != 0 || prev_ready[right as usize];
            if !left_ok || !right_ok {
                continue;
            }
            let box_of = |enc: i32| {
                if (enc & LEAF_BIT) != 0 {
                    let slot = (enc & 0x3fff_ffff) as usize;
                    aabbs[order[slot].1 as usize]
                } else {
                    internal_aabbs[enc as usize]
                }
            };
            internal_aabbs[i] = box_of(left).union(box_of(right));
            ready[i] = true;
        }
    }

    let root_ready = ready[root as usize];
    if !root_ready {
        return CpuLbvhOutput {
            pairs: Vec::new(),
            depth,
            root_ready: false,
            flags: BroadphaseFlags(FLAG_REFIT_INCOMPLETE),
            leaves_reached,
        };
    }

    let max_pairs = config.effective_max_pairs(n as u32) as usize;
    let mut flags = 0u32;
    let mut pairs = Vec::new();
    for &(_, self_body) in &order {
        let self_box = aabbs[self_body as usize];
        let mut stack = [0i32; TRAVERSAL_STACK_DEPTH as usize];
        let mut sp = 1usize;
        stack[0] = root;
        while sp > 0 {
            sp -= 1;
            let enc = stack[sp];
            if (enc & LEAF_BIT) != 0 {
                let slot = (enc & 0x3fff_ffff) as usize;
                let other = order[slot].1;
                if other > self_body && self_box.overlaps(aabbs[other as usize]) {
                    if pairs.len() < max_pairs {
                        pairs.push((self_body, other));
                    } else {
                        flags |= FLAG_PAIR_OVERFLOW;
                    }
                }
            } else {
                let node_box = internal_aabbs[enc as usize];
                if self_box.overlaps(node_box) {
                    if sp + 2 > TRAVERSAL_STACK_DEPTH as usize {
                        flags |= FLAG_STACK_OVERFLOW;
                    } else {
                        let node = nodes[enc as usize];
                        stack[sp] = node.left;
                        sp += 1;
                        stack[sp] = node.right;
                        sp += 1;
                    }
                }
            }
        }
    }

    let flags = BroadphaseFlags(flags);
    if flags.any_set() {
        pairs.clear();
    } else {
        pairs.sort_unstable();
    }

    CpuLbvhOutput {
        pairs,
        depth,
        root_ready,
        flags,
        leaves_reached,
    }
}

/// Brute-force dynamic-static overlap oracle returning sorted [`StaticPair`] entries.
#[must_use]
pub fn brute_static_pairs(body_aabbs: &[BroadphaseAabb], static_bvh: &StaticBvhHostData) -> Vec<StaticPair> {
    let mut out = Vec::new();
    for (body_slot, body_box) in body_aabbs.iter().enumerate() {
        for (proxy_idx, proxy) in static_bvh.proxies.iter().enumerate() {
            let proxy_box = BroadphaseAabb {
                min: proxy.min,
                max: proxy.max,
            };
            if body_box.overlaps(proxy_box) {
                out.push(StaticPair {
                    body_slot: body_slot as u32,
                    static_proxy: proxy_idx as u32,
                });
            }
        }
    }
    out.sort_unstable();
    out
}

/// CPU static BVH traversal oracle matching `broadphase_static.wgsl`.
#[must_use]
pub fn cpu_static_broadphase(
    body_aabbs: &[BroadphaseAabb],
    static_bvh: &StaticBvhHostData,
    config: BroadphaseConfig,
) -> (Vec<StaticPair>, BroadphaseFlags) {
    if body_aabbs.is_empty() || static_bvh.nodes.is_empty() {
        return (Vec::new(), BroadphaseFlags::EMPTY);
    }
    let max_static = config.effective_max_static_pairs(body_aabbs.len() as u32) as usize;
    let mut flags = 0u32;
    let mut out = Vec::new();
    for (body_slot, body_box) in body_aabbs.iter().enumerate() {
        let mut stack = [0usize; TRAVERSAL_STACK_DEPTH as usize];
        let mut sp = 1usize;
        stack[0] = 0;
        let max_steps = static_bvh.nodes.len().saturating_mul(2).saturating_add(8);
        let mut steps = 0usize;
        while sp > 0 {
            steps += 1;
            if steps > max_steps {
                flags |= FLAG_STACK_OVERFLOW;
                break;
            }
            sp -= 1;
            let node_idx = stack[sp];
            let Some(node) = static_bvh.nodes.get(node_idx) else {
                flags |= FLAG_STACK_OVERFLOW;
                break;
            };
            let node_box = BroadphaseAabb {
                min: node.min,
                max: node.max,
            };
            if !body_box.overlaps(node_box) {
                continue;
            }
            if node.is_leaf() {
                let start = node.proxy_offset as usize;
                let end = start
                    .saturating_add(node.proxy_count() as usize)
                    .min(static_bvh.proxies.len());
                for proxy_idx in start..end {
                    let proxy = static_bvh.proxies[proxy_idx];
                    let proxy_box = BroadphaseAabb {
                        min: proxy.min,
                        max: proxy.max,
                    };
                    if body_box.overlaps(proxy_box) {
                        if out.len() < max_static {
                            out.push(StaticPair {
                                body_slot: body_slot as u32,
                                static_proxy: proxy_idx as u32,
                            });
                        } else {
                            flags |= FLAG_PAIR_OVERFLOW;
                        }
                    }
                }
            } else if sp + 2 > TRAVERSAL_STACK_DEPTH as usize {
                flags |= FLAG_STACK_OVERFLOW;
            } else {
                stack[sp] = node_idx + node.right_child_offset() as usize;
                sp += 1;
                stack[sp] = node_idx + 1;
                sp += 1;
            }
        }
    }
    let flags = BroadphaseFlags(flags);
    if flags.any_set() {
        out.clear();
    } else {
        out.sort_unstable();
    }
    (out, flags)
}

/// Build the spike checksum scene (`scattered(n, seed)` integrated in `x, y, z` order by
/// `center[k] += velocity[k] * dt`) directly as dense [`SoaHostBuffers`].
///
/// Even indices are spheres (`r = 0.45`); odd indices are boxes (`half = [0.38, 0.36, 0.40]`).
/// Orientations are identity. At `dt = 1/60`, `seed = 1`:
/// - `n = 10_000` -> `38_908` pairs
/// - `n = 100_000` -> `406_839` pairs
/// - `n = 500_000` -> `2_061_375` pairs
#[must_use]
pub fn spike_scattered_soa(n: usize, seed: u32, dt: f32) -> SoaHostBuffers {
    let side = (0.55 * n as f32).cbrt().max(1.0);
    let mut state = seed.max(1);
    let mut host = SoaHostBuffers {
        position: Vec::with_capacity(n),
        orientation: Vec::with_capacity(n),
        linear_velocity: Vec::with_capacity(n),
        angular_velocity: Vec::with_capacity(n),
        inv_mass_inertia: Vec::with_capacity(n),
        flags: Vec::with_capacity(n),
        shape: Vec::with_capacity(n),
        aabb: Vec::with_capacity(n),
        convex_vertices: Vec::new(),
        dynamics: Vec::with_capacity(n),
        sleep: Vec::with_capacity(n),
        query_masks: vec![1; n],
        slot_ownership: vec![SlotOwnership::GpuTier; n],
        side_table: Default::default(),
        dropped_stale_records: 0,
    };
    for i in 0..n {
        let mut center = [
            xorshift_unit(&mut state) * side,
            xorshift_unit(&mut state) * side,
            xorshift_unit(&mut state) * side,
        ];
        let velocity = [
            (xorshift_unit(&mut state) - 0.5) * 0.2,
            (xorshift_unit(&mut state) - 0.5) * 0.2,
            (xorshift_unit(&mut state) - 0.5) * 0.2,
        ];
        // Spike integrate order: center[k] += velocity[k] * dt, x then y then z.
        for (c, v) in center.iter_mut().zip(velocity) {
            *c += v * dt;
        }
        let (shape_kind, shape) = if i.is_multiple_of(2) {
            (SHAPE_KIND_SPHERE, GpuShapeRecord::sphere(0.45, [0.0; 3]))
        } else {
            (SHAPE_KIND_BOX, GpuShapeRecord::box_extents(0.38, 0.36, 0.40))
        };
        host.position.push(GpuVec4::from_xyz(center));
        host.orientation.push(GpuQuat::default());
        host.linear_velocity.push(GpuVec4::from_xyz(velocity));
        host.angular_velocity.push(GpuVec4::default());
        host.inv_mass_inertia.push(GpuInvMassInertia {
            data: [1.0, 1.0, 1.0, 1.0],
        });
        host.flags.push(GpuFlags {
            body_type: BODY_TYPE_DYNAMIC,
            shape_kind,
            sleep_state: SLEEP_STATE_AWAKE,
            color_hint: 0,
        });
        host.shape.push(shape);
        host.aabb.push(GpuAabb::default());
        host.dynamics.push(GpuDynamics::default());
        host.sleep.push(GpuSleep::default());
    }
    host
}

fn xorshift_unit(state: &mut u32) -> f32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    ((x >> 8) as f32) / 16_777_216.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::GpuPhysicsError;

    fn sphere_soa(centers_and_radii: &[([f32; 3], f32)]) -> SoaHostBuffers {
        let mut host = SoaHostBuffers::default();
        for &(center, radius) in centers_and_radii {
            host.position.push(GpuVec4::from_xyz(center));
            host.orientation.push(GpuQuat::default());
            host.linear_velocity.push(GpuVec4::default());
            host.angular_velocity.push(GpuVec4::default());
            host.inv_mass_inertia.push(GpuInvMassInertia { data: [1.0; 4] });
            host.flags.push(GpuFlags {
                body_type: BODY_TYPE_DYNAMIC,
                shape_kind: SHAPE_KIND_SPHERE,
                sleep_state: SLEEP_STATE_AWAKE,
                color_hint: 0,
            });
            host.shape.push(GpuShapeRecord::sphere(radius, [0.0; 3]));
            host.aabb.push(GpuAabb::default());
            host.dynamics.push(GpuDynamics::default());
            host.sleep.push(GpuSleep::default());
        }
        host
    }

    #[test]
    fn morton_quantizes_endpoints_and_non_finite_to_zero() {
        assert_eq!(quantize_axis(0.0, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(1.0, 0.0, 1.0), 1023);
        assert_eq!(quantize_axis(0.5, 0.0, 1.0), 511);
        assert_eq!(quantize_axis(-5.0, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(5.0, 0.0, 1.0), 1023);
        assert_eq!(quantize_axis(3.0, 3.0, 3.0), 0);
        assert_eq!(quantize_axis(f32::NAN, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(f32::INFINITY, 0.0, 1.0), 0);
        assert_eq!(quantize_axis(f32::NEG_INFINITY, 0.0, 1.0), 0);
        assert_eq!(
            morton_code([f32::NAN, f32::INFINITY, f32::NEG_INFINITY], [0.0; 3], [1.0; 3]),
            0
        );
    }

    #[test]
    fn cpu_lbvh_matches_brute_and_sweep_on_scattered() {
        let host = spike_scattered_soa(1_000, 1, 1.0 / 60.0);
        let aabbs = compute_soa_aabbs(&host);
        let brute = brute_pairs(&aabbs);
        let sweep = sweep_pairs(&aabbs);
        assert_eq!(sweep, brute);
        let lbvh = cpu_lbvh_broadphase(&host, BroadphaseConfig::default());
        assert!(lbvh.flags.is_trusted());
        assert!(lbvh.root_ready);
        assert_eq!(lbvh.leaves_reached, 1_000);
        assert_eq!(lbvh.pairs, brute);
    }

    #[test]
    fn cpu_lbvh_sets_refit_incomplete_and_pair_overflow_flags() {
        // Equal-code 16 spheres -> 120 pairs.
        let host = sphere_soa(&vec![([1.0, 2.0, 3.0], 0.5); 16]);
        let ok = cpu_lbvh_broadphase(&host, BroadphaseConfig::default());
        assert!(ok.flags.is_trusted());
        assert_eq!(ok.pairs.len(), 120);
        assert_eq!(ok.leaves_reached, 16);

        // Force refit budget to 1 -> incomplete refit (bit 2), empty pairs, solver returns BodyCap.
        let short = cpu_lbvh_broadphase(
            &host,
            BroadphaseConfig {
                refit_rounds: 1,
                ..BroadphaseConfig::default()
            },
        );
        assert!(!short.root_ready);
        assert!(short.flags.refit_incomplete());
        assert!(short.pairs.is_empty());
        assert_eq!(short.flags.validate_for_solver(), Err(GpuPhysicsError::BodyCap));

        // Force pair cap below 120 -> pair overflow (bit 1), empty pairs, solver returns BodyCap.
        let over = cpu_lbvh_broadphase(
            &host,
            BroadphaseConfig {
                max_pairs_override: Some(64),
                ..BroadphaseConfig::default()
            },
        );
        assert!(over.flags.pair_overflow());
        assert!(over.pairs.is_empty());
        assert_eq!(over.flags.validate_for_solver(), Err(GpuPhysicsError::BodyCap));
    }

    #[test]
    fn checksum_10k_matches_spike_pair_count() {
        let host = spike_scattered_soa(10_000, 1, 1.0 / 60.0);
        let aabbs = compute_soa_aabbs(&host);
        let sweep = sweep_pairs(&aabbs);
        assert_eq!(sweep.len(), 38_908);
        let lbvh = cpu_lbvh_broadphase(&host, BroadphaseConfig::default());
        assert!(lbvh.flags.is_trusted());
        assert_eq!(lbvh.pairs, sweep);
    }
}
