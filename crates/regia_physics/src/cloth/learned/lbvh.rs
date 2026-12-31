// SPDX-License-Identifier: MPL-2.0
//! Linear bounding volume hierarchy for the learned cloth broad phase (spec 55 § 11.5).
//!
//! The tree is the binary radix tree of Karras 2012 over 30-bit Morton codes of the primitive box centers.
//! Primitives are sorted by `(code, primitive index)` with a stable least-significant-digit radix sort, so
//! the tree topology is the same on every run and on every backend. Internal nodes occupy
//! `0..n - 1`, leaves `n - 1..2n - 1` in sorted order, and node `0` is always the root (a lone primitive is
//! a single leaf at node `0`).
//!
//! [`Lbvh`] and the optional `GpuLbvh` compute the same boxes, Morton codes, stable radix order and
//! topology. The CPU refits whole boxes sequentially. GPU workers exchange each extremum independently
//! so a parent never relies on the visibility of a sibling's writes (ADR-17444).

use glam::Vec3;

/// `right` value of a leaf node, and the parent of the root.
pub const LBVH_LEAF: u32 = u32::MAX;

/// Entries of the fixed traversal stack.
///
/// A radix tree over 30-bit codes with an 18-bit index tie-break is at most 48 levels deep, and a
/// depth-first walk that pushes both children holds at most `depth + 1` entries.
pub const LBVH_STACK_DEPTH: usize = 64;

/// Bits of a Morton code (10 per axis).
pub const LBVH_MORTON_BITS: u32 = 30;

/// Bits sorted per radix pass.
pub const LBVH_SORT_DIGIT_BITS: u32 = 5;

/// Radix passes that cover a whole Morton code.
pub const LBVH_SORT_PASSES: u32 = LBVH_MORTON_BITS / LBVH_SORT_DIGIT_BITS;

/// Buckets of one radix pass.
pub const LBVH_SORT_BUCKETS: u32 = 1 << LBVH_SORT_DIGIT_BITS;

/// Keys one compute invocation histograms and scatters in a radix pass.
pub const LBVH_SORT_BLOCK: u32 = 256;

/// Largest primitive count of one tree (keeps the index tie-break within 18 bits).
pub const MAX_LBVH_PRIMITIVES: u32 = 1 << 18;

/// An axis-aligned box in `f32`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aabb {
    /// Smallest corner.
    pub min: Vec3,
    /// Largest corner.
    pub max: Vec3,
}

impl Aabb {
    /// The empty box: the identity of [`Aabb::union`].
    pub const EMPTY: Self = Self {
        min: Vec3::INFINITY,
        max: Vec3::NEG_INFINITY,
    };

    /// The smallest box around `points` ([`Aabb::EMPTY`] for no points).
    #[must_use]
    pub fn from_points(points: &[Vec3]) -> Self {
        let mut out = Self::EMPTY;
        for p in points {
            out.min = out.min.min(*p);
            out.max = out.max.max(*p);
        }
        out
    }

    /// The box grown by `margin` on every side.
    #[must_use]
    pub fn inflated(self, margin: f32) -> Self {
        Self {
            min: self.min - Vec3::splat(margin),
            max: self.max + Vec3::splat(margin),
        }
    }

    /// The smallest box around both boxes.
    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// Whether the boxes share at least one point (touching boxes overlap).
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.min.cmple(other.max).all() && other.min.cmple(self.max).all()
    }

    /// Whether `other` lies inside this box.
    #[must_use]
    pub fn contains(&self, other: &Self) -> bool {
        self.min.cmple(other.min).all() && other.max.cmple(self.max).all()
    }

    /// The box center.
    #[must_use]
    pub fn center(&self) -> Vec3 {
        0.5 * (self.min + self.max)
    }

    /// The box, or a point box at the origin when a corner is not finite.
    ///
    /// A non-finite primitive must not poison the scene bounds: it is parked at the origin and the
    /// non-finite position is reported by the energy passes.
    #[must_use]
    pub fn sanitized(self) -> Self {
        if self.min.is_finite() && self.max.is_finite() {
            self
        } else {
            Self {
                min: Vec3::ZERO,
                max: Vec3::ZERO,
            }
        }
    }
}

/// One tree node as the compute passes store it (32 bytes).
///
/// An internal node holds its two child node indices. A leaf holds its primitive index in `left` and
/// [`LBVH_LEAF`] in `right`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuLbvhNode {
    /// Smallest corner of the node box.
    pub aabb_min: [f32; 3],
    /// Left child node, or the primitive index of a leaf.
    pub left: u32,
    /// Largest corner of the node box.
    pub aabb_max: [f32; 3],
    /// Right child node, or [`LBVH_LEAF`].
    pub right: u32,
}

const _: () = assert!(core::mem::size_of::<GpuLbvhNode>() == 32);

/// Uniform block of the tree-building passes (48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuLbvhParams {
    /// `[primitive_count, internal_node_count, sort_block_count, sort_shift]`.
    pub counts: [u32; 4],
    /// `[point_base, 0, 0, 0]`: index of the first vertex of this tree's mesh in the point buffer.
    pub bases: [u32; 4],
    /// `[inflate, 0, 0, 0]`: margin added to every primitive box.
    pub bounds_params: [f32; 4],
}

const _: () = assert!(core::mem::size_of::<GpuLbvhParams>() == 48);

/// Spreads the low 10 bits of `v` so that two zero bits follow each of them.
fn expand_bits_10(v: u32) -> u32 {
    let mut x = v & 0x3FF;
    x = x.wrapping_mul(0x0001_0001) & 0xFF00_00FF;
    x = x.wrapping_mul(0x0000_0101) & 0x0F00_F00F;
    x = x.wrapping_mul(0x0000_0011) & 0xC30C_30C3;
    x = x.wrapping_mul(0x0000_0005) & 0x4924_9249;
    x
}

/// The 30-bit Morton code of a point in the unit cube (coordinates outside it are clamped).
#[must_use]
pub fn morton30(unit: Vec3) -> u32 {
    let quantize = |v: f32| (v * 1024.0).clamp(0.0, 1023.0) as u32;
    (expand_bits_10(quantize(unit.x)) << 2)
        | (expand_bits_10(quantize(unit.y)) << 1)
        | expand_bits_10(quantize(unit.z))
}

/// Maps an `f32` to a `u32` whose unsigned order is the float order (`-inf` lowest, `+inf` highest).
///
/// The scene bounds pass reduces with `atomicMin` and `atomicMax` on these words, which core WGSL allows
/// where float atomics are not.
#[must_use]
pub fn f32_to_ordered_bits(v: f32) -> u32 {
    let bits = v.to_bits();
    if bits & 0x8000_0000 != 0 {
        !bits
    } else {
        bits | 0x8000_0000
    }
}

/// Inverse of [`f32_to_ordered_bits`].
#[must_use]
pub fn ordered_bits_to_f32(word: u32) -> f32 {
    if word & 0x8000_0000 != 0 {
        f32::from_bits(word & 0x7FFF_FFFF)
    } else {
        f32::from_bits(!word)
    }
}

/// Stable least-significant-digit radix sort of `[code, primitive]` keys by `code`.
///
/// The keys start in primitive order, so equal codes stay ordered by primitive index.
fn radix_sort_keys(keys: &mut Vec<[u32; 2]>) {
    let mut scratch = vec![[0_u32; 2]; keys.len()];
    let mask = LBVH_SORT_BUCKETS - 1;
    for pass in 0..LBVH_SORT_PASSES {
        let shift = pass * LBVH_SORT_DIGIT_BITS;
        let mut offsets = [0_u32; LBVH_SORT_BUCKETS as usize];
        for key in keys.iter() {
            offsets[((key[0] >> shift) & mask) as usize] += 1;
        }
        let mut running = 0_u32;
        for slot in &mut offsets {
            let count = *slot;
            *slot = running;
            running += count;
        }
        for key in keys.iter() {
            let digit = ((key[0] >> shift) & mask) as usize;
            scratch[offsets[digit] as usize] = *key;
            offsets[digit] += 1;
        }
        core::mem::swap(keys, &mut scratch);
    }
}

/// Length of the common prefix of sorted keys `i` and `j`, or `-1` when `j` is out of range.
///
/// Equal codes fall back to the sorted positions, which makes every key distinct.
fn common_prefix(keys: &[[u32; 2]], i: i64, j: i64) -> i32 {
    if j < 0 || j >= keys.len() as i64 {
        return -1;
    }
    let ki = keys[i as usize][0];
    let kj = keys[j as usize][0];
    if ki == kj {
        32 + ((i as u32) ^ (j as u32)).leading_zeros() as i32
    } else {
        (ki ^ kj).leading_zeros() as i32
    }
}

/// Child node indices of internal node `i` of the radix tree over `keys` (Karras 2012, § 3).
fn radix_tree_children(keys: &[[u32; 2]], i: usize) -> (u32, u32) {
    let internal = keys.len() as i64 - 1;
    let i = i as i64;
    let d: i64 = if common_prefix(keys, i, i + 1) > common_prefix(keys, i, i - 1) {
        1
    } else {
        -1
    };
    let delta_min = common_prefix(keys, i, i - d);
    let mut l_max: i64 = 2;
    while common_prefix(keys, i, i + l_max * d) > delta_min {
        l_max *= 2;
    }
    let mut l: i64 = 0;
    let mut t = l_max / 2;
    while t >= 1 {
        if common_prefix(keys, i, i + (l + t) * d) > delta_min {
            l += t;
        }
        t /= 2;
    }
    let j = i + l * d;
    let delta_node = common_prefix(keys, i, j);
    let mut s: i64 = 0;
    let mut t = l;
    loop {
        t = (t + 1) / 2;
        if common_prefix(keys, i, i + (s + t) * d) > delta_node {
            s += t;
        }
        if t <= 1 {
            break;
        }
    }
    let gamma = i + s * d + d.min(0);
    let left = if i.min(j) == gamma {
        internal + gamma
    } else {
        gamma
    };
    let right = if i.max(j) == gamma + 1 {
        internal + gamma + 1
    } else {
        gamma + 1
    };
    (left as u32, right as u32)
}

/// CPU reference tree. See the module docs for the node layout.
#[derive(Clone, Debug, Default)]
pub struct Lbvh {
    /// `2n - 1` nodes: internal nodes first, then the leaves in sorted order.
    pub nodes: Vec<GpuLbvhNode>,
    /// Parent of every node ([`LBVH_LEAF`] for the root).
    pub parents: Vec<u32>,
    /// `[morton_code, primitive]` in sorted order.
    pub sorted_keys: Vec<[u32; 2]>,
}

impl Lbvh {
    /// Number of primitives in the tree.
    #[must_use]
    pub fn prim_count(&self) -> usize {
        self.sorted_keys.len()
    }

    /// Builds the tree over one box per primitive.
    ///
    /// Boxes are taken as given: the caller inflates them by half the query radius first.
    #[must_use]
    pub fn build(aabbs: &[Aabb]) -> Self {
        let n = aabbs.len();
        if n == 0 {
            return Self::default();
        }
        let mut scene = Aabb::EMPTY;
        for b in aabbs {
            scene = scene.union(b.sanitized());
        }
        let extent = (scene.max - scene.min).max(Vec3::splat(1e-9));
        let mut keys: Vec<[u32; 2]> = aabbs
            .iter()
            .enumerate()
            .map(|(prim, b)| {
                let unit = (b.sanitized().center() - scene.min) / extent;
                [morton30(unit), prim as u32]
            })
            .collect();
        radix_sort_keys(&mut keys);

        let internal = n - 1;
        let mut nodes = vec![GpuLbvhNode::default(); 2 * n - 1];
        let mut parents = vec![LBVH_LEAF; 2 * n - 1];
        for (i, node) in nodes.iter_mut().enumerate().take(internal) {
            let (left, right) = radix_tree_children(&keys, i);
            node.left = left;
            node.right = right;
            parents[left as usize] = i as u32;
            parents[right as usize] = i as u32;
        }
        let mut tree = Self {
            nodes,
            parents,
            sorted_keys: keys,
        };
        tree.refit(aabbs);
        tree
    }

    /// Recomputes every node box bottom-up from new primitive boxes, keeping the topology.
    ///
    /// Each leaf writes its box and walks toward the root. The first arrival at an internal node stops;
    /// the second, whose sibling subtree is then complete, writes the union and continues.
    pub fn refit(&mut self, aabbs: &[Aabb]) {
        let n = self.sorted_keys.len();
        if n == 0 {
            return;
        }
        let internal = n - 1;
        let mut arrivals = vec![0_u8; internal];
        for i in 0..n {
            let prim = self.sorted_keys[i][1];
            let leaf_box = aabbs
                .get(prim as usize)
                .copied()
                .unwrap_or(Aabb::EMPTY)
                .sanitized();
            let leaf = internal + i;
            self.nodes[leaf] = GpuLbvhNode {
                aabb_min: leaf_box.min.to_array(),
                left: prim,
                aabb_max: leaf_box.max.to_array(),
                right: LBVH_LEAF,
            };
            let mut node = self.parents[leaf];
            while node != LBVH_LEAF {
                let index = node as usize;
                arrivals[index] += 1;
                if arrivals[index] == 1 {
                    break;
                }
                let l = self.nodes[self.nodes[index].left as usize];
                let r = self.nodes[self.nodes[index].right as usize];
                self.nodes[index].aabb_min = Vec3::from_array(l.aabb_min)
                    .min(Vec3::from_array(r.aabb_min))
                    .to_array();
                self.nodes[index].aabb_max = Vec3::from_array(l.aabb_max)
                    .max(Vec3::from_array(r.aabb_max))
                    .to_array();
                node = self.parents[index];
            }
        }
    }

    /// Visits every primitive whose box overlaps `query`, in fixed left-before-right order.
    ///
    /// Returns `true` when the fixed stack overflowed and part of the tree was skipped, which the depth
    /// bound of [`LBVH_STACK_DEPTH`] rules out for trees within [`MAX_LBVH_PRIMITIVES`].
    pub fn query(&self, query: &Aabb, mut visit: impl FnMut(u32)) -> bool {
        if self.nodes.is_empty() {
            return false;
        }
        let mut stack = [0_u32; LBVH_STACK_DEPTH];
        let mut sp = 1_usize;
        let mut overflowed = false;
        while sp > 0 {
            sp -= 1;
            let node = &self.nodes[stack[sp] as usize];
            let node_box = Aabb {
                min: Vec3::from_array(node.aabb_min),
                max: Vec3::from_array(node.aabb_max),
            };
            if !node_box.overlaps(query) {
                continue;
            }
            if node.right == LBVH_LEAF {
                visit(node.left);
                continue;
            }
            if sp + 2 > LBVH_STACK_DEPTH {
                overflowed = true;
                continue;
            }
            stack[sp] = node.right;
            stack[sp + 1] = node.left;
            sp += 2;
        }
        overflowed
    }

    /// Checks the structural invariants of the tree against the primitive boxes it was fitted to.
    ///
    /// # Errors
    ///
    /// Returns a description of the first violated invariant: a primitive that is not exactly one leaf, a
    /// child whose parent link disagrees, a node box that does not contain its children, or keys out of
    /// sorted order.
    pub fn check_invariants(&self, aabbs: &[Aabb]) -> Result<(), String> {
        let n = self.sorted_keys.len();
        if n != aabbs.len() {
            return Err(format!("tree holds {n} primitives, {} boxes given", aabbs.len()));
        }
        if n == 0 {
            return Ok(());
        }
        let internal = n - 1;
        if self.nodes.len() != 2 * n - 1 || self.parents.len() != 2 * n - 1 {
            return Err("node or parent array has the wrong length".to_owned());
        }
        for pair in self.sorted_keys.windows(2) {
            if (pair[0][0], pair[0][1]) >= (pair[1][0], pair[1][1]) {
                return Err(format!("keys out of order: {:?} then {:?}", pair[0], pair[1]));
            }
        }
        let mut seen = vec![false; n];
        let mut reached = 0_usize;
        let mut stack = vec![0_u32];
        while let Some(index) = stack.pop() {
            let node = self.nodes.get(index as usize).ok_or("child index out of range")?;
            let node_box = Aabb {
                min: Vec3::from_array(node.aabb_min),
                max: Vec3::from_array(node.aabb_max),
            };
            if node.right == LBVH_LEAF {
                if (index as usize) < internal {
                    return Err(format!("internal node {index} is marked as a leaf"));
                }
                let prim = node.left as usize;
                if prim >= n || seen[prim] {
                    return Err(format!("primitive {prim} is missing or appears twice"));
                }
                seen[prim] = true;
                reached += 1;
                if !node_box.contains(&aabbs[prim].sanitized()) {
                    return Err(format!("leaf box of primitive {prim} does not contain it"));
                }
                continue;
            }
            for child in [node.left, node.right] {
                let child_node = self.nodes.get(child as usize).ok_or("child index out of range")?;
                if self.parents[child as usize] != index {
                    return Err(format!("parent link of node {child} is not {index}"));
                }
                let child_box = Aabb {
                    min: Vec3::from_array(child_node.aabb_min),
                    max: Vec3::from_array(child_node.aabb_max),
                };
                if !node_box.contains(&child_box) {
                    return Err(format!("node {index} does not contain child {child}"));
                }
                stack.push(child);
            }
        }
        if reached != n {
            return Err(format!("{reached} of {n} primitives reachable from the root"));
        }
        Ok(())
    }
}

/// `(file name, WGSL source)` of every tree-building compute shader, for shader checks.
pub const LBVH_SHADERS: &[(&str, &str)] = &[
    ("lbvh-bounds.wgsl", include_str!("shaders/lbvh-bounds.wgsl")),
    ("lbvh-morton.wgsl", include_str!("shaders/lbvh-morton.wgsl")),
    ("lbvh-sort.wgsl", include_str!("shaders/lbvh-sort.wgsl")),
    ("lbvh-tree.wgsl", include_str!("shaders/lbvh-tree.wgsl")),
    ("lbvh-refit.wgsl", include_str!("shaders/lbvh-refit.wgsl")),
];

#[cfg(feature = "cloth-gpu")]
pub use gpu::{GpuLbvh, LbvhPipelines};
#[cfg(feature = "cloth-gpu")]
pub(in crate::cloth::learned) use gpu::{
    Kernels, bind_buffers, build_kernels, dispatch, read_buffer_words, storage_buffer, storage_entry,
    uniform_buffer, uniform_entry, workgroups_1d,
};

#[cfg(feature = "cloth-gpu")]
mod gpu {
    use wgpu::util::DeviceExt;

    use super::{
        GpuLbvhNode, GpuLbvhParams, LBVH_SHADERS, LBVH_SORT_BLOCK, LBVH_SORT_BUCKETS, LBVH_SORT_DIGIT_BITS,
        LBVH_SORT_PASSES, MAX_LBVH_PRIMITIVES,
    };
    use crate::cloth::learned::{LearnedEnergyError, WORKGROUP_SIZE};

    /// Largest workgroup count of a one-dimensional dispatch on the baseline limits.
    const MAX_WORKGROUPS_1D: u32 = 65_535;

    /// Workgroups of [`WORKGROUP_SIZE`] invocations that cover `count` items.
    pub(in crate::cloth::learned) fn workgroups_1d(count: u32) -> Result<u32, LearnedEnergyError> {
        let groups = count.div_ceil(WORKGROUP_SIZE);
        if groups > MAX_WORKGROUPS_1D {
            return Err(LearnedEnergyError::DispatchTooLarge(groups));
        }
        Ok(groups)
    }

    /// Layout entry of a uniform buffer.
    pub(in crate::cloth::learned) fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }
    }

    /// Layout entry of a storage buffer.
    pub(in crate::cloth::learned) fn storage_entry(
        binding: u32,
        read_only: bool,
    ) -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }
    }

    /// One shader module's bind group layout and one compute pipeline per entry point.
    ///
    /// Every entry point of a module shares the layout, which lists all of the module's bindings in
    /// binding order starting at 0.
    pub(in crate::cloth::learned) struct Kernels {
        /// Layout shared by the module's entry points.
        pub layout: wgpu::BindGroupLayout,
        /// Pipelines in the order the entry points were given.
        pub pipelines: Vec<wgpu::ComputePipeline>,
    }

    /// Compiles `source` and builds one pipeline per entry point over a shared layout.
    pub(in crate::cloth::learned) fn build_kernels(
        device: &wgpu::Device,
        label: &str,
        source: &str,
        entry_points: &[&str],
        entries: &[wgpu::BindGroupLayoutEntry],
    ) -> Kernels {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipelines = entry_points
            .iter()
            .map(|entry_point| {
                device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(label),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    cache: None,
                })
            })
            .collect();
        Kernels { layout, pipelines }
    }

    /// A bind group that binds `buffers[i]` whole at binding `i`.
    pub(in crate::cloth::learned) fn bind_buffers(
        device: &wgpu::Device,
        label: &str,
        kernels: &Kernels,
        buffers: &[&wgpu::Buffer],
    ) -> wgpu::BindGroup {
        let entries: Vec<wgpu::BindGroupEntry<'_>> = buffers
            .iter()
            .enumerate()
            .map(|(binding, buffer)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &kernels.layout,
            entries: &entries,
        })
    }

    /// Records one compute pass that dispatches `groups` workgroups of entry point `entry`.
    pub(in crate::cloth::learned) fn dispatch(
        encoder: &mut wgpu::CommandEncoder,
        label: &str,
        kernels: &Kernels,
        entry: usize,
        bind_group: &wgpu::BindGroup,
        groups: u32,
    ) {
        let Some(pipeline) = kernels.pipelines.get(entry) else {
            return;
        };
        if groups == 0 {
            return;
        }
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(label),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, Some(bind_group), &[]);
        pass.dispatch_workgroups(groups, 1, 1);
    }

    /// A storage buffer of `words` zeroed `u32` words (at least one, so an empty mesh still binds).
    pub(in crate::cloth::learned) fn storage_buffer(
        device: &wgpu::Device,
        label: &str,
        words: u64,
    ) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: words.max(4) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    }

    /// A uniform buffer initialized with `contents`.
    pub(in crate::cloth::learned) fn uniform_buffer(
        device: &wgpu::Device,
        label: &str,
        contents: &[u8],
    ) -> wgpu::Buffer {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some(label),
            contents,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        })
    }

    /// Copies the first `words` `u32` words of `buffer` back to the CPU, waiting for the device.
    pub(in crate::cloth::learned) fn read_buffer_words(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        buffer: &wgpu::Buffer,
        words: u64,
    ) -> Result<Vec<u32>, LearnedEnergyError> {
        let bytes = words.max(1) * 4;
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cloth_learned_readback"),
            size: bytes,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("cloth_learned_readback_encoder"),
        });
        encoder.copy_buffer_to_buffer(buffer, 0, &staging, 0, bytes);
        queue.submit([encoder.finish()]);

        let output = map_and_copy_words(device, &staging, words);
        staging.unmap();
        output
    }

    /// Maps `staging` for reading, waits for the device, and copies out its first `words` words.
    fn map_and_copy_words(
        device: &wgpu::Device,
        staging: &wgpu::Buffer,
        words: u64,
    ) -> Result<Vec<u32>, LearnedEnergyError> {
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
        rx.recv()
            .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?
            .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
        let view = slice
            .get_mapped_range()
            .map_err(|e| LearnedEnergyError::ReadBack(e.to_string()))?;
        let all: &[u32] = bytemuck::cast_slice(&view[..]);
        all.get(..words as usize)
            .map(<[u32]>::to_vec)
            .ok_or_else(|| LearnedEnergyError::ReadBack("staging buffer shorter than requested".to_owned()))
    }

    /// Compute pipelines of the tree-building passes, shared by every tree on a device.
    pub struct LbvhPipelines {
        bounds: Kernels,
        morton: Kernels,
        sort: Kernels,
        tree: Kernels,
        refit: Kernels,
    }

    impl LbvhPipelines {
        /// Compiles the five tree-building shader modules.
        #[must_use]
        pub fn new(device: &wgpu::Device) -> Self {
            let source = |index: usize| LBVH_SHADERS[index].1;
            Self {
                bounds: build_kernels(
                    device,
                    "cloth_lbvh_bounds",
                    source(0),
                    &["bounds_reset", "bounds_main"],
                    &[
                        uniform_entry(0),
                        storage_entry(1, true),
                        storage_entry(2, true),
                        storage_entry(3, false),
                        storage_entry(4, false),
                    ],
                ),
                morton: build_kernels(
                    device,
                    "cloth_lbvh_morton",
                    source(1),
                    &["morton_main"],
                    &[
                        uniform_entry(0),
                        storage_entry(1, true),
                        storage_entry(2, true),
                        storage_entry(3, false),
                    ],
                ),
                sort: build_kernels(
                    device,
                    "cloth_lbvh_sort",
                    source(2),
                    &["sort_histogram", "sort_prefix", "sort_scatter"],
                    &[
                        uniform_entry(0),
                        storage_entry(1, true),
                        storage_entry(2, false),
                        storage_entry(3, false),
                    ],
                ),
                tree: build_kernels(
                    device,
                    "cloth_lbvh_tree",
                    source(3),
                    &["tree_main"],
                    &[
                        uniform_entry(0),
                        storage_entry(1, true),
                        storage_entry(2, false),
                        storage_entry(3, false),
                    ],
                ),
                refit: build_kernels(
                    device,
                    "cloth_lbvh_refit",
                    source(4),
                    &["refit_clear", "refit_main"],
                    &[
                        uniform_entry(0),
                        storage_entry(1, true),
                        storage_entry(2, true),
                        storage_entry(3, true),
                        storage_entry(4, false),
                    ],
                ),
            }
        }
    }

    /// One tree on the GPU: its buffers and the bind groups of its build and refit passes.
    ///
    /// The tree reads vertex positions from a caller-owned point buffer (`array<vec4<f32>>`, the mesh's
    /// vertices starting at `point_base`) and primitive vertex indices from a caller-owned primitive
    /// buffer (`array<vec4<u32>>`, three vertex indices per primitive; an edge repeats its second vertex).
    pub struct GpuLbvh {
        prim_count: u32,
        nodes: wgpu::Buffer,
        bounds_group: wgpu::BindGroup,
        morton_group: wgpu::BindGroup,
        sort_groups: Vec<wgpu::BindGroup>,
        tree_group: wgpu::BindGroup,
        refit_group: wgpu::BindGroup,
    }

    impl GpuLbvh {
        /// Allocates the buffers of a tree over `prim_count` primitives.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::InvalidMesh`] when `prim_count` exceeds [`MAX_LBVH_PRIMITIVES`].
        pub fn new(
            device: &wgpu::Device,
            pipelines: &LbvhPipelines,
            points: &wgpu::Buffer,
            prims: &wgpu::Buffer,
            prim_count: u32,
            point_base: u32,
            inflate: f32,
        ) -> Result<Self, LearnedEnergyError> {
            if prim_count > MAX_LBVH_PRIMITIVES {
                return Err(LearnedEnergyError::InvalidMesh(format!(
                    "broad-phase tree over {prim_count} primitives exceeds {MAX_LBVH_PRIMITIVES}"
                )));
            }
            let n = u64::from(prim_count.max(1));
            let block_count = prim_count.div_ceil(LBVH_SORT_BLOCK);
            let params: Vec<wgpu::Buffer> = (0..LBVH_SORT_PASSES)
                .map(|pass| {
                    let block = GpuLbvhParams {
                        counts: [
                            prim_count,
                            prim_count.saturating_sub(1),
                            block_count,
                            pass * LBVH_SORT_DIGIT_BITS,
                        ],
                        bases: [point_base, 0, 0, 0],
                        bounds_params: [inflate, 0.0, 0.0, 0.0],
                    };
                    uniform_buffer(device, "cloth_lbvh_params", bytemuck::bytes_of(&block))
                })
                .collect();
            let node_words = (2 * n - 1) * (core::mem::size_of::<GpuLbvhNode>() as u64 / 4);
            let prim_aabbs = storage_buffer(device, "cloth_lbvh_prim_aabbs", n * 8);
            let scene_bounds = storage_buffer(device, "cloth_lbvh_scene_bounds", 8);
            let keys_a = storage_buffer(device, "cloth_lbvh_keys_a", n * 2);
            let keys_b = storage_buffer(device, "cloth_lbvh_keys_b", n * 2);
            let block_hist = storage_buffer(
                device,
                "cloth_lbvh_block_hist",
                u64::from(block_count.max(1)) * u64::from(LBVH_SORT_BUCKETS),
            );
            let nodes = storage_buffer(device, "cloth_lbvh_nodes", node_words);
            let parents = storage_buffer(device, "cloth_lbvh_parents", 2 * n - 1);

            let bounds_group = bind_buffers(
                device,
                "cloth_lbvh_bounds",
                &pipelines.bounds,
                &[&params[0], points, prims, &prim_aabbs, &scene_bounds],
            );
            let morton_group = bind_buffers(
                device,
                "cloth_lbvh_morton",
                &pipelines.morton,
                &[&params[0], &prim_aabbs, &scene_bounds, &keys_a],
            );
            let sort_groups = params
                .iter()
                .enumerate()
                .map(|(pass, pass_params)| {
                    let (src, dst) = if pass.is_multiple_of(2) {
                        (&keys_a, &keys_b)
                    } else {
                        (&keys_b, &keys_a)
                    };
                    bind_buffers(
                        device,
                        "cloth_lbvh_sort",
                        &pipelines.sort,
                        &[pass_params, src, dst, &block_hist],
                    )
                })
                .collect();
            let tree_group = bind_buffers(
                device,
                "cloth_lbvh_tree",
                &pipelines.tree,
                &[&params[0], &keys_a, &nodes, &parents],
            );
            let refit_group = bind_buffers(
                device,
                "cloth_lbvh_refit",
                &pipelines.refit,
                &[&params[0], &keys_a, &prim_aabbs, &parents, &nodes],
            );
            Ok(Self {
                prim_count,
                nodes,
                bounds_group,
                morton_group,
                sort_groups,
                tree_group,
                refit_group,
            })
        }

        /// Number of primitives in the tree.
        #[must_use]
        pub fn prim_count(&self) -> u32 {
            self.prim_count
        }

        /// The node buffer (`array<LbvhNode>`, `2n - 1` nodes, root at 0) for traversal passes.
        #[must_use]
        pub fn nodes(&self) -> &wgpu::Buffer {
            &self.nodes
        }

        /// Records the primitive box pass and the scene bounds reduction.
        fn encode_bounds(&self, pipelines: &LbvhPipelines, encoder: &mut wgpu::CommandEncoder, groups: u32) {
            dispatch(
                encoder,
                "cloth_lbvh_bounds_reset",
                &pipelines.bounds,
                0,
                &self.bounds_group,
                1,
            );
            dispatch(
                encoder,
                "cloth_lbvh_bounds",
                &pipelines.bounds,
                1,
                &self.bounds_group,
                groups,
            );
        }

        /// Initializes the leaves and reduces the six bounds independently up the tree.
        fn encode_refit_passes(
            &self,
            pipelines: &LbvhPipelines,
            encoder: &mut wgpu::CommandEncoder,
            groups: u32,
        ) -> Result<(), LearnedEnergyError> {
            dispatch(
                encoder,
                "cloth_lbvh_refit_clear",
                &pipelines.refit,
                0,
                &self.refit_group,
                groups,
            );
            // A single leaf is the root and has no parent link to follow.
            if self.prim_count > 1 {
                let bound_groups = workgroups_1d(6 * self.prim_count)?;
                dispatch(
                    encoder,
                    "cloth_lbvh_refit",
                    &pipelines.refit,
                    1,
                    &self.refit_group,
                    bound_groups,
                );
            }
            Ok(())
        }

        /// Records a full rebuild from the current point buffer: boxes, Morton codes, radix sort, radix
        /// tree and refit.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::DispatchTooLarge`] when a pass exceeds the dispatch limit.
        pub fn encode_build(
            &self,
            pipelines: &LbvhPipelines,
            encoder: &mut wgpu::CommandEncoder,
        ) -> Result<(), LearnedEnergyError> {
            if self.prim_count == 0 {
                return Ok(());
            }
            let groups = workgroups_1d(self.prim_count)?;
            let block_groups = workgroups_1d(self.prim_count.div_ceil(LBVH_SORT_BLOCK))?;
            self.encode_bounds(pipelines, encoder, groups);
            dispatch(
                encoder,
                "cloth_lbvh_morton",
                &pipelines.morton,
                0,
                &self.morton_group,
                groups,
            );
            for group in &self.sort_groups {
                dispatch(
                    encoder,
                    "cloth_lbvh_sort_histogram",
                    &pipelines.sort,
                    0,
                    group,
                    block_groups,
                );
                dispatch(encoder, "cloth_lbvh_sort_prefix", &pipelines.sort, 1, group, 1);
                dispatch(
                    encoder,
                    "cloth_lbvh_sort_scatter",
                    &pipelines.sort,
                    2,
                    group,
                    block_groups,
                );
            }
            if self.prim_count > 1 {
                let internal_groups = workgroups_1d(self.prim_count - 1)?;
                dispatch(
                    encoder,
                    "cloth_lbvh_tree",
                    &pipelines.tree,
                    0,
                    &self.tree_group,
                    internal_groups,
                );
            }
            self.encode_refit_passes(pipelines, encoder, groups)
        }

        /// Records a refit of the existing topology to the current point buffer.
        ///
        /// Valid only after [`GpuLbvh::encode_build`] has run at least once.
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::DispatchTooLarge`] when a pass exceeds the dispatch limit.
        pub fn encode_refit(
            &self,
            pipelines: &LbvhPipelines,
            encoder: &mut wgpu::CommandEncoder,
        ) -> Result<(), LearnedEnergyError> {
            if self.prim_count == 0 {
                return Ok(());
            }
            let groups = workgroups_1d(self.prim_count)?;
            self.encode_bounds(pipelines, encoder, groups);
            self.encode_refit_passes(pipelines, encoder, groups)
        }

        /// Reads the node buffer back (tests and diagnostics).
        ///
        /// # Errors
        ///
        /// Returns [`LearnedEnergyError::ReadBack`] when the device fails to map the staging buffer.
        pub fn read_nodes(
            &self,
            device: &wgpu::Device,
            queue: &wgpu::Queue,
        ) -> Result<Vec<GpuLbvhNode>, LearnedEnergyError> {
            if self.prim_count == 0 {
                return Ok(Vec::new());
            }
            let node_count = 2 * u64::from(self.prim_count) - 1;
            let words = read_buffer_words(device, queue, &self.nodes, node_count * 8)?;
            Ok(bytemuck::cast_slice(&words).to_vec())
        }
    }
}
