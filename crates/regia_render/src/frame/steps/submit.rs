// SPDX-License-Identifier: MPL-2.0
//! The frame's submit (ADR-2300): the texture views' publish copies, the timestamp resolve, the
//! belt upload, the one submit of the frame's finished segments, and the mapping of the timer,
//! high-end and exposure readbacks. Moved out of `FrameRenderer::render_into` unchanged.

use crate::frame::*;

impl FrameRenderer {
    /// Finishes the frame's encoder (the publish copies and the timestamp resolve last), submits
    /// it with the segments finished before it, and maps the readbacks; returns the frame's
    /// submit count and the CPU time in submit (ms).
    pub(in crate::frame) fn submit_frame(
        &mut self,
        q: &crate::device::TrackedQueue,
        mut encoder: wgpu::CommandEncoder,
        segments: crate::parallel_finish::Segments,
    ) -> Result<(u32, f32), RenderError> {
        let mut submit_ms = 0.0f32;
        // A texture view's image into the GPU textures materials bind it as
        // ([`Self::render_texture_view`]): after the frame wrote it, before the next pass reads it.
        for (source, destination) in std::mem::take(&mut self.publish_copies) {
            encoder.copy_texture_to_texture(
                source.as_image_copy(),
                destination.as_image_copy(),
                source.size(),
            );
        }
        // Timestamps resolve last, so the post stack and the display pass are timed too.
        if let Some(index) = self.acquire_timer_slot() {
            let recorded = self.extension_passes.dispatch.frame_recorded_mask();
            if let Some(timer_state) = self.gpu_timer.as_mut() {
                timer_state.write_end(&mut encoder);
                // Which node wrote each stamp travels with the slot to its readback (ADR-5386).
                let staging_cap =
                    u32::try_from(timer_state.slots[index].staging.size() / 8).unwrap_or(u32::MAX);
                let used_queries = timer_state
                    .log
                    .used_queries()
                    .min(timer_state.query_capacity)
                    .min(staging_cap);
                let slot = &mut timer_state.slots[index];
                timer_state.log.copy_extra_water(&mut slot.extra_water);
                slot.extra_water.retain(|run| run.end < used_queries);
                slot.used_queries = used_queries;
                slot.nodes = timer_state.log.snapshot_with_extra(recorded, &slot.extra_water);
                encoder.resolve_query_set(&timer_state.set, 0..used_queries, &timer_state.resolve, 0);
                encoder.copy_buffer_to_buffer(
                    &timer_state.resolve,
                    0,
                    &timer_state.slots[index].staging,
                    0,
                    u64::from(used_queries) * 8,
                );
            }
            self.pending_timer_slot = Some(index);
        }
        debug_assert!(
            self.belt.pending_is_empty(),
            "a defer after flush was not copied into the frame encoder"
        );
        {
            let _upload = tracing::info_span!("belt_upload").entered();
            self.belt.upload(q);
        }
        let submits_before = crate::frame_stats::submits();
        {
            let _submit = tracing::info_span!("submit").entered();
            let started = std::time::Instant::now();
            let (buffers, steps) = self.finish_workers.join_steps(segments, encoder)?;
            // One submit, unless a vendor upscaler left work for the queue (DLSS on D3D12,
            // ADR-10168): then one per run of buffers, with that work in between.
            self.last_submission = Some(crate::parallel_finish::submit_with_steps(q, buffers, steps));
            // The belt's mesh copies were in that submit.
            self.mesh_belt_keys.clear();
            submit_ms += started.elapsed().as_secs_f32() * 1000.0;
        }
        self.belt.after_submit();
        // The feedback copy is in this submit. Map it now, not in its own command buffer.
        self.map_feedback_after_submit();
        // The two-phase occlusion copy too (ADR-7255).
        self.map_occlusion_feedback();
        // The counter, not a local increment: evidence reports TrackedQueue submits.
        let submit_count =
            u32::try_from(crate::frame_stats::submits().saturating_sub(submits_before)).unwrap_or(u32::MAX);
        self.map_timer_slot();
        self.highend.after_submit();
        if let Some(post) = self.post.as_mut() {
            post.map_after_submit();
        }
        Ok((submit_count, submit_ms))
    }
}
