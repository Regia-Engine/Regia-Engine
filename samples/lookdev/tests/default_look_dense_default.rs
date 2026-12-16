// SPDX-License-Identifier: MIT-0
//! Which runtime-path goldens the dense-scene default would move (ADR-3149, ADR-15637).
//!
//! The default-look goldens are the goldens that render through `RenderSettings` (the shipped
//! Desktop High row), so they are the ones a preset default could reach; the lab goldens render
//! at the pinned `FrameQuality::LAB`, which has the path off whatever the settings say. Each shot
//! draws the classic path twice and the dense-scene default once, on fresh renderers that can
//! build clusters for every mesh. The gate must keep the frame on the classic path (the shots are
//! far under the measured thresholds) and the draw counts must match. When the two classic frames
//! are the same bytes, the default-on frame must be those bytes too. When the classic path itself
//! does not repeat, the default-on difference must stay inside that repeat (ADR-15637), so a
//! whole-frame change still fails. No golden image is read or written.
//!
//! Beside the assertion it prints, per shot, what the path would change if it drew every frame
//! (`select` always): the list `book/agents/visbuffer.md` gives for that choice.

use std::sync::Arc;

use lookdev::default_look::{LookOptions, LookShot, render_shot_with};
use regia_render::visbuffer::{MeshletBuilder, MeshletMesh};
use regia_render::{
    FrameRenderer, LabVertex, RenderDevice, RenderProfilePreset, RenderSettings, VisibilityDefault,
    VisibilityDefaultState, VisibilitySelect,
};

/// One cluster level for every mesh: the path can take any mesh the gate hands it.
fn builder() -> MeshletBuilder {
    Arc::new(|vertices: &[LabVertex], indices: &[u32]| {
        let positions: Vec<[f32; 3]> = vertices.iter().map(|v| v.position).collect();
        Some(MeshletMesh::single_level(&positions, indices))
    })
}

/// (pixels that differ, largest channel difference).
fn diff(a: &[u8], b: &[u8]) -> (usize, u8) {
    let mut count = 0;
    let mut worst = 0u8;
    for (pa, pb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        let d = pa.iter().zip(pb).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
        count += usize::from(d > 0);
        worst = worst.max(d);
    }
    (count, worst)
}

/// Whether `changed` stays inside the classic-path repeat `repeat` (ADR-15637).
///
/// A repeat of zero means this driver redraws the classic frame byte for byte, so the default
/// must too. Otherwise the repeat is the driver's own disagreement on two classic frames: the
/// default may not exceed twice that pixel count plus 64, nor that worst channel plus 32, and
/// the repeat itself must stay at or under a fifth of the frame. A wider repeat is not a
/// reference, and a whole-frame change is still outside the band.
fn within_classic_repeat(frame_px: usize, repeat: (usize, u8), changed: (usize, u8)) -> bool {
    let (self_differ, self_worst) = repeat;
    let (differ, worst) = changed;
    if self_differ == 0 && self_worst == 0 {
        return differ == 0;
    }
    if self_differ.saturating_mul(5) > frame_px {
        return false;
    }
    differ <= self_differ.saturating_mul(2).saturating_add(64) && worst <= self_worst.saturating_add(32)
}

#[test]
fn the_dense_default_moves_no_default_look_golden() {
    let device = match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip: {err}");
            return;
        }
    };
    let options = LookOptions::golden();
    // The goldens' row (`RenderSettings::default` on a desktop).
    let off = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
    let mut on = off.clone();
    assert_eq!(
        on.set_visibility_default(VisibilityDefault::Dense),
        VisibilityDefaultState::Applied
    );
    let mut always = on.clone();
    always.profile.visibility_path.select = VisibilitySelect::Always;
    let mut failures = Vec::new();
    for shot in LookShot::ALL {
        let draw = |settings: &RenderSettings| {
            let mut renderer = FrameRenderer::new();
            renderer.set_meshlet_builder(Some(builder()));
            let pixels = render_shot_with(&device, &mut renderer, shot, options, settings, &|_| {})
                .expect("render shot");
            (pixels, renderer)
        };
        let (classic, classic_renderer) = draw(&off);
        let (repeat, repeat_renderer) = draw(&off);
        let (dense, renderer) = draw(&on);
        let report = renderer.visbuffer_dense_report();
        let (self_differ, self_worst) = diff(&classic, &repeat);
        let (differ, worst) = diff(&classic, &dense);
        println!(
            "{:>16}: {} triangles, {} meshes; dense {}, active {}; default {differ} px (worst {worst}); classic repeat {self_differ} px (worst {self_worst})",
            shot.name(),
            report.density.triangles,
            report.density.instances,
            report.dense,
            renderer.visbuffer_active(),
        );
        if report.density.instances == 0 {
            failures.push(format!("{}: the gate counted no mesh", shot.name()));
        }
        if report.dense || renderer.visbuffer_active() || report.entered != 0 {
            failures.push(format!("{}: the default took the path: {report:?}", shot.name()));
        }
        if classic.len() != dense.len() || classic.len() != repeat.len() {
            failures.push(format!(
                "{}: frame size changed (classic {}, repeat {}, default {})",
                shot.name(),
                classic.len(),
                repeat.len(),
                dense.len()
            ));
        }
        let classic_counts = classic_renderer.draw_counts();
        if classic_counts != repeat_renderer.draw_counts() || classic_counts != renderer.draw_counts() {
            failures.push(format!(
                "{}: draw counts changed with the default on: classic {classic_counts:?}, repeat {:?}, default {:?}",
                shot.name(),
                repeat_renderer.draw_counts(),
                renderer.draw_counts(),
            ));
        }
        let frame_px = classic.len() / 4;
        if !within_classic_repeat(frame_px, (self_differ, self_worst), (differ, worst)) {
            failures.push(format!(
                "{}: default moved {differ} px (worst {worst}) outside the classic repeat of {self_differ} px (worst {self_worst}) on a {frame_px} px frame",
                shot.name()
            ));
        }
        // What `select: always` would do to the golden (printed, not asserted: that is a project
        // setting, not a property of the default).
        let (every_frame, renderer) = draw(&always);
        let (differ, worst) = diff(&classic, &every_frame);
        println!(
            "{:>16}: with the path on every frame: {} instances on the path, {differ} pixels differ (worst {worst}); \
             golden would move: {}",
            shot.name(),
            renderer.visbuffer_stats().instances,
            differ != 0,
        );
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
