// SPDX-License-Identifier: MPL-2.0
//! Opt-in timing of a delivered frame's render (`timings`, ADR-2444): the wall-clock render and
//! readback (`render_ms`) and the GPU-timestamp frame time (`gpu_ms`, ADR-12512).
//!
//! Kept apart from the rest of the render-out path on purpose: that path reads no wall clock, so a
//! job's frames cannot depend on time (`the_render_out_path_reads_no_wall_clock`). The numbers made
//! here only go to the manifest's `render_ms` and `gpu_ms`; nothing reads them back into a frame.

use std::time::Instant;

use regia_app::prelude::World;
use regia_render::GpuTimings;
use serde_json::Value;

/// A running timer for one frame's render, or nothing when `timings` is off.
pub(super) struct FrameTimer(Option<Instant>);

impl FrameTimer {
    /// Starts a timer when `on`.
    pub(super) fn start(on: bool) -> Self {
        Self(on.then(Instant::now))
    }

    /// Wall milliseconds since [`Self::start`], or `None` when timing is off.
    pub(super) fn stop_ms(self) -> Option<f64> {
        self.0.map(|started| started.elapsed().as_secs_f64() * 1000.0)
    }
}

/// The GPU-timestamp frame time of each delivered frame (`timings`): the renderer's whole frame
/// encoder, first stamp to last. A frame budget is a GPU budget (specs/27 § 2.5); `render_ms`
/// also holds the CPU encode, the blocking readback and host scheduling, which on a loaded host
/// are most of it.
#[derive(Default)]
pub(super) struct GpuFrameTimes {
    /// One entry per delivered frame; `None` when the frame published no fresh GPU sample.
    ms: Vec<Option<f64>>,
    /// The last publication read: a frame never reports an earlier frame's sample.
    seen: u64,
    /// The runtime renderer's GPU timing before the job turned it on; `Some` while held on.
    was_on: Option<bool>,
}

impl GpuFrameTimes {
    /// Turns the runtime renderer's GPU timing on for the job (once), keeping whether it was on.
    pub(super) fn arm(&mut self, world: &mut World) {
        if self.was_on.is_none() {
            self.was_on = crate::hitch::set_runtime_gpu_timing(world, true);
        }
    }

    /// Books the frame just rendered from the renderer's newest GPU publication.
    pub(super) fn record(&mut self, world: &World) {
        let gpu = crate::hitch::renderer_timings(world).1;
        self.take(&gpu);
    }

    /// Books `gpu` as the frame's time when it is a fresh publication with a frame time.
    fn take(&mut self, gpu: &GpuTimings) {
        let fresh = gpu.sample_id != 0 && gpu.sample_id != self.seen && gpu.frame_ms > 0.0;
        if gpu.sample_id != 0 {
            self.seen = gpu.sample_id;
        }
        self.ms.push(fresh.then_some(f64::from(gpu.frame_ms)));
    }

    /// Keeps the first `frames` entries (the frames on disk).
    pub(super) fn truncate(&mut self, frames: usize) {
        self.ms.truncate(frames);
    }

    /// Hands the renderer's GPU timing back as the job found it.
    pub(super) fn release(&mut self, world: &mut World) {
        if self.was_on.take() == Some(false) {
            crate::hitch::set_runtime_gpu_timing(world, false);
        }
    }

    /// The manifest's `gpu_ms`: one number (or `null`) per delivered frame.
    pub(super) fn to_json(&self) -> Value {
        Value::from(
            self.ms
                .iter()
                .map(|ms| ms.map_or(Value::Null, Value::from))
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(sample_id: u64, frame_ms: f32) -> GpuTimings {
        GpuTimings {
            sample_id,
            frame_ms,
            ..GpuTimings::default()
        }
    }

    #[test]
    fn a_frame_books_only_a_fresh_publication() {
        let mut times = GpuFrameTimes::default();
        times.take(&sample(0, 0.0));
        times.take(&sample(7, 4.5));
        times.take(&sample(7, 4.5));
        times.take(&sample(8, 0.0));
        times.take(&sample(9, 3.25));
        assert_eq!(times.to_json(), serde_json::json!([null, 4.5, null, null, 3.25]));
        times.truncate(2);
        assert_eq!(times.to_json(), serde_json::json!([null, 4.5]));
    }

    #[test]
    fn release_without_a_renderer_leaves_nothing_held() {
        let mut world = World::new();
        let mut times = GpuFrameTimes::default();
        times.arm(&mut world);
        assert_eq!(times.was_on, None, "no renderer: nothing turned on");
        times.release(&mut world);
        assert_eq!(times.was_on, None);
    }
}
