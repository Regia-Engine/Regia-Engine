// SPDX-License-Identifier: MPL-2.0
//! Single-draw replay for the frame debugger (ADR-12474).
//!
//! On the frame a capture records, a draw loop that supports replay keeps a log of the encoder
//! state it set (pipelines, bind groups, vertex and index buffers) and of each draw, keyed by the
//! draw's index in the frame's draw log ([`crate::DrawRecord`]). When the capture asks for one
//! draw by its stable identity, the frame records one extra render pass right after the loop's
//! own pass: it clears a capture-owned scratch target the size and format of the loop's target,
//! replays the log up to and including that draw, and copies the scratch into the capture's
//! staging buffer. The live targets, the pass order and every pass result are unchanged.
//!
//! The replay runs on the frame's own encoder before any later pass, so every buffer it binds
//! (uniforms, instance data, indirect commands) holds what the original draw read. It replays
//! the encoder calls the loop made through [`crate::frame_stats::DrawTally`]; a loop where code
//! outside the tally binds state cannot replay and keeps reporting `draw_replay_unsupported`.
//!
//! Supported now: phase 1 of the depth prepass on a single-sample, single-layer frame (direct and
//! instanced paths, with the XR eye mask). Every other pass reports `draw_replay_unsupported`.

use std::ops::Range;

use crate::frame_work::counted::CountedRender as _;

/// One encoder call a replaying draw loop made.
enum ReplayOp {
    Pipeline(wgpu::RenderPipeline),
    BindGroup(u32, wgpu::BindGroup, Vec<u32>),
    Vertex(u32, wgpu::Buffer),
    Index(wgpu::Buffer),
    Draw {
        vertices: Range<u32>,
        instances: Range<u32>,
        record: Option<usize>,
    },
    DrawIndexed {
        indices: Range<u32>,
        base_vertex: i32,
        instances: Range<u32>,
        record: Option<usize>,
    },
    DrawIndexedIndirect {
        buffer: wgpu::Buffer,
        offset: u64,
        record: Option<usize>,
    },
    MultiDrawIndexedIndirect {
        buffer: wgpu::Buffer,
        offset: u64,
        count: u32,
        record: Option<usize>,
    },
}

impl ReplayOp {
    /// The draw-log index of a draw op.
    fn record(&self) -> Option<usize> {
        match self {
            Self::Draw { record, .. }
            | Self::DrawIndexed { record, .. }
            | Self::DrawIndexedIndirect { record, .. }
            | Self::MultiDrawIndexedIndirect { record, .. } => *record,
            Self::Pipeline(_) | Self::BindGroup(..) | Self::Vertex(..) | Self::Index(_) => None,
        }
    }
}

/// The encoder calls of one draw loop's render pass, in order (capture frames only).
#[derive(Default)]
pub(crate) struct ReplayLog {
    ops: Vec<ReplayOp>,
}

impl ReplayLog {
    pub(crate) fn pipeline(&mut self, pipeline: &wgpu::RenderPipeline) {
        self.ops.push(ReplayOp::Pipeline(pipeline.clone()));
    }

    pub(crate) fn bind_group(&mut self, index: u32, group: &wgpu::BindGroup, offsets: &[u32]) {
        self.ops
            .push(ReplayOp::BindGroup(index, group.clone(), offsets.to_vec()));
    }

    /// All of `buffer` at vertex slot `slot` (what `crate::submission::PassBinds` binds).
    pub(crate) fn vertex(&mut self, slot: u32, buffer: &wgpu::Buffer) {
        self.ops.push(ReplayOp::Vertex(slot, buffer.clone()));
    }

    /// All of `buffer` as the `u32` index buffer (what `crate::submission::PassBinds` binds).
    pub(crate) fn index(&mut self, buffer: &wgpu::Buffer) {
        self.ops.push(ReplayOp::Index(buffer.clone()));
    }

    pub(crate) fn draw(&mut self, vertices: Range<u32>, instances: Range<u32>, record: Option<usize>) {
        self.ops.push(ReplayOp::Draw {
            vertices,
            instances,
            record,
        });
    }

    pub(crate) fn draw_indexed(
        &mut self,
        indices: Range<u32>,
        base_vertex: i32,
        instances: Range<u32>,
        record: Option<usize>,
    ) {
        self.ops.push(ReplayOp::DrawIndexed {
            indices,
            base_vertex,
            instances,
            record,
        });
    }

    pub(crate) fn draw_indexed_indirect(
        &mut self,
        buffer: &wgpu::Buffer,
        offset: u64,
        record: Option<usize>,
    ) {
        self.ops.push(ReplayOp::DrawIndexedIndirect {
            buffer: buffer.clone(),
            offset,
            record,
        });
    }

    pub(crate) fn multi_draw_indexed_indirect(
        &mut self,
        buffer: &wgpu::Buffer,
        offset: u64,
        count: u32,
        record: Option<usize>,
    ) {
        self.ops.push(ReplayOp::MultiDrawIndexedIndirect {
            buffer: buffer.clone(),
            offset,
            count,
            record,
        });
    }

    /// The draw-log indices of the logged draws, first to last (`None` without a logged draw).
    pub(crate) fn records(&self) -> Option<Range<usize>> {
        let mut records = self.ops.iter().filter_map(ReplayOp::record);
        let first = records.next()?;
        let last = records.next_back().unwrap_or(first);
        Some(first..last + 1)
    }

    /// Records every logged call up to and including the draw of draw-log index `record` into
    /// `pass`. Returns whether that draw was logged (nothing is recorded when it was not).
    pub(crate) fn replay_through(&self, pass: &mut wgpu::RenderPass<'_>, record: usize) -> bool {
        let Some(end) = self.ops.iter().position(|op| op.record() == Some(record)) else {
            return false;
        };
        for op in &self.ops[..=end] {
            match op {
                ReplayOp::Pipeline(pipeline) => pass.counted_set_pipeline(pipeline),
                ReplayOp::BindGroup(index, group, offsets) => {
                    pass.counted_set_bind_group(*index, group, offsets)
                }
                ReplayOp::Vertex(slot, buffer) => pass.set_vertex_buffer(*slot, buffer.slice(..)),
                ReplayOp::Index(buffer) => pass.set_index_buffer(buffer.slice(..), wgpu::IndexFormat::Uint32),
                ReplayOp::Draw {
                    vertices, instances, ..
                } => pass.counted_draw(vertices.clone(), instances.clone()),
                ReplayOp::DrawIndexed {
                    indices,
                    base_vertex,
                    instances,
                    ..
                } => pass.counted_draw_indexed(indices.clone(), *base_vertex, instances.clone()),
                ReplayOp::DrawIndexedIndirect { buffer, offset, .. } => {
                    pass.counted_draw_indexed_indirect(buffer, *offset);
                }
                ReplayOp::MultiDrawIndexedIndirect {
                    buffer,
                    offset,
                    count,
                    ..
                } => pass.counted_multi_draw_indexed_indirect(buffer, *offset, *count),
            }
        }
        true
    }
}

/// Replays draw-log index `record` of a depth-only loop's `log` into a new scratch depth target
/// shaped like `like` and stages its copy into `copies` (ADR-12474). `prelude` records what the
/// loop's pass drew before its logged calls (the XR eye mask). Called right after the loop's
/// pass, on the same encoder. `pass` is the graph pass the image belongs to.
pub(crate) fn replay_depth_draw(
    copies: &mut crate::frame_capture::PassCopies,
    device: &crate::TrackedDevice,
    encoder: &mut wgpu::CommandEncoder,
    replay: DepthReplay<'_>,
    prelude: impl FnOnce(&mut wgpu::RenderPass<'_>),
) {
    let DepthReplay {
        log,
        like,
        pass,
        frame,
    } = replay;
    let Some(records) = log.records() else {
        return;
    };
    // A layered target (stereo multiview) needs pipelines that a single-layer scratch cannot
    // take, so such a frame's draws stay `draw_replay_unsupported`.
    if like.depth_or_array_layers() != 1 {
        return;
    }
    copies.note_replayable(frame, records.clone());
    let Some(identity) = copies.replay_wanted(frame) else {
        return;
    };
    let Some(record) = crate::frame_stats::draw_log_position(identity).filter(|r| records.contains(r)) else {
        return;
    };
    let _span = tracing::info_span!("frame_debugger_draw_replay", pass).entered();
    let scratch = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("frame debugger draw replay"),
        size: wgpu::Extent3d {
            width: like.width(),
            height: like.height(),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: like.format(),
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = scratch.create_view(&wgpu::TextureViewDescriptor::default());
    {
        use crate::parallel_finish::pass_cuts::SegmentedEncoder as _;
        let mut replay_pass = encoder.segmented_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("frame debugger draw replay"),
            color_attachments: &[],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(1.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            ..Default::default()
        });
        prelude(&mut replay_pass);
        if !log.replay_through(&mut replay_pass, record) {
            return;
        }
    }
    copies.stage_replay(device, encoder, &scratch, pass, record, frame);
}

/// What [`replay_depth_draw`] replays.
pub(crate) struct DepthReplay<'a> {
    /// The loop's logged calls.
    pub(crate) log: &'a ReplayLog,
    /// The loop's depth target (the scratch copies its size and format).
    pub(crate) like: &'a wgpu::Texture,
    /// The graph pass of the loop.
    pub(crate) pass: &'static str,
    /// Renderer frame index.
    pub(crate) frame: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_span_the_logged_draws_and_skip_state_ops() {
        let mut log = ReplayLog::default();
        assert_eq!(log.records(), None);
        log.draw(0..3, 0..1, Some(4));
        assert_eq!(log.records(), Some(4..5));
        log.draw_indexed(0..6, 0, 0..2, None);
        log.draw_indexed(0..6, 0, 0..2, Some(9));
        assert_eq!(log.records(), Some(4..10));
    }
}
