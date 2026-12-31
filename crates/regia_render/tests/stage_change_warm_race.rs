// SPDX-License-Identifier: MPL-2.0
//! The stage change of `stage_change_hitch` with warm workers running: a warm job of the new
//! stage (what a frame-key deferral or a host's level warm queues) starts on a worker as the
//! frame thread draws the stage's first frames, with deferred variants released. The worker and
//! the frame thread then want the same device-shared objects at the same time.
//!
//! The test prints each stage frame's wall time, counters, waits for objects the worker was
//! building, and the CPU split of every thread. No wall-clock budget is asserted; the counts it
//! checks are device-independent.
//!
//! ```text
//! cargo test -p regia_render --test stage_change_warm_race -- --nocapture
//! ```
//!
//! The compile budget is two slots, so the two warm workers can hold every slot while the
//! frame thread compiles.
//!
//! One test in its own binary: the compile budget and started warm queues are process-wide.

use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

use regia_render::pipeline_warm::{PipelineWarmQueue, WarmTier, frame_job, release_deferred};
use regia_render::{CompileBudget, RenderDevice};

mod stage_change_support;

use stage_change_support::{draw_stage, menu_renderer, stage};

#[test]
fn stage_change_while_a_warm_of_the_stage_runs() {
    CompileBudget {
        max_workers: NonZeroUsize::new(2),
        scratch_bytes: NonZeroU64::new(512 << 20),
    }
    .install()
    .expect("first render call");
    let device = RenderDevice::headless().expect("no GPU adapter (install Mesa lavapipe)");
    let (mut renderer, menu) = menu_renderer(&device);
    let queue = PipelineWarmQueue::new(2);
    queue.start(&device);
    release_deferred();
    let stage = stage(&menu);
    let warmed = stage.clone();
    let frames = draw_stage(&device, &mut renderer, &stage, 6, |format| {
        queue.push(WarmTier::Map, "stage warm", frame_job(warmed, format));
    });
    let finished = queue.wait_tier(WarmTier::Map, Duration::from_secs(900));
    queue.shutdown();
    assert!(finished, "the stage warm finished");
    assert!(
        frames[0].work.bind_groups > 0,
        "the stage frame bound its new objects"
    );
    for (n, frame) in frames.iter().enumerate() {
        println!(
            "stage frame {n}: {} shared-build waits, {:.1} ms; {} compile-slot waits, {:.1} ms",
            frame.waits.count,
            frame.waits.ms(),
            frame.waits.slot_count,
            frame.waits.slot_ms()
        );
    }
}
