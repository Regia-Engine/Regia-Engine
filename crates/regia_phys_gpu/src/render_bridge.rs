// SPDX-License-Identifier: MPL-2.0
//! Zero-readback binding from `regia_phys_gpu` pose buffers into `regia_render::PoseInstancedHandle`
//! (`docs/specs/146-gpu-physics.md` § 7, ADR-15690, ADR-15780).

use regia_render::{PoseDrawConfig, PoseInstancedHandle, PoseInstancedSource};

use crate::gpu::GpuBodyBuffers;

/// Creates a [`PoseInstancedSource`] binding `gpu.position()` and `gpu.orientation()` directly
/// for instanced rendering with zero GPU→CPU pose copies.
///
/// Only the `occupied_slots` densely packed bodies (`0..occupied_slots`) are drawn; freed slots
/// (`INVALID_GPU_SLOT` / `u32::MAX`) are never drawn.
#[must_use]
pub fn pose_source_from_gpu_buffers(
    gpu: &GpuBodyBuffers,
    occupied_slots: u32,
    config: PoseDrawConfig,
) -> Option<PoseInstancedSource> {
    let clamped = occupied_slots.min(gpu.body_capacity());
    if clamped == 0 {
        return None;
    }
    Some(PoseInstancedSource {
        position: gpu.position().clone(),
        orientation: gpu.orientation().clone(),
        instance_count: clamped,
        config,
    })
}

/// Binds `gpu.position()` and `gpu.orientation()` directly into `handle` with zero readback.
/// Returns the number of occupied instances bound for drawing.
pub fn bind_gpu_poses_to_handle(
    gpu: &GpuBodyBuffers,
    occupied_slots: u32,
    handle: &PoseInstancedHandle,
    config: PoseDrawConfig,
) -> u32 {
    let source = pose_source_from_gpu_buffers(gpu, occupied_slots, config);
    let count = source.as_ref().map_or(0, |s| s.instance_count);
    handle.set_source(source);
    count
}
