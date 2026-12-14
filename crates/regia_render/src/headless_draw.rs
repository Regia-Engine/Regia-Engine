// SPDX-License-Identifier: MPL-2.0
//! A headless app's window views drawn offscreen once per app frame, with at most two frames in
//! flight and no readback (ADR-12512).
//!
//! A render-out job reads every frame back and waits for it, so the GPU idles while the CPU hashes,
//! hands over and encodes; a card that idles most of each frame lowers its clocks, and its
//! timestamps then measure the frame at those low clocks. This draw keeps the GPU as busy as a
//! windowed app's swapchain does, so the renderer's GPU timings (`play.hitch_report`) measure the
//! frame at the clocks a running game sees. Nothing is read back or presented.

use std::collections::VecDeque;

use regia_app::prelude::*;

use crate::offscreen_bench::{MAX_OFFSCREEN_BENCH_SIDE, OFFSCREEN_BENCH_FRAMES_IN_FLIGHT};
use crate::runtime::{ExtractedFrame, RuntimeRenderer, ViewTables, sync_view_tables};
use crate::{RenderDevice, WindowOverlay};

/// The headless view draw's state: off until [`Self::start`].
#[derive(Resource, Default)]
pub struct HeadlessViewDraw {
    size: Option<(u32, u32)>,
    overlay: bool,
    in_flight: VecDeque<wgpu::SubmissionIndex>,
    frames: u64,
    error: Option<String>,
}

impl HeadlessViewDraw {
    /// Draws the window views at `width`×`height` every app frame from the next one on, with the
    /// app's [`WindowOverlay`] when `overlay`. Clears an earlier error and the frame count.
    ///
    /// # Errors
    ///
    /// A side is 0 or above [`MAX_OFFSCREEN_BENCH_SIDE`].
    pub fn start(&mut self, width: u32, height: u32, overlay: bool) -> Result<(), String> {
        for side in [width, height] {
            if side == 0 || side > MAX_OFFSCREEN_BENCH_SIDE {
                return Err(format!(
                    "{width}x{height} is outside 1..={MAX_OFFSCREEN_BENCH_SIDE}"
                ));
            }
        }
        self.size = Some((width, height));
        self.overlay = overlay;
        self.frames = 0;
        self.error = None;
        Ok(())
    }

    /// Stops drawing. Frames still in flight finish on the GPU; nothing waits for them.
    pub fn stop(&mut self) {
        self.size = None;
        self.in_flight.clear();
    }

    /// The draw size while drawing.
    #[must_use]
    pub fn size(&self) -> Option<(u32, u32)> {
        self.size
    }

    /// Whether the overlay is drawn after the views.
    #[must_use]
    pub fn overlay(&self) -> bool {
        self.overlay
    }

    /// Frames drawn since the last [`Self::start`].
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Why the draw stopped by itself (a failed draw or GPU wait), until the next start.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn fail(&mut self, message: String) {
        tracing::warn!(target: "regia_render", "headless view draw stopped: {message}");
        self.error = Some(message);
        self.stop();
    }
}

/// Draws the window views offscreen while [`HeadlessViewDraw`] is started, then waits only for
/// a frame older than [`OFFSCREEN_BENCH_FRAMES_IN_FLIGHT`]. Runs in a headless app's `Render`
/// after its texture views; does nothing without the resource, a device, the runtime renderer
/// or an extracted frame.
pub fn draw_headless_views(world: &mut World) {
    let Some((size, overlay)) = world
        .get_resource::<HeadlessViewDraw>()
        .and_then(|draw| draw.size.map(|size| (size, draw.overlay)))
    else {
        return;
    };
    let Some(device) = world.get_resource::<RenderDevice>().cloned() else {
        return;
    };
    let max_side = device.device.limits().max_texture_dimension_2d;
    if size.0 > max_side || size.1 > max_side {
        world.resource_mut::<HeadlessViewDraw>().fail(format!(
            "headless draw size {}x{} exceeds device max_texture_dimension_2d ({max_side})",
            size.0, size.1
        ));
        return;
    }
    if !world.contains_resource::<RuntimeRenderer>() || !world.contains_resource::<ExtractedFrame>() {
        return;
    }
    let _span = tracing::info_span!("headless_view_draw").entered();
    let drawn = world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let extracted = world.resource::<ExtractedFrame>();
        // A headless app runs no render_windows: apply the same side tables it would.
        sync_view_tables(
            &mut runtime.0,
            extracted,
            ViewTables {
                overrides: world.get_resource::<crate::ExtractedRenderOverrides>(),
                scalar_overlays: world.get_resource::<crate::ExtractedScalarOverlays>(),
                shading: world.get_resource::<crate::ExtractedMaterialShading>(),
                skinning: world.get_resource::<crate::ExtractedSkinning>(),
            },
        );
        let overlay = if overlay {
            world.get_resource::<WindowOverlay>()
        } else {
            None
        };
        runtime
            .render_window_views_offscreen(&device, extracted, size, overlay)
            .map(|_| ())
    });
    let mut draw = world.resource_mut::<HeadlessViewDraw>();
    if let Err(message) = drawn {
        draw.fail(message);
        return;
    }
    // The frame's end on the queue: an empty submission after its work.
    draw.in_flight
        .push_back(device.queue.submit(std::iter::empty::<wgpu::CommandBuffer>()));
    draw.frames += 1;
    while draw.in_flight.len() > OFFSCREEN_BENCH_FRAMES_IN_FLIGHT {
        let Some(oldest) = draw.in_flight.pop_front() else {
            break;
        };
        if let Err(error) = device.device.poll(wgpu::PollType::Wait {
            submission_index: Some(oldest),
            timeout: None,
        }) {
            draw.fail(error.to_string());
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_checks_the_size_and_stop_turns_it_off() {
        let mut draw = HeadlessViewDraw::default();
        assert_eq!(draw.size(), None, "off by default");
        assert!(draw.start(0, 720, false).is_err());
        assert!(draw.start(1280, MAX_OFFSCREEN_BENCH_SIDE + 1, false).is_err());
        assert_eq!(draw.size(), None, "a refused start changes nothing");
        draw.start(2560, 1440, true).expect("valid size");
        assert_eq!(
            (draw.size(), draw.overlay(), draw.frames()),
            (Some((2560, 1440)), true, 0)
        );
        draw.fail("lost".to_owned());
        assert_eq!((draw.size(), draw.error()), (None, Some("lost")));
        draw.start(64, 48, false).expect("restart");
        assert_eq!(draw.error(), None, "a start clears the error");
        draw.stop();
        assert_eq!(draw.size(), None);
    }

    #[test]
    fn the_draw_does_nothing_without_a_device() {
        let mut world = World::new();
        draw_headless_views(&mut world);
        let mut draw = HeadlessViewDraw::default();
        draw.start(64, 48, false).expect("valid size");
        world.insert_resource(draw);
        world.insert_resource(RuntimeRenderer::default());
        world.insert_resource(ExtractedFrame::default());
        draw_headless_views(&mut world);
        let draw = world.resource::<HeadlessViewDraw>();
        assert_eq!((draw.frames(), draw.error()), (0, None));
    }
}
