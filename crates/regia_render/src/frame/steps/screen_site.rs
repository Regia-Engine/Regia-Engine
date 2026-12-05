// SPDX-License-Identifier: MPL-2.0
//! The screen-space record site's inputs (ADR-10945): the ray-traced reflections step that may
//! replace the HDR image the screen-space passes read (ADR-10115), and the screen-space passes'
//! inputs, both built from one borrow of the frame's state. Moved out of
//! `FrameRenderer::render_into` unchanged: same statements, same order, same side effects.

use crate::frame::*;

use super::recording::FrameRecording;
use super::screen_reuse::ScreenReuse;

/// What the screen-space record site reads from `render_into`'s earlier steps.
pub(in crate::frame) struct ScreenSite<'a> {
    /// The frame's scene.
    pub(in crate::frame) scene: &'a FrameScene<'a>,
    /// The frame's opening and modes.
    pub(in crate::frame) cx: &'a FrameRecording,
    /// What the screen-space passes run or reuse this frame.
    pub(in crate::frame) screen: &'a ScreenReuse,
    /// The colour attachments' sample count.
    pub(in crate::frame) samples: u32,
    /// The HDR colour format.
    pub(in crate::frame) color_format: wgpu::TextureFormat,
    /// The forward pass's lit linear HDR colour, `None` on a display-referred frame.
    pub(in crate::frame) hdr_view: &'a Option<wgpu::TextureView>,
    /// The single-sample scene depth.
    pub(in crate::frame) depth_view: &'a wgpu::TextureView,
    /// The frame's draws.
    pub(in crate::frame) draws: &'a [Draw],
}

impl ScreenSite<'_> {
    /// The ray-traced reflections' inputs: the forward's HDR image and the frame's depth, modes
    /// and draws; a held view (a reuse hit or a frozen resolve) keeps its image.
    pub(in crate::frame) fn rt_reflections_inputs(&self) -> rt_reflections::RtReflectionsInputs<'_> {
        let modes = &self.cx.modes;
        rt_reflections::RtReflectionsInputs {
            scene: self.scene,
            view_pass: self.cx.open.view_pass,
            linear_hdr: modes.linear_hdr,
            samples: self.samples,
            color_format: self.color_format,
            held: self.screen.reuse_hit || self.screen.taau_frozen,
            hdr_view: self.hdr_view.as_ref(),
            depth_view: self.depth_view,
            size: (modes.internal_w, modes.internal_h),
            view_proj: modes.view_proj,
            viewport: modes.viewport,
            pre_exposure: modes.pre_exposure,
            draws: self.draws,
        }
    }

    /// The screen-space passes' inputs over `hdr_view` (the forward's image, or the ray-traced
    /// reflections' composite when they ran), with the glass front layer, the white fallback and
    /// the frame's timer.
    pub(in crate::frame) fn screen_space_inputs<'b>(
        &'b self,
        hdr_view: &'b Option<wgpu::TextureView>,
        front_views: &'b Option<(wgpu::TextureView, wgpu::TextureView)>,
        white_view: &'b wgpu::TextureView,
        timer: &'b Option<(FrameStamps, f32)>,
    ) -> screen_space::ScreenSpaceInputs<'b> {
        let modes = &self.cx.modes;
        let screen = self.screen;
        screen_space::ScreenSpaceInputs {
            scene: self.scene,
            hdr_view,
            depth_view: self.depth_view,
            front_views,
            white_view,
            timer,
            screen_key: screen.screen_key,
            unjittered_proj: modes.unjittered_proj,
            proj: modes.proj,
            view_proj: modes.view_proj,
            internal_w: modes.internal_w,
            internal_h: modes.internal_h,
            color_format: self.color_format,
            pre_exposure: modes.pre_exposure,
            temporal_index: self.cx.open.temporal_index,
            taau_frozen: screen.taau_frozen,
            reuse_hit: screen.reuse_hit,
            screen_space: screen.screen_space,
            screen_space_gi: modes.gi_quality.screen_space_gi,
            taau_on: modes.taau_on,
            ssgi_half: screen.ssgi_half,
            gather_reuse: screen.gather_reuse,
            ssgi_relative: screen.ssgi_relative,
            ssr_wanted: screen.ssr_wanted,
            sssr_frame: screen.sssr_frame,
            view_pass: self.cx.open.view_pass,
        }
    }
}

impl FrameRenderer {
    /// The `rt_reflections` step of the screen-space site (ADR-10115): nothing unless
    /// `set_rt_reflections` is on; then the screen-space passes read the composited image
    /// instead of the forward's. Returns the HDR image they read.
    pub(in crate::frame) fn screen_space_source(
        &mut self,
        d: &crate::TrackedDevice,
        q: &crate::device::TrackedQueue,
        encoder: &mut wgpu::CommandEncoder,
        site: &ScreenSite<'_>,
    ) -> Option<wgpu::TextureView> {
        self.record_rt_reflections(d, q, encoder, &site.rt_reflections_inputs())
            .or_else(|| site.hdr_view.clone())
    }
}
