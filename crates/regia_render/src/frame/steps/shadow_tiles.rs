// SPDX-License-Identifier: MPL-2.0
//! The shadow tile bind groups (ADR-10945): one view-projection uniform and its bind group per
//! shadow slot (the cascades, then the atlas tiles), grown to this frame's slot count and kept
//! across frames. Moved out of `FrameRenderer::render_into` unchanged.

use crate::frame::*;

/// Grows `tile_vp` (the slots' uniform buffers and their bind groups, in slot order) until it holds
/// `slots` entries; never shrinks it.
#[tracing::instrument(skip_all)]
pub(in crate::frame) fn grow_tile_vp_groups(
    d: &crate::TrackedDevice,
    shadow_bgl: &wgpu::BindGroupLayout,
    tile_vp: (&mut Vec<wgpu::Buffer>, &mut Vec<wgpu::BindGroup>),
    slots: usize,
) {
    let (tile_vp_bufs, tile_vp_bgs) = tile_vp;
    while tile_vp_bgs.len() < slots {
        let buf = make_buffer(
            d,
            "shadow vp",
            size_of::<ShadowVp>() as u64,
            wgpu::BufferUsages::UNIFORM,
        );
        let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("shadow vp"),
            layout: shadow_bgl,
            entries: &[binding(0, buf.as_entire_binding())],
        });
        tile_vp_bufs.push(buf);
        tile_vp_bgs.push(bg);
    }
}
