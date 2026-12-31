// SPDX-License-Identifier: MPL-2.0
//! What the web visibility pass draws with: the indirect draw, the software dispatch, and the two
//! cluster lists, built on the CPU from a [`WebvgSelection`].
//!
//! The lists use the native cluster buffer's layout so the IDs mean the same thing to every
//! reader of the visibility buffer: hardware clusters in list entries `[0, capacity)` with ID
//! `slot << 7 | triangle`, software clusters in entries `2 × capacity + k` with ID
//! `1 << 31 | (capacity + k) << 7 | triangle` (`vis_software.wgsl`).
//!
//! WebGPU has no `firstInstance` in an indirect draw unless a feature the path does not ask for is
//! on, so [`WebvgDrawArgs::first_instance`] is always 0: the instance index is the list slot, and
//! where a list starts is a field of the pass's uniform block (spec 147 § 5.2).

use super::super::{RESOLVE_STORAGE_BUFFERS, SinglePassFallback};
use super::select::WebvgSelection;

/// Vertices of one cluster instance: 124 triangles, 3 vertices each (`vis_raster.wgsl`).
pub const WEBVG_CLUSTER_VERTICES: u32 = 372;
/// Words of the state block the software raster reads its range from.
pub const WEBVG_STATE_WORDS: usize = 32;
/// State word of the software dispatch (three words, `vis_software.wgsl`).
pub const WEBVG_STATE_DISPATCH: usize = 26;
/// State word of the listed software cluster count.
pub const WEBVG_STATE_COUNT: usize = 29;
/// State word of the first software cluster a round rasterizes.
pub const WEBVG_STATE_BASE: usize = 30;
/// State word one past the last software cluster a round rasterizes.
pub const WEBVG_STATE_END: usize = 31;
/// Clusters one software workgroup rasterizes (`@workgroup_size(16)`).
pub const WEBVG_SOFTWARE_GROUP: u32 = 16;
/// Workgroups one dispatch dimension holds at core limits.
pub const WEBVG_DISPATCH_DIMENSION: u32 = 65_535;
/// Largest list slot an ID carries (24 bits).
pub const WEBVG_SLOT_LIMIT: u32 = 0x00ff_ffff;
/// Storage buffers per stage the web raster stages bind at most (`vis_software.wgsl`: five read,
/// two written; `vis_raster.wgsl` binds four).
pub const WEBVG_RASTER_STORAGE_BUFFERS: u32 = 7;
/// The WGSL sources the web visibility passes are built from, by file name.
pub const WEBVG_WEB_SHADERS: [(&str, &str); 3] = [
    ("vis_raster.wgsl", include_str!("../vis_raster.wgsl")),
    ("vis_software.wgsl", include_str!("../vis_software.wgsl")),
    (
        "vis_software_merge.wgsl",
        include_str!("../vis_software_merge.wgsl"),
    ),
];

/// One indirect draw, in the layout `drawIndirect` reads.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct WebvgDrawArgs {
    /// Vertices per instance.
    pub vertex_count: u32,
    /// Instances: one per listed hardware cluster.
    pub instance_count: u32,
    /// Always 0.
    pub first_vertex: u32,
    /// Always 0: the base of a list lives in the pass's uniform block.
    pub first_instance: u32,
}

impl WebvgDrawArgs {
    /// The draw of `clusters` hardware clusters.
    #[must_use]
    pub const fn clusters(clusters: u32) -> Self {
        Self {
            vertex_count: WEBVG_CLUSTER_VERTICES,
            instance_count: clusters,
            first_vertex: 0,
            first_instance: 0,
        }
    }
}

/// Hardware clusters a pack of `cluster_count` clusters needs list room for. One instance draws
/// the pack, so a cluster is listed at most once.
#[must_use]
pub const fn web_cluster_capacity(cluster_count: u32) -> u32 {
    let capped = if cluster_count > WEBVG_SLOT_LIMIT / 2 {
        WEBVG_SLOT_LIMIT / 2
    } else {
        cluster_count
    };
    if capped == 0 { 1 } else { capped }
}

/// Software clusters the list holds beside `capacity` hardware clusters: a software slot is
/// `capacity + k` and must fit the ID's slot bits.
#[must_use]
pub const fn web_software_capacity(capacity: u32) -> u32 {
    let capped = if capacity > WEBVG_SLOT_LIMIT {
        WEBVG_SLOT_LIMIT
    } else {
        capacity
    };
    let room = WEBVG_SLOT_LIMIT - capped;
    if capacity < room { capacity } else { room }
}

/// Entries of the cluster list buffer: two hardware ranges of `capacity` and the software range.
#[must_use]
pub const fn web_cluster_list_entries(capacity: u32) -> u64 {
    capacity as u64 * 2 + web_software_capacity(capacity) as u64
}

/// The software dispatch of `software` listed clusters: `x × y` workgroups of
/// [`WEBVG_SOFTWARE_GROUP`] cover them, with `x` inside one dispatch dimension.
#[must_use]
pub const fn web_software_dispatch(software: u32) -> [u32; 3] {
    let groups = software.div_ceil(WEBVG_SOFTWARE_GROUP);
    let x = if groups < WEBVG_DISPATCH_DIMENSION {
        groups
    } else {
        WEBVG_DISPATCH_DIMENSION
    };
    let rows = groups.div_ceil(WEBVG_DISPATCH_DIMENSION);
    [x, if rows == 0 { 1 } else { rows }, 1]
}

/// The state block of a frame with `software` listed software clusters, all in one round.
#[must_use]
pub fn web_state_words(software: u32) -> [u32; WEBVG_STATE_WORDS] {
    let mut words = [0; WEBVG_STATE_WORDS];
    words[WEBVG_STATE_DISPATCH..WEBVG_STATE_DISPATCH + 3].copy_from_slice(&web_software_dispatch(software));
    words[WEBVG_STATE_COUNT] = software;
    words[WEBVG_STATE_BASE] = 0;
    words[WEBVG_STATE_END] = software;
    words
}

/// A frame's lists and arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebvgDrawList {
    /// Cluster capacity per hardware range.
    pub capacity: u32,
    /// `(instance, cluster)` of each hardware cluster, written at list entry 0.
    pub hardware: Vec<[u32; 2]>,
    /// `(instance, cluster)` of each software cluster, written at list entry `2 × capacity`.
    pub software: Vec<[u32; 2]>,
    /// The hardware draw.
    pub args: WebvgDrawArgs,
    /// The software raster's state block.
    pub state: [u32; WEBVG_STATE_WORDS],
    /// Selected clusters left out for want of list room.
    pub dropped: u32,
}

impl WebvgDrawList {
    /// Byte offset of the software range in the cluster list buffer.
    #[must_use]
    pub const fn software_byte_offset(&self) -> u64 {
        self.capacity as u64 * 2 * 8
    }

    /// The ID the rasters write for `triangle` of hardware list slot `slot`.
    #[must_use]
    pub const fn hardware_id(slot: u32, triangle: u32) -> u32 {
        (slot << 7) | triangle
    }

    /// The ID the software raster writes for `triangle` of software cluster `k`.
    #[must_use]
    pub const fn software_id(&self, k: u32, triangle: u32) -> u32 {
        (1 << 31) | ((self.capacity + k) << 7) | triangle
    }

    /// The cluster an ID names, as an index into the pack's cluster table. `None` for the empty
    /// ID and for a slot nothing was listed in.
    #[must_use]
    pub fn cluster_of(&self, id: u32) -> Option<u32> {
        if id == u32::MAX {
            return None;
        }
        let slot = (id >> 7) & WEBVG_SLOT_LIMIT;
        let entry = if id >> 31 == 0 {
            self.hardware.get(slot as usize)
        } else {
            self.software.get(slot.checked_sub(self.capacity)? as usize)
        };
        entry.map(|pair| pair[1])
    }
}

/// The lists and arguments that draw `selection` as instance 0, with room for `capacity`
/// hardware clusters. A software cluster past the software range is drawn by the hardware raster
/// where that has room; anything past both is counted in [`WebvgDrawList::dropped`].
#[must_use]
pub fn build_draw_list(selection: &WebvgSelection, capacity: u32) -> WebvgDrawList {
    let capacity = capacity.clamp(1, WEBVG_SLOT_LIMIT / 2);
    let software_room = web_software_capacity(capacity) as usize;
    let (software, spill) = selection
        .software
        .split_at(selection.software.len().min(software_room));
    let mut dropped = 0u32;
    let mut hardware = Vec::with_capacity(selection.hardware.len().min(capacity as usize));
    for &cluster in selection.hardware.iter().chain(spill) {
        if hardware.len() < capacity as usize {
            hardware.push([0, cluster]);
        } else {
            dropped = dropped.saturating_add(1);
        }
    }
    let software: Vec<[u32; 2]> = software.iter().map(|&cluster| [0, cluster]).collect();
    // Both lengths are bounded by `capacity`, which fits 23 bits.
    let (hardware_count, software_count) = (hardware.len() as u32, software.len() as u32);
    WebvgDrawList {
        capacity,
        hardware,
        software,
        args: WebvgDrawArgs::clusters(hardware_count),
        state: web_state_words(software_count),
        dropped,
    }
}

/// Why the web frame does not run the single-pass resolve on a device granting `storage_buffers`
/// per stage, or `None` when it can. The native resolve layout binds
/// `RESOLVE_STORAGE_BUFFERS`; a device at the WebGPU core minimum of 8 takes
/// [`SinglePassFallback::StorageLimits`].
#[must_use]
pub fn web_resolve_fallback(storage_buffers: u32) -> Option<SinglePassFallback> {
    (storage_buffers < RESOLVE_STORAGE_BUFFERS).then_some(SinglePassFallback::StorageLimits)
}

/// `true` when `source` declares a 64-bit atomic, which WebGPU core does not have.
#[must_use]
pub fn declares_wide_atomic(source: &str) -> bool {
    let compact: String = source.chars().filter(|c| !c.is_whitespace()).collect();
    compact.contains("atomic<u64>") || compact.contains("atomic<i64>")
}
