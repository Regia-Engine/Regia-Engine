// SPDX-License-Identifier: MPL-2.0
//! The first frame of a stage change on a window that already draws a scene.
//!
//! A boot-warmed menu frame (one quad) is drawn, then the frame switches to a stage of a few
//! hundred objects (distinct meshes and materials, all casting shadows) with shadowed local
//! lights, as a game does when its menu hands over to a level without a loading warm. The test
//! prints the stage frames' CPU split (every `tracing` span entered, summed per name by
//! `FrameProfiler`) and their frame-path counters. No wall-clock budget is asserted; the counts
//! it checks are device-independent. `stage_change_warm_race` is the same change with warm
//! workers running.
//!
//! ```text
//! cargo test -p regia_render --test stage_change_hitch -- --nocapture
//! ```
//!
//! One test in its own binary: the frame-path counters are per thread, the pipeline counters
//! process-wide.

use regia_render::RenderDevice;

mod stage_change_support;

use stage_change_support::{draw_stage, menu_renderer, stage};

#[test]
fn stage_change_frame_split() {
    let device = RenderDevice::headless().expect("no GPU adapter (install Mesa lavapipe)");
    let (mut renderer, menu) = menu_renderer(&device);
    let frames = draw_stage(&device, &mut renderer, &stage(&menu), 4, |_| {});
    assert!(
        frames[0].work.bind_groups > 0,
        "the stage frame bound its new objects"
    );
    let waits: u64 = frames.iter().map(|f| f.waits.count + f.waits.slot_count).sum();
    assert_eq!(waits, 0, "no other thread compiles anything: nothing to wait for");
}
